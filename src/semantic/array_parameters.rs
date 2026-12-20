//! Infer one concrete signature per local function before bodies are offloaded.
//! Calls forwarding an omitted Array parameter impose equality. A concrete
//! argument supplies the component's candidate. Normal checking validates every
//! call and the body against that signature, including conflicting candidates.
use super::builtin_constructors::BuiltinConstructor;
use super::builtin_types::BuiltinTypeId as B;
use super::field_writes::{BodyRef, for_each_body};
use super::scopes::Scopes;
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

// An index removes one dimension and an array literal adds one. Keep this
// offset on edges, so neither nested expressions nor forwarding chains need
// to construct intermediate type trees. Only final signatures own a copy.
struct Base {
    // Method lookup uses the canonical head. Signatures retain the source
    // spelling so an alias cannot silently become a different declaration.
    ty: Type,
    spelling: Option<String>,
}

#[derive(Clone)]
struct Shape {
    base: Rc<Base>,
    depth: usize,
}

impl Shape {
    fn shifted(&self, delta: isize) -> Option<Self> {
        Some(Self {
            base: self.base.clone(),
            depth: self.depth.checked_add_signed(delta)?,
        })
    }

    fn signature(&self, name: &str) -> Type {
        let mut ty = self.base.ty.clone();
        if let Type::Generic(base, _) = &mut ty
            && let Some(name) = &self.base.spelling
        {
            base.clone_from(name);
        }
        for _ in 1..self.depth {
            ty = Type::Array(Box::new(ty));
        }
        Type::Generic(name.to_owned(), vec![ty])
    }
}

#[derive(Clone)]
enum Value {
    Slot(usize, isize),
    Known(Shape),
}

impl Value {
    fn declared(mut ty: &Type, names: &CollectionNames) -> Self {
        let mut depth = 0;
        while let Some(t) = element(ty, names) {
            ty = t;
            depth += 1;
        }
        Self::known(ty.clone(), depth, names)
    }

    fn known(mut ty: Type, depth: usize, names: &CollectionNames) -> Self {
        let mut spelling = None;
        if let Type::Generic(n, _) = &mut ty
            && let Some(id @ (B::Map | B::FrozenMap)) = collection(n, names)
            && n != id.source_name()
        {
            spelling = Some(std::mem::replace(n, id.source_name().into()));
        }
        Self::Known(Shape {
            base: Rc::new(Base { ty, spelling }),
            depth,
        })
    }

    fn shifted(self, delta: isize) -> Option<Self> {
        match self {
            Self::Slot(id, d) => Some(Self::Slot(id, d + delta)),
            Self::Known(t) => t.shifted(delta).map(Self::Known),
        }
    }
}

#[derive(Default)]
struct Slot {
    links: Vec<(usize, isize)>,
    methods: Vec<PendingMethod>,
    shape: Option<Shape>,
}

// Projected slots can denote either a scalar or another Array. Resolve
// each method once, when the receiver acquires a concrete witness.
struct PendingMethod {
    delta: isize,
    method: String,
    arity: usize,
    output: usize,
}

#[derive(Default)]
struct CollectionNames {
    imports: HashMap<String, B>,
    methods: HashMap<String, HashMap<String, (usize, Value)>>,
}

fn collection(name: &str, names: &CollectionNames) -> Option<B> {
    standard_collection(name).or_else(|| names.imports.get(name).copied())
}

fn standard_collection(name: &str) -> Option<B> {
    match name {
        "std::collections::Array" => Some(B::Array),
        "std::collections::Map" => Some(B::Map),
        "std::collections::FrozenMap" => Some(B::FrozenMap),
        _ => None,
    }
}

fn collection_names(program: &Program) -> CollectionNames {
    let mut names = HashMap::new();
    for import in &program.imports {
        if import.path == "std::collections" {
            if import.alias.is_none() {
                for id in [B::Array, B::Map] {
                    names.insert(id.source_name().into(), id);
                }
            }
            let module = import.alias.as_deref().unwrap_or("collections");
            for id in [B::Array, B::Map, B::FrozenMap] {
                names.insert(format!("{module}::{}", id.source_name()), id);
            }
        } else if let Some(id) = standard_collection(&import.path) {
            names.insert(
                import
                    .alias
                    .as_deref()
                    .unwrap_or(id.source_name())
                    .to_owned(),
                id,
            );
        }
    }
    let mut index = CollectionNames {
        imports: names,
        ..Default::default()
    };
    for class in super::field_writes::classes(program) {
        if class.abi_storage.is_none() {
            index.imports.remove(&class.name);
        }
    }
    index
}

fn element<'a>(ty: &'a Type, names: &CollectionNames) -> Option<&'a Type> {
    match ty {
        Type::Array(t) => Some(t),
        Type::Generic(name, args) if collection(name, names) == Some(B::Array) => args.first(),
        _ => None,
    }
}

fn constrain(slots: &mut [Slot], id: usize, value: Option<Value>) {
    match value {
        Some(Value::Slot(other, delta)) => {
            slots[id].links.push((other, -delta));
            slots[other].links.push((id, delta));
        }
        Some(Value::Known(t)) if t.depth > 0 && slots[id].shape.is_none() => {
            slots[id].shape = Some(t);
        }
        _ => {}
    }
}

pub(crate) fn infer(program: &mut Program) {
    let mut names = collection_names(program);
    let mut slots = Vec::new();
    let mut by_param = HashMap::new();
    let mut targets = HashMap::new();
    let mut results = HashMap::new();
    for item in &mut program.items {
        let Item::Function(f) = item else { continue };
        let declared = std::cell::OnceCell::new();
        let omitted = |ty: &Type| {
            matches!(ty, Type::Named(n) if collection(n, &names)==Some(B::Array)
            && !declared.get_or_init(|| f.type_params.iter().collect::<HashSet<_>>()).contains(n))
        };
        if omitted(&f.return_type) {
            f.modifiers.insert(Modifiers::INFERRED_ARRAY);
            results.insert(f.body.id, slots.len());
            slots.push(Slot::default());
        }
        let mut parameters = Vec::new();
        for (i, p) in f.params.iter().enumerate() {
            if omitted(&p.ty) {
                by_param.insert(p.span, slots.len());
                parameters.resize(i + 1, None);
                parameters[i] = Some(slots.len());
                slots.push(Slot::default());
            }
        }
        if !parameters.is_empty() {
            f.modifiers.insert(Modifiers::INFERRED_ARRAY);
            targets.insert(f.name.clone(), parameters);
        }
    }
    if slots.is_empty() {
        return;
    }
    for class in super::field_writes::classes(program).filter(|c| c.type_params.is_empty()) {
        let methods = class
            .methods
            .iter()
            .filter(|m| !m.is_static())
            .map(|m| {
                (
                    m.name.clone(),
                    (m.params.len(), Value::declared(&m.return_type, &names)),
                )
            })
            .collect();
        names.methods.insert(class.name.clone(), methods);
    }
    collect_constraints(program, &mut slots, &by_param, &targets, &results, &names);
    // Preserve source order among equally direct witnesses, so later
    // conflicting calls are diagnosed against the first concrete call.
    let mut work: VecDeque<_> = slots
        .iter()
        .enumerate()
        .filter_map(|(id, slot)| slot.shape.as_ref().map(|_| id))
        .collect();
    while let Some(id) = work.pop_front() {
        for edge in std::mem::take(&mut slots[id].methods) {
            #[cfg(test)]
            METHODS.with(|c| c.set(c.get() + 1));
            if slots[edge.output].shape.is_none()
                && let Some(receiver) = slots[id].shape.as_ref().and_then(|s| s.shifted(edge.delta))
                && let Some(Value::Known(shape)) =
                    resolved_method(Value::Known(receiver), &edge.method, edge.arity, &names)
                        .and_then(|v| v.shifted(1))
            {
                slots[edge.output].shape = Some(shape);
                work.push_back(edge.output);
            }
        }
        for (next, delta) in std::mem::take(&mut slots[id].links) {
            #[cfg(test)]
            LINKS.with(|c| c.set(c.get() + 1));
            if slots[next].shape.is_none()
                && let Some(shape) = slots[id].shape.as_ref().and_then(|t| t.shifted(delta))
                && shape.depth > 0
            {
                slots[next].shape = Some(shape);
                work.push_back(next);
            }
        }
    }
    for item in &mut program.items {
        let Item::Function(f) = item else { continue };
        if let Some(&index) = results.get(&f.body.id)
            && let Some(t) = &slots[index].shape
            && let Type::Named(name) = &f.return_type
        {
            f.return_type = t.signature(name);
        }
        for param in &mut f.params {
            if let Some(&index) = by_param.get(&param.span)
                && let Some(t) = &slots[index].shape
                && let Type::Named(name) = &param.ty
            {
                param.ty = t.signature(name);
            }
        }
    }
}

fn method_result(
    receiver: Value,
    call: &MethodCallExpr,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    if let Value::Slot(id, delta) = receiver
        && delta < 0
    {
        // As with conditional joins, reserve one dimension for scalar results.
        let output = slots.len();
        slots.push(Slot::default());
        slots[id].methods.push(PendingMethod {
            delta,
            method: call.method.as_str().to_owned(),
            arity: call.args.len(),
            output,
        });
        return Some(Value::Slot(output, -1));
    }
    resolved_method(receiver, call.method.as_str(), call.args.len(), names)
}

fn resolved_method(
    receiver: Value,
    method: &str,
    arity: usize,
    names: &CollectionNames,
) -> Option<Value> {
    use super::intrinsics::{self, IntrinsicReturn};
    match &receiver {
        Value::Known(shape) if shape.depth == 0 => {
            use intrinsics::{AdtMethod as A, Lookup};
            let ty = &shape.base.ty;
            if let Type::Named(owner) = ty
                && let Some(methods) = names.methods.get(owner)
            {
                let (expected, result) = methods.get(method)?;
                return (*expected == arity).then(|| result.clone());
            }
            match intrinsics::lookup(ty, method) {
                Lookup::Intrinsic(signature) if signature.arity == arity => {
                    let IntrinsicReturn::Fixed(result) = signature.ret else {
                        return None;
                    };
                    Some(Value::declared(&result, names))
                }
                Lookup::Adt(op) if op.arity() == arity => {
                    let args = super::builtin_types::resolve(ty)?.args;
                    match op {
                        A::Unwrap | A::Expect | A::UnwrapOr => {
                            Some(Value::declared(args.first()?, names))
                        }
                        A::UnwrapErr => Some(Value::declared(args.get(1)?, names)),
                        A::IsSome | A::IsNone | A::IsOk | A::IsErr => {
                            Some(Value::declared(&Type::Bool, names))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => match (method, arity) {
            ("slice", 2) | ("concat", 1) => Some(receiver),
            ("index_of", 1) => Some(Value::declared(&B::Option.apply(vec![Type::I64]), names)),
            ("len", 0) => Some(Value::declared(&Type::I64, names)),
            ("to_string", 0) | ("join", 1) => Some(Value::declared(&Type::String, names)),
            ("contains" | "content_equals", 1) | ("is_empty", 0) => {
                Some(Value::declared(&Type::Bool, names))
            }
            _ => None,
        },
    }
}

// A slot represents at least one Array dimension. For a conditional
// expression use an extra dimension internally, then remove it on use.
// This lets scalar branches and arrays with unresolved elements share the
// same equality constraints. The checker still validates all branches.
fn joined_value(
    slots: &mut Vec<Slot>,
    members: impl IntoIterator<Item = Option<Value>>,
    array: bool,
) -> Value {
    let id = slots.len();
    slots.push(Slot::default());
    for value in members {
        constrain(slots, id, value.and_then(|v| v.shifted(1)));
    }
    Value::Slot(id, if array { 0 } else { -1 })
}

fn join_children(expr: &Expr, slots: &mut Vec<Slot>, values: &mut HashMap<ExprId, Value>) -> Value {
    match &expr.kind {
        ExprKind::ArrayLiteral { elements } => {
            joined_value(slots, elements.iter().map(|e| values.remove(&e.id())), true)
        }
        ExprKind::Ternary { data } => joined_value(
            slots,
            [
                values.remove(&data.then_expr.id()),
                values.remove(&data.else_expr.id()),
            ],
            false,
        ),
        ExprKind::Match { data } => joined_value(
            slots,
            data.arms.iter().map(|arm| match &arm.body {
                MatchBody::Expr(e) => values.remove(&e.id()),
                MatchBody::Block(b) => match b.stmts.last() {
                    Some(Stmt::Expr(s)) => values.remove(&s.expr.id()),
                    _ => None,
                },
            }),
            false,
        ),
        _ => unreachable!("joined expression"),
    }
}

fn constructor_result(
    call: &StaticCallExpr,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
    values: &mut HashMap<ExprId, Value>,
) -> Option<Value> {
    use super::intrinsics::StorageFlow;
    if call.spawn.is_some() {
        return None;
    }
    let owner = collection(&call.class, names)?;
    if owner != B::Array {
        let constructor = BuiltinConstructor::lookup(Some(owner), &call.method)?;
        if call.args.len() != constructor.arity()
            || call.type_args.len() != constructor.type_arity()
        {
            return None;
        }
        return Some(Value::known(
            Type::Generic(call.class.clone(), call.type_args.clone()),
            0,
            names,
        ));
    }
    let flow = crate::stdlib_schema::array_storage_flow(&call.method, call.args.len(), true)?;
    if let [element] = call.type_args.as_slice() {
        return Value::declared(element, names).shifted(1);
    }
    let seed = match flow {
        StorageFlow::Empty => None,
        StorageFlow::ArgumentToResult(i) => values.remove(&call.args[i].expr.id()),
        _ => return None,
    };
    Some(joined_value(slots, [seed], true))
}

fn collect_constraints(
    program: &Program,
    slots: &mut Vec<Slot>,
    by_param: &HashMap<crate::diagnostics::Span, usize>,
    targets: &HashMap<String, Vec<Option<usize>>>,
    results: &HashMap<BodyId, usize>,
    names: &CollectionNames,
) {
    let returns: HashMap<_, _> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Function(f) => Some((
                f.name.as_str(),
                f.type_params.is_empty().then(|| {
                    results
                        .get(&f.body.id)
                        .map(|&id| Value::Slot(id, 0))
                        .unwrap_or_else(|| Value::declared(&f.return_type, names))
                }),
            )),
            _ => None,
        })
        .collect();
    for_each_body(program, |body, _, params, generics| {
        let mut scopes = Scopes::with_frame(params.iter().map(|p| {
            let value = by_param
                .get(&p.span)
                .map(|&id| Value::Slot(id, 0))
                .or_else(|| generics.is_empty().then(|| Value::declared(&p.ty, names)));
            (p.name.clone(), value)
        }));
        let mut values = HashMap::new();
        let result = match body {
            BodyRef::Block(b) => results.get(&b.id).map(|&id| (id, b.stmts.last())),
            _ => None,
        };
        let mut lambda_depth = 0;
        let root = match body {
            BodyRef::Block(b) => AstEvent::Block(b),
            BodyRef::Initializer(e) => AstEvent::Expr(e),
        };
        for event in AstWalk::new(root) {
            #[cfg(test)]
            EVENTS.with(|c| c.set(c.get() + 1));
            match event {
                AstEvent::EnterScope => scopes.push(),
                AstEvent::ExitScope => scopes.pop(),
                AstEvent::Bind(name) => scopes.insert(name.to_owned(), None),
                AstEvent::Lambda(_) => lambda_depth += 1,
                AstEvent::ExitStmt(stmt)
                    if lambda_depth == 0
                        && result.is_some()
                        && matches!(stmt, Stmt::Return(_) | Stmt::Expr(_)) =>
                {
                    let (id, last) = result.expect("inferred function result");
                    let value = match stmt {
                        Stmt::Return(ret) => ret.value.as_ref(),
                        Stmt::Expr(e) if last.is_some_and(|s| std::ptr::eq(s, stmt)) => {
                            Some(&e.expr)
                        }
                        _ => None,
                    };
                    if let Some(e) = value {
                        constrain(slots, id, values.remove(&e.id()));
                    }
                }
                AstEvent::ExitStmt(Stmt::Let(binding)) => {
                    let value = binding
                        .ty
                        .as_ref()
                        .filter(|_| generics.is_empty())
                        .map(|t| Value::declared(t, names))
                        .or_else(|| values.remove(&binding.init.id()));
                    scopes.insert(binding.name.clone(), value);
                }
                AstEvent::ExitExpr(expr) => {
                    let ty = match &expr.kind {
                        ExprKind::Lambda { .. } => {
                            lambda_depth -= 1;
                            continue;
                        }
                        ExprKind::Unary { data } => {
                            if let Some(v) = values.remove(&data.expr.id()) {
                                values.insert(expr.id(), v);
                            }
                            continue;
                        }
                        ExprKind::Index { array, .. } => {
                            if let Some(v) = values.remove(&array.id()).and_then(|v| v.shifted(-1))
                            {
                                values.insert(expr.id(), v);
                            }
                            continue;
                        }
                        ExprKind::MethodCall { data }
                            if data.method.as_str() == "push" && data.args.len() == 1 =>
                        {
                            if let Some(Value::Slot(id, 0)) = values.remove(&data.object.id()) {
                                let value = values
                                    .remove(&data.args[0].expr.id())
                                    .and_then(|v| v.shifted(1));
                                constrain(slots, id, value);
                            }
                            continue;
                        }
                        ExprKind::Integer { .. } => Type::I64,
                        ExprKind::Bool { .. } => Type::Bool,
                        ExprKind::Char { .. } => Type::Char,
                        ExprKind::Float { .. } => Type::F64,
                        ExprKind::String { .. } => Type::String,
                        ExprKind::Var { name } => {
                            if let Some(Some(v)) = scopes.get(name) {
                                values.insert(expr.id(), v.clone());
                            }
                            continue;
                        }
                        ExprKind::New { data } if data.type_args.is_empty() => {
                            Type::Named(data.class_name.clone())
                        }
                        ExprKind::Binary { data } => match data.op {
                            BinOp::Eq
                            | BinOp::Ne
                            | BinOp::Lt
                            | BinOp::Le
                            | BinOp::Gt
                            | BinOp::Ge
                            | BinOp::And
                            | BinOp::Or => Type::Bool,
                            _ => {
                                if let Some(v) = values
                                    .remove(&data.lhs.id())
                                    .or_else(|| values.remove(&data.rhs.id()))
                                {
                                    values.insert(expr.id(), v);
                                }
                                continue;
                            }
                        },
                        ExprKind::MethodCall { data } if data.spawn.is_none() => {
                            if let Some(v) = values.remove(&data.object.id())
                                && let Some(result) = method_result(v, data, names, slots)
                            {
                                values.insert(expr.id(), result);
                            }
                            continue;
                        }
                        ExprKind::StaticCall { data } => {
                            if let Some(v) = constructor_result(data, names, slots, &mut values) {
                                values.insert(expr.id(), v);
                            }
                            continue;
                        }
                        ExprKind::ArrayLiteral { .. }
                        | ExprKind::Ternary { .. }
                        | ExprKind::Match { .. } => {
                            let v = join_children(expr, slots, &mut values);
                            values.insert(expr.id(), v);
                            continue;
                        }
                        ExprKind::Call { data } if scopes.get(&data.callee).is_none() => {
                            #[cfg(test)]
                            NAME_BYTES.with(|c| c.set(c.get() + data.callee.len()));
                            if let Some(parameters) = targets.get(data.callee.as_str()) {
                                for (slot, arg) in parameters.iter().zip(&data.args) {
                                    if let Some(id) = slot {
                                        constrain(slots, *id, values.remove(&arg.expr.id()));
                                    }
                                }
                            }
                            if data.spawn.is_none() {
                                let result = match returns.get(data.callee.as_str()) {
                                    Some(declared) => declared.clone(),
                                    None => super::intrinsics::FreeBuiltin::from_name(&data.callee)
                                        .map(|f| Value::declared(&f.result(), names)),
                                };
                                if let Some(v) = result {
                                    values.insert(expr.id(), v);
                                }
                            }
                            continue;
                        }
                        _ => continue,
                    };
                    values.insert(expr.id(), Value::known(ty, 0, names));
                }
                _ => {}
            }
        }
    });
}

#[cfg(test)]
thread_local! {
    static METHODS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static NAME_BYTES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static EVENTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static LINKS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}

#[test]
fn inferred_array_forwarding_scales_and_handles_cycles() {
    use crate::lexer::Lexer;
    use crate::parser::Parser;
    for n in [16, 64, 256] {
        let mut source =
            String::from("import std::collections::Array; fn main(){ forward0([true]); }");
        for i in 0..n {
            source.push_str(&format!(
                "fn forward{i}(a:Array) {{forward{}(a);forward0(a);}}",
                (i + 1) % n
            ));
        }
        EVENTS.set(0);
        LINKS.set(0);
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        for item in &program.items[1..] {
            let Item::Function(f) = item else {
                panic!("expected function")
            };
            assert!(matches!(&f.params[0].ty,Type::Generic(_,args) if args == &[Type::Bool]));
        }
        assert_eq!(LINKS.get(), 4 * n + 2);
        assert!(EVENTS.get() <= 32 * n + 32);
        println!(
            "array_parameters={n} events={} links={}",
            EVENTS.get(),
            LINKS.get()
        );
    }
}

#[test]
fn inferred_array_forwarding_hashes_one_name_per_call() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let name = "x".repeat(n);
        let params = (0..n)
            .map(|i| format!("a{i}:Array"))
            .collect::<Vec<_>>()
            .join(",");
        let args = vec!["[1]"; n].join(",");
        let src = format!(
            "import std::collections::Array;fn {name}({params}){{}}fn main(){{{name}({args});}}"
        );
        NAME_BYTES.set(0);
        LINKS.set(0);
        let (p, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Function(f) = &p.items[0] else {
            panic!("function")
        };
        assert!(
            f.params
                .iter()
                .all(|p| matches!(&p.ty, Type::Generic(_,ts) if ts == &[Type::I64]))
        );
        assert_eq!(NAME_BYTES.get(), n);
        assert_eq!(LINKS.get(), 2 * n);
        println!(
            "arity={n} target_name_bytes={} links={}",
            NAME_BYTES.get(),
            LINKS.get()
        );
    }
}

#[test]
fn inferred_array_forwarding_resolves_each_pending_method_once() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let mut source =
            String::from("import std::collections::Array; fn take(a:Array){} fn relay(xs:Array){");
        source.push_str(&r#"take(xs[0].split(" "));"#.repeat(n));
        source.push_str(r#"}fn main(){relay(["a b"]);}"#);
        METHODS.set(0);
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Function(f) = &program.items[0] else {
            panic!("function")
        };
        assert!(matches!(&f.params[0].ty,Type::Generic(_,args) if args == &[Type::String]));
        assert_eq!(METHODS.get(), n);
        println!("pending_methods={n} evaluations={}", METHODS.get());
    }
}

#[test]
fn inferred_array_search_evidence_preserves_result_types() {
    use crate::{lexer::Lexer, parser::Parser};
    let index = B::Option.apply(vec![Type::I64]);
    for (decl, body, ty) in [
        ("", "let a=[1];test([a.index_of(1)]);", Some(index.clone())),
        (
            "",
            "let a=[1];test([a.index_of(1).unwrap()]);",
            Some(Type::I64),
        ),
        (
            "",
            r#"let a=["s"];let i=a.index_of("s");test([i]);"#,
            Some(index.clone()),
        ),
        (
            "",
            r#"let a=["s"];let i=a.index_of("s").unwrap();test([i]);"#,
            Some(Type::I64),
        ),
        (
            "fn relay(xs:Array){test([xs[0].index_of(1)]);}",
            "relay([[1]]);",
            Some(index.clone()),
        ),
        (
            "fn row()->Array{[1]}",
            "test([row().index_of(1).unwrap()]);",
            Some(Type::I64),
        ),
        (
            "",
            "let a=[1];test([[a.index_of(1)]]);",
            Some(Type::Array(Box::new(index))),
        ),
        ("", "let a=[1];test([a.index_of()]);", None),
        (
            "class C{pub fn index_of(self,n:i64)->String{\"ok\"}}",
            "test([new C().index_of(1)]);",
            Some(Type::String),
        ),
        ("", "", None),
    ] {
        let src = format!(
            "import std::collections::Array;fn test(xs:Array){{println(xs.len());}}{decl}fn main(){{{body}}}"
        );
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src}: {errors:?}");
        let Item::Function(f) = &program.items[0] else {
            panic!("test")
        };
        assert!(f.inferred_array());
        let expected = ty.map_or_else(
            || Type::Named("Array".into()),
            |t| Type::Generic("Array".into(), vec![t]),
        );
        assert_eq!(f.params[0].ty, expected, "{src}");
    }
}
