//! Constant-depth wire representation for recursive executable syntax.
//! Parent records precede their children; restoration consumes child records
//! in reverse order without recursive deserialization or unbounded Rust frames.
use super::ast::*;
use super::ownership::{NodeMut, NodeOwned, NodeRef};
use crate::diagnostics::Span;
use crate::parser::ast::ExprKind;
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

#[derive(Deserialize)]
#[serde(rename = "Expr")]
enum ExprWire {
    Integer(i128, Span, ExprId),
    Char(char, Span, ExprId),
    Float(#[serde(with = "float_bits")] f64, Span, ExprId),
    Bool(bool, Span, ExprId),
    String(String, Span, ExprId),
    Var(String, Span, ExprId),
    Binary(BinaryWire),
    Unary(UnaryWire),
    Call(CallWire),
    /// `obj.field`
    FieldAccess(Box<Expr>, String, Span, ExprId),
    /// `obj.method(args)`
    MethodCall(MethodCallWire),
    /// `ClassName::method(args)` — static/constructor call
    StaticCall(StaticCallWire),
    /// `ClassName::property` — static property read. No parens; the
    /// value is loaded from the class's static global storage.
    StaticField(StaticFieldWire),
    /// `new ClassName(args...)` — object construction via a constructor. Resolves to an
    /// explicit `init` or an implicit memberwise
    /// constructor.
    New(NewWire),
    /// `ClassName { field: value, ... }`
    ObjectLiteral(ObjectLiteralWire),
    /// `select { ... }` readiness cases and their executable bodies
    Select(SelectWire),
    Print(Box<Expr>, bool, Span, ExprId), // bool = newline
    Ternary(TernaryWire),
    /// `start..end` — half-open i64 range for `for` loops
    Range(RangeWire),
    /// `|params| expr` or `|params| { block }` — anonymous function. It is a
    /// `fn` value when it captures nothing and a `closure` value when it does; the two are
    /// different types.
    Lambda(LambdaWire),
    Match(MatchWire),
    /// `expr?` — propagate Result::Err early (the ? operator)
    TryPropagate(Box<Expr>, Span, ExprId),
    /// `[a, b, c]` — array literal
    ArrayLiteral(Vec<Expr>, Span, ExprId),
    /// `arr[index]` — array index access
    Index(Box<Expr>, Box<Expr>, Span, ExprId),
}

#[derive(Serialize)]
#[serde(rename = "Expr")]
enum ExprWireRef<'a> {
    Integer(&'a i128, &'a Span, &'a ExprId),
    Char(&'a char, &'a Span, &'a ExprId),
    Float(#[serde(with = "float_bits")] &'a f64, &'a Span, &'a ExprId),
    Bool(&'a bool, &'a Span, &'a ExprId),
    String(&'a String, &'a Span, &'a ExprId),
    Var(&'a String, &'a Span, &'a ExprId),
    Binary(BinaryWireRef<'a>),
    Unary(UnaryWireRef<'a>),
    Call(CallWireRef<'a>),
    /// `obj.field`
    FieldAccess(&'a Expr, &'a String, &'a Span, &'a ExprId),
    /// `obj.method(args)`
    MethodCall(MethodCallWireRef<'a>),
    /// `ClassName::method(args)` — static/constructor call
    StaticCall(StaticCallWireRef<'a>),
    /// `ClassName::property` — static property read. No parens; the
    /// value is loaded from the class's static global storage.
    StaticField(StaticFieldWireRef<'a>),
    /// `new ClassName(args...)` — object construction via a constructor. Resolves to an
    /// explicit `init` or an implicit memberwise
    /// constructor.
    New(NewWireRef<'a>),
    /// `ClassName { field: value, ... }`
    ObjectLiteral(ObjectLiteralWireRef<'a>),
    /// `select { ... }` readiness cases and their executable bodies
    Select(SelectWireRef<'a>),
    Print(&'a Expr, &'a bool, &'a Span, &'a ExprId),
    Ternary(TernaryWireRef<'a>),
    /// `start..end` — half-open i64 range for `for` loops
    Range(RangeWireRef<'a>),
    /// `|params| expr` or `|params| { block }` — anonymous function. It is a
    /// `fn` value when it captures nothing and a `closure` value when it does; the two are
    /// different types.
    Lambda(LambdaWireRef<'a>),
    Match(MatchWireRef<'a>),
    /// `expr?` — propagate Result::Err early (the ? operator)
    TryPropagate(&'a Expr, &'a Span, &'a ExprId),
    /// `[a, b, c]` — array literal
    ArrayLiteral(&'a Vec<Expr>, &'a Span, &'a ExprId),
    /// `arr[index]` — array index access
    Index(&'a Expr, &'a Expr, &'a Span, &'a ExprId),
}

#[derive(Deserialize)]
#[serde(rename = "BinaryExpr")]
struct BinaryWire {
    pub id: ExprId,
    pub op: BinOp,
    pub lhs: Expr,
    pub rhs: Expr,
    pub span: Span,
}

#[derive(Serialize)]
#[serde(rename = "BinaryExpr")]
struct BinaryWireRef<'a> {
    id: &'a ExprId,
    op: &'a BinOp,
    lhs: &'a Expr,
    rhs: &'a Expr,
    span: &'a Span,
}

#[derive(Deserialize)]
#[serde(rename = "UnaryExpr")]
struct UnaryWire {
    pub id: ExprId,
    pub op: UnaryOp,
    pub expr: Expr,
    pub span: Span,
}

#[derive(Serialize)]
#[serde(rename = "UnaryExpr")]
struct UnaryWireRef<'a> {
    id: &'a ExprId,
    op: &'a UnaryOp,
    expr: &'a Expr,
    span: &'a Span,
}

#[derive(Deserialize)]
#[serde(rename = "CallExpr")]
struct CallWire {
    #[serde(default)]
    pub type_args: Vec<Type>,
    pub id: ExprId,
    pub callee: String,
    pub args: Vec<CallArg>,
    pub span: Span,
    /// Span of a leading `spawn` keyword: the call starts its callee
    /// as a task (`spawn f(args)`). `None` for an ordinary call.
    #[serde(default)]
    pub spawn: Option<Span>,
}

#[derive(Serialize)]
#[serde(rename = "CallExpr")]
struct CallWireRef<'a> {
    type_args: &'a Vec<Type>,
    id: &'a ExprId,
    callee: &'a String,
    args: &'a Vec<CallArg>,
    span: &'a Span,
    /// Span of a leading `spawn` keyword: the call starts its callee
    /// as a task (`spawn f(args)`). `None` for an ordinary call.
    spawn: &'a Option<Span>,
}

#[derive(Deserialize)]
#[serde(rename = "MethodCallExpr")]
struct MethodCallWire {
    pub id: ExprId,
    pub object: Expr,
    pub method: MethodSpelling,
    /// Explicit method type arguments: `xs.map<f64>(f)`.
    #[serde(default)]
    pub type_args: Vec<Type>,
    pub args: Vec<CallArg>,
    pub span: Span,
    /// Span of a leading `spawn` keyword: the call starts its callee
    /// as a task (`spawn f(args)`). `None` for an ordinary call.
    #[serde(default)]
    pub spawn: Option<Span>,
    /// First token of the postfix chain that ends in this call, including an
    /// opening parenthesis around the receiver: where a `spawn` prefix goes.
    /// `None` for compiler-built calls.
    #[serde(default)]
    pub chain_start: Option<Span>,
}

#[derive(Serialize)]
#[serde(rename = "MethodCallExpr")]
struct MethodCallWireRef<'a> {
    id: &'a ExprId,
    object: &'a Expr,
    method: &'a MethodSpelling,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    type_args: &'a Vec<Type>,
    args: &'a Vec<CallArg>,
    span: &'a Span,
    /// Span of a leading `spawn` keyword: the call starts its callee
    /// as a task (`spawn f(args)`). `None` for an ordinary call.
    spawn: &'a Option<Span>,
    /// First token of the postfix chain that ends in this call, including an
    /// opening parenthesis around the receiver: where a `spawn` prefix goes.
    /// `None` for compiler-built calls.
    chain_start: &'a Option<Span>,
}

#[derive(Deserialize)]
#[serde(rename = "StaticCallExpr")]
struct StaticCallWire {
    pub id: ExprId,
    pub class: String,
    pub type_args: Vec<Type>,
    pub method: String,
    /// Explicit method type arguments: `Box<i64>::of<bool>(x)`.
    #[serde(default)]
    pub method_type_args: Vec<Type>,
    pub args: Vec<CallArg>,
    pub span: Span,
    /// Exact member token, even when qualifier or arguments use the same name.
    pub method_span: Span,
    /// Span of a leading `spawn` keyword: the call starts its callee
    /// as a task (`spawn f(args)`). `None` for an ordinary call.
    #[serde(default)]
    pub spawn: Option<Span>,
}

#[derive(Serialize)]
#[serde(rename = "StaticCallExpr")]
struct StaticCallWireRef<'a> {
    id: &'a ExprId,
    class: &'a String,
    type_args: &'a Vec<Type>,
    method: &'a String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    method_type_args: &'a Vec<Type>,
    args: &'a Vec<CallArg>,
    span: &'a Span,
    /// Exact member token, even when qualifier or arguments use the same name.
    method_span: &'a Span,
    /// Span of a leading `spawn` keyword: the call starts its callee
    /// as a task (`spawn f(args)`). `None` for an ordinary call.
    spawn: &'a Option<Span>,
}

#[derive(Deserialize)]
#[serde(rename = "NewExpr")]
struct NewWire {
    pub id: ExprId,
    pub class_name: String,
    pub type_args: Vec<Type>,
    pub args: Vec<CallArg>,
    pub span: Span,
}

#[derive(Serialize)]
#[serde(rename = "NewExpr")]
struct NewWireRef<'a> {
    id: &'a ExprId,
    class_name: &'a String,
    type_args: &'a Vec<Type>,
    args: &'a Vec<CallArg>,
    span: &'a Span,
}

#[derive(Deserialize)]
#[serde(rename = "ObjectLiteralExpr")]
struct ObjectLiteralWire {
    #[serde(default)]
    pub type_args: Vec<Type>,
    pub id: ExprId,
    pub class: String,
    pub fields: Vec<ObjectLiteralField>,
    pub span: Span,
}

#[derive(Serialize)]
#[serde(rename = "ObjectLiteralExpr")]
struct ObjectLiteralWireRef<'a> {
    type_args: &'a Vec<Type>,
    id: &'a ExprId,
    class: &'a String,
    fields: &'a Vec<ObjectLiteralField>,
    span: &'a Span,
}

#[derive(Deserialize)]
#[serde(rename = "TernaryExpr")]
struct TernaryWire {
    pub id: ExprId,
    pub condition: Expr,
    pub then_expr: Expr,
    pub else_expr: Expr,
    pub span: Span,
}

#[derive(Serialize)]
#[serde(rename = "TernaryExpr")]
struct TernaryWireRef<'a> {
    id: &'a ExprId,
    condition: &'a Expr,
    then_expr: &'a Expr,
    else_expr: &'a Expr,
    span: &'a Span,
}

#[derive(Deserialize)]
#[serde(rename = "RangeExpr")]
struct RangeWire {
    pub id: ExprId,
    pub start: Expr,
    pub end: Expr,
    pub span: Span,
}

#[derive(Serialize)]
#[serde(rename = "RangeExpr")]
struct RangeWireRef<'a> {
    id: &'a ExprId,
    start: &'a Expr,
    end: &'a Expr,
    span: &'a Span,
}

#[derive(Deserialize)]
#[serde(rename = "LambdaExpr")]
struct LambdaWire {
    pub id: ExprId,
    pub params: Vec<LambdaParam>,
    pub return_type: Option<Type>,
    pub body: LambdaBody,
    pub span: Span,
}

#[derive(Serialize)]
#[serde(rename = "LambdaExpr")]
struct LambdaWireRef<'a> {
    id: &'a ExprId,
    params: &'a Vec<LambdaParam>,
    return_type: &'a Option<Type>,
    body: &'a LambdaBody,
    span: &'a Span,
}

#[derive(Deserialize)]
#[serde(rename = "MatchExpr")]
struct MatchWire {
    /// Unterminated match statement at the end of a source match-arm block.
    #[serde(default)]
    pub block_arm_tail: bool,
    pub id: ExprId,
    pub scrutinee: Box<Expr>,
    pub arms: Vec<MatchArm>,
    pub span: Span,
    /// The surface syntax this `match` was written as. `if let` / `while let`
    /// are parsed into a `match` whose last arm is a synthetic `_`; only diagnostics look at this.
    ///
    pub source: MatchSource,
}

#[derive(Serialize)]
#[serde(rename = "MatchExpr")]
struct MatchWireRef<'a> {
    /// Unterminated match statement at the end of a source match-arm block.
    block_arm_tail: &'a bool,
    id: &'a ExprId,
    scrutinee: &'a Expr,
    arms: &'a Vec<MatchArm>,
    span: &'a Span,
    /// The surface syntax this `match` was written as. `if let` / `while let`
    /// are parsed into a `match` whose last arm is a synthetic `_`; only diagnostics look at this.
    ///
    source: &'a MatchSource,
}

#[derive(Deserialize)]
#[serde(rename = "StaticFieldExpr")]
struct StaticFieldWire {
    pub id: ExprId,
    pub class: String,
    pub field: String,
    pub span: Span,
}

#[derive(Serialize)]
#[serde(rename = "StaticFieldExpr")]
struct StaticFieldWireRef<'a> {
    id: &'a ExprId,
    class: &'a String,
    field: &'a String,
    span: &'a Span,
}

#[derive(Deserialize)]
#[serde(rename = "SelectExpr")]
struct SelectWire {
    pub id: ExprId,
    pub cases: Vec<SelectCase>,
    pub span: Span,
}

#[derive(Serialize)]
#[serde(rename = "SelectExpr")]
struct SelectWireRef<'a> {
    id: &'a ExprId,
    cases: &'a Vec<SelectCase>,
    span: &'a Span,
}

// The in-memory header is deliberately absent from this compatibility layer.
// Borrowed serialization adds no tree clone or per-node allocation.
impl ExprWire {
    fn serialize<S: serde::Serializer>(node: &Expr, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match &node.kind {
            ExprKind::Binary { data } => ExprWireRef::Binary(BinaryWireRef {
                id: &node.id,
                op: &data.op,
                lhs: &data.lhs,
                rhs: &data.rhs,
                span: &node.span,
            }),
            ExprKind::Unary { data } => ExprWireRef::Unary(UnaryWireRef {
                id: &node.id,
                op: &data.op,
                expr: &data.expr,
                span: &node.span,
            }),
            ExprKind::Call { data } => ExprWireRef::Call(CallWireRef {
                type_args: &data.type_args,
                id: &node.id,
                callee: &data.callee,
                args: &data.args,
                span: &node.span,
                spawn: &data.spawn,
            }),
            ExprKind::MethodCall { data } => ExprWireRef::MethodCall(MethodCallWireRef {
                id: &node.id,
                object: &data.object,
                method: &data.method,
                type_args: &data.type_args,
                args: &data.args,
                span: &node.span,
                spawn: &data.spawn,
                chain_start: &data.chain_start,
            }),
            ExprKind::StaticCall { data } => ExprWireRef::StaticCall(StaticCallWireRef {
                id: &node.id,
                class: &data.class,
                type_args: &data.type_args,
                method: &data.method,
                method_type_args: &data.method_type_args,
                args: &data.args,
                span: &node.span,
                method_span: &data.method_span,
                spawn: &data.spawn,
            }),
            ExprKind::New { data } => ExprWireRef::New(NewWireRef {
                id: &node.id,
                class_name: &data.class_name,
                type_args: &data.type_args,
                args: &data.args,
                span: &node.span,
            }),
            ExprKind::ObjectLiteral { data } => ExprWireRef::ObjectLiteral(ObjectLiteralWireRef {
                type_args: &data.type_args,
                id: &node.id,
                class: &data.class,
                fields: &data.fields,
                span: &node.span,
            }),
            ExprKind::Ternary { data } => ExprWireRef::Ternary(TernaryWireRef {
                id: &node.id,
                condition: &data.condition,
                then_expr: &data.then_expr,
                else_expr: &data.else_expr,
                span: &node.span,
            }),
            ExprKind::Range { data } => ExprWireRef::Range(RangeWireRef {
                id: &node.id,
                start: &data.start,
                end: &data.end,
                span: &node.span,
            }),
            ExprKind::Lambda { data } => ExprWireRef::Lambda(LambdaWireRef {
                id: &node.id,
                params: &data.params,
                return_type: &data.return_type,
                body: &data.body,
                span: &node.span,
            }),
            ExprKind::Match { data } => ExprWireRef::Match(MatchWireRef {
                block_arm_tail: &data.block_arm_tail,
                id: &node.id,
                scrutinee: &data.scrutinee,
                arms: &data.arms,
                span: &node.span,
                source: &data.source,
            }),
            ExprKind::StaticField { data } => ExprWireRef::StaticField(StaticFieldWireRef {
                id: &node.id,
                class: &data.class,
                field: &data.field,
                span: &node.span,
            }),
            ExprKind::Select { data } => ExprWireRef::Select(SelectWireRef {
                id: &node.id,
                cases: &data.cases,
                span: &node.span,
            }),
            ExprKind::Integer { value } => ExprWireRef::Integer(value, &node.span, &node.id),
            ExprKind::Char { value } => ExprWireRef::Char(value, &node.span, &node.id),
            ExprKind::Float { value } => ExprWireRef::Float(value, &node.span, &node.id),
            ExprKind::Bool { value } => ExprWireRef::Bool(value, &node.span, &node.id),
            ExprKind::String { value } => ExprWireRef::String(value, &node.span, &node.id),
            ExprKind::Var { name } => ExprWireRef::Var(name, &node.span, &node.id),
            ExprKind::FieldAccess { object, field } => {
                ExprWireRef::FieldAccess(object, field, &node.span, &node.id)
            }
            ExprKind::Print { expr, newline } => {
                ExprWireRef::Print(expr, newline, &node.span, &node.id)
            }
            ExprKind::TryPropagate { expr } => {
                ExprWireRef::TryPropagate(expr, &node.span, &node.id)
            }
            ExprKind::ArrayLiteral { elements } => {
                ExprWireRef::ArrayLiteral(elements, &node.span, &node.id)
            }
            ExprKind::Index { array, index } => {
                ExprWireRef::Index(array, index, &node.span, &node.id)
            }
        };
        wire.serialize(serializer)
    }
    #[expect(
        clippy::too_many_lines,
        reason = "The exhaustive compatibility mapping preserves each legacy variant and field order in one place"
    )]
    fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Expr, D::Error> {
        Ok(match <Self as Deserialize>::deserialize(deserializer)? {
            Self::Binary(BinaryWire {
                id,
                op,
                lhs,
                rhs,
                span,
            }) => Expr {
                span,
                id,
                kind: ExprKind::Binary {
                    data: Box::new(BinaryExpr { op, lhs, rhs }),
                },
            },
            Self::Unary(UnaryWire { id, op, expr, span }) => Expr {
                span,
                id,
                kind: ExprKind::Unary {
                    data: Box::new(UnaryExpr { op, expr }),
                },
            },
            Self::Call(CallWire {
                type_args,
                id,
                callee,
                args,
                span,
                spawn,
            }) => Expr {
                span,
                id,
                kind: ExprKind::Call {
                    data: Box::new(CallExpr {
                        type_args,
                        callee,
                        args,
                        spawn,
                    }),
                },
            },
            Self::MethodCall(MethodCallWire {
                id,
                object,
                method,
                type_args,
                args,
                span,
                spawn,
                chain_start,
            }) => Expr {
                span,
                id,
                kind: ExprKind::MethodCall {
                    data: Box::new(MethodCallExpr {
                        object,
                        method,
                        type_args,
                        args,
                        spawn,
                        chain_start,
                    }),
                },
            },
            Self::StaticCall(StaticCallWire {
                id,
                class,
                type_args,
                method,
                method_type_args,
                args,
                span,
                method_span,
                spawn,
            }) => Expr {
                span,
                id,
                kind: ExprKind::StaticCall {
                    data: Box::new(StaticCallExpr {
                        class,
                        type_args,
                        method,
                        method_type_args,
                        args,
                        method_span,
                        spawn,
                    }),
                },
            },
            Self::New(NewWire {
                id,
                class_name,
                type_args,
                args,
                span,
            }) => Expr {
                span,
                id,
                kind: ExprKind::New {
                    data: Box::new(NewExpr {
                        class_name,
                        type_args,
                        args,
                    }),
                },
            },
            Self::ObjectLiteral(ObjectLiteralWire {
                type_args,
                id,
                class,
                fields,
                span,
            }) => Expr {
                span,
                id,
                kind: ExprKind::ObjectLiteral {
                    data: Box::new(ObjectLiteralExpr {
                        type_args,
                        class,
                        fields,
                    }),
                },
            },
            Self::Ternary(TernaryWire {
                id,
                condition,
                then_expr,
                else_expr,
                span,
            }) => Expr {
                span,
                id,
                kind: ExprKind::Ternary {
                    data: Box::new(TernaryExpr {
                        condition,
                        then_expr,
                        else_expr,
                    }),
                },
            },
            Self::Range(RangeWire {
                id,
                start,
                end,
                span,
            }) => Expr {
                span,
                id,
                kind: ExprKind::Range {
                    data: Box::new(RangeExpr { start, end }),
                },
            },
            Self::Lambda(LambdaWire {
                id,
                params,
                return_type,
                body,
                span,
            }) => Expr {
                span,
                id,
                kind: ExprKind::Lambda {
                    data: Box::new(LambdaExpr {
                        params,
                        return_type,
                        body,
                    }),
                },
            },
            Self::Match(MatchWire {
                block_arm_tail,
                id,
                scrutinee,
                arms,
                span,
                source,
            }) => Expr {
                span,
                id,
                kind: ExprKind::Match {
                    data: Box::new(MatchExpr {
                        block_arm_tail,
                        scrutinee,
                        arms,
                        source,
                    }),
                },
            },
            Self::StaticField(StaticFieldWire {
                id,
                class,
                field,
                span,
            }) => Expr {
                span,
                id,
                kind: ExprKind::StaticField {
                    data: StaticFieldExpr { class, field },
                },
            },
            Self::Select(SelectWire { id, cases, span }) => Expr {
                span,
                id,
                kind: ExprKind::Select {
                    data: SelectExpr { cases },
                },
            },
            Self::Integer(value, span, id) => Expr {
                span,
                id,
                kind: ExprKind::Integer { value },
            },
            Self::Char(value, span, id) => Expr {
                span,
                id,
                kind: ExprKind::Char { value },
            },
            Self::Float(value, span, id) => Expr {
                span,
                id,
                kind: ExprKind::Float { value },
            },
            Self::Bool(value, span, id) => Expr {
                span,
                id,
                kind: ExprKind::Bool { value },
            },
            Self::String(value, span, id) => Expr {
                span,
                id,
                kind: ExprKind::String { value },
            },
            Self::Var(name, span, id) => Expr {
                span,
                id,
                kind: ExprKind::Var { name },
            },
            Self::FieldAccess(object, field, span, id) => Expr {
                span,
                id,
                kind: ExprKind::FieldAccess { object, field },
            },
            Self::Print(expr, newline, span, id) => Expr {
                span,
                id,
                kind: ExprKind::Print { expr, newline },
            },
            Self::TryPropagate(expr, span, id) => Expr {
                span,
                id,
                kind: ExprKind::TryPropagate { expr },
            },
            Self::ArrayLiteral(elements, span, id) => Expr {
                span,
                id,
                kind: ExprKind::ArrayLiteral { elements },
            },
            Self::Index(array, index, span, id) => Expr {
                span,
                id,
                kind: ExprKind::Index { array, index },
            },
        })
    }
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

// Backend declaration artifacts also persist detached, typed lambda nodes.
impl Serialize for Expr<LambdaExpr> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        LambdaWireRef {
            id: &self.id,
            params: &self.kind.params,
            return_type: &self.kind.return_type,
            body: &self.kind.body,
            span: &self.span,
        }
        .serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for Expr<LambdaExpr> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let LambdaWire {
            id,
            params,
            return_type,
            body,
            span,
        } = LambdaWire::deserialize(deserializer)?;
        Ok(Self {
            id,
            span,
            kind: LambdaExpr {
                params,
                return_type,
                body,
            },
        })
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
                let mut expr = Expr {
                    kind: ExprKind::Integer { value: 42 },
                    span: Span::dummy(),
                    id: ExprId::fresh(),
                };
                for _ in 0..8_000 {
                    expr = Expr {
                        kind: ExprKind::Print {
                            expr: Box::new(expr),
                            newline: false,
                        },
                        span: Span::dummy(),
                        id: ExprId::fresh(),
                    };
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
        let leaf = |value| Expr {
            kind: ExprKind::Integer { value },
            span,
            id: ExprId::fresh(),
        };
        let block = || Block {
            id: crate::parser::ast::BodyId::fresh(),
            stmts: vec![Stmt::Break(span)],
            span,
        };
        let roots = [
            Expr {
                kind: ExprKind::Match {
                    data: Box::new(MatchExpr {
                        block_arm_tail: false,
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
                        source: MatchSource::Match,
                    }),
                },
                span,
                id: ExprId::fresh(),
            },
            Expr {
                kind: ExprKind::Select {
                    data: SelectExpr {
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
                    },
                },
                span,
                id: ExprId::fresh(),
            },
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
                    super::super::ownership::NodeRef::Expr(Expr {
                        kind: ExprKind::Integer { value },
                        ..
                    }) => *value,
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
                        Expr {
                            kind: ExprKind::Call { data: call },
                            ..
                        } => call.spawn,
                        Expr {
                            kind: ExprKind::MethodCall { data: call },
                            ..
                        } => call.spawn,
                        Expr {
                            kind: ExprKind::StaticCall { data: call },
                            ..
                        } => call.spawn,
                        other => panic!("wrong task-start shape: {other:?}"),
                    }
                    .expect("a task-start span must survive the wire");
                    assert_eq!(&source[spawn.start..spawn.end], "spawn");
                }
                Stmt::Expr(ExprStmt {
                    expr:
                        Expr {
                            kind: ExprKind::Select { data: select },
                            ..
                        },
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
    fn flat_wire_roundtrips_method_type_arguments() {
        use crate::lexer::Lexer;
        use crate::parser::Parser;
        let source =
            "fn main() { let a = w.wrap<Array<String>>([]); let b = Box<i64>::of<bool>(true); }";
        let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function")
        };
        let mut seen = Vec::new();
        for original in &function.body.stmts {
            let wire = serde_json::to_vec(original).unwrap();
            let restored: Stmt = serde_json::from_slice(&wire).unwrap();
            assert_eq!(format!("{original:?}"), format!("{restored:?}"));
            let Stmt::Let(binding) = &restored else {
                panic!("expected let")
            };
            seen.push(match &binding.init.kind {
                ExprKind::MethodCall { data } => data.type_args.clone(),
                ExprKind::StaticCall { data } => data.method_type_args.clone(),
                other => panic!("wrong call shape: {other:?}"),
            });
        }
        assert_eq!(
            seen,
            [
                vec![Type::Generic("Array".into(), vec![Type::String])],
                vec![Type::Bool]
            ]
        );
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
            let expr = Expr {
                kind: ExprKind::Float {
                    value: f64::from_bits(bits),
                },
                span: Span::dummy(),
                id: ExprId::fresh(),
            };
            let restored: Expr =
                serde_json::from_slice(&serde_json::to_vec(&expr).unwrap()).unwrap();
            let Expr {
                kind: ExprKind::Float { value },
                ..
            } = &restored
            else {
                panic!("float variant changed")
            };
            assert_eq!(value.to_bits(), bits);
        }
    }

    #[test]
    fn flat_wire_rejects_invalid_edges_without_panicking() {
        let bad = FlatSyntax {
            nodes: vec![Record {
                shell: Shell::Expr(Expr {
                    kind: ExprKind::Print {
                        expr: Box::new(Expr {
                            kind: ExprKind::Integer { value: 0 },
                            span: Span::dummy(),
                            id: ExprId::fresh(),
                        }),
                        newline: false,
                    },
                    span: Span::dummy(),
                    id: ExprId::fresh(),
                }),
                children: vec![0],
            }],
        };
        assert!(bad.restore().is_err());
    }
}
