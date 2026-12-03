//! Constant-depth wire representation for recursive executable syntax.
//! Parent records precede their children; restoration consumes child records
//! in reverse order without recursive deserialization or unbounded Rust frames.
use super::ast::*;
use super::ownership::{NodeMut, NodeOwned, NodeRef};
use crate::diagnostics::Span;
use serde::{Deserialize, Serialize};

// JSON numbers cannot represent infinities/NaNs and can alter negative zero.
// Artifacts preserve the exact IEEE payload accepted by the lexer/parser.
mod float_bits {
    use serde::{Deserialize, Serialize};
    pub fn serialize<S: serde::Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        value.to_bits().serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        u64::deserialize(deserializer).map(f64::from_bits)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Expr")]
enum ExprWire {
    Integer(i128, Span, ExprId),
    Char(char, Span, ExprId),
    Float(#[serde(with = "float_bits")] f64, Span, ExprId),
    Bool(bool, Span, ExprId),
    String(String, Span, ExprId),
    Var(String, Span, ExprId),
    Binary(Box<BinaryExpr>),
    Unary(Box<UnaryExpr>),
    Call(Box<CallExpr>),
    /// `obj.field`
    FieldAccess(Box<Expr>, String, Span, ExprId),
    /// `obj.method(args)`
    MethodCall(Box<MethodCallExpr>),
    /// `ClassName::method(args)` — static/constructor call
    StaticCall(Box<StaticCallExpr>),
    /// `ClassName::property` — static property read. No parens; the
    /// value is loaded from the class's static global storage.
    StaticField(StaticFieldExpr),
    /// `new ClassName(args...)` — object construction via a constructor. Resolves to an
    /// explicit `init` or an implicit memberwise
    /// constructor.
    New(Box<NewExpr>),
    /// `ClassName { field: value, ... }`
    ObjectLiteral(Box<ObjectLiteralExpr>),
    /// `select { ... }` readiness cases and their executable bodies
    Select(SelectExpr),
    Print(Box<Expr>, bool, Span, ExprId), // bool = newline
    Ternary(Box<TernaryExpr>),
    /// `start..end` — half-open i64 range for `for` loops
    Range(Box<RangeExpr>),
    /// `|params| expr` or `|params| { block }` — anonymous function. It is a
    /// `fn` value when it captures nothing and a `closure` value when it does; the two are
    /// different types.
    Lambda(Box<LambdaExpr>),
    Match(Box<MatchExpr>),
    /// `expr?` — propagate Result::Err early (the ? operator)
    TryPropagate(Box<Expr>, Span, ExprId),
    /// `[a, b, c]` — array literal
    ArrayLiteral(Vec<Expr>, Span, ExprId),
    /// `arr[index]` — array index access
    Index(Box<Expr>, Box<Expr>, Span, ExprId),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Stmt")]
enum StmtWire {
    Let(LetStmt),
    Assign(AssignStmt),
    FieldAssign(FieldAssignStmt),
    /// `super.init(args...);` — constructor-only base initialization.
    SuperInit(SuperInitStmt),
    /// `ClassName::property = value;` — static property assignment.
    StaticFieldAssign(StaticFieldAssignStmt),
    IndexAssign(IndexAssignStmt),
    If(IfStmt),
    While(WhileStmt),
    /// `break;` — exit the innermost enclosing loop.
    Break(crate::diagnostics::Span),
    /// `continue;` — skip to the next iteration of the innermost loop.
    Continue(crate::diagnostics::Span),
    /// `defer <call>;`, `defer match ... { ... }`, or `defer { ... }` — run the
    /// body when the enclosing SCOPE exits (LIFO; fallthrough/return/`?`/
    /// break/continue; not on panic).
    /// A direct call's receiver and arguments are evaluated at registration.
    Defer(DeferStmt),
    /// `lock <expr> as [mut] <ident> { ... }` — a compiler-managed critical
    /// section over a `Mutex<T>` or `RwLock<T>`.
    Lock(LockStmt),
    For(ForStmt),
    Return(ReturnStmt),
    Expr(ExprStmt),
}

#[derive(Serialize, Deserialize)]
enum Shell {
    Expr(#[serde(with = "ExprWire")] Expr),
    Stmt(
        #[serde(
            serialize_with = "StmtWire::serialize",
            deserialize_with = "deserialize_boxed_stmt"
        )]
        Box<Stmt>,
    ),
}
fn deserialize_boxed_stmt<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Box<Stmt>, D::Error> {
    StmtWire::deserialize(deserializer).map(Box::new)
}

impl Shell {
    fn as_mut(&mut self) -> NodeMut<'_> {
        match self {
            Self::Expr(expr) => NodeMut::Expr(expr),
            Self::Stmt(stmt) => NodeMut::Stmt(stmt),
        }
    }
}
impl From<NodeOwned> for Shell {
    fn from(node: NodeOwned) -> Self {
        match node {
            NodeOwned::Expr(expr) => Self::Expr(expr),
            NodeOwned::Stmt(stmt) => Self::Stmt(stmt),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    shell: Shell,
    children: Vec<usize>,
}

#[derive(Serialize, Deserialize)]
struct FlatSyntax {
    nodes: Vec<Record>,
}

// Keep the wire schema, but borrow the breadth-first traversal instead of
// cloning a complete tree and then detaching all of its edges. Only the current
// non-leaf shell is copied; leaves (including strings) serialize by reference.
#[derive(Serialize)]
#[serde(rename = "FlatSyntax")]
struct FlatSyntaxRef<'a> {
    nodes: SyntaxNodes<'a>,
}
struct SyntaxNodes<'a>(Vec<NodeRef<'a>>);

#[derive(Serialize)]
#[serde(rename = "Shell")]
enum ShellRef<'a> {
    Expr(#[serde(serialize_with = "ExprWire::serialize")] &'a Expr),
    Stmt(#[serde(serialize_with = "StmtWire::serialize")] &'a Stmt),
}
#[derive(Serialize)]
#[serde(rename = "Record")]
struct RecordRef<'a> {
    shell: ShellRef<'a>,
    children: &'a [usize],
}

impl<'a> FlatSyntaxRef<'a> {
    fn new(root: NodeRef<'a>) -> Self {
        let mut nodes = vec![root];
        let mut index = 0;
        while index < nodes.len() {
            nodes[index].for_each_child(|child| nodes.push(child));
            index += 1;
        }
        Self {
            nodes: SyntaxNodes(nodes),
        }
    }
}

impl Serialize for SyntaxNodes<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
        let mut next_child = 1;
        let mut children = Vec::new();
        let mut statements = Vec::new();
        for &node in &self.0 {
            #[cfg(test)]
            if matches!(node, NodeRef::Expr(_)) {
                SERIALIZED_EXPR_NODES.with(|count| count.set(count.get() + 1));
            }
            children.clear();
            statements.clear();
            node.for_each_child(|child| {
                match child {
                    NodeRef::Expr(_) => children.push(next_child),
                    NodeRef::Stmt(_) => statements.push(next_child),
                }
                next_child += 1;
            });
            children.extend_from_slice(&statements);
            let expr_shell;
            let stmt_shell;
            let shell = match node {
                NodeRef::Expr(expr) if children.is_empty() => ShellRef::Expr(expr),
                NodeRef::Stmt(stmt) if children.is_empty() => ShellRef::Stmt(stmt),
                NodeRef::Expr(expr) => {
                    expr_shell = expr.shallow_clone();
                    ShellRef::Expr(&expr_shell)
                }
                NodeRef::Stmt(stmt) => {
                    stmt_shell = stmt.shallow_clone();
                    ShellRef::Stmt(&stmt_shell)
                }
            };
            sequence.serialize_element(&RecordRef {
                shell,
                children: &children,
            })?;
        }
        sequence.end()
    }
}
// The established wire order groups expression edges before statement edges,
// even when fields interleave them (select cases and match arms).
fn child_counts(node: NodeMut<'_>) -> (usize, usize) {
    let (mut expressions, mut statements) = (0, 0);
    node.for_each_child(|child| match child {
        NodeMut::Expr(_) => expressions += 1,
        NodeMut::Stmt(_) => statements += 1,
    });
    (expressions, statements)
}

impl FlatSyntax {
    #[cfg(test)]
    fn new(root: NodeOwned) -> Self {
        let mut pending = std::collections::VecDeque::from([root]);
        let mut nodes = Vec::new();
        while let Some(mut node) = pending.pop_front() {
            #[cfg(test)]
            if matches!(node, NodeOwned::Expr(_)) {
                SERIALIZED_EXPR_NODES.with(|count| count.set(count.get() + 1));
            }
            let (expressions, statements) = child_counts(node.as_mut());
            let mut children = vec![0; expressions + statements];
            let (mut expr_index, mut stmt_index) = (0, expressions);
            node.as_mut().for_each_child(|child| {
                let index = match &child {
                    NodeMut::Expr(_) => &mut expr_index,
                    NodeMut::Stmt(_) => &mut stmt_index,
                };
                children[*index] = nodes.len() + pending.len() + 1;
                *index += 1;
                pending.push_back(child.take());
            });
            nodes.push(Record {
                shell: node.into(),
                children,
            });
        }
        Self { nodes }
    }

    fn restore(self) -> Result<Shell, String> {
        let count = self.nodes.len();
        let mut completed: Vec<Option<Shell>> = (0..count).map(|_| None).collect();
        for (
            index,
            Record {
                mut shell,
                children,
            },
        ) in self.nodes.into_iter().enumerate().rev()
        {
            let (expressions, statements) = child_counts(shell.as_mut());
            if expressions + statements != children.len() {
                return Err("syntax child count mismatch".into());
            }
            let (mut expr_index, mut stmt_index) = (0, expressions);
            let mut result = Ok(());
            shell.as_mut().for_each_child(|slot| {
                if result.is_err() {
                    return;
                }
                result = (|| {
                    let slot_index = match &slot {
                        NodeMut::Expr(_) => &mut expr_index,
                        NodeMut::Stmt(_) => &mut stmt_index,
                    };
                    let child = children[*slot_index];
                    *slot_index += 1;
                    if child <= index || child >= count {
                        return Err("invalid syntax child index");
                    }
                    let child = completed[child].take().ok_or("reused syntax child index")?;
                    match (slot, child) {
                        (NodeMut::Expr(slot), Shell::Expr(expr)) => *slot = expr,
                        (NodeMut::Stmt(slot), Shell::Stmt(stmt)) => *slot = *stmt,
                        _ => return Err("syntax child kind mismatch"),
                    }
                    Ok(())
                })();
            });
            result?;
            completed[index] = Some(shell);
        }
        if completed.iter().skip(1).any(Option::is_some) {
            return Err("unreachable syntax record".into());
        }
        completed
            .into_iter()
            .next()
            .flatten()
            .ok_or_else(|| "missing syntax root".into())
    }
}

impl Serialize for Expr {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        FlatSyntaxRef::new(NodeRef::Expr(self)).serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for Expr {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match FlatSyntax::deserialize(deserializer)?
            .restore()
            .map_err(serde::de::Error::custom)?
        {
            Shell::Expr(expr) => Ok(expr),
            Shell::Stmt(_) => Err(serde::de::Error::custom("expected expression root")),
        }
    }
}
impl Serialize for Stmt {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        FlatSyntaxRef::new(NodeRef::Stmt(self)).serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for Stmt {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match FlatSyntax::deserialize(deserializer)?
            .restore()
            .map_err(serde::de::Error::custom)?
        {
            Shell::Stmt(stmt) => Ok(*stmt),
            Shell::Expr(_) => Err(serde::de::Error::custom("expected statement root")),
        }
    }
}

#[cfg(test)]
mod borrowed_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flat_wire_roundtrips_deep_expression_and_statement_edges_on_small_stack() {
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                let mut expr = Expr::Integer(42, Span::dummy(), ExprId::fresh());
                for _ in 0..8_000 {
                    expr = Expr::Print(Box::new(expr), false, Span::dummy(), ExprId::fresh());
                }
                let id = expr.id();
                let wire = serde_json::to_vec(&expr).unwrap();
                let restored: Expr = serde_json::from_slice(&wire).unwrap();
                assert_eq!(restored.id(), id);
                drop(restored);
                let mut stmt = Stmt::Expr(ExprStmt {
                    expr,
                    span: Span::dummy(),
                });
                for _ in 0..8_000 {
                    stmt = Stmt::Defer(DeferStmt {
                        body: DeferBody::Block(Block {
                            id: crate::parser::ast::BodyId::fresh(),
                            stmts: vec![stmt],
                            span: Span::dummy(),
                        }),
                        span: Span::dummy(),
                    });
                }
                let wire = serde_json::to_vec(&stmt).unwrap();
                let restored: Stmt = serde_json::from_slice(&wire).unwrap();
                let mut count = 0;
                let mut work = vec![super::super::ownership::NodeRef::Stmt(&restored)];
                while let Some(node) = work.pop() {
                    count += 1;
                    node.for_each_child(|child| work.push(child));
                }
                assert_eq!(count, 16_002);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn flat_wire_preserves_legacy_mixed_child_order() {
        let span = Span::dummy();
        let leaf = |value| Expr::Integer(value, span, ExprId::fresh());
        let block = || Block {
            id: crate::parser::ast::BodyId::fresh(),
            stmts: vec![Stmt::Break(span)],
            span,
        };
        let roots = [
            Expr::Match(Box::new(MatchExpr {
                block_arm_tail: false,
                id: ExprId::fresh(),
                scrutinee: Box::new(leaf(0)),
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Wildcard(span, PatternId::fresh()),
                        guard: Vec::new(),
                        body: MatchBody::Block(block()),
                        span,
                    },
                    MatchArm {
                        pattern: Pattern::Wildcard(span, PatternId::fresh()),
                        guard: Vec::new(),
                        body: MatchBody::Expr(Box::new(leaf(0))),
                        span,
                    },
                ],
                span,
                source: MatchSource::Match,
            })),
            Expr::Select(SelectExpr {
                id: ExprId::fresh(),
                cases: vec![
                    SelectCase {
                        kind: SelectCaseKind::Timeout { millis: leaf(0) },
                        body: block(),
                        span,
                    },
                    SelectCase {
                        kind: SelectCaseKind::Join {
                            binding: "t".into(),
                            task: leaf(0),
                            cancel_aware: false,
                        },
                        body: Block {
                            id: crate::parser::ast::BodyId::fresh(),
                            stmts: vec![],
                            span,
                        },
                        span,
                    },
                ],
                span,
            }),
        ];
        for root in roots {
            // Old writers emit both expression records before the statement
            // record even though the statement appears between them in fields.
            let legacy = FlatSyntax {
                nodes: vec![
                    Record {
                        shell: Shell::Expr(root),
                        children: vec![1, 2, 3],
                    },
                    Record {
                        shell: Shell::Expr(leaf(11)),
                        children: vec![],
                    },
                    Record {
                        shell: Shell::Expr(leaf(22)),
                        children: vec![],
                    },
                    Record {
                        shell: Shell::Stmt(Box::new(Stmt::Continue(span))),
                        children: vec![],
                    },
                ],
            };
            let wire = serde_json::to_vec(&legacy).unwrap();
            let restored: Expr = serde_json::from_slice(&wire).unwrap();
            let mut fields = Vec::new();
            super::super::ownership::NodeRef::Expr(&restored).for_each_child(|child| {
                fields.push(match child {
                    super::super::ownership::NodeRef::Expr(Expr::Integer(value, ..)) => *value,
                    super::super::ownership::NodeRef::Stmt(Stmt::Continue(_)) => -1,
                    _ => panic!("wrong restored child"),
                });
            });
            assert_eq!(fields, [11, -1, 22]);
            let new_wire = serde_json::to_vec(&restored).unwrap();
            let roundtrip: Expr = serde_json::from_slice(&new_wire).unwrap();
            assert_eq!(serde_json::to_vec(&roundtrip).unwrap(), new_wire);
            // New record indices may differ, but old readers still see the
            // expression/expression/statement grouping in each edge list.
            let flat: FlatSyntax = serde_json::from_slice(&new_wire).unwrap();
            let edges = &flat.nodes[0].children;
            assert!(matches!(flat.nodes[edges[0]].shell, Shell::Expr(_)));
            assert!(matches!(flat.nodes[edges[1]].shell, Shell::Expr(_)));
            assert!(matches!(flat.nodes[edges[2]].shell, Shell::Stmt(_)));
        }
    }

    #[test]
    fn flat_wire_roundtrips_spawn_calls_and_select_completion_modes() {
        use crate::lexer::Lexer;
        use crate::parser::Parser;
        let source = "fn main() { let a = spawn f(task.join()); let b = spawn object.method(argument()); let c = spawn Factory::make(argument()); select { let value = a.join() => {} let result = b.join_result() => {} } }";
        let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function")
        };
        assert_eq!(function.body.stmts.len(), 4);
        for original in &function.body.stmts {
            let wire = serde_json::to_vec(original).unwrap();
            let restored: Stmt = serde_json::from_slice(&wire).unwrap();
            assert_eq!(format!("{original:?}"), format!("{restored:?}"));
            assert_eq!(serde_json::to_vec(&restored).unwrap(), wire);
            match &restored {
                Stmt::Let(binding) => {
                    let spawn = match &binding.init {
                        Expr::Call(call) => call.spawn,
                        Expr::MethodCall(call) => call.spawn,
                        Expr::StaticCall(call) => call.spawn,
                        other => panic!("wrong task-start shape: {other:?}"),
                    }
                    .expect("a task-start span must survive the wire");
                    assert_eq!(&source[spawn.start..spawn.end], "spawn");
                }
                Stmt::Expr(ExprStmt {
                    expr: Expr::Select(select),
                    ..
                }) => {
                    let modes = select
                        .cases
                        .iter()
                        .map(|case| {
                            let SelectCaseKind::Join { cancel_aware, .. } = &case.kind else {
                                panic!("expected task readiness case")
                            };
                            *cancel_aware
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(modes, [false, true]);
                }
                other => panic!("wrong statement shape: {other:?}"),
            }
        }
    }

    #[test]
    fn float_wire_preserves_every_ieee_payload() {
        for bits in [
            0,
            1_u64 << 63,
            f64::INFINITY.to_bits(),
            f64::NEG_INFINITY.to_bits(),
            0x7ff8_0000_0000_002a,
            1.25_f64.to_bits(),
        ] {
            let expr = Expr::Float(f64::from_bits(bits), Span::dummy(), ExprId::fresh());
            let restored: Expr =
                serde_json::from_slice(&serde_json::to_vec(&expr).unwrap()).unwrap();
            let Expr::Float(value, _, _) = &restored else {
                panic!("float variant changed")
            };
            assert_eq!(value.to_bits(), bits);
        }
    }

    #[test]
    fn flat_wire_rejects_invalid_edges_without_panicking() {
        let bad = FlatSyntax {
            nodes: vec![Record {
                shell: Shell::Expr(Expr::Print(
                    Box::new(Expr::Integer(0, Span::dummy(), ExprId::fresh())),
                    false,
                    Span::dummy(),
                    ExprId::fresh(),
                )),
                children: vec![0],
            }],
        };
        assert!(bad.restore().is_err());
    }
}
