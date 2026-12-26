//! Interface bounds on type parameters (`fn max<T: Comparable<T>>`): the
//! written forms, calls through a bound inside the template, and the use-site
//! check of every bound against the type arguments.
use crate::diagnostics::{Diagnostic, ErrorCode, Severity};

const PRELUDE: &str = "import std::collections::{Array, FrozenArray};
interface Show { fn show(self) -> String; }
interface Scale { fn scale(self, by: i64, label: String) -> f64; }
interface Wrap<T> { fn wrap(self) -> T; }
class N implements Show, Comparable<N> {
    pub v: i64;
    pub init(self, v: i64) { self.v = v; }
    pub fn show(self) -> String { return \"n\"; }
    pub fn compare_to(self, other: N) -> i64 { return self.v - other.v; }
}
class Plain { pub v: i64; pub init(self, v: i64) { self.v = v; } }
fn max<T: Comparable<T>>(a: T, b: T) -> T { if a.compare_to(b) >= 0 { return a; } return b; }
";

fn parse_errors(source: &str) -> Vec<Diagnostic> {
    let source = format!("{PRELUDE}\n{source}");
    let tokens = crate::lexer::Lexer::new(&source).tokenize().expect("lex");
    let (_, errors) = crate::parser::Parser::new(tokens).parse();
    errors
}

fn check_errors(body: &str) -> Vec<Diagnostic> {
    let source = format!("{PRELUDE}\n{body}");
    let tokens = crate::lexer::Lexer::new(&source).tokenize().expect("lex");
    let (mut program, parse_errors) = crate::parser::Parser::new(tokens).parse();
    assert!(parse_errors.is_empty(), "{source}: {parse_errors:?}");
    // Desugaring composes inherited interface methods and contracts, as the
    // compiler pipeline does.
    crate::desugar::DesugarPass::run(&mut program, &mut []);
    let mut checker = crate::semantic::TypeChecker::new();
    crate::register_prelude(&mut checker).expect("prelude");
    checker.check_program(&program);
    checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

fn assert_clean(name: &str, body: &str) {
    let errors = check_errors(body);
    assert!(errors.is_empty(), "{name}: {body}\n{errors:#?}");
}

/// Exactly one error, with `code`, whose message contains `message`.
fn assert_one(name: &str, body: &str, code: ErrorCode, message: &str) -> Diagnostic {
    let errors = check_errors(body);
    assert_eq!(errors.len(), 1, "{name}: {body}\n{errors:#?}");
    let error = errors.into_iter().next().unwrap();
    assert_eq!(error.code, code, "{name}: {error:#?}");
    assert!(error.message.contains(message), "{name}: {}", error.message);
    error
}

#[test]
fn bounds_parse_on_every_generic_declaration() {
    for (name, source) in [
        (
            "function",
            "fn join<T: Show>(xs: Array<T>) -> String { return \"\"; }",
        ),
        (
            "second parameter",
            "fn pair<A, B: Show>(a: A, b: B) -> A { return a; }",
        ),
        (
            "several bounds",
            "fn both<T: Show + Scale>(x: T) -> T { return x; }",
        ),
        (
            "generic interface",
            "fn unwrap<T: Wrap<i64>>(x: T) -> T { return x; }",
        ),
        (
            "self-referential",
            "fn top<T: Comparable<T>>(x: T) -> T { return x; }",
        ),
        ("class", "class Shelf<T: Show> { pub items: Array<T>; }"),
        ("enum", "enum Tree<T: Show> { Leaf(T), Empty }"),
        (
            "interface",
            "interface Holder<T: Show> { fn get(self) -> T; }",
        ),
        (
            "public function",
            "pub fn shown<T: Show>(x: T) -> T { return x; }",
        ),
        (
            "function where",
            "fn join<T>(xs: Array<T>) -> String where T: Show { return \"\"; }",
        ),
        (
            "where without return type",
            "fn each<T>(xs: Array<T>) where T: Show { }",
        ),
        (
            "class where",
            "class Shelf<T> where T: Show { pub items: Array<T>; }",
        ),
        (
            "where predicates",
            "fn pair<A, B>(a: A, b: B) -> A where A: Show, B: Scale + Show { return a; }",
        ),
        (
            "method constraint",
            "class Cell<T> { pub v: T; pub fn twice(self) -> T where T: i64 | f64 { return self.v; } }",
        ),
    ] {
        let errors = parse_errors(source);
        assert!(errors.is_empty(), "{name}: {errors:?}");
    }
}

#[test]
fn where_clause_bounds_merge_with_inline_bounds() {
    let tokens = crate::lexer::Lexer::new(
        "interface A { fn a(self); } interface B { fn b(self); }
fn f<T: A>(x: T) where T: B { }",
    )
    .tokenize()
    .expect("lex");
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let function = program
        .items
        .iter()
        .find_map(|item| match item {
            crate::parser::ast::Item::Function(f) if f.name == "f" => Some(f),
            _ => None,
        })
        .expect("f");
    assert_eq!(function.bounds.len(), 1, "{:?}", function.bounds);
    assert_eq!(function.bounds[0].interfaces.len(), 2);
}

#[test]
fn malformed_where_clauses_are_rejected_once() {
    for (source, message) in [
        (
            "fn f<T>(x: T) -> T where { return x; }",
            "`where` clauses are not supported here",
        ),
        (
            "fn f<T>(x: T) -> T where T { return x; }",
            "`where` clauses are not supported here",
        ),
        (
            "fn f<T>(x: T) -> T where U: Show { return x; }",
            "unknown type parameter `U`",
        ),
    ] {
        let errors = parse_errors(source);
        assert_eq!(errors.len(), 1, "{source}: {errors:?}");
        assert!(
            errors[0].message.contains(message),
            "{source}: {}",
            errors[0].message
        );
    }
}

#[test]
fn bound_methods_are_callable_and_type_parameters_are_preserved() {
    for (name, body) in [
        ("compare and return", "fn main() { let n: N = max(new N(1), new N(2)); println(n.v); }"),
        (
            "store in Array<T>",
            "fn keep<T: Show>(x: T) -> Array<T> { let mut xs: Array<T> = []; xs.push(x); return xs; }
fn main() { println(keep(new N(1)).len()); }",
        ),
        (
            "compare two elements",
            "fn sorted<T: Comparable<T>>(xs: Array<T>) -> bool {
    let mut i = 1;
    while i < xs.len() { if xs[i - 1].compare_to(xs[i]) > 0 { return false; } i = i + 1; }
    return true;
}
fn main() { println(sorted([1, 2, 3])); println(sorted([new N(2), new N(1)])); }",
        ),
        (
            "several bounds",
            "fn label<T: Comparable<T> + Show>(a: T, b: T) -> String { return max(a, b).show(); }
fn main() { println(label(new N(1), new N(2))); }",
        ),
        (
            "where clause",
            "fn label<T>(x: T) -> String where T: Show { return x.show(); }
fn main() { println(label(new N(3))); }",
        ),
        (
            "bounded parameter passed on",
            "fn top<T: Comparable<T>>(a: T, b: T, c: T) -> T { return max(max(a, b), c); }
fn main() { println(top(1, 3, 2)); }",
        ),
        (
            "lambda inside the template",
            "fn best<T: Comparable<T>>(a: T, b: T) -> T { let pick = |x: T, y: T| max(x, y); return pick(a, b); }
fn main() { println(best(\"a\", \"b\")); }",
        ),
        (
            "class bound",
            "class Box<T: Show> { pub v: T; pub init(self, v: T) { self.v = v; } pub fn label(self) -> String { return self.v.show(); } }
fn main() { println(new Box<N>(new N(1)).label()); }",
        ),
        (
            "enum bound",
            "enum Tagged<T: Display> { Item(T), Empty }
fn text<T: Display>(t: Tagged<T>) -> String { return match t { Tagged::Item(x) => x.to_string(), Tagged::Empty => \"-\" }; }
fn main() { println(text(Tagged::Item(5))); }",
        ),
        (
            "read-only array element",
            "fn first_is_max<T: Comparable<T>>(xs: FrozenArray<T>) -> bool { return xs[0].compare_to(xs[1]) >= 0; }
fn main() { println(first_is_max([2, 1].freeze())); }",
        ),
    ] {
        assert_clean(name, body);
    }
}

#[test]
fn builtin_types_satisfy_comparable_and_display() {
    for (ty, value) in [
        ("i64", "1"),
        ("f64", "1.5"),
        ("String", "\"s\""),
        ("bool", "true"),
        ("char", "'c'"),
        ("u8", "1"),
        ("i32", "1"),
        ("u64", "1"),
    ] {
        assert_clean(
            ty,
            &format!(
                "fn text<T: Comparable<T> + Display>(a: T, b: T) -> String {{ return max(a, b).to_string(); }}
fn main() {{ let v: {ty} = {value}; println(text(v, v)); }}"
            ),
        );
    }
}

#[test]
fn unsatisfied_bounds_name_the_interface_and_missing_method() {
    for (name, call, argument, interface, method) in [
        (
            "class without implements",
            "max(new Plain(1), new Plain(2))",
            "Plain",
            "Comparable<Plain>",
            "fn compare_to(self, Plain) -> i64",
        ),
        (
            "array argument",
            "max([1], [2])",
            "Array<i64>",
            "Comparable<Array<i64>>",
            "compare_to",
        ),
        (
            "explicit type argument",
            "max<Plain>(new Plain(1), new Plain(2))",
            "Plain",
            "Comparable<Plain>",
            "compare_to",
        ),
    ] {
        let error = assert_one(
            name,
            &format!("fn main() {{ let x = {call}; }}"),
            ErrorCode::E0201,
            &format!(
                "`{argument}` does not implement `{interface}`, required by bound `T: Comparable<T>` of function `max`"
            ),
        );
        assert!(
            error.notes.iter().any(|n| n.contains(method)),
            "{name}: {:?}",
            error.notes
        );
        assert!(!error.helps.is_empty(), "{name}");
    }
}

#[test]
fn class_with_matching_method_but_no_implements_is_rejected() {
    let error = assert_one(
        "structural class",
        "class Shape { pub init(self) {} pub fn compare_to(self, o: Shape) -> i64 { return 0; } }
fn main() { let s = max(new Shape(), new Shape()); }",
        ErrorCode::E0201,
        "`Shape` does not implement `Comparable<Shape>`",
    );
    assert!(
        error
            .helps
            .join("\n")
            .contains("class Shape implements Comparable<Shape>")
    );
}

#[test]
fn every_declaration_kind_checks_its_bounds_at_the_use() {
    for (name, body, message) in [
        (
            "class instantiation",
            "class Box<T: Show> { pub v: T; pub init(self, v: T) { self.v = v; } }
fn main() { let b = new Box<Plain>(new Plain(1)); }",
            "required by bound `T: Show` of class `Box`",
        ),
        (
            "inferred enum variant",
            "enum Tagged<T: Show> { Item(T), Empty }
fn main() { let t = Tagged::Item(new Plain(1)); }",
            "required by bound `T: Show` of enum `Tagged`",
        ),
        (
            "written enum type",
            "enum Tagged<T: Show> { Item(T), Empty }
fn main() { let t: Tagged<Plain> = Tagged::Empty; }",
            "required by bound `T: Show` of enum `Tagged`",
        ),
        (
            "implements clause",
            "interface Holder<T: Show> { fn get(self) -> T; }
class Bad implements Holder<Plain> { pub init(self) {} pub fn get(self) -> Plain { return new Plain(1); } }",
            "required by bound `T: Show` of interface `Holder`",
        ),
        (
            "unbounded caller",
            "fn wrap<U>(x: U, y: U) -> U { return max(x, y); }",
            "`U` does not implement `Comparable<U>`",
        ),
    ] {
        assert_one(name, body, ErrorCode::E0201, message);
    }
}

#[test]
fn unbounded_caller_is_told_to_add_the_bound() {
    let error = assert_one(
        "unbounded caller",
        "fn wrap<U>(x: U, y: U) -> U { return max(x, y); }",
        ErrorCode::E0201,
        "`U` does not implement",
    );
    assert!(
        error.helps.join("\n").contains("`<U: Comparable<U>>`"),
        "{:?}",
        error.helps
    );
}

#[test]
fn method_calls_on_unbounded_parameters_suggest_a_bound() {
    for (name, body, help) in [
        (
            "interface declares the method",
            "fn join<T>(x: T) -> String { return x.show(); }",
            "add an interface bound, as in `<T: Show>`, so `show` resolves through `Show`",
        ),
        (
            "generic interface",
            "fn w<T>(x: T) -> i64 { return x.wrap(); }",
            "`<T: Wrap<T>>`",
        ),
        (
            "no interface declares the method",
            "fn g<T>(x: T) -> i64 { return x.frob(1); }",
            "declare an interface with `frob` and bound `T` by it",
        ),
        (
            "class type parameter",
            "class Shelf<T> { pub item: T; pub fn label(self) -> String { return self.item.show(); } }",
            "`<T: Show>`",
        ),
    ] {
        let error = assert_one(name, body, ErrorCode::E0350, "has no method");
        assert!(
            error.notes.iter().any(|n| n.contains("has no bounds")),
            "{name}: {:?}",
            error.notes
        );
        let helps = error.helps.join("\n");
        assert!(helps.contains(help), "{name}: {helps}");
    }
}

#[test]
fn method_outside_the_bounds_names_them() {
    let error = assert_one(
        "outside bounds",
        "fn f<T: Show>(x: T) -> f64 { return x.scale(1, \"k\"); }",
        ErrorCode::E0350,
        "has no method `scale`",
    );
    assert!(
        error.notes.iter().any(|n| n.contains("its bounds `Show`")),
        "{:?}",
        error.notes
    );
}

#[test]
fn ambiguous_bound_method_is_rejected() {
    assert_one(
        "ambiguous",
        "interface Show2 { fn show(self) -> String; }
fn f<T: Show + Show2>(x: T) -> String { return x.show(); }",
        ErrorCode::E0201,
        "show",
    );
}

#[test]
fn bound_must_name_an_interface() {
    for (name, body, code, message) in [
        (
            "class",
            "fn f<T: Plain>(x: T) {}",
            ErrorCode::E0201,
            "must name an interface, but `Plain` is a class",
        ),
        (
            "scalar",
            "fn f<T: i64>(x: T) {}",
            ErrorCode::E0201,
            "must name an interface",
        ),
        (
            "unknown",
            "fn f<T: Missing>(x: T) {}",
            ErrorCode::E0350,
            "Missing",
        ),
    ] {
        assert_one(name, body, code, message);
    }
}

#[test]
fn bound_with_wrong_argument_count_is_rejected() {
    let errors = check_errors("fn h<T: Comparable>(x: T) {}");
    assert!(
        errors.iter().any(|d| d.message.contains("Comparable")),
        "{errors:#?}"
    );
}

#[test]
fn interface_extends_and_inheritance_satisfy_bounds() {
    assert_clean(
        "interface extends",
        "interface Named { fn name(self) -> String; }
interface Titled extends Named { fn title(self) -> String; }
class Book implements Titled { pub init(self) {} pub fn name(self) -> String { return \"n\"; } pub fn title(self) -> String { return \"t\"; } }
fn both<T: Titled>(x: T) -> String { return x.name() + x.title(); }
fn named<T: Named>(x: T) -> String { return x.name(); }
fn pass<T: Titled>(x: T) -> String { return named(x); }
fn main() { println(both(new Book())); println(pass(new Book())); }",
    );
    assert_clean(
        "subclass via base implements",
        "open class Animal implements Comparable<Animal> { pub w: i64; pub init(self, w: i64) { self.w = w; } pub fn compare_to(self, o: Animal) -> i64 { return self.w - o.w; } }
class Dog extends Animal { pub init(self, w: i64) { super.init(w); } }
fn main() { let a: Animal = max<Animal>(new Dog(1), new Dog(2)); println(a.w); }",
    );
}

#[test]
fn subclass_does_not_satisfy_a_bound_naming_itself() {
    assert_one(
        "subclass",
        "open class Animal implements Comparable<Animal> { pub w: i64; pub init(self, w: i64) { self.w = w; } pub fn compare_to(self, o: Animal) -> i64 { return 0; } }
class Dog extends Animal { pub init(self, w: i64) { super.init(w); } }
fn main() { let d = max(new Dog(1), new Dog(2)); }",
        ErrorCode::E0201,
        "`Dog` does not implement `Comparable<Dog>`",
    );
}

#[test]
fn send_bound_keeps_marker_meaning() {
    assert_clean(
        "send",
        "fn work<T: Send + Display>(x: T) -> String { return x.to_string(); }
fn main() { let t = spawn work(5); println(t.join()); }",
    );
}

#[test]
fn bound_errors_report_once_per_use_and_do_not_cascade() {
    let errors = check_errors(
        "fn main() { let a = max(new Plain(1), new Plain(2)); println(a.v); let b = max(new Plain(3), new Plain(4)); }",
    );
    assert_eq!(errors.len(), 2, "{errors:#?}");
    assert!(errors.iter().all(|d| d.code == ErrorCode::E0201));
}

#[test]
fn bound_error_label_covers_the_call() {
    let body = "fn main() { let a = max(new Plain(1), new Plain(2)); }";
    let errors = check_errors(body);
    let full = format!("{PRELUDE}\n{body}");
    let span = errors[0].labels[0].span;
    assert!(
        full[span.start..span.end].starts_with("max"),
        "{}",
        &full[span.start..span.end]
    );
}

#[test]
fn inherited_method_reached_through_several_bounds_is_not_ambiguous() {
    assert_clean(
        "sub-interface and its parent",
        "interface Named { fn name(self) -> String; }
interface Titled extends Named { fn title(self) -> String; }
class Book implements Titled { pub init(self) {} pub fn name(self) -> String { return \"n\"; } pub fn title(self) -> String { return \"t\"; } }
fn both<T: Titled + Named>(x: T) -> String { return x.name() + x.title(); }
fn main() { println(both(new Book())); }",
    );
    assert_clean(
        "two siblings of one parent",
        "interface Base { fn base(self) -> i64; }
interface A extends Base { fn a(self) -> i64; }
interface B extends Base { fn b(self) -> i64; }
class Both implements A, B { pub init(self) {} pub fn base(self) -> i64 { return 1; } pub fn a(self) -> i64 { return 2; } pub fn b(self) -> i64 { return 3; } }
fn sum<T: A + B>(x: T) -> i64 { return x.base() + x.a() + x.b(); }
fn main() { println(sum(new Both())); }",
    );
    // Two instantiations of one generic interface declare different methods.
    assert_one(
        "distinct instantiations stay ambiguous",
        "fn f<T: Wrap<i64> + Wrap<String>>(x: T) { x.wrap(); }",
        ErrorCode::E0201,
        "wrap",
    );
}

#[test]
fn send_and_sync_bounds_flow_through_enclosing_type_parameters() {
    let send = "fn take<U: Send>(y: U) {}\nfn take_sync<U: Sync>(y: U) {}\n";
    for (name, body) in [
        (
            "Send to Send",
            "fn pass<T: Send>(x: T) { take(x); }\nfn main() { pass(1); }",
        ),
        (
            "Sync gives Send",
            "fn pass<T: Sync>(x: T) { take(x); }\nfn main() { pass(1); }",
        ),
        (
            "Sync to Sync",
            "fn pass<T: Sync>(x: T) { take_sync(x); }\nfn main() { pass(1); }",
        ),
        (
            "nested in an array",
            "fn pass<T: Send>(x: T) { let xs: Array<T> = [x]; take(xs); }\nfn main() { pass(1); }",
        ),
        (
            "interface extending Sync",
            "interface Shared extends Sync { fn id(self) -> i64; }\nfn pass<T: Shared>(x: T) { take(x); }",
        ),
    ] {
        assert_clean(name, &format!("{send}{body}"));
    }
    for (name, body, missing) in [
        ("unbounded", "fn pass<T>(x: T) { take(x); }", "`<T: Send>`"),
        (
            "Send does not give Sync",
            "fn pass<T: Send>(x: T) { take_sync(x); }",
            "`<T: Sync>`",
        ),
        (
            "unrelated bound",
            "fn pass<T: Show>(x: T) { take(x); }",
            "`<T: Send>`",
        ),
    ] {
        let error = assert_one(
            name,
            &format!("{send}{body}"),
            ErrorCode::E0201,
            "`T` does not implement",
        );
        let help = error.helps.join("\n");
        assert!(help.contains(missing), "{name}: {help}");
    }
}

#[test]
fn implements_bound_error_labels_the_interface_type() {
    let body = "interface Holder<T: Show> { fn get(self) -> T; }
class Bad implements Show, Holder<Plain> { pub init(self) {} pub fn show(self) -> String { return \"b\"; } pub fn get(self) -> Plain { return new Plain(1); } }";
    let error = assert_one(
        "implements clause",
        body,
        ErrorCode::E0201,
        "of interface `Holder`",
    );
    let full = format!("{PRELUDE}\n{body}");
    let span = error.labels[0].span;
    assert_eq!(&full[span.start..span.end], "Holder<Plain>");
}

#[test]
fn methods_use_their_declarations_bounded_parameters() {
    assert_clean(
        "class method",
        "class Shelf<T: Show + Comparable<T>> {
    pub items: Array<T>;
    pub init(self, items: Array<T>) { self.items = items; }
    pub fn best(self) -> String { let mut b = self.items[0]; for x in self.items { b = max(b, x); } return b.show(); }
    pub static fn of(x: T) -> Shelf<T> { return new Shelf<T>([x]); }
}
fn main() { println(new Shelf<N>([new N(1), new N(2)]).best()); println(Shelf<N>::of(new N(3)).best()); }",
    );
    assert_clean(
        "interface default method",
        "interface Holder<T: Show> { fn get(self) -> T; fn label(self) -> String { return self.get().show(); } }
class H implements Holder<N> { pub init(self) {} pub fn get(self) -> N { return new N(1); } }
fn main() { println(new H().label()); }",
    );
}

#[test]
fn methods_declare_their_own_bounded_type_parameters() {
    for (name, source) in [
        (
            "class method",
            "class C { pub init(self) {} pub fn m<T: Show>(self, x: T) -> String { return x.show(); } }",
        ),
        (
            "static method",
            "class C { pub static fn make<T>(x: T) -> T { return x; } }",
        ),
        (
            "interface method",
            "interface I { fn m<T>(self, x: T) -> T; }",
        ),
    ] {
        assert!(parse_errors(source).is_empty(), "{name}");
        let errors = check_errors(source);
        assert!(errors.is_empty(), "{name}: {errors:#?}");
    }
}

#[test]
fn builtin_monomorphic_method_cannot_satisfy_method_parameter_requirement() {
    for argument in ["1", "\"text\""] {
        assert_one(
            "method parameter requirement",
            &format!(
                "interface GenericDisplay {{ fn to_string<U>(self) -> String; }}
             fn require<T: GenericDisplay>(x: T) {{ }}
             fn main() {{ require({argument}); }}"
            ),
            ErrorCode::E0201,
            "does not implement",
        );
    }
    assert_clean(
        "monomorphic control",
        "interface ConcreteDisplay { fn to_string(self) -> String; }
        fn require<T: ConcreteDisplay>(x: T) { }
        fn main() { require(1); require(\"text\"); }",
    );
}

#[test]
fn bound_method_origin_retains_substituted_method_bounds_in_both_orders() {
    for bounds in [
        "Factory<i64> + Factory<String>",
        "Factory<String> + Factory<i64>",
    ] {
        assert_one(
            "distinct method obligations",
            &format!(
                "interface Constraint<X> {{ fn check(self, x: X); }}
             interface Factory<X> {{ fn make<U: Constraint<X>>(self) -> String; }}
             fn invoke<T: {bounds}>(x: T) -> String {{ return x.make<i64>(); }}"
            ),
            ErrorCode::E0201,
            "more than one bound",
        );
    }
    assert_clean(
        "identical method obligations",
        "interface Factory<X> { fn make<U>(self) -> String; }
        fn invoke<T: Factory<i64> + Factory<String>>(x: T) -> String { return x.make<i64>(); }",
    );
}

#[test]
fn bound_method_lookup_counts_reachable_nodes_and_selected_signatures() {
    use super::bounds::{BOUND_LOOKUP_WORK, BoundMethod};
    use crate::parser::ast::Type;
    for n in [1usize, 8, 64] {
        let mut source = String::new();
        for i in 0..n {
            source.push_str(&format!("interface Bound{i} {{ fn selected(self) -> i64;"));
            for j in 0..n {
                source.push_str(&format!("fn unrelated{j}(self) -> i64;"));
            }
            source.push_str("}\n");
        }
        let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        let mut checker = crate::semantic::TypeChecker::new();
        checker.check_program(&program);
        checker.generics.parameter_bounds.insert(
            "T".into(),
            (0..n).map(|i| Type::Named(format!("Bound{i}"))).collect(),
        );
        BOUND_LOOKUP_WORK.with(|work| work.set((0, 0)));
        let result = checker.bounded_parameter_method("T", "selected");
        assert!(if n == 1 {
            matches!(result, BoundMethod::Found(..))
        } else {
            matches!(result, BoundMethod::Ambiguous(_))
        });
        // Unrelated method fanout does not multiply signature substitution.
        assert_eq!(BOUND_LOOKUP_WORK.with(|work| work.get()), (n, n));
        BOUND_LOOKUP_WORK.with(|work| work.set((0, 0)));
        assert!(matches!(
            checker.bounded_parameter_method("T", "absent"),
            BoundMethod::Missing
        ));
        assert_eq!(BOUND_LOOKUP_WORK.with(|work| work.get()), (n, 0));
    }
}

#[test]
fn copied_interface_defaults_check_each_concrete_owner_in_both_orders() {
    let shared = "fn render<T: Display>(x: T) -> String { return x.to_string(); }
        interface Factory<X> {
          fn identity<U>(self, x: U) -> U { return x; }
          fn text(self, x: X) -> String { return render(x); }
        }";
    let good = "class Good implements Factory<i64> { }";
    // Plain is declared by PRELUDE and has no to_string method.
    let bad = "class Bad implements Factory<Plain> { }";
    assert_clean("good default owner alone", &format!("{shared}\n{good}"));
    for declarations in [
        bad.to_string(),
        format!("{good}\n{bad}"),
        format!("{bad}\n{good}"),
    ] {
        let body = format!("{shared}\n{declarations}");
        let errors = check_errors(&body);
        assert!(
            errors.iter().any(|d| d.code == ErrorCode::E0201
                && d.message.contains("`Plain` does not implement `Display`")),
            "{body}\n{errors:#?}"
        );
        assert!(
            !errors.iter().any(|d| d.code == ErrorCode::E0350),
            "{errors:#?}"
        );
    }
}

#[test]
fn bound_method_lookup_depth_and_diamond_visit_each_identity_once() {
    use super::bounds::{BOUND_LOOKUP_WORK, BoundMethod};
    use crate::parser::ast::Type;
    for n in [1usize, 8, 64] {
        for diamond in [false, true] {
            let mut source = "interface Root { fn selected(self) -> i64; }\n".to_string();
            for i in 0..n {
                let parent = if diamond || i == 0 {
                    "Root".to_string()
                } else {
                    format!("Layer{}", i - 1)
                };
                source.push_str(&format!("interface Layer{i} extends {parent} {{ }}\n"));
            }
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty());
            let mut checker = crate::semantic::TypeChecker::new();
            checker.check_program(&program);
            let bounds = if diamond {
                (0..n).map(|i| Type::Named(format!("Layer{i}"))).collect()
            } else {
                vec![Type::Named(format!("Layer{}", n - 1))]
            };
            checker.generics.parameter_bounds.insert("T".into(), bounds);
            BOUND_LOOKUP_WORK.with(|work| work.set((0, 0)));
            assert!(matches!(
                checker.bounded_parameter_method("T", "selected"),
                BoundMethod::Found(..)
            ));
            assert_eq!(BOUND_LOOKUP_WORK.with(|work| work.get()), (n + 1, 1));
        }
    }
}

#[test]
fn repeated_bound_obligations_share_proofs_within_a_producer() {
    use super::bounds::BOUND_OBLIGATION_WORK;
    use crate::diagnostics::Span;
    use crate::parser::ast::Type;
    use std::collections::HashMap;
    for n in [1usize, 8, 64] {
        let mut source = "interface Root { }\n".to_string();
        for i in 0..n {
            let parent = if i == 0 {
                "Root".to_string()
            } else {
                format!("Layer{}", i - 1)
            };
            source.push_str(&format!("interface Layer{i} extends {parent} {{ }}\n"));
        }
        source.push_str(&format!("class Value implements Layer{} {{ }}", n - 1));
        let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
        let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        crate::desugar::DesugarPass::run(&mut program, &mut []);
        let mut checker = crate::semantic::TypeChecker::new();
        checker.check_program(&program);
        checker.bound_obligations.clear();
        let bounds = vec![("T".to_string(), vec![Type::Named("Root".into())])];
        let bindings = HashMap::from([("T".to_string(), Type::Named("Value".into()))]);
        BOUND_OBLIGATION_WORK.with(|work| work.set(0));
        for _ in 0..n {
            assert!(checker.check_type_argument_bounds("test", &bounds, &bindings, Span::dummy()));
        }
        assert_eq!(BOUND_OBLIGATION_WORK.with(|work| work.get()), 1);
        assert_eq!(checker.bound_obligations.len(), 1);
    }
}

#[test]
fn bound_proof_cache_separates_producers_and_parameter_promises() {
    use super::bounds::BOUND_OBLIGATION_WORK;
    use crate::diagnostics::Span;
    use crate::parser::ast::Type;
    use std::collections::HashMap;
    let mut checker = crate::semantic::TypeChecker::new();
    crate::register_prelude(&mut checker).unwrap();
    let bounds = vec![("T".to_string(), vec![Type::Named("Display".into())])];
    let concrete = HashMap::from([("T".to_string(), Type::I64)]);
    BOUND_OBLIGATION_WORK.with(|work| work.set(0));
    for _ in 0..8 {
        let capture = checker.symbols.journal.begin();
        for _ in 0..8 {
            assert!(checker.check_type_argument_bounds("test", &bounds, &concrete, Span::dummy()));
        }
        capture.finish();
    }
    assert_eq!(BOUND_OBLIGATION_WORK.with(|work| work.get()), 8);
    assert_eq!(checker.bound_obligations.len(), 1);
    checker.generics.parameter_names.insert("X".into());
    let opaque = HashMap::from([("T".to_string(), Type::Named("X".into()))]);
    assert!(!checker.check_type_argument_bounds("test", &bounds, &opaque, Span::dummy()));
    checker
        .generics
        .parameter_bounds
        .insert("X".into(), vec![Type::Named("Display".into())]);
    assert!(checker.check_type_argument_bounds("test", &bounds, &opaque, Span::dummy()));
}

#[test]
fn bound_proof_cache_separates_self_context_and_error_recovery() {
    use crate::diagnostics::Span;
    use crate::parser::ast::Type;
    use std::collections::HashMap;
    let mut checker = crate::semantic::TypeChecker::new();
    crate::register_prelude(&mut checker).unwrap();
    let _self_id = crate::semantic::ids::TypeId::local("Self");
    let bounds = vec![("T".to_string(), vec![Type::Named("Display".into())])];
    let receiver = HashMap::from([("T".to_string(), Type::Named("Self".into()))]);
    checker.local.self_interface = Some(Type::Named("Display".into()));
    assert!(checker.check_type_argument_bounds("test", &bounds, &receiver, Span::dummy()));
    checker.local.self_interface = None;
    assert!(!checker.check_type_argument_bounds("test", &bounds, &receiver, Span::dummy()));
    checker
        .invalid_type_names
        .borrow_mut()
        .insert("Self".into());
    assert!(checker.check_type_argument_bounds("test", &bounds, &receiver, Span::dummy()));
    checker.invalid_type_names.borrow_mut().clear();
    assert!(!checker.check_type_argument_bounds("test", &bounds, &receiver, Span::dummy()));
}

#[test]
fn parameterized_interface_extends_retains_its_existing_diagnostic() {
    let errors = parse_errors("interface Base<X> { } interface Child extends Base<i64> { }");
    assert!(
        errors.iter().any(|error| error.severity == Severity::Error
            && error.message.contains("generic interface")),
        "{errors:#?}"
    );
}
