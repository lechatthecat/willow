//! Infer one concrete signature per local function before bodies are offloaded.
//! Calls forwarding an omitted Array parameter impose equality. A concrete
//! argument supplies the component's candidate. Normal checking validates every
//! call and the body against that signature, including conflicting candidates.
mod constraint_flow;
mod constraint_values;
use constraint_flow::{
    apply_parameters, array_relation, binary_value, collect_constraints, collection,
    collection_names, composite, composite_shape, concrete, connect_components, connect_payloads,
    constrain, constructor_result, declared_callable, element, empty_option, function_value,
    index_members, indexed, infer_constructor, inferred_result, join_children, link_value,
    method_constraints, pattern_source, pattern_values, projected, resolved_method, seed,
    signature_of, static_field,
};

use super::builtin_constructors::BuiltinConstructor;
use super::builtin_types::BuiltinTypeId as B;
use super::field_writes::{BodyRef, for_each_body};
use super::intrinsics::{AdtMethod, FreeBuiltin};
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
    payload: Option<Shape>,
    parts: Vec<Shape>,
}

#[derive(Clone)]
struct Shape {
    literal: bool,
    base: Rc<Base>,
    depth: usize,
}

pub(super) fn is_integer_literal(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr {
            kind: ExprKind::Integer { .. },
            ..
        }
    ) || matches!(expr, Expr { kind: ExprKind::Unary { data: unary },   .. } if unary.op == UnaryOp::Neg
                    && matches!(unary.expr, Expr { kind: ExprKind::Integer { .. }, .. }))
}
#[derive(Clone)]
enum Value {
    Slot(usize, isize),
    Known(Shape),
}

#[derive(Default)]
struct Slot {
    // Delta at which this value is a function. Array construction and
    // projection change the delta without copying the signature.
    callable: Option<(isize, Rc<ClosureSignature>)>,
    // Element depth and original constructor for nested callable components.
    // Joins and projections share the same part slots as the constructor.
    aggregate: Option<Value>,
    // Constructors and intrinsic transforms establish a wrapper head
    // before the payload is concrete. Keep its origin and selection depth.
    variant: Option<(usize, isize, B)>,
    // Identity error propagation is a fallback. A concrete source
    // error may implement Into for a different enclosing error type.
    error_default: Option<Shape>,
    bound: bool,
    // Evidence available when this expression is constructed, before later
    // reverse constraints can connect unknown parameters or method results.
    grounded: bool,
    // Additional guaranteed dimensions above the one used by every slot.
    // A join adds a synthetic dimension even for scalar alternatives.
    nested: usize,
    incoming: Vec<Value>,
    composite: Option<Composite>,
    dependents: Vec<usize>,
    missing: usize,
    derived: Option<(usize, usize)>,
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

type MethodCache = std::cell::RefCell<
    HashMap<(*const Base, usize, bool, String, usize), (Rc<Base>, Option<Value>)>,
>;
type FixedComponents = std::cell::RefCell<HashMap<*const Base, (Rc<Base>, Value)>>;
#[derive(Default)]
struct CollectionNames {
    projections: MethodCache,
    // Each mapped variant has one payload slot, shared by all uses.
    transform_payloads: std::cell::RefCell<HashMap<(usize, bool), usize>>,
    fixed_components: FixedComponents,
    callables: std::cell::RefCell<HashMap<*const Base, DeclaredSignature>>,
    signature_pairs: SignaturePairs,
    component_pairs: std::cell::RefCell<HashSet<(usize, usize)>>,
    component_types: std::cell::RefCell<HashMap<(usize, *const Base), Rc<Base>>>,
    imports: HashMap<String, B>,
    array_name: Option<String>,
    members: HashMap<String, Members>,
    // Intern a method name once, independently of the number of arguments.
    next_parameter: usize,
    parameters: HashMap<String, Vec<String>>,
    inherited: std::cell::RefCell<HashMap<(String, String), Option<String>>>,
}

struct Members {
    bases: Vec<String>,
    params: HashMap<String, usize>,
    types: HashMap<String, (usize, Type)>,
}

// A deferred receiver can still be either standard ADT. The context
// edge checks the actual head when it becomes known.

enum Transform {
    // All intrinsic transforms keep their receiver's ADT head. Validate
    // reverse constraints against that head independently of payloads.
    Result(AdtMethod, Value),
    Context(AdtMethod),
}

// Keep component references even when the aggregate is not grounded.
// Projecting a tuple member need not wait for an unrelated member.
struct Composite {
    transform: Option<Transform>,
    head: String,
    // Only a resolved contract (including a freeze result) establishes
    // collection roles. User constructors may have the same source name.
    collection: Option<B>,
    parts: Vec<Value>,
}

pub(crate) fn infer(program: &mut Program) {
    let mut names = collection_names(program);
    let mut slots = Vec::new();
    let mut by_param = HashMap::new();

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
        for p in &f.params {
            if omitted(&p.ty) {
                by_param.insert(p.span, slots.len());
                f.modifiers.insert(Modifiers::INFERRED_ARRAY);
                slots.push(Slot::default());
            }
        }
    }
    if slots.is_empty() {
        return;
    }
    index_members(program, &mut names);
    collect_constraints(program, &mut slots, &by_param, &results, &names);
    connect_payloads(&mut slots, &names);
    connect_components(&mut slots, &names);
    seed(&mut slots, &names);
    // Preserve source order among equally direct witnesses, so later
    // conflicting calls are diagnosed against the first concrete call.
    let mut work: VecDeque<_> = slots
        .iter()
        .enumerate()
        .filter_map(|(id, slot)| slot.shape.as_ref().map(|_| id))
        .collect();
    let mut defaults_pending = true;
    loop {
        let Some(id) = work.pop_front() else {
            if !defaults_pending {
                break;
            }
            defaults_pending = false;
            for (i, slot) in slots.iter_mut().enumerate() {
                if slot.shape.is_none() && slot.error_default.is_some() {
                    slot.shape = slot.error_default.take();
                    work.push_back(i);
                }
            }
            continue;
        };
        for next in std::mem::take(&mut slots[id].dependents) {
            slots[next].missing -= 1;
            if slots[next].missing == 0
                && slots[next].shape.is_none()
                && let Some(shape) = composite_shape(&slots, next, &names)
            {
                slots[next].shape = Some(shape);
                work.push_back(next);
            }
        }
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

// A wrapper and all of its projections share one set of component
// witnesses. Signed offsets account for intervening array construction
// and indexing. Joining two wrappers can in turn join two still partial
// payloads, so close the graph before allowing integer defaults.
struct Components {
    parent: Vec<(usize, isize)>,
    size: Vec<usize>,
    depth: Vec<isize>,
    head: Vec<Option<(B, isize)>>,
    // Unprocessed members form an intrusive queue. Concatenation
    // during union takes constant time even for wide sibling matches.
    pending: Vec<Option<(usize, usize)>>,
    next: Vec<Option<usize>>,
    ports: Vec<[Option<(usize, isize)>; 2]>,
}

// Forward the symbolic constructor along the same signed equalities as
// concrete shapes. The consumer may precede a caller, an assignment, or
// the definition of a forwarding body. Visit each slot at most once.

// Pattern bindings, callback inputs, method results and fallback arguments
// select the same component. A transform may still be waiting on its head.

// Reserve one dimension for a projection that may resolve to a scalar.

// These inputs are independent of the element. Use the same contract
// for a concrete receiver and an Array still waiting on its element.

// Signed depth of the synthetic result slot relative to an Array
// receiver. Use one contract for resolved shapes and deferred evidence.

// A slot represents at least one Array dimension. For a conditional
// expression use an extra dimension internally, then remove it on use.
// This lets scalar branches and arrays with unresolved elements share the
// same equality constraints. The checker still validates all branches.

struct Signatures<'a> {
    functions: HashMap<&'a str, std::cell::OnceCell<Value>>,
    builtin_values: std::cell::RefCell<HashMap<FreeBuiltin, Value>>,
    generic: HashMap<&'a str, &'a FunctionDecl>,
    inputs: HashMap<&'a str, Rc<ClosureSignature>>,
    explicit_returns: HashMap<BodyId, Value>,
    returns: HashMap<&'a str, Option<Value>>,
}

// A qualified empty constructor determines the owner without
// supplying an element type. Give it an ungrounded payload port so the
// usual constructor edges can link a bare pattern back to the caller.

type PatternSources = HashMap<(usize, isize, B), Value>;

// A shared function type is independent of the possible execution targets.
// The very same parameter and result slots are used for direct calls,
// aliases, typed arguments and agreeing alternatives.

// Keep the owners live for the duration of the solve. Repeated stores
// through aliases must not expand the same formal vectors on every use.
type SignaturePairs = std::cell::RefCell<
    HashMap<
        (*const ClosureSignature, *const ClosureSignature),
        (Rc<ClosureSignature>, Rc<ClosureSignature>),
    >,
>;

// Hold the owner alongside each key so an address cannot be recycled
// during inference. A typed formal may be used at many call sites.
struct DeclaredSignature {
    _owner: Rc<Base>,
    signature: Rc<ClosureSignature>,
    linked: HashSet<usize>,
}

struct ClosureSignature {
    parameters: Vec<(usize, Value)>,
    result: Option<Value>,
}

struct Binding {
    value: Option<Value>,
    target: Option<Rc<str>>,
    closure: Option<Rc<ClosureSignature>>,
}

struct Calls<'a> {
    signatures: Signatures<'a>,
    names: &'a CollectionNames,
}

// Inferred generic substitutions are local to the call. Forward a
// variable's existing evidence edge, including unresolved Array dimensions.

// Arithmetic, shifts and bitwise operators preserve the common operand
// type. Keep the operand edge so later evidence can also type either side.

// A callback output may be the very slot needed to ground the ADT.
// Reverse edges therefore depend on the receiver and the expected type,
// independently of the forward transform. Never infer from a user method
// that happens to have the same name.

// Reuse each concrete annotation for both the body binding and calls
// through the closure or a stable alias.

// A closure owns its exits. Keep its callable result distinct from the
// type of the closure value itself. Block tails are parsed as returns.

// Bindings become visible at their Bind event, after the expressions
// supplying the selected payload have been visited. Name pointers identify
// the precise lexical token even under nested shadowing.
#[derive(Default)]
struct Lexical {
    projections: HashMap<*const u8, (ExprId, &'static str)>,
    patterns: HashMap<PatternId, ExprId>,
    owners: HashMap<ExprId, B>,
    scrutinees: PatternSources,
    bindings: HashMap<String, Value>,
}

#[cfg(test)]
thread_local! {
    static STRUCTURAL_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static COMPONENT_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static SIGNATURE_PARTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static SHARED_PARTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static EMITTED_PARTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static WRAPPER_NODES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static WRAPPER_MATERIALIZATIONS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static MATERIALIZATIONS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static METHODS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static NAME_BYTES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static EVENTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static LINKS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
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
        (
            "fn go(ls:Array){lock ls[0] as x{test([x]);}}",
            "go([Mutex::new([1])]);",
            Some(Type::Array(Box::new(Type::I64))),
        ),
        (
            "fn get()->[i64;1]{[1]}",
            "test([get().len()]);",
            Some(Type::I64),
        ),
        (
            "fn conv(x:i64)->String{x.to_string()}",
            "test([[1].index_of(1).map(conv).unwrap()]);",
            Some(Type::String),
        ),
        (
            "",
            "test([[1].index_of(1).map(|x:i64|x.to_string()).unwrap()]);",
            Some(Type::String),
        ),
        (
            "fn next()->Option<i64>{Some(2)}",
            "test([[1].index_of(1).or_else(next).unwrap()]);",
            Some(Type::I64),
        ),
        (
            "fn conv(x:i64)->Option<String>{Some(x.to_string())}fn relay(a:Array){test([a[0].and_then(conv).unwrap()]);}",
            "relay([[1].index_of(0)]);",
            Some(Type::String),
        ),
        (
            "fn conv(x:i64)->String{x.to_string()}fn relay(a:Array){test([a[0].map(conv).unwrap()]);}",
            "relay([[1].index_of(0)]);",
            Some(Type::String),
        ),
        (
            "fn conv(x:i64)->String{x.to_string()}",
            "test([Result<i64,i64>::Err(1).map_err(conv).unwrap_err()]);",
            Some(Type::String),
        ),
        (
            "",
            "test([[1].index_of(1).map(|n|n.to_string()).unwrap()]);",
            Some(Type::String),
        ),
        (
            "fn relay(a:Array){test([a[0].map(|n|n).unwrap()]);}",
            "relay([[1].index_of(1)]);",
            Some(Type::I64),
        ),
        (
            "fn get()->[i64;1]{[1]}",
            "test([get().contains(1)]);",
            Some(Type::Bool),
        ),
        (
            "fn get()->[i64;1]{[1]}",
            "test([get().slice(0,1).len()]);",
            Some(Type::I64),
        ),
        (
            "fn other()->Option<i64>{Some(1)}fn relay(a:Array){test([a[0].or_else(other).unwrap()]);}",
            "relay([[1].index_of(0)]);",
            Some(Type::I64),
        ),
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

#[test]
fn repeated_map_results_share_materialization() {
    use super::intrinsics::RESULT_MATERIALIZATIONS;
    use crate::{lexer::Lexer, parser::Parser};
    for d in [16, 64, 256] {
        let ty = (0..d).fold(Type::I64, |t, _| Type::Array(Box::new(t)));
        for r in [1, 4, 64, 256] {
            let body = "test([m.get(0)]);".repeat(r);
            let src = format!(
                "import std::collections::Array;import std::collections::Map;fn test(a:Array){{}}fn relay(m:Map<i64,i64>){{{body}}}"
            );
            let (mut p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(ds.is_empty(), "{ds:?}");
            let Item::Function(test) = &mut p.items[0] else {
                panic!()
            };
            test.params[0].ty = Type::Named("Array".into());
            let Item::Function(relay) = &mut p.items[1] else {
                panic!()
            };
            relay.params[0].ty = B::Map.apply(vec![Type::I64, ty.clone()]);
            RESULT_MATERIALIZATIONS.set(0);
            MATERIALIZATIONS.set(0);
            infer(&mut p);
            let Item::Function(test) = &p.items[0] else {
                panic!()
            };
            assert_eq!(
                test.params[0].ty,
                B::Array.apply(vec![B::Option.apply(vec![ty.clone()])])
            );
            println!(
                "map_depth={d} requests={r} resolved={} materialized={}",
                MATERIALIZATIONS.get(),
                RESULT_MATERIALIZATIONS.get()
            );
            assert_eq!(MATERIALIZATIONS.get(), 1);
            assert_eq!(RESULT_MATERIALIZATIONS.get(), 2);
        }
    }
}

#[test]
fn inferred_array_method_contracts_match_explicit_formals() {
    use crate::{lexer::Lexer, parser::Parser};
    for (source, expression, result) in [
        ("[1]", "m.remove(0)", "i64"),
        ("[1]", "m.pop()", "i64"),
        ("[1]", "m.freeze()", "FrozenArray<i64>"),
        ("[1]", "Some(m[0])", "Option<i64>"),
        ("Map<i64,String>::new()", "m.remove(0)", "Option<String>"),
        (
            "Map<i64,String>::new()",
            "m.freeze()",
            "FrozenMap<i64,String>",
        ),
    ] {
        for deferred in [false, true] {
            let call = if deferred {
                format!(
                    "fn relay(xs:Array){{let m=xs[0];take([{expression}]);}}fn main(){{relay([{source}]);}}"
                )
            } else {
                format!("fn main(){{let m={source};take([{expression}]);}}")
            };
            let src = format!(
                "import std::collections::Array;import std::collections::Map;fn take(a:Array){{}}fn control(a:Array<{result}>){{}}{call}"
            );
            let (program, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(ds.is_empty(), "{src}: {ds:?}");
            let [Item::Function(f), Item::Function(control), ..] = &program.items[..] else {
                panic!()
            };
            assert_eq!(f.params[0].ty, control.params[0].ty, "{src}");
        }
    }
}

#[test]
fn inferred_member_and_pattern_signatures_match_explicit_controls() {
    use crate::{lexer::Lexer, parser::Parser};
    for (element, src) in [
        ("Option<i64>", "fn main(){test([Option::Some(1)]);}"),
        (
            "i64",
            "class Maker{pub static fn make()->Array<i64>{[1]}}fn main(){test(Maker::make());}",
        ),
        (
            "i64",
            "class Maker{pub v:Array<i64>;}fn relay(m:Maker){test(m.v);}",
        ),
        (
            "i64",
            "class Maker<T>{pub v:T;}fn relay(m:Maker<Array<i64>>){test(m.v);}",
        ),
        (
            "Maker<i64>",
            "class Maker<T>{pub v:T;}fn main(){test([new Maker<i64>(1)]);}",
        ),
        (
            "i64",
            "fn relay(m:Option<Array<i64>>){match m{Some(v)=>{test(v);},None=>{}};}",
        ),
    ] {
        let src = format!(
            "import std::collections::Array;fn test(a:Array){{}}fn control(a:Array<{element}>){{}}{src}"
        );
        let (p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{src}: {ds:?}");
        let [Item::Function(test), Item::Function(control), ..] = &p.items[..] else {
            panic!()
        };
        assert_eq!(test.params[0].ty, control.params[0].ty, "{src}");
    }
}

#[test]
fn shared_wrapper_evidence_is_linear() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let mut code =
            "import std::collections::Array;fn test(x:Array){}fn run(){let v0=1;".to_owned();
        for i in 0..n {
            code.push_str(&format!("let v{}=Some(v{i});", i + 1));
        }
        code.push_str(&format!("test([v{n}]);}}"));
        WRAPPER_NODES.set(0);
        WRAPPER_MATERIALIZATIONS.set(0);
        let (program, ds) = Parser::new(Lexer::new(&code).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{ds:?}");
        let Item::Function(test) = &program.items[0] else {
            panic!()
        };
        let Type::Generic(_, args) = &test.params[0].ty else {
            panic!()
        };
        let mut t = &args[0];
        for _ in 0..n {
            t = super::builtin_types::unary_arg(t, B::Option).unwrap();
        }
        assert_eq!(t, &Type::I64);
        println!(
            "wrappers={n} allocated={} emitted={}",
            WRAPPER_NODES.get(),
            WRAPPER_MATERIALIZATIONS.get()
        );
        assert_eq!(WRAPPER_NODES.get(), n);
        assert_eq!(WRAPPER_MATERIALIZATIONS.get(), n);
    }
}

#[test]
fn inferred_array_pending_generic_and_tuple_children() {
    use crate::{lexer::Lexer, parser::Parser};
    for (element, body) in [
        (
            "i64",
            "fn make()->Array<i64>{[1]}fn main(){let mut f=make;test(f());}",
        ),
        ("i64", "fn main(){let mut f=||[1];test(f());}"),
        ("Option<i64>", "fn main(){test([Option<i64>::None()]);}"),
        ("fn(i64)->i64", "fn f(x:i64)->i64{x}fn main(){test([f]);}"),
        ("fn(i64)->i64", "fn main(){test([|i:i64|i]);}"),
        ("i32", "fn main(){let i:i32=2;test([1+2+i]);}"),
        ("i64", "fn main(){let (i,j)=([1],true);test(i);}"),
        ("bool", "fn main(){let (i,j)=(true,[1]);test([i]);}"),
        ("i64", "fn main(){let (i,j)=(true,[1]);test(j);}"),
        (
            "i64",
            "fn opt<T>(x:T)->Option<T>{Some(x)}fn main(){test([opt([1]).unwrap()[0]]);}",
        ),
        (
            "i64",
            "fn opt<T>(x:T)->Option<T>{Some(x)}fn relay(xs:Array){test([opt(xs[0]).unwrap()]);}fn main(){relay([1]);}",
        ),
        (
            "i64",
            "fn get<T>(x:Option<T>)->T{x.unwrap()}fn main(){test([get(Some([1]))[0]]);}",
        ),
        (
            "i64",
            "class Box<T>{pub x:T;}fn main(){let x=new Box(1);test([x.x]);}",
        ),
        (
            "i64",
            "class Box<T>{pub x:T;pub fn get(self)->T{self.x}}fn main(){let x=new Box(1);test([x.get()]);}",
        ),
        (
            "i64",
            "enum E<T>{X(T)}fn main(){let m=E::X(1);match m{E::X(i)=>{test([i]);}};}",
        ),
        (
            "i64",
            "class Pair<T,U>{pub x:T;pub y:U;}fn main(){let p=new Pair([1],true);test(p.x);}",
        ),
        (
            "bool",
            "class Pair<T,U>{pub x:T;pub y:U;}fn main(){let p=new Pair([1],true);test([p.y]);}",
        ),
        (
            "i64",
            "fn choose<T>(x:T,y:T)->T{y}fn main(){test(choose([],[1]));}",
        ),
        (
            "bool",
            "fn choose<T>(x:T,y:T)->T{x}fn main(){test(choose([true],[]));}",
        ),
    ] {
        let src = format!(
            "import std::collections::Array;fn test(a:Array){{}}fn control(a:Array<{element}>){{}}{body}"
        );
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src}: {errors:?}");
        let [Item::Function(test), Item::Function(control), ..] = &program.items[..] else {
            panic!()
        };
        assert_eq!(test.params[0].ty, control.params[0].ty, "{src}");
    }
}

#[test]
fn inferred_array_reverse_component_visits() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [1, 4, 16, 32] {
        for uses in [1, 4, 16] {
            let mut ty = String::from("Array<i64>");
            let mut bindings = String::from("let x0=id();");
            for i in 0..depth {
                ty = format!("({ty},bool)");
                bindings.push_str(&format!("let x{}=(x{i},true);", i + 1));
            }
            let calls = format!("take(x{depth});").repeat(uses);
            let src = format!(
                "import std::collections::Array;fn id()->Array{{[]}}fn take(x:{ty}){{}}fn main(){{{bindings}{calls}}}"
            );
            COMPONENT_VISITS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(id) = &program.items[0] else {
                panic!()
            };
            assert!(matches!(&id.return_type,Type::Generic(_,args) if args==&[Type::I64]));
            let visits = COMPONENT_VISITS.get();
            println!("reverse components {depth} {uses} {visits}");
            assert_eq!(visits, 2 * depth);
        }
    }
}

#[test]
fn inferred_array_composite_evidence_scaling() {
    use crate::{lexer::Lexer, parser::Parser};
    for size in [1, 4, 16, 64] {
        for wide in [false, true] {
            let mut code="import std::collections::Array;class Box<T>{pub x:T;}fn test(x:Array){}fn main(){let v0=[1];".to_owned();
            if wide {
                code.push_str(&format!("test([({},true)]);", vec!["v0"; size].join(",")));
            } else {
                for i in 0..size {
                    code.push_str(&format!("let v{}=new Box(v{i});", i + 1));
                }
                code.push_str(&format!("test([v{size}]);"));
            }
            code.push('}');
            SHARED_PARTS.set(0);
            EMITTED_PARTS.set(0);
            let (_, errors) = Parser::new(Lexer::new(&code).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (parts, emitted) = (SHARED_PARTS.get(), EMITTED_PARTS.get());
            println!("composite wide={wide} n={size} retained={parts} emitted={emitted}");
            assert_eq!(parts, size + usize::from(wide));
            assert_eq!(emitted, parts);
        }
    }
}

#[test]
fn inferred_array_expression_and_context_contracts() {
    use crate::{lexer::Lexer, parser::Parser};
    for (element, body) in [
        (
            "i32",
            "fn main(){let x:i32=1;test([x&x,x|x,x^x,x<<x,x>>x,!x]);}",
        ),
        ("i64", "fn main(){let x:[i64;2]=[1,2];test([x[0]]);}"),
        (
            "i32",
            "fn relay(x:Array){test([x[0][0]]);}fn main(){let x:[i32;2]=[1,2];relay([x]);}",
        ),
        ("Range<i64>", "fn main(){test([0..3]);}"),
        (
            "i64",
            "fn main(){let l=Mutex::new(1);lock l as x{test([x]);}}",
        ),
        (
            "i64",
            "fn main(){let l=RwLock::new(1);lock read l as x{test([x]);}}",
        ),
        (
            "i32",
            "fn go(l:RwLock<i32>){lock write l as mut x{test([x]);}}",
        ),
        (
            "bool",
            "fn main(){let l=Mutex::new(1);let q=RwLock::new(true);lock l as q,read q as x{test([x]);}}",
        ),
        (
            "i64",
            "fn main(){let x=1;let l=Mutex::new(true);lock l as x{println(x);}test([x]);}",
        ),
        (
            "bool",
            "fn go(ls:Array){lock read ls[0] as x{test([x]);}}fn main(){go([RwLock::new(true)]);}",
        ),
        ("i64", "fn main(){test([Ok(1).unwrap()]);}"),
        ("String", "fn main(){test([Err(\"e\").unwrap_err()]);}"),
        (
            "i64",
            "fn cp()->i64{1}fn main(){let x=join(spawn cp());test([x]);}",
        ),
        (
            "bool",
            "fn cp()->i64{1}fn flag()->bool{true}fn main(){let (x,y)=join(spawn cp(),spawn flag());test([y]);}",
        ),
        (
            "String",
            "open class B{pub fn get(self)->String{\"hi\"}}class C<T> extends B{}fn main(){let b=new C<i64>();test([b.get()]);}",
        ),
        (
            "String",
            "open class B{pub x:String;pub init(self){self.x=\"hi\";}}class C<T> extends B{pub init(self){super.init();}}fn main(){let b=new C<i64>();test([b.x]);}",
        ),
    ] {
        let src = format!(
            "import std::collections::Array;fn test(a:Array){{}}fn control(a:Array<{element}>){{}}{body}"
        );
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src} {errors:?}");
        let [Item::Function(test), Item::Function(control), ..] = &program.items[..] else {
            panic!()
        };
        assert_eq!(test.params[0].ty, control.params[0].ty, "{src}");
    }
    for (element, body) in [
        ("i64", "let x=[1];println(x.slice(make()[0],1));"),
        ("i64", "let x=[1];x[make()[0]]=2;"),
        ("i64", "let l=Mutex::new([1]);lock l as mut x{x=make();}"),
        (
            "i64",
            "let l=RwLock::new([1]);lock write l as mut x{x=make();}",
        ),
        ("i64", "let l=Mutex<Array<i64>>::new(make());"),
        ("i64", "let x=[1];x.swap(0,make()[0]);"),
        ("i64", "let x:[i64;1]=[1];println(x[make()[0]]);"),
        ("i64", "let x=Array<i64>::with_len(make()[0],1);"),
        (
            "String",
            "let x=Map<String,i64>::new();println(x.get(make()[0]));",
        ),
        ("i64", "for i in 0..make()[0]{println(i);}"),
        ("bool", "println(make()[0]?1:0);"),
        ("bool", "let x:bool=!make()[0];println(x);"),
        (
            "bool",
            "match 1{1 if !make()[0]=>println(1),_=>println(2)};",
        ),
        ("i64", "let x:i64=!make()[0];println(x);"),
        ("bool", "let z=match make()[0]{true=>1,false=>0};"),
        ("i32", "let x:i32=1;println(x & make()[0]);"),
        ("i32", "let x:i32=!make()[0];"),
    ] {
        let src = format!(
            "import std::collections::Array;import std::collections::Map;fn make()->Array{{[]}}fn control()->Array<{element}>{{[]}}fn main(){{{body}}}"
        );
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src} {errors:?}");
        let [Item::Function(make), Item::Function(control), ..] = &program.items[..] else {
            panic!()
        };
        assert_eq!(make.return_type, control.return_type, "{src}");
    }
}

#[test]
fn inferred_array_callable_aliases_share_signature() {
    use crate::{lexer::Lexer, parser::Parser};
    for arity in [1, 8, 64] {
        for aliases in [1, 8, 64, 256] {
            let params = (0..arity)
                .map(|i| format!("p{i}:Array"))
                .collect::<Vec<_>>()
                .join(",");
            let mut src = format!(
                "import std::collections::Array;fn target({params}){{}}fn main(){{let mut alias0=target;"
            );
            for i in 1..aliases {
                src.push_str(&format!("let mut alias{i}=alias{};", i - 1));
            }
            src.push_str(&format!(
                "alias{}({});}}",
                aliases - 1,
                vec!["[1]"; arity].join(",")
            ));
            SIGNATURE_PARTS.set(0);
            LINKS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(target) = &program.items[0] else {
                panic!()
            };
            assert!(
                target
                    .params
                    .iter()
                    .all(|p| matches!(&p.ty,Type::Generic(_,args) if args==&[Type::I64]))
            );
            let parts = SIGNATURE_PARTS.get();
            let links = LINKS.get();
            assert_eq!(parts, arity + 1);
            assert_eq!(links, 2 * arity);
            println!("callable signature {arity} {aliases} {parts} {links}");
        }
    }
}

#[test]
fn inferred_array_callable_components_share_repeated_constraints() {
    use crate::{lexer::Lexer, parser::Parser};
    for (arity, depth) in [(1, 1), (8, 1), (1, 8), (16, 16)] {
        for uses in [1, 8, 64] {
            let args = (0..arity)
                .map(|i| format!("x{i}:Array"))
                .collect::<Vec<_>>()
                .join(",");
            let typed = args.replace("Array", "Array<i64>");
            let mut src = format!(
                "import std::collections::Array;fn test({args}){{}}fn other({typed}){{}}fn main(){{let fs=[test];let f0=test;let g0=other;"
            );
            for i in 1..=depth {
                let prev = i - 1;
                src.push_str(&format!(
                    "let f{i}=Option::Some(f{prev});let g{i}=Option::Some(g{prev});"
                ));
            }
            src.push_str(&format!("let ps=[f{depth}];"));
            src.push_str(&format!("fs.push(other);ps.push(g{depth});").repeat(uses));
            src.push('}');
            COMPONENT_VISITS.set(0);
            SIGNATURE_PARTS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(test) = &program.items[0] else {
                panic!()
            };
            assert!(
                test.params
                    .iter()
                    .all(|p| matches!(&p.ty,Type::Generic(_,args) if args==&[Type::I64]))
            );
            let visits = COMPONENT_VISITS.get();
            let parts = SIGNATURE_PARTS.get();
            println!("component graph {arity} {depth} {uses} {visits} {parts}");
            assert_eq!(visits, arity + 1 + depth);
            assert_eq!(parts, 2 * (arity + 1));
        }
    }
}

#[test]
fn inferred_array_fixed_and_frozen_projections_reuse_signature_parts() {
    use crate::{lexer::Lexer, parser::Parser};
    for arity in [1, 8, 32] {
        let params = (0..arity)
            .map(|i| format!("x{i}:Array"))
            .collect::<Vec<_>>()
            .join(",");
        let args = vec!["Array<i64>"; arity].join(",");
        for uses in [1, 8, 64] {
            let mut src = format!(
                "import std::collections::Array;import std::collections::Map;fn test({params}){{}}fn take(fs:[fn({args});1]){{}}fn main(){{let fs=[test];let gs=fs.freeze();let m=Map::new();m.insert(0,test);let fm=m.freeze();"
            );
            src.push_str(&"take([gs[0]]);take([fm.get(0).unwrap()]);".repeat(uses));
            src.push('}');
            COMPONENT_VISITS.set(0);
            SIGNATURE_PARTS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(test) = &program.items[0] else {
                panic!()
            };
            assert!(
                test.params
                    .iter()
                    .all(|p| matches!(&p.ty,Type::Generic(_,args) if args==&[Type::I64]))
            );
            let visits = COMPONENT_VISITS.get();
            let parts = SIGNATURE_PARTS.get();
            println!("fixed frozen {arity} {uses} {visits} {parts}");
            assert_eq!(visits, arity + 1);
            assert_eq!(parts, arity + 1);
        }
    }
}

#[test]
fn inferred_array_map_projections_retain_shared_components() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [1, 8, 32] {
        for uses in [1, 8, 32] {
            let mut src = "import std::collections::Array;import std::collections::Map;fn test(xs:Array){}fn main(){let m0=test;".to_owned();
            for i in 1..=depth {
                src.push_str(&format!("let m{i}=Map::new();m{i}.insert(1,m{});", i - 1));
            }
            src.push_str(&format!(
                "let m=[m{depth}][0]{};",
                ".get(1).unwrap()".repeat(depth - 1)
            ));
            src.push_str(&"let f=m.get(1).unwrap();f([1]);".repeat(uses));
            src.push('}');
            SHARED_PARTS.set(0);
            EMITTED_PARTS.set(0);
            SIGNATURE_PARTS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(test) = &program.items[0] else {
                panic!()
            };
            assert!(matches!(&test.params[0].ty,Type::Generic(_,args) if args==&[Type::I64]));
            let (retained, emitted, signature) = (
                SHARED_PARTS.get(),
                EMITTED_PARTS.get(),
                SIGNATURE_PARTS.get(),
            );
            println!("map projections {depth} {uses} {retained} {emitted} {signature}");
            assert_eq!(signature, 2);
            assert_eq!(emitted, 0);
            assert_eq!(retained, 2 + 2 * depth + (depth - 1) + uses);
        }
    }
}

#[test]
fn inferred_array_structural_components_scale_with_depth_and_inputs() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [1, 4, 16, 32] {
        for count in [1, 4, 16] {
            let wrap = |v: &str| format!("{}{v}{}", "Some(".repeat(depth), ")".repeat(depth));
            let mut code = String::from(
                "import std::collections::Array;fn test(xs:Array){}fn main(){let x:i32=1;",
            );
            let first = wrap("Ok(1)");
            let second = wrap("Err(true)");
            let last = wrap("Ok(x)");
            code.push_str(&format!("test([{first},{second}]);").repeat(count));
            code.push_str(&format!("test([{last}]);}}"));
            STRUCTURAL_VISITS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&code).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(test) = &program.items[0] else {
                panic!()
            };
            let Type::Generic(_, args) = &test.params[0].ty else {
                panic!()
            };
            let mut t = &args[0];
            for _ in 0..depth {
                t = super::builtin_types::unary_arg(t, B::Option).unwrap();
            }
            assert_eq!(*t, B::Result.apply(vec![Type::I32, Type::Bool]));
            let visits = STRUCTURAL_VISITS.get();
            println!("structural witnesses {depth} {count} {visits}");
            assert!((depth..=8 * (depth + 1) * (count + 1)).contains(&visits));
        }
    }
}

// `Members::bases` records each base by name only, so an inherited member of
// a generic owner has no known substitution: it must not be instantiated with
// the derived receiver's arguments and gives no inference.
#[test]
fn inherited_member_of_generic_owner_is_not_inferred() {
    use crate::{lexer::Lexer, parser::Parser};
    for body in [
        "open class B<T>{pub v:T;pub fn get(self)->T{self.v}}class C<U> extends B{}fn main(){let b=new C<i64>();test([b.get()]);}",
        "open class B<T>{pub v:T;}class C<U,V> extends B{}fn main(){let b=new C<i64,String>();test([b.v]);}",
        "interface I<T>{fn get(self)->T;}interface J<U> extends I{}fn go(j:J<i64>){test([j.get()]);}",
    ] {
        let src = format!("import std::collections::Array;fn test(a:Array){{}}{body}");
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src} {errors:?}");
        let Item::Function(test) = &program.items[0] else {
            panic!()
        };
        assert!(
            matches!(&test.params[0].ty, Type::Named(n) if n == "Array"),
            "{src}: {:?}",
            test.params[0].ty
        );
    }
}

#[test]
fn collection_prelude_inference_visibility() {
    use crate::{lexer::Lexer, parser::Parser};
    for (prefix, visible) in [
        ("", true),
        ("import std::collections::Array;", true),
        ("class Array {}", false),
        ("enum Array { Empty }", false),
        ("interface Array {}", false),
        ("import user::Array;", false),
        ("import user::Other as Array;", false),
    ] {
        let (program, errors) = Parser::new(Lexer::new(prefix).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let names = collection_names(&program);
        assert_eq!(
            collection("Array", &names),
            visible.then_some(B::Array),
            "{prefix}"
        );
        assert_eq!(collection("FrozenArray", &names), Some(B::FrozenArray));
        assert_eq!(collection("FrozenMap", &names), Some(B::FrozenMap));
    }
    let (program, errors) = Parser::new(
        Lexer::new("import std::collections::Array as Items;")
            .tokenize()
            .unwrap(),
    )
    .parse();
    assert!(errors.is_empty());
    let names = collection_names(&program);
    assert_eq!(collection("Items", &names), Some(B::Array));
    assert_eq!(collection("Array", &names), Some(B::Array));
}

#[test]
fn foreign_base_does_not_infer_from_a_same_named_local_member() {
    use crate::{lexer::Lexer, parser::Parser};
    let source = "import std::collections::Array;open class Base{pub fn get(self)->i64{return 1;}}class Child extends provider::Base{}fn take(xs:Array){}fn main(){let c=new Child();take([c.get()]);}";
    let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let take = program
        .items
        .iter()
        .find_map(|item| match item {
            Item::Function(f) if f.name == "take" => Some(f),
            _ => None,
        })
        .unwrap();
    assert!(
        matches!(&take.params[0].ty,Type::Named(name) if name == "Array"),
        "{:?}",
        take.params[0].ty
    );
}
