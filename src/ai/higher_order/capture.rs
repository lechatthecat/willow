//! Source-linear symbolic call operands. Mutable/escaping bindings fail closed;
//! lexical scope, rather than spelling alone, determines parameter identity.
use super::*;
use std::collections::HashSet;

#[derive(Default)]
pub(crate) struct Body {
    pub params: Vec<usize>,
    pub calls: Vec<Call>,
}

pub(crate) struct Call {
    pub span: Span,
    pub target: Value<FunctionId>,
    pub args: Vec<Value<FunctionId>>,
    pub argument_spans: Vec<Span>,
}

pub(crate) fn capture(
    program: &Program,
    calls: &IdMap<ExprId, Option<FunctionId>>,
    indirect: &crate::semantic::indirect_lock::IndirectInputs,
    types: &IdMap<ExprId, Type>,
) -> HashMap<FunctionId, Body> {
    let origins: HashMap<_, _> = indirect.values.iter().map(|v| (v.span, v.target)).collect();
    let mut roots = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) => roots.push((
                FunctionId::free(&f.name),
                parameters(&f.params),
                AstEvent::Block(&f.body),
            )),
            Item::Class(c) => {
                for m in &c.methods {
                    roots.push((
                        FunctionId::method(TypeId::local(&c.name), &m.name),
                        parameters(&m.params),
                        AstEvent::Block(&m.body),
                    ));
                }
                for m in &c.constructors {
                    roots.push((
                        FunctionId::method(TypeId::local(&c.name), "init"),
                        parameters(&m.params),
                        AstEvent::Block(&m.body),
                    ));
                }
            }
            Item::Interface(i) => {
                for method in &i.methods {
                    if let Some(body) = &method.default_body {
                        roots.push((
                            FunctionId::synthetic_method(
                                TypeId::local(&i.name),
                                format!("$default${}", method.name),
                                crate::qualified_name::SyntheticKind::InterfaceDefault,
                            ),
                            parameters(&method.params),
                            AstEvent::Block(body),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    // Share one mutation scan with all nested lambda roots. Deeply nested
    // closures do not rescan every ancestor subtree.
    let mut roots: Vec<_> = roots
        .into_iter()
        .map(|(id, params, root)| {
            // A write anywhere in the body invalidates the spelling conservatively,
            // including loop backedges and writes nested in captured closures.
            let mut written = HashSet::new();
            for event in AstWalk::new(root) {
                match event {
                    AstEvent::Stmt(Stmt::Assign(s)) => {
                        written.insert(s.name.as_str());
                    }
                    AstEvent::CallArguments(e) => {
                        for arg in arguments(e).unwrap_or_default() {
                            if matches!(arg.mode, CallArgMode::Reference { .. })
                                && let ExprKind::Var { name } = &arg.expr.kind
                            {
                                written.insert(name);
                            }
                        }
                    }
                    _ => {}
                }
            }
            (id, params, root, std::sync::Arc::new(written))
        })
        .collect();
    let mut result = HashMap::new();
    while let Some((id, params, root, written)) = roots.pop() {
        let mut body = Body::default();
        let mut env: HashMap<&str, Vec<Value<FunctionId>>> = HashMap::new();
        let mut scopes = vec![Vec::new()];
        for (index, &(name, callable, reference)) in params.iter().enumerate() {
            if callable {
                body.params.push(index);
            }
            env.entry(name).or_default().push(
                if callable && !written.contains(name) && !reference {
                    Value::Parameter(index)
                } else {
                    Value::Unknown
                },
            );
        }
        let mut values = IdMap::<ExprId, Value<FunctionId>>::default();
        let mut bindings = HashMap::new();
        let mut walk = AstWalk::new(root);
        while let Some(event) = walk.next() {
            match event {
                AstEvent::EnterScope => scopes.push(Vec::new()),
                AstEvent::ExitScope => {
                    for name in scopes.pop().expect("balanced scope") {
                        env.get_mut(name).expect("bound name").pop();
                    }
                }
                AstEvent::Stmt(Stmt::Let(s)) => {
                    bindings.insert(s.name.as_ptr(), s.init.id());
                }
                AstEvent::Bind(name) => {
                    let value = bindings
                        .remove(&name.as_ptr())
                        .and_then(|id| values.get(&id))
                        .cloned()
                        .unwrap_or_default();
                    env.entry(name)
                        .or_default()
                        .push(if written.contains(name) {
                            Value::Unknown
                        } else {
                            value
                        });
                    scopes.last_mut().expect("entered scope").push(name);
                }
                AstEvent::Lambda(l) => {
                    if let Some(Some(id)) = origins.get(&l.span) {
                        let checked_params = match types.get(&l.id) {
                            Some(Type::Fn(params, _) | Type::Closure(params, _)) => &params[..],
                            _ => &[],
                        };
                        roots.push((
                            *id,
                            l.params
                                .iter()
                                .enumerate()
                                .map(|(i, p)| {
                                    (
                                        p.name.as_str(),
                                        matches!(
                                            checked_params.get(i).or(p.ty.as_ref()),
                                            Some(Type::Fn(..) | Type::Closure(..))
                                        ),
                                        false,
                                    )
                                })
                                .collect(),
                            match &l.body {
                                LambdaBody::Block(b) => AstEvent::Block(b),
                                LambdaBody::Expr(e) => AstEvent::Expr(e),
                            },
                            written.clone(),
                        ));
                    }
                    walk.skip_children();
                }
                AstEvent::ExitExpr(e) => {
                    let value = if let ExprKind::Var { name } = &e.kind
                        && let Some(value) = env.get(name.as_str()).and_then(|v| v.last())
                    {
                        value.clone()
                    } else {
                        origins
                            .get(&e.span())
                            .copied()
                            .flatten()
                            .map(Value::Known)
                            .unwrap_or_default()
                    };
                    values.insert(e.id(), value);
                    if let Some(args) = arguments(e) {
                        let target = if let ExprKind::Call { data: c } = &e.kind
                            && let Some(value) = env.get(c.callee.as_str()).and_then(|v| v.last())
                        {
                            value.clone()
                        } else {
                            calls
                                .get(&e.id())
                                .copied()
                                .flatten()
                                .map(Value::Known)
                                .unwrap_or_default()
                        };
                        let argument_spans = args.iter().map(|arg| arg.span).collect();
                        let args: Vec<_> = args
                            .iter()
                            .map(|arg| values.get(&arg.expr.id()).cloned().unwrap_or_default())
                            .collect();
                        if matches!(target, Value::Parameter(_))
                            || args.iter().any(|v| !matches!(v, Value::Unknown))
                        {
                            body.calls.push(Call {
                                span: e.span(),
                                target,
                                args,
                                argument_spans,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        if !body.calls.is_empty() {
            result.insert(id, body);
        }
    }
    result
}

fn parameters(params: &[Param]) -> Vec<(&str, bool, bool)> {
    params
        .iter()
        .filter(|p| p.name != "self")
        .map(|p| {
            (
                p.name.as_str(),
                matches!(p.ty, Type::Fn(..) | Type::Closure(..)),
                matches!(p.mode, ParamMode::Reference { .. }),
            )
        })
        .collect()
}

fn arguments(e: &Expr) -> Option<&[CallArg]> {
    match &e.kind {
        ExprKind::Call { data: c } => Some(&c.args),
        ExprKind::MethodCall { data: c } => Some(&c.args),
        ExprKind::StaticCall { data: c } => Some(&c.args),
        ExprKind::New { data: c } => Some(&c.args),
        _ => None,
    }
}
