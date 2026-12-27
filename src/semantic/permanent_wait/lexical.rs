//! Lexical identities and capture forwarding for closed wait summaries.
use super::*;

pub(super) struct Binding<'a> {
    pub name: &'a str,
    pub owner: usize,
    pub mutable: bool,
}
pub(super) struct Callable<'a> {
    pub data: &'a LambdaExpr,
    pub parent: usize,
    pub captures: Vec<usize>,
    positions: HashMap<usize, usize>,
    pub uncertain: bool,
}
pub(super) struct Lexical<'a> {
    pub bindings: Vec<Binding<'a>>,
    pub callables: Vec<Callable<'a>>,
    pub by_expr: HashMap<ExprId, usize>,
    pub syntax: usize,
}
impl<'a> Lexical<'a> {
    pub fn collect(function: &'a FunctionDecl) -> Self {
        let mut result = Self {
            bindings: Vec::new(),
            callables: Vec::new(),
            by_expr: HashMap::new(),
            syntax: 0,
        };
        let mut names: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut scopes: Vec<Vec<&str>> = vec![Vec::new()];
        let mut owners = vec![0usize];
        let mut mutable = HashMap::new();
        for param in &function.params {
            let id = result.bindings.len();
            result.bindings.push(Binding {
                name: &param.name,
                owner: 0,
                mutable: matches!(param.mode, ParamMode::Reference { .. }),
            });
            names.entry(&param.name).or_default().push(id);
            scopes[0].push(&param.name);
        }
        for event in AstWalk::new(AstEvent::Block(&function.body)) {
            result.syntax += 1;
            match event {
                AstEvent::EnterScope => scopes.push(Vec::new()),
                AstEvent::ExitScope => {
                    for name in scopes.pop().expect("balanced syntax scopes") {
                        names.get_mut(name).expect("bound name").pop();
                    }
                }
                AstEvent::Stmt(Stmt::Let(stmt)) => {
                    mutable.insert(stmt.name.as_ptr(), stmt.mutable);
                }
                AstEvent::Bind(name) => {
                    let id = result.bindings.len();
                    result.bindings.push(Binding {
                        name,
                        owner: *owners.last().expect("enclosing function owner"),
                        mutable: mutable.get(&name.as_ptr()).copied().unwrap_or(false),
                    });
                    names.entry(name).or_default().push(id);
                    scopes
                        .last_mut()
                        .expect("enclosing lexical scope")
                        .push(name);
                }
                AstEvent::Expr(expr) => {
                    if let ExprKind::Lambda { data } = &expr.kind {
                        for param in &data.params {
                            mutable.insert(
                                param.name.as_ptr(),
                                matches!(param.ty, Some(Type::Reference(..))),
                            );
                        }
                        let id = result.callables.len() + 1;
                        result.by_expr.insert(expr.id(), id);
                        result.callables.push(Callable {
                            data,
                            parent: *owners.last().expect("enclosing function owner"),
                            captures: Vec::new(),
                            positions: HashMap::new(),
                            uncertain: false,
                        });
                        owners.push(id);
                    } else {
                        let name = match &expr.kind {
                            ExprKind::Var { name } => Some(name.as_str()),
                            ExprKind::Call { data } => Some(data.callee.as_str()),
                            _ => None,
                        };
                        if let Some(binding) = name
                            .and_then(|n| names.get(n))
                            .and_then(|s| s.last())
                            .copied()
                        {
                            let mut owner = *owners.last().expect("enclosing function owner");
                            while owner != result.bindings[binding].owner && owner != 0 {
                                let callable = &mut result.callables[owner - 1];
                                if callable.positions.contains_key(&binding) {
                                    break;
                                }
                                callable.positions.insert(binding, callable.captures.len());
                                callable.captures.push(binding);
                                callable.uncertain |= result.bindings[binding].mutable;
                                owner = callable.parent;
                            }
                        }
                    }
                }
                AstEvent::ExitExpr(expr) if matches!(expr.kind, ExprKind::Lambda { .. }) => {
                    owners.pop();
                }
                _ => {}
            }
        }
        result
    }
}
