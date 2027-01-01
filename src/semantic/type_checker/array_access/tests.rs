use super::*;

fn errors(source: &str) -> Vec<Diagnostic> {
    let source = format!("import std::collections::Array; {source}");
    check_imports(&source)
}

fn check_imports(source: &str) -> Vec<Diagnostic> {
    let (program, errors) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap()).parse();
    assert!(errors.is_empty(), "{source}: {errors:?}");
    let mut checker = TypeChecker::new();
    crate::register_prelude(&mut checker).unwrap();
    checker.check_program(&program);
    checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

#[test]
fn array_argument_access_rejects_alias_writes() {
    for body in [
        "a[0] = 2;",
        "let b = a; b[0] = 2;",
        "let mut b = a; b[0] = 2;",
        "let mut b = [0]; if true { b = a; } b[0] = 2;",
        "let mut b = [0]; while false { b[0] = 2; b = a; }",
        "a.push(2);",
        "a.pop();",
        "a.fill(2);",
        "a.insert(0, 2);",
        "a.remove(0);",
        "a.swap(0, 0);",
        "a.sort();",
        "a.sort_by(|x: i64, y: i64| x < y);",
        "let b = identity(a); b[0] = 2;",
        "let b = true ? a : [0]; b[0] = 2;",
        "let b = match true { true => a, false => [0] }; b[0] = 2;",
        "let b = [a]; b[0][0] = 2;",
        "let b = [a]; for row in b { row[0] = 2; }",
        "let b: Option<Array<i64>> = Some(a); match b { Some(row) => { row[0] = 2; }, None => {} };",
        "let f = || { a[0] = 2; }; f();",
        "let b = a; let f = || { b[0] = 2; }; f();",
        "let f = || a; let b = f(); b[0] = 2;",
        "let b: Array<Array<i64>> = []; b.push(a); b[0][0] = 2;",
        "let b = [[0]]; b[0] = a; b[0][0] = 2;",
        "let mut b = a; change(&mut b);",
        "write(&mut a[0]);",
        "let b = [a]; let row = b[0]; change(&mut b[0]);",
        "let b = new Holder(a); b.a[0] = 2;",
        "let b = new Holder([0]); b.a = a; b.a[0]=2;",
    ] {
        for mode in ["", "&"] {
            let source = format!(
                "fn identity(a: Array<i64>) -> Array<i64> {{ a }} fn change(a: &mut Array<i64>) {{ a[0] = 2; }} fn write(x: &mut i64) {{ x = 2; }} class Holder {{ pub a: Array<i64>; }} fn test(a: {mode}Array<i64>) {{ {body} }}"
            );
            let errors = errors(&source);
            assert!(
                errors
                    .iter()
                    .any(|d| d.message.contains("read-only array argument")),
                "{source}: {errors:?}"
            );
        }
    }
}

#[test]
fn array_argument_access_accepts_reads_and_explicit_writes() {
    for source in [
        "class Holder {pub a:Array<i64>;pub fn read(self)->i64 {self.a[0]} pub fn push(self){}} fn test(a:Array<i64>)->i64 {let h=new Holder(a);h.push();h.read()}",
        "class Copier {pub fn extend(self,a:Array<i64>){}} fn test(a:Array<i64>){new Copier().extend(a);}",
        "fn test(a: Array<i64>) -> i64 { a[0] }",
        "fn test(a: &Array<i64>) -> i64 { a[0] }",
        "fn test(a: Array<i64>) -> i64 { a.len() }",
        "fn test(a: Array<i64>) { let b = a; println(b[0]); }",
        "fn test(a: Array<i64>) { for n in a { println(n); } }",
        "fn read(a: Array<i64>) -> i64 { a[0] } fn test(a: Array<i64>) -> i64 { read(a) }",
        "fn test(a: Array<i64>) { let b = a.slice(0, 1); b[0] = 2; }",
        "fn test(a: Array<i64>) { let b = a.concat([3]); b[0] = 2; }",
        "fn test(a: Array<i64>) { println(a.contains(2)); let index = a.index_of(2); println(a.content_equals([1])); }",
        "fn test(a: &mut Array<i64>) { a[0] = 2; a.push(3); } fn main() { let mut a = [1]; test(&mut a); }",
        "fn test(a: &mut Array<i64>) { let b = a; b[0] = 2; }",
        "fn test(a: Array<i64>) { let b = [0]; b[0] = 2; }",
        "fn test(a: Array<i64>) { let a = [0]; a[0] = 2; }",
        "fn test(a: Array<i64>) { let f = || a[0]; println(f()); }",
        "fn test(a: Array<i64>) { let b = a.freeze(); println(b[0]); }",
        "fn test(a: Array<Array<i64>>) -> Array<Array<i64>> { a.concat(a) }",
        "fn test(a: Array<i64>) -> i64 { let b: Option<Array<i64>> = Some(a); b.unwrap()[0] }",
        "fn read(f: fn() -> i64) -> i64 { f() } fn test(a: Array<i64>) -> i64 { read(|| a[0]) }",
        "fn test(a: Array<i64>) -> Array<Array<i64>> { let result: Array<Array<i64>> = []; result.push(a); result }",
        "fn test(a: &mut [i64; 1]) { a[0] = 2; } fn main() { let mut a: [i64; 1] = [1]; test(&mut a); }",
    ] {
        let errors = errors(source);
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }
}

#[test]
fn array_argument_access_graph_scales_with_alias_edges() {
    for count in [16, 64, 256] {
        let mut source = String::from("fn test(a: Array<i64>) { let a0 = a;");
        for i in 1..count {
            source.push_str(&format!("let a{i} = a{};", i - 1));
        }
        source.push_str(&format!("a{}[0] = 2; }}", count - 1));
        EDGE_VISITS.set(0);
        assert!(
            errors(&source)
                .iter()
                .any(|d| d.message.contains("read-only array argument"))
        );
        let visits = EDGE_VISITS.get();
        assert!(visits <= 4 * count + 8, "count={count}, edges={visits}");
        println!("aliases={count} propagated_edges={visits}");
    }
}

#[test]
fn array_argument_access_escape_boundaries() {
    for source in [
        "class Holder { pub a: Array<i64>; } class Mutator { pub n: i64; pub init(self, h: Holder) { h.a[0] = 2; self.n = 0; } } fn bad(a: Array<i64>) { let h = new Holder(a); let m = new Mutator(h); }",
        "class Globals { pub static mut a: Array<i64> = []; } fn bad(a: &Array<i64>) { Globals::a = a; }",
        "fn bad(a: Array<i64>) { let m = Mutex::new(a); lock m as b { b[0] = 2; } }",
        "fn bad(a: Array<i64>, ch: Channel<Array<i64>>) { select { ch.send(a) => {} } }",
        "fn consume(@sending a: Array<i64>) { a[0] = 2; } fn bad(a: Array<i64>) { consume(a); }",
        "class Holder { pub static f: fn(Array<i64>) = |a: Array<i64>| { a[0] = 2; }; }",
        "fn bad(a: [i64; 1]) { a[0] = 2; }",
        "fn replace(slot: &mut Array<i64>, input: Array<i64>) { slot = input; } fn bad(a: Array<i64>) { let mut b = [0]; replace(&mut b, a); b[0] = 2; }",
        "class Holder { pub a: Array<i64>; } fn replace(slot: &mut Holder, input: Array<i64>) { slot = new Holder(input); } fn bad(a: Array<i64>) { let mut b = new Holder([0]); replace(&mut b, a); b.a[0] = 2; }",
        "fn bad(a: Array<Array<i64>>) { let copy = a.slice(0, 1); copy[0][0] = 2; }",
        "fn bad(a: Array<i64>) { let wrapped: Option<Array<i64>> = Some(a); wrapped.unwrap()[0] = 2; }",
    ] {
        let errors = errors(source);
        assert!(
            errors
                .iter()
                .any(|d| d.message.contains("read-only array argument")),
            "{source}: {errors:?}"
        );
    }
}

#[test]
fn array_argument_access_fanout_and_reference_outputs_scale() {
    for count in [8, 32, 128] {
        let params = (0..count)
            .map(|i| format!("b{i}: &mut Array<i64>,"))
            .collect::<String>();
        let stores = (0..count)
            .map(|i| format!("b{i} = input;"))
            .collect::<String>();
        let locals = (0..count)
            .map(|i| format!("let mut b{i} = [0];"))
            .collect::<String>();
        let args = (0..count)
            .map(|i| format!("&mut b{i},"))
            .collect::<String>();
        let source = format!(
            "fn spread({params} input: Array<i64>) {{ {stores} }} fn test(a: Array<i64>) {{ {locals} spread({args} a); b0[0] = 2; }}"
        );
        EDGE_VISITS.set(0);
        assert!(
            errors(&source)
                .iter()
                .any(|d| d.message.contains("read-only array argument"))
        );
        let visits = EDGE_VISITS.get();
        assert!(visits <= 32 * count + 32, "count={count}, edges={visits}");
        println!("reference_outputs={count} propagated_edges={visits}");
    }
}

#[test]
fn array_argument_access_fresh_outer_storage_retains_contained_access() {
    for constructor in [
        "[a]",
        "Array::with_len(1, a)",
        "Array<Array<i64>>::with_len(1, a)",
    ] {
        for mode in ["", "&"] {
            let prefix = format!("fn test(a: {mode}Array<i64>) {{ let rows = {constructor};");
            let accepted = format!("{prefix} rows[0] = [9]; }}");
            assert!(
                errors(&accepted).is_empty(),
                "{accepted}: {:?}",
                errors(&accepted)
            );
            for write in ["rows[0][0] = 9;", "let inner = rows[0]; inner.push(9);"] {
                let rejected = format!("{prefix} {write} }}");
                assert!(
                    errors(&rejected)
                        .iter()
                        .any(|d| d.message.contains("read-only array argument")),
                    "{rejected}"
                );
            }
        }
    }
    for source in [
        "fn test<T>(a: Array<T>, value: T) { let rows = Array<Array<T>>::with_len(1, a); rows[0] = [value]; }",
        "import std::collections::Array as Rows; fn test(a: Array<i64>) { let rows = Rows::with_len(1, a); rows[0] = [9]; }",
        "class Holder { pub a: Array<i64>; } fn test(a: Array<i64>) { let h = new Holder(a); let rows = Array<Holder>::with_len(1, h); rows[0] = new Holder([9]); }",
    ] {
        assert!(errors(source).is_empty(), "{source}: {:?}", errors(source));
    }
    for source in [
        "class Holder { pub a: Array<i64>; } fn test(a: Array<i64>) { let h = new Holder(a); let rows = Array<Holder>::with_len(1, h); rows[0].a[0] = 9; }",
        "class Other { pub static fn with_len(n: i64, a: Array<i64>) -> Array<i64> { a } } fn test(a: Array<i64>) { let alias = Other::with_len(1, a); alias[0] = 9; }",
    ] {
        assert!(
            errors(source)
                .iter()
                .any(|d| d.message.contains("read-only array argument")),
            "{source}"
        );
    }
}

#[test]
fn array_argument_access_fresh_constructor_edges_scale() {
    for count in [16, 64, 256] {
        let mut source = String::from("fn test(a: Array<i64>) {");
        for i in 0..count {
            source.push_str(&format!(
                "let rows{i} = Array::with_len(1, a); rows{i}[0] = [9];"
            ));
        }
        source.push('}');
        EDGE_VISITS.set(0);
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let visits = EDGE_VISITS.get();
        assert!(visits <= 12 * count + 8, "count={count}, edges={visits}");
        println!("fresh_constructors={count} propagated_edges={visits}");
    }
}

// Diagnostic perspectives: direct/aliased/loop-carried/nested/fixed writes;
// all eight public mutators; field writes; mutable array/element/field
// forwarding; opaque function/static/method/constructor/callback calls;
// a copy-only receiver and a user method named push; field/static storage;
// ownership transfer; read-only value/reference modes; human/JSON output;
// primary call/write locations, secondary origins, conditional help, dedup;
// mixed reasons sharing an origin and deterministic requirement scaling.
#[test]
fn array_argument_access_reason_diagnostics_and_output() {
    use crate::diagnostics::{SourceMap, reporter};
    let definitions = "class Holder { pub a: Array<i64>; pub fn inspect(self) -> i64 { self.a[0] } pub fn push(self) {} pub static fn inspect_static(h: &mut Holder) { let mut read: fn() -> Array<i64> = || h.a; callback(&mut read); } } class Sink { pub init(self, h: &mut Holder) { let mut read: fn() -> Array<i64> = || h.a; callback(&mut read); } } class Copier { pub fn extend(self, values: Array<i64>) {} } class Globals { pub static mut a: Array<i64> = []; } fn inspect(h: &mut Holder) { let mut read: fn() -> Array<i64> = || h.a; callback(&mut read); } fn callback(f: &mut fn() -> Array<i64>) { f(); } fn forward(a: &mut Array<i64>) {} fn scalar(x: &mut i64) {}";
    let mut cases = vec![
        ("a[0] = 2;", "a[0] = 2", AccessReason::ElementWrite),
        (
            "let b = a; b[0] = 2;",
            "b[0] = 2",
            AccessReason::ElementWrite,
        ),
        (
            "let mut b = [0]; while false { b[0] = 2; b = a; }",
            "b[0] = 2",
            AccessReason::ElementWrite,
        ),
        (
            "let rows = [a]; rows[0][0] = 2;",
            "rows[0][0] = 2",
            AccessReason::ElementWrite,
        ),
        (
            "let f = || a; let b = f(); b[0] = 2;",
            "b[0] = 2",
            AccessReason::ElementWrite,
        ),
        (
            "let mut b = a; forward(&mut b);",
            "&mut b",
            AccessReason::MutableReference,
        ),
        (
            "scalar(&mut a[0]);",
            "&mut a[0]",
            AccessReason::MutableReference,
        ),
        (
            "let h = new Holder(a); forward(&mut h.a);",
            "&mut h.a",
            AccessReason::MutableReference,
        ),
        (
            "let mut h = new Holder(a); inspect(&mut h);",
            "inspect(&mut h)",
            AccessReason::UnprovenCall,
        ),
        (
            "let mut h = new Holder(a); Holder::inspect_static(&mut h);",
            "Holder::inspect_static(&mut h)",
            AccessReason::UnprovenCall,
        ),
        (
            "let mut h = new Holder(a); let sink = new Sink(&mut h);",
            "new Sink(&mut h)",
            AccessReason::UnprovenCall,
        ),
        ("opaque(|| a);", "opaque(|| a)", AccessReason::Store(None)),
        (
            "let h = external; h.a = a;",
            "a;",
            AccessReason::Store(None),
        ),
        (
            "Globals::a = a;",
            "Globals::a = a",
            AccessReason::Store(None),
        ),
        ("let m = Mutex::new(a);", "a", AccessReason::Transfer(None)),
    ];
    cases.extend([
        (
            "a.push(2);",
            "a.push(2)",
            AccessReason::MutatingMethod("push"),
        ),
        ("a.pop();", "a.pop()", AccessReason::MutatingMethod("pop")),
        (
            "a.fill(2);",
            "a.fill(2)",
            AccessReason::MutatingMethod("fill"),
        ),
        (
            "a.insert(0, 2);",
            "a.insert(0, 2)",
            AccessReason::MutatingMethod("insert"),
        ),
        (
            "a.remove(0);",
            "a.remove(0)",
            AccessReason::MutatingMethod("remove"),
        ),
        (
            "a.swap(0, 0);",
            "a.swap(0, 0)",
            AccessReason::MutatingMethod("swap"),
        ),
        (
            "a.sort();",
            "a.sort()",
            AccessReason::MutatingMethod("sort"),
        ),
        (
            "let mut compare:fn(i64,i64)->bool=|x: i64, y: i64| x < y; a.sort_by(&mut compare);",
            "a.sort_by(&mut compare)",
            AccessReason::MutatingMethod("sort_by"),
        ),
    ]);
    for mode in ["", "&"] {
        for (body, operation, reason) in &cases {
            let program = format!(
                "{definitions} fn test(a: {mode}Array<i64>,external:&mut Holder,opaque:&mut fn(fn()->Array<i64>)) {{ {body} }}"
            );
            let source = format!("import std::collections::Array; {program}");
            let errors = errors(&program);
            let reason = if mode.is_empty() && *reason == AccessReason::Store(None) {
                // Known storage exports a caller-side precondition, and a
                // function value receives its by-value arguments read-only.
                // The explicit shared-reference row below must still reject.
                assert!(errors.is_empty(), "{program}: {errors:?}");
                continue;
            } else {
                reason
            };
            assert_eq!(errors.len(), 1, "{program}: {errors:?}");
            let diagnostic = &errors[0];
            let expected_code = match reason {
                AccessReason::Store(None)
                | AccessReason::Transfer(None)
                | AccessReason::UnprovenCall => ErrorCode::E2408,
                _ => ErrorCode::E0301,
            };
            assert_eq!(diagnostic.code, expected_code, "{program}: {diagnostic:?}");
            let primary = diagnostic.primary_span().unwrap();
            let origin = diagnostic
                .labels
                .iter()
                .find(|l| l.kind == crate::diagnostics::label::LabelKind::Secondary)
                .unwrap()
                .span;
            assert_eq!(&source[origin.start..origin.end], "a");
            let expected_start = source.rfind(operation).unwrap();
            // AST spans identify the operation token (the method name or
            // index bracket), not necessarily the whole expression.
            assert!(
                primary.start >= expected_start && primary.start < expected_start + operation.len(),
                "{program}: {diagnostic:?}"
            );
            assert!(
                primary.end > primary.start && primary.end <= expected_start + operation.len() + 1,
                "{program}: {diagnostic:?}"
            );
            if matches!(reason, AccessReason::MutableReference) {
                assert!(
                    diagnostic
                        .helps
                        .iter()
                        .any(|help| help.contains("parameter as `&mut`")
                            && help.contains("with `&mut` at its call site"))
                );
            }
            let expected = reason.diagnostic(primary, origin);
            assert_eq!(diagnostic, &expected, "{program}");
            let json = serde_json::to_value(diagnostic.public_view()).unwrap();
            assert_eq!(json["code"], expected_code.as_str());
            assert_eq!(json["message"], diagnostic.message);
            assert_eq!(
                json["labels"],
                serde_json::to_value(&diagnostic.labels).unwrap()
            );
            assert_eq!(
                json["helps"],
                serde_json::to_value(&diagnostic.helps).unwrap()
            );
            let mut output = Vec::new();
            reporter::emit_with(
                diagnostic,
                &SourceMap::new("reason.wi", source),
                &mut output,
            )
            .unwrap();
            let human = String::from_utf8(output).unwrap();
            assert!(human.contains(&format!("error[{}]", expected_code.as_str())));
            assert!(human.contains(&diagnostic.message));
            for label in &diagnostic.labels {
                assert!(human.contains(&label.message));
            }
            assert!(human.contains(&diagnostic.helps[0]));
            if *reason == AccessReason::UnprovenCall {
                assert_eq!(json["undetermined"], true);
                assert!(
                    diagnostic
                        .message
                        .contains("cannot establish read-only behavior")
                );
                assert!(!human.contains("`&mut`"));
                assert!(human.contains("keep the input read-only"));
                assert!(human.contains("indexed reads"));
            } else {
                assert!(json.get("undetermined").is_none());
            }
        }
    }
}

#[test]
fn array_argument_access_field_and_fixed_write_reasons() {
    for (source, reason) in [
        (
            "fn test(a: [i64; 1]) { a[0] = 9; }",
            AccessReason::ElementWrite,
        ),
        (
            "class Item { pub n: i64; } fn test(a: Array<Item>) { a[0].n = 9; }",
            AccessReason::FieldWrite,
        ),
    ] {
        let diagnostics = errors(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        let d = &diagnostics[0];
        assert_eq!(
            d.message,
            reason
                .diagnostic(d.labels[0].span, d.labels[1].span)
                .message
        );
        assert_eq!(
            d.labels[0].message,
            reason.diagnostic(d.labels[0].span, d.labels[1].span).labels[0].message
        );
    }
}

#[test]
fn array_argument_access_mixed_reasons_scale_without_duplicate_reports() {
    for count in [16, 64, 256] {
        let mut source = String::from(
            "class Holder { pub a: Array<i64>; pub fn inspect(self) {} } fn test(a: Array<i64>) { let h = new Holder(a);",
        );
        for _ in 0..count {
            source.push_str("a[0] = 2; h.inspect();");
        }
        source.push('}');
        EDGE_VISITS.set(0);
        let diagnostics = errors(&source);
        assert_eq!(diagnostics.len(), count);
        assert_eq!(diagnostics.iter().filter(|d| d.undetermined).count(), 0);
        assert_eq!(
            diagnostics
                .iter()
                .filter(|d| d.labels[0].message == "this assignment writes an array element")
                .count(),
            count
        );
        let visits = EDGE_VISITS.get();
        assert!(visits <= count * 12 + 32, "{count}: {visits}");
        println!(
            "mixed_operations={} diagnostics={} propagated_edges={visits}",
            count * 2,
            diagnostics.len()
        );
    }
}

#[test]
fn array_method_effects_reads_ignore_other_instance_writes() {
    for mode in ["", "&"] {
        for body in ["return self.c;", "return 1;", "return self.read();"] {
            let source = format!(
                "class G {{ pub c:i64; pub fn read(self)->i64 {{ return self.c; }} pub fn cost(self)->i64 {{ {body} }} }} fn total(gs:{mode}Array<G>)->i64 {{ return gs[0].cost(); }} fn main() {{let g=new G(3);g.c=2;}}"
            );
            assert!(
                errors(&source).is_empty(),
                "{source}: {:?}",
                errors(&source)
            );
        }
    }
}
#[test]
fn array_method_effects_writes_have_one_field_witness() {
    for body in ["self.c=2;", "self.write();"] {
        let source = format!(
            "class G {{pub c:i64;pub fn write(&mut self) {{self.c=3;}} pub fn change(&mut self) {{{body}}}}} fn total(gs:Array<G>) {{gs[0].change();}} fn main(){{}}"
        );
        let diagnostics = errors(&source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0]
                .labels
                .iter()
                .any(|l| l.message.contains("field `c` is written here")),
            "{diagnostics:?}"
        );
        assert!(diagnostics[0].helps[0].contains("`&mut`"));
    }
}

#[test]
fn array_method_effects_override_families() {
    for mode in ["", "&"] {
        for mutates in [false, true] {
            let body = if mutates {
                "self.c=4;return self.c;"
            } else {
                "return super.cost();"
            };
            let receiver = if mutates { "&mut self" } else { "self" };
            let source = format!(
                "open class G {{pub c:i64;pub open fn cost({receiver})->i64 {{return self.c;}}}} class H extends G {{pub override fn cost({receiver})->i64 {{{body}}}}} fn total(gs:{mode}Array<G>)->i64 {{return gs[0].cost();}} fn main(){{let g=new G(3);g.c=2;}}"
            );
            let diagnostics = errors(&source);
            assert_eq!(
                diagnostics.len(),
                usize::from(mutates),
                "{source}: {diagnostics:?}"
            );
        }
    }
}

#[test]
fn array_method_effects_parameter_and_storage_perspectives() {
    let cases = [
        (
            "generic read",
            "class G<T>{pub c:T;pub fn cost(self)->T{return self.c;}} fn read(a:Array<G<i64>>)->i64{return a[0].cost();} fn main(){let g=new G<i64>(1);g.c=2;}",
            false,
        ),
        (
            "generic write",
            "class G<T>{pub c:T;pub fn set(&mut self,x:T){self.c=x;}} fn read(a:Array<G<i64>>){a[0].set(2);} fn main(){}",
            true,
        ),
        (
            "constructor",
            "class G{pub c:i64;pub init(self){self.c=1;} pub fn cost(self)->i64{return self.c;}} fn read(a:Array<G>)->i64{return a[0].cost();} fn main(){}",
            false,
        ),
        (
            "other field",
            "class G{pub c:i64;pub d:i64;pub fn cost(self)->i64{return self.c;}} fn read(a:Array<G>)->i64{return a[0].cost();} fn main(){let g=new G(1,2);g.d=3;}",
            false,
        ),
        (
            "frozen read",
            "class G{pub c:i64;pub fn cost(self)->i64{return self.c;}} fn read(a:FrozenArray<G>)->i64{return a[0].cost();} fn main(){let g=new G(1);g.c=2;}",
            false,
        ),
        (
            "mutable input",
            "class G{pub c:i64;pub fn set(&mut self){self.c=2;}} fn write(a:&mut Array<G>){a[0].set();} fn main(){let mut a=[new G(1)];write(&mut a);}",
            false,
        ),
        (
            "callee root",
            "class G{pub c:i64;} fn bad(a:Array<G>){a[0].c=2;} fn caller(a:Array<G>){bad(a);} fn main(){}",
            true,
        ),
        (
            "read alias",
            "class G{pub c:i64;pub fn cost(self)->i64{return self.c;}} fn read(a:Array<G>)->i64{let b=a;let g=b[0];return g.cost();} fn main(){let g=new G(1);g.c=2;}",
            false,
        ),
        (
            "write alias",
            "class G{pub c:i64;pub fn set(&mut self){self.c=2;}} fn write(a:Array<G>){let b=a;let g=b[0];g.set();} fn main(){}",
            true,
        ),
        (
            "recursive read",
            "class G{pub c:i64;pub fn cost(self,n:i64)->i64{if n==0{return self.c;}return self.cost(n-1);}} fn read(a:Array<G>)->i64{return a[0].cost(2);} fn main(){let g=new G(1);g.c=2;}",
            false,
        ),
        (
            "recursive write",
            "class G{pub c:i64;pub fn set(&mut self,n:i64){if n==0{self.c=2;}else{self.set(n-1);}}} fn write(a:Array<G>){a[0].set(2);} fn main(){}",
            true,
        ),
    ];
    for (name, source, rejected) in cases {
        let diagnostics = errors(source);
        assert_eq!(!diagnostics.is_empty(), rejected, "{name}: {diagnostics:?}");
        if name == "callee root" {
            assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        }
    }
}

#[test]
fn array_method_effects_transfer_boundaries_and_callee_roots() {
    for (call, rejected) in [
        ("let t=spawn a[0].cost();t.join();", false),
        ("let t=spawn a[0].change();t.join();", true),
        ("ch.send(a[0]);", true),
    ] {
        let source = format!(
            "class G{{pub c:i64;pub fn cost(self)->i64{{return self.c;}}pub fn change(&mut self){{self.c=3;}}}} fn check(a:Array<G>,ch:Channel<G>){{{call}}} fn main(){{let g=new G(1);g.c=2;}}"
        );
        let diagnostics = errors(&source);
        assert_eq!(
            !diagnostics.is_empty(),
            rejected,
            "{source}: {diagnostics:?}"
        );
        assert!(
            diagnostics.iter().all(|d| matches!(
                d.code,
                ErrorCode::E0301 | ErrorCode::E2408 | ErrorCode::E2402
            )),
            "{diagnostics:?}"
        );
    }
    let diagnostics = errors(
        "class G{pub c:i64;} class Worker{pub fn bad(self,a:Array<G>){a[0].c=2;}} fn caller(a:Array<G>){new Worker().bad(a);} fn main(){}",
    );
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code, ErrorCode::E0301);
}

#[test]
fn array_method_effects_free_helpers_and_frozen_aliases() {
    for (body, rejected) in [("return g.c;", false), ("g.c=9;return g.c;", true)] {
        let mode = if rejected { "&mut " } else { "" };
        let source = format!(
            "class G{{pub c:i64;pub fn cost({mode}self)->i64{{return helper({mode}self);}}}} fn helper(g:{mode}G)->i64{{{body}}} fn read(a:Array<G>)->i64{{return a[0].cost();}} fn main(){{let g=new G(1);g.c=2;}}"
        );
        let diagnostics = errors(&source);
        assert_eq!(!diagnostics.is_empty(), rejected, "{diagnostics:?}");
        if rejected {
            assert!(
                diagnostics[0]
                    .labels
                    .iter()
                    .any(|l| l.message.contains("field `c` is written here")),
                "{diagnostics:?}"
            );
        }
    }
    let diagnostics = errors(
        "class G{pub c:i64;pub fn change(&mut self){self.c=9;}} fn check(a:Array<G>){a.freeze()[0].change();}fn main(){}",
    );
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
}

#[test]
fn array_method_effects_receiver_alias_reads_and_writes() {
    for mode in ["", "&"] {
        for alias in [
            "let g=self;",
            "let first=self;let g=first;",
            "let g=self;{let g=1;let value=g+1;}",
            "let g=self;{let mut g=1;g=2;let value=g+1;}",
            "let g=self;{let inner=g;inner.cost();}",
        ] {
            for (operation, mutates) in [("cost", false), ("change", true)] {
                let receiver = if mutates { "&mut self" } else { "self" };
                let source = format!(
                    "class G{{pub c:i64;pub fn cost(self)->i64{{return self.c;}}pub fn change(&mut self)->i64{{self.c=3;return self.c;}}pub fn indirect({receiver})->i64{{{alias}return g.{operation}();}}}} fn read(a:{mode}Array<G>)->i64{{return a[0].indirect();}}fn main(){{let g=new G(1);g.c=2;}}"
                );
                let diagnostics = errors(&source);
                assert_eq!(
                    diagnostics.len(),
                    usize::from(mutates),
                    "{source}: {diagnostics:?}"
                );
                if mutates {
                    let d = &diagnostics[0];
                    assert_eq!(d.code, ErrorCode::E0301);
                    assert!(
                        d.labels
                            .iter()
                            .any(|l| l.message.contains("field `c` is written here")),
                        "{d:?}"
                    );
                    assert!(d.helps[0].contains("`&mut`"));
                    assert!(d.helps[0].contains("FrozenArray"));
                }
            }
        }
    }
}
#[test]
fn array_method_effects_receiver_alias_shadow_and_rebind_keep_read_contracts() {
    for body in [
        "let mut g=self;g=other;return g.cost();",
        "let mut g=self;while false{g.cost();g=other;}return 1;",
    ] {
        let source = format!(
            "class G{{pub c:i64;pub fn cost(self)->i64{{return self.c;}}pub fn indirect(self,other:G)->i64{{{body}}}}}fn read(a:Array<G>,g:G)->i64{{return a[0].indirect(g);}}fn main(){{let g=new G(1);g.c=2;}}"
        );
        assert!(errors(&source).is_empty(), "{source}");
        let writer = source
            .replace("return self.c;", "self.c=7;return self.c;")
            .replace("fn cost(self)", "fn cost(&mut self)");
        assert!(
            errors(&writer).iter().any(|d| d.code == ErrorCode::E0301),
            "{writer}"
        );
    }
}

#[test]
fn array_interface_dispatch_reads() {
    for mode in ["", "&"] {
        for (decl, element, body) in [
            (
                "interface R {fn read(self)->i64;} class A implements R {pub n:i64;pub fn read(self)->i64 {self.n}}",
                "R",
                "a[0].read()",
            ),
            (
                "interface R {fn read(self)->i64 {7}} class A implements R {}",
                "R",
                "a[0].read()",
            ),
            (
                "interface R<T> {fn read(self)->T;} class A implements R<i64> {pub fn read(self)->i64 {7}}",
                "R<i64>",
                "a[0].read()",
            ),
            (
                "interface R {fn read(self)->i64;} class A implements R {pub fn read(self)->i64 {7}}",
                "Array<R>",
                "a[0][0].read()",
            ),
            (
                "interface R {fn read(self)->i64;} class A implements R {pub fn read(self)->i64 {7}}",
                "Option<R>",
                "a[0].unwrap().read()",
            ),
            ("class A {pub fn read(self)->i64 {7}}", "A", "a[0].read()"),
            (
                "interface R {fn read(self)->i64;} class A implements R {pub n:i64;pub fn read(self)->i64 {let f=|| self.n; f()}}",
                "R",
                "a[0].read()",
            ),
            (
                "interface R {fn read(self)->i64;} open class A implements R {pub open fn read(self)->i64 {7}} class B extends A {pub override fn read(self)->i64 {8}}",
                "R",
                "a[0].read()",
            ),
            (
                "interface R {fn read(self)->i64;} interface S extends R {} class A implements S {pub fn read(self)->i64 {7}}",
                "R",
                "a[0].read()",
            ),
            (
                "interface R {fn read(self)->i64;} class A implements R {pub fn helper(self)->i64 {7} pub fn read(self)->i64 {self.helper()}}",
                "R",
                "a[0].read()",
            ),
            (
                "interface R {fn read(self)->i64;} class A implements R {pub fn read(self)->i64 {7}} class B implements R {pub fn read(self)->i64 {8}}",
                "R",
                "let mut n=0;for r in a {n+=r.read();} n",
            ),
        ] {
            let source = format!("{decl} fn total(a:{mode}Array<{element}>)->i64 {{{body}}}");
            assert!(
                interface_errors(&source).is_empty(),
                "{source}: {:?}",
                interface_errors(&source)
            );
        }
    }
}

#[test]
fn array_interface_dispatch_reports_concrete_write() {
    for body in [
        "self.n=1;1",
        "let f=|| {self.n=2;self.n}; f()",
        "self.n=other();self.n",
    ] {
        let source = format!(
            "fn other()->i64 {{1}} interface R {{fn read(&mut self)->i64;}} class Bad implements R {{pub n:i64;pub fn read(&mut self)->i64 {{{body}}}}} fn total(a:Array<R>)->i64 {{a[0].read()}}"
        );
        let diagnostics = interface_errors(&source);
        let diagnostic = diagnostics
            .iter()
            .find(|e| e.code == ErrorCode::E0301)
            .unwrap_or_else(|| panic!("{source}: {diagnostics:?}"));
        let rendered = format!("{diagnostic:?}");
        assert!(
            rendered.contains("n") && rendered.contains("FrozenArray"),
            "{rendered}"
        );
    }
}

fn interface_errors(source: &str) -> Vec<Diagnostic> {
    let source = format!("import std::collections::Array; {source}");
    let (mut program, parse_errors) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap()).parse();
    assert!(parse_errors.is_empty(), "{parse_errors:?}");
    let desugared = crate::desugar::DesugarPass::run(&mut program, &mut []);
    assert!(
        desugared.diagnostics.is_empty(),
        "{:?}",
        desugared.diagnostics
    );
    let mut checker = TypeChecker::new();
    crate::register_prelude(&mut checker).unwrap();
    checker.check_program(&program);

    checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

#[test]
fn array_interface_dispatch_distinguishes_scalar_copies_from_mutable_exposure() {
    let copied = interface_errors(
        "class Sink {pub n:i64;} interface R {fn read(self)->i64;} class Good implements R {pub n:i64;pub fn read(self)->i64 {let x=new Sink(self.n);x.n}} fn total(a:Array<R>)->i64 {a[0].read()}",
    );
    assert!(copied.is_empty(), "{copied:?}");
    let explicit = interface_errors(
        "class Sink {pub n:i64;pub init(self,n:i64){self.n=n;}} interface R {fn read(self)->i64;} class Good implements R {pub n:i64;pub fn read(self)->i64 {let x=new Sink(self.n);x.n}} fn total(a:Array<R>)->i64 {a[0].read()}",
    );
    assert!(explicit.is_empty(), "{explicit:?}");
    for (declarations, body) in [
        (
            "class Sink {pub static mut value:i64=0;}",
            "Sink::value=self.n;1",
        ),
        (
            "class Sink {pub static mut value:i64=0;pub n:i64;pub init(self,n:i64){self.n=n;Sink::value=n;}}",
            "let x=new Sink(self.n);x.n",
        ),
        ("fn worker(n:i64)->i64{n}", "let t=spawn worker(self.n);1"),
        ("", "let f=|| {self.n=2;};f();1"),
    ] {
        let receiver = if body.contains("self.n=2") {
            "&mut self"
        } else {
            "self"
        };
        let source = format!(
            "{declarations} interface R {{fn read({receiver})->i64;}} class Bad implements R {{pub n:i64;pub fn read({receiver})->i64 {{{body}}}}} fn total(a:Array<R>)->i64 {{a[0].read()}}"
        );
        let diagnostics = interface_errors(&source);
        if body.contains("self.n=2") {
            assert!(
                diagnostics.iter().any(|e| e.code == ErrorCode::E0301),
                "{source}: {diagnostics:?}"
            );
        } else {
            // Scalar copies, including one handed to a task, do not expose the
            // read-only receiver's storage.
            assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
        }
    }
}

#[test]
fn array_interface_dispatch_returned_storage_keeps_readonly_provenance() {
    let declarations = "interface R {fn leak(self)->Array<i64>;} class Bad implements R {pub data:Array<i64>;pub fn leak(self)->Array<i64>{self.data}}";
    check_capabilities(
        &format!("{declarations}fn take(a:Array<R>)->Array<i64>{{a[0].leak()}}"),
        None,
    );
    check_capabilities(
        &format!("{declarations}fn take(a:Array<R>){{a[0].leak()[0]=9;}}"),
        Some(ErrorCode::E0301),
    );
}

#[test]
fn array_interface_dispatch_inherited_span_keeps_unsafe_sibling() {
    let source = "interface R {fn read(&mut self)->i64;} interface S extends R {} class Bad implements R {pub n:i64;pub fn read(&mut self)->i64{self.n=1;1}} class Good implements S {pub fn read(&mut self)->i64{2}} fn total(a:Array<R>)->i64{a[0].read()}";
    let diagnostics = interface_errors(source);
    let write = "import std::collections::Array; ".len() + source.find("self.n=1").unwrap();
    assert!(
        diagnostics.iter().any(|e| e.code == ErrorCode::E0301
            && e.array_evidence_witness.is_some_and(|at| at.start == write)),
        "{diagnostics:?}"
    );
}

#[test]
fn array_aggregate_read_summaries() {
    for mode in ["", "&"] {
        for body in [
            "return match p { P::Small(_) => 1, P::Blob(xs) => xs.len() };",
            "return size2(p);",
        ] {
            let source = format!(
                "enum P {{ Small(i64), Blob(Array<i64>) }} fn size2(p:P)->i64 {{ return match p {{ P::Small(_) => 1, P::Blob(xs) => xs.len() }}; }} fn size(p:P)->i64 {{ {body} }} fn run(ops:{mode}Array<P>)->i64 {{ let mut t=0; for p in ops {{ t += size(p); }} return t; }}"
            );
            let found = errors(&source);
            assert!(found.is_empty(), "{source}: {found:?}");
        }
    }
}

#[test]
fn array_aggregate_store_diagnostic_is_local() {
    let source = "class Hold { pub seats:Array<i64>; } class Engine { pub holds:Array<Hold>; pub ids:Array<i64>; pub fn tick(self) {} pub fn hold(&mut self,seats:&Array<i64>) { self.tick(); self.holds.push(new Hold(seats)); self.ids.push(1); } }";
    let found = errors(source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].message.contains("writable storage"), "{found:?}");
}

#[test]
fn array_aggregate_summary_perspectives() {
    let cases = [
        (
            "enum P { Blob(Array<i64>) }",
            "fn read(p:P)->i64 {match p {P::Blob(xs)=>xs.len()}}",
            "P",
            "read(p)",
            true,
        ),
        (
            "class P {pub xs:Array<i64>;}",
            "fn read(p:P)->i64 {p.xs.len()}",
            "P",
            "read(p)",
            true,
        ),
        (
            "class P {pub xs:Array<i64>;}",
            "fn read(p:P)->i64 {p.xs.push(1);0}",
            "P",
            "read(p)",
            false,
        ),
        (
            "enum P { Blob(Array<i64>) }",
            "fn read(p:P)->i64 {match p {P::Blob(xs)=>{xs.push(1);}};0}",
            "P",
            "read(p)",
            false,
        ),
        (
            "",
            "fn read(p:Option<Array<i64>>)->i64 {p.unwrap().len()}",
            "Option<Array<i64>>",
            "read(p)",
            true,
        ),
        (
            "",
            "fn read(p:Option<Array<i64>>)->i64 {p.unwrap().push(1);0}",
            "Option<Array<i64>>",
            "read(p)",
            false,
        ),
        (
            "enum P { Blob(Array<i64>) } enum Outer { Wrapped(P) }",
            "fn read(p:Outer)->i64 {match p {Outer::Wrapped(P::Blob(xs))=>xs.len()}}",
            "Outer",
            "read(p)",
            true,
        ),
        (
            "enum P { Blob(Array<i64>) } enum Outer { Wrapped(P) }",
            "fn read(p:Outer)->i64 {match p {Outer::Wrapped(P::Blob(xs))=>{xs.push(1);}};0}",
            "Outer",
            "read(p)",
            false,
        ),
        (
            "class Inner {pub xs:Array<i64>;} class P {pub inner:Inner;}",
            "fn read(p:P)->i64 {p.inner.xs.len()}",
            "P",
            "read(p)",
            true,
        ),
        (
            "enum P { Blob(Array<i64>) }",
            "fn read(p:P)->i64 {recur(p,2)} fn recur(p:P,n:i64)->i64 {if n>0 {return recur(p,n-1);} return match p {P::Blob(xs)=>xs.len()};}",
            "P",
            "read(p)",
            true,
        ),
        (
            "enum P { Blob(Array<i64>) }",
            "fn read(p:P)->i64 {recur(p,2)} fn recur(p:P,n:i64)->i64 {if n>0 {return recur(p,n-1);} match p {P::Blob(xs)=>{xs.push(1);}};return 0;}",
            "P",
            "read(p)",
            false,
        ),
        (
            "enum P { Blob(Array<i64>) }",
            "fn read(p:P)->i64 {match p {P::Blob(xs)=>xs.len()}}",
            "P",
            "(spawn read(p)).join()",
            true,
        ),
        (
            "enum P { Blob(Array<i64>) }",
            "fn read(p:P)->i64 {match p {P::Blob(xs)=>{xs.push(1);}};0}",
            "P",
            "(spawn read(p)).join()",
            false,
        ),
        (
            "enum P { Blob(Array<i64>) } interface Reader {fn read(self,p:P)->i64;} class R implements Reader {pub fn read(self,p:P)->i64 {match p {P::Blob(xs)=>xs.len()}}}",
            "fn read(p:P,r:Reader)->i64 {r.read(p)}",
            "P",
            "read(p,new R())",
            true,
        ),
        (
            "enum P { Blob(Array<i64>) } interface Reader<T> {fn read(self,p:T)->i64;} class R implements Reader<P> {pub fn read(self,p:P)->i64 {match p {P::Blob(xs)=>xs.len()}}}",
            "",
            "P",
            "new R().read(p)",
            true,
        ),
    ];
    for mode in ["", "&"] {
        for (defs, helpers, element, call, accepted) in cases {
            let call = if call.starts_with('{') {
                format!("let value={call}; value")
            } else {
                call.to_owned()
            };
            let source = format!(
                "{defs} {helpers} fn run(ops:{mode}Array<{element}>)->i64 {{let mut total=0;for p in ops {{total += {call};}}total}}"
            );
            let found = errors(&source);
            assert_eq!(found.is_empty(), accepted, "{source}: {found:?}");
            if !accepted {
                assert!(
                    found.iter().any(|e| e.message.contains("read-only")),
                    "{found:?}"
                );
            }
        }
    }
}

#[test]
fn array_aggregate_external_storage_aliases() {
    for store in [
        "self.rows.push(xs)",
        "let rows=self.rows; rows.push(xs)",
        "let engine=self; engine.rows.push(xs)",
    ] {
        let source = format!(
            "class Engine {{pub rows:Array<Array<i64>>;pub ids:Array<i64>;pub fn tick(self) {{}} pub fn add(&mut self,xs:Array<i64>) {{self.tick();{store};self.ids.push(1);self.tick();}}}}"
        );
        let found = errors(&source);
        assert!(found.is_empty(), "{source}: {found:?}");
        let borrowed = source.replace("xs:Array<i64>", "xs:&Array<i64>");
        let found = errors(&borrowed);
        assert_eq!(found.len(), 1, "{borrowed}: {found:?}");
        assert!(found[0].message.contains("writable storage"), "{found:?}");
    }
}

#[test]
fn array_aggregate_reference_helper() {
    let source = "enum P {Blob(Array<i64>)} fn size(p:&P)->i64 {match p {P::Blob(xs)=>xs.len()}} fn forward(p:&P)->i64 {size(&p)} fn run(ops:&Array<P>)->i64 {let mut n=0;for p in ops {n+=forward(&p);}n}";
    let found = errors(source);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn array_aggregate_typed_shadow_receivers() {
    for (body, valid) in [("return self.c;", true), ("self.c=3;return self.c;", false)] {
        let source = format!(
            "class G{{pub c:i64;pub fn cost(self)->i64{{{body}}}pub fn indirect(self,other:G)->i64{{let g=self;{{let g=other;g.cost();}}return g.cost();}}}}fn read(a:Array<G>,g:G)->i64{{return a[0].indirect(g);}}fn main(){{let g=new G(1);g.c=2;}}"
        );
        assert_eq!(errors(&source).is_empty(), valid, "{source}");
    }
}

#[test]
fn array_aggregate_receiver_calls_do_not_acquire_store_taint() {
    for generic in [false, true] {
        let (interface, implementation, receiver) = if generic {
            (
                "interface Store<T>{fn name(self)->String;fn put(self,p:T);}",
                "Store<P>",
                "Store<P>",
            )
        } else {
            (
                "interface Store{fn name(self)->String;fn put(self,p:P);}",
                "Store",
                "Store",
            )
        };
        for target in [receiver, "S"] {
            for body in ["", "self.rows.push(p);"] {
                let (interface, body, mode, argument) = if body.is_empty() {
                    (interface.to_owned(), body, "", "value")
                } else {
                    (
                        interface.replace("put(self,p:", "put(&mut self,p:&mut "),
                        body,
                        "&mut ",
                        "&mut value",
                    )
                };
                let source = format!(
                    "enum P{{Blob(Array<i64>)}} {interface} class S implements {implementation}{{pub rows:Array<P>;pub fn name(self)->String{{return \"s\";}}pub fn put({mode}self,p:{mode}P){{{body}}}}}fn run(s:{mode}{target},xs:Array<P>){{println(s.name());for p in xs{{let mut value=p;s.put({argument});}}println(s.name());}}"
                );
                let found = errors(&source);
                assert_eq!(
                    found.len(),
                    usize::from(!body.is_empty()),
                    "{source}: {found:?}"
                );
                if let Some(d) = found.first() {
                    let span = d.primary_span().unwrap();
                    let full = format!("import std::collections::Array; {source}");
                    let start = full.find("s.put(").unwrap();
                    assert!((start..start + 18).contains(&span.start), "{d:?}");
                }
            }
        }
    }
}

#[test]
fn array_aggregate_transfer_summary_is_transitive() {
    let source = "enum P {Blob(Array<i64>)} fn take(@sending p:P) {} fn relay(p:P) {take(p);} fn run(xs:Array<P>) {for p in xs {relay(p);}}";
    let found = errors(source);
    assert!(
        !found.is_empty(),
        "transfer must not be certified as a read"
    );
}

#[test]
fn array_aggregate_external_alias_graph_scales() {
    for n in [16, 64, 256] {
        let mut source = String::from(
            "class Engine{pub rows:Array<Array<i64>>;}fn run(e:Engine,xs:Array<i64>){let e0=e;",
        );
        for i in 1..n {
            source.push_str(&format!("let e{i}=e{};", i - 1));
        }
        for i in 0..n {
            source.push_str(&format!("e{i}.rows.push(xs);"));
        }
        source.push('}');
        EXTERNAL_EDGE_VISITS.with(|c| c.set(0));
        let found = errors(&source);
        assert_eq!(found.len(), n, "{found:?}");
        let count = EXTERNAL_EDGE_VISITS.with(|c| c.get());
        assert!(count <= 32 * n + 4, "{n}: {count}");
        eprintln!("external_aliases_and_stores={n} external_edge_visits={count}");
    }
}

#[test]
fn array_aggregate_index_stores_and_fresh_construction() {
    for value in ["xs", "xs.slice(0,xs.len())"] {
        let source = format!(
            "class Engine{{pub rows:Array<Array<i64>>;pub ids:Array<i64>;pub fn tick(self){{}}pub fn add(&mut self,xs:&Array<i64>){{self.tick();self.rows[0]={value};self.ids.push(1);}}}}"
        );
        let found = errors(&source);
        assert_eq!(found.len(), usize::from(value == "xs"), "{found:?}");
        if let Some(d) = found.first() {
            assert!(d.message.contains("writable storage"), "{d:?}");
        }
    }
    let source = "class Fresh {pub rows:Array<Array<i64>>;pub init(self,xs:Array<i64>){self.rows=[];self.rows.push(xs);}} fn read(xs:Array<i64>)->i64 {let f=new Fresh(xs);f.rows[0].len()}";
    let found = errors(source);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn array_aggregate_constructor_fields_preserve_borrowed_access() {
    for body in [
        "self.rows=[xs];self.rows[0].push(9);",
        "self.rows=[];self.rows.push(xs);self.rows[0].push(9);",
    ] {
        let source = format!(
            "class Fresh{{pub rows:Array<Array<i64>>;pub init(self,xs:Array<i64>){{{body}}}}}"
        );
        let found = errors(&source);
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert!(
            found[0].code == ErrorCode::E0301 && found[0].message.contains("read-only"),
            "{found:?}"
        );
    }
}

#[test]
fn array_aggregate_generic_fields_keep_instantiation_identity() {
    let declarations = "class Wrapped<T>{pub value:T;}class Writer{pub n:i64;pub fn len(&mut self)->i64 {self.n=9;self.n}} fn safe(p:Wrapped<Array<i64>>)->i64 {p.value.len()} fn unsafe_read(p:&mut Wrapped<Writer>)->i64 {p.value.len()}";
    for (element, call, valid) in [
        ("Array<i64>", "safe", true),
        ("Writer", "unsafe_read", false),
    ] {
        let source = format!(
            "{declarations}fn run(xs:Array<Wrapped<{element}>>)->i64 {{{call}({}xs[0])}}",
            if valid { "" } else { "&mut " }
        );
        let found = errors(&source);
        assert_eq!(found.is_empty(), valid, "{source}: {found:?}");
    }
}

#[test]
fn array_aggregate_static_storage_requires_independent_values() {
    for mode in ["", "&"] {
        for (setup, store) in [
            ("", "Global::rows.push(VALUE)"),
            ("let rows=Global::rows;", "rows.push(VALUE)"),
            ("let rows=Global::rows;let alias=rows;", "alias.push(VALUE)"),
            ("", "Global::rows[0]=VALUE"),
            ("let rows=Global::rows;", "rows[0]=VALUE"),
            ("", "Global::nested[0].push(VALUE)"),
            ("let rows=Global::nested[0];", "rows.push(VALUE)"),
            ("", "Global::holder.rows.push(VALUE)"),
        ] {
            for (value, rejected) in [
                ("xs", true),
                ("xs.slice(0,xs.len())", false),
                ("[7]", false),
            ] {
                let operation = store.replace("VALUE", value);
                let source = format!(
                    "class Holder{{pub rows:Array<Array<i64>>;}}class Global{{pub static mut rows:Array<Array<i64>>=[[0]];pub static mut nested:Array<Array<Array<i64>>>=[[[0]]];pub static mut holder:Holder=new Holder([[0]]);}}fn store(xs:{mode}Array<i64>){{println(Global::rows.len());{setup}{operation};println(Global::rows.len());}}"
                );
                let found = errors(&source);
                assert_eq!(found.len(), usize::from(rejected), "{source}: {found:?}");
                if let Some(d) = found.first() {
                    assert_eq!(d.code, ErrorCode::E2408);
                    assert!(d.message.contains("writable storage"), "{d:?}");
                    assert!(d.helps.iter().any(|h| h.contains("copy")), "{d:?}");
                    let full = format!("import std::collections::Array; {source}");
                    let start = full.find(&operation).unwrap();
                    assert!(
                        (start..start + operation.len() + 1)
                            .contains(&d.primary_span().unwrap().start),
                        "{d:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn array_aggregate_static_alias_reachability_scales() {
    for n in [16, 64, 256] {
        let mut source = String::from(
            "class Global{pub static mut rows:Array<Array<i64>>=[];}fn store(xs:Array<i64>){let a0=Global::rows;",
        );
        for i in 1..n {
            source.push_str(&format!("let a{i}=a{};", i - 1));
        }
        for i in 0..n {
            source.push_str(&format!("a{i}.push(xs);"));
        }
        source.push('}');
        EXTERNAL_EDGE_VISITS.with(|c| c.set(0));
        let found = errors(&source);
        assert_eq!(found.len(), n, "{found:?}");
        let count = EXTERNAL_EDGE_VISITS.with(|c| c.get());
        assert!(count <= 16 * n + 4, "{n}: {count}");
        eprintln!("static_aliases_and_stores={n} external_edge_visits={count}");
    }
}

#[test]
fn array_argument_access_fresh_immutable_results_and_consumers() {
    let helpers = r#"
        import std::collections::Map;
        fn count(lines: Array<String>) -> Map<String, i64> {
            let mut m = Map<String, i64>::new();
            for i in 0..lines.len() { let parts = lines[i].split(" "); m.insert(parts[0], 1); }
            return m;
        }
        fn second(lines: Array<String>) -> Map<String, i64> { count(lines) }
        fn third(lines: Array<String>) -> Map<String, i64> { second(lines) }
        fn forward(xs:Array<i64>) -> Array<i64> { copy_ints(xs) }
        fn repeat_copy(xs:Array<i64>) -> Array<i64> { let b=forward(xs); return b; }
        fn copy_ints(xs: Array<i64>) -> Array<i64> {
            let result: Array<i64> = []; for i in 0..xs.len() { result.push(xs[i]); } return result;
        }
    "#;
    for body in [
        "println(count(a));",
        "print(count(a));",
        "eprintln(count(a));",
        r#"println(format("{}", count(a).to_string()));"#,
        "println(count(a).to_string());",
        "println(count(a).len());",
        "println(count(a).get(a[0]).unwrap());",
        "println(count(a).contains(a[0]));",
        "let m=count(a); m.insert(a[0], 2);",
        "println(second(a));",
        "println(third(a));",
        "let m=third(a); m.insert(a[0], 2);",
        "let rows=[count(a)]; println(rows[0]);",
        "let m: Option<Map<String,i64>>=Some(count(a)); println(m.unwrap());",
        "println(a.content_equals(a)); println(a[0] == a[0]);",
        "println(a.to_string());",
        "println(a.len());",
        "println((spawn count(a)).join());",
        "let m=Map<String,String>::new(); m.insert(a[0],a[0]); println(m);",
        "let m=Map<i64,String>::new(); m.insert(0,a[0]); println(m);",
        "let m=Map<String,i64>::new(); m.insert(a[0],0); println(m);",
    ] {
        let source = format!("{helpers} fn test(a:Array<String>) {{ {body} }}");
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for body in [
        "let b=copy_ints(a); b[0]=2;",
        "let b=repeat_copy(a); b[0]=2;",
        "let m=Map<i64,Array<i64>>::new(); m.insert(0,copy_ints(a)); m.get(0).unwrap()[0]=2;",
        "let b=(spawn copy_ints(a)).join(); b[0]=2;",
        "let b=copy_ints(a); b.push(2);",
        "let b=[copy_ints(a)]; b[0][0]=2;",
        "let b:Option<Array<i64>>=Some(copy_ints(a)); b.unwrap()[0]=2;",
        "println(copy_ints(a));",
    ] {
        let source = format!("{helpers} fn test(a:Array<i64>) {{ {body} }}");
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
}

#[test]
fn array_argument_access_fresh_results_keep_mutable_aliases() {
    for source in [
        "fn copy(a:Array<Array<i64>>)->Array<Array<i64>> {let b:Array<Array<i64>>=[]; b.push(a[0]); return b;} fn test(a:Array<Array<i64>>) {copy(a)[0][0]=2;}",
        "fn identity(a:Array<i64>)->Array<i64>{a} fn test(a:Array<i64>){identity(a)[0]=2;}",
        "fn choose(a:Array<i64>,b:bool)->Array<i64>{if b {return a;} return [0];} fn test(a:Array<i64>){choose(a,true)[0]=2;}",
        "fn identity(a:Array<i64>)->Array<i64>{a} fn wrap(a:Array<i64>)->Array<i64>{identity(a)} fn test(a:Array<i64>){wrap(a)[0]=2;}",
        "fn wrap(a:Array<i64>)->Array<i64>{let identity=|v:Array<i64>| v;identity(a)} fn identity(a:Array<i64>)->Array<i64>{[0]} fn test(a:Array<i64>){wrap(a)[0]=2;}",
        "fn identity(a:Array<i64>)->Array<i64>{a} fn test(a:Array<i64>){let b=(spawn identity(a)).join();b[0]=2;}",
        "import std::collections::Map; fn alias(a:Array<Map<i64,i64>>)->Map<i64,i64>{a[0]} fn test(a:Array<Map<i64,i64>>){alias(a).insert(0,1);}",
        "import std::collections::Map; fn test(a:Array<Map<String,i64>>){a[0].insert(\"x\",1);}",
        "fn copy(a:Array<i64>)->Array<i64>{let mut b=[]; b=a; return b;} fn test(a:Array<i64>){copy(a)[0]=2;}",
        "class Item {pub n:i64;} fn copy(a:Array<Item>)->Array<Item>{return [a[0]];} fn test(a:Array<Item>){copy(a)[0].n=2;}",
        "fn copy(a:Array<Array<i64>>)->Option<Array<i64>>{Some(a[0])} fn test(a:Array<Array<i64>>){copy(a).unwrap()[0]=2;}",
        r#"import std::collections::Map; fn copy(a:Array<Array<i64>>)->Map<String,Array<i64>>{let m=Map<String,Array<i64>>::new();m.insert("x",a[0]);return m;} fn test(a:Array<Array<i64>>){copy(a).get("x").unwrap()[0]=2;}"#,
    ] {
        let diagnostics = errors(source);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("read-only array argument")),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_print_keeps_user_display_effects() {
    for (imports, output) in [
        ("", "print"),
        ("", "println"),
        ("", "eprintln"),
        ("", "std::io::eprintln"),
        ("import std::io::eprintln as warn;", "warn"),
        ("import std::io as console;", "console::eprintln"),
    ] {
        let source = format!(
            "{imports} import std::collections::Map; fn show(x:Map<i64,i64>){{{output}(x);}} fn test(xs:Array<Map<i64,i64>>){{show(xs[0]);}}"
        );
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
        for (write, reject) in [("", false), ("self.n=2;", true)] {
            let receiver = if reject { "&mut self" } else { "self" };
            for (helper, call) in [
                (String::new(), format!("{output}(a[0]);")),
                (
                    format!("fn show(x:Item) {{ {output}(x); }}"),
                    "show(a[0]);".to_owned(),
                ),
            ] {
                let source = format!(
                    r#"{imports} class Item {{pub n:i64; pub fn to_string({receiver})->String {{{write} "item"}}}} {helper} fn test(a:Array<Item>){{{call}}}"#
                );
                let diagnostics = errors(&source);
                assert_eq!(
                    diagnostics.len(),
                    usize::from(reject) * if helper.is_empty() { 1 } else { 2 },
                    "{source}: {diagnostics:?}"
                );
                assert!(
                    diagnostics.iter().all(|d| d.code == ErrorCode::E0301),
                    "{diagnostics:?}"
                );
            }
        }
    }
}

#[test]
fn array_argument_access_frozen_payloads_and_nested_scalar_copies() {
    for source in [
        "import std::collections::Map; fn copy(a:Array<Array<i64>>)->Map<i64,Array<i64>>{let m=Map<i64,Array<i64>>::new();m.insert(0,a[0]);return m;} fn test(a:Array<Array<i64>>){println(copy(a).get(0).unwrap()[0]);}",
        "import std::collections::Map; fn copy(a:Array<Map<i64,i64>>)->Map<i64,i64>{let m=Map<i64,i64>::new();m.insert(0,a[0].len());return m;} fn test(a:Array<Map<i64,i64>>){copy(a).insert(1,2);}",
        "import std::collections::Map; fn copy(a:Array<FrozenArray<i64>>)->Map<i64,FrozenArray<i64>>{let m=Map<i64,FrozenArray<i64>>::new();m.insert(0,a[0]);return m;} fn test(a:Array<FrozenArray<i64>>){let m=copy(a);m.insert(1,a[0]);}",
        "fn copy(a:Array<Array<i64>>)->Array<i64>{return [a[0][0]];} fn test(a:Array<Array<i64>>){copy(a)[0]=2;}",
        "fn copy(a:Array<i64>)->Array<i64>{let b=[];let c=b;c.push(a[0]);return c;} fn test(a:Array<i64>){copy(a)[0]=2;}",
    ] {
        let diagnostics = errors(source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
}

#[test]
fn array_argument_access_inference_respects_evidence_and_scope() {
    for source in [
        "fn test(a:Array) { println(a[0]+1); } fn main(){test([1]);}",
        "fn copy(xs:Array)->Array{let mut out=[];for i in 0..xs.len(){out.push(xs[i]);} return out;} fn test(xs:Array){let b=copy(xs);b[0]=42;} fn main(){test([1]);}",
        "fn copy(xs:Array)->Array{[xs[0]]} fn main(){println(copy([-1]));}",
        "fn copy(xs:Array)->Array{let out:Array<i64>=[];out.push(xs[0]);return out;} enum Payload{Blob(Array<i64>)} class Cache{pub rows:Array<Payload>;pub fn put(&mut self,p:&mut Payload){self.rows.push(p);}} fn test(a:Array<Array<i64>>,c:&mut Cache){let mut p=Payload::Blob(copy(a[0]));c.put(&mut p);} fn main(){let mut c=new Cache([]);test([[1]],&mut c);}",
        "fn test(a:Array) { println(a[0]); } fn mid(xs:Array){let v=xs;test(v);} fn main(){let x=[false];mid(x);}",
        "fn test(a:Array,b:Array){println(a[0]+1,b[0]);} fn main(){test([1],[true]);}",
        "fn test(a:Array){println(a[0][0]);} fn main(){test([[1]]);}",
        "fn row(xs:Array){println(xs[0]+1);} fn matrix(rows:Array){row(rows[0]);} fn main(){matrix([[1]]);}",
        "fn matrix(rows:Array){println(rows[0][0]);} fn row(xs:Array){matrix([xs]);} fn main(){row([true]);}",
        "fn test(a:Array){println(a[0]);} fn main(){let v:Array<i64>=[];test(v);}",
        "fn test(a:Array){println(a[0]);} fn main(){test([1]);let test=|x:bool| x;test(false);}",
        "import std::collections::Array as Items; fn test(a:Items){println(a[0]);} fn main(){test([1]);}",
    ] {
        let diagnostics = errors(source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for (source, reason) in [
        ("fn test(a:Array) {}", "cannot infer"),
        ("fn test(a:Array) {} fn main(){ test([]); }", "cannot infer"),
        (
            "fn test(a:Array) {} fn main(){ test([1]);test([true]); }",
            "array element expects `i64`, found `bool`",
        ),
        (
            "fn test(a:Array) {a[0]=3;} fn main(){test([1]);}",
            "read-only array argument",
        ),
        (
            "fn test(a:Array) {a[0][0]=3;} fn main(){test([[1]]);}",
            "read-only array argument",
        ),
    ] {
        let diagnostics = errors(source);
        assert!(
            diagnostics.iter().any(|d| d.message.contains(reason)),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_display_expression_effects() {
    let builtin = "import std::collections::Map; fn show(x:Map<i64,i64>){eprintln(x.len(),x.to_string(),x.contains(1));} fn test(xs:Array<Map<i64,i64>>){show(xs[0]);}";
    let diagnostics = errors(builtin);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    for (setup, expr) in [
        ("", "[x][0]"),
        ("", "true ? x : x"),
        ("", "match true { true => x, false => x }"),
        ("let mut y=x; y=x;", "y"),
        ("", "identity(x)"),
    ] {
        let source = format!(
            r#"class Item {{pub n:i64;pub fn to_string(&mut self)->String {{self.n=2;"item"}}}}
            fn identity(x:Item)->Item{{x}}
            fn show(x:Item){{{setup} eprintln({expr});}}
            fn test(a:Array<Item>){{show(a[0]);}}"#
        );
        let diagnostics = errors(&source);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("read-only array argument")),
            "{source}: {diagnostics:?}"
        );
    }
    for expr in ["[x][0]", "true ? x : x", "match true {true=>x,false=>x}"] {
        let source = format!(
            r#"class Item {{pub n:i64;pub fn to_string(self)->String {{"item"}}}}
            fn change(x:&mut Item){{x.n=1;}} fn show(x:Item){{eprintln({expr});}}
            fn test(a:Array<Item>){{show(a[0]);}}"#
        );
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
}

#[test]
fn array_argument_access_nested_return_provenance() {
    let nested_write = "fn copy(a:Array<Array<i64>>)->Array<Array<Array<i64>>>{let b:Array<Array<Array<i64>>>=[[]];b[0].push(a[0]);return b;} fn test(a:Array<Array<i64>>){copy(a)[0][0][0]=2;}";
    let diagnostics = errors(nested_write);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("read-only array argument")),
        "{diagnostics:?}"
    );
    for (result, body, projection) in [
        ("Array<Array<i64>>", "return [ROW];", "[0]"),
        (
            "Array<Array<i64>>",
            "let b:Array<Array<i64>>=[];let alias=b;alias.push(ROW);return b;",
            "[0]",
        ),
        (
            "Map<i64,Array<i64>>",
            "let m=Map<i64,Array<i64>>::new();m.insert(1,ROW);return m;",
            ".get(1).unwrap()",
        ),
        ("Option<Array<i64>>", "return Some(ROW);", ".unwrap()"),
        (
            "Option<Array<Array<i64>>>",
            "return Some([ROW]);",
            ".unwrap()[0]",
        ),
    ] {
        for (input, row, reject) in [
            ("i64", "[a[0]]", false),
            ("Array<i64>", "[a[0][0]]", false),
            ("Array<i64>", "a[0]", true),
            ("i64", "a", true),
        ] {
            let body = body.replace("ROW", row);
            let source = format!(
                "import std::collections::Map; fn copy(a:Array<{input}>)->{result}{{{body}}}
                fn forward(a:Array<{input}>)->{result}{{copy(a)}}
                fn test(a:Array<{input}>){{forward(a){projection}[0]=2;}}"
            );
            let diagnostics = errors(&source);
            assert_eq!(
                diagnostics.len(),
                usize::from(reject),
                "{source}: {diagnostics:?}"
            );
            assert!(
                diagnostics
                    .iter()
                    .all(|d| d.message.contains("read-only array argument")),
                "{source}: {diagnostics:?}"
            );
        }
    }
}

#[test]
fn array_argument_access_builtin_copy_returns() {
    for method in ["slice(0,1)", "concat(a)"] {
        for (element, place, reject) in [("i64", "[0]", false), ("Array<i64>", "[0][0]", true)] {
            let source = format!(
                "fn copy(a:Array<{element}>)->Array<{element}>{{a.{method}}}
                fn forward(a:Array<{element}>)->Array<{element}>{{let b=copy(a);return b;}}
                fn test(a:Array<{element}>){{forward(a){place}=1;}}"
            );
            let diagnostics = errors(&source);
            assert_eq!(
                diagnostics.len(),
                usize::from(reject),
                "{source}: {diagnostics:?}"
            );
            assert!(
                diagnostics
                    .iter()
                    .all(|d| d.message.contains("read-only array argument")),
                "{source}: {diagnostics:?}"
            );
        }
    }
}

#[test]
fn array_argument_access_inference_joins_all_literal_elements() {
    for (value, usage) in [
        ("[[],[1]]", "a[1][0]+1"),
        ("[[1],[]]", "a[0][0]+1"),
        ("[[],[],[true]]", "!a[2][0]"),
        (r#""a b".split(" ")"#, "a[0].len()"),
        ("[1+2]", "a[0]+1"),
        ("[1<2]", "!a[0]"),
        ("[1.0+2.0]", "a[0]+1.0"),
        ("[1].slice(0,1)", "a[0]+1"),
    ] {
        let source = format!("fn test(a:Array){{println({usage});}} fn main(){{test({value});}}");
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for (value, reason) in [
        ("[[],[]]", "cannot infer"),
        ("[[],[1],[true]]", "array element expects"),
    ] {
        let source = format!("fn test(a:Array){{println(a.len());}}fn main(){{test({value});}}");
        let diagnostics = errors(&source);
        assert!(
            diagnostics.iter().any(|d| d.message.contains(reason)),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_nested_stores_and_observers() {
    for body in [
        "return [[-a[0]]];",
        "println(1); return [[a[0]]];",
        "eprintln(a.len()); return [[a[0]]];",
        "let b=[[0]]; b[0]=[a[0]]; return b;",
        "let b=[[0]]; b[0][0]=a[0]; return b;",
        "let b=Array<Array<i64>>::with_len(1,[0]); for i in 0..b.len(){b[i]=[a[i]];} return b;",
        "let b=[[0]]; println(b.len()); b[0]=[a[0]]; return b;",
        "let b=[[0]]; let c=b; c[0]=[-a[0]]; return b;",
        "let b=[[0]]; let c=[[1]]; c[0]=a; return b;",
        "let b=[[0]]; read(a); b[0]=[a[0]]; return b;",
        "let b=[[0]]; for i in 0..b.len(){b[i]=[a[i]];} return b;",
        "return [true ? [a[0]] : [0]];",
        "return [[a[0]+1]];",
        r#"eprintln(format("{}",a.len()));return [[a[0]]];"#,
    ] {
        let source = format!(
            "fn read(xs:Array<i64>){{println(xs.len());}} fn copy(a:Array<i64>)->Array<Array<i64>>{{{body}}}fn test(a:Array<i64>){{copy(a)[0][0]=2;}}"
        );
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for body in [
        "let b=[[0]]; b[0]=a; return b;",
        "let b=[[0]]; let c=b; c[0]=a; return b;",
        "println(1); return [a];",
        "return [true ? a : [1]];",
        "let b=[[0]]; if a.len()>1 {b[0]=a;} return b;",
    ] {
        let source = format!(
            "fn copy(a:Array<i64>)->Array<Array<i64>>{{{body}}}fn test(a:Array<i64>){{copy(a)[0][0]=2;}}"
        );
        let diagnostics = errors(&source);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("read-only array argument")),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_constructor_and_chained_copy_results() {
    for source in [
        "fn source(a:Array<i64>)->Array<i64>{a} fn copy(a:Array<i64>)->Array<i64>{source(a).slice(0,1)} fn test(a:Array<i64>){copy(a)[0]=1;}",
        "import std::collections::Array as Rows;fn copy(a:Rows<i64>)->Rows<i64>{Rows<i64>::with_len(1,a[0]).concat(a)}fn test(a:Rows<i64>){copy(a)[0]=1;}",
    ] {
        let diagnostics = errors(source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    let mutable = "fn source(a:Array<Array<i64>>)->Array<Array<i64>>{a} fn copy(a:Array<Array<i64>>)->Array<Array<i64>>{source(a).slice(0,1)} fn test(a:Array<Array<i64>>){copy(a)[0][0]=1;}";
    let diagnostics = errors(mutable);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("read-only array argument")),
        "{diagnostics:?}"
    );
    for value in [
        "Array<i64>::with_len(1,a[0])",
        "Array::with_len(1,a[0])",
        "a.slice(0,1).slice(0,1)",
        "[a[0]].concat(a)",
        "a.concat([1]).slice(0,1)",
        "Array<i64>::new().concat(a)",
        "Array<i64>::with_len(1,a[0]).slice(0,1)",
    ] {
        let source = format!(
            "fn copy(a:Array<i64>)->Array<i64>{{{value}}}fn test(a:Array<i64>){{copy(a)[0]=2;}}"
        );
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for (expr, borrowed) in [
        ("Array<Array<i64>>::with_len(1,[a[0][0]])", false),
        ("Array<Array<i64>>::with_len(1,a[0])", true),
        ("a.slice(0,1).slice(0,1)", true),
        ("[[1]].concat(a)", true),
        ("[a[0]].concat([[1]])", true),
        ("[[a[0][0]]].concat([[1]])", false),
        ("Array<Array<i64>>::with_len(1,a[0]).slice(0,1)", true),
    ] {
        let source = format!(
            "fn copy(a:Array<Array<i64>>)->Array<Array<i64>>{{{expr}}}fn test(a:Array<Array<i64>>){{copy(a)[0]=[1];copy(a)[0][0]=2;}}"
        );
        let diagnostics = errors(&source);
        assert_eq!(
            diagnostics.len(),
            usize::from(borrowed),
            "{source}: {diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.message.contains("read-only array argument")),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_constructor_and_branch_inference() {
    for (arg, usage) in [
        ("Array<i64>::with_len(1,2)", "a[0]+1"),
        ("Array<bool>::new()", "!a[0]"),
        ("Array::with_len(1,true)", "!a[0]"),
        (r#"[true ? "a" : "b"]"#, "a[0].len()"),
        ("true ? [1] : [2]", "a[0]+1"),
        ("[true ? 1 : 2]", "a[0]+1"),
        ("[match true {true=>1,false=>2}]", "a[0]+1"),
        ("Array<Array<i64>>::with_len(1,[2])", "a[0][0]+1"),
    ] {
        let source = format!("fn test(a:Array){{println({usage});}}fn main(){{test({arg});}}");
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for (arg, ambiguous) in [
        ("true ? [] : []", true),
        ("Array::new()", true),
        ("[true ? 1 : false]", false),
        ("true ? [1] : [false]", false),
        ("Array<i64>::with_len(1,true)", false),
    ] {
        let source = format!("fn test(a:Array){{println(a.len());}}fn main(){{test({arg});}}");
        let diagnostics = errors(&source);
        assert!(!diagnostics.is_empty(), "{source}");
        assert_eq!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("cannot infer element")),
            ambiguous,
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_display_builtin_projections() {
    for expr in [
        r#"format("{}",x.len())"#,
        "x.get(1).unwrap()",
        "x.get(1).is_some()",
        "x.get(1).unwrap_or(2)",
        r#"format("{}",x.get(1).unwrap())"#,
        "x.get(1).unwrap().to_string()",
    ] {
        let source = format!(
            "import std::collections::Map;fn show(x:Map<i64,i64>){{eprintln({expr});}}fn test(a:Array<Map<i64,i64>>){{show(a[0]);}}"
        );
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for write in [false, true] {
        let receiver = if write { "&mut self" } else { "self" };
        let change = if write { "self.n=2;" } else { "" };
        let source = format!(
            r#"import std::collections::Map;class Item{{pub n:i64;pub fn to_string({receiver})->String{{{change}"item"}}}}fn show(x:Map<i64,Item>){{println(x.get(1).unwrap());}}fn test(a:Array<Map<i64,Item>>){{show(a[0]);}}"#
        );
        let diagnostics = errors(&source);
        assert_eq!(
            diagnostics.len(),
            2 * usize::from(write),
            "{source}: {diagnostics:?}"
        );
        assert!(
            diagnostics.iter().all(|d| d.code == ErrorCode::E0301),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_match_and_call_payloads() {
    for (value, borrowed) in [
        ("match true {true=>[[a[0]]],false=>[[0]]}", false),
        (
            "match false {true=>{let y=[a[0]];return [y];},false=>[[0]]}",
            false,
        ),
        ("[[id(a[0])]]", false),
        ("[[id(id(a[0]))]]", false),
        ("match true {true=>[[a[0]]],false=>[a]}", true),
        (
            "match true {true=>{let y=a;return [y];},false=>[[0]]}",
            true,
        ),
        ("[keep(a)]", true),
    ] {
        let source = format!(
            "fn id(x:i64)->i64{{x}}fn keep(x:Array<i64>)->Array<i64>{{x}}fn copy(a:Array<i64>)->Array<Array<i64>>{{{value}}}fn test(a:Array<i64>){{copy(a)[0][0]=2;}}"
        );
        let diagnostics = errors(&source);
        assert_eq!(
            diagnostics.len(),
            usize::from(borrowed),
            "{source}: {diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.message.contains("read-only array argument")),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_parameter_specific_payloads() {
    for (result, body, projection) in [
        ("Array<Array<i64>>", "[b]", "[0]"),
        ("Array<Array<i64>>", "let c=b; [c]", "[0]"),
        ("Array<Array<i64>>", "let c=[[0]]; c[0]=b; return c;", "[0]"),
        (
            "Array<Array<i64>>",
            "match true {true=>[[a[0]]],false=>[b]}",
            "[0]",
        ),
        (
            "Array<Array<i64>>",
            "Array<Array<i64>>::with_len(1,b)",
            "[0]",
        ),
        ("Option<Array<i64>>", "Some(b)", ".unwrap()"),
        (
            "Map<i64,Array<i64>>",
            "let m=Map<i64,Array<i64>>::new();m.insert(a[0],b);return m;",
            ".get(1).unwrap()",
        ),
    ] {
        for (call, borrowed) in [
            ("copy(a,[1])", false),
            ("copy([1],a)", true),
            ("swap(a,[1])", true),
            ("swap([1],a)", false),
            ("relay(a,[1])", false),
            ("relay([1],a)", true),
            ("ignore(a)", false),
            ("local(a)", false),
            ("project(a,[[1]])", false),
            ("project([1],[a])", true),
            ("keep(a)", true),
        ] {
            let source = format!(
                "import std::collections::Map;
                fn copy(a:Array<i64>,b:Array<i64>)->{result}{{{body}}}
                fn swap(x:Array<i64>,y:Array<i64>)->{result}{{let alias=x;copy(y,alias)}}
                fn relay(x:Array<i64>,y:Array<i64>)->{result}{{swap(y,x)}}
                fn ignore(x:Array<i64>)->{result}{{copy(x,[1])}}
                fn local(x:Array<i64>)->{result}{{let z=[x[0]];copy(x,z)}}
                fn project(x:Array<i64>,y:Array<Array<i64>>)->{result}{{copy(x,y[0])}}
                fn keep(x:Array<i64>)->{result}{{copy([1],x)}}
                fn test(a:Array<i64>){{{call}{projection}[0]=2;}}"
            );
            let diagnostics = errors(&source);
            assert_eq!(
                diagnostics.len(),
                usize::from(borrowed),
                "{source}: {diagnostics:?}"
            );
            assert!(
                diagnostics
                    .iter()
                    .all(|d| d.message.contains("read-only array argument")),
                "{source}: {diagnostics:?}"
            );
        }
    }
}

#[test]
fn array_argument_access_inference_delayed_methods_and_free_results() {
    for body in [
        r#"fn main(){test([format("{}",1)]);}"#,
        r#"fn relay(xs:Array){test(xs[0].split(" "));}fn main(){relay(["a b"]);}"#,
        r#"fn main(){relay(["a b"]);}fn relay(xs:Array){test(xs[0].split(" "));}"#,
        r#"fn relay(xs:Array){let s=xs[0];test(s.split(" ")[0].split(","));}fn main(){relay([format("{}",2)]);}"#,
        r#"fn relay(xs:Array){test(xs[0][0].split(" "));}fn main(){relay([["a b"]]);}"#,
    ] {
        let source = format!("fn test(a:Array){{println(a[0].len());}}{body}");
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for (body, ambiguous) in [
        (
            r#"fn relay(xs:Array){test(xs[0].split(" "));}fn main(){relay([]);}"#,
            true,
        ),
        (
            r#"fn relay(xs:Array){test(xs[0].split(" "));}fn main(){relay(["a b"]);test([true]);}"#,
            false,
        ),
        (r#"fn main(){test([format("{}",1)]);test([true]);}"#, false),
    ] {
        let source = format!("fn test(a:Array){{println(a.len());}}{body}");
        let diagnostics = errors(&source);
        assert!(!diagnostics.is_empty(), "{source}");
        assert_eq!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("cannot infer element")),
            ambiguous,
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_display_literal_and_function_results() {
    for body in [
        "let y=[x.len()];println(y[0]);",
        "println(id(x.len()));",
        "let y=[[id(x.len())]];eprintln(y[0][0]);",
        "let y=[x.get(1).unwrap()];print(y[0]);",
    ] {
        let source = format!(
            "import std::collections::Map;fn id(x:i64)->i64{{x}}fn show(x:Map<i64,i64>){{{body}}}fn test(a:Array<Map<i64,i64>>){{show(a[0]);}}"
        );
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for body in [
        "let y=[x];println(y[0]);",
        "let y=[id(x)];eprintln(y[0]);",
        "println(id(x));",
    ] {
        let source = format!(
            r#"class Item{{pub n:i64;pub fn to_string(&mut self)->String{{self.n=2;"item"}}}}fn id(x:Item)->Item{{x}}fn show(x:Item){{{body}}}fn test(a:Array<Item>){{show(a[0]);}}"#
        );
        let diagnostics = errors(&source);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("read-only array argument")),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_forwarded_allocations_and_copies() {
    for (body, borrowed) in [
        ("wrap(a.slice(0,1))", false),
        ("wrap(a.slice(0,1).concat(a))", false),
        ("wrap(Array<i64>::with_len(1,a[0]))", false),
        ("wrap(Array::with_len(1,a[0]))", false),
        ("wrap(Array<i64>::new())", false),
        ("let x=a.concat([1]);wrap(x)", false),
        ("wrap(true ? [a[0]] : a.slice(0,1))", false),
        ("wrap(fresh(a))", false),
        ("wrap(a)", true),
        ("let b=a;wrap(b)", true),
        ("wrap(true ? [a[0]] : a)", true),
    ] {
        let source = format!(
            "fn wrap(b:Array<i64>)->Array<Array<i64>>{{[b]}}
            fn fresh(xs:Array<i64>)->Array<i64>{{xs.slice(0,1)}}
            fn copy(a:Array<i64>)->Array<Array<i64>>{{{body}}}
            fn test(a:Array<i64>){{copy(a)[0][0]=2;}}"
        );
        let diagnostics = errors(&source);
        assert_eq!(
            diagnostics.len(),
            usize::from(borrowed),
            "{source}: {diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.message.contains("read-only array argument")),
            "{source}: {diagnostics:?}"
        );
    }
    for (left, right, borrowed) in [
        ("a.slice(0,1)", "[[a[0][0]]]", false),
        ("[[1]]", "a.slice(0,1)", true),
        ("[a[0]]", "Array<Array<i64>>::with_len(1,[a[0][0]])", false),
        ("[[1]]", "Array<Array<i64>>::with_len(1,a[0])", true),
        ("[[1]]", "[[1]].concat(a)", true),
    ] {
        let source = format!(
            "fn wrap(x:Array<Array<i64>>,y:Array<Array<i64>>)->Array<Array<Array<i64>>>{{[y]}}
            fn copy(a:Array<Array<i64>>)->Array<Array<Array<i64>>>{{wrap({left},{right})}}
            fn test(a:Array<Array<i64>>){{copy(a)[0][0][0]=2;}}"
        );
        let diagnostics = errors(&source);
        assert_eq!(
            diagnostics.len(),
            usize::from(borrowed),
            "{source}: {diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.message.contains("read-only array argument")),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_display_scalar_local_projections() {
    for value in [
        "x.len()==1",
        "x.len()+1",
        "-x.len()",
        "!(x.len()==0)",
        "true ? x.len() : 0",
        "x.len()==1 ? true : false",
        "[x.len()==1][0]",
        "[[x.len()*2]][0][0]",
        "match true {true=>x.len(),false=>0}",
        "match x.get(1) {Some(v)=>v+1,None=>0}",
    ] {
        let source = format!(
            "import std::collections::Map;fn show(x:Map<i64,i64>){{let y={value};let z=y;println(y);eprintln(z);}}fn test(a:Array<Map<i64,i64>>){{show(a[0]);}}"
        );
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for value in [
        "true ? x : x",
        "match true {true=>x,false=>x}",
        "[true ? x : x][0]",
    ] {
        let source = format!(
            r#"class Item{{pub n:i64;pub fn to_string(&mut self)->String{{self.n=2;"item"}}}}fn show(x:Item){{let y={value};println(y);}}fn test(a:Array<Item>){{show(a[0]);}}"#
        );
        let diagnostics = errors(&source);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("read-only array argument")),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_inference_map_constructor_and_lookup() {
    for value in [
        "[m.len()]",
        "m.get(1).unwrap()",
        "m.get(1).unwrap_or([2])",
        r#"m.get(1).expect("row")"#,
        "m.keys()",
        "m.values()[0]",
        "[m.get(1).unwrap()[0]]",
    ] {
        for alias in ["Map", "Table"] {
            let import = if alias == "Map" {
                "Map"
            } else {
                "Map as Table"
            };
            let source = format!(
                "import std::collections::{import};fn test(a:Array){{println(a[0]+1);}}fn main(){{let m={alias}<i64,Array<i64>>::new();m.insert(1,[1]);test({value});}}"
            );
            let diagnostics = errors(&source);
            assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
        }
    }
    for (body, ambiguous) in [
        ("test(m.get(1).unwrap());test([true]);", false),
        ("test([false]);test([m.len()]);", false),
        ("test([]);println(m.len());", true),
    ] {
        let source = format!(
            "import std::collections::Map;fn test(a:Array){{println(a.len());}}fn main(){{let m=Map<i64,Array<i64>>::new();m.insert(1,[1]);{body}}}"
        );
        let diagnostics = errors(&source);
        assert!(!diagnostics.is_empty(), "{source}");
        assert_eq!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("cannot infer element")),
            ambiguous,
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_argument_access_inference_collection_modules() {
    for (import, prefix) in [
        ("std::collections", ""),
        ("std::collections", "collections::"),
        ("std::collections as c", "c::"),
    ] {
        let source=format!("import {import};
            fn test(a:{prefix}Array){{println(a[0]+1);}}
            fn relay(ms:{prefix}Array){{test(ms[0].get(1).unwrap());}}
            fn main(){{let m={prefix}Map<i64,{prefix}Array<i64>>::new();m.insert(1,[1]);relay([m]);}}");
        let diagnostics = check_imports(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    // Array is also provided by the prelude; aliasing an import does not
    // hide that existing name. A genuinely absent type must still fail.
    assert!(
        check_imports("import std::collections as c;fn read(a:Array<i64>){println(a.len());}")
            .is_empty()
    );
    let diagnostics = check_imports(
        "import std::collections as c;fn bad(a:MissingArray<i64>){println(a.len());}",
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("cannot find type")),
        "{diagnostics:?}"
    );
}

#[test]
fn array_argument_access_selected_storage_through_calls_and_wrappers() {
    for (helpers, body) in [
        ("", "return [R];"),
        ("", "let m=[R];return [m[0]];"),
        (
            "",
            "let m=Map<i64,Array<i64>>::new();m.insert(1,R);return [m.get(1).unwrap()];",
        ),
        ("", "let m:Option<Array<i64>>=Some(R);return [m.unwrap()];"),
        ("", "let m:Option<Array<i64>>=None;return [m.unwrap_or(R)];"),
        ("", "let m=[R];let y=true ? m[0] : R;return [y];"),
        (
            "",
            "let m=[R];let y=match true {true=>m[0],false=>R};return [y];",
        ),
        (
            "fn id(r:Array<i64>)->Array<i64>{r}fn relay(r:Array<i64>)->Array<i64>{id(r)}",
            "let m=[R];return [relay(m[0])];",
        ),
        (
            "fn first(m:Array<Array<i64>>)->Array<i64>{m[0]}",
            "let m=[R];return [first(m)];",
        ),
        ("", "let m=[[0]];let n=m;n[0]=R;return [m[0]];"),
        (
            "",
            "let m:Option<Array<i64>>=Some(R);return [match m{Some(v)=>v,None=>[1]}];",
        ),
        (
            "",
            "let m:Option<Array<i64>>=Some([1]);return [m.unwrap_or(R)];",
        ),
        (
            "",
            "let m=Map<i64,Array<i64>>::new();let n=m;n.insert(1,R);return [m.get(1).expect(\"row\")];",
        ),
        ("", "let m=[[[R]]];return [m[0][0][0]];"),
        ("", "let mut y=[0];y=R;return [y];"),
        (
            "fn pick(x:Array<i64>,y:Array<i64>)->Array<i64>{y}fn swap(x:Array<i64>,y:Array<i64>)->Array<i64>{pick(y,x)}fn twice(x:Array<i64>,y:Array<i64>)->Array<i64>{swap(y,x)}",
            "return [twice(a,R)];",
        ),
        (
            "",
            "let m=[[1]];for i in 0..a.len(){m[i]=R;}m[0]=[1];return [m[0]];",
        ),
        ("", "let m=[[1]];m[0]=R;m[0]=[1];return [m[0]];"),
        ("", "let m=[[1]];m.push(R);m[0]=[1];return [m[0]];"),
        ("", "if a.len()>1{return [R];}return [[0]];"),
        (
            "",
            "let m=[R];let n=[R];let y=a.len()>1 ? m : n;return [y[0]];",
        ),
    ] {
        for (row, borrowed) in [("[a[0]]", false), ("a", true)] {
            let body = body.replace('R', row);
            let source = format!(
                "import std::collections::Array;import std::collections::Map;{helpers}
            fn copy(a:Array<i64>)->Array<Array<i64>>{{{body}}}
            fn forward(a:Array<i64>)->Array<Array<i64>>{{copy(a)}}
            fn test(a:Array<i64>){{println(copy(a)[0][0]);copy(a)[0]=[1];let x=forward(a);x[0]=[1];
            copy(a)[0][0]=2;
            x[0][0]=2;}}"
            );
            let diagnostics = check_imports(&source);
            assert_eq!(
                diagnostics.len(),
                if borrowed { 2 } else { 0 },
                "{source}: {diagnostics:?}"
            );
            for (i, d) in diagnostics.iter().enumerate() {
                assert_eq!(d.code, ErrorCode::E0301, "{source}: {diagnostics:?}");
                assert_eq!(d.labels[0].span.line, 5 + i, "{source}: {diagnostics:?}");
            }
        }
    }
}

#[test]
fn array_argument_access_selection_controls() {
    for body in [
        "let m=[[1]];return [a.len()>0 ? m[0] : a];",
        "let m=[[1]];return [a.len()>0 ? a : m[0]];",
        "let m=[[1]];return [match a.len()>0 {true=>m[0],false=>a}];",
        "let m=[[1]];return [match a.len()>0 {true=>a,false=>m[0]}];",
        "let m=Map<i64,Array<i64>>::new();m.insert(1,[1]);let n=m;n.insert(1,a);return [m.get(1).unwrap()];",
        "let m=[a];let y=m[0];return [y];",
        "return copy(a);",
    ] {
        let source = format!(
            "import std::collections::Map;fn copy(a:Array<i64>)->Array<Array<i64>>{{{body}}}fn test(a:Array<i64>){{copy(a)[0][0]=2;}}"
        );
        let ds = errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E0301),
            "{source}: {ds:?}"
        );
    }
    for (value, reject) in [("new Item(a[0].n)", false), ("a[0]", true)] {
        let source = format!(
            "class Item{{pub n:i64;}}fn copy(a:Array<Item>)->Array<Item>{{let m=[{value}];[m[0]]}}fn test(a:Array<Item>){{copy(a)[0].n=2;}}"
        );
        let ds = errors(&source);
        assert_eq!(ds.len(), usize::from(reject), "{source}: {ds:?}");
        assert!(ds.iter().all(|d| d.code == ErrorCode::E0301));
    }
}

#[test]
fn array_argument_access_agreeing_collection_choices_and_display_effects() {
    for value in [
        "x",
        "true ? x : x",
        "match true {true=>x,false=>x}",
        "true ? x : z",
        "match true {true=>z,false=>x}",
        "[true ? x : z][0]",
    ] {
        let source = format!(
            "import std::collections::Map;fn show(x:Map<i64,i64>,z:Map<i64,i64>){{let y={value};println(y);eprintln(y);}}fn test(a:Array<Map<i64,i64>>){{show(a[0],a[1]);}}"
        );
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
        for change in ["", "self.n=2;", "self.change();"] {
            let receiver = if change.is_empty() {
                "self"
            } else {
                "&mut self"
            };
            let source = format!(
                r#"class Item{{pub n:i64;pub fn change(&mut self){{self.n=2;}}pub fn to_string({receiver})->String{{{change}"item"}}}}fn show(x:Item,z:Item){{let y={value};println(y);}}fn test(a:Array<Item>){{show(a[0],a[1]);}}"#
            );
            let ds = errors(&source);
            assert_eq!(
                ds.len(),
                2 * usize::from(!change.is_empty()),
                "{source}: {ds:?}"
            );
            for d in ds {
                assert_eq!(d.code, ErrorCode::E0301, "{source}: {d:?}");
                assert!(
                    d.labels
                        .iter()
                        .any(|l| l.message.contains("field `n` is written here")),
                    "{source}: {d:?}"
                );
            }
        }
    }
}

#[test]
fn array_argument_access_call_sites_and_variant_slots() {
    for (body, borrowed) in [
        ("let b=rows();let c=rows();b[0]=a;return [c[0]];", false),
        ("let b=rows();let c=rows();c[0]=a;return [c[0]];", true),
        ("let b=rows();let c=b;c[0]=a;return [b[0]];", true),
        ("let b=rows();b[0]=[a[0]];return [b[0]];", false),
        (
            "let p=Pair::Rows(a,[a[0]]);return [match p{Pair::Rows(_,v)=>v}];",
            false,
        ),
        (
            "let p=Pair::Rows([a[0]],a);return [match p{Pair::Rows(_,v)=>v}];",
            true,
        ),
        ("let m=[a];return [m[0].slice(0,1)];", false),
    ] {
        let source = format!(
            "enum Pair{{Rows(Array<i64>,Array<i64>)}}fn rows()->Array<Array<i64>>{{[[0]]}}fn copy(a:Array<i64>)->Array<Array<i64>>{{{body}}}fn test(a:Array<i64>){{copy(a)[0][0]=2;}}"
        );
        let ds = errors(&source);
        assert_eq!(ds.len(), usize::from(borrowed), "{source}: {ds:?}");
        assert!(ds.iter().all(|d| d.code == ErrorCode::E0301), "{ds:?}");
    }
}

#[test]
fn array_argument_access_search_explicit_and_inferred_controls() {
    for (ty, value, usage) in [
        ("Option<i64>", "a.index_of(\"x\")", "xs[0].unwrap()+1"),
        ("i64", "a.index_of(\"x\").unwrap()", "xs[0]+1"),
        ("String", "new Finder().index_of(1)", "xs[0].len()"),
        ("String", "m.get(1).unwrap()", "xs[0].len()"),
    ] {
        for param in ["Array".to_string(), format!("Array<{ty}>")] {
            let source = format!(
                r#"import std::collections::Map;class Finder{{pub fn index_of(self,x:i64)->String{{"s"}}}}fn test(xs:{param}){{println({usage});}}fn main(){{let m=Map<i64,String>::new();m.insert(1,"x");let a=["x"];let i={value};test([i]);}}"#
            );
            let ds = errors(&source);
            assert!(ds.is_empty(), "{source}: {ds:?}");
        }
    }
    let ds =
        errors("fn test(xs:Array){println(xs.len());}fn main(){let a=[1];test([a.index_of()]);}");
    assert!(!ds.is_empty());
}

#[test]
fn array_argument_access_frozen_wrappers_keep_reachable_mutable_rows() {
    for (ty, selection) in [
        ("FrozenArray<Array<i64>>", "[0]"),
        ("FrozenMap<i64,Array<i64>>", ".get(1).unwrap()"),
        ("FrozenArray<Option<Array<i64>>>", "[0].unwrap()"),
    ] {
        for (row, rejected) in [("a[0]", true), ("wrap(a)[0]", true), ("wrap(a)[0]", false)] {
            let selected = format!("{row}{selection}");
            let target = if rejected {
                selected
            } else {
                format!("[{selected}[0]]")
            };
            let source = format!(
                "fn wrap(a:Array<{ty}>)->Array<{ty}>{{[a[0]]}}fn test(a:Array<{ty}>){{{target}[0]=2;}}"
            );
            let diagnostics = errors(&source);
            assert_eq!(
                diagnostics.len(),
                usize::from(rejected),
                "{source}: {diagnostics:?}"
            );
            assert!(
                diagnostics.iter().all(|d| d.code == ErrorCode::E0301),
                "{source}: {diagnostics:?}"
            );
        }
    }
}

fn check_capabilities(source: &str, code: Option<ErrorCode>) {
    check_capability_errors(source, code.as_slice());
}

fn check_capability_errors(source: &str, codes: &[ErrorCode]) {
    let ds = errors(source);
    assert_eq!(
        ds.iter().map(|d| d.code).collect::<Vec<_>>(),
        codes,
        "{source}: {ds:?}"
    );
}

// Publication is itself the rejected operation. A later write through the
// published alias can also be diagnosed when its precise storage is known;
// opaque constructor results need not invent that additional alias witness.
fn check_publication(source: &str, rejected: bool) {
    let ds = errors(source);
    if rejected {
        assert_eq!(
            ds.iter().filter(|d| d.code == ErrorCode::E2408).count(),
            1,
            "{source}: {ds:?}"
        );
        assert!(
            ds.iter()
                .all(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
            "{source}: {ds:?}"
        );
    } else {
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}

#[test]
fn projected_comparator_checks_each_element() {
    for (cmp, count) in [
        ("|x:Item,y:Item| x.n<y.n", 0),
        ("|x:Item,y:Item| {x.n=42;x.n<y.n}", 2),
        ("|x:Item,y:Item| {y.n=42;x.n<y.n}", 2),
        ("cmp", 1),
    ] {
        let source = format!(
            "class Item{{pub n:i64;}}fn copy(a:Array<Item>)->Array<Item>{{[a[0],a[1]]}}fn test(a:Array<Item>,cmp:fn(Item,Item)->bool){{let mut callback:fn(Item,Item)->bool={cmp};copy(a).sort_by(&mut callback);}}"
        );
        let ds = errors(&source);
        assert_eq!(
            ds.iter().map(|d| d.code).collect::<Vec<_>>(),
            vec![ErrorCode::E0301; count],
            "{source}: {ds:?}"
        );
    }
}

#[test]
fn projected_roles_survive_calls_and_binding() {
    for (stmt, borrowed) in [
        ("wrap(a)[0][0]=[2];", false),
        ("wrap(a)[0][0][0]=2;", true),
        ("match pair(a){Pair::Rows(_,y)=>{y[0]=1;}};", false),
        ("match pair(a){Pair::Rows(x,_)=>{x[0]=1;}};", true),
        (
            "match Pair::Rows(a,[0]){Pair::Rows(_,y)=>{y[0]=1;}};",
            false,
        ),
        ("match Pair::Rows(a,[0]){Pair::Rows(x,_)=>{x[0]=1;}};", true),
    ] {
        check_capabilities(
            &format!(
                "enum Pair{{Rows(Array<i64>,Array<i64>)}}fn pair(a:Array<i64>)->Pair{{Pair::Rows(a,[0])}}fn wrap(a:Array<i64>)->Array<Array<Array<i64>>>{{[[a]]}}fn test(a:Array<i64>){{{stmt}}}"
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn projected_alias_stores_and_joined_types() {
    for body in [
        "let m=[[0]];let n=id(m);n[0]=ROW;return [m[0]];",
        "let m=[[0]];let n=true ? m : [[0]];n[0]=ROW;return [m[0]];",
        "let mut m=[[0]];m=[ROW];return [m[0]];",
        r#"return match a.len()>0{true=>[ROW],false=>panic("bad")};"#,
        r#"if a.len()==0{panic("bad");}return [ROW];"#,
    ] {
        for (row, code) in [("[a[0]]", None), ("a", Some(ErrorCode::E0301))] {
            let body = body.replace("ROW", row);
            check_capabilities(
                &format!(
                    "fn id(m:Array<Array<i64>>)->Array<Array<i64>>{{m}}fn copy(a:Array<i64>)->Array<Array<i64>>{{{body}}}fn test(a:Array<i64>){{copy(a)[0][0]=2;}}"
                ),
                code,
            );
        }
    }
    check_capabilities(
        "import std::collections::Map;fn show(x:Map<i64,i64>,y:Map<i64,i64>){let mut z=x;z=y;println(z);}fn test(a:Array<Map<i64,i64>>){show(a[0],a[1]);}",
        None,
    );
}

#[test]
fn projected_method_and_task_producers() {
    for call in ["c.copy(a)", "C::make(a)"] {
        for (body, code) in [("[a[0]]", None), ("a", Some(ErrorCode::E0301))] {
            check_capabilities(
                &format!(
                    "class C{{pub fn copy(self,a:Array<i64>)->Array<i64>{{{body}}}pub static fn make(a:Array<i64>)->Array<i64>{{{body}}}}}fn pass(c:C,a:Array<i64>)->Array<i64>{{{call}}}fn test(c:C,a:Array<i64>){{pass(c,a)[0]=2;}}"
                ),
                code,
            );
        }
    }
    check_capabilities(
        "class Item{pub n:i64;pub fn read(self)->i64{self.n}}fn copy(a:Array<Item>)->Array<Array<i64>>{[[a[0].read()]]}fn test(a:Array<Item>){copy(a)[0][0]=2;}",
        None,
    );
    for task in [
        "(spawn cp(a[0])).join()",
        "let t=spawn cp(a[0]);return t.join();",
    ] {
        check_capabilities(
            &format!(
                "fn cp(n:i64)->Array<i64>{{[n]}}fn pass(a:Array<i64>)->Array<i64>{{{task}}}fn test(a:Array<i64>){{pass(a)[0]=2;}}"
            ),
            None,
        );
    }
}

#[test]
fn projected_builtin_reads_and_writes() {
    for body in [
        "println(a[0].keys());",
        "println(a[0].values());",
        "println(id(a[0]));",
    ] {
        check_capabilities(
            &format!(
                "import std::collections::Map;fn id(x:Map<i64,i64>)->Map<i64,i64>{{x}}fn test(a:&Array<Map<i64,i64>>){{{body}}}"
            ),
            None,
        );
    }
    for op in ["keys", "values"] {
        check_capabilities(
            &format!(
                "import std::collections::Map;fn copy(a:&Array<i64>)->Array<i64>{{let m=Map<i64,i64>::new();m.insert(0,a[0]);return m.{op}();}}fn test(a:&Array<i64>){{copy(&a)[0]=2;}}"
            ),
            None,
        );
    }
    check_capabilities(
        "import std::collections::Map;fn copy(a:&Array<i64>)->Array<Array<i64>>{let m=Map<i64,Array<i64>>::new();m.insert(0,a);return m.values();}fn test(a:&Array<i64>){copy(&a)[0][0]=2;}",
        Some(ErrorCode::E0301),
    );
    check_capabilities(
        r#"fn copy(a:&Array<String>)->Array<Array<String>>{[[a.join("")]]}fn test(a:&Array<String>){copy(&a)[0][0]="x";}"#,
        None,
    );
    check_capabilities(
        "fn copy(a:&Array<i64>)->Array<Array<i64>>{let z=a.freeze();return [[z[0]]];}fn test(a:&Array<i64>){copy(&a)[0][0]=2;}",
        None,
    );
    check_capabilities(
        "import std::collections::Map;fn test(a:&Array<Map<i64,i64>>){a[0].insert(0,2);}",
        Some(ErrorCode::E0301),
    );
    check_capabilities(
        "import std::collections::Map;fn test(a:&Array<i64>,m:&mut Map<i64,Array<i64>>){m.insert(0,a);}",
        Some(ErrorCode::E2408),
    );
}

#[test]
fn projected_formal_specific_effects() {
    for (x, y, borrowed) in [
        ("a[0]", "new Item(1)", false),
        ("new Item(1)", "a[0]", true),
    ] {
        check_capabilities(
            &format!(
                r#"class Item{{pub n:i64;pub fn to_string(self)->String{{"ok"}}}}fn show(x:Item,y:&mut Item){{println(x);y.n=42;}}fn test(a:Array<Item>){{let mut y={y};show({x},&mut y);}}"#
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn projected_inference_context_and_witnesses() {
    for src in [
        "fn make()->Array{[]}fn main(){let x:Array<i64>=make();println(x);}",
        "fn take(x:Array<i64>){}fn relay(x:Array){take(x);}",
        "fn make()->Array{[]}fn relay()->Array<i64>{make()}",
        "fn take(x:Array<i64>){}fn make()->Array{[]}fn main(){take(make());}",
    ] {
        check_capabilities(src, None);
    }
    for actual in [
        "let m=[1];test([m.remove(0)]);",
        "let m=[1];test([m.pop()]);",
        "let m=[1];test([m.freeze()]);",
        "test([Some(1)]);",
    ] {
        check_capabilities(
            &format!("fn test(a:Array){{println(a.len());}}fn main(){{{actual}}}"),
            None,
        );
    }
    for body in [
        "test([1]);\ntest(Array<bool>::new());",
        "let x=[1];test([true]);\ntest(x);",
        "test([true]);\ntest([1]);",
    ] {
        let ds = errors(&format!(
            "fn test(a:Array){{println(a.len());}}fn main(){{{body}}}"
        ));
        assert_eq!(ds.len(), 1, "{body}: {ds:?}");
        assert_eq!(ds[0].code, ErrorCode::E0201, "{body}: {ds:?}");
        assert_eq!(ds[0].labels[0].span.line, 2, "{body}: {ds:?}");
    }
}

#[test]
fn projected_stderr_diagnostics() {
    for (import, name) in [
        ("", "eprintln"),
        ("", "std::io::eprintln"),
        ("import std::io::eprintln as warn;", "warn"),
    ] {
        let ds = errors(&format!(
            "{import}class Item{{pub n:i64;}}fn main(){{{name}(new Item(1));}}"
        ));
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, ErrorCode::E1402);
        assert!(ds[0].message.contains("cannot eprintln"), "{ds:?}");
    }
}

#[test]
fn projected_forwarded_effects_and_receiver_slots() {
    for (call, borrowed) in [
        ("let mut x=new Item(1);relay(&mut x,a[0]);", false),
        ("relay(&mut a[0],new Item(1));", true),
        ("let mut y=new Item(1);a[0].update(&mut y);", false),
        ("new Item(1).update(&mut a[0]);", true),
        ("a[0].identity().n=1;", true),
        ("println(a[0].identity());", false),
        ("let x:Option<Item>=Some(a[0]);x.unwrap().n=1;", true),
    ] {
        check_capabilities(
            &format!(
                r#"class Item{{pub n:i64;pub fn to_string(self)->String{{"ok"}}pub fn update(self,y:&mut Item){{println(self);y.n=2;}}pub fn identity(self)->Item{{self}}}}fn show(x:Item,y:&mut Item){{println(x);y.n=2;}}fn relay(x:&mut Item,y:Item){{show(y,&mut x);}}fn test(a:Array<Item>){{{call}}}"#
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn projected_independent_field_and_payload_depth() {
    for (operation, borrowed) in [
        ("let p=new Pair(a,[1]);p.second[0]=2;", false),
        ("let p=new Pair(a,[1]);p.first[0]=2;", true),
        (
            "let p:Option<Option<Array<Array<i64>>>>=Some(Some([a]));p.unwrap().unwrap()[0]=[1];",
            false,
        ),
        (
            "let p:Option<Option<Array<Array<i64>>>>=Some(Some([a]));p.unwrap().unwrap()[0][0]=1;",
            true,
        ),
    ] {
        check_capabilities(
            &format!(
                "class Pair{{pub first:Array<i64>;pub second:Array<i64>;}}fn test(a:Array<i64>){{{operation}}}"
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn projected_dispatch_keeps_each_possible_return() {
    for (body, borrowed) in [("[[a[0]]]", false), ("[a]", true)] {
        for call in ["c.rows(a)", "C::make(a)"] {
            check_capabilities(
                &format!(
                    "open class C{{pub open fn rows(self,a:Array<i64>)->Array<Array<i64>>{{[[0]]}}pub static fn make(a:Array<i64>)->Array<Array<i64>>{{{body}}}}}class D extends C{{pub override fn rows(self,a:Array<i64>)->Array<Array<i64>>{{{body}}}}}fn copy(c:C,a:Array<i64>)->Array<Array<i64>>{{let m={call};return [m[0]];}}fn test(c:C,a:Array<i64>){{copy(c,a)[0][0]=2;}}"
                ),
                borrowed.then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn shared_storage_comparators() {
    for (body, code) in [
        ("x.n<y.n", None),
        ("x.n=42;x.n<y.n", Some(ErrorCode::E0301)),
    ] {
        for call in [
            "let mut f:fn(Item,Item)->bool=cmp;c.sort_by(&mut f);",
            "let mut f:fn(Item,Item)->bool=cmp;c.sort_by(&mut f);",
            "let f:fn(Item,Item)->bool=cmp;let mut g:fn(Item,Item)->bool=f;c.sort_by(&mut g);",
        ] {
            let source = format!(
                "class Item{{pub n:i64;}}fn cmp(x:Item,y:Item)->bool{{{body}}}fn test(a:Array<Item>){{let c=[a[0],a[1]];{call}}}"
            );
            let ds = errors(&source);
            assert_eq!(
                ds.iter().map(|d| d.code).collect::<Vec<_>>(),
                vec![ErrorCode::E0301; if code.is_some() { 2 } else { 0 }],
                "{source}: {ds:?}"
            );
        }
    }
}

#[test]
fn shared_storage_projected_writes() {
    for body in [
        "let x=[m];x[0][0]=R;",
        "let x=[m];first(x)[0]=R;",
        "let x=Map<i64,Array<Array<i64>>>::new();x.insert(1,m);x.get(1).unwrap()[0]=R;",
        "let x:Option<Array<Array<i64>>>=Some(m);x.unwrap()[0]=R;",
    ] {
        for (row, borrowed) in [("a", true), ("[a[0]]", false)] {
            let body = body.replace("=R;", &format!("={row};"));
            check_capabilities(
                &format!(
                    "import std::collections::Map;fn first(x:Array<Array<Array<i64>>>)->Array<Array<i64>>{{x[0]}}fn test(a:Array<i64>){{let m=[[1]];{body}m[0][0]=9;}}"
                ),
                borrowed.then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn shared_storage_alias_fixed_point() {
    for body in [
        "let x=[[[1]]];let m=[[0]];let y=id(x);y[0]=m;x[0][0]=R;return m;",
        "let m=[[0]];wrap(m)[0][0]=R;return m;",
        "let m=[[0]];let y=wrap(m);let z=id(y);z[0][0]=R;return m;",
    ] {
        for (row, borrowed) in [("a", true), ("[a[0]]", false)] {
            let body = body.replace("=R;", &format!("={row};"));
            check_capabilities(
                &format!(
                    "fn id(x:Array<Array<Array<i64>>>)->Array<Array<Array<i64>>>{{x}}fn wrap(m:Array<Array<i64>>)->Array<Array<Array<i64>>>{{[m]}}fn copy(a:Array<i64>)->Array<Array<i64>>{{{body}}}fn test(a:Array<i64>){{copy(a)[0][0]=9;}}"
                ),
                borrowed.then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn shared_storage_binding_effects() {
    for stmt in ["let z:Item=y;z.n=1;", "let mut z:Item=y;z=y;z.n=1;"] {
        for (x, y, borrowed) in [
            ("a[0]", "new Item(1)", false),
            ("new Item(1)", "a[0]", true),
        ] {
            check_capabilities(
                &format!(
                    "class Item{{pub n:i64;}}fn write(x:Item,y:&mut Item){{{stmt}}}fn test(a:Array<Item>){{let mut y={y};write({x},&mut y);}}"
                ),
                borrowed.then_some(ErrorCode::E0301),
            );
        }
    }
    for (body, writer) in [("", false), ("self.n=42;", true)] {
        for args in ["a[0],new Item(1)", "new Item(1),a[0]"] {
            let source = format!(
                r#"class Item{{pub n:i64;pub fn to_string(self)->String{{{body}"ok"}}}}fn show(x:Item,y:Item){{let mut p=y;for i in 0..2{{println(p);p=x;}}}}fn test(a:Array<Item>){{show({args});}}"#
            );
            let diagnostics = errors(&source);
            // Declaration, forwarding parameter and borrowed caller each
            // retain their own readonly witness.
            assert_eq!(
                diagnostics.len(),
                if writer { 3 } else { 0 },
                "{source}: {diagnostics:?}"
            );
            assert!(
                diagnostics.iter().all(|d| d.code == ErrorCode::E0301),
                "{diagnostics:?}"
            );
        }
    }
    let ds = errors(
        "class Item{pub n:i64;pub k:i64;}fn write(x:&mut Item,y:&mut Item){x.n=1;\ny.k=2;}fn test(a:Array<Item>){let mut x=new Item(0,0);let mut y=a[0];write(&mut x,&mut y);}",
    );
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert_eq!(ds[0].code, ErrorCode::E0301);
    assert!(
        ds[0]
            .labels
            .iter()
            .any(|l| l.span.line == 2 && l.message.contains("`k` is written")),
        "{ds:?}"
    );
}

#[test]
fn shared_storage_declaration_and_task_results() {
    for expr in ["C::new()", "c.get(a[0])", "(spawn C::make(a[0])).join()"] {
        check_capabilities(
            &format!(
                "class C{{pub static fn new()->Array<i64>{{[1]}}pub fn get(self,k:i64)->Array<i64>{{[k]}}pub static fn make(n:i64)->Array<i64>{{[n]}}}}fn copy(a:Array<i64>,c:C)->Array<Array<i64>>{{[{expr}]}}fn test(a:Array<i64>,c:C){{copy(a,c)[0][0]=9;}}"
            ),
            None,
        );
    }
    for body in [
        "(spawn C::make(a[0])).join()",
        "let t=spawn C::make(a[0]);return t.join();",
    ] {
        check_capabilities(
            &format!(
                "class C{{pub static fn make(n:i64)->Array<i64>{{[n]}}}}fn copy(a:Array<i64>)->Array<i64>{{{body}}}fn test(a:Array<i64>){{copy(a)[0]=9;}}"
            ),
            None,
        );
    }
    check_capabilities(
        "class C{pub fn get(self,a:Array<i64>)->Array<i64>{a}}fn copy(a:Array<i64>,c:C)->Array<Array<i64>>{[c.get(a)]}fn test(a:Array<i64>,c:C){copy(a,c)[0][0]=9;}",
        Some(ErrorCode::E0301),
    );
}

#[test]
fn shared_storage_selected_builtin_and_patterns() {
    for body in [
        "let m=[ROW];return [m.pop()];",
        "let m=[ROW];return [m.remove(0)];",
        "let m=Map<i64,Array<i64>>::new();m.insert(1,ROW);return [m.remove(1).unwrap()];",
        "let x:Option<Array<i64>>=Option::Some(ROW);return [x.unwrap()];",
        "let x:Option<Option<Array<i64>>>=Some(Some(ROW));return [match x{Some(Some(v))=>v,_=>[0]}];",
        r#"let x=match true{true=>[ROW],false=>panic("bad")};return [x[0]];"#,
    ] {
        for (row, borrowed) in [("a", true), ("[a[0]]", false)] {
            let body = body.replace("ROW", row);
            check_capabilities(
                &format!(
                    "import std::collections::Map;fn copy(a:Array<i64>)->Array<Array<i64>>{{{body}}}fn test(a:Array<i64>){{copy(a)[0][0]=9;}}"
                ),
                borrowed.then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn shared_storage_map_consumers() {
    for value in [
        r#"true ? x : panic("bad")"#,
        r#"match true{true=>x,false=>panic("bad")}"#,
    ] {
        check_capabilities(
            &format!(
                "import std::collections::Map;fn show(x:Map<i64,i64>){{println({value});}}fn test(a:Array<Map<i64,i64>>){{show(a[0]);}}"
            ),
            None,
        );
    }
    check_capabilities(
        "import std::collections::Map;fn test(a:Array<Map<i64,i64>>,m:Option<Map<i64,i64>>){println(m.unwrap_or(a[0]));}",
        None,
    );
    check_capabilities(
        "import std::collections::Map;fn test(a:Array<Map<i64,i64>>){a[0].remove(1);}",
        Some(ErrorCode::E0301),
    );
    for (args, borrowed) in [("a[0],&mut m", false), ("m,&mut a[0]", true)] {
        check_capabilities(
            &format!(
                "import std::collections::Map;fn show(x:Map<i64,i64>,y:&mut Map<i64,i64>){{println(x);y.insert(1,2);}}fn test(a:Array<Map<i64,i64>>){{let mut m=Map<i64,i64>::new();show({args});}}"
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
    for (stmt, borrowed) in [("println(x.unwrap());", false), ("x.unwrap()[0]=2;", true)] {
        check_capabilities(
            &format!(
                "import std::collections::Map;fn test(a:Array<i64>){{let m=Map<i64,Array<i64>>::new();m.insert(1,a);let x=m.remove(1);{stmt}}}"
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn shared_storage_try_and_opaque() {
    for (ty, ctor, last) in [
        ("Option<Array<i64>>", "Some", "Some(1)"),
        ("Result<Array<i64>,String>", "Ok", "Ok(1)"),
    ] {
        for (row, borrowed) in [("a", true), ("[a[0]]", false)] {
            let ret = ty.replace("Array<i64>", "i64");
            check_capabilities(
                &format!(
                    "fn test(a:Array<i64>)->{ret}{{let m:{ty}={ctor}({row});let x=m?;x[0]=42;return {last};}}"
                ),
                borrowed.then_some(ErrorCode::E0301),
            );
            check_capabilities(
                &format!(
                    "fn copy(a:Array<i64>)->{ty}{{let m:{ty}={ctor}({row});let x=m?;return {ctor}(x);}}fn test(a:Array<i64>){{copy(a).unwrap()[0]=42;}}"
                ),
                borrowed.then_some(ErrorCode::E0301),
            );
        }
    }
    for (row, borrowed) in [("a", true), ("[a[0]]", false)] {
        check_capabilities(
            &format!(
                "fn f(m:Array<Array<i64>>)->Array<i64>{{if m.len()>0{{return m[0];}}f(m)}}fn test(a:Array<i64>){{let x=[{row}];f(x)[0]=42;}}"
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn shared_storage_local_object_identity() {
    for (init, use_, borrowed) in [
        ("let x=[[0]];return new Pair(x,x);", "p.y[0][0]=9;", true),
        (
            "let x=[[0]];return new Pair(x,x);",
            "let q=pair();q.y[0][0]=9;",
            false,
        ),
        ("return new Pair([[0]],[[0]]);", "p.y[0][0]=9;", false),
        ("return new Pair(row(),row());", "p.y[0][0]=9;", false),
        ("let x=row();return new Pair(x,x);", "p.y[0][0]=9;", true),
    ] {
        check_capabilities(
            &format!(
                "class Pair{{pub x:Array<Array<i64>>;pub y:Array<Array<i64>>;}}fn row()->Array<Array<i64>>{{[[0]]}}fn pair()->Pair{{{init}}}fn test(a:Array<i64>){{let p=pair();p.x[0]=a;{use_}}}"
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
    for (field, borrowed) in [("x", true), ("y", false)] {
        check_capabilities(
            &format!(
                "class Item{{pub n:i64;}}class W{{pub x:Item;pub y:Item;}}fn test(a:Array<Item>){{let w=new W(a[0],new Item(1));w.{field}.n=1;}}"
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
        check_capabilities(
            &format!(
                "class W{{pub x:Array<i64>;pub y:Array<i64>;}}fn test(a:Array<i64>){{let w=new W([0],[1]);w.x=a;w.{field}[0]=1;}}"
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
    check_capabilities(
        "class Holder{pub a:Array<i64>;}fn test(a:Array<i64>){let h=new Holder([0]);h.a=a;}",
        None,
    );
    check_capabilities(
        "class Holder{pub a:Array<i64>;}fn test(a:Array<i64>,h:Holder){h.a=a;}",
        Some(ErrorCode::E0301),
    );
}

#[test]
fn shared_storage_inference_evidence() {
    for src in [
        "fn take(n:i64){}fn relay(a:Array){take(a[0]);}",
        "fn make()->Array{[]}fn relay()->i64{make()[0]}",
        "fn make()->Array{[]}fn main(){let mut m:Array<i64>=[];m=make();println(m);}",
        "fn make()->Array{[]}fn main(){let m:Array<i64>=[];m.push(make()[0]);}",
        "fn main(){test([Option::Some(1)]);}",
        "class Maker{pub static fn make()->Array<i64>{[1]}}fn main(){test(Maker::make());}",
        "class Maker{pub v:Array<i64>;}fn relay(m:Maker){test(m.v);}",
        "class Maker<T>{pub v:T;}fn relay(m:Maker<Array<i64>>){test(m.v);}",
        "class Maker<T>{pub v:T;}fn main(){test([new Maker<i64>(1)]);}",
        "fn relay(m:Option<Array<i64>>){match m{Some(v)=>{test(v);},None=>{}};}",
    ] {
        let decl = if src.contains("test(") {
            "fn test(a:Array){println(a.len());}"
        } else {
            ""
        };
        check_capabilities(&format!("{decl}{src}"), None);
    }
}

#[test]
fn shared_storage_graphs_retain_linear_sites_and_edges() {
    use crate::semantic::array_method_effects::{solve, storage::SITE_VISITS};
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [16, 64, 256] {
        for binary in [false, true] {
            let mut src = String::from(
                "import std::collections::Array;enum Tree{Leaf(Array<i64>),Branch(Tree,Tree),Wrap(Tree)}fn build(a:Array<i64>)->Tree{let x0=Tree::Leaf(a);",
            );
            for i in 0..depth {
                let v = if binary {
                    format!("Tree::Branch(x{i},x{i})")
                } else {
                    format!("Tree::Wrap(x{i})")
                };
                src.push_str(&format!("let x{}={v};", i + 1));
            }
            src.push_str(&format!(
                "return x{depth};}}fn relay(a:Array<i64>)->Tree{{build(a)}}"
            ));
            let (p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(ds.is_empty(), "{ds:?}");
            let facts = solve(&[("", &p)], &HashMap::new());
            let Item::Function(f) = p.items.last().unwrap() else {
                panic!()
            };
            let fact = &facts[&f.span];
            let summary = fact.summary.as_ref().expect("complete summary");
            let (_, nodes) = summary.local();
            assert_eq!(nodes.len(), depth + 2);
            assert!(summary.nodes.len() <= depth + 6);
            let mut access = Access {
                active: true,
                ..Default::default()
            };
            let arg = ExprId::fresh();
            let result = ExprId::fresh();
            let i = access.node(Key::Value(arg));
            access.nodes[i].origin = Some(f.span);
            assert!(access.instantiate(summary, &[arg], result));
            let slots = access.slots.len();
            assert_eq!(slots, 1 + depth * (1 + usize::from(binary)));
            access.require_deep_access(result, f.span, AccessReason::Store(None));
            SITE_VISITS.set(0);
            EDGE_VISITS.set(0);
            assert_eq!(access.solve().len(), 1);
            println!(
                "branch={binary} depth={depth} retained={} slots={slots} sites={} edges={}",
                summary.nodes.len(),
                SITE_VISITS.get(),
                EDGE_VISITS.get()
            );
            assert!(SITE_VISITS.get() <= 4 * depth + 4);
            assert!(EDGE_VISITS.get() <= 10 * depth + 10);
        }
    }
}

#[test]
fn storage_contract_opaque_calls_and_downcasts() {
    for (row, code) in [("a", Some(ErrorCode::E0301)), ("[a[0]]", None)] {
        for src in [
            "fn cp()->Array<Array<Array<i64>>>{if true{return [[[0]]];}cp()}fn test(a:Array<i64>){let x=cp();x[0][0]=ROW;x[0][0][0]=42;}",
            "fn cp(m:Array<Array<Array<i64>>>)->Array<Array<i64>>{if true{return m[0];}cp(m)}fn test(a:Array<i64>){let m=[[0]];let x=cp([m]);x[0]=ROW;m[0][0]=42;}",
            "fn cp()->Array<Array<i64>>{if true{return [[0]];}cp()}fn test(a:Array<i64>){let x=cp();x[0]=ROW;x[0][0]=42;}",
            "class W{pub x:Array<i64>;pub fn id(self)->W{if true{return self;}self.id()}}fn test(a:Array<i64>){let w=new W([1]);w.id().x=ROW;w.x[0]=42;}",
            "interface I{}class W implements I{pub x:Array<i64>;}fn test(a:Array<i64>){let w:I=new W(ROW);match w{W(v)=>{v.x[0]=42;},_=>{}};}",
            "interface I{}class W implements I{pub x:Array<i64>;}fn test(a:Array<i64>){let x=new W([1]);let w:I=x;match w{W(v)=>{v.x=ROW;},_=>{}};x.x[0]=42;}",
            "interface I{}class W implements I{pub x:Array<i64>;}fn cp(a:Array<i64>)->Array<i64>{let w:I=new W(ROW);match w{W(v)=>v.x,_=>[0]}}fn test(a:Array<i64>){cp(a)[0]=42;}",
        ] {
            let program = src.replace("ROW", row);
            let ds = errors(&program);
            assert_eq!(ds.is_empty(), code.is_none(), "{program}: {ds:?}");
            assert!(ds.iter().all(|d| Some(d.code) == code), "{program}: {ds:?}");
        }
    }
}

#[test]
fn storage_contract_result_exits_and_projection() {
    for (row, code) in [("a", Some(ErrorCode::E0301)), ("[a[0]]", None)] {
        check_capabilities(
            &format!(
                "fn cp(a:Array<i64>)->Result<i64,Array<i64>>{{let m:Result<i64,Array<i64>>=Err({row});let x=m?;return Ok(x);}}fn test(a:Array<i64>){{cp(a).unwrap_err()[0]=42;}}"
            ),
            code,
        );
    }
    for (ok, err) in [("a", "[1]"), ("[1]", "a")] {
        for (method, v) in [("unwrap", ok), ("unwrap_err", err)] {
            let init = format!("let m:Result<Array<i64>,Array<i64>>=true ? Ok({ok}) : Err({err});");
            for program in [
                format!("fn test(a:Array<i64>){{{init}m.{method}()[0]=42;}}"),
                format!(
                    "fn copy(a:Array<i64>)->Array<i64>{{{init}m.{method}()}}fn test(a:Array<i64>){{copy(a)[0]=42;}}"
                ),
            ] {
                check_capabilities(&program, (v == "a").then_some(ErrorCode::E0301));
            }
        }
    }
    for method in ["is_err", "is_ok", "unwrap_err", "unwrap"] {
        check_capabilities(
            &format!(
                "import std::collections::Map;fn show(x:Result<Map<i64,i64>,Map<i64,i64>>){{println(x.{method}());}}fn test(a:Array<Result<Map<i64,i64>,Map<i64,i64>>>){{show(a[0]);}}"
            ),
            None,
        );
    }
}

#[test]
fn storage_contract_local_calls_and_iteration() {
    for stmt in [
        "std::io::eprintln(a);",
        "std::io::println(a);",
        "io2::eprintln(a);",
        "let v=[1];v.sort();",
        "let v=[1];v.swap(0,0);",
        "let m=[ROW];for row in m{return [row];}",
    ] {
        for (row, code) in [("a", Some(ErrorCode::E0301)), ("[a[0]]", None)] {
            let end = if stmt.contains("for row") {
                "[[0]]"
            } else {
                "[ROW]"
            };
            check_capabilities(&format!("import std::io as io2;fn cp(a:Array<i64>)->Array<Array<i64>>{{{stmt}return {end};}}fn test(a:Array<i64>){{cp(a)[0][0]=42;}}").replace("ROW",row),code);
        }
    }
    for (body, code) in [
        ("new Pair(row(),other())", None),
        ("new Pair(other(),row())", None),
        (
            "let x=other();return new Pair(x,x);",
            Some(ErrorCode::E0301),
        ),
    ] {
        check_capabilities(
            &format!(
                "class Pair{{pub x:Array<Array<i64>>;pub y:Array<Array<i64>>;}}fn row()->Array<Array<i64>>{{[[0]]}}fn other()->Array<Array<i64>>{{if true{{return row();}}[[1]]}}fn pair()->Pair{{{body}}}fn test(a:Array<i64>){{let p=pair();p.x[0]=a;p.y[0][0]=42;}}"
            ),
            code,
        );
    }
}

#[test]
fn storage_contract_local_and_external_effects() {
    let item = "class Item{pub n:i64;pub fn write(&mut self){self.n=42;}}";
    for (args, code) in [
        ("let x=a[0];let mut y=new Item(1);", None),
        ("let x=new Item(1);let mut y=a[0];", Some(ErrorCode::E0301)),
    ] {
        for expr in [
            "id(&mut y).n=42;",
            "select_y(x,&mut y).n=42;",
            "let mut z=select_y(x,&mut y);id(&mut z).n=42;",
        ] {
            check_capabilities(
                &format!(
                    "{item}fn id(x:&mut Item)->Item{{x}}fn select_y(x:Item,y:&mut Item)->Item{{id(&mut y)}}fn show(x:Item,y:&mut Item){{{expr}}}fn test(a:Array<Item>){{{args}show(x,&mut y);}}"
                ),
                code,
            );
        }
        check_capabilities(
            &format!(
                "import std::collections::Map;{item}fn show(x:Item,y:&mut Item,m:&mut Map<i64,Item>){{println(x.n);m.insert(0,y);}}fn test(a:Array<Item>,m:&mut Map<i64,Item>){{{args}show(x,&mut y,&mut m);}}"
            ),
            code,
        );
    }
    for (extra, count) in [("", 0), ("x.n=42;", 2)] {
        let source = format!(
            "{item}fn cmp(x:Item,y:Item)->bool{{let z=new Item(1);{extra}x.n<y.n}}fn test(a:Array<Item>){{let c=[a[0],a[1]];let mut callback:fn(Item,Item)->bool=cmp;c.sort_by(&mut callback);}}"
        );
        let diagnostics = errors(&source);
        assert_eq!(
            diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
            vec![ErrorCode::E0301; count],
            "{source}: {diagnostics:?}"
        );
    }
    for extra in ["", "m.insert(0,1);"] {
        check_capabilities(
            &format!(
                "import std::collections::Map;fn show(x:Map<i64,i64>){{let m=Map<i64,i64>::new();{extra}println(x);}}fn test(a:Array<Map<i64,i64>>){{show(a[0]);}}"
            ),
            None,
        );
    }
    // A closed interface dispatch family is the union of its implementers:
    // no implementer is a vacuous read, a reading implementer stays a read,
    // and one writing implementer makes the dispatch a possible write. A
    // direct dispatch names the implementation; a summarized helper carries
    // the implementer's write witness.
    for (implementer, code) in [
        ("", None),
        (
            "class R implements I{pub n:i64;pub fn to_string(self)->String{\"r\"}}",
            None,
        ),
        (
            "class R implements I{pub n:i64;pub fn to_string(&mut self)->String{\"r\"}}class W implements I{pub n:i64;pub fn to_string(&mut self)->String{self.n=1;\"w\"}}",
            Some(ErrorCode::E2408),
        ),
    ] {
        for stmt in ["println(a[0]);", "show(a[0]);", "a[0].to_string();"] {
            let receiver = if code.is_some() { "&mut self" } else { "self" };
            let parameter = if code.is_some() { "&mut I" } else { "I" };
            let stmt = if code.is_some() && stmt.starts_with("show") {
                "let mut value=a[0];show(&mut value);"
            } else {
                stmt
            };
            let code = code.map(|_| ErrorCode::E0301);
            check_capabilities(
                &format!(
                    "interface I{{fn to_string({receiver})->String;}}{implementer}fn show(x:{parameter}){{println(x);}}fn test(a:Array<I>){{{stmt}}}"
                ),
                code,
            );
        }
    }
}

#[test]
fn storage_contract_contextual_results() {
    for body in [
        "class W{pub v:Array<i64>;}fn run(w:&mut W){w.v=make();}",
        "fn run(){let rows:Array<Array<i64>>=[[0]];rows[0]=make();}",
        "class W{pub fn take(self,a:Array<i64>){}}fn run(w:W){w.take(make());}",
        "class W{pub static fn take(a:Array<i64>){}}fn run(){W::take(make());}",
        "fn run(){let m=Map<i64,Array<i64>>::new();m.insert(1,make());}",
        "class W{pub fn run(self)->Array<i64>{make()}}",
        "class W{pub fn run(self)->Array<i64>{return make();}}",
        "fn run(){let m:Option<Array<i64>>=Some(make());}",
        "fn run(){let m:Option<Array<i64>>=Option::Some(make());}",
    ] {
        for ty in ["Array<i64>", "Array"] {
            check_capabilities(
                &format!("import std::collections::Map;fn make()->{ty}{{[]}}{body}"),
                None,
            );
        }
    }
}
#[test]
fn storage_contract_declaration_results() {
    for (body, ty) in [
        (
            "class W{pub fn push(self,n:i64)->Array<i64>{[n]}}fn run(w:W){test(w.push(1));}",
            "i64",
        ),
        (
            "open class W{pub fn rows(self)->Array<i64>{[0]}}class Derived extends W{}fn run(w:Derived){test(w.rows());}",
            "i64",
        ),
        (
            "enum E{Rows(Array<i64>)}fn run(){test([E::Rows([0])]);}",
            "E",
        ),
        (
            "enum E{Rows(Array<i64>)}fn run(e:E){match e{E::Rows(x)=>{test(x);}};}",
            "i64",
        ),
        (
            "enum E<T>{Rows(T)}fn run(e:E<Array<i64>>){match e{E::Rows(x)=>{test(x);}};}",
            "i64",
        ),
        ("fn run(m:FrozenArray<Array<i64>>){test(m[0]);}", "i64"),
        ("fn run(){for row in [[1]]{test(row);}}", "i64"),
    ] {
        for signature in [format!("Array<{ty}>"), "Array".to_owned()] {
            check_capabilities(
                &format!("fn test(a:{signature}){{println(a.len());}}{body}"),
                None,
            );
        }
    }
}

#[test]
fn allocation_contract_contexts() {
    for case in [
        "class W{pub x:Array<i64>;}fn run(){let w=new W(make());}",
        "fn run(){let m=Array<Array<i64>>::with_len(2,make());}",
        "fn run(){let m=[[1]];m.insert(0,make());}",
        "fn run(){let m=[[1]];m.fill(make());}",
        "fn run(){let m=[1];let n=m.concat(make());}",
        "fn run(m:Option<Array<i64>>){m.unwrap_or(make());}",
        "fn run(m:Result<Array<i64>,String>){m.unwrap_or(make());}",
        "fn run(){let m:Result<Array<i64>,String>=Ok(make());}",
        "fn run(){let m:Result<String,Array<i64>>=Err(make());}",
        "interface W{fn take(self,m:Array<i64>);}fn run(w:W){w.take(make());}",
    ] {
        for result in ["Array<i64>", "Array"] {
            check_capabilities(&format!("fn make()->{result}{{[]}}{case}"), None);
        }
    }
}
#[test]
fn allocation_contract_evidence() {
    for (case, ty) in [
        (
            "interface W{fn rows(self)->Array<i64>;}fn run(w:W){test(w.rows());}",
            "i64",
        ),
        (
            "fn rows<T>(v:T)->Array<i64>{[1]}fn run(){test(rows(0));}",
            "i64",
        ),
        ("fn run(){let f=|v:Array<i64>| {test(v);};f([1]);}", "i64"),
        ("fn run<T>(v:T,a:Array<i64>){test(a);}", "i64"),
        (
            "fn run(){test([Result<i64,String>::Ok(1).unwrap()]);}",
            "i64",
        ),
        (
            "fn run(v:Result<Array<i64>,String>)->Result<i64,String>{test(v?);Ok(0)}",
            "i64",
        ),
        (
            "fn run(x:Array){test(x[0][0]);}fn main(){run([[[1]].freeze()]);}",
            "i64",
        ),
        (
            "fn run(){let a=[1];let b=[a.freeze()];test([b[0][0]]);}",
            "i64",
        ),
        (
            "fn run(){let m=Map::new();m.insert(1,\"abc\");test([m.get(1).unwrap()]);}",
            "String",
        ),
    ] {
        for param in [format!("Array<{ty}>"), "Array".into()] {
            check_capabilities(
                &format!(
                    "import std::collections::Map;fn test(a:{param}){{println(a.len());}}{case}"
                ),
                None,
            );
        }
    }
}
#[test]
fn allocation_contract_class_order() {
    for first in [
        "pub init(self){test([1]);}",
        "pub static mut n:i64=test([1]);",
    ] {
        let src = format!(
            "fn test(a:Array)->i64{{a.len()}}class C{{{first}pub fn check(self){{test([true]);}}}}"
        );
        let ds = errors(&src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(ds[0].code, ErrorCode::E0201, "{ds:?}");
        assert!(
            ds[0].message.contains("bool")
                && ds[0].labels[0].span.start as usize >= src.find("true").unwrap(),
            "{ds:?}"
        );
    }
}

#[test]
fn allocation_contract_opaque_and_initialized() {
    for template in [
        "fn cp()->Array<Array<Array<i64>>>{let f=||[1];return [[f()]];}fn test(a:Array<i64>){let p=cp();p[0][0]=ROW;p[0][0][0]=42;}",
        "class W{pub x:Array<Array<i64>>;pub init(self){self.x=[[1]];}}fn test(a:Array<i64>){let w=new W();w.x[0]=ROW;w.x[0][0]=42;}",
        "class W{pub x:Array<i64>;pub init(self,a:Array<i64>){self.x=ROW;let other=self;other.x[0]=42;}}",
        "class W{pub x:Array<i64>;pub init(self,a:Array<i64>){self.x=[0];let other=self;other.x=ROW;self.x[0]=42;}}",
        "class W{pub x:Array<i64>;pub init(self,a:Array<i64>){self.x=ROW;self.go();}pub fn go(&mut self){self.x[0]=42;}}",
        "class W{pub x:Array<i64>;}fn wrap(a:Array<i64>)->W{let w=new W([1]);w.x=ROW;return w;}fn test(a:Array<i64>){let w=wrap(a);println(w.x);w.x[0]=42;}",
    ] {
        for (row, code) in [("[a[0]]", None), ("a", Some(ErrorCode::E0301))] {
            check_capabilities(&template.replace("ROW", row), code);
        }
    }
}
#[test]
fn allocation_contract_external() {
    for template in [
        "class Global{pub static mut rows:Array<Array<i64>>=[[1]];}fn get()->Array<Array<i64>>{Global::rows}fn test(a:&Array<i64>){get()[0]=ROW;Global::rows[0][0]=42;}",
        "class Global{pub static mut m:Map<i64,Array<i64>>=Map<i64,Array<i64>>::new();}fn get()->Map<i64,Array<i64>>{Global::m}fn test(a:&Array<i64>){get().insert(1,ROW);Global::m.get(1).unwrap()[0]=42;}",
    ] {
        for (row, code) in [("[a[0]]", false), ("a", true)] {
            check_publication(
                &format!(
                    "import std::collections::Map;{}",
                    template.replace("ROW", row)
                ),
                code,
            );
        }
    }
    for (receiver, code) in [
        ("new Item(1)", &[][..]),
        ("a[0]", &[ErrorCode::E0301, ErrorCode::E0301][..]),
    ] {
        check_capability_errors(
            &format!(
                "import std::collections::Map;class Item{{pub n:i64;pub fn escape(&mut self,m:&mut Map<i64,Item>){{m.insert(1,self);}}}}fn test(a:Array<Item>,m:&mut Map<i64,Item>){{{receiver}.escape(&mut m);m.get(1).unwrap().n=42;}}"
            ),
            code,
        );
    }
}
#[test]
fn allocation_contract_selected_writes() {
    for path in [
        "w.id(y)",
        "W::pass(y)",
        "[y][0]",
        "m.get(0).unwrap()",
        "new W(x,y).y",
    ] {
        for (x, y, code) in [
            ("a[0]", "new Item(1)", None),
            ("new Item(1)", "a[0]", Some(ErrorCode::E0301)),
        ] {
            check_capabilities(
                &format!(
                    "import std::collections::Map;class Item{{pub n:i64;}}class W{{pub x:Item;pub y:Item;pub fn id(self,v:Item)->Item{{v}}pub static fn pass(v:Item)->Item{{v}}}}fn show(x:Item,y:&mut Item){{let w=new W(x,y);let m=Map<i64,Item>::new();m.insert(0,y);{path}.n=42;}}fn test(a:Array<Item>){{let mut y={y};show({x},&mut y);}}"
                ),
                code,
            );
        }
    }
    for (field, code) in [("y", None), ("x", Some(ErrorCode::E0301))] {
        check_capabilities(
            &format!(
                "class Item{{pub n:i64;}}class W{{pub x:Item;pub y:Item;}}fn show(w:&mut W){{w.{field}.n=42;}}fn test(a:Array<Item>){{let mut w=new W(a[0],new Item(1));show(&mut w);}}"
            ),
            code,
        );
    }
    for stmt in ["m.remove(1);", "m.insert(1,[2]);"] {
        check_capabilities(
            &format!(
                "import std::collections::Map;fn change(m:&mut Map<i64,Array<i64>>){{{stmt}}}fn test(a:Array<i64>){{let mut m=Map<i64,Array<i64>>::new();m.insert(1,a);change(&mut m);}}"
            ),
            None,
        );
    }
}
#[test]
fn allocation_contract_local_sort_and_store() {
    for stmt in [
        "let m=[1];m[0]=2;",
        "let m=[1,2];let mut callback:fn(i64,i64)->bool=cmp;m.sort_by(&mut callback);",
    ] {
        let cmp = "fn cmp(i:i64,j:i64)->bool{i<j}";
        check_capabilities(
            &format!(
                "import std::collections::Map;{cmp}fn show(x:Map<i64,i64>){{{stmt}println(x);}}fn test(a:Array<Map<i64,i64>>){{show(a[0]);}}"
            ),
            None,
        );
        check_capabilities(
            &format!(
                "{cmp}fn copy(a:Array<i64>)->Array<Array<i64>>{{{stmt}[[a[0]]]}}fn test(a:Array<i64>){{copy(a)[0][0]=42;}}"
            ),
            None,
        );
        check_capabilities(
            &format!(
                "{cmp}class Item{{pub n:i64;}}fn less(x:Item,y:Item)->bool{{{stmt}x.n<y.n}}fn test(a:Array<Item>){{let c=[a[0],a[1]];let mut callback:fn(Item,Item)->bool=less;c.sort_by(&mut callback);}}"
            ),
            None,
        );
    }
}
#[test]
fn allocation_contract_readers() {
    check_capabilities(
        "fn cp(a:Array<Result<i64,String>>)->Array<Array<bool>>{[[a[0].is_err()]]}fn test(a:Array<Result<i64,String>>){cp(a)[0][0]=false;}",
        None,
    );
    for body in [
        "println(x.entries().len());",
        "let (k,v)=x.entries()[0];println(k,v);",
    ] {
        check_capabilities(
            &format!(
                "import std::collections::Map;fn show(x:Map<i64,i64>){{{body}}}fn test(a:Array<Map<i64,i64>>){{show(a[0]);}}"
            ),
            None,
        );
    }
    check_capabilities(
        "import std::collections::Map;fn show(x:Result<Map<i64,i64>,String>){println(x.unwrap_or(Map<i64,i64>::new()));}fn test(a:Array<Result<Map<i64,i64>,String>>){show(a[0]);}",
        None,
    );
    for (row, code) in [("[a[0]]", None), ("a", Some(ErrorCode::E0301))] {
        for expression in [
            "let r:Result<Array<i64>,String>=Ok(ROW);r.unwrap_or([0])",
            "let r:Result<Array<i64>,String>=Err(\"bad\");r.unwrap_or(ROW)",
            "let m=Map<i64,Array<i64>>::new();m.insert(0,ROW);let (k,v)=m.entries()[0];return v;",
        ] {
            check_capabilities(
                &format!(
                    "import std::collections::Map;fn cp(a:Array<i64>)->Array<i64>{{{}}}fn test(a:Array<i64>){{cp(a)[0]=42;}}",
                    expression.replace("ROW", row)
                ),
                code,
            );
        }
    }
}
#[test]
fn allocation_contract_replacement() {
    for (body, borrowed) in [
        ("println(rows);", false),
        ("out=[rows[0]];", false),
        ("out=other;", false),
        ("out=rows;", true),
    ] {
        let src = format!(
            "fn change(out:&mut Array<i64>,rows:Array<i64>,other:Array<i64>){{{body}}}fn test(a:Array<i64>){{let mut x=[1];change(&mut x,a,[2]);x[0]=42;}}"
        );
        let ds = errors(&src);
        assert_eq!(!ds.is_empty(), borrowed, "{src}: {ds:?}");
        assert!(ds.iter().all(|d| d.code == ErrorCode::E0301));
    }
}

#[test]
fn allocation_contract_caller_counts() {
    use crate::{lexer::Lexer, parser::Parser, semantic::array_method_effects::solve};
    for depth in [16, 64, 256] {
        let mut code =
            "import std::collections::Array;fn mixed0(a:Array<i64>)->Array<i64>{[0]}".to_owned();
        for i in 1..=depth {
            code.push_str(&format!(
                "fn mixed{i}(a:Array<i64>)->Array<i64>{{if a.len()==0{{return a;}}mixed{}(a)}}",
                i - 1
            ));
        }
        let (p, ds) = Parser::new(Lexer::new(&code).tokenize().unwrap()).parse();
        assert!(ds.is_empty());
        let facts = solve(&[("", &p)], &HashMap::new());
        let Item::Function(f) = p.items.last().unwrap() else {
            panic!()
        };
        let summary = facts[&f.span].summary.as_ref().unwrap();
        for count in [1, 16, 128] {
            let mut access = Access {
                active: true,
                ..Default::default()
            };
            let arg = ExprId::fresh();
            let i = access.node(Key::Value(arg));
            access.nodes[i].origin = Some(f.span);
            INSTANTIATED_NODES.set(0);
            for _ in 0..count {
                let id = ExprId::fresh();
                assert!(access.instantiate(summary, &[arg], id));
                access.require_access(id, f.span, AccessReason::ElementWrite);
            }
            assert_eq!(access.solve().len(), 1);
            println!(
                "caller_depth={depth} calls={count} instantiated={}",
                INSTANTIATED_NODES.get()
            );
            assert_eq!(INSTANTIATED_NODES.get(), 4 * count);
        }
    }
}

#[test]
fn constructor_and_closure_static_roots() {
    for (source, code) in [("Global::rows", true), ("[[1]]", false)] {
        check_publication(
            &format!(
                "class Global{{pub static mut rows:Array<Array<i64>>=[[0]];}}class W{{pub x:Array<Array<i64>>;pub fn set(&mut self){{self.x={source};}}}}fn test(a:&Array<i64>){{let w=new W([[0]]);let alias=w;alias.set();w.x[0]=a;Global::rows[0][0]=42;}}"
            ),
            code,
        );
    }
    for helper in [
        "class W{pub x:Array<Array<i64>>;pub init(self){self.x=Global::rows;}}fn get()->Array<Array<i64>>{new W().x}",
        "class W{pub x:Array<Array<i64>>;pub init(self){self.x=[[0]];let other=self;let v=Global::rows;other.x=v;}}fn get()->Array<Array<i64>>{let w=new W();w.x}",
        "fn get()->Array<Array<i64>>{let f=||[0];println(f());Global::rows}",
        "fn get()->Array<Array<i64>>{let f=||Global::rows;f()}",
        "class W{pub x:Array<Array<i64>>;pub init(self){self.x=[[0]];self.init_rows();}pub fn init_rows(&mut self){self.x=Global::rows;}}fn get()->Array<Array<i64>>{new W().x}",
        "open class B{pub x:Array<Array<i64>>;pub init(self){self.x=Global::rows;}}class W extends B{pub init(self){super.init();}}fn get()->Array<Array<i64>>{new W().x}",
        "fn opaque()->Array<Array<i64>>{let f=||{return Global::rows;};f()}fn get()->Array<Array<i64>>{opaque()}",
        "fn cp()->Array<Array<Array<i64>>>{let f=||Global::rows;return [f()];}fn get()->Array<Array<i64>>{cp()[0]}",
    ] {
        for (src, code) in [("Global::rows", true), ("[[0]]", false)] {
            check_publication(
                &format!(
                    "class Global{{pub static mut rows:Array<Array<i64>>=[[1]];}}{}fn test(a:&Array<i64>){{get()[0]=a;Global::rows[0][0]=42;}}",
                    helper.replace("Global::rows", src)
                ),
                code,
            );
        }
    }
    for (src, code) in [("Global::m", true), ("Map<i64,Array<i64>>::new()", false)] {
        check_publication(
            &format!(
                "import std::collections::Map;class Global{{pub static mut m:Map<i64,Array<i64>>=Map<i64,Array<i64>>::new();}}class W{{pub x:Map<i64,Array<i64>>;pub init(self){{self.x={src};}}}}fn test(a:&Array<i64>){{let w=new W();w.x.insert(1,a);Global::m.get(1).unwrap()[0]=42;}}"
            ),
            code,
        );
    }
}

#[test]
fn constructor_and_closure_shared_children() {
    for (row, code) in [("[f()[0]]", None), ("f()", Some(ErrorCode::E0301))] {
        check_capabilities(
            &format!(
                "fn cp(m:Array<Array<i64>>)->Array<Array<i64>>{{let f=||m[0];return [{row}];}}fn test(a:Array<i64>){{let m=[a];cp(m)[0][0]=42;}}"
            ),
            code,
        );
    }
    for template in [
        "class W{pub x:Array<Array<i64>>;pub init(self){self.x=Global::rows;}}class Global{pub static mut rows:Array<Array<i64>>=[[1]];}fn test(a:Array<i64>){let w=new W();w.x[0]=ROW;Global::rows[0][0]=42;}",
        "class W{pub x:Array<i64>;pub init(self,m:Array<Array<i64>>){self.x=m[0];}}fn test(a:Array<i64>){let m=[ROW];let w=new W(m);w.x[0]=42;}",
        "class W{pub x:Array<Array<i64>>;pub init(self,p:Array<Array<Array<i64>>>){self.x=p[0];}}fn test(a:Array<i64>){let m=[[0]];let w=new W([m]);w.x[0]=ROW;m[0][0]=42;}",
        "fn make(out:&mut Array<Array<i64>>)->Array<Array<Array<i64>>>{let v=[[0]];out=v;return [v];}fn test(a:Array<i64>){let mut x=[[0]];let y=make(&mut x);y[0][0]=ROW;x[0][0]=42;}",
        "fn make(out:&mut Array<Array<i64>>)->Array<Array<i64>>{let v=[[0]];out=v;return v;}fn test(a:Array<i64>){let mut x=[[0]];let y=make(&mut x);y[0]=ROW;x[0][0]=42;}",
        "fn cp(m:Array<Array<Array<i64>>>)->Array<Array<Array<i64>>>{let f=||m[0];return [f()];}fn test(a:Array<i64>){let m=[[1]];let p=cp([m]);p[0][0]=ROW;m[0][0]=42;}",
    ] {
        check_capabilities(&template.replace("ROW", "[a[0]]"), None);
        let ds = errors(&template.replace("ROW", "a"));
        let expected = vec![ErrorCode::E0301];
        assert_eq!(
            ds.iter().map(|d| d.code).collect::<Vec<_>>(),
            expected,
            "{template}: {ds:?}"
        );
    }
    for body in [
        "let f=||m[0];return [f()];",
        "let f=||0;println(f());return [m[0]];",
        "let f=||[0];return [true ? m[0] : f()];",
        "let f=||[0];return [m[0],f()];",
    ] {
        for (src, code) in [("[a[0]]", None), ("a", Some(ErrorCode::E0301))] {
            check_capabilities(
                &format!(
                    "fn cp(m:Array<Array<i64>>)->Array<Array<i64>>{{{body}}}fn test(a:Array<i64>){{let m=[{src}];cp(m)[0][0]=42;}}"
                ),
                code,
            );
        }
    }
    for src in ["[t[0]]", "[1]"] {
        check_capabilities(
            &format!(
                "class W{{pub x:Array<i64>;pub y:Array<i64>;pub init(self,t:Array<i64>){{self.x={src};self.y=t;}}}}fn test(a:Array<i64>){{let w=new W(a);w.x[0]=42;}}"
            ),
            None,
        );
    }
}

#[test]
fn projected_callee_effects_and_witnesses() {
    let decl = "import std::collections::Map;class Item{pub n:i64;}class W{pub x:Item;pub y:Item;}";
    for body in [
        "fn relay(w:&mut W){write(&mut w.y);}",
        "fn pick(w:W)->Item{w.y}fn relay(w:&mut W){let mut target=pick(w);write(&mut target);}",
        "fn relay(w:&mut W){let m=Map<i64,Item>::new();m.insert(0,w.y);let mut target=m.get(0).unwrap();write(&mut target);}",
        "fn relay(w:&mut W){let list=[w,w];let mut cmp:fn(W,W)->bool=|p:W,q:W|{w.y.n=42;p.y.n<q.y.n};list.sort_by(&mut cmp);}",
    ] {
        for (args, code) in [
            ("a[0],new Item(1)", None),
            ("new Item(1),a[0]", Some(ErrorCode::E0301)),
        ] {
            check_capabilities(
                &format!(
                    "{decl}fn write(t:&mut Item){{t.n=42;}}{body}fn test(a:&Array<Item>){{let mut w=new W({args});relay(&mut w);}}"
                ),
                code,
            );
        }
    }
    for (field, code) in [("x", Some(ErrorCode::E2408)), ("y", None)] {
        check_capabilities(
            &format!(
                "{decl}fn put(m:&mut Map<i64,Item>,w:&mut W){{m.insert(1,w.{field});}}fn test(a:&Array<Item>){{let mut m=Map<i64,Item>::new();let mut w=new W(a[0],new Item(1));put(&mut m,&mut w);m.get(1).unwrap().n=42;}}"
            ),
            (field == "x").then_some(ErrorCode::E0301),
        );
        // A local installation keeps the alias. Only an external
        // destination exposes the value at the setter call itself.
        check_capabilities(
            &format!(
                "{decl}fn edit(i:&mut Item){{i.n=42;}}fn put(m:&mut Map<i64,Item>,w:&mut W){{m.insert(1,w.{field});}}fn test(a:&Array<Item>,m:&mut Map<i64,Item>){{let mut w=new W(a[0],new Item(1));put(&mut m,&mut w);}}"
            ),
            code,
        );
        for op in [
            "push(1)",
            "fill(1)",
            "swap(0,0)",
            "sort()",
            "pop()",
            "sort_by(&mut callback)",
        ] {
            check_capabilities(
                &format!(
                    "class W{{pub x:Array<i64>;pub y:Array<i64>;}}fn cmp(a:i64,b:i64)->bool{{a<b}}fn edit(w:&mut W){{let mut callback:fn(i64,i64)->bool=cmp;w.{field}.{op};}}fn test(a:&Array<i64>){{let mut w=new W(a,[1]);edit(&mut w);}}"
                ),
                (field == "x").then_some(ErrorCode::E0301),
            );
        }
    }
    let src = "class Item{pub n:i64;pub k:i64;}class W{pub x:Item;pub y:Item;}fn edit(w:&mut W){w.y.n=4;w.x.k=42;}fn test(a:&Array<Item>){let mut w=new W(a[0],new Item(2,3));edit(&mut w);}";
    let ds = errors(src);
    assert_eq!(ds.len(), 1);
    assert!(
        ds[0].labels.iter().any(|l| l.span.start
            == "import std::collections::Array; ".len() + src.find("k=42;").unwrap()
            && l.message == "field `k` is written here"),
        "{ds:?}"
    );
}

#[test]
fn forwarded_readers_keep_independent_storage() {
    check_capabilities(
        "fn ignore(out:&mut Array<i64>,a:Array<i64>){println(a);}fn relay(out:&mut Array<i64>,a:Array<i64>){ignore(&mut out,a);}fn test(a:Array<i64>){let mut x=[1];relay(&mut x,a);x[0]=42;}",
        None,
    );
    assert!(errors("fn set(out:&mut Array<i64>,a:Array<i64>){out=a;}fn relay(out:&mut Array<i64>,a:Array<i64>){set(&mut out,a);}fn test(a:Array<i64>){let mut x=[1];relay(&mut x,a);x[0]=42;}").iter().any(|d|d.code==ErrorCode::E0301));
    check_capabilities(
        "class Item{pub n:i64;}fn show(x:Item){let c=[x,new Item(2)];let mut comparator:fn(Item,Item)->bool=|u:Item,v:Item|u.n<v.n;c.sort_by(&mut comparator);}fn test(a:Array<Item>){show(a[0]);}fn change(i:&mut Item){i.n=42;}",
        None,
    );
}

#[test]
fn inferred_contexts_propagate_through_producers() {
    for body in [
        "class W{pub x:Array<i64>;pub init(self,v:Array<i64>){self.x=v;}}fn run(){let w=new W(make());}",
        "class W{pub static mut x:Array<i64>=make();}",
        "class W{pub static mut x:Array<i64>=[1];}fn run(){W::x=make();}",
        "fn run(){let f=||->Array<i64>{return make();};println(f());}",
        "fn run(){let a=make();a[0]=1;println(a);}",
        "fn run(){let a=[1];println(a.content_equals(make()));}",
    ] {
        for ty in ["Array", "Array<i64>"] {
            check_capabilities(&format!("fn make()->{ty}{{[]}}{body}"), None);
        }
    }
    for (ty, body) in [
        (
            "i64",
            "class W{pub static mut x:Array<i64>=[1];}fn run(){test(W::x);}",
        ),
        (
            "i64",
            "fn id<T>(x:T)->T{x}fn run(){test(id<Array<i64>>([1]));}",
        ),
        (
            "i64",
            "fn cp()->Array<i64>{[1]}fn run(){let f=cp;test(f());}",
        ),
        (
            "i64",
            "fn run(){let f=|x:i64|->Array<i64>{[x]};test(f(1));}",
        ),
        (
            "Map<i64,String>",
            "fn run(){let x=Map::new();x.insert(1,\"hi\");test([x]);}",
        ),
        (
            "String",
            "fn run(){let x=Map::new();x.insert(1,\"hi\");let m=[x];test([m[0].get(1).unwrap()]);}",
        ),
        (
            "String",
            "fn nested(m:Array){test([m[0].get(1).unwrap()]);}fn run(){let x=Map::new();x.insert(1,\"hi\");nested([x]);}",
        ),
        (
            "i64",
            "fn run(){let x=Map::new();x.insert(1,\"hi\");test([x.entries().len()]);}",
        ),
    ] {
        for sig in ["Array".to_string(), format!("Array<{ty}>")] {
            check_capabilities(
                &format!(
                    "import std::collections::Map;fn test(a:{sig}){{println(a.len());}}{body}"
                ),
                None,
            );
        }
    }
    check_capabilities("fn make()->Array{[]}fn run()->i64{make()[0][0]}", None);
}

#[test]
fn call_storage_setters_preserve_selected_aliases() {
    for set in [
        "set(&mut w,&mut v)",
        "w.set(&mut v)",
        "relay(&mut v,&mut w)",
    ] {
        for (src, expected) in [("a", vec![ErrorCode::E0301]), ("[a[0]]", vec![])] {
            let ds = errors(&format!(
                "class V{{pub row:Array<i64>;}}class W{{pub x:V;pub fn set(&mut self,v:&mut V){{self.x=v;}}}}fn set(w:&mut W,v:&mut V){{w.x=v;}}fn relay(v:&mut V,w:&mut W){{set(&mut w,&mut v);}}fn test(a:Array<i64>){{let mut w=new W(new V([1]));let mut v=new V([2]);{set};w.x.row={src};v.row[0]=42;}}"
            ));
            assert_eq!(
                ds.iter().map(|d| d.code).collect::<Vec<_>>(),
                expected,
                "{set}: {ds:?}"
            );
        }
    }
    for order in ["w.x=[[1]];w.y=G::rows;", "w.y=G::rows;w.x=[[1]];"] {
        for (field, code) in [("x", None), ("y", Some(ErrorCode::E0301))] {
            check_capabilities(
                &format!(
                    "class G{{pub static mut rows:Array<Array<i64>>=[[0]];}}class W{{pub x:Array<Array<i64>>;pub y:Array<Array<i64>>;}}fn set(w:&mut W){{{order}}}fn test(a:Array<i64>){{let mut w=new W([[0]],[[0]]);set(&mut w);w.{field}[0]=a;G::rows[0][0]=42;}}"
                ),
                code,
            );
        }
    }
}

#[test]
fn call_storage_stable_getters_and_lexical_bindings() {
    for bind in ["let f=get;", "let h=get;let f=h;"] {
        for (src, code) in [("G::rows", Some(ErrorCode::E0301)), ("[[0]]", None)] {
            for call in ["cp()", "f()"] {
                check_capabilities(
                    &format!(
                        "class G{{pub static mut rows:Array<Array<i64>>=[[0]];}}fn get()->Array<Array<i64>>{{{src}}}fn cp()->Array<Array<i64>>{{{bind}return f();}}fn test(a:Array<i64>){{{bind}{call}[0]=a;G::rows[0][0]=42;}}"
                    ),
                    code,
                );
            }
        }
    }
    for (body, code) in [
        ("println(x);if true {let println=1;}", None),
        ("if true {let println=1;}println(x);", None),
        ("let println=write;println(&mut x);", Some(ErrorCode::E0301)),
    ] {
        let mode = if code.is_some() { "&mut " } else { "" };
        check_capabilities(
            &format!(
                "import std::collections::Map;fn write(x:&mut Map<i64,i64>){{x.insert(1,1);}}fn show(x:{mode}Map<i64,i64>){{{body}}}fn test(a:Array<Map<i64,i64>>){{let mut x=a[0];show({mode}x);}}"
            ),
            code,
        );
    }
}

#[test]
fn call_storage_construction_and_forwarded_store() {
    check_capabilities(
        "class Item{pub n:i64;pub init(self,n:i64){self.n=n;}}fn cp(x:Item)->Item{new Item(x.n)}fn test(a:&Array<Item>){cp(a[0]).n=42;}",
        None,
    );
    check_capabilities(
        "class Item{pub n:i64;}class W{pub x:Item;pub init(self,x:Item){self.x=x;}}fn cp(x:Item)->W{new W(x)}fn test(a:&Array<Item>){cp(a[0]).x.n=42;}",
        Some(ErrorCode::E0301),
    );
    for (field, code) in [("y", None), ("x", Some(ErrorCode::E2408))] {
        for call in [
            "put(&mut m,&mut w)",
            "relay(&mut m,&mut w)",
            "let mut o=new Outer(w);outer(&mut m,&mut o)",
        ] {
            check_capabilities(
                &format!(
                    "import std::collections::Map;class Item{{pub n:i64;pub fn touch(&mut self){{self.n=42;}}}}class W{{pub x:Item;pub y:Item;}}class Outer{{pub pair:W;}}fn put(m:&mut Map<i64,Item>,w:&mut W){{m.insert(1,w.{field});}}fn relay(m:&mut Map<i64,Item>,w:&mut W){{put(&mut m,&mut w);}}fn outer(m:&mut Map<i64,Item>,o:&mut Outer){{relay(&mut m,&mut o.pair);}}fn test(a:&Array<Item>,m:&mut Map<i64,Item>){{let mut w=new W(a[0],new Item(1));{call};}}"
                ),
                code,
            );
        }
    }
}

#[test]
fn call_storage_distinct_invocations_and_outputs() {
    for (body, code) in [("[[1]]", None), ("shared", Some(ErrorCode::E0301))] {
        check_capabilities(
            &format!(
                "fn test(a:Array<i64>){{let shared=[[1]];let f=||{body};let m=f();let n=f();m[0]=a;n[0][0]=42;}}"
            ),
            code,
        );
        check_capabilities(
            &format!(
                "class Pair{{pub x:Array<Array<i64>>;pub y:Array<Array<i64>>;}}fn both()->Pair{{let shared=[[1]];let f=||{body};new Pair(f(),f())}}fn test(a:Array<i64>){{let p=both();p.x[0]=a;p.y[0][0]=42;}}"
            ),
            code,
        );
    }
    for (body, count) in [
        ("l=make();return make();", 0),
        ("let v=make();l=v;return v;", 1),
    ] {
        let ds = errors(&format!(
            "fn make()->Array<Array<i64>>{{[[0]]}}fn both(l:&mut Array<Array<i64>>)->Array<Array<i64>>{{{body}}}fn test(a:Array<i64>){{let mut l=[[0]];let r=both(&mut l);r[0]=a;l[0][0]=42;}}"
        ));
        assert_eq!(
            ds.iter().map(|e| e.code).collect::<Vec<_>>(),
            vec![ErrorCode::E0301; count],
            "{body}: {ds:?}"
        );
    }
}

#[test]
fn call_storage_inference_matches_explicit_signatures() {
    for (arg, ty) in [
        ("[Option::Some([1])]", "Option<c::Array<i64>>"),
        (
            "[Option::Some(c::Map<i64,i64>::new())]",
            "Option<c::Map<i64,i64>>",
        ),
    ] {
        for suffix in [String::new(), format!("<{ty}>")] {
            let src = format!(
                "import std::collections as c;fn t(a:c::Array{suffix}){{println(a.len());}}fn main(){{t({arg});}}"
            );
            let ds = check_imports(&src);
            assert!(ds.is_empty(), "{src}: {ds:?}");
        }
    }
    for (body, ty) in [
        (
            "let m=c::Map::new();m.insert(1,[1]);t([Some(m)]);",
            "Option<c::Map<i64,c::Array<i64>>>",
        ),
        (
            "let m=[[1]];t([Some(m.freeze())]);",
            "Option<FrozenArray<c::Array<i64>>>",
        ),
        (
            "t([Some(Some([[1]]))]);",
            "Option<Option<c::Array<c::Array<i64>>>>",
        ),
    ] {
        for suffix in [String::new(), format!("<{ty}>")] {
            let src = format!(
                "import std::collections as c;fn t(a:c::Array{suffix}){{println(a.len());}}fn main(){{{body}}}"
            );
            let ds = check_imports(&src);
            assert!(ds.is_empty(), "{src}: {ds:?}");
        }
    }
    for body in [
        r#"t([true ? panic("a") : 1]);"#,
        r#"t([match true{true=>panic("a"),false=>1}]);"#,
        r#"t([true ? 1 : panic("a")]);"#,
        "let f=t;f([1]);",
        "let f=t;let g=f;g([1]);",
        "let f=||[1];t(f());",
    ] {
        for suffix in ["", "<i64>"] {
            check_capabilities(
                &format!("fn t(a:Array{suffix}){{println(a);}}fn main(){{{body}}}"),
                None,
            );
        }
    }
    check_capabilities(
        "fn t(a:Array){println(a);}fn main(){let f=t;f([1]);f([true]);}",
        Some(ErrorCode::E0201),
    );
    let ambiguous = errors("fn t(a:Array){}fn main(){let f=||[];t(f());}");
    assert!(
        !ambiguous.is_empty() && ambiguous.iter().all(|d| d.code == ErrorCode::E1001),
        "{ambiguous:?}"
    );
}

#[test]
fn call_storage_checked_at_the_selected_destination() {
    for call in ["set(&mut w,&mut v)", "relay(&mut w,&mut v)"] {
        for (target, code) in [
            ("new W(new V([0]))", None),
            ("external", Some(ErrorCode::E2408)),
        ] {
            check_capabilities(
                &format!(
                    "class V{{pub row:Array<i64>;}}class W{{pub x:V;}}fn set(w:&mut W,v:&mut V){{w.x=v;}}fn relay(w:&mut W,v:&mut V){{set(&mut w,&mut v);}}fn test(a:&Array<i64>,external:&mut W){{let mut w={target};let mut v=new V(a);{call};println(w.x.row);}}"
                ),
                code,
            );
        }
    }
    for call in ["put(&mut w)", "relay(&mut w)"] {
        for (field, code) in [("x", None), ("y", Some(ErrorCode::E2408))] {
            check_capabilities(
                &format!(
                    "class G{{pub static mut r:Array<i64>=[1];}}class W{{pub x:Array<i64>;pub y:Array<i64>;}}fn put(w:&mut W){{G::r=w.{field};}}fn relay(w:&mut W){{put(&mut w);}}fn test(a:&Array<i64>){{let mut w=new W([0],a);{call};}}"
                ),
                code,
            );
        }
    }
}

#[test]
fn call_storage_reordered_setter_preserves_shared_sites() {
    for call in [
        "set(&mut w,&mut r)",
        "normal(&mut w,&mut r)",
        "both(&mut r,&mut w)",
    ] {
        for (other, code) in [("v", Some(ErrorCode::E0301)), ("new V(r,[0])", None)] {
            check_capabilities(&format!(
                "class Z{{pub n:i64;}}class V{{pub z:Z;pub row:Array<i64>;}}class W{{pub x:V;pub y:V;}}
                fn set(w:&mut W,r:&mut Z){{let v=new V(r,[0]);w.x=v;w.y={other};}}
                fn normal(w:&mut W,r:&mut Z){{set(&mut w,&mut r);}}fn both(r:&mut Z,w:&mut W){{set(&mut w,&mut r);}}
                fn test(a:Array<i64>){{let mut r=new Z(0);let mut w=new W(new V(new Z(0),[1]),new V(new Z(0),[2]));{call};w.x.row=a;w.y.row[0]=42;}}"
            ),code);
        }
    }
}

#[test]
fn call_storage_forwarded_allocations_are_per_call() {
    for call in [
        "set(&mut w);let v=set(&mut b);",
        "let v=both(&mut w,&mut b);",
        "let v=relay(&mut b,&mut w);",
    ] {
        for (access, code) in [("b.x", None), ("v", None), ("w.x", Some(ErrorCode::E0301))] {
            check_capabilities(&format!(
                "class V{{pub row:Array<i64>;}}class W{{pub x:V;}}
                 fn set(w:&mut W)->V{{let v=new V([0]);w.x=v;return v;}}
                 fn both(w:&mut W,b:&mut W)->V{{set(&mut w);return set(&mut b);}}fn relay(b:&mut W,w:&mut W)->V{{both(&mut w,&mut b)}}
                 fn test(a:Array<i64>){{let mut w=new W(new V([0]));let mut b=new W(new V([0]));{call}w.x.row=a;{access}.row[0]=42;}}"
            ),code);
        }
    }
    for (call, code) in [
        ("both(&mut w,&mut b)", None),
        ("let mut alias=w;both(&mut w,&mut alias)", None),
        ("both(&mut w,&mut b);w.x=b.x", Some(ErrorCode::E0301)),
    ] {
        check_capabilities(
            &format!(
                "class V{{pub row:Array<i64>;}}class W{{pub x:V;}}fn set(w:&mut W){{w.x=new V([0]);}}fn both(w:&mut W,b:&mut W){{set(&mut w);set(&mut b);}}fn test(a:Array<i64>){{let mut w=new W(new V([0]));let mut b=new W(new V([0]));{call};w.x.row=a;b.x.row[0]=42;}}"
            ),
            code,
        );
    }
    check_capabilities(
        "class V{pub row:Array<i64>;}class W{pub x:V;}fn set(w:&mut W)->V{let v=new V([0]);w.x=v;return v;}fn relay(w:&mut W)->V{set(&mut w)}fn test(a:Array<i64>){let mut w=new W(new V([0]));let v=relay(&mut w);w.x.row=a;v.row[0]=42;}",
        Some(ErrorCode::E0301),
    );
}

#[test]
fn call_storage_setter_output_tracks_last_definite_store() {
    for (body, code) in [
        ("set(&mut w);return set(&mut w);", Some(ErrorCode::E0301)),
        ("let v=set(&mut w);set(&mut w);return v;", None),
        (
            "let v=set(&mut w);if false {set(&mut w);}return v;",
            Some(ErrorCode::E0301),
        ),
        (
            "if true {set(&mut w);}return set(&mut w);",
            Some(ErrorCode::E0301),
        ),
    ] {
        check_capabilities(&format!(
            "class V{{pub row:Array<i64>;}}class W{{pub x:V;}}
            fn set(w:&mut W)->V{{let v=new V([0]);w.x=v;return v;}}
            fn both(w:&mut W)->V{{{body}}}fn test(a:Array<i64>){{let mut w=new W(new V([0]));let v=both(&mut w);w.x.row=a;v.row[0]=42;}}"
        ), code);
    }
}

#[test]
fn call_storage_closure_display_uses_resolved_effects() {
    for (effect, code) in [("", None), ("self.n=2;", Some(ErrorCode::E0301))] {
        let receiver = if effect.is_empty() {
            "self"
        } else {
            "&mut self"
        };
        let source = format!(
            "class Item{{pub n:i64;pub fn to_string({receiver})->String{{{effect} \"s\"}}}}
            fn show(x:Item){{let f=|v:Item|v;println(f(x));}}fn test(a:Array<Item>){{show(a[0]);}}"
        );
        let diagnostics = errors(&source);
        let expected = if code.is_some() {
            vec![ErrorCode::E0301; 2]
        } else {
            vec![]
        };
        assert_eq!(
            diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
            expected,
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn call_storage_expression_lambda_joins_early_returns() {
    for (target, code) in [("x", Some(ErrorCode::E0301)), ("y", None)] {
        check_capabilities(
            &format!(
                "class W{{pub n:i64;}}fn test(a:Array<W>){{let x=a[0];let y=new W(0);let f=|i:i64|[[i]];let g=|i:i64|match true{{true=>{{{target}.n=1;return f(i);}},false=>f(i)}};println(g(1).len());}}"
            ),
            code,
        );
    }
    for rhs in ["true", "{return true;}"] {
        check_capabilities(
            &format!("fn main(){{let f=||match true{{true=>{{return [1];}},false=>{rhs}}};}}"),
            Some(ErrorCode::E0201),
        );
    }
}

#[test]
fn call_storage_closure_exits_and_captures() {
    for (lambda, call) in [
        ("||ROW", "f()"),
        ("||{return ROW;}", "f()"),
        ("|i:i64| ROW", "f(1)"),
        ("|i:i64|{if i>0{return ROW;}return [[0]];}", "f(1)"),
        ("|i:i64|match i>0{true=>{return ROW;},false=>[[0]]}", "f(1)"),
        (
            "|i:i64|match i>0{true=>{return ROW;},false=>{return [[0]];}}",
            "f(1)",
        ),
    ] {
        for (row, code) in [
            (if call == "f()" { "[[1]]" } else { "[[i]]" }, None),
            ("shared", Some(ErrorCode::E0301)),
        ] {
            let init = format!("let shared=[[1]];let f={};", lambda.replace("ROW", row));
            for (extra, invoke) in [
                (String::new(), call),
                (format!("let g=||{call};"), "g()"),
                (format!("let g=||{{let r={call};return r;}};"), "g()"),
            ] {
                check_capabilities(
                    &format!(
                        "fn test(a:Array<i64>){{{init}{extra}let m={invoke};let n={invoke};m[0]=a;n[0][0]=42;}}"
                    ),
                    code,
                );
                check_capabilities(
                    &format!(
                        "class W{{pub x:Array<Array<i64>>;pub y:Array<Array<i64>>;}}fn make()->W{{{init}{extra}return new W({invoke},{invoke});}}fn test(a:Array<i64>){{let w=make();w.x[0]=a;w.y[0][0]=42;}}"
                    ),
                    code,
                );
            }
        }
    }
    for (arg, code) in [("a", Some(ErrorCode::E0301)), ("[a[0]]", None)] {
        check_capabilities(
            &format!("fn test(a:Array<i64>){{let f=|v:Array<i64>|{{return v;}};f({arg})[0]=42;}}"),
            code,
        );
    }
}

#[test]
fn call_storage_block_inference_scopes_returns() {
    for body in [
        "return [1];",
        "[1]",
        "let h=||{return [false];};return [1];",
        "if true{return [1];}return [2];",
        "let h=||{return [1];};h()",
    ] {
        for suffix in ["", "<i64>"] {
            check_capabilities(
                &format!(
                    "fn t(a:Array{suffix}){{println(a);}}fn main(){{let f=||{{{body}}};t(f());}}"
                ),
                None,
            );
        }
    }
    check_capabilities(
        "fn make()->Array{let f=||{return [false];};return [1];}fn main(){let a:Array<i64>=make();}",
        None,
    );
    check_capabilities(
        "fn t(a:Array){println(a);}fn main(){let f=||{return [1];};t(f());t([false]);}",
        Some(ErrorCode::E0201),
    );
}

#[test]
fn call_storage_closure_diamonds_share_templates() {
    use crate::semantic::array_method_effects::returns::CLOSURE_NODES;
    for (params, base, arg, first, second, code) in [
        ("", "[[1]]", "", "", "", None),
        ("i:i64", "[[i]]", "i", "1", "2", None),
        ("i:i64", "shared", "i", "1", "2", Some(ErrorCode::E0301)),
    ] {
        for depth in [4, 16, 64] {
            let mut src =
                format!("fn test(a:Array<i64>){{let shared=[[0]];let generate0=|{params}|{base};");
            for i in 1..=depth {
                let prev = i - 1;
                src.push_str(&format!(
                "let generate{i}=|{params}|true ? generate{prev}({arg}) : generate{prev}({arg});"
            ));
            }
            src.push_str(&format!(
            "let m=generate{depth}({first});let n=generate{depth}({second});m[0]=a;n[0][0]=42;}}"
        ));
            CLOSURE_COPIES.set(0);
            CLOSURE_NODES.set(0);
            check_capabilities(&src, code);
            let (caller, solver) = (CLOSURE_COPIES.get(), CLOSURE_NODES.get());
            println!(
                "closure_depth={depth} caller_nodes={caller} solver_nodes={solver} base={base}"
            );
            if base == "shared" {
                assert_eq!(caller, 0, "captured alias needs no copied nodes");
            } else {
                assert!((1..=32 * (depth + 1)).contains(&caller));
            }
            assert!((1..=64 * (depth + 1)).contains(&solver));
        }
    }
}

#[test]
fn call_storage_overlapping_destinations_preserve_each_invocation() {
    for (body, left, right, code) in [
        (
            "set(&mut w,&mut b);set(&mut w,&mut c);",
            "w",
            "c",
            Some(ErrorCode::E0301),
        ),
        ("set(&mut w,&mut b);set(&mut w,&mut c);", "w", "b", None),
        (
            "if flag {set(&mut w,&mut b);}set(&mut w,&mut c);",
            "w",
            "b",
            None,
        ),
        (
            "if flag {set(&mut w,&mut b);}set(&mut w,&mut c);",
            "w",
            "c",
            Some(ErrorCode::E0301),
        ),
        ("set(&mut w,&mut b);set(&mut w,&mut c);", "b", "c", None),
        (
            "set(&mut w,&mut b);if flag {set(&mut w,&mut c);}",
            "w",
            "c",
            Some(ErrorCode::E0301),
        ),
        (
            "set(&mut w,&mut b);if flag {set(&mut w,&mut c);}",
            "w",
            "b",
            Some(ErrorCode::E0301),
        ),
        (
            "set(&mut w,&mut b);if flag {set(&mut w,&mut c);}",
            "b",
            "c",
            None,
        ),
        (
            "if flag {set(&mut w,&mut b);}else {set(&mut w,&mut c);}",
            "w",
            "c",
            Some(ErrorCode::E0301),
        ),
        (
            "if flag {set(&mut w,&mut b);}else {set(&mut w,&mut c);}",
            "w",
            "b",
            Some(ErrorCode::E0301),
        ),
    ] {
        for call in [
            "both(&mut w,&mut b,&mut c,true)",
            "relay(&mut c,&mut b,&mut w)",
        ] {
            check_capabilities(&format!("class V{{pub row:Array<i64>;}}class W{{pub x:V;}}
            fn set(w:&mut W,b:&mut W){{let v=new V([0]);w.x=v;b.x=v;}}
            fn both(w:&mut W,b:&mut W,c:&mut W,flag:bool){{{body}}}fn relay(c:&mut W,b:&mut W,w:&mut W){{both(&mut w,&mut b,&mut c,true);}}
            fn test(a:Array<i64>){{let mut w=new W(new V([0]));let mut b=new W(new V([0]));let mut c=new W(new V([0]));{call};{left}.x.row=a;{right}.x.row[0]=42;}}"),code);
        }
    }
}

#[test]
fn call_storage_separate_and_shared_return_roots() {
    for (ty, result, path, code) in [
        ("V", "new V([0])", "r", None),
        ("V", "v", "r", Some(ErrorCode::E0301)),
        ("Array<V>", "[new V([0])]", "r[0]", None),
        ("Array<V>", "[v]", "r[0]", Some(ErrorCode::E0301)),
        ("Pair", "new Pair(v,new V([0]))", "r.y", None),
        (
            "Pair",
            "new Pair(v,new V([0]))",
            "r.x",
            Some(ErrorCode::E0301),
        ),
    ] {
        for name in ["set", "both", "relay"] {
            check_capabilities(&format!("class V{{pub row:Array<i64>;}}class W{{pub x:V;}}class Pair{{pub x:V;pub y:V;}}
                fn set(w:&mut W)->{ty}{{let v=new V([0]);w.x=v;return {result};}}fn both(w:&mut W)->{ty}{{set(&mut w)}}fn relay(w:&mut W)->{ty}{{both(&mut w)}}
                fn test(a:Array<i64>){{let mut w=new W(new V([0]));let r={name}(&mut w);w.x.row=a;{path}.row[0]=42;}}"), code);
        }
    }
}

#[test]
fn call_storage_closure_parameter_constraints_follow_aliases() {
    for ty in ["Array", "Array<i64>"] {
        for body in ["v.len()", "v", "{return v.len();}"] {
            for call in ["f", "h"] {
                check_capabilities(
                    &format!(
                        "fn make()->{ty}{{[]}}fn main(){{let f=|v:Array<i64>|{body};let g=f;let h=g;println({call}(make()));}}"
                    ),
                    None,
                );
            }
        }
        check_capabilities(
            &format!(
                "fn make()->{ty}{{[]}}fn main(){{let f=|i:i64,v:Array<i64>|i+v.len();println(f(1,make()));}}"
            ),
            None,
        );
    }
    check_capabilities(
        "fn make()->Array{[]}fn main(){let f=|v:Array<i64>|v.len();println(f([1]));}",
        Some(ErrorCode::E1001),
    );
    check_capabilities(
        "fn make()->Array{[]}fn main(){let f=|v:Array<i64>|v.len();let g=|v:Array<bool>|v.len();println(f(make()),g(make()));}",
        Some(ErrorCode::E0201),
    );
}

const FIELD_PAIR: &str = "class V{pub row:Array<i64>;}class W{pub x:V;}";
const FIELD_SET: &str = "fn set(w:&mut W,b:&mut W){let v=new V([0]);w.x=v;b.x=v;}";
const FIELD_ARGS: &str = "let mut w=new W(new V([0]));let mut b=new W(new V([0]));let mut c=new W(new V([0]));let mut d=new W(new V([0]));";

#[test]
fn call_storage_saved_reads_bind_before_replacement() {
    for (body, shared) in [
        ("let v=w.x;set(&mut w,&mut d);c.x=v;", "b"),
        ("c.x=w.x;set(&mut w,&mut d);", "b"),
        ("set(&mut w,&mut d);let v=w.x;c.x=v;", "d"),
        ("let alias=w;let v=alias.x;set(&mut w,&mut d);c.x=v;", "b"),
        (
            "if flag {set(&mut w,&mut d);}else{set(&mut w,&mut d);}c.x=w.x;",
            "d",
        ),
        ("if flag {set(&mut w,&mut d);}c.x=w.x;", "bd"),
        ("while flag {set(&mut w,&mut d);}c.x=w.x;", "bd"),
        ("let v=w.x;w.x=d.x;c.x=v;", "b"),
        ("let v=w.x;set(&mut w,&mut b);c.x=v;", ""),
        ("if flag {c.x=w.x;return;}set(&mut w,&mut d);c.x=w.x;", "bd"),
    ] {
        for arg in ["b", "d"] {
            let code = shared.contains(arg).then_some(ErrorCode::E0301);
            let src=format!("{FIELD_PAIR}{FIELD_SET}fn both(w:&mut W,b:&mut W,c:&mut W,d:&mut W,flag:bool){{set(&mut w,&mut b);{body}}}
                fn test(a:Array<i64>){{{FIELD_ARGS}both(&mut w,&mut b,&mut c,&mut d,true);{arg}.x.row=a;c.x.row[0]=42;}}");
            check_capabilities(&src, code);
            if !body.contains("return;") {
                check_capabilities(
                    &format!(
                        "{FIELD_PAIR}{FIELD_SET}fn test(a:Array<i64>,flag:bool){{{FIELD_ARGS}set(&mut w,&mut b);{body}{arg}.x.row=a;c.x.row[0]=42;}}"
                    ),
                    code,
                );
            }
        }
    }
}

#[test]
fn call_storage_saved_values_cross_call_boundaries() {
    for (helper, call, alias) in [
        (
            "fn save(w:&mut W,b:&mut W,d:&mut W)->V{set(&mut w,&mut b);let v=w.x;set(&mut w,&mut d);return v;}",
            "c.x=save(&mut w,&mut b,&mut d);",
            "b",
        ),
        (
            "fn save(w:&mut W,b:&mut W,d:&mut W)->V{set(&mut w,&mut b);set(&mut w,&mut d);return w.x;}",
            "c.x=save(&mut w,&mut b,&mut d);",
            "d",
        ),
        (
            "fn save(w:&mut W,b:&mut W,r:&mut W,d:&mut W,c:&mut W){set(&mut w,&mut b);let v=r.x;set(&mut w,&mut d);c.x=v;}",
            "let mut alias=w;save(&mut w,&mut b,&mut alias,&mut d,&mut c);",
            "b",
        ),
        (
            "fn save(w:&mut W,b:&mut W,r:&mut W,d:&mut W,c:&mut W){set(&mut w,&mut b);let v=r.x;set(&mut w,&mut d);c.x=v;}",
            "let mut alias=c;save(&mut w,&mut b,&mut alias,&mut d,&mut c);",
            "",
        ),
        (
            "fn save(v:&mut V,c:&mut W){c.x=v;}",
            "set(&mut w,&mut b);save(&mut w.x,&mut c);set(&mut w,&mut d);",
            "b",
        ),
    ] {
        for arg in ["b", "d"] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}{FIELD_SET}{helper}fn test(a:Array<i64>){{{FIELD_ARGS}{call}{arg}.x.row=a;c.x.row[0]=42;}}"
                ),
                (arg == alias).then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_comparator_installs_element_aliases() {
    for (body, code) in [
        ("l.x=r.x;return false;", Some(ErrorCode::E0301)),
        ("set(&mut l,&mut r);return false;", Some(ErrorCode::E0301)),
        ("return l.x.row[0]<r.x.row[0];", None),
        ("return false;", None),
    ] {
        let captured = body
            .replace("l.x", "w.x")
            .replace("r.x", "b.x")
            .replace("&mut l", "&mut w")
            .replace("&mut r", "&mut b");
        for arg in [
            "|l:W,r:W|cmp(&mut w,&mut b)".into(),
            "g".into(),
            format!("|l:W,r:W|{{{captured}}}"),
        ] {
            check_capabilities(&format!("{FIELD_PAIR}{FIELD_SET}fn cmp(l:&mut W,r:&mut W)->bool{{{body}}}
                fn test(a:Array<i64>){{{FIELD_ARGS}let f:fn(W,W)->bool=|l:W,r:W|cmp(&mut w,&mut b);let g:fn(W,W)->bool=f;let m=[w,b];let mut selected:fn(W,W)->bool={arg};m.sort_by(&mut selected);w.x.row=a;b.x.row[0]=42;}}"),code);
        }
    }
}

#[test]
fn call_storage_declared_function_types_supply_evidence() {
    for body in [
        "let f:fn(Array<i64>)->i64=|v|v.len();println(f(make()));",
        "let f:fn(Array<i64>)->i64=|v|v.len();let g=f;let h=g;println(h(make()));",
        "let f:fn(Array<i64>)->i64=|v|v.len();println(f(Option::Some(make()).unwrap()));",
        "let mut f:fn(Array<i64>)->i64=|v|v.len();println(f(make()));",
        "let f:fn(Array<Array<i64>>)->i64=|v|v.len();println(f([make()]));",
        "let f:fn(Array<i64>)->i64=|v|v.len();println(f(true ? make() : [1]));",
        "let f:fn(i64,Array<i64>)->i64=|n,v|v.len()+n;println(f(1,make()));",
        "let f:fn()->Array<i64>=||make();println(f());",
        "let f:fn()->Array<i64>=||{return make();};println(f());",
        "let x:Array<i64>=make().slice(0,0);println(x);",
        "println(make().contains(1));",
        "println(make().index_of(1).is_some());",
        "println(make().content_equals([1]));",
        "println(make().concat([1]));",
    ] {
        for ty in ["Array", "Array<i64>"] {
            check_capabilities(&format!("fn make()->{ty}{{[]}}fn main(){{{body}}}"), None);
        }
    }
    for (lhs, rhs) in [("bool", "i64"), ("i64", "bool")] {
        let source = format!(
            "fn make()->Array{{[]}}fn main(){{let f:fn(Array<{lhs}>)->i64=|v|v.len();let g:fn(Array<{rhs}>)->i64=|v|v.len();println(f(make()),g(make()));}}"
        );
        check_capabilities(&source, Some(ErrorCode::E0201));
    }
}

fn forwarding_grid(kind: &str, d: usize, b: usize, c: usize) -> String {
    let variants = (0..b)
        .map(|i| format!("B{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut s = format!(
        "enum Flag{{{variants}}}class Holder{{pub rows:Array<Array<i64>>;}}fn pass(m:Array<Array<i64>>)->Array<Array<i64>>{{m}}fn sample(x:Array){{println(x.len());}}fn test(a:Array<i64>){{sample([1]);let shared=[[1]];"
    );
    s.push_str(if kind == "capture" {
        "let layer0=|i:i64|shared;"
    } else {
        "let layer0=|i:i64|[[i]];"
    });
    for level in 1..=d {
        let alias = kind == "alias" || kind == "mixed" && level % 2 == 0;
        let arg = if alias { "j" } else { "i" };
        let call = format!("layer{}({arg})", level - 1);
        let expr = if kind == "lexical" {
            s.push_str(&format!("let alt{level}=layer{};", level - 1));
            let mut tree = format!("(true ? {call} : alt{level}(i))");
            for _ in 1..b.ilog2() {
                tree = format!("(true ? {tree} : {tree})");
            }
            tree
        } else if kind == "match" || kind == "capture" || kind == "mixed" && !alias {
            let arms = (0..b)
                .map(|i| format!("Flag::B{i}=>{call}"))
                .collect::<Vec<_>>()
                .join(",");
            format!("match Flag::B0{{{arms}}}")
        } else {
            let mut tree = call;
            for _ in 0..b.ilog2() {
                tree = format!("(i>0 ? {tree} : {tree})");
            }
            tree
        };
        let body = if alias {
            format!("{{let j=i;return {expr};}}")
        } else {
            expr
        };
        s.push_str(&format!("let layer{level}=|i:i64|{body};"));
    }
    for n in 0..c {
        s.push_str(&format!("let r{n}=layer{d}(1);"));
    }
    s.push_str("let h=new Holder([[0]]);h.rows=pass(r0);h.rows[0]=a;r1[0][0]=42;");
    for n in 2..c {
        s.push_str(&format!("println(r{n}.len());"));
    }
    s.push('}');
    s
}

#[test]
fn call_storage_equivalent_forwarding_grid() {
    use crate::semantic::{
        array_method_effects::{
            returns::{CLOSURE_NODES, EXPANSIONS, SUBSTITUTION_PEAK},
            storage::{SITE_VISITS, VERSION_PEAK},
        },
        array_parameters::{EVENTS, LINKS},
    };
    let counters = [
        &CLOSURE_COPIES,
        &CLOSURE_NODES,
        &INSTANTIATED_NODES,
        &SITE_VISITS,
        &EVENTS,
        &LINKS,
        &TEMPLATE_COUNT,
        &TEMPLATE_REQUESTS,
        &EXPANSIONS,
        &ACCESS_PEAK,
        &VERSION_PEAK,
        &SUBSTITUTION_PEAK,
    ];
    let mut exceeded = Vec::new();
    for kind in ["match", "ternary", "alias", "capture", "mixed", "lexical"] {
        let mut per_call = None;
        for (d, b, c) in [
            (1, 2, 2),
            (4, 2, 2),
            (16, 2, 2),
            (64, 2, 2),
            (4, 4, 2),
            (4, 8, 2),
            (4, 16, 2),
            (4, 2, 8),
            (4, 2, 32),
            (4, 2, 128),
            (16, 2, 8),
            (16, 2, 128),
            (64, 2, 8),
            (64, 2, 128),
        ] {
            let src = forwarding_grid(kind, d, b, c);
            for counter in counters {
                counter.set(0);
            }
            check_capabilities(&src, (kind == "capture").then_some(ErrorCode::E0301));
            let counts = counters.map(|x| x.get());
            println!("grid {kind} {d} {b} {c} {counts:?}");
            let [
                copies,
                nodes,
                instantiated,
                sites,
                events,
                links,
                templates,
                requests,
                expansions,
                peak,
                versions,
                subst,
            ] = counts;
            assert!(
                (copies > 0 || kind == "capture")
                    && nodes > 0
                    && sites > 0
                    && events > 0
                    && links > 0
                    && peak > 0
                    && instantiated > 0
                    && versions > 0
                    && subst > 0
            );
            assert_eq!(templates, 1);
            assert!(requests >= c && requests <= d * b + c, "{counts:?}");
            assert_eq!(expansions, c);
            if kind == "capture" {
                assert_eq!((copies, nodes), (0, 1));
            } else {
                assert_eq!(
                    *per_call.get_or_insert((copies / c, nodes / c)),
                    (copies / c, nodes / c)
                );
            }
            assert!(copies <= 8 * c && nodes <= 8 * c);
            if !(events <= 256 + 64 * d * b + 48 * c
                && peak <= 128 + 32 * d * b + 32 * c
                && sites <= 64 + 16 * d * b + 16 * c)
            {
                exceeded.push((kind, d, b, c, counts));
            }
            super::replay::LEXICAL_TARGETS_DISABLED.set(true);
            super::WITHOUT_LAMBDA_DEMAND.set(true);
            check_capabilities(&src, (kind == "capture").then_some(ErrorCode::E0301));
            super::WITHOUT_LAMBDA_DEMAND.set(false);
            super::replay::LEXICAL_TARGETS_DISABLED.set(false);
        }
    }
    assert!(exceeded.is_empty(), "{exceeded:?}");
}

#[test]
fn lexical_callback_targets_preserve_capture_versions() {
    use super::replay::LEXICAL_TARGETS_DISABLED;
    for (operations, rejected) in [
        ("let before=get();held.row=a;before[0]=2;", false),
        ("held.row=a;let after=get();after[0]=2;", true),
        (
            "let before=get();held.row=a;let after=get();before[0]=2;",
            false,
        ),
        (
            "held.row=a;let before=get();held.row=[0];get()[0]=2;",
            false,
        ),
        (
            "held.row=a;let before=get();held.row=[0];before[0]=2;",
            true,
        ),
    ] {
        for repeated in [false, true] {
            for unrelated in ["", "let unrelated=[9];unrelated[0]=3;"] {
                let body = format!("let get=||held.row;{unrelated}{operations}");
                let body = if repeated {
                    format!("for i in 0..2{{held.row=[0];{body}}}")
                } else {
                    body
                };
                let source = format!(
                    "class V{{pub row:Array<i64>;}}fn test(a:Array<i64>){{let mut held=new V([0]);{body}}}"
                );
                check_capabilities(&source, rejected.then_some(ErrorCode::E0301));
                LEXICAL_TARGETS_DISABLED.set(true);
                check_capabilities(&source, rejected.then_some(ErrorCode::E0301));
                LEXICAL_TARGETS_DISABLED.set(false);
            }
        }
    }
}

#[test]
fn call_storage_local_setter_sources() {
    for (body, code) in [
        ("let mut v=new V([0]);set(&mut w,&mut v);", None),
        (
            "let f=|i:&mut W,j:&mut W|{i.x=j.x;};f(&mut w,&mut b);",
            Some(ErrorCode::E0301),
        ),
        (
            "let f=|i:&mut W,j:&mut W|{i.x=j.x;};let mut alias=w;f(&mut w,&mut alias);",
            None,
        ),
        ("let mut v=new V([0]);set(&mut w,&mut v);", None),
        (
            "let mut v=new V([0]);set(&mut w,&mut v);set(&mut b,&mut v);",
            Some(ErrorCode::E0301),
        ),
        (
            "let mut v=new V([0]);set(&mut w,&mut v);b.x=v;",
            Some(ErrorCode::E0301),
        ),
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn set(w:&mut W,v:&mut V){{w.x=v;}}fn both(w:&mut W,b:&mut W){{{body}}}fn test(a:Array<i64>){{{FIELD_ARGS}both(&mut w,&mut b);w.x.row=a;b.x.row[0]=42;}}"
            ),
            code,
        );
    }
}

#[test]
fn call_storage_helper_comparator_checks_at_the_write() {
    for cb in [
        "|l:W,r:W|cmp(&mut w,&mut b)",
        "f",
        "|l:W,r:W|{w.x=b.x;return false;}",
        "g",
    ] {
        for (tail, code) in [
            ("b.x.row[0]=42;", Some(ErrorCode::E0301)),
            ("c.x.row[0]=42;", None),
        ] {
            let binding = if cb == "g" {
                "let g:fn(W,W)->bool=|l:W,r:W|{w.x=b.x;return false;};"
            } else {
                ""
            };
            let src = format!(
                "{FIELD_PAIR}fn cmp(l:&mut W,r:&mut W)->bool{{l.x=r.x;return false;}}fn order(w:&mut W,b:&mut W){{let mut w=w;let mut b=b;let f:fn(W,W)->bool=|l:W,r:W|cmp(&mut w,&mut b);{binding}let m=[w,b];let mut selected:fn(W,W)->bool={cb};m.sort_by(&mut selected);}}fn test(a:Array<i64>){{{FIELD_ARGS}order(&mut w,&mut b);w.x.row=a;{tail}}}"
            );
            check_capabilities(&src, code);
        }
    }
}

#[test]
fn call_storage_ordered_setter_diamonds_share_plans() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::storage::VERSION_PEAK;
    let mut unit = None;
    for alias in ["direct", "alias", "early", "else_return", "both_return"] {
        for d in [1, 4, 16, 64] {
            for c in [1, 8, 32] {
                let mut source = format!(
                    "{FIELD_PAIR}{}",
                    FIELD_SET
                        .replace("w:W,b:W", "w:&mut W,b:&mut W")
                        .replace("fn set", "fn set0")
                );
                for level in 1..=d {
                    let prev = level - 1;
                    let other = if alias == "alias" {
                        source.push_str(&format!(
                            "fn alias{level}(w:&mut W,b:&mut W){{set{prev}(&mut w,&mut b);}}"
                        ));
                        format!("alias{level}")
                    } else {
                        format!("set{prev}")
                    };
                    if matches!(alias, "else_return" | "both_return") {
                        let exit = if alias == "both_return" {
                            "return;"
                        } else {
                            ""
                        };
                        source.push_str(&format!("fn set{level}(w:&mut W,b:&mut W){{if true{{set{prev}(&mut w,&mut b);return;}}else{{set{prev}(&mut w,&mut b);{exit}}}}}"));
                    } else if alias == "early" {
                        source.push_str(&format!("fn set{level}(w:&mut W,b:&mut W){{if true{{set{prev}(&mut w,&mut b);return;}}set{prev}(&mut w,&mut b);}}"));
                    } else {
                        source.push_str(&format!("fn set{level}(w:&mut W,b:&mut W){{if true{{set{prev}(&mut w,&mut b);}}else{{{other}(&mut w,&mut b);}}}}"));
                    }
                }
                source.push_str(&format!("fn test(a:Array<i64>){{{FIELD_ARGS}"));
                source.push_str(&format!("set{d}(&mut w,&mut b);").repeat(c));
                source.push_str("w.x.row=a;b.x.row[0]=42;}");
                REPLAY_NODES.set(0);
                REPLAY_WRITES.set(0);
                VERSION_PEAK.set(0);
                check_capabilities(&source, Some(ErrorCode::E0301));
                let (nodes, versions) = (REPLAY_NODES.get(), VERSION_PEAK.get());
                // Two leaf stores are required. Permit one additional pair
                // of conservative replay stores per invocation, independently
                // of diamond depth; node and version bounds remain separate.
                let writes = REPLAY_WRITES.get();
                assert!((2 * c..=4 * c).contains(&writes));
                println!("setter grid {alias} {d} {c} {nodes} {versions} writes={writes}");
                assert!(nodes > 0 && versions > 0 && versions <= 16 + 8 * c);
                assert_eq!(nodes, *unit.get_or_insert(nodes / c) * c);
            }
        }
    }
}

#[test]
fn call_storage_captures_and_permuted_arguments_keep_their_identity() {
    for (body, shared) in [
        (
            "let f=|i:W,j:W|i;let h=|i:W,j:W|f(i,j);let v=h(w,b);",
            false,
        ),
        (
            "let f=|i:W,j:W|i;let h=|i:W,j:W|true ? f(i,j) : f(j,i);let v=h(w,b);",
            true,
        ),
        (
            "let f=|i:i64|w;let g=|i:i64|b;let h=|i:i64|match true{true=>f(i),false=>g(i)};let v=h(0);",
            true,
        ),
        (
            "let f=|i:i64|w;let h=|i:i64|match true{true=>f(i),false=>f(i)};let v=h(0);",
            false,
        ),
        (
            "let m=[w];let mut compare:fn(W,W)->bool=|l:W,r:W|{w.x=b.x;return false;};m.sort_by(&mut compare);let v=w;",
            true,
        ),
        (
            "let m=[w];let mut compare:fn(W,W)->bool=|l:W,r:W|{w.x=c.x;return false;};m.sort_by(&mut compare);let v=w;",
            false,
        ),
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn test(a:Array<i64>){{{FIELD_ARGS}{body}v.x.row=a;b.x.row[0]=42;}}"
            ),
            shared.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn call_storage_write_permissions_follow_reaching_field() {
    for (ty, exit) in [("", ""), ("->V", "return w.x;"), ("->bool", "return true;")] {
        for (body, bad) in [
            ("w.x=b.x;w.x.row=[42];", true),
            ("b.x.row=[42];b.x=new V([0]);", true),
            ("b.x=new V([0]);b.x.row=[42];", false),
            ("w.x.row=[42];w.x=b.x;", false),
        ] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn change(w:&mut W,b:&mut W){ty}{{{body}{exit}}}fn test(a:Array<V>){{let mut w=new W(new V([0]));let mut b=new W(a[0]);change(&mut w,&mut b);}}"
                ),
                bad.then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_implicit_display_installs_alias() {
    for display in ["println(w);", "println(0,w);", "w.to_string();"] {
        for change in ["self.x=self.y;", ""] {
            check_capabilities(
                &format!(
                    r#"class V{{pub row:Array<i64>;}}class W{{pub x:V;pub y:V;pub n:i64;pub fn to_string(&mut self)->String{{{change}"ok"}}}}
            fn show(w:&mut W){{{display}w.n=1;}}fn test(a:Array<i64>){{let mut w=new W(new V([0]),new V([0]),0);show(&mut w);w.y.row=a;w.x.row[0]=42;}}"#
                ),
                (!change.is_empty()).then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_skipped_and_repeated_paths() {
    for (body, write) in [
        ("let x=false && reset(&mut w);", "w.x.row[0]=42;"),
        ("let x=true || reset(&mut w);", "w.x.row[0]=42;"),
        (
            "let mut i=0;while save(&mut w,&mut c,i){w.x=b.x;i=1;}",
            "c.x.row[0]=42;",
        ),
        ("defer{reset(&mut w);}", "w.x.row[0]=42;"),
        (
            "let ch=Channel<i64>::new();select{let v=ch.recv()=>{reset(&mut w);}default=>{}}",
            "w.x.row[0]=42;",
        ),
        (
            "match true{true if set(&mut w,&mut b)=>{},_=>{}};",
            "w.x.row[0]=42;",
        ),
    ] {
        for helper in [false, true] {
            for row in ["a", "[0]"] {
                let init = if body.starts_with("match") || body.contains("while") {
                    "b"
                } else {
                    "w"
                };
                let call = if helper {
                    "run(&mut w,&mut b,&mut c);"
                } else {
                    body
                };
                // Inside the helper the deferred reset is still pending.
                // On return it has executed, so the caller sees fresh storage.
                let before_exit = if helper && body.starts_with("defer") {
                    write
                } else {
                    ""
                };
                check_capabilities(
                    &format!(
                        "{FIELD_PAIR}fn reset(w:&mut W)->bool{{w.x=new V([0]);return true;}}fn save(w:&mut W,c:&mut W,i:i64)->bool{{c.x=w.x;return i==0;}}fn set(w:&mut W,b:&mut W)->bool{{w.x=b.x;return false;}}fn run(w:&mut W,b:&mut W,c:&mut W){{{body}{before_exit}}}fn test(a:Array<i64>){{{FIELD_ARGS}{init}.x.row={row};{call}{write}}}"
                    ),
                    (row == "a").then_some(ErrorCode::E0301),
                );
            }
        }
    }
}

#[test]
fn call_storage_guard_failure_and_repeated_allocations() {
    for value in ["a[0]", "new V([1])"] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn set(w:&mut W,b:&mut W)->bool{{w.x=b.x;return false;}}fn show(w:&mut W,b:&mut W){{match true{{true if set(&mut w,&mut b)=>{{}},_=>{{w.x.row=[42];}}}};}}fn test(a:Array<V>){{let mut w=new W(new V([1]));let mut b=new W({value});show(&mut w,&mut b);}}"
            ),
            (value == "a[0]").then_some(ErrorCode::E0301),
        );
    }
    for row in ["a", "[0]"] {
        for body in [
            "b.x.row=ROW;match true{true if set(&mut w,&mut b)=>{},_=>{w.x.row[0]=42;}};",
            "let m:Array<V>=[];for i in 0..2{m.push(new V([0]));}m[0].row=ROW;m[1].row=[2];m[0].row[0]=42;",
        ] {
            check_capabilities(&format!("{FIELD_PAIR}fn set(w:&mut W,b:&mut W)->bool{{w.x=b.x;return false;}}fn test(a:Array<i64>){{{FIELD_ARGS}{body}}}").replace("ROW",row),(row=="a").then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_lexical_closure_execution() {
    for (body, bad) in [
        (
            "w.x.row=a;let f=|r:&mut W,z:Option<i64>|->Option<i64>{let y=z?;r.x=new V([0]);return Some(y);};let n:Option<i64>=None;f(&mut w,n);w.x.row[0]=42;",
            true,
        ),
        (
            "w.x.row=a;let f=|r:&mut W|{if true{return;}r.x=new V([0]);};f(&mut w);w.x.row[0]=42;",
            true,
        ),
        (
            "w.x.row=a;let f=||{if true{return 1;}w.x=new V([0]);return 0;};f();w.x.row[0]=42;",
            true,
        ),
        (
            "w.x.row=a;let f=||{w.x=new V([0]);};f();w.x.row[0]=42;",
            false,
        ),
        (
            "let mut x=[0];let f=|y:&mut V|{x=y.row;};let mut input=new V(a);f(&mut input);x[0]=42;",
            true,
        ),
        (
            "let mut x=[0];let f=|y:&mut V|{x=[y.row[0]];};let mut input=new V(a);f(&mut input);x[0]=42;",
            false,
        ),
        ("let f=||{w.x=b.x;};b.x.row=a;w.x.row[0]=42;f();", false),
        ("let f=||{w.x=b.x;};b.x.row=a;w.x.row[0]=42;", false),
        ("let f=||{w.x=b.x;};b.x.row=a;f();w.x.row[0]=42;", true),
    ] {
        check_capabilities(
            &format!("{FIELD_PAIR}fn test(a:Array<i64>){{{FIELD_ARGS}{body}}}"),
            bad.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn call_storage_variant_closures_preserve_ordered_replacement() {
    for (ty, value) in [
        ("Option<i64>", "Some(1)"),
        ("Option<i64>", "Option::Some(1)"),
        ("Result<i64,i64>", "Ok(1)"),
        ("Result<i64,i64>", "Err(1)"),
        ("Result<i64,i64>", "Result::Ok(1)"),
        ("Result<i64,i64>", "Result::Err(1)"),
        ("Pair", "Pair::Values(1,2)"),
    ] {
        for (replacement, bad) in [
            ("r.x=new V([0]);", false),
            ("if true{return VALUE;}r.x=new V([0]);", true),
            ("", true),
        ] {
            let replacement = replacement.replace("VALUE", value);
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}enum Pair{{Values(i64,i64)}}fn test(a:Array<i64>){{{FIELD_ARGS}w.x.row=a;let f=|r:&mut W|->{ty}{{{replacement}return {value};}};f(&mut w);w.x.row[0]=42;}}"
                ),
                bad.then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_variant_closures_keep_payload_effects_and_aliases() {
    for (ty, constructor) in [
        ("Option<Array<i64>>", "Some"),
        ("Option<Array<i64>>", "Option::Some"),
        ("Result<Array<i64>,i64>", "Ok"),
        ("Result<Array<i64>,i64>", "Result::Ok"),
    ] {
        for (body, bad) in [
            ("let old=r.x.row;r.x=new V([0]);return CTOR(old);", true),
            ("r.x=new V([0]);return CTOR(r.x.row);", false),
            ("return CTOR(replace(&mut r));", true),
        ] {
            let body = body.replace("CTOR", constructor);
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn replace(r:&mut W)->Array<i64>{{let old=r.x.row;r.x=new V([0]);return old;}}fn test(a:Array<i64>){{{FIELD_ARGS}w.x.row=a;let f=|r:&mut W|->{ty}{{{body}}};let out=f(&mut w);w.x.row[0]=42;out.unwrap()[0]=42;}}"
                ),
                bad.then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_exposure_sees_current_fields() {
    for (body, bad) in [
        ("w.x=new V([0]);o.w=w;", false),
        ("w.x.row=[0];o.w=w;", false),
        ("o.w=w;w.x=new V([0]);", true),
        ("let v=w.x;w.x=new V([0]);o.w=new W(v);", true),
        ("if true{w.x.row=[0];}o.w=w;", true),
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}class O{{pub w:W;}}fn test(a:&Array<i64>,o:&mut O){{{FIELD_ARGS}w.x.row=a;{body}}}"
            ),
            bad.then_some(ErrorCode::E2408),
        );
    }
}

#[test]
fn inferred_array_reverse_context_and_spawn() {
    check_capabilities(
        "fn make()->Array{[]}fn main(){let x=make();println(x.len());}",
        Some(ErrorCode::E1001),
    );
    for ty in ["Array", "Array<i64>"] {
        for body in [
            "let x=[make()];x[0].push(1);",
            "let x=true ? make() : make();x.push(1);",
            "let x=match true{true=>make(),false=>make()};x.push(1);",
            "make().insert(0,1);",
            "let i:i64=make().pop();",
            "let i:i64=make().remove(0);",
            "let mut f:fn()->Array<i64>=make;println(f());",
            "let mut f:fn()->Array<i64>=other;f=make;println(f());",
            "take<i64>(make());",
        ] {
            check_capabilities(
                &format!(
                    "fn make()->{ty}{{[]}}fn other()->Array<i64>{{[1]}}fn take<T>(a:Array<T>){{}}fn main(){{{body}}}"
                ),
                None,
            );
        }
        check_capabilities(
            &format!(
                "fn cp(a:Array<i64>)->Array<i64>{{[a[0]]}}fn test(a:{ty}){{println(a.len());}}fn main(){{let a=[1];let b=(spawn cp(a)).join();test(b);}}"
            ),
            None,
        );
    }
    for ty in ["Array", "Array<i32>"] {
        check_capabilities(
            &format!(
                "fn test(a:{ty}){{println(a.len());}}fn main(){{let i:i32=1;let j=1+i;test([j]);}}"
            ),
            None,
        );
    }
}

#[test]
fn call_storage_join_result_keeps_producer() {
    for row in ["a", "[a[0]]"] {
        for op in [
            "println(t.join_result().unwrap()[0]);",
            "t.join_result().unwrap()[0]=42;",
            "select{let y=t.join_result()=>{y.unwrap()[0]=42;}}",
        ] {
            check_capabilities(
                &format!(
                    "fn cp(a:Array<i64>)->Array<i64>{{{row}}}fn test(a:Array<i64>){{local {{let t=spawn cp(a);{op}}}}}"
                ),
                (row == "a" && op.contains("42")).then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_cleanup_order_and_registration() {
    for (body, bad) in [
        ("defer {w.x.row[0]=42;}w.x.row=a;", true),
        ("defer w.change();w.x.row=a;", true),
        (
            "defer w.change();w.x.row=a;if true{return;}w.x.row=[0];",
            true,
        ),
        ("defer {w.x.row=[0];}defer w.change();w.x.row=a;", true),
        ("defer w.change();defer {w.x.row=[0];}w.x.row=a;", false),
        ("defer w.x.act();w.x=new V(a);", false),
        ("w.x.row=a;defer w.x.act();w.x=new V([0]);", true),
        ("if true{defer w.change();w.x.row=a;}w.x.row=[0];", true),
    ] {
        check_capabilities(
            &format!(
                "class V{{pub row:Array<i64>;pub fn act(&mut self){{self.row[0]=42;}}}}class W{{pub x:V;pub fn change(&mut self){{self.x.row[0]=42;}}}}fn test(a:Array<i64>){{{FIELD_ARGS}{body}}}"
            ),
            bad.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn call_storage_external_and_many_receivers() {
    for row in ["a", "[0]"] {
        let bad = row == "a";
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn test(a:&Array<i64>,v:&mut V){{let mut x=new V({row});let y=false ? x : v;y.row=[0];x.row[0]=42;}}"
            ),
            bad.then_some(ErrorCode::E0301),
        );
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn make()->Array<V>{{let m:Array<V>=[];for i in 0..2{{m.push(new V([0]));}}return m;}}fn test(a:&Array<i64>){{let m=make();m[0].row={row};m[1].row=[2];m[0].row[0]=42;}}"
            ),
            bad.then_some(ErrorCode::E0301),
        );
        for store in ["out.x=x;", "install(&mut out,&mut x);"] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn install(out:&mut W,v:&mut V){{out.x=v;}}fn test(a:&Array<i64>,out:&mut W){{let mut x=new V([0]);let alias=x;{store}alias.row={row};}}"
                ),
                bad.then_some(ErrorCode::E2408),
            );
        }
    }
}

#[test]
fn call_storage_indirect_targets_and_captures() {
    for row in ["a", "[0]"] {
        for call in [
            "let mut f=g;f();",
            "let f=true ? g : g;f();",
            "let fs=[g];let f=fs[0];f();",
            "let fs=[g];fs[0]();",
            "run(&mut g);",
            "outer(&mut g);",
        ] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn run(f:&mut fn()->void){{f();}}fn outer(f:&mut fn()->void){{run(&mut f);}}fn test(a:Array<i64>){{{FIELD_ARGS}let mut g:fn()->void=||{{w.x.row[0]=42;}};w.x.row={row};{call}}}"
                ),
                (row == "a").then_some(ErrorCode::E0301),
            );
        }
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn run(f:&mut fn(&mut W,&mut W)->void,w:&mut W,b:&mut W){{f(&mut w,&mut b);}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};let mut target:fn(&mut W,&mut W)->void=set;run(&mut target,&mut w,&mut b);w.x.row[0]=42;}}"
            ),
            (row == "a").then_some(ErrorCode::E0301),
        );
        for call in [
            "let mut f=set;f(&mut w,&mut b);",
            "let f=true ? set : set;f(&mut w,&mut b);",
            "let fs=[set];let f=fs[0];f(&mut w,&mut b);",
            "let fs=[set];fs[0](&mut w,&mut b);",
            "let mut target:fn(&mut W,&mut W)->void=set;run(&mut target,&mut w,&mut b);",
        ] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn run(f:&mut fn(&mut W,&mut W)->void,w:&mut W,b:&mut W){{f(&mut w,&mut b);}}fn test(a:Array<i64>){{{FIELD_ARGS}{call}b.x.row={row};w.x.row[0]=42;}}"
                ),
                (row == "a").then_some(ErrorCode::E0301),
            );
        }
        check_capabilities(
            &format!(
                "fn test(a:Array<i64>){{let f=||->Result<i64,Array<i64>>{{let m:Result<i64,Array<i64>>=Err({row});let x=m?;return Ok(x);}};f().unwrap_err()[0]=42;}}"
            ),
            (row == "a").then_some(ErrorCode::E0301),
        );
    }
    for call in ["", "f();"] {
        check_capabilities(
            &format!(
                "fn test(a:Array<i64>){{let m:Array<Array<i64>>=[];let f=||{{m.push(a);}};{call}m.push([0]);m[0][0]=42;}}"
            ),
            (!call.is_empty()).then_some(ErrorCode::E0301),
        );
    }
    check_capabilities(
        &format!(
            "{FIELD_PAIR}fn test(a:Array<i64>){{{FIELD_ARGS}w.x.row=a;let f=||{{w.x.row[0]=42;}};w.x.row=[1];f();}}"
        ),
        None,
    );
}

#[test]
fn call_storage_evaluation_order_and_iteration() {
    for row in ["a", "[0]"] {
        let error = (row == "a").then_some(ErrorCode::E0301);
        for body in [
            "m.insert(1,new V(ROW));for e in m{let (k,x)=e;x.row[0]=42;}",
            "m.insert(1,w.x);for e in m{let (k,x)=e;x.row=ROW;}w.x.row[0]=42;",
        ] {
            check_capabilities(&format!("import std::collections::Map;{FIELD_PAIR}fn test(a:Array<i64>){{{FIELD_ARGS}let m=Map<i64,V>::new();{body}}}").replace("ROW",row),error);
        }
        let send = "select{ch.send(value(&mut w,&mut b))=>{}default=>{w.x.row[0]=42;}}";
        for call in [send, "run(&mut w,&mut b,ch);"] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn value(w:&mut W,b:&mut W)->i64{{w.x=b.x;return 1;}}fn run(w:&mut W,b:&mut W,ch:Channel<i64>){{{send}}}fn test(a:Array<i64>){{{FIELD_ARGS}let ch=Channel<i64>::with_capacity(1);ch.send(1);b.x.row={row};{call}}}"
                ),
                error,
            );
        }
        let select = "select{let v=make(&mut w,&mut b).recv()=>{}default=>{w.x.row[0]=42;}}";
        for call in [select, "run(&mut w,&mut b);"] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn make(w:&mut W,b:&mut W)->Channel<i64>{{w.x=b.x;return Channel<i64>::new();}}fn run(w:&mut W,b:&mut W){{{select}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};{call}}}"
                ),
                error,
            );
        }
        for op in ["println", "eprintln"] {
            check_capabilities(
                &format!(
                    r#"class V{{pub row:Array<i64>;}}class W{{pub x:V;pub y:V;pub fn to_string(&mut self)->String{{self.x=self.y;"ok"}}}}fn reset(w:&mut W)->i64{{w.y=new V([0]);return 0;}}fn show(w:&mut W){{{op}(w,reset(&mut w));}}fn test(a:Array<i64>){{let mut w=new W(new V([0]),new V({row}));show(&mut w);w.x.row[0]=42;}}"#
                ),
                error,
            );
        }
        for (op, item) in [("join", "y"), ("join_result", "y.unwrap()")] {
            for action in ["return", "x="] {
                check_capabilities(
                    &format!(
                        "fn cp(a:Array<i64>)->Array<i64>{{{row}}}fn run(a:Array<i64>)->Array<i64>{{let mut x=[0];local {{let t=spawn cp(a);select{{let y=t.{op}()=>{{{action} {item};}}}}}}return x;}}fn test(a:Array<i64>){{run(a)[0]=42;}}"
                    ),
                    error,
                );
            }
        }
    }
    for op in ["w.x.row[0]=42;", "w.x.row.push(42);"] {
        for init in ["w.x=new V([0]);", "w.x.row=[0];"] {
            for (body, bad) in [
                (format!("{op}{init}"), true),
                (format!("{init}{op}"), false),
            ] {
                check_capabilities(
                    &format!(
                        "{FIELD_PAIR}fn change(w:&mut W){{{body}}}fn test(a:Array<i64>){{{FIELD_ARGS}w.x.row=a;change(&mut w);}}"
                    ),
                    bad.then_some(ErrorCode::E0301),
                );
            }
        }
    }
}

#[test]
fn inferred_array_lexical_contexts() {
    for ty in ["Array", "Array<i8>"] {
        check_capabilities(
            &format!(
                "fn test(a:{ty}){{println(a.contains(300));}}fn main(){{let i:i8=1;test([i]);}}"
            ),
            Some(ErrorCode::E0052),
        );
    }
    for ty in ["Array", "Array<i32>"] {
        for arg in ["[i]", "[1,i]"] {
            check_capabilities(
                &format!(
                    "fn test(a:{ty}){{println(a.contains(1));println(a.index_of(1).unwrap());}}fn main(){{let i:i32=1;test({arg});}}"
                ),
                None,
            );
        }
    }
    for ty in ["Array", "Array<i64>"] {
        for body in [
            "let a=[1];for i in 0..a.len(){test([i]);}",
            "let (i,j)=(1,true);test([i]);",
            "let m=Map<i64,i64>::new();m.insert(1,2);for e in m{let (k,v)=e;test([v]);}",
            "let a:Option<i64>=Some(1);match true{true if let Some(i)=a=>{test([i]);},_=>{}};",
            "let ch=Channel<i64>::new();select{let i=ch.recv()=>{test([i]);}default=>{}}",
            "let t=spawn cp();select{let y=t.join()=>{test([y]);}}",
            "let ch=Channel<i64>::new();test([ch.recv()]);",
            "test([id(1)]);",
            "test([payload(Some(1))]);",
            "test([id<i64>(1)]);",
        ] {
            check_capabilities(
                &format!(
                    "import std::collections::Map;fn cp()->i64{{1}}fn id<T>(x:T)->T{{x}}fn payload<T>(x:Option<T>)->T{{x.unwrap()}}fn test(a:{ty}){{println(a.len());}}fn main(){{{body}}}"
                ),
                None,
            );
        }
        check_capabilities(
            &format!(
                "import std::collections::FrozenArray as F;fn relay(x:F<i64>){{test([x[0]]);}}fn test(a:{ty}){{}}"
            ),
            None,
        );
    }
}

#[test]
fn call_storage_cleanup_edges_and_publication() {
    for (row, error) in [("a", Some(ErrorCode::E0301)), ("[0]", None)] {
        for body in [
            "let ch=Channel<i64>::new();defer select{let n=ch.recv()=>{}default=>{w.x.row[0]=42;}};w.x.row=ROW;",
            "let ch=Channel<i64>::new();defer {select{let n=ch.recv()=>{}default=>{w.x.row[0]=42;}}}w.x.row=ROW;",
            "defer match recover(){Some(info)=>{w.x.row[0]=42;},None=>{}}w.x.row=ROW;fail();w.x.row=[0];",
            "defer match recover(){Some(info)=>{w.x.row[0]=42;},None=>{}}w.x.row=ROW;let i=a[8];w.x.row=[0];",
        ] {
            check_capabilities(&format!("{FIELD_PAIR}fn fail(){{panic(\"bad\");}}fn test(a:&Array<i64>){{{FIELD_ARGS}{body}}}").replace("ROW",row),error);
        }
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn test(a:&Array<i64>)->Result<void,String>{{{FIELD_ARGS}defer {{w.x.row[0]=42;}}w.x.row={row};if true{{return Result::Ok();}}w.x.row=[0];return Result::Ok();}}"
            ),
            error,
        );
        for (body, escape) in [
            ("defer {out.x=x;}x.row=ROW;if cond{return;}x.row=[0];", true),
            ("for i in 0..2{if i==1{x.row=ROW;}else{out.x=x;}}", true),
            ("Global::x=x;x.row=ROW;", true),
            ("store(&mut x);x.row=ROW;", true),
            ("insert(&mut m,&mut x);x.row=ROW;", true),
            ("if cond{out.x=x;}else{x.row=ROW;}", false),
            ("if cond{x.row=ROW;}else{out.x=x;}", false),
            ("if cond{out.x=x;}x.row=ROW;", true),
            (
                "for i in 0..2{if cond{out.x=x;break;}else{x.row=ROW;x.row=[0];}}",
                false,
            ),
        ] {
            check_capabilities(&format!("import std::collections::Map;{FIELD_PAIR}class Global{{pub static mut x:V=new V([0]);}}fn store(x:&mut V){{Global::x=x;}}fn insert(m:&mut Map<i64,V>,x:&mut V){{m.insert(0,x);}}fn test(a:&Array<i64>,out:&mut W,m:&mut Map<i64,V>,cond:bool){{let mut x=new V([0]);{body}}}").replace("ROW",row),(escape&&error.is_some()).then_some(ErrorCode::E2408));
        }
    }
}

#[test]
fn call_storage_reaching_destination_sets() {
    for (body, borrowed) in [
        ("w.x=v;w.x.row=[0];w.x.row[0]=42;", false),
        ("w.x=v;let r=w.x;w.x.row=[0];r.row[0]=42;", false),
        ("if cond{w.x=v;}else{w.x=v;}w.x.row=[0];v.row[0]=42;", false),
        ("if cond{w.x=v;}w.x.row=[0];v.row[0]=42;", true),
        ("w.x=v;let r=w.x.row;w.x.row=[0];r[0]=42;", true),
        (
            "w.x=v;for i in 0..2{if i==1{w.x=ext;}}w.x.row=[0];v.row[0]=42;",
            true,
        ),
        (
            "let u=new V([2]);let z=new W(u);z.x=v;z.x.row=[0];v.row[0]=42;",
            false,
        ),
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn test(a:Array<i64>,ext:&mut V,cond:bool){{let w=new W(ext);let v=new V(a);{body}}}"
            ),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn call_storage_callable_values_and_execution_order() {
    let decl = "fn set(w:&mut W,b:&mut W){w.x=b.x;}fn none(w:&mut W,b:&mut W){}fn pick()->fn(&mut W,&mut W)->void{set}fn run(f:&mut fn(&mut W,&mut W)->void,w:&mut W,b:&mut W){f(&mut [w][0],&mut b);}fn array(f:&mut fn(&mut W,&mut W)->void,w:&mut W,b:&mut W){let g=[f];g[0](&mut w,&mut b);}";
    for (row, error) in [("a", Some(ErrorCode::E0301)), ("[0]", None)] {
        for (body, changed) in [
            ("let fs=[none];fs.push(set);fs[1](&mut w,&mut b);", true),
            ("let fs=[none];fs[0]=set;fs[0](&mut w,&mut b);", true),
            (
                "let fs=[none];let x=fs;x[0]=set;let f=fs[0];f(&mut w,&mut b);",
                true,
            ),
            (
                "let fs=[none];let x=[none];x[0]=set;let f=fs[0];f(&mut w,&mut b);",
                false,
            ),
            (
                "let mut h=none;for i in 0..2{h(&mut w,&mut b);h=set;}",
                true,
            ),
            ("let mut h=set;h=none;h(&mut w,&mut b);", false),
            ("let f=pick();f(&mut w,&mut b);", true),
            ("let f=true ? pick() : none;f(&mut w,&mut b);", true),
            (
                "let f:Option<fn(&mut W,&mut W)->void>=Some(set);let g=f.unwrap();g(&mut w,&mut b);",
                true,
            ),
            (
                "let mut target:fn(&mut W,&mut W)->void=set;run(&mut target,&mut w,&mut b);",
                true,
            ),
            (
                "let mut target:fn(&mut W,&mut W)->void=set;array(&mut target,&mut w,&mut b);",
                true,
            ),
            (
                "let mut target:fn(&mut W,&mut W)->void=none;run(&mut target,&mut w,&mut b);",
                false,
            ),
            ("let mut h=none;let f=||{h=set;};h(&mut w,&mut b);", false),
            (
                "let mut h=none;let f=||{h=set;};f();h(&mut w,&mut b);",
                true,
            ),
            (
                "let mut h=none;let mut f=||{h=set;};f();h(&mut w,&mut b);",
                true,
            ),
            (
                "let mut h=set;let mut f=||{h=none;};f();h(&mut w,&mut b);",
                false,
            ),
            ("let fs=[none];fs[0](&mut w,&mut b);fs.push(set);", false),
            ("let mut f=pick;let h=f();h(&mut w,&mut b);", true),
        ] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}{decl}fn test(a:Array<i64>){{{FIELD_ARGS}{body}b.x.row={row};w.x.row[0]=42;}}"
                ),
                if changed { error } else { None },
            );
        }
        for (order, changed) in [
            ("g();f();", true),
            ("f();g();f();", true),
            ("f();g();", false),
        ] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn run(f:&mut fn()->void,g:&mut fn()->void){{{order}}}fn test(a:Array<i64>){{{FIELD_ARGS}let mut f:fn()->void=||{{w.x.row[0]=42;}};let mut g:fn()->void=||{{w.x=b.x;}};b.x.row={row};run(&mut f,&mut g);}}"
                ),
                if changed { error } else { None },
            );
        }
        for (body, changed) in [
            ("let f=||{let g=||{w.x.row[0]=42;};};f();", false),
            ("let f=||{let g=||{w.x.row[0]=42;};g();};f();", true),
            (
                "let g=||{};let f=||{w.x.row[0]=42;};let fs=[g];fs.push(f);fs[1]();",
                true,
            ),
        ] {
            check_capabilities(
                &format!("{FIELD_PAIR}fn test(a:Array<i64>){{{FIELD_ARGS}w.x.row={row};{body}}}"),
                if changed { error } else { None },
            );
        }
    }
}

#[test]
fn call_storage_continuation_grid() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    for writes in [1, 2] {
        let mut unit = None;
        for shape in [
            "explicit", "implicit", "both", "wrapper", "local", "empty", "ternary", "match",
        ] {
            for depth in [0, 3, 4, 6, 7, 9, 10, 16, 64] {
                for count in [1, 2] {
                    let mut src = format!(
                        "{FIELD_PAIR}fn s0(w:&mut W,b:&mut W)->bool{{{}return true;}}",
                        "w.x=b.x;".repeat(writes)
                    );
                    for d in 1..=depth {
                        let prev = d - 1;
                        let call = format!("s{prev}(&mut w,&mut b)");
                        let branch = match shape {
                            "explicit" => {
                                format!("if true{{{call};return true;}}else{{{call};}}return true;")
                            }
                            "implicit" => {
                                format!("if true{{{call};return true;}}{call};return true;")
                            }
                            "both" => format!("if true{{return {call};}}else{{return {call};}}"),
                            "wrapper" => {
                                src.push_str(&format!(
                                    "fn bridge{d}(w:&mut W,b:&mut W)->bool{{return {call};}}"
                                ));
                                format!("if true{{return {call};}}return bridge{d}(&mut w,&mut b);")
                            }
                            "local" => format!(
                                "if true{{return {call};}}else{{let mut u=w;return s{prev}(&mut u,&mut b);}}"
                            ),
                            "empty" => {
                                format!("if true{{if false{{}}return {call};}}return {call};")
                            }
                            "ternary" => format!("return true ? {call} : {call};"),
                            _ => format!("return match true{{true=>{call},false=>{call}}};"),
                        };
                        src.push_str(&format!("fn s{d}(w:&mut W,b:&mut W)->bool{{{branch}}}"));
                    }
                    src.push_str(&format!(
                        "fn test(a:Array<i64>){{{FIELD_ARGS}{}b.x.row=a;w.x.row[0]=42;}}",
                        format!("s{depth}(&mut w,&mut b);").repeat(count)
                    ));
                    REPLAY_NODES.set(0);
                    REPLAY_WRITES.set(0);
                    check_capabilities(&src, Some(ErrorCode::E0301));
                    let n = REPLAY_NODES.get();
                    println!(
                        "continuation {shape} {depth} {writes} {count} {n} {}",
                        REPLAY_WRITES.get()
                    );
                    assert_eq!(REPLAY_WRITES.get(), writes * count);
                    assert_eq!(n, *unit.get_or_insert(n) * count, "{shape} at {depth}");
                }
            }
        }
    }
}

#[test]
fn call_storage_unresolved_callable_retains_clean_arguments() {
    for (body, error) in [
        ("b.x.row=a;", Some(ErrorCode::E2408)),
        ("b.x.row=a;w.x.row[0]=42;", Some(ErrorCode::E0301)),
        ("b.x.row=[0];w.x.row[0]=42;", None),
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn test(a:Array<i64>,f:&mut fn(&mut W,&mut W)->void){{{FIELD_ARGS}f(&mut w,&mut b);{body}}}"
            ),
            error,
        );
    }
}

#[test]
fn call_storage_callable_candidate_scaling() {
    for n in [1, 4, 16, 64] {
        for (choices, calls) in [(n, 1), (1, n)] {
            let mut code = FIELD_PAIR.to_owned();
            for i in 0..choices {
                code.push_str(&format!("fn set{i}(w:&mut W,b:&mut W){{w.x=b.x;}}"));
            }
            let items = (0..choices)
                .map(|i| format!("set{i}"))
                .collect::<Vec<_>>()
                .join(",");
            code.push_str(&format!(
                "fn test(a:Array<i64>){{{FIELD_ARGS}let fs=[{items}];{}b.x.row=a;w.x.row[0]=42;}}",
                "fs[0](&mut w,&mut b);".repeat(calls)
            ));
            replay::REPLAY_WRITES.set(0);
            replay::REPLAY_NODES.set(0);
            check_capabilities(&code, Some(ErrorCode::E0301));
            let writes = replay::REPLAY_WRITES.get();
            assert_eq!(writes, choices * calls);
            println!(
                "dispatch choices={choices} calls={calls} writes={writes} nodes={}",
                replay::REPLAY_NODES.get()
            );
        }
    }
}

#[test]
fn call_storage_projected_callback_timing() {
    for (op, changed) in [
        ("fs.push(f);fs[1](&mut w,&mut b);", true),
        ("fs[0](&mut w,&mut b);fs.push(f);", false),
        ("fs[0]=f;fs[0](&mut w,&mut b);", true),
        ("let other=fs;other.push(f);fs[1](&mut w,&mut b);", true),
        ("let g=||{f(&mut w,&mut b);};g();", true),
        ("let g=||{f(&mut w,&mut b);};", false),
    ] {
        for (row, borrowed) in [("a", true), ("[0]", false)] {
            let src = format!(
                "{FIELD_PAIR}fn none(w:&mut W,b:&mut W){{}}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn run(w:&mut W,b:&mut W,f:&mut fn(&mut W,&mut W)->void){{let mut w=w;let mut b=b;let fs=[none];{op}}}fn test(a:Array<i64>){{{FIELD_ARGS}let mut setter:fn(&mut W,&mut W)->void=set;run(&mut w,&mut b,&mut setter);b.x.row={row};w.x.row[0]=42;}}"
            );
            check_capabilities(&src, (changed && borrowed).then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_unwind_continuations_keep_their_versions() {
    for (body, error) in [
        ("if c{defer {println(0);}x.row=a;return;}x.row[0]=42;", None),
        (
            "if c{defer {println(0);}if d{x.row=a;return;}}x.row[0]=42;",
            None,
        ),
        (
            "if c{defer {println(0);}if d{out.x=x;return;}}x.row=a;",
            None,
        ),
        (
            "if c{defer {println(0);}if d{x.row=a;}}x.row[0]=42;",
            Some(ErrorCode::E0301),
        ),
        (
            "if c{defer {out.x=x;}if d{x.row=a;return;}}x.row=[0];",
            Some(ErrorCode::E2408),
        ),
        (
            "if c{defer {x.row[0]=42;}if d{x.row=a;return;}}x.row=[0];",
            Some(ErrorCode::E0301),
        ),
        (
            "for i in 0..2{defer {println(0);}if d{x.row=a;return;}x.row=[0];}x.row[0]=42;",
            None,
        ),
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn test(a:&Array<i64>,out:&mut W,c:bool,d:bool){{let x=new V([0]);{body}}}"
            ),
            error,
        );
    }
}

#[test]
fn call_storage_saved_static_elements_keep_their_value() {
    for (body, error) in [
        ("G::x[0]=m[0];m[0]=a;", None),
        ("let row=m[0];m[0]=a;G::x[0]=row;", None),
        ("m[0]=a;G::x[0]=m[0];", Some(ErrorCode::E0301)),
        ("G::x=m;m[0]=a;", Some(ErrorCode::E0301)),
    ] {
        check_capabilities(
            &format!(
                "class G{{pub static mut x:Array<Array<i64>>=[[0]];}}fn test(a:Array<i64>){{let m=[[0]];{body}G::x[0][0]=42;}}"
            ),
            error,
        );
    }
}

#[test]
fn call_storage_generic_indirect_checks_concrete_elements() {
    // The private generic `apply` has a closed callback set, like its
    // monomorphic twin: the writer is reported at the lambda and at the
    // invocation inside `apply` and its caller, whose Array inputs are read-only.
    for (body, errors_expected) in [
        ("println(x.n);", vec![]),
        ("x.n=42;", vec![ErrorCode::E0301; 3]),
    ] {
        for signature in [
            "<T>(xs:Array<T>,f:fn(T)->void)",
            "(xs:Array<V>,f:fn(V)->void)",
        ] {
            let source = format!(
                "class V{{pub n:i64;}}fn apply{signature}{{for x in xs{{f(x);}}}}fn test(a:Array<V>){{apply(a,|x|{{{body}}});}}"
            );
            let ds = errors(&source);
            assert_eq!(
                ds.iter().map(|d| d.code).collect::<Vec<_>>(),
                errors_expected,
                "{source}: {ds:?}"
            );
        }
    }
}

#[test]
fn call_storage_branch_conditions_preserve_shared_continuations() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    let mut unit = None;
    for condition in ["true", "1==1", "flag"] {
        for depth in [0, 3, 6, 9, 16, 64] {
            for (alias, alternative) in [(false, ""), (false, "else"), (true, "else")] {
                for calls in [1, 2] {
                    let mut src = format!(
                        "{FIELD_PAIR}fn s0(w:&mut W,b:&mut W,flag:bool)->bool{{w.x=b.x;return true;}}"
                    );
                    for i in 1..=depth {
                        let prev = i - 1;
                        let op = format!("s{prev}(&mut w,&mut b,flag)");
                        let other = if alias {
                            src.push_str(&format!(
                                "fn forward{i}(w:&mut W,b:&mut W,flag:bool)->bool{{return {op};}}"
                            ));
                            format!("forward{i}(&mut w,&mut b,flag)")
                        } else {
                            op.clone()
                        };
                        let tail = if alternative.is_empty() {
                            format!("return {other};")
                        } else {
                            format!("else{{return {other};}}")
                        };
                        src.push_str(&format!("fn s{i}(w:&mut W,b:&mut W,flag:bool)->bool{{if {condition}{{return {op};}}{tail}}}"));
                    }
                    src.push_str(&format!(
                        "fn test(a:Array<i64>,flag:bool){{{FIELD_ARGS}{}b.x.row=a;w.x.row[0]=42;}}",
                        format!("s{depth}(&mut w,&mut b,flag);").repeat(calls)
                    ));
                    REPLAY_WRITES.set(0);
                    REPLAY_NODES.set(0);
                    check_capabilities(&src, Some(ErrorCode::E0301));
                    println!(
                        "branch {condition} depth={depth} alias={alias} else={} calls={calls} writes={} nodes={}",
                        !alternative.is_empty(),
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get()
                    );
                    assert_eq!(REPLAY_WRITES.get(), calls);
                    assert_eq!(
                        REPLAY_NODES.get(),
                        *unit.get_or_insert(REPLAY_NODES.get()) * calls
                    );
                }
            }
        }
    }
    for body in [
        "if set(&mut w,&mut b){return same(&mut w,&mut b);}else{return same(&mut w,&mut b);}",
        "if flag{set(&mut w,&mut b);return same(&mut w,&mut b);}return same(&mut w,&mut b);",
        "if flag{return same(&mut w,&mut b);}same(&mut w,&mut b);return set(&mut w,&mut b);",
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn same(w:&mut W,b:&mut W)->bool{{true}}fn set(w:&mut W,b:&mut W)->bool{{w.x=b.x;true}}fn run(w:&mut W,b:&mut W,flag:bool)->bool{{{body}}}fn test(a:Array<i64>){{{FIELD_ARGS}run(&mut w,&mut b,true);b.x.row=a;w.x.row[0]=42;}}"
            ),
            Some(ErrorCode::E0301),
        );
    }
}

#[test]
fn call_storage_nested_callable_bindings_and_sort() {
    for (row, code) in [("a", Some(ErrorCode::E0301)), ("[0]", None)] {
        for call in [
            "g();",
            "let mut h=g;h();",
            "run(&mut g);",
            "let fs=[g];fs[0]();",
        ] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn run(f:&mut fn()->void){{f();}}fn test(a:Array<i64>){{{FIELD_ARGS}let make=|x:&mut W|{{let mut g=||{{x.x.row[0]=42;}};{call}}};w.x.row={row};make(&mut w);}}"
                ),
                code,
            );
        }
        for receiver in ["w", "b"] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn test(a:Array<i64>){{{FIELD_ARGS}let make=|x:&mut W|{{let mut g=||{{x.x.row[0]=42;}};return g;}};let f=make(&mut w);let h=make(&mut b);{receiver}.x.row={row};f();}}"
                ),
                if receiver == "w" { code } else { None },
            );
        }
        for cmp in ["f", "[f][0]", "true ? f : f"] {
            for binding in ["let", "let mut"] {
                check_capabilities(
                    &format!(
                        "{FIELD_PAIR}fn test(a:Array<i64>){{{FIELD_ARGS}{binding} f=|l:i64,r:i64|{{w.x.row[0]=42;return false;}};w.x.row={row};let m=[1,2];let mut selected={cmp};m.sort_by(&mut selected);}}"
                    ),
                    code,
                );
            }
        }
        for (helper, call) in [
            (
                "",
                "let mut f=|l:i64,r:i64|{w.x=b.x;return false;};m.sort_by(&mut f);",
            ),
            (
                "fn run(w:&mut W,b:&mut W){let m=[0,1];let mut cmp=|x:i64,y:i64|{w.x=b.x;if true{return false;}w.x=new V([0]);return false;};m.sort_by(&mut cmp);}",
                "run(&mut w,&mut b);",
            ),
            (
                "fn run(m:&mut Array<i64>,f:&mut fn(i64,i64)->bool){let y=m.slice(0,2);y.sort_by(&mut f);}",
                "let mut f=|x:i64,y:i64|{w.x=b.x;return false;};run(&mut m,&mut f);",
            ),
            (
                "fn run(w:&mut W,b:&mut W){let t:Option<V>=Some(b.x);match true{true if let Some(x)=t=>{w.x=x;},_=>{}};}",
                "run(&mut w,&mut b);",
            ),
        ] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}{helper}fn test(a:Array<i64>){{{FIELD_ARGS}let mut m=[0,1];{call}b.x.row={row};w.x.row[0]=42;}}"
                ),
                code,
            );
        }
    }
}

#[test]
fn call_storage_loop_allocations_survive_lazy_dispatch() {
    for (row, code) in [("a", Some(ErrorCode::E0301)), ("[0]", None)] {
        for binding in ["let", "let mut"] {
            for builder in [
                "build",
                "||new V([0])",
                "||{let mut g:fn()->V=build;apply(&mut g)}",
            ] {
                let make = format!(
                    "{binding} f={builder};let m:Array<V>=[];for i in 0..2{{m.push(f());}}"
                );
                for helper in [false, true] {
                    let (prefix, body) = if helper {
                        (
                            format!("fn make()->Array<V>{{{make}return m;}}"),
                            "let m=make();".into(),
                        )
                    } else {
                        (String::new(), make.clone())
                    };
                    check_capabilities(
                        &format!(
                            "{FIELD_PAIR}fn build()->V{{new V([0])}}fn apply(f:&mut fn()->V)->V{{f()}}{prefix}fn test(a:Array<i64>){{{body}m[0].row={row};m[1].row=[2];m[0].row[0]=42;}}"
                        ),
                        code,
                    );
                }
            }
        }
    }
}

#[test]
fn call_storage_unwind_after_partial_effects() {
    for (row, code) in [("a", Some(ErrorCode::E0301)), ("[0]", None)] {
        for op in [
            "let bad=new Bad();",
            "let opt:Option<i64>=None;let i=opt.unwrap();",
            "let y=[0];y[5]=1;",
            "let y=[0];let i=y[5];",
            "let z=0;let i=1/z;",
            "let mut f=fail;f();",
        ] {
            for kind in ["direct", "helper", "lambda", "deferred"] {
                let partial = format!("w.x=b.x;{op}w.x=new V([0]);");
                let (helper, body) = match kind {
                    "helper" => (
                        format!("fn run(w:&mut W,b:&mut W){{{partial}}}"),
                        "run(&mut w,&mut b);".to_owned(),
                    ),
                    "lambda" => (String::new(), format!("let mut g=||{{{partial}}};g();")),
                    "deferred" => (String::new(), format!("defer {{{partial}}}")),
                    _ => (String::new(), partial),
                };
                check_capabilities(
                    &format!(
                        r#"{FIELD_PAIR}fn fail(){{panic("stop");}}class Bad{{pub init(self){{panic("stop");}}}}{helper}fn test(a:Array<i64>){{{FIELD_ARGS}defer match recover(){{Some(info)=>{{w.x.row[0]=42;}},None=>{{}}}}b.x.row={row};{body}}}"#
                    ),
                    code,
                );
            }
        }
    }
}

#[test]
fn call_storage_callable_values_follow_the_selected_version() {
    for (body, aliases) in [
        ("let mut f=set;f=none;let h=f;h(&mut w,&mut b);", false),
        ("let mut f=none;let h=f;f=set;h(&mut w,&mut b);", false),
        ("let mut f=none;f=set;let h=f;h(&mut w,&mut b);", true),
        (
            "let mut f=|p:&mut W|{let g=||{p.x=b.x;};return g;};let h=f(&mut w);h();",
            true,
        ),
        (
            "let mut f=|p:&mut W|{let g=||{p.x=b.x;};};f(&mut w);",
            false,
        ),
        (
            "let mut f:fn(i64,i64)->bool=|i:i64,j:i64|{w.x=b.x;return false;};let m=[0,1];f=|i:i64,j:i64|false;m.sort_by(&mut f);",
            false,
        ),
        (
            "let mut f:fn(i64,i64)->bool=|i:i64,j:i64|{w.x=b.x;return false;};let m=[0,1];let mut selected:fn(i64,i64)->bool=[f][0];m.sort_by(&mut selected);",
            true,
        ),
        (
            "let f=|p:&mut W|{let m=[0,1];let mut h:fn(i64,i64)->bool=|i:i64,j:i64|{p.x=b.x;return true;};m.sort_by(&mut h);};f(&mut w);",
            true,
        ),
    ] {
        for row in ["a", "[0]"] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn none(w:&mut W,b:&mut W){{}}fn run(w:&mut W,b:&mut W){{{body}}}fn test(a:Array<i64>){{{FIELD_ARGS}run(&mut w,&mut b);b.x.row={row};w.x.row[0]=42;}}"
                ),
                (aliases && row == "a").then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_callable_entry_and_retained_capture() {
    for (visibility, actuals, open) in [
        ("", "let mut fresh:fn()->V=make;test(&a,&mut fresh);", false),
        (
            "",
            "let mut fresh:fn()->V=||new V([0]);test(&a,&mut fresh);",
            false,
        ),
        (
            "",
            "let mut fresh:fn()->V=make;test(&a,&mut fresh);let mut shared:fn()->V=get;test(&a,&mut shared);",
            true,
        ),
        (
            "",
            "let mut shared:fn()->V=get;test(&a,&mut shared);let mut fresh:fn()->V=make;test(&a,&mut fresh);",
            true,
        ),
        ("", "let mut shared:fn()->V=get;test(&a,&mut shared);", true),
        (
            "",
            "let h=test;let mut fresh:fn()->V=make;test(&a,&mut fresh);",
            true,
        ),
        ("", "", true),
        (
            "pub ",
            "let mut fresh:fn()->V=make;test(&a,&mut fresh);",
            true,
        ),
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}class G{{pub static mut x:V=new V([0]);}}fn get()->V{{G::x}}fn make()->V{{new V([0])}}{visibility}fn test(a:&Array<i64>,f:&mut fn()->V){{let v=f();v.row=a;}}fn main(){{let a=[1];{actuals}}}"
            ),
            open.then_some(ErrorCode::E2408),
        );
    }
    for (op, code) in [
        ("println(v.row);", None),
        ("v.row[0]=42;", Some(ErrorCode::E0301)),
    ] {
        let source = format!(
            "{FIELD_PAIR}fn action(v:V){{{op}}}fn run(a:Array<V>,f:fn(V)->void){{f(a[0]);}}fn main(){{let m=[new V([0])];run(m,action);}}"
        );
        let diagnostics = errors(&source);
        // Both the invalid declaration and its readonly caller retain a witness.
        let expected = if code.is_some() {
            vec![ErrorCode::E0301; 2]
        } else {
            vec![]
        };
        assert_eq!(
            diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
            expected,
            "{source}: {diagnostics:?}"
        );
    }
    for (op, code) in [
        ("println(w.x.row[0]);", None),
        ("w.x.row[0]=42;", Some(ErrorCode::E0301)),
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn make(w:W)->fn()->void{{||{{{op}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}let g=|p:W|{{let h=make(p);h();}};w.x.row=a;g(w);}}"
            ),
            code,
        );
    }
}

#[test]
fn call_storage_recovered_frames_rejoin_after_cleanup() {
    for (op, err) in [
        (r#"panic("stop");"#, true),
        ("let n=divide(0);", true),
        ("", false),
    ] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn divide(i:i64)->i64{{1/i}}fn run(w:&mut W,b:&mut W){{defer match recover(){{Some(info)=>{{}},None=>{{}}}}w.x=b.x;{op}w.x.row=[0];}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row=a;run(&mut w,&mut b);w.x.row[0]=42;}}"
            ),
            err.then_some(ErrorCode::E0301),
        );
    }
    for reset in ["reset(&mut w);", "relay(&mut w);"] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn reset(w:&mut W){{w.x.row=[0];}}fn relay(w:&mut W){{reset(&mut w);}}fn test(a:Array<i64>){{{FIELD_ARGS}defer {{w.x.row[0]=42;}}w.x.row=a;{reset}}}"
            ),
            None,
        );
    }
}

#[test]
fn call_storage_shadowed_recover_does_not_rejoin() {
    // Only the builtin recovers. A declared function, formal or local named
    // `recover` leaves the panicking frame unwinding past the caller's write.
    const RECOVER: &str = "defer match recover(){Some(info)=>{},None=>{}}";
    let deferred = |prefix: &str, formal: &str, local: &str, defer: &str, op: &str| {
        format!(
            "{FIELD_PAIR}{prefix}fn run(w:&mut W,b:&mut W{formal}){{{local}{defer}w.x=b.x;{op}w.x.row=[0];}}"
        )
    };
    let run = |prefix: &str, formal: &str, local: &str, op: &str| {
        deferred(prefix, formal, local, RECOVER, op)
    };
    let none = "let o:Option<i64>=None;return o;";
    let call = |args: &str| {
        format!(
            "fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row=a;run(&mut w,&mut b{args});w.x.row[0]=42;}}"
        )
    };
    for (op, panics) in [(r#"panic("stop");"#, true), ("", false)] {
        // The builtin control: a recovered frame rejoins with the alias.
        check_capabilities(
            &(run("", "", "", op) + &call("")),
            panics.then_some(ErrorCode::E0301),
        );
        for (prefix, formal, local, args) in [
            (
                format!("fn recover()->Option<i64>{{{none}}}"),
                "",
                String::new(),
                "",
            ),
            (
                String::new(),
                ",recover:fn()->Option<i64>",
                String::new(),
                ",||->Option<i64>{let o:Option<i64>=None;return o;}",
            ),
            (
                String::new(),
                "",
                format!("let recover=||->Option<i64>{{{none}}};"),
                "",
            ),
        ] {
            check_capabilities(&(run(&prefix, formal, &local, op) + &call(args)), None);
        }
        // A `recover()` in a nested defer makes every enclosing defer of the
        // same frame a recovery point, as lowering does; one in a lambda
        // body runs only when the lambda is called.
        for (defer, recovers) in [
            (format!("defer{{{RECOVER}}}"), true),
            (format!("defer{{defer{{{RECOVER}}}}}"), true),
            (format!("defer{{println(1);{RECOVER}println(2);}}"), true),
            ("defer{let f=||{let r=recover();};}".to_owned(), false),
            (
                "defer{let f=||{defer{let r=recover();}};}".to_owned(),
                false,
            ),
        ] {
            check_capabilities(
                &(deferred("", "", "", &defer, op) + &call("")),
                (panics && recovers).then_some(ErrorCode::E0301),
            );
            // A shadowing declaration reaches nested defers too.
            check_capabilities(
                &(deferred(
                    &format!("fn recover()->Option<i64>{{{none}}}"),
                    "",
                    "",
                    &defer,
                    op,
                ) + &call("")),
                None,
            );
        }
    }
}

#[test]
fn inferred_array_operand_context_matches_explicit_signature() {
    for (ty, body) in [
        ("bool", "if x[0]&&true{println(1);}"),
        ("String", r#"let v=x[0]=="hi";"#),
        ("String", r#"println(x.join(","));"#),
        ("i32", "let v:i32=1;let y=v+x[0];"),
        ("i64", "let z=[0];println(z[x[0]]);"),
        ("i64", "println(pick(x,[1]));"),
    ] {
        for param in ["Array".to_owned(), format!("Array<{ty}>")] {
            check_capabilities(
                &format!(
                    "fn pick<T>(a:T,b:T)->bool{{true}}fn test(x:{param}){{{body}}}fn main(){{test([]);}}"
                ),
                None,
            );
        }
    }
}

#[test]
fn call_storage_nested_comparator_loads_in_its_own_frame() {
    for (receiver, writes) in [("w", true), ("b", false)] {
        for (effect, mutates) in [("i.x.row[0]=42;", true), ("let n=i.x.row[0];", false)] {
            for binding in ["let", "let mut"] {
                let src = format!(
                    "{FIELD_PAIR}fn run(w:&mut W,b:&mut W){{let f=|p:&mut W|{{let m=[p,p];{binding} h:fn(W,W)->bool=|i:W,j:W|{{{effect}return false;}};let mut selected:fn(W,W)->bool=h;m.sort_by(&mut selected);}};f(&mut {receiver});}}fn test(a:Array<i64>){{{FIELD_ARGS}w.x.row=a;run(&mut w,&mut b);}}"
                );
                let ds = errors(&src);
                let count = if mutates { 2 + usize::from(writes) } else { 0 };
                assert_eq!(
                    ds.iter().map(|d| d.code).collect::<Vec<_>>(),
                    vec![ErrorCode::E0301; count],
                    "{src}: {ds:?}"
                );
            }
        }
    }
    for (target, code) in [("none", None), ("set", Some(ErrorCode::E0301))] {
        check_capabilities(
            &format!(
                "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn none(w:&mut W,b:&mut W){{}}fn test(a:Array<i64>,f:&mut fn(&mut W,&mut W)->void){{{FIELD_ARGS}f(&mut w,&mut b);b.x.row=a;w.x.row[0]=42;}}fn main(){{let mut f:fn(&mut W,&mut W)->void={target};test([1],&mut f);}}"
            ),
            code,
        );
    }
}

#[test]
fn call_storage_projection_replay_is_linear() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for (condition, prefix, left, right) in [
        ("v.row[0]==1", "", "v", "v"),
        ("v.row[0]==1", "", "w.x", "w.x"),
        ("true", "let alias=w;", "alias.x", "w.x"),
        ("1==1", "let alias=w.x;", "alias", "w.x"),
        ("flag", "let alias=o;", "alias.w.x", "o.w.x"),
        ("flag", "let alias=o.w;", "alias.x", "o.w.x"),
    ] {
        for depth in [3, 6, 9, 32, 64] {
            for calls in [1, 2] {
                let mut src = format!(
                    "{FIELD_PAIR}class O{{pub w:W;}}fn s0(w:&mut W,b:&mut W,v:V,o:O,flag:bool)->bool{{w.x=b.x;return v.row[0]==1;}}"
                );
                for i in 1..=depth {
                    let prev = i - 1;
                    src.push_str(&format!("fn s{i}(w:&mut W,b:&mut W,v:V,o:O,flag:bool)->bool{{{prefix}if {condition}{{return s{prev}(&mut w,&mut b,{left},o,flag);}}else{{return s{prev}(&mut w,&mut b,{right},o,flag);}}}}"));
                }
                let body = format!("s{depth}(&mut w,&mut b,b.x,o,flag);").repeat(calls);
                src.push_str(&format!("fn test(a:Array<i64>,flag:bool){{{FIELD_ARGS}let o=new O(w);{body}b.x.row=a;w.x.row[0]=42;}}"));
                INSTALLATION_VISITS.set(0);
                ACCESS_PEAK.set(0);
                REPLAY_WRITES.set(0);
                REPLAY_NODES.set(0);
                check_capabilities(&src, Some(ErrorCode::E0301));
                let (writes, nodes) = (REPLAY_WRITES.get(), REPLAY_NODES.get());
                let visits = INSTALLATION_VISITS.get();
                let peak = ACCESS_PEAK.get();
                println!(
                    "projection {condition} {left} {right} {depth} {calls} {writes} {nodes} {visits} {peak}"
                );
                assert!(visits > 0 && visits <= 8 * (depth + calls));
                assert!(peak > 0 && peak <= 200 * (depth + 1) * calls);
                assert_eq!(writes, calls, "{condition} {left} {right} at {depth}");
                assert!(nodes <= 32 * (depth + 1) * calls);
            }
        }
    }
}

#[test]
fn call_storage_projection_versions_keep_effects() {
    for (body, origin) in [
        (
            "if flag{return edit(&mut w.x);}return edit(&mut b.x);",
            "b.x",
        ),
        (
            "if flag{return edit(&mut b.x);}return edit(&mut w.x);",
            "b.x",
        ),
        (
            "let mut old=w.x;w.x=b.x;if flag{return edit(&mut old);}return edit(&mut w.x);",
            "b.x",
        ),
        (
            "let mut old=w.x;w.x=b.x;if flag{return edit(&mut old);}return edit(&mut w.x);",
            "w.x",
        ),
        (
            "if flag{w.x=b.x;return edit(&mut w.x);}return edit(&mut w.x);",
            "b.x",
        ),
        (
            "let change=||{w.x=b.x;};if flag{change();return edit(&mut w.x);}return edit(&mut w.x);",
            "b.x",
        ),
        (
            "if flag{return edit(&mut w.x);}edit(&mut w.x);return edit(&mut b.x);",
            "b.x",
        ),
        (
            "if flag{defer {b.x.row[0]=42;}return edit(&mut w.x);}return edit(&mut w.x);",
            "b.x",
        ),
    ] {
        for (row, code) in [("a", Some(ErrorCode::E0301)), ("[1]", None)] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn edit(v:&mut V)->bool{{v.row[0]=42;true}}fn act(w:&mut W,b:&mut W,flag:bool)->bool{{{body}}}fn test(a:Array<i64>,flag:bool){{{FIELD_ARGS}{origin}.row={row};act(&mut w,&mut b,flag);}}"
                ),
                code,
            );
        }
    }
}

#[test]
fn call_storage_local_map_installations_preserve_borrowed_values() {
    for source in ["a[0]", "new V(a[0].row)", "new V([a[0].row[0]])"] {
        for install in [
            "m.insert(1,x);",
            "put(&mut m,&mut x);",
            "let f=put;f(&mut m,&mut x);",
            "relay(&mut m,&mut x);",
        ] {
            for op in [
                "println(m.get(1).unwrap().row);",
                "m.get(1).unwrap().row[0]=42;",
            ] {
                let borrow = source == "a[0]" && install != "m.insert(1,x);";
                let write = source != "new V([a[0].row[0]])" && op.contains("42");
                let source = format!(
                    "import std::collections::Map;class V{{pub row:Array<i64>;}}fn put(m:&mut Map<i64,V>,x:&mut V){{m.insert(1,x);}}fn relay(m:&mut Map<i64,V>,x:&mut V){{put(&mut m,&mut x);}}fn test(a:Array<V>){{let mut m=Map<i64,V>::new();let mut x={source};{install}{op}}}"
                );
                let diagnostics = errors(&source);
                // A helper's mutable object parameter cannot receive a
                // read-only outer object. Fresh wrappers still preserve the
                // borrowed row, and direct local insertion remains legal.
                assert_eq!(
                    diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
                    vec![ErrorCode::E0301; usize::from(borrow) + usize::from(write)],
                    "{source}: {diagnostics:?}"
                );
            }
        }
    }
}

#[test]
fn lock_binding_writes_follow_protected_storage() {
    for (family, mode, read) in [("Mutex", "", ""), ("RwLock", "write ", "read ")] {
        let ty = format!("{family}<Array<i64>>");
        let head = format!("class V{{pub row:Array<i64>;}}class W{{pub l:{ty};}}");
        for target in ["l", "w.l", "alias"] {
            for (source, code) in [("a", Some(ErrorCode::E2408)), ("[a[0]]", None)] {
                check_capabilities(
                    &format!(
                        "{head}fn test(a:Array<i64>,l:&mut {ty},w:&mut W){{let alias=l;lock {mode}{target} as mut x{{x={source};}}}}"
                    ),
                    code,
                );
            }
        }
        let save = format!("lock {mode}l as mut x{{x=a;}}");
        let change = format!("lock {mode}other as x{{x[0]=42;}}");
        let get = format!("lock {read}other as x{{println(x);}}");
        let init = format!("let mut l={family}::new([0]);let mut other=l;");
        let helpers = format!(
            "fn set(l:&mut {ty},v:&mut V){{lock {mode}l as mut x{{x=v.row;}}}}fn edit(l:&mut {ty}){{lock {mode}l as x{{x[0]=42;}}}}"
        );
        for (body, writes) in [
            (format!("{save}{change}"), true),
            (format!("{save}{get}"), false),
            (
                format!("lock {mode}l as mut x{{x=a;let alias=x;alias[0]=42;}}"),
                true,
            ),
            (
                format!("lock {mode}l as mut x{{let alias=x;x=a;alias[0]=42;}}"),
                false,
            ),
            (
                format!("{save}lock {mode}other as mut x{{x=[0];x[0]=42;}}"),
                false,
            ),
            (
                format!("lock {mode}l as mut x{{if true{{let mut x=[0];x=a;}}}}{change}"),
                false,
            ),
            (
                format!("let q=Mutex::new(1);lock q as l, {mode}l as mut x{{x=a;}}{change}"),
                true,
            ),
            (
                format!("let q={family}::new([1]);lock {mode}q as mut x{{x=a;}}{change}"),
                false,
            ),
            (
                format!("let w=new W(l);lock {mode}w.l as mut x{{x=a;}}{change}"),
                true,
            ),
            (
                format!("let mut v=new V(a);set(&mut l,&mut v);{change}"),
                true,
            ),
            (
                format!("let mut v=new V([a[0]]);set(&mut l,&mut v);{change}"),
                false,
            ),
            (
                format!("let mut v=new V(a);set(&mut l,&mut v);{get}"),
                false,
            ),
            (format!("{save}edit(&mut other);"), true),
            ("edit(&mut other);".into(), false),
        ] {
            let transfers = (body.contains("x=a;") && !body.contains("let mut x=[0];"))
                || body.contains("new V(a)");
            let source = format!("{head}{helpers}fn test(a:Array<i64>){{{init}{body}}}");
            let diagnostics = errors(&source);
            let expected: Vec<_> = transfers
                .then_some(ErrorCode::E2408)
                .into_iter()
                .chain(writes.then_some(ErrorCode::E0301))
                .collect();
            assert_eq!(
                diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
                expected,
                "{source}: {diagnostics:?}"
            );
        }
    }
}

#[test]
fn lock_binding_resolution_scales_with_members() {
    use crate::parser::iter::{AstEvent, AstWalk};
    for n in [2, 8, 32, 128] {
        let mut src = "import std::collections::Array;fn test(a:Array<i64>){".to_string();
        let mut names = vec![];
        for i in 0..n {
            src.push_str(&format!("let l{i}=Mutex::new([0]);"));
            names.push(format!("l{i} as mut x{i}"));
        }
        src.push_str(&format!("lock {}{{", names.join(",")));
        for i in 0..n {
            src.push_str(&format!("x{i}=[a[0]];println(x{i}[0]);"));
        }
        src.push_str("}}");
        let (program, diagnostics) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(diagnostics.is_empty());
        let Item::Function(f) = &program.items[0] else {
            panic!()
        };
        let bindings = AstWalk::new(AstEvent::Block(&f.body))
            .filter(|e| matches!(e, AstEvent::LockBinding(_)))
            .count();
        assert_eq!(bindings, n);
        ACCESS_PEAK.set(0);
        let errors = check_imports(&src);
        assert!(errors.is_empty(), "{errors:?}");
        let peak = ACCESS_PEAK.get();
        println!("lock bindings {bindings} pruned graph {peak}");
        // Independent lock payloads have no declaration-side obligations.
        assert_eq!(peak, 1);
        // Keep a separately measured workload whose borrowed input really is
        // written, so the graph must retain all member operations.
        let mut borrowed = src.clone();
        for i in 0..n {
            borrowed = borrowed.replace(&format!("x{i}=[a[0]];"), &format!("a[0]=x{i}[0];"));
        }
        ACCESS_PEAK.set(0);
        let found = check_imports(&borrowed);
        assert_eq!(
            found.iter().filter(|d| d.code == ErrorCode::E0301).count(),
            n
        );
        let peak = ACCESS_PEAK.get();
        println!("lock bindings {bindings} borrowed graph {peak}");
        assert!((n..=64 * n).contains(&peak));
    }
}

#[test]
fn call_storage_guarded_and_indexed_suffixes() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for (guard, condition, arg) in [
        ("if v.row[0]==9{return false;}", "v.row[0]==1", "w.x"),
        ("", "v.row[0]==1 && w.x.row[0]==2", "w.x"),
        ("", "v.row[0]==1", "w.vs[0]"),
    ] {
        for depth in [3, 6, 9, 32] {
            for calls in [1, 2] {
                let mut src = String::from(
                    "class V{pub row:Array<i64>;}class W{pub x:V;pub vs:Array<V>;}fn s0(w:&mut W,b:&mut W,v:V)->bool{w.x=b.x;return v.row[0]==1;}",
                );
                for i in 1..=depth {
                    let prev = i - 1;
                    src.push_str(&format!("fn s{i}(w:&mut W,b:&mut W,v:V)->bool{{{guard}if {condition}{{return s{prev}(&mut w,&mut b,{arg});}}else{{return s{prev}(&mut w,&mut b,{arg});}}}}"));
                }
                let body = format!("s{depth}(&mut w,&mut b,b.x);").repeat(calls);
                src.push_str(&format!("fn test(a:Array<i64>){{let mut w=new W(new V([0]),[new V([0])]);let mut b=new W(new V([0]),[new V([0])]);{body}b.x.row=a;w.x.row[0]=42;}}"));
                REPLAY_WRITES.set(0);
                REPLAY_NODES.set(0);
                INSTALLATION_VISITS.set(0);
                check_capabilities(&src, Some(ErrorCode::E0301));
                assert_eq!(
                    REPLAY_WRITES.get(),
                    calls,
                    "{guard} {condition} {arg} {depth}"
                );
                let nodes = REPLAY_NODES.get();
                let visits = INSTALLATION_VISITS.get();
                println!("suffix {condition} {arg} {depth} {calls} {nodes} {visits}");
                assert!(nodes <= 48 * (depth + 1) * calls);
                assert!(visits <= 8 * (depth + calls));
            }
        }
    }
}

#[test]
fn call_storage_distinct_subscripts_and_guard_exits() {
    use super::replay::REPLAY_WRITES;
    for (right, writes) in [("0", 1), ("1", 2), ("i", 2)] {
        let src = format!(
            "class V{{pub row:Array<i64>;}}class W{{pub vs:Array<V>;}}fn edit(v:&mut V){{v.row[0]=42;}}fn act(w:&mut W,i:i64){{if i==9{{return;}}if i==0{{edit(&mut w.vs[0]);}}else{{edit(&mut w.vs[{right}]);}}}}fn test(a:Array<i64>){{let mut w=new W([new V(a),new V([0])]);act(&mut w,1);}}"
        );
        // A scalar element write is checked from its path alone. Exercise
        // the same subscript choices on an installation that needs replay.
        check_capabilities(&src, Some(ErrorCode::E0301));
        let src = format!(
            "class V{{pub row:Array<i64>;}}class W{{pub vs:Array<V>;}}fn edit(v:&mut V){{v.row=[42];}}fn act(w:&mut W,i:i64){{if i==9{{return;}}if i==0{{edit(&mut w.vs[0]);}}else{{edit(&mut w.vs[{right}]);}}}}fn test(a:Array<V>){{let mut w=new W([a[0],new V([0])]);act(&mut w,1);}}"
        );
        REPLAY_WRITES.set(0);
        check_capabilities(&src, Some(ErrorCode::E0301));
        assert_eq!(REPLAY_WRITES.get(), writes, "{right}");
    }
    // The early exit prevents the suffix from definitely replacing w.x.
    let src = format!(
        "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,i:i64){{if i==9{{return;}}if i==0{{set(&mut w,&mut b);}}else{{set(&mut w,&mut b);}}}}fn test(a:Array<i64>){{{FIELD_ARGS}w.x.row=a;act(&mut w,&mut b,9);w.x.row[0]=42;}}"
    );
    check_capabilities(&src, Some(ErrorCode::E0301));
}

#[test]
fn call_storage_immutable_indices_share_replay() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    let observations = [
        "0.5<1.0?j:0",
        "Some(j).unwrap()",
        "v.row.slice(0,1).len()-1",
        "v.row.freeze().len()-1",
        "v.row.concat(v.row).len()-2",
        "Option::Some(j).unwrap_or(0)",
        "Option::Some(j+1).unwrap()-1",
        "Option::Some(j).unwrap()",
        "v.row.slice(0,1)[0]",
        "v.row.freeze()[0]",
        "w.vs.slice(0,1).len()-1",
        "v.row.slice(0,1).freeze().len()-1",
        "v.row.concat([j]).slice(0,1).len()-1",
        "Option::Some(v.row.slice(0,1)).unwrap().len()-1",
        "v.row.slice(0,1).contains(j)?j:0",
        "v.row.concat(v.row).index_of(j).unwrap_or(0)",
        "Result<i64,String>::Ok(j).unwrap()",
        r#""x".split(",").len()-1"#,
    ];
    for (prefix, left, right) in [
        ("", "j", "j"),
        ("let k=j;", "j", "k"),
        ("", "w.i", "w.i"),
        ("", "j+0", "j+0"),
        ("let mut k=j;", "k", "k"),
        ("let mut k=j;", "j", "k"),
        ("let k=w.i;", "k", "w.i"),
        ("let k=w.i+1;", "k", "w.i+1"),
        ("", "!(w.i+j)", "!(w.i+j)"),
        ("", "v.row.contains(j)?0:j", "v.row.contains(j)?0:j"),
        (
            "",
            "v.row.index_of(j).unwrap_or(0)",
            "v.row.index_of(j).unwrap_or(0)",
        ),
        (
            "",
            "v.row.content_equals(v.row)?0:j",
            "v.row.content_equals(v.row)?0:j",
        ),
        (
            "",
            "v.row.index_of(j).is_some()?j:0",
            "v.row.index_of(j).is_some()?j:0",
        ),
        (
            "",
            "v.row.index_of(j).unwrap()",
            "v.row.index_of(j).unwrap()",
        ),
        ("", "[j].contains(w.i)?0:j", "[j].contains(w.i)?0:j"),
        (
            "",
            "v.row.content_equals([j])?0:j",
            "v.row.content_equals([j])?0:j",
        ),
        ("let k=j;", "v.row.contains(k)?0:j", "v.row.contains(j)?0:j"),
        (
            "let k=v.row.index_of(j);",
            "k.unwrap_or(j)",
            "v.row.index_of(j).unwrap_or(j)",
        ),
        ("let k=v.row.contains(j);", "k?0:j", "v.row.contains(j)?0:j"),
        (
            "",
            "v.row.index_of(j+1).unwrap_or(j+2)",
            "v.row.index_of(j+1).unwrap_or(j+2)",
        ),
        (
            "",
            "v.row.contains(v.row.index_of(j).unwrap_or(j))?j:0",
            "v.row.contains(v.row.index_of(j).unwrap_or(j))?j:0",
        ),
        (
            "",
            "v.row.to_string().contains(j.to_string())?0:j",
            "v.row.to_string().contains(j.to_string())?0:j",
        ),
        (
            "",
            r#"["x"].join("").contains("x")?0:j"#,
            r#"["x"].join("").contains("x")?0:j"#,
        ),
        ("", "w.vs.len()-1", "w.vs.len()-1"),
        ("", "v.row.len()-1", "v.row.len()-1"),
        ("", "[j].len()-1", "[j].len()-1"),
        ("let k=w.vs;", "k.len()-1", "w.vs.len()-1"),
        ("let k=w.vs.len();", "k-1", "w.vs.len()-1"),
        ("let k=[j];", "k.len()-1", "k.len()-1"),
        ("let k=[j].freeze();", "k.len()-1", "k.len()-1"),
        ("", "w.vs[j].row.len()-1", "w.vs[j].row.len()-1"),
        ("", "[j][0]", "[j][0]"),
        ("let k=[j];", "k[0]", "k[0]"),
        ("", "[j,0][j]", "[j,0][j]"),
        ("", "[[j]][0][0]", "[[j]][0][0]"),
        ("let k=j;", "[j,w.i][0]", "[k,w.i][0]"),
        ("", "[j][[0][0]]", "[j][[0][0]]"),
        ("", "j==0?j:j", "j==0?j:j"),
        ("", "j==0?0:1", "j==0?0:1"),
        (
            "",
            "match true{true=>j,false=>j}",
            "match true{true=>j,false=>j}",
        ),
        ("let k=j;", "match j{0=>1,_=>j}", "match k{0=>1,_=>k}"),
        ("", "j==0?w.i+1:j", "j==0?w.i+1:j"),
        ("", "match j{0=>1,x=>x}", "match j{0=>1,y=>y}"),
        (
            "",
            "match j{0 if j==0=>0,_=>1}",
            "match j{0 if j==0=>0,_=>1}",
        ),
    ]
    .into_iter()
    .chain(observations.map(|expr| ("", expr, expr)))
    {
        for depth in [3, 6, 9, 32, 64] {
            for calls in [1, 2] {
                let scalar = !matches!((prefix, right), ("", "j") | ("let k=j;", "k"));
                let extra = if scalar { "pub i:i64;" } else { "" };
                let init = if scalar { ",0" } else { "" };
                let mut src = format!(
                    "class V{{pub row:Array<i64>;}}class W{{pub x:V;pub vs:Array<V>;{extra}}}fn s0(w:&mut W,b:&mut W,v:V,j:i64)->bool{{w.x=b.x;return v.row[0]==1;}}"
                );
                for i in 1..=depth {
                    let prev = i - 1;
                    src.push_str(&format!("fn s{i}(w:&mut W,b:&mut W,v:V,j:i64)->bool{{{prefix}if v.row[0]==1{{return s{prev}(&mut w,&mut b,w.vs[{left}],j);}}else{{return s{prev}(&mut w,&mut b,w.vs[{right}],j);}}}}"));
                }
                let body = format!("s{depth}(&mut w,&mut b,b.x,0);").repeat(calls);
                src.push_str(&format!("fn test(a:Array<i64>){{let mut w=new W(new V([0]),[new V([0])]{init});let mut b=new W(new V([0]),[new V([0])]{init});{body}b.x.row=a;w.x.row[0]=42;}}"));
                REPLAY_WRITES.set(0);
                REPLAY_NODES.set(0);
                INSTALLATION_VISITS.set(0);
                ACCESS_PEAK.set(0);
                if right == "Some(j).unwrap()" {
                    // The shorthand needs an expected Option type. Preserve
                    // these diagnostics as well as the borrowed write.
                    let ds = errors(&src);
                    assert_eq!(ds.len(), 2 * depth + 1);
                    assert!(
                        ds[..2 * depth].iter().all(|d| d.code == ErrorCode::E1001
                            && d.message.contains("shorthand `Some`"))
                    );
                    assert_eq!(ds[2 * depth].code, ErrorCode::E0301);
                } else {
                    check_capabilities(&src, Some(ErrorCode::E0301));
                }
                let (writes, nodes, visits, peak) = (
                    REPLAY_WRITES.get(),
                    REPLAY_NODES.get(),
                    INSTALLATION_VISITS.get(),
                    ACCESS_PEAK.get(),
                );
                if observations.contains(&right) {
                    println!(
                        "observation {right} {depth} {calls} {writes} {nodes} {visits} {peak}"
                    );
                    assert!(nodes <= (7 * depth + 8) * calls, "{right} {nodes}");
                    assert!(peak <= 58 + 15 * calls, "{right} {peak}");
                    assert_eq!(visits, 2 * depth + calls, "{right}");
                } else if right.contains(".contains(")
                    || right.contains(".index_of(")
                    || right.contains(".content_equals(")
                {
                    println!(
                        "reader {left} {right} {depth} {calls} {writes} {nodes} {visits} {peak}"
                    );
                    assert!(nodes <= (9 * depth + 8) * calls, "{left} {right}");
                    assert_eq!(visits, 2 * depth + calls, "{left} {right}");
                } else if right.contains(".len(") {
                    println!(
                        "length {left} {right} {depth} {calls} {writes} {nodes} {visits} {peak}"
                    );
                    assert_eq!(visits, 2 * depth + calls, "{left} {right}");
                } else if left.starts_with('[') || left == "k[0]" {
                    println!(
                        "literal selection {left} {depth} {calls} {writes} {nodes} {visits} {peak}"
                    );
                    assert_eq!(visits, 2 * depth + calls);
                } else if left.contains('?') || left.starts_with("match ") {
                    println!(
                        "conditional {left:?} {depth} {calls} {writes} {nodes} {visits} {peak}"
                    );
                } else if scalar {
                    println!(
                        "scalar {left} {right} {depth} {calls} {writes} {nodes} {visits} {peak}"
                    );
                } else {
                    println!("subscript {right} {depth} {calls} {writes} {nodes} {visits} {peak}");
                }
                assert_eq!(writes, calls, "{prefix} {left} {right} {depth}");
                assert!((1..=48 * (depth + 1) * calls).contains(&nodes));
                assert!((1..=8 * (depth + calls)).contains(&visits));
                assert!((1..=200 * (depth + 1) * calls).contains(&peak));
            }
        }
    }
}

#[test]
fn call_storage_live_destination_grids() {
    live_destination_grid(&[
        ("simple", "j"),
        (
            "guard",
            "match j{0 if let Some(n)=v.row.index_of(j)=>n,_=>j}",
        ),
        (
            "chain",
            "match j{x if let Some(n)=v.row.index_of(x) && let Some(y)=Option::Some(n) && y==x=>y,_=>j}",
        ),
        (
            "mixed",
            "Option::Some(v.row.concat([j]).freeze()[0]).unwrap_or(j)",
        ),
        (
            "nested",
            "match j{x if let Some(n)=v.row.slice(0,1).index_of(x)=>match n{z if let Some(k)=Option::Some(z)=>k,_=>j},_=>j}",
        ),
        // The selectors intentionally differ. The leaf keeps its distinct
        // writes, and only the remaining forwarding work can be shared.
        ("alternatives", "j+ARM"),
        // A static field currently has no scalar number. Sharing the
        // continuation cannot depend on recognizing its syntax.
        ("opaque", "Global::i+j"),
    ]);
}
#[test]
fn call_storage_adt_transform() {
    for (method, callback, output, copied) in [
        ("map", "copy", "[x[0]]", true),
        ("map", "copy", "x", false),
        ("map", "|x:Array<i64>|[x[0]]", "x", true),
        ("map", "|x:Array<i64>|x", "x", false),
        ("and_then", "next", "[x[0]]", true),
        ("and_then", "next", "x", false),
        ("and_then", "|x:Array<i64>|Option::Some([x[0]])", "x", true),
        ("and_then", "|x:Array<i64>|Option::Some(x)", "x", false),
    ] {
        let decl = format!(
            "fn copy(x:Array<i64>)->Array<i64>{{{output}}}fn next(x:Array<i64>)->Option<Array<i64>>{{Some({output})}}"
        );
        let expr = format!("o.{method}({callback}).unwrap()");
        for (helper, call) in [
            (String::new(), expr.clone()),
            (
                format!("fn relay(o:Option<Array<i64>>)->Array<i64>{{{expr}}}"),
                "relay(o)".into(),
            ),
        ] {
            check_capabilities(
                &format!(
                    "{decl}{helper}fn test(a:Array<i64>){{let o:Option<Array<i64>>=Some(a);let m={call};m[0]=42;}}"
                ),
                (!copied).then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_adt_transform_effects_and_bypasses() {
    for (expr, borrowed) in [
        ("o.map(copy).unwrap()", false),
        ("o.map(copy).map(identity).unwrap()", false),
        ("o.map(identity).unwrap()", true),
        ("o.map(|x:Array<i64>|a).unwrap()", true),
        ("o.or_else(||Option::Some([0])).unwrap()", true),
        ("none.or_else(||Option::Some(a)).unwrap()", true),
        ("none.or_else(||Option::Some([a[0]])).unwrap()", false),
        ("r.map(copy).unwrap()", false),
        ("r.map(copy).unwrap_err()", true),
        ("r.map_err(copy).unwrap()", true),
        ("r.map_err(copy).unwrap_err()", false),
        ("r.and_then(to_result).unwrap()", false),
        ("r.and_then(to_result).unwrap_err()", true),
        ("r.or_else(to_result).unwrap()", true),
        ("r.or_else(to_result).unwrap_err()", false),
    ] {
        let src = format!(
            "fn copy(x:Array<i64>)->Array<i64>{{[x[0]]}}fn identity(x:Array<i64>)->Array<i64>{{x}}fn to_result(x:Array<i64>)->Result<Array<i64>,Array<i64>>{{Ok([x[0]])}}fn test(a:Array<i64>){{let o:Option<Array<i64>>=Some(a);let none:Option<Array<i64>>=None;let r:Result<Array<i64>,Array<i64>>=true?Ok(a):Err(a);let v={expr};v[0]=42;}}"
        );
        check_capabilities(&src, borrowed.then_some(ErrorCode::E0301));
    }
    for (body, code) in [
        (
            "o.map(|v:V|{v.row[0]=42;return [0];});",
            Some(ErrorCode::E0301),
        ),
        (
            "o.map(|v:V|{x.row[0]=42;return [0];});",
            Some(ErrorCode::E0301),
        ),
        (
            "o.map(|v:V|{x.row=[0];return [0];});x.row[0]=42;",
            Some(ErrorCode::E0301),
        ),
        ("o.map(|v:V|[v.row[0]]).unwrap()[0]=42;", None),
        ("o.map(edit);", Some(ErrorCode::E0301)),
        // A function value receives its by-value arguments read-only.
        ("o.map(f);", None),
    ] {
        let edit = if body == "o.map(edit);" {
            "fn edit(v:V)->i64{v.row[0]=42;return 1;}"
        } else {
            ""
        };
        let source = format!(
            "class V{{pub row:Array<i64>;}}{edit}fn test(a:Array<V>,f:fn(V)->i64){{let x=new V(a[0].row);let o:Option<V>=Some(a[0]);{body}}}"
        );
        if edit.is_empty() && !body.contains("v.row[0]=42") {
            check_capabilities(&source, code);
        } else {
            let ds = errors(&source);
            assert_eq!(
                ds.iter().map(|d| d.code).collect::<Vec<_>>(),
                vec![ErrorCode::E0301; 2],
                "{source}: {ds:?}"
            );
        }
    }
    // It may still retain them, which an explicit shared reference forbids.
    check_capabilities(
        "class V{pub row:Array<i64>;}fn test(a:&Array<V>,f:fn(V)->i64){let o:Option<V>=Some(a[0]);o.map(f);}",
        Some(ErrorCode::E2408),
    );
}

#[test]
fn call_storage_nested_destination_effects() {
    for row in ["a", "[0]"] {
        let source = format!(
            "class V{{pub children:Array<V>;pub row:Array<i64>;}}class W{{pub x:V;}}fn index(w:&mut W,x:&mut V)->i64{{w.x=x;return 0;}}fn leaf(v:&mut V){{v.row=[42];}}fn relay(v:&mut V){{leaf(&mut v.children[0]);}}fn run(v:&mut V,w:&mut W,x:&mut V,y:&mut V){{if true{{relay(&mut v.children[index(&mut w,&mut x)].children[0]);}}else{{relay(&mut v.children[index(&mut w,&mut y)].children[0]);}}}}fn test(v:&mut V,a:Array<i64>){{let observe=||a.len();observe();let mut x=new V([],{row});let mut y=new V([],[0]);let mut w=new W(y);run(&mut v,&mut w,&mut x,&mut y);w.x.row[0]=42;}}"
        );
        super::replay::REPLAY_WRITES.set(0);
        check_capabilities(&source, (row == "a").then_some(ErrorCode::E0301));
        assert_eq!(super::replay::REPLAY_WRITES.get(), 4);
    }
}
#[test]
fn call_storage_nested_destination_grids() {
    live_destination_grid(&[
        ("path", "j].children[0"),
        ("static_path", "Global::i+j].children[0"),
        ("helper_path", "identity(j)].children[0"),
        (
            "deep_path",
            "identity(j)].children[Global::i].children[j+ARM",
        ),
    ]);
}
fn live_destination_grid(cases: &[(&str, &str)]) {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for &(kind, index) in cases {
        for depth in [1, 3, 6, 9, 32, 64] {
            for arms in [2, 4, 8] {
                let mut defs = String::from(
                    "fn identity(x:i64)->i64{x}class Global{pub static i:i64=0;}class V{pub row:Array<i64>;pub children:Array<V>;}fn s0(v:&mut V,j:i64){v.row=[42];}",
                );
                for i in 1..=depth {
                    defs.push_str(&format!("fn s{i}(v:&mut V,j:i64){{"));
                    for arm in 0..arms {
                        if arm + 1 < arms {
                            defs.push_str(&format!("if v.row[0]=={}{{", arm + 1));
                        }
                        let ix = index.replace("ARM", &arm.to_string());
                        defs.push_str(&format!("s{}(&mut v.children[{ix}],j);", i - 1));
                        if arm + 1 < arms {
                            defs.push_str("}else{");
                        }
                    }
                    defs.push_str(&"}".repeat(arms));
                }
                for (params, root, error, calls) in [
                    ("a:Array<V>", "a[0]", Some(ErrorCode::E0301), 1),
                    ("a:&mut V,readonly:Array<i64>", "a", None, 1),
                    ("a:&mut V,readonly:Array<i64>", "a", None, 2),
                ] {
                    let body = format!("s{depth}(&mut {root},0);").repeat(calls);
                    let observed = if params.contains("readonly:") {
                        "readonly"
                    } else {
                        "a"
                    };
                    let src = format!(
                        "{defs}fn test({params}){{let observe=||{observed}.len();observe();{body}}}fn main(){{}}"
                    );
                    REPLAY_WRITES.set(0);
                    REPLAY_NODES.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&src, error);
                    let (writes, nodes, visits, peak) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!(
                        "live destination {kind} {depth} {arms} {root} {calls} {writes} {nodes} {visits} {peak}"
                    );
                    let leaves = if matches!(
                        kind,
                        "alternatives" | "opaque" | "static_path" | "helper_path" | "deep_path"
                    ) {
                        arms
                    } else {
                        1
                    };
                    println!("live destination historical writes={}", calls * leaves);
                    assert!((writes..=20 * (1 + depth * arms) * calls).contains(&nodes));
                    assert_eq!(visits, arms * depth + calls);
                    assert!((1..=56 * (1 + depth * arms) * calls).contains(&peak));
                }
            }
        }
    }
}

#[test]
fn call_storage_live_destination_exception_edges() {
    // Failure while selecting the child reaches the caller's handler
    // before the replacement. The normal path sees the clean row.
    for (row, code) in [("a", Some(ErrorCode::E0301)), ("[0]", None)] {
        for index in [
            "j",
            "match j{0 if let Some(n)=Option::Some(j)=>n,_=>j}",
            "j+ARM",
        ] {
            for tail in ["", "println(w.vs[0].row[0]);"] {
                let mut arms = String::new();
                for i in 0..4 {
                    if i < 3 {
                        arms.push_str(&format!("if j=={i}{{"));
                    }
                    arms.push_str(&format!(
                        "relay(&mut w.vs[{}]);{tail}",
                        index.replace("ARM", &i.to_string())
                    ));
                    if i < 3 {
                        arms.push_str("}else{");
                    }
                }
                arms.push_str("}}}");
                check_capabilities(
                    &format!(
                        "class V{{pub row:Array<i64>;}}class W{{pub vs:Array<V>;}}fn clear(v:&mut V){{v.row=[0];}}fn relay(v:&mut V){{clear(&mut v);}}fn act(w:&mut W,j:i64){{{arms}}}fn test(a:Array<i64>){{let v=new V({row});let mut w=new W([v]);defer match recover(){{Some(info)=>{{v.row[0]=42;}},None=>{{}}}}act(&mut w,9);v.row=[0];}}"
                    ),
                    code,
                );
            }
        }
    }
}

#[test]
fn call_storage_guard_binding_identity() {
    check_index_replays(&[
        (
            "",
            "match j{0 if let Some(n)=Option::Some(j)=>n,_=>k}",
            "",
            "match j{0 if let Some(x)=Option::Some(j)=>x,_=>k}",
            1,
        ),
        (
            "",
            "match j{0 if let Some(n)=Option::Some(j)=>n,_=>k}",
            "",
            "match j{0 if let Some(n)=Option::Some(k)=>n,_=>k}",
            2,
        ),
        (
            "",
            "match j{0 if let Some(k)=Option::Some(j)=>k,_=>k}",
            "",
            "match j{0 if let Some(x)=Option::Some(j)=>k,_=>k}",
            2,
        ),
        (
            "",
            "match j{x if let Some(k)=Option::Some(x)=>k,_=>k}",
            "",
            "match j{x if let Some(y)=Option::Some(x)=>y,_=>k}",
            1,
        ),
        (
            "",
            "match j{0 if let Some(n)=Option::Some(choose(j))=>n,_=>j}",
            "",
            "match j{0 if let Some(n)=Option::Some(choose(j))=>n,_=>j}",
            2,
        ),
        (
            "let x=[j];",
            "match j{0 if let Some(n)=x.index_of(j)=>n,_=>j}",
            "x[0]=k;",
            "match j{0 if let Some(n)=x.index_of(j)=>n,_=>j}",
            3,
        ),
    ]);
}

#[test]
fn call_storage_replay_inputs_across_joins() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    // Each arm can present a different index or even one that has no
    // structural number. The callee only observes w and b for storage.
    for (shape, index) in [
        (
            "opaque",
            "match j{0 if let Some(n)=v.row.index_of(j)=>n,_=>j}",
        ),
        ("different", "j+ARM"),
        (
            "mixed",
            "Option::Some(v.row.concat([j]).freeze()[0]).unwrap_or(j)",
        ),
    ] {
        for depth in [1, 3, 6, 9, 32, 64] {
            for arms in [2, 4, 8] {
                for calls in [1, 2] {
                    let mut src = String::from(
                        "class V{pub row:Array<i64>;}class W{pub x:V;pub vs:Array<V>;}fn s0(w:&mut W,b:&mut W,v:V,j:i64)->bool{w.x=b.x;return v.row[0]==1;}",
                    );
                    for i in 1..=depth {
                        src.push_str(&format!("fn s{i}(w:&mut W,b:&mut W,v:V,j:i64)->bool{{"));
                        for arm in 0..arms {
                            if arm + 1 < arms {
                                src.push_str(&format!("if v.row[0]=={arm}{{"));
                            }
                            let ix = index.replace("ARM", &arm.to_string());
                            src.push_str(&format!(
                                "return s{}(&mut w,&mut b,w.vs[{ix}],j);",
                                i - 1
                            ));
                            if arm + 1 < arms {
                                src.push('}');
                            }
                        }
                        src.push('}');
                    }
                    let call = format!("s{depth}(&mut w,&mut b,b.x,0);").repeat(calls);
                    src.push_str(&format!("fn test(a:Array<i64>){{let mut w=new W(new V([0]),[new V([0])]);let mut b=new W(new V([0]),[new V([0])]);{call}b.x.row=a;w.x.row[0]=42;}}"));
                    REPLAY_WRITES.set(0);
                    REPLAY_NODES.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&src, Some(ErrorCode::E0301));
                    let (w, n, v, p) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!("demand {shape} {depth} {arms} {calls} {w} {n} {v} {p}");
                    assert_eq!(w, calls);
                    assert_eq!(v, arms * depth + calls);
                    assert_eq!(n, 8 * calls);
                    // The leaf's unused return load adds no access events.
                    assert!((1..=54 + 15 * calls).contains(&p));
                }
            }
        }
    }
}

#[test]
fn call_storage_replay_inputs_keep_evaluation_effects() {
    use super::replay::REPLAY_WRITES;
    // A forwarded scalar or receiver used to select a live destination
    // must survive even though the storage role itself has no index.
    for (index, other, writes) in [
        ("j", "j,x", 1),
        ("j", "k,x", 2),
        ("x.row.len()-1", "j,y", 2),
        ("x.row.index_of(j).unwrap_or(0)", "k,x", 2),
        ("x.row.slice(0,1).freeze().len()-1", "j,y", 2),
    ] {
        let src = format!(
            "class V{{pub row:Array<i64>;}}class W{{pub vs:Array<V>;}}
             fn edit(v:&mut V){{v.row=[42];}}
             fn route(w:&mut W,j:i64,x:V){{edit(&mut w.vs[{index}]);}}
             fn act(w:&mut W,j:i64,k:i64,x:V,y:V){{if j==0{{route(&mut w,j,x);}}else{{route(&mut w,{other});}}}}
             fn test(a:Array<V>){{let mut w=new W([a[0],new V([0])]);act(&mut w,0,1,new V([0]),new V([1]));}}"
        );
        REPLAY_WRITES.set(0);
        check_capabilities(&src, Some(ErrorCode::E0301));
        assert_eq!(REPLAY_WRITES.get(), writes, "{index} {other}");
    }
    // These calls ignore the projected argument. Each index evaluation
    // installs a different alias before the common setter can execute.
    for row in ["a", "[0]"] {
        let src = format!(
            "class V{{pub row:Array<i64>;}}class W{{pub x:V;pub y:V;pub vs:Array<V>;}}
             fn choose(w:&mut W,v:&mut V)->i64{{w.x=v;return 0;}}
             fn set(w:&mut W,b:&mut W,v:V){{w.y=b.y;}}
             fn act(w:&mut W,b:&mut W,v:&mut V,j:i64){{if j==0{{set(&mut w,&mut b,w.vs[choose(&mut w,&mut v)]);}}else{{set(&mut w,&mut b,w.vs[choose(&mut w,&mut b.x)]);}}}}
             fn test(a:Array<i64>){{let observe=||a.len();observe();let mut w=new W(new V([0]),new V([0]),[new V([0])]);let mut b=new W(new V([0]),new V([0]),[new V([0])]);let mut v=new V([0]);act(&mut w,&mut b,&mut v,0);v.row={row};w.x.row[0]=42;}}"
        );
        REPLAY_WRITES.set(0);
        check_capabilities(&src, (row == "a").then_some(ErrorCode::E0301));
        assert_eq!(REPLAY_WRITES.get(), 4);
    }
}

#[test]
fn call_storage_frozen_readers_require_resolved_methods() {
    for read in ["x.contains(1)", "x.slice(0,1)", "x.freeze()"] {
        let source = format!("fn f(){{let x=[1].freeze();println({read});}}");
        check_capabilities(&source, Some(ErrorCode::E0350));
    }
}

#[test]
fn call_storage_index_identity_is_lexical() {
    check_index_replays(&[
        ("", "j", "", "j", 1),
        (
            "let x=[j];",
            "x.contains(j)?0:j",
            "",
            "x.contains(k)?0:j",
            2,
        ),
        (
            "let x=[j];",
            "x.contains(j)?0:j",
            "",
            "x.index_of(j).is_some()?0:j",
            2,
        ),
        (
            "let x=[j];",
            "x.index_of(j).unwrap_or(j)",
            "",
            "x.index_of(j).unwrap_or(k)",
            2,
        ),
        (
            "let x=[j];",
            "x.index_of(j).unwrap_or(j)",
            "",
            "x.index_of(k).unwrap_or(j)",
            2,
        ),
        (
            "let x=[j];let y=[j];",
            "x.content_equals(y)?0:j",
            "",
            "x.content_equals(x)?0:j",
            2,
        ),
        (
            "let x=[j];let old=x.contains(j);x[0]=k;",
            "old?0:j",
            "",
            "x.contains(j)?0:j",
            3,
        ),
        (
            "let x=[j];let y=x;let old=x.index_of(j);y.push(j);",
            "old.unwrap_or(0)",
            "",
            "x.index_of(j).unwrap_or(0)",
            3,
        ),
        (
            "let x=[j];let y=[j];let old=x.content_equals(y);y[0]=k;",
            "old?0:j",
            "",
            "x.content_equals(y)?0:j",
            3,
        ),
        (
            "let x=[j];",
            "x.contains(choose(j))?0:j",
            "",
            "x.contains(choose(j))?0:j",
            2,
        ),
        (
            "let x=[j];",
            "x.index_of(j).unwrap_or(choose(j))",
            "",
            "x.index_of(j).unwrap_or(choose(j))",
            2,
        ),
        ("", "w.contains(j)?0:j", "", "w.contains(j)?0:j", 2),
        ("", "w.vs.len()-1", "", "w.vs.len()-2", 2),
        ("", "w.vs.len()-1", "w.vs=[new V([0])];", "w.vs.len()-1", 3),
        ("", "[j].len()-1", "", "[j,k].len()-1", 2),
        ("", "[choose(j)].len()-1", "", "[choose(j)].len()-1", 2),
        ("let x=[j];let y=[j];", "x.len()-1", "", "y.len()-1", 2),
        (
            "let x=[j];let old=x.len();x.push(k);",
            "old-1",
            "",
            "x.len()-1",
            3,
        ),
        ("let x=[j];let old=x.len();", "old-1", "", "x.len()-1", 1),
        (
            "let x=[j];let y=x;let old=x.len();y.push(k);",
            "old-1",
            "",
            "x.len()-1",
            3,
        ),
        (
            "let old=w.vs.len();w.vs.push(new V([0]));",
            "old-1",
            "",
            "w.vs.len()-1",
            3,
        ),
        ("", "w.len()", "", "w.len()", 2),
        ("", "[j][0]", "", "[k][0]", 2),
        ("", "[j,k][0]", "", "[j,k][1]", 2),
        ("", "[j,k][j]", "", "[k,j][j]", 2),
        ("", "[choose(j)][0]", "", "[choose(j)][0]", 2),
        ("", "[j,choose(k)][0]", "", "[j,choose(k)][0]", 2),
        ("", "[w.i][0]", "w.i=k;", "[w.i][0]", 3),
        ("let z=[j];", "z[0]", "z[0]=k;", "z[0]", 3),
        ("let x=[j];let y=[j];", "x[0]", "", "y[0]", 2),
        ("", "j+0", "", "j-0", 2),
        ("", "match j{k=>k}", "", "match j{x=>k}", 2),
        (
            "",
            "match j{0 if j==0=>0,_=>1}",
            "",
            "match j{0 if k==0=>0,_=>1}",
            2,
        ),
        ("", "j==0?0:1", "", "k==0?0:1", 2),
        ("", "j==0?0:1", "", "j==0?1:0", 2),
        ("", "w.i==0?j:k", "w.i=k;", "w.i==0?j:k", 3),
        ("", "j==0?choose(j):k", "", "j==0?choose(j):k", 2),
        ("", "match j{0=>j,_=>k}", "", "match j{1=>j,_=>k}", 2),
        (
            "",
            "match j{0=>choose(j),_=>k}",
            "",
            "match j{0=>choose(j),_=>k}",
            2,
        ),
        ("", "j+0", "", "j+1", 2),
        ("", "w.i", "", "w.k", 2),
        ("", "w.i", "w.i=k;", "w.i", 3),
        ("let z=w.i;w.i=k;", "z", "", "w.i", 3),
        ("", "choose(j)", "", "choose(j)", 2),
        ("", "j+choose(k)", "", "j+choose(k)", 2),
        ("", "j", "", "k", 2),
        ("let z=j;", "z", "", "j", 1),
        ("let z=j+1;", "z", "", "z", 1),
        ("let z=j;", "z", "let z=k;", "z", 2),
        ("let z=j;", "j", "let z=z;", "z", 1),
        // Both setters execute in the analysis, plus the intervening
        // write to the local cell or the object field.
        ("let mut z=j;", "z", "z=k;", "z", 3),
        ("let mut z=j;z=k;", "z", "", "z", 2),
        ("let mut z=j;let old=z;z=k;", "old", "", "z", 3),
        ("", "j", "w.vs=[new V([0])];", "j", 3),
    ]);
}

#[test]
fn call_storage_observations_keep_distinct_evaluations() {
    // Here the selected object is itself the destination. Sharing requires
    // the resolved operation, all operands and the same memory version.
    for index in [
        "0.5<1.0?j:0",
        "Option::Some(j).unwrap()",
        "v.row.slice(0,1).len()-1",
        "v.row.freeze().len()-1",
        "v.row.concat(v.row).len()-2",
        "v.row.contains(j)?0:j",
        "v.row.index_of(j).unwrap_or(0)",
        "v.row.content_equals(v.row)?0:j",
        "Option::Some(v.row.concat([j]).freeze()[0]).unwrap_or(j)",
        "Result<i64,String>::Ok(j).unwrap()",
        "v.row.concat([j]).slice(0,1).index_of(j).unwrap_or(k)",
    ] {
        check_index_replays(&[("let v=w.vs[j];", index, "", index, 1)]);
    }
    check_index_replays(&[
        ("", "0.5<1.0?j:0", "", "1.5<1.0?j:0", 2),
        (
            "",
            "Option::Some(j).unwrap()",
            "",
            "Option::Some(k).unwrap()",
            2,
        ),
        (
            "",
            "Option::Some(choose(j)).unwrap()",
            "",
            "Option::Some(choose(j)).unwrap()",
            2,
        ),
        (
            "let x=[j,k];",
            "x.slice(0,1).len()",
            "",
            "x.slice(1,2).len()",
            2,
        ),
        (
            "let x=[j,k];",
            "x.slice(0,1).len()",
            "",
            "x.slice(0,2).len()",
            2,
        ),
        (
            "let x=[j];",
            "x.concat([k]).len()",
            "",
            "x.concat([j]).len()",
            2,
        ),
        (
            "let x=[j];",
            "x.slice(0,choose(j)).len()",
            "",
            "x.slice(0,choose(j)).len()",
            2,
        ),
        (
            "let x=[j];let y=x;let old=x.freeze();y.push(k);",
            "old.len()",
            "",
            "x.freeze().len()",
            3,
        ),
        (
            "let x=[j];let y=x;let old=x.concat(x).len();y.push(k);",
            "old",
            "",
            "x.concat(x).len()",
            3,
        ),
        (
            "let x=[j];let y=x.slice(0,1);let z=x.slice(0,1);",
            "y.len()",
            "",
            "z.len()",
            2,
        ),
    ]);
}

fn check_index_replays(cases: &[(&str, &str, &str, &str, usize)]) {
    use super::replay::REPLAY_WRITES;
    for &(before, left, update, right, writes) in cases {
        let src = format!(
            "class V{{pub row:Array<i64>;}}class W{{pub vs:Array<V>;pub i:i64;pub k:i64;pub fn len(self)->i64{{return self.i;}}pub fn contains(self,n:i64)->bool{{return n==self.i;}}}}fn choose(j:i64)->i64{{return j;}}fn edit(v:&mut V){{v.row=[42];}}fn act(w:&mut W,j:i64,k:i64){{{before}if j==0{{edit(&mut w.vs[{left}]);}}else{{{update}edit(&mut w.vs[{right}]);}}}}fn test(a:Array<V>){{let mut w=new W([a[0],new V([0])],0,1);act(&mut w,0,1);}}"
        );
        REPLAY_WRITES.set(0);
        check_capabilities(&src, Some(ErrorCode::E0301));
        println!(
            "index replay observed={} historical={writes}",
            REPLAY_WRITES.get()
        );
    }
}

#[test]
fn call_storage_method_operands_keep_effectful_selections() {
    for receiver in ["w", "[w][0]"] {
        for arg in ["v", "[v][0]"] {
            for (row, expected) in [("a", Some(ErrorCode::E0301)), ("[a[0]]", None)] {
                let source = format!(
                    "class V{{pub row:Array<i64>;}}class W{{pub x:V;pub fn contains(&mut self,v:&mut V)->bool{{self.x=v;return true;}}}}fn act(w:&mut W,v:&mut V){{let n=[1];let y=n[{receiver}.contains(&mut {arg})?0:0];}}fn test(a:Array<i64>){{let mut w=new W(new V([0]));let mut v=new V([1]);act(&mut w,&mut v);v.row={row};w.x.row[0]=42;}}"
                );
                check_capabilities(&source, expected);
            }
        }
    }
    // Two evaluations of an unknown callback need not yield the same key.
    let declarations = "class V{pub row:Array<i64>;}class W{pub vs:Array<V>;}fn edit(v:&mut V){v.row=[42];}fn act(w:&mut W,f:&mut fn(i64)->i64){let x=[0];if true{edit(&mut w.vs[x.contains(f(1))?0:1]);}else{edit(&mut w.vs[x.contains(f(1))?0:1]);}}";
    super::replay::REPLAY_WRITES.set(0);
    check_capabilities(declarations, None);
    let declaration_writes = super::replay::REPLAY_WRITES.get();
    super::replay::REPLAY_WRITES.set(0);
    check_capabilities(
        &format!(
            "{declarations}fn test(a:Array<V>,f:&mut fn(i64)->i64){{let mut w=new W([a[0],new V([0])]);act(&mut w,&mut f);}}"
        ),
        Some(ErrorCode::E0301),
    );
    // Declaration-side callable obligations are checked independently. The
    // application still needs two distinct effectful selections of its own.
    assert_eq!(super::replay::REPLAY_WRITES.get() - declaration_writes, 2);
}

#[test]
fn inferred_array_callable_slots_match_explicit_declarations() {
    for ty in ["Array", "Array<i64>"] {
        for body in [
            "let mut callback:fn(Array<i64>)=test;take(&mut callback);",
            "let mut f=test;f([1]);",
            "let f:fn(Array<i64>)=true?test:test;f([1]);",
            "let mut f=test;let mut g=f;g([1]);",
            "let f=true?test:other;f([1]);",
            "let f=match true{true=>test,false=>test};f([1]);",
            "let fs=[test];let f=fs[0];f([1]);",
            "let mut f=test;f=other;f([1]);",
            "let mut f=other;f=test;f([1]);",
            "let mut f:fn(Array<i64>)=test;take(&mut f);",
            "let mut callback:fn(Array<i64>)=true?test:test;take(&mut callback);",
            "let fs=[test];let mut callback:fn(Array<i64>)=fs[0];take(&mut callback);",
        ] {
            check_capabilities(
                &format!(
                    "fn test(xs:{ty}){{println(xs.len());}}fn other(xs:Array<i64>){{println(xs.len());}}fn take(f:&mut fn(Array<i64>)){{f([1]);}}fn main(){{{body}}}"
                ),
                None,
            );
        }
        for body in [
            "let mut callback:fn()->Array<i64>=make;take(&mut callback);",
            "let mut f=make;let out:Array<i64>=f();",
            "let f:fn()->Array<i64>=true?make:make;let out=f();",
            "let f=true?make:make;let out:Array<i64>=f();",
            "let mut f:fn()->Array<i64>=make;take(&mut f);",
        ] {
            check_capabilities(
                &format!(
                    "fn make()->{ty}{{[]}}fn take(f:&mut fn()->Array<i64>){{println(f().len());}}fn main(){{{body}}}"
                ),
                None,
            );
        }
    }
    check_capabilities(
        "fn test(xs:Array){}fn main(){let mut f=test;f([1]);f([false]);}",
        Some(ErrorCode::E0201),
    );
    check_capabilities(
        "fn test(xs:Array){}fn main(){let mut f=test;}",
        Some(ErrorCode::E1001),
    );
    for body in ["let mut f=test;", "test([]);"] {
        check_capabilities(
            &format!("fn test(xs:Array){{println(xs.len());}}fn main(){{{body}}}"),
            Some(ErrorCode::E1001),
        );
    }
}

#[test]
fn inferred_array_bound_integer_witnesses_are_concrete() {
    for (decl, expr) in [
        ("let n=1;", "n"),
        ("let a=[1];", "a[0]"),
        ("let a=[[1]];", "a[0][0]"),
        ("let n=-1;", "n"),
        ("let n=1+2;", "n"),
        ("let n=true?1:2;", "n"),
        ("let (n,k)=(1,2);", "n"),
        ("", "[1][0]"),
        ("", "[1].pop()"),
    ] {
        for (first, last, element) in [(expr, "x", "i64"), ("x", expr, "i32")] {
            for ty in ["Array".to_owned(), format!("Array<{element}>")] {
                let src = format!(
                    "import std::collections::Array;fn test(xs:{ty}){{println(xs.len());}}fn main(){{{decl}let x:i32=1;test([{first}]);test([{last}]);}}"
                );
                let ds = check_imports(&src);
                assert_eq!(ds.len(), 1, "{src}: {ds:?}");
                assert_eq!(ds[0].code, ErrorCode::E0201);
                assert!(
                    ds[0].primary_span().unwrap().start >= src.rfind("test(").unwrap(),
                    "{src}: {ds:?}"
                );
            }
        }
    }
    for expr in ["1", "-1", "1+2", "true?1:2"] {
        check_capabilities(
            &format!("fn test(xs:Array){{}}fn main(){{let x:i32=1;test([{expr}]);test([x]);}}"),
            None,
        );
    }
    check_capabilities(
        "fn test(xs:Array){}fn main(){let x:i8=1;test([128]);test([x]);}",
        Some(ErrorCode::E0052),
    );
}

#[test]
fn inferred_array_callable_component_context() {
    for (decl, body) in [
        (
            "class C{pub fn take(self,f:&mut fn(Array<i64>)){f([1]);}}",
            "let c=new C();let mut callback:fn(Array<i64>)=test;c.take(&mut callback);",
        ),
        (
            "class C{pub static fn take(f:&mut fn(Array<i64>)){f([1]);}}",
            "let mut callback:fn(Array<i64>)=test;C::take(&mut callback);",
        ),
        ("class C{pub f:fn(Array<i64>);}", "let c=new C(test);"),
        (
            "class C{pub f:fn(Array<i64>);}",
            "let c=new C(other);c.f=test;",
        ),
        ("", "let fs:Array<fn(Array<i64>)>=[test];"),
        ("", "let f:fn(Array<i64>)=other;let g=true?test:f;"),
        ("", "let fs=[other];fs[0]=test;"),
        (
            "",
            "let f=|g:&mut fn(Array<i64>)|{g([1]);};let mut callback:fn(Array<i64>)=test;f(&mut callback);",
        ),
    ] {
        for ty in ["Array", "Array<i64>"] {
            check_capabilities(
                &format!(
                    "fn test(xs:{ty}){{println(xs.len());}}fn other(xs:Array<i64>){{println(xs.len());}}{decl}fn main(){{{body}}}"
                ),
                None,
            );
        }
    }
}

#[test]
fn inferred_array_callable_projections_and_component_constraints() {
    for ty in ["Array", "Array<i64>"] {
        for body in [
            "let fs=[test];fs[0]([1]);",
            "let (f,n)=(test,1);f([1]);",
            "let fs=[test];for f in fs{f([1]);}",
            "let mut fs=[test];fs.push(other);",
            "let mut fs=[other];fs.push(test);",
            "let f:Option<fn(Array<i64>)> = Some(test);let g=f.unwrap();g([1]);",
            "let fs=[[test]];for row in fs{for f in row{f([1]);}}",
            "let (n,f)=(1,test);f([1]);",
            "let f:Result<fn(Array<i64>),String>=Ok(test);let g=f.unwrap();g([1]);",
            "let f:Result<String,fn(Array<i64>)>=Err(test);let g=f.unwrap_err();g([1]);",
            "let fs=[test];fs[0]=other;",
            "let (f,n)=(test,1);let a:fn(Array<i64>)=f;",
            "let fs=[test];let g=fs.pop();g([1]);",
            "let fs=[test];fs.insert(0,other);",
            "let fs=[test];fs.fill(other);",
            "let fs=[test];let g=fs.concat([other]);",
            "let f:Option<Option<fn(Array<i64>)>>=Some(Some(test));",
            "let fs:Array<Option<fn(Array<i64>)>>=[Some(test)];",
            "let f:Option<Array<fn(Array<i64>)>>=Some([test]);",
            "let f:Option<fn(Array<i64>)>=Some(test);match f{Some(g)=>g([1]),None=>{}};",
            "let f:Option<fn(Array<i64>)>=Some(other);let g=f.unwrap_or(test);",
            "let mut fs=[test];fs.push(other);fs[0]([1]);",
            "let a=[test];for f in a{let g=f;g([1]);}",
            "let c=[test];let p:Option<fn(Array<i64>)>=Some(c[0]);",
            "let fs=[Option::Some(test)];let f=fs[0].unwrap();f([1]);",
            "let fs=[Option::Some(test)];fs.push(Option::Some(other));",
            "let fs=[Option::Some(other)];fs.push(Option::Some(test));",
            "let f=Option::Some(test);match f{Some(g)=>g([1]),None=>{}};",
            "let x:Option<fn(Array<i64>)>=Some(other);let a=[x];a.push(Some(test));",
            "let fs=[(test,1)];fs.push((other,2));",
            "let fs=[(other,1)];fs.push((test,2));",
            "let fs=[(test,1)];for pair in fs{let (f,n)=pair;f([1]);}",
        ] {
            check_capabilities(
                &format!(
                    "fn test(xs:{ty}){{println(xs.len());}}fn other(xs:Array<i64>){{println(xs.len());}}fn main(){{{body}}}"
                ),
                None,
            );
        }
        for body in [
            "let fs:Array<fn(Array<i64>)>=[take];fs[0](make());",
            "let f:Option<fn(Array<i64>)>=Some(take);match f{Some(g)=>g(make()),None=>{}};",
            "let fs=[make];let x:Array<i64>=fs[0]();",
            "let (f,n)=(make,1);let x:Array<i64>=f();",
            "let fs=[make];for f in fs{let x:Array<i64>=f();}",
            "let f:Option<fn()->Array<i64>>=Some(make);",
        ] {
            check_capabilities(
                &format!("fn make()->{ty}{{[]}}fn take(a:Array<i64>){{}}fn main(){{{body}}}"),
                None,
            );
        }
    }
    check_capabilities(
        "fn test(xs:Array){}fn main(){let fs=[test];fs[0]([1]);fs[0]([false]);}",
        Some(ErrorCode::E0201),
    );
    check_capabilities(
        "fn test(xs:Array){}fn main(){let (n,f)=(1,test);println(n);}",
        Some(ErrorCode::E1001),
    );
}

#[test]
fn inferred_array_fixed_and_frozen_callable_evidence() {
    let imports = "import std::collections::Map;import std::collections::FrozenArray;import std::collections::FrozenMap;";
    for ty in ["Array", "Array<i64>"] {
        check_capabilities(
            &format!(
                "class FrozenMap<T>{{pub value:T;pub fn get(self,i:i64)->T{{self.value}}}}fn test(xs:{ty}){{println(xs.len());}}fn main(){{let c=new FrozenMap(test);let f=c.get(0);f([1]);}}"
            ),
            None,
        );
        let decl = format!(
            "{imports}fn test(xs:{ty}){{println(xs.len());}}fn other(xs:Array<i64>){{}}fn take(fs:[fn(Array<i64>);1]){{println(fs.len());}}"
        );
        for body in [
            "let fs:[fn(Array<i64>);1]=[test];fs[0]([1]);",
            "let fs:[fn(Array<i64>);2]=[test,other];",
            "take([test]);",
            "let fs:[[fn(Array<i64>);1];1]=[[test]];",
            "let a:[Option<fn(Array<i64>)>;1]=[Some(test)];",
            "let a:Option<[fn(Array<i64>);1]>=Some([test]);",
            "let fs=[test];let gs=fs.freeze();gs[0]([1]);",
            "let fs=[test];let gs=fs.freeze();for g in gs{g([1]);}",
            "let fs=[[test]];let gs=fs.freeze();gs[0][0]([1]);",
            "let fs=[Option::Some(test)];let gs=fs.freeze();let f=gs[0].unwrap();f([1]);",
            "let fs=[test];let gs:FrozenArray<fn(Array<i64>)>=fs.freeze();",
            "let m=Map::new();m.insert(1,test);let fm=m.freeze();let g=fm.get(1).unwrap();g([1]);",
            "let m=Map::new();m.insert(1,test);let fm=m.freeze();match fm.get(1){Some(g)=>g([1]),None=>{}};",
            "let m=Map::new();m.insert(1,test);let fm=m.freeze();let g=fm.get(1).unwrap_or(other);",
            "let m=Map::new();m.insert(1,[test]);let fm=m.freeze();let gs=fm.get(1).unwrap();gs[0]([1]);",
            "let m=Map::new();m.insert(1,test);let fm:FrozenMap<i64,fn(Array<i64>)>=m.freeze();",
        ] {
            check_capabilities(&format!("{decl}fn main(){{{body}}}"), None);
        }
        for body in [
            "let fs:[fn(Array<i64>);2]=[test];",
            "let fs:[fn(Array<i64>);1]=[test,test];",
            "take([test,test]);",
            "let fs:[fn(Array<i64>);1]=[test];fs[0]([true]);",
            "let fs=[test];let gs=fs.freeze();gs[0]([1]);gs[0]([false]);",
        ] {
            check_capabilities(
                &format!("{decl}fn main(){{{body}}}"),
                Some(ErrorCode::E0201),
            );
        }
        for body in [
            "let fs:[fn()->Array<i64>;1]=[make];",
            "let fs=[make];let gs=fs.freeze();let x:Array<i64>=gs[0]();",
            "let m=Map::new();m.insert(1,make);let fm=m.freeze();let g=fm.get(1).unwrap();let x:Array<i64>=g();",
        ] {
            check_capabilities(
                &format!("{imports}fn make()->{ty}{{[]}}fn main(){{{body}}}"),
                None,
            );
        }
    }
    check_capabilities(
        "fn test(xs:Array){}fn main(){let fs=[test];let gs=fs.freeze();}",
        Some(ErrorCode::E1001),
    );
}

#[test]
fn call_storage_fixed_callback_inputs_require_complete_literals() {
    for ty in ["Array", "Array<i64>"] {
        check_capabilities(
            &format!(
                "fn test(xs:{ty}){{println(xs.len());}}fn take(fs:[fn(Array<i64>);1]){{fs[0]([1]);}}fn main(){{take([test]);}}"
            ),
            None,
        );
    }
    for (visibility, calls, code) in [
        ("", "run([reader],a);", None),
        ("", "run([writer],a);", Some(ErrorCode::E0301)),
        (
            "",
            "run([reader],a);run([writer],a);",
            Some(ErrorCode::E0301),
        ),
        ("pub ", "run([reader],a);", None),
        ("", "let alias=run;run([reader],a);", None),
        (
            "",
            "let fs:[fn(V);1]=[reader];fs[0]=writer;run(fs,a);",
            None,
        ),
    ] {
        let src = format!(
            "{FIELD_PAIR}fn reader(v:V){{println(v.row);}}fn writer(v:V){{v.row[0]=42;}}{visibility}fn run(fs:[fn(V);1],a:Array<V>){{fs[0](a[0]);}}fn main(){{let a=[new V([1])];{calls}}}"
        );
        let ds = errors(&src);
        // The writer declaration is itself invalid under the by-value rule,
        // even when only reader is selected. Known writers add a call-site
        // error; unknown targets retain the by-value parameter contract.
        let expected: Vec<_> = std::iter::once(ErrorCode::E0301).chain(code).collect();
        assert_eq!(
            ds.iter().map(|d| d.code).collect::<Vec<_>>(),
            expected,
            "{src}: {ds:?}"
        );
    }
}

#[test]
fn call_storage_projected_callable_results_keep_actual_aliases() {
    for path in [
        "let fs:[fn(Array<i64>)->Array<i64>;1]=[id];let y=fs[0](a);",
        "let fs=[id];let gs=fs.freeze();let y=gs[0](a);",
        "let fs=[id];let gs=fs.freeze();for g in gs{let y=g(a);",
        "let m=Map::new();m.insert(1,id);let g=m.get(1).unwrap();let y=g(a);",
        "let m=Map::new();m.insert(1,id);let n=[m];let g=n[0].get(1).unwrap();let y=g(a);",
        "let m=Map::new();m.insert(1,id);let n=[m];let g=n[0].freeze().get(1).unwrap();let y=g(a);",
        "let m=Map::new();m.insert(1,id);let n=Map::new();n.insert(2,m);let g=n.get(2).unwrap().get(1).unwrap();let y=g(a);",
        "let m=Map::new();m.insert(1,id);let fm=m.freeze();let g=fm.get(1).unwrap();let y=g(a);",
        "let m=Map<i64,fn(Array<i64>)->Array<i64>>::new();m.insert(1,id);let fm=m.freeze();let g=fm.get(1).unwrap();let y=g(a);",
    ] {
        for ty in ["Array", "Array<i64>"] {
            for (result, code) in [("a", Some(ErrorCode::E0301)), ("[a[0]]", None)] {
                let end = if path.contains("for g") { "}" } else { "" };
                check_capabilities(
                    &format!(
                        "import std::collections::Map;fn id(a:{ty})->Array<i64>{{return {result};}}fn test(a:Array<i64>){{{path}y[0]=42;{end}}}"
                    ),
                    code,
                );
            }
        }
    }
}

#[test]
fn inferred_array_map_components_survive_storage_and_selection() {
    for ty in ["Array", "Array<i64>"] {
        for body in [
            "let a:M<i64,fn(Array<i64>)>=m;",
            "let a:Array<M<i64,fn(Array<i64>)>>=[m];",
            "let n=M<i64,fn(Array<i64>)>::new();let a=[m,n];",
            "let n=M<i64,fn(Array<i64>)>::new();let a=[n,m];",
        ] {
            check_capabilities(
                &format!(
                    "import std::collections::Map as M;fn test(xs:{ty}){{}}fn main(){{let m=M::new();m.insert(1,test);{body}}}"
                ),
                None,
            );
        }
        for body in [
            "let a=[m];let g=a[0].get(1).unwrap();g([1]);",
            "let a=[m];let g=a[0].freeze().get(1).unwrap();g([1]);",
            "let n=Map::new();n.insert(2,m);let g=n.get(2).unwrap().get(1).unwrap();g([1]);",
            "let n=true?m:m;let g=n.get(1).unwrap();g([1]);",
            "let a=[m];for n in a{let g=n.get(1).unwrap();g([1]);}",
            "let a=[m];let gs=a[0].values();gs[0]([1]);",
            "let a=[m];let g=a[0].remove(1).unwrap();g([1]);",
            "for e in m{let (x,g)=e;g([1]);}",
            "for e in m.entries(){let (x,g)=e;g([1]);}",
            "let n=Map::new();n.insert(2,m);let g=n.values()[0].get(1).unwrap();g([1]);",
            "let n=Option::Some(m).unwrap();let g=n.get(1).unwrap();g([1]);",
            "let a=[m];let n=a.freeze()[0];let g=n.get(1).unwrap();g([1]);",
            "let a=[m];let n=a.pop();let g=n.get(1).unwrap();g([1]);",
            "let a:Array<Map<i64,fn(Array<i64>)>>=[m];",
            "let a=[m];a[0].insert(2,other);",
            "let n=Map::new();n.insert(2,other);let a=true?n:m;",
        ] {
            check_capabilities(
                &format!(
                    "import std::collections::Map;fn test(xs:{ty}){{println(xs.len());}}fn other(xs:Array<i64>){{}}fn main(){{let m=Map::new();m.insert(1,test);{body}}}"
                ),
                None,
            );
        }
        for body in [
            "let g=a[0].get(false).unwrap();g([1]);",
            "let g=a[0].get(1).unwrap();g([1]);g([true]);",
        ] {
            check_capabilities(
                &format!(
                    "import std::collections::Map;fn test(xs:{ty}){{}}fn main(){{let m=Map::new();m.insert(1,test);let a=[m];{body}}}"
                ),
                Some(ErrorCode::E0201),
            );
        }
    }
    check_capabilities(
        "import std::collections::Map;fn test(xs:Array){}fn main(){let m=Map::new();m.insert(1,test);let a=[m];println(a[0].keys());}",
        Some(ErrorCode::E1001),
    );
}

#[test]
fn inferred_array_callback_context() {
    for ty in ["Array", "Array<i64>"] {
        for (decl, call) in [
            ("", "let x:Array<i64>=o.map(make).unwrap();"),
            (
                "",
                "let x:Array<i64>=o.map(|x:Array<i64>|make(x)).unwrap();",
            ),
            ("", "let x:Array<i64>=o.map(|x|make(x)).unwrap();"),
            ("", "let f=make;let x:Array<i64>=o.map(f).unwrap();"),
            ("", "let fs=[make];let x:Array<i64>=o.map(fs[0]).unwrap();"),
            ("", "let x:Option<Array<i64>>=o.map(make);"),
            (
                "",
                "let f=Option::Some(make).unwrap();let x:Array<i64>=o.map(f).unwrap();",
            ),
            (
                "",
                "let z=o.map(make);let x:Array<i64>=z.unwrap();let y:Array<i64>=z.unwrap();",
            ),
            ("", "let x:Array<i64>=o.map(make).unwrap_or([1]);"),
            (
                "",
                "let x:Array<i64>=o.and_then(|n:Array<i64>|Option::Some(make(n))).unwrap();",
            ),
            (
                "",
                "let r:Result<i64,Array<i64>>=Err([1]);let x:Array<i64>=r.map_err(make).unwrap_err();",
            ),
            (
                "fn relay(a:Array){let x:Array<i64>=a[0].map(make).unwrap();}",
                "relay([o]);",
            ),
            (
                "fn relay(a:Array){let f=|x:Array<i64>|make(x);let x:Array<i64>=a[0].map(f).unwrap();}",
                "relay([o]);",
            ),
        ] {
            check_capabilities(
                &format!(
                    "fn make(xs:Array<i64>)->{ty}{{[]}}{decl}fn main(){{let o:Option<Array<i64>>=Some([1]);{call}}}"
                ),
                None,
            );
        }
    }
}

#[test]
fn call_storage_captured_callback_inputs() {
    for callback in ["f", "|x:Array<i64>|f(x)", "|x|f(x)"] {
        for (body, code) in [("[x[0]]", None), ("x", Some(ErrorCode::E0301))] {
            check_capabilities(
                &format!(
                    "fn copy(x:Array<i64>)->Array<i64>{{{body}}}fn relay(o:Option<Array<i64>>,f:fn(Array<i64>)->Array<i64>)->Array<i64>{{o.map({callback}).unwrap()}}fn test(a:Array<i64>){{let o:Option<Array<i64>>=Some(a);let m=relay(o,copy);m[0]=42;}}"
                ),
                code,
            );
        }
    }
    check_capabilities(
        "fn identity(x:Array<i64>)->Array<i64>{x}fn relay(o:Option<Array<i64>>,f:fn(Array<i64>)->Array<i64>)->Array<i64>{o.map(|x:Array<i64>|f(x)).unwrap()}fn test(a:Array<i64>){let o:Option<Array<i64>>=Some(a);println(relay(o,identity));}",
        None,
    );
    check_capabilities(
        "fn relay(o:Option<Array<i64>>,f:fn(Array<i64>)->Array<i64>)->Array<i64>{o.map(|x:Array<i64>|f(x)).unwrap()}",
        Some(ErrorCode::E2408),
    );
}

fn forwarding_branches(
    depth: usize,
    arms: usize,
    left: &str,
    right: &str,
    tail: &str,
    [before, inside, after]: [&str; 3],
) -> String {
    forwarding_layout(depth, arms, left, right, before, after, |_| (inside, tail))
}

fn forwarding_layout<'a>(
    depth: usize,
    arms: usize,
    left: &str,
    right: &str,
    before: &str,
    after: &str,
    layout: impl Fn(usize) -> (&'a str, &'a str),
) -> String {
    let mut defs = String::from(
        "fn identity(x:i64)->i64{x}class Global{pub static i:i64=0;}class V{pub row:Array<i64>;pub children:Array<V>;}fn s0(v:&mut V,w:&mut V,j:i64){v.row=[42];w.row=[43];}",
    );
    for i in 1..=depth {
        defs.push_str(&format!("fn s{i}(v:&mut V,w:&mut V,j:i64){{"));
        defs.push_str(before);
        for arm in 0..arms {
            if arm + 1 < arms {
                defs.push_str(&format!("if v.row[0]=={arm}{{"));
            }
            let (inside, tail) = layout(arm);
            defs.push_str(inside);
            let a = left.replace("ARM", &arm.to_string());
            let b = right.replace("REV", &(arms - arm - 1).to_string());
            defs.push_str(&format!(
                "s{}(&mut v.children[{a}].children[0],&mut w.children[{b}].children[0],j);",
                i - 1
            ));
            defs.push_str(&tail.replace("ARM", &arm.to_string()));
            if arm + 1 < arms {
                defs.push_str("}else{");
            }
        }
        defs.push_str(&"}".repeat(arms - 1));
        defs.push_str(after);
        defs.push('}');
    }
    defs
}

#[test]
fn call_storage_argument_vector_grids() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for (kind, left, right) in [
        ("simple", "j", "j"),
        ("static", "Global::i+j", "Global::i+j"),
        ("helper", "identity(j)", "identity(j)"),
        ("paired", "identity(j)+ARM", "Global::i+REV"),
    ] {
        for depth in [1, 3, 6, 9, 32, 64] {
            for arms in [2, 4, 8] {
                let defs = forwarding_branches(depth, arms, left, right, "", [""; 3]);
                for (args, calls, error) in [
                    ("&mut v,&mut w", 1, None),
                    ("&mut v,&mut w", 2, None),
                    ("&mut a[0],&mut w", 1, Some(ErrorCode::E0301)),
                    ("&mut v,&mut a[0]", 1, Some(ErrorCode::E0301)),
                ] {
                    let body = format!("s{depth}({args},0);").repeat(calls);
                    let source = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_WRITES.set(0);
                    REPLAY_NODES.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&source, error);
                    let (writes, nodes, visits, peak) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!(
                        "argument vector {kind} {depth} {arms} {args} {calls} {writes} {nodes} {visits} {peak}"
                    );
                    if kind == "helper" {
                        // Scalar forwarding evidence belongs to the compiler.
                        // Replaying it would allocate a frame per index read.
                        let leaf = 21 * arms + 1;
                        let layer = 12 * arms + 3;
                        assert!(nodes <= (leaf + layer * (depth - 1)) * calls);
                    }
                    let leaves = if kind == "simple" { 1 } else { arms };
                    assert_eq!(writes, 2 * calls * leaves);
                    assert!((writes..=40 * (1 + arms * depth) * calls).contains(&nodes));
                    assert_eq!(visits, 2 * (arms * depth + calls));
                    assert!((1..=112 * (1 + arms * depth) * calls).contains(&peak));
                }
            }
        }
    }
}

#[test]
fn inferred_array_bypassed_payload_context() {
    for ty in ["Array", "Array<i64>"] {
        for (decl, body) in [
            ("", "let x=o.map(make).or_else(fallback).unwrap();"),
            (
                "",
                "let x=o.map(make).or_else(||Option::Some([1])).unwrap();",
            ),
            (
                "",
                "let x:Array<i64>=o.map(make).or_else(fallback).unwrap();",
            ),
            (
                "",
                "let x:Array<i64>=o.map(make).or_else(||Option::Some([1])).unwrap();",
            ),
            (
                "",
                "let z=o.map(make);let x:Option<Array<i64>>=z.or_else(fallback);",
            ),
            (
                "",
                "let x:Array<i64>=o.map(|x|make(x)).or_else(fallback).or_else(fallback).unwrap();",
            ),
            (
                "",
                "let x:Array<i64>=o.or_else(||Option::Some(make([1]))).unwrap();",
            ),
            (
                "",
                "let r:Result<Array<i64>,i64>=Ok([1]);let x:Array<i64>=r.map(make).map_err(|i:i64|i).unwrap();",
            ),
            (
                "",
                "let r:Result<i64,Array<i64>>=Err([1]);let x:Array<i64>=r.map_err(make).map(|i:i64|i).unwrap_err();",
            ),
            (
                "fn relay(a:Array){let x:Array<i64>=a[0].map(make).or_else(fallback).unwrap();}",
                "relay([o]);",
            ),
        ] {
            check_capabilities(
                &format!(
                    "fn make(xs:Array<i64>)->{ty}{{[]}}fn fallback()->Option<Array<i64>>{{Some([1])}}{decl}fn main(){{let o:Option<Array<i64>>=Some([1]);{body}}}"
                ),
                None,
            );
        }
    }
}

#[test]
fn call_storage_captured_callback_aliases() {
    for binding in [
        "let g=f;",
        "let h=f;let g=h;",
        "let g:fn(Array<i64>)->Array<i64>=f;",
    ] {
        for callback in ["g", "|x:Array<i64>|g(x)", "|x|g(x)"] {
            let relay = format!(
                "fn relay(o:Option<Array<i64>>,f:fn(Array<i64>)->Array<i64>)->Array<i64>{{{binding}o.map({callback}).unwrap()}}"
            );
            for (body, code) in [("[x[0]]", None), ("x", Some(ErrorCode::E0301))] {
                check_capabilities(
                    &format!(
                        "fn copy(x:Array<i64>)->Array<i64>{{{body}}}{relay}fn test(a:Array<i64>){{let o:Option<Array<i64>>=Some(a);let m=relay(o,copy);m[0]=42;}}"
                    ),
                    code,
                );
            }
            if callback != "g" {
                check_capabilities(&relay, Some(ErrorCode::E2408));
            }
        }
    }
}

// A private generic function has the same closed callback set as a
// monomorphic one, and a recursive call that forwards the same formal adds
// no target, also through an eta-expanded relay `|y| f(y)`. Readers are
// accepted; writers, swapped formals and relays with own effects keep their
// diagnostics.
#[test]
fn call_storage_generic_and_recursive_callback_inputs() {
    let map = "fn map_cl<T,U>(xs:Array<T>,f:fn(T)->U)->Array<U>{let out:Array<U>=[];for x in xs{out.push(f(x));}return out;}";
    let read = "fn rd(r:Array<i64>)->i64{return r.len();}";
    let write = "fn wr(r:Array<i64>)->i64{r.push(1);return 0;}";
    for (source, code) in [
        // Generic caller of a generic helper.
        (
            format!("{map}fn d<T>(xs:Array<T>,f:fn(T)->T)->i64{{let t=map_cl(xs,f);return t.len();}}fn main(){{println(d([1],|v|v+1));}}"),
            vec![],
        ),
        (
            format!("{map}fn id<T>(xs:Array<T>)->Array<T>{{return xs;}}fn d<T>(xs:Array<T>,n:i64,f:fn(T)->T)->Array<T>{{if n==0{{return xs;}}return id(map_cl(xs,f));}}fn main(){{let ys:Array<i64>=d([1],2,|v|v+1);println(ys);}}"),
            vec![],
        ),
        // Recursive forwarding of the same formal, monomorphic and generic.
        (
            format!("{map}fn drain(xs:Array<i64>,n:i64,f:fn(i64)->i64)->Array<i64>{{if n==0{{return xs;}}return drain(map_cl(xs,f),n-1,f);}}fn main(){{println(drain([1],2,|v|v+1));}}"),
            vec![],
        ),
        (
            format!("{map}fn drain<T>(xs:Array<T>,n:i64,f:fn(T)->T)->Array<T>{{if n==0{{return xs;}}let t=map_cl(xs,f);return drain(t,n-1,f);}}fn main(){{let ys:Array<i64>=drain([1],2,|v|v+1);println(ys);}}"),
            vec![],
        ),
        (
            format!("{read}fn rec<T>(xs:Array<Array<T>>,n:i64,f:fn(Array<T>)->i64)->i64{{if n==0{{return f(xs[0]);}}return rec(xs,n-1,f);}}fn main(){{println(rec([[1]],2,rd));}}"),
            vec![],
        ),
        // Writers stay rejected through the generic and recursive inputs.
        (
            format!("{write}fn rec<T>(xs:Array<Array<T>>,n:i64,f:fn(Array<T>)->i64)->i64{{if n==0{{return f(xs[0]);}}return rec(xs,n-1,f);}}fn main(){{println(rec([[1]],2,wr));}}"),
            vec![ErrorCode::E0301; 3],
        ),
        (
            format!("{read}{write}fn rec(xs:Array<Array<i64>>,n:i64,f:fn(Array<i64>)->i64)->i64{{if n==0{{return f(xs[0]);}}return rec(xs,n-1,wr);}}fn main(){{println(rec([[1]],2,rd));}}"),
            vec![ErrorCode::E0301; 3],
        ),
        (
            "fn apply<T>(xs:Array<Array<T>>,f:fn(Array<T>)->i64)->i64{return f(xs[0]);}fn main(){println(apply([[1]],|r|{r.push(2);return 0;}));}".to_owned(),
            vec![ErrorCode::E0301],
        ),
        // Swapped formals stay symbolic; the concrete writer is rejected.
        (
            "fn rec(xs:Array<Array<i64>>,n:i64,f:fn(Array<i64>)->i64,g:fn(Array<i64>)->i64)->i64{if n==0{return f(xs[0]);}return rec(xs,n-1,g,f);}fn main(){println(rec([[1]],2,|r|r.len(),|r|{r.push(2);return 0;}));}".to_owned(),
            vec![ErrorCode::E0301],
        ),
        // An eta-expanded relay `|y| f(y)` is the same input as `f`.
        (
            format!("{map}fn drain<T>(xs:Array<T>,n:i64,f:fn(T)->T)->Array<T>{{if n==0{{return xs;}}return drain(map_cl(xs,|x|f(x)),n-1,|y|f(y));}}fn main(){{let ys:Array<i64>=drain([1],2,|v|v+1);println(ys);}}"),
            vec![],
        ),
        (
            format!("{read}fn rec(xs:Array<Array<i64>>,n:i64,f:fn(Array<i64>)->i64)->i64{{if n==0{{return f(xs[0]);}}return rec(xs,n-1,|r|f(r));}}fn main(){{println(rec([[1]],2,rd));}}"),
            vec![],
        ),
        (
            format!("{write}fn rec(xs:Array<Array<i64>>,n:i64,f:fn(Array<i64>)->i64)->i64{{if n==0{{return f(xs[0]);}}return rec(xs,n-1,|r|f(r));}}fn main(){{println(rec([[1]],2,wr));}}"),
            vec![ErrorCode::E0301; 3],
        ),
        // A relay of the other formal, or one with its own effect, is open.
        (
            "fn rec(xs:Array<Array<i64>>,n:i64,f:fn(Array<i64>)->i64,g:fn(Array<i64>)->i64)->i64{if n==0{return f(xs[0]);}return rec(xs,n-1,|r|g(r),|r|f(r));}fn main(){println(rec([[1]],2,|r|r.len(),|r|{r.push(2);return 0;}));}".to_owned(),
            // Each concrete relay retains its read-only callable capture.
            vec![ErrorCode::E2408, ErrorCode::E2408, ErrorCode::E0301],
        ),
        (
            format!("{read}fn rec(xs:Array<Array<i64>>,n:i64,f:fn(Array<i64>)->i64)->i64{{if n==0{{return f(xs[0]);}}return rec(xs,n-1,|r|{{r.push(3);return f(r);}});}}fn main(){{println(rec([[1]],2,rd));}}"),
            // Reject the mutation, the unresolved array call, and the relay's
            // readonly callable exposure at the recursive call once each.
            vec![ErrorCode::E0301, ErrorCode::E2408, ErrorCode::E2408],
        ),
    ] {
        let ds = errors(&source);
        assert_eq!(ds.iter().map(|d| d.code).collect::<Vec<_>>(), code, "{source}: {ds:?}");
    }
}

#[test]
fn recursive_callback_formal_ports_survive_scalar_specialization() {
    for (ty, value) in [
        ("i64", "1"),
        ("f64", "1.0"),
        ("bool", "true"),
        ("char", "'a'"),
        ("String", "\"a\""),
    ] {
        for generic in [false, true] {
            for relay in ["f", "|x|f(x)"] {
                let parameter = if generic { "T" } else { ty };
                let generics = if generic { "<T>" } else { "" };
                let source = format!(
                    "fn map_cl<T>(xs:Array<T>,f:fn(T)->T)->Array<T>{{let out:Array<T>=[];for x in xs{{out.push(f(x));}}return out;}}                     fn drain{generics}(xs:Array<{parameter}>,n:i64,f:fn({parameter})->{parameter})->Array<{parameter}>{{if n==0{{return xs;}}return drain(map_cl(xs,{relay}),n-1,{relay});}}                     fn main(){{let ys:Array<{ty}>=drain([{value}],2,|v|v);println(ys);}}"
                );
                let ds = errors(&source);
                assert!(ds.is_empty(), "{source}: {ds:?}");
            }
        }
    }
}

#[test]
fn call_storage_continuation_grids() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for (kind, index, tail, stores) in [
        ("read", "Global::i+j", "println(v.row[0]);", 0),
        (
            "sequence",
            "identity(j)",
            "let n=v.row[0];let m=w.row[0];println(n+m);",
            0,
        ),
        (
            "branch",
            "identity(j)",
            "if w.row[0]==0{println(v.row);}else{println(w.row);}",
            0,
        ),
        (
            "writes",
            "Global::i+j",
            "println(v.row[0]);if j==0{v.row=[ARM];}else{w.row=[ARM];}",
            2,
        ),
        (
            "distinct",
            "identity(j)+ARM",
            "v.row=[ARM];println(w.row[0]);",
            1,
        ),
    ] {
        for depth in [3, 6, 9, 32] {
            for arms in [2, 4, 8] {
                let defs = forwarding_branches(
                    depth,
                    arms,
                    index,
                    &index.replace("ARM", "REV"),
                    tail,
                    [""; 3],
                );
                for (args, calls, code) in [
                    ("&mut v,&mut w", 1, None),
                    ("&mut v,&mut w", 2, None),
                    ("&mut a[0],&mut w", 1, Some(ErrorCode::E0301)),
                    ("&mut v,&mut a[0]", 1, Some(ErrorCode::E0301)),
                ] {
                    let body = format!("s{depth}({args},0);").repeat(calls);
                    let src = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_WRITES.set(0);
                    REPLAY_NODES.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&src, code);
                    let (w, n, v, p) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!("postcall {kind} {depth} {arms} {args} {calls} {w} {n} {v} {p}");
                    assert_eq!(w, calls * arms * (2 + depth * stores));
                    assert!((w..=48 * (1 + arms * depth) * calls).contains(&n));
                    match stores {
                        0 => assert_eq!(v, 2 * (depth * arms + calls)),
                        2 => assert_eq!(v, 2 * arms * (depth + calls)),
                        _ => assert!(
                            (depth * arms + calls..=4 * arms * (depth + calls)).contains(&v)
                        ),
                    }
                    assert!((1..=128 * (1 + arms * depth) * calls).contains(&p));
                }
            }
        }
    }
}

#[test]
fn call_storage_continuation_order_and_capture() {
    for (left, right, code) in [
        (
            "w.x=new V([0]);w.x.row[0]=42;",
            "w.x=new V([1]);w.x.row[0]=42;",
            None,
        ),
        (
            "w.x.row[0]=42;w.x=new V([0]);",
            "w.x=new V([1]);w.x.row[0]=42;",
            Some(ErrorCode::E0301),
        ),
        (
            "w.x=new V([0]);",
            "if j==0{w.x.row[0]=42;}",
            Some(ErrorCode::E0301),
        ),
    ] {
        check_capabilities(
            &format!(
                "class V{{pub row:Array<i64>;}}class W{{pub x:V;pub vs:Array<V>;}}fn index(j:i64)->i64{{j}}fn set(v:&mut V){{v.row=[0];}}fn relay(v:&mut V){{set(&mut v);}}fn act(w:&mut W,j:i64){{if j==0{{relay(&mut w.vs[index(j)]);{left}}}else{{relay(&mut w.vs[index(j)]);{right}}}}}fn test(a:Array<i64>){{let mut w=new W(new V(a),[new V([1])]);act(&mut w,0);}}"
            ),
            code,
        );
    }
    // The selection saved before replacement cannot be merged with a
    // later read of the same field, even through an element projection.
    for (old, new) in [("a[0]", "new V([1])"), ("new V([1])", "a[0]")] {
        check_capabilities(
            &format!(
                "class V{{pub row:Array<i64>;}}class W{{pub vs:Array<V>;}}fn set(v:&mut V){{v.row=[0];}}fn relay(v:&mut V){{set(&mut v);}}fn act(w:&mut W,v:&mut V,j:i64){{let mut saved=w.vs[j];w.vs=[v];if j==0{{relay(&mut saved);println(j);}}else{{relay(&mut w.vs[j]);println(j);}}}}fn test(a:Array<V>){{let mut w=new W([{old}]);let mut v={new};act(&mut w,&mut v,0);}}"
            ),
            Some(ErrorCode::E0301),
        );
    }
}

#[test]
fn call_storage_equivalent_post_call_sequences() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    for depth in [3, 6, 9, 32] {
        for arms in [2, 4, 8] {
            for tail in [
                "touch(&mut v);touch(&mut w);println(v.row[0]);",
                "if j==0{touch(&mut v);}else{touch(&mut w);}",
            ] {
                let defs =
                    forwarding_branches(depth, arms, "Global::i+j", "Global::i+j", tail, [""; 3]);
                let src = format!(
                    "{defs}fn touch(v:&mut V){{v.row=[1];}}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();s{depth}(&mut v,&mut w,0);}}"
                );
                REPLAY_WRITES.set(0);
                REPLAY_NODES.set(0);
                check_capabilities(&src, None);
                // The leaf retains every weak selector. Each higher level
                // shares a two-operation continuation across all arms.
                let writes = REPLAY_WRITES.get();
                let nodes = REPLAY_NODES.get();
                println!("post operations {depth} {arms} {writes} {nodes}");
                assert_eq!(writes, 4 * arms + 2 * (depth - 1));
                assert!(nodes <= 48 * (1 + arms * depth));
            }
        }
    }
}

#[test]
fn inferred_array_guards_and_unary_evidence() {
    for guard in ["xs[0]", "!xs[0]", "!(!xs[0])"] {
        for (ty, code) in [
            ("Array", None),
            ("Array<bool>", None),
            ("Array<i64>", Some(ErrorCode::E0201)),
        ] {
            check_capabilities(
                &format!(
                    "fn test(xs:{ty}){{match 1{{1 if {guard}=>println(1),_=>println(2)}};}}fn main(){{test([]);}}"
                ),
                code,
            );
        }
    }
    for (ty, code) in [
        ("Array", Some(ErrorCode::E1001)),
        ("Array<bool>", None),
        ("Array<i64>", None),
    ] {
        for expr in ["!xs[0]", "!(!xs[0])"] {
            let result = expr.replace("xs", "make()");
            check_capabilities(
                &format!("fn make()->{ty}{{[]}}fn main(){{println({result});}}"),
                code,
            );
            check_capabilities(
                &format!("fn test(xs:{ty}){{println({expr});}}fn main(){{test([]);}}"),
                code,
            );
        }
    }
    for (ty, actual) in [("bool", "false"), ("i64", "1")] {
        for param in ["Array".to_owned(), format!("Array<{ty}>")] {
            for (input, body) in [
                (actual, "println(!xs[0]);".to_string()),
                ("", format!("let x:{ty}=!xs[0];println(x);")),
                ("", format!("let x=!xs[0];let y:{ty}=x;println(y);")),
            ] {
                check_capabilities(
                    &format!("fn test(xs:{param}){{{body}}}fn main(){{test([{input}]);}}"),
                    None,
                );
            }
        }
    }
}

#[test]
fn call_storage_loop_boundaries_share_forwarding() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    let reading = "for k in 0..j{println(k);}";
    for (kind, before, inside, after, index, tail) in [
        ("control", "", "", "", "j", ""),
        ("prefix", reading, "", "", "j", ""),
        ("suffix", "", "", reading, "j", ""),
        (
            "nested",
            "for n in 0..j{for k in 0..n{if k==1{println(v.row[0]);}}}",
            "",
            "",
            "j",
            "",
        ),
        (
            "while",
            "while j<0{println(w.row[0]);break;}",
            "",
            "",
            "j",
            "",
        ),
        ("arms", "", reading, "", "j", ""),
        ("weak", reading, "", "", "identity(j)", "println(v.row[0]);"),
        (
            "both",
            reading,
            "",
            reading,
            "Global::i+j",
            "println(w.row[0]);",
        ),
    ] {
        for depth in [3, 6, 9, 32] {
            for arms in [2, 4, 8] {
                let defs =
                    forwarding_branches(depth, arms, index, index, tail, [before, inside, after]);
                for (args, calls, code) in [
                    ("&mut v,&mut w", 1, None),
                    ("&mut v,&mut w", 2, None),
                    ("&mut a[0],&mut w", 1, Some(ErrorCode::E0301)),
                ] {
                    let body = format!("s{depth}({args},0);").repeat(calls);
                    let test = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_WRITES.set(0);
                    REPLAY_NODES.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&test, code);
                    let (writes, nodes, visits, peak) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!(
                        "loop boundary {kind} {depth} {arms} {args} {calls} {writes} {nodes} {visits} {peak}"
                    );
                    assert_eq!(writes, 2 * calls * if index == "j" { 1 } else { arms });
                    assert_eq!(visits, 2 * (depth * arms + calls));
                    assert!((writes..=48 * (1 + arms * depth) * calls).contains(&nodes));
                    assert!((1..=144 * (1 + arms * depth) * calls).contains(&peak));
                }
            }
        }
    }
}

#[test]
fn call_storage_loop_effects_survive_folding() {
    // A return bypasses the definite replacement. A break or continue
    // rejoins the shared call, including when the loop has no iterations.
    for (effect, code) in [
        ("break;", None),
        ("continue;", None),
        ("return;", Some(ErrorCode::E0301)),
        ("w.x.row[0]=42;", Some(ErrorCode::E0301)),
    ] {
        let src = format!(
            "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,i:i64){{for k in 0..i{{if k==0{{{effect}}}}}if i==0{{set(&mut w,&mut b);}}else{{set(&mut w,&mut b);}}}}fn test(a:Array<i64>){{{FIELD_ARGS}w.x.row=a;act(&mut w,&mut b,1);w.x.row[0]=42;}}"
        );
        check_capabilities(&src, code);
    }
    // An installation before one call changes the selected destination.
    // A loop after it changes the destination for the caller's next write.
    for (arm, inner) in [
        (
            "for k in 0..i{w.x=b.x;}edit(&mut w.x);",
            Some(ErrorCode::E0301),
        ),
        ("edit(&mut w.x);for k in 0..i{w.x=b.x;}", None),
    ] {
        let body = format!(
            "{FIELD_PAIR}fn edit(v:&mut V){{v.row[0]=42;}}fn act(w:&mut W,b:&mut W,i:i64){{if i==0{{edit(&mut w.x);}}else{{{arm}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row=a;act(&mut w,&mut b,1);"
        );
        check_capabilities(&format!("{body}}}"), inner);
        let ds = errors(&format!("{body}w.x.row[0]=42;}}"));
        assert_eq!(ds.len(), 1 + usize::from(inner.is_some()), "{body}: {ds:?}");
        assert!(ds.iter().all(|d| d.code == ErrorCode::E0301));
    }
}

#[test]
fn inferred_array_intrinsic_parameter_contracts() {
    for (owner, init, element, methods) in [
        (
            "String",
            "\"hello\"",
            "String",
            &[
                "split(xs[0])",
                "contains(xs[0])",
                "find(xs[0]).is_some()",
                "starts_with(xs[0])",
                "ends_with(xs[0])",
                "replace(xs[0],xs[1])",
            ][..],
        ),
        (
            "String",
            "\"hello\"",
            "i64",
            &[
                "slice(xs[0],2)",
                "substring(0,xs[0])",
                "byte_at(xs[0])",
                "repeat(xs[0])",
            ][..],
        ),
        ("Option<i64>", "Some(1)", "String", &["expect(xs[0])"][..]),
        (
            "Result<i64,String>",
            "Ok(1)",
            "String",
            &["expect(xs[0])"][..],
        ),
        (
            "i32",
            "1",
            "i32",
            &["wrapping_add(xs[0])", "checked_mul(xs[0]).is_some()"][..],
        ),
    ] {
        for method in methods {
            for (ty, code) in [
                ("Array".to_owned(), None),
                (format!("Array<{element}>"), None),
                (
                    if element == "String" {
                        "Array<i64>"
                    } else {
                        "Array<String>"
                    }
                    .to_owned(),
                    Some(ErrorCode::E0201),
                ),
            ] {
                for (bindings, receiver, args) in [
                    (format!("let x:{owner}={init};"), "x", ""),
                    (String::new(), "items[0]", ",items:Array"),
                ] {
                    let actual = if args.is_empty() { "" } else { ",[x]" };
                    let source = format!(
                        "fn test(xs:{ty}{args}){{{bindings}println({receiver}.{method});}}fn main(){{let x:{owner}={init};test([]{actual});}}"
                    );
                    let ds = errors(&source);
                    assert_eq!(ds.first().map(|d| d.code), code, "{source}: {ds:?}");
                    assert!(ds.iter().all(|d| Some(d.code) == code), "{source}: {ds:?}");
                }
            }
        }
    }
}

#[test]
fn call_storage_region_sharing() {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for (case, before, inside, after, index, tail) in [
        (
            "nested_choice",
            "",
            "defer println(j);for k in 0..1{if k==0{println(j);}else{println(k);}",
            "",
            "j",
            "continue;}",
        ),
        (
            "recovery",
            "",
            "defer match recover(){Some(info)=>println(info.message),None=>{}}",
            "",
            "j",
            "return;",
        ),
        ("local_pre", "", "defer println(j);", "", "j", ""),
        ("local_post", "", "", "", "j", "defer println(j);"),
        ("local_loop", "", "for k in 0..1{", "", "j", "}"),
        ("handler_loop", "", "defer {for k in 0..1{", "", "j", "}}"),
        (
            "mixed",
            "defer println(j);for n in 0..1{",
            "defer println(j);for k in 0..1{defer println(k);",
            "}",
            "j",
            "}defer println(j);",
        ),
        (
            "while_exit",
            "",
            "while j>0{defer println(j);",
            "",
            "j",
            "break;}",
        ),
        (
            "local_weak",
            "",
            "defer println(j);for k in 0..1{",
            "",
            "identity(j)",
            "}",
        ),
        ("return", "defer println(j);", "", "", "j", "return;"),
        ("break", "for k in 0..1{", "", "}", "j", "break;"),
        ("continue", "for k in 0..j{", "", "}", "j", "continue;"),
        (
            "pre",
            "defer println(j);",
            "for k in 0..j{println(k);}",
            "",
            "j",
            "",
        ),
        (
            "post",
            "defer println(j);",
            "",
            "",
            "j",
            "for k in 0..j{println(k);}",
        ),
        (
            "nested_exit",
            "defer {println(j);}for k in 0..j{",
            "for n in 0..k{println(n);}",
            "}",
            "identity(j)",
            "println(v.row[0]);break;",
        ),
        ("registration", "defer println(j);", "", "", "j", ""),
        ("block", "defer {println(j);}", "", "", "j", ""),
        ("body", "for k in 0..1{", "", "}", "j", ""),
        (
            "nested",
            "for k in 0..j{while j<0{",
            "",
            "break;}}",
            "j",
            "println(v.row[0]);",
        ),
        ("cleanup", "defer {", "", "}", "j", ""),
        (
            "combined",
            "defer println(j);for k in 0..j{defer {println(k);}",
            "",
            "}",
            "identity(j)",
            "println(w.row[0]);",
        ),
        (
            "backedge",
            "for k in 0..j{if k==0{continue;}",
            "",
            "if k==1{break;}}",
            "Global::i+j",
            "",
        ),
    ] {
        for depth in [3, 6, 9, 24] {
            for arms in [2, 4, 8] {
                let defs =
                    forwarding_branches(depth, arms, index, index, tail, [before, inside, after]);
                for (args, calls, code) in [
                    ("&mut v,&mut w", 1, None),
                    ("&mut v,&mut w", 2, None),
                    ("&mut a[0],&mut w", 1, Some(ErrorCode::E0301)),
                ] {
                    let body = format!("s{depth}({args},0);").repeat(calls);
                    let source = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_REGISTRATIONS.set(0);
                    REPLAY_WRITES.set(0);
                    REPLAY_NODES.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&source, code);
                    let (writes, nodes, visits, peak) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!(
                        "region cases {case} {depth} {arms} {args} {calls} {writes} {nodes} {visits} {peak}"
                    );
                    let registrations = REPLAY_REGISTRATIONS.get();
                    let outside =
                        before.matches("defer ").count() + after.matches("defer ").count();
                    let arm = inside.matches("defer ").count() + tail.matches("defer ").count();
                    let leaves = if index == "j" { 1 } else { arms };
                    println!("handler counts {case} {depth} {arms} {args} {calls} {registrations}");
                    assert_eq!(
                        registrations,
                        calls * (depth * outside + (depth - 1 + leaves) * arm)
                    );
                    assert_eq!(writes, 2 * calls * if index == "j" { 1 } else { arms });
                    assert_eq!(visits, 2 * (depth * arms + calls));
                    assert!((writes..=48 * (1 + arms * depth) * calls).contains(&nodes));
                    assert!((1..=144 * (1 + arms * depth) * calls).contains(&peak));
                }
            }
        }
    }
}

#[test]
fn inferred_array_intrinsic_owners_and_messages() {
    for (element, body) in [
        ("String", "println(Option::Some(xs[0]).expect(xs[0]));"),
        ("String", "let o=Option::Some(1);println(o.expect(xs[0]));"),
        ("bool", "let c=new C();println(c.split(xs[0]));"),
        ("bool", "let c=new C();println(c.expect(xs[0]));"),
        ("bool", "let c=AtomicBool::new(true);c.store(xs[0]);"),
        ("bool", "let c=AtomicBool::new(xs[0]);println(c.load());"),
        (
            "i64",
            "let c=AtomicI64::new(0);println(c.compare_exchange(0,xs[0]));",
        ),
        ("i64", "let c=Channel<i64>::with_capacity(xs[0]);c.close();"),
        ("i64", "let c=BlockingCell<i64>::new(1);c.set(xs[0]);"),
        (
            "bool",
            "let c=BlockingRwCell<bool>::new(true);c.write(xs[0]);",
        ),
    ] {
        for (ty, code) in [
            ("Array".to_owned(), None),
            (format!("Array<{element}>"), None),
            ("Array<f64>".to_owned(), Some(ErrorCode::E0201)),
        ] {
            let src = format!(
                "class C{{pub fn split(self,a:bool)->bool{{a}}pub fn expect(self,b:bool)->bool{{b}}}}fn test(xs:{ty}){{{body}}}fn main(){{test([]);}}"
            );
            check_capabilities(&src, code);
        }
    }
}

#[test]
fn call_storage_region_exits_and_cleanup_order() {
    for (before, after, bad) in [
        ("defer {w.x.row[0]=42;}defer {w.x=c.x;}", "", false),
        ("defer {w.x=c.x;}defer {w.x.row[0]=42;}", "", true),
        (
            "defer match recover(){Some(info)=>{w.x.row[0]=42;},None=>{}}",
            "panic(\"fail\");",
            true,
        ),
        ("for k in 0..i{", "break;}w.x.row[0]=42;", true),
        ("for k in 0..i{", "continue;}w.x.row[0]=42;", true),
        ("for k in 0..i{", "return;}w.x.row[0]=42;", false),
    ] {
        let src = format!(
            "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{{before}if i==0{{set(&mut w,&mut b);}}else{{set(&mut w,&mut b);}}{after}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row=a;act(&mut w,&mut b,&mut c,1);}}"
        );
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
    }
}

#[test]
fn call_storage_region_sequential_calls() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for n in [1, 4, 16, 64] {
        let choices = "if i==0{set(&mut w,&mut b);}else{set(&mut w,&mut b);}".repeat(n);
        let src = format!(
            "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,i:i64){{defer println(i);for k in 0..i{{{choices}}}}}fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}act(&mut w,&mut b,1);}}"
        );
        REPLAY_NODES.set(0);
        REPLAY_WRITES.set(0);
        INSTALLATION_VISITS.set(0);
        check_capabilities(&src, None);
        let (writes, nodes, visits) = (
            REPLAY_WRITES.get(),
            REPLAY_NODES.get(),
            INSTALLATION_VISITS.get(),
        );
        println!("sequential regions {n} {writes} {nodes} {visits}");
        assert_eq!(writes, n);
        assert!(nodes <= 32 * (1 + n) && visits <= 8 * (1 + n));
    }
}

#[test]
fn inferred_array_free_builtin_inputs() {
    for (element, body) in [
        ("String", "panic(xs[0]);"),
        ("i64", "sleep(xs[0]);"),
        ("f64", "println(pow(xs[0],2.0));"),
        ("f64", "println(pow(2.0,xs[0]));"),
        ("f64", "println(powf(xs[0],2.0));"),
        ("f64", "println(powf(2.0,xs[0]));"),
        ("f64", "let f=pow;let g=f;println(g(xs[0],2.0));"),
        ("f64", "let mut f=pow;println(f(xs[0],2.0));"),
    ] {
        for (ty, code) in [
            ("Array".to_owned(), None),
            (format!("Array<{element}>"), None),
            ("Array<bool>".to_owned(), Some(ErrorCode::E0201)),
        ] {
            let source = format!("fn test(xs:{ty}){{{body}}}fn main(){{test([]);}}");
            let ds = errors(&source);
            assert_eq!(ds.first().map(|d| d.code), code, "{source}: {ds:?}");
            assert!(ds.iter().all(|d| Some(d.code) == code), "{source}: {ds:?}");
        }
    }
}

#[test]
fn inferred_array_free_builtin_resolution() {
    for (decl, body) in [
        ("fn pow(x:bool,y:f64)->bool{x}", "println(pow(xs[0],2.0));"),
        ("fn sleep(x:bool){println(x);}", "sleep(xs[0]);"),
        ("", "let panic=|x:bool|x;println(panic(xs[0]));"),
        ("", "let powf=|x:bool,y:f64|x;println(powf(xs[0],2.0));"),
    ] {
        let source = format!("{decl}fn test(xs:Array){{{body}}}fn main(){{test([]);}}");
        check_capabilities(&source, None);
    }
    for call in ["pow(xs[0])", "powf(xs[0],2.0,3.0)", "sleep(xs[0],1)"] {
        let source = format!("fn test(xs:Array){{{call};}}fn main(){{test([]);}}");
        let ds = errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E1001),
            "{source}: {ds:?}"
        );
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E0201),
            "{source}: {ds:?}"
        );
    }
}

#[test]
fn call_storage_region_distinct_transfers() {
    for (left, right, after, bad) in [
        ("return;", "return;", "w.x.row[0]=42;", false),
        ("return;", "break;", "w.x.row[0]=42;", true),
        ("break;", "return;", "w.x.row[0]=42;", true),
        ("continue;", "return;", "w.x.row[0]=42;", true),
        ("break;", "break;", "w.x=c.x;w.x.row[0]=42;", false),
    ] {
        let src = format!(
            "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{defer println(i);for k in 0..i{{if k==0{{set(&mut w,&mut b);{left}}}else{{set(&mut w,&mut b);{right}}}}}{after}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row=a;act(&mut w,&mut b,&mut c,1);}}"
        );
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
    }
}

#[test]
fn inferred_array_static_and_format_contracts() {
    for (ty, expr) in [
        ("String", "println(i64::parse(xs[0]).unwrap())"),
        ("String", "println(f64::parse(xs[0]).unwrap())"),
        ("f64", "println(f64::sqrt(xs[0]))"),
        ("i64", "println(f64::from_i64(xs[0]))"),
        ("i64", "println(i64::clamp(1,0,xs[0]))"),
        ("f64", r#"println(format("{:.6f}",xs[0]))"#),
        ("f64", r#"panic("{:.6f}",xs[0])"#),
        ("f64", r#"println(format("{{}} {} {:.17g}",true,xs[0]))"#),
        ("f64", r#"panic("{{{:.16f}}} {}",xs[0],0)"#),
    ] {
        let wrong = if ty == "i64" { "String" } else { "i64" };
        for (param, error) in [
            ("Array".to_owned(), None),
            (format!("Array<{ty}>"), None),
            (format!("Array<{wrong}>"), Some(ErrorCode::E0201)),
        ] {
            let src = format!("fn test(xs:{param}){{{expr};}}fn main(){{test([]);}}");
            check_capabilities(&src, error);
        }
    }
    for (ty, expr) in [
        ("i64", r#"i64::parse("1").unwrap()"#),
        ("f64", r#"f64::parse("1").unwrap()"#),
        ("i64", "f64::trunc_to_i64(1.0)"),
        ("String", "f64::to_string(1.0)"),
        ("f64", "f64::max(1.0,2.0)"),
        ("Result<i64,ParseIntError>", r#"i64::parse("1")"#),
        ("Result<f64,ParseFloatError>", r#"f64::parse("1")"#),
    ] {
        for (param, error) in [
            ("Array".to_owned(), None),
            (format!("Array<{ty}>"), None),
            ("Array<bool>".to_owned(), Some(ErrorCode::E0201)),
        ] {
            let src =
                format!("fn test(xs:{param}){{println(xs.len());}}fn main(){{test([{expr}]);}}");
            check_capabilities(&src, error);
        }
    }
    for expr in [
        r#"println(format("{}",xs[0]))"#,
        r#"panic("{} {:.6f}",xs[0],1.0)"#,
        r#"println(format("{{:.6f}} {}",xs[0]))"#,
    ] {
        let src = format!("fn test(xs:Array){{{expr};}}fn main(){{test([]);}}");
        assert!(
            errors(&src).iter().any(|e| e.code == ErrorCode::E1001),
            "{src}"
        );
    }
}

#[test]
fn call_storage_region_compares_effects_in_order() {
    use super::replay::{REPLAY_REGISTRATIONS, REPLAY_WRITES};
    let clear_last = "defer {set(&mut w,&mut c);}defer {set(&mut w,&mut b);}";
    let borrow_last = "defer {set(&mut w,&mut b);}defer {set(&mut w,&mut c);}";
    let clear_loop = "for k in 0..i{set(&mut w,&mut c);}";
    let borrow_loop = "for k in 0..i{set(&mut w,&mut b);}";
    let safe = "defer {set(&mut w,&mut c);}set(&mut w,&mut b);";
    let twice = "defer {set(&mut w,&mut c);}set(&mut w,&mut b);set(&mut w,&mut b);";
    for (left, right, bad, writes, handlers) in [
        (clear_last, clear_last, false, 2, 2),
        (clear_last, borrow_last, true, 4, 4),
        (borrow_last, clear_last, true, 4, 4),
        (clear_loop, clear_loop, false, 1, 0),
        (clear_loop, borrow_loop, true, 2, 0),
        (safe, safe, false, 2, 1),
        (safe, twice, false, 5, 2),
        (twice, twice, false, 3, 1),
        (
            "defer {set(&mut w,&mut c);}set(&mut w,&mut b);",
            "defer {set(&mut w,&mut b);}set(&mut w,&mut c);",
            true,
            4,
            2,
        ),
    ] {
        let source = format!(
            "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{if i==0{{{left}}}else{{{right}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row=a;act(&mut w,&mut b,&mut c,1);w.x.row[0]=42;}}"
        );
        REPLAY_REGISTRATIONS.set(0);
        REPLAY_WRITES.set(0);
        check_capabilities(&source, bad.then_some(ErrorCode::E0301));
        assert_eq!(
            (REPLAY_WRITES.get(), REPLAY_REGISTRATIONS.get()),
            (writes, handlers),
            "{source}"
        );
    }
}

#[test]
fn inferred_array_formats_respect_resolution_and_arity() {
    for name in ["format", "panic"] {
        let source = format!(
            r#"fn {name}(s:String,b:bool){{println(b);}}fn test(xs:Array){{{name}("{{:.6f}}",xs[0]);}}fn main(){{test([true]);}}"#
        );
        check_capabilities(&source, None);
    }
    for (call, diagnostic) in [
        (r#"format("{:.6f} {}",xs[0])"#, ErrorCode::E1401),
        (r#"panic("{:.6f} {:x}",xs[0],true)"#, ErrorCode::E1401),
        ("i64::parse(xs[0],xs[0])", ErrorCode::E0201),
    ] {
        let source = format!("fn test(xs:Array){{{call};}}fn main(){{test([]);}}");
        let ds = errors(&source);
        for code in [ErrorCode::E1001, diagnostic] {
            assert!(ds.iter().any(|d| d.code == code), "{source}: {ds:?}");
        }
    }
}

#[test]
fn call_storage_region_guard_failure_reaches_handler() {
    // The scrutinee can fail before set. Failure of the later read can
    // reach the same handler with a different value of w.x.
    for scrutinee in ["1", "s[0]"] {
        for (row, code) in [("[0]", None), ("a", Some(ErrorCode::E0301))] {
            let src = format!(
                "{FIELD_PAIR}fn set(w:&mut W,b:&mut W)->bool{{w.x=b.x;return false;}}fn act(w:&mut W,b:&mut W,c:&mut W,s:Array<i64>){{defer {{w.x.row[0]=42;}}match {scrutinee}{{1 if set(&mut w,&mut b)=>{{w.x=c.x;}},_=>{{println(s[2]);w.x=c.x;}}}};}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,[1]);}}"
            );
            check_capabilities(&src, code);
        }
    }
}

#[test]
fn call_storage_region_guarded_joins() {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for guard in ["", " if true", " if j==0"] {
        for depth in [3, 6, 9, 24] {
            for width in [2, 4, 8] {
                let mut src = forwarding_branches(0, 0, "", "", "", [""; 3]);
                for i in 1..=depth {
                    src.push_str(&format!(
                        "fn s{i}(v:&mut V,w:&mut V,j:i64){{match v.row[0]{{"
                    ));
                    for arm in 0..width {
                        if arm + 1 < width {
                            src.push_str(&format!("{arm}{guard}"));
                        } else {
                            src.push('_');
                        }
                        src.push_str(&format!("=>{{defer println(j);s{}(&mut v.children[j].children[0],&mut w.children[j].children[0],j);}},",i-1));
                    }
                    src.push_str("};}");
                }
                src.push_str(&format!(
                    "fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();s{depth}(&mut v,&mut w,0);}}"
                ));
                REPLAY_NODES.set(0);
                REPLAY_WRITES.set(0);
                REPLAY_REGISTRATIONS.set(0);
                INSTALLATION_VISITS.set(0);
                check_capabilities(&src, None);
                let counts = (
                    REPLAY_WRITES.get(),
                    REPLAY_REGISTRATIONS.get(),
                    INSTALLATION_VISITS.get(),
                );
                let nodes = REPLAY_NODES.get();
                println!("guarded joins {guard:?} {depth} {width} {counts:?} {nodes}");
                assert_eq!(counts, (2, depth, 2 * (depth * width + 1)));
                assert!((2..=48 * (1 + depth)).contains(&nodes));
            }
        }
    }
}

#[test]
fn inferred_array_constructor_payload_consumers() {
    for body in [
        r#"if let Some(v)=a{println(format("{:.6f}",v));}"#,
        r#"match a{Some(v)=>println(format("{:.6f}",v)),None=>{}};"#,
        "println(a.unwrap_or(1.0));",
        "println(a.map(|v:f64|v).unwrap());",
        r#"println(format("{:.6f}",a.unwrap()));"#,
        "println(a.and_then(|v:f64|Option::Some(v)).unwrap());",
        r#"if let Some(Some(v))=Option::Some(a){println(format("{:.6f}",v));}"#,
    ] {
        for (ty, error) in [
            ("Array", None),
            ("Array<f64>", None),
            ("Array<i64>", Some(ErrorCode::E0201)),
        ] {
            let src =
                format!("fn f(xs:{ty}){{let a=Option::Some(xs[0]);{body}}}fn main(){{f([]);}}");
            check_capabilities(&src, error);
        }
    }
    for body in ["if let Some(v)=a{println(v);}", "println(a.unwrap());"] {
        let src = format!("fn f(xs:Array){{let a=Option::Some(xs[0]);{body}}}fn main(){{f([]);}}");
        assert!(
            errors(&src).iter().any(|e| e.code == ErrorCode::E1001),
            "{src}"
        );
    }
}

#[test]
fn call_storage_handler_sharing() {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;

    for (case, before, after, one) in [
        ("before", "defer {v.row=[1];}", "", false),
        ("after", "", "defer {v.row=[1];}", false),
        ("one_pre", "defer println(j);", "", true),
        ("one_post", "", "defer println(j);", true),
        ("one_write", "defer {v.row=[1];}", "", true),
        (
            "nested",
            "for k in 0..1{defer {v.row=[1];}",
            "break;}",
            false,
        ),
        (
            "multiple",
            "defer {w.row=[2];}defer {v.row=[1];}",
            "",
            false,
        ),
        (
            "multiple_post",
            "",
            "defer {v.row=[1];}defer {w.row=[2];}",
            false,
        ),
        (
            "mix",
            "defer println(j);defer {v.row=[1];}",
            "defer println(j);",
            false,
        ),
    ] {
        for depth in [3, 6, 9, 24] {
            for arms in [2, 4, 8] {
                let mut defs = forwarding_branches(depth, arms, "j", "j", after, ["", before, ""]);
                if one {
                    // Leave the first branch without a registration.
                    defs = defs.replace(&format!("==0{{{before}"), "==0{");
                    if !after.is_empty() {
                        defs = defs.replace(&format!("j);{after}}}else"), "j);}else");
                    }
                }
                for calls in [1, 2] {
                    let body = format!("s{depth}(&mut v,&mut w,0);").repeat(calls);
                    let src = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_WRITES.set(0);
                    REPLAY_NODES.set(0);
                    REPLAY_REGISTRATIONS.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&src, None);
                    let (writes, nodes, regs, visits, peak) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        REPLAY_REGISTRATIONS.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!(
                        "shared handler {case} {depth} {arms} {calls} {writes} {nodes} {regs} {visits} {peak}"
                    );
                    let fresh = before.matches(".row=[").count() + after.matches(".row=[").count();
                    let per_layer = fresh * (arms - usize::from(one));
                    assert_eq!(
                        writes,
                        calls * (2 + per_layer * depth),
                        "{case} {depth} {arms}"
                    );
                    let per_frame = match case {
                        "mix" => arms + 2,
                        "multiple" | "multiple_post" => arms + 1,
                        _ => 1,
                    };
                    assert_eq!(regs, calls * depth * per_frame, "{case}");
                    let size = 1 + arms * depth;
                    assert!((writes..=48 * size * calls).contains(&nodes));
                    assert!((1..=12 * size * calls).contains(&visits));
                    assert!((1..=144 * size * calls).contains(&peak));
                }
            }
        }
    }
}

#[test]
fn call_storage_handler_choices_keep_unwind_and_allocation_order() {
    let call = "partial(&mut w,&mut b,&mut c);";
    for (before, after, bad) in [
        ("defer {w.x.row[0]=42;}", "", true),
        ("", "defer {w.x.row[0]=42;}", false),
        ("defer {w.x.row[0]=42;}defer {w.x=new V([0]);}", "", false),
        ("defer {w.x=new V([0]);}defer {w.x.row[0]=42;}", "", true),
    ] {
        for (left, right) in [
            (call.to_string(), format!("{before}{call}{after}")),
            (format!("{before}{call}{after}"), call.to_string()),
        ] {
            for row in ["a", "[1]"] {
                let source = format!(
                    "{FIELD_PAIR}fn partial(w:&mut W,b:&mut W,c:&mut W){{w.x=b.x;let t=[1];println(t[2]);w.x=c.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{if i==0{{{left}}}else{{{right}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,0);}}"
                );
                check_capabilities(&source, (bad && row == "a").then_some(ErrorCode::E0301));
            }
        }
    }
}

#[test]
fn inferred_array_joined_payload_consumers() {
    for join in [
        "a",
        "true ? a : a",
        "match true{true=>a,false=>a}",
        "[a][0]",
        "[true ? a : a][0]",
        "[[a]][0][0]",
        "true ? a : Option::Some(xs[0])",
        "match true{true=>[a],false=>[a]}[0]",
    ] {
        for body in [
            r#"println(format("{:.6f}",b.unwrap()));"#,
            r#"if let Some(v)=b{println(format("{:.6f}",v));}"#,
            "println(b.unwrap_or(1.0));",
            "println(b.map(|v:f64|v).unwrap());",
        ] {
            for (ty, error) in [
                ("Array", None),
                ("Array<f64>", None),
                ("Array<i64>", Some(ErrorCode::E0201)),
            ] {
                let src = format!(
                    "fn f(xs:{ty}){{let a=Option::Some(xs[0]);let b={join};{body}}}fn main(){{f([]);}}"
                );
                check_capabilities(&src, error);
            }
        }
    }
    for join in ["true ? a : b", "[b,a][0]", "match true{true=>b,false=>a}"] {
        let src = format!(
            r#"fn f(xs:Array,ys:Array){{let a=Option::Some(xs[0]);let b=Option::Some(ys[0]);let c={join};println(format("{{:.6f}}",c.unwrap()));}}fn main(){{f([],[]);}}"#
        );
        check_capabilities(&src, None);
    }
    let src = "fn f(xs:Array){let a=Option::Some(xs[0]);let b=[a][0];println(b.unwrap());}fn main(){f([]);}";
    assert!(errors(src).iter().any(|d| d.code == ErrorCode::E1001));
}

#[test]
fn call_storage_correlated_handlers() {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for (case, pre, post, fresh) in [
        ("output", "defer println(j);", "defer println(j);", 0),
        ("writes", "defer {v.row=[1];}", "defer {w.row=[2];}", 2),
        (
            "stack",
            "defer {v.row=[1];}defer println(j);",
            "defer {w.row=[2];}defer println(j);",
            2,
        ),
    ] {
        for depth in [3, 5, 7, 12, 24] {
            for arms in [2, 4, 8] {
                let defs = forwarding_branches(depth, arms, "j", "j", post, ["", pre, ""])
                    .replace(&format!("==0{{{pre}"), "==0{")
                    .replace(&format!("j);{post}}}else"), "j);}else");
                for calls in [1, 2] {
                    let body = format!("s{depth}(&mut v,&mut w,0);").repeat(calls);
                    let src = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_NODES.set(0);
                    REPLAY_WRITES.set(0);
                    REPLAY_REGISTRATIONS.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&src, None);
                    let (w, n, h, v, p) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        REPLAY_REGISTRATIONS.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!("staged handlers {case} {depth} {arms} {calls} {w} {n} {h} {v} {p}");
                    let size = 1 + depth * arms;
                    assert_eq!(
                        w,
                        calls * (2 + fresh * depth * arms / 2),
                        "{case} {depth} {arms}"
                    );
                    // Two registration points protect the shared work.
                    // Identical output-only stacks also share their bodies.
                    let handlers = match case {
                        "output" => 2,
                        "writes" => arms,
                        _ => 2 * arms,
                    };
                    assert_eq!(h, calls * depth * (2 + handlers));
                    assert!(
                        n <= 48 * size * calls
                            && h <= 8 * size * calls
                            && v <= 12 * size * calls
                            && p <= 144 * size * calls
                    );
                }
            }
        }
    }
}

#[test]
fn call_storage_correlated_handler_exits() {
    // The last handler can only run after partial has completed.
    // A failure in partial must see exactly the earlier registrations.
    let call = "partial(&mut w,&mut b,&mut c);";
    let write = "defer {w.x.row[0]=42;}";
    let clear = "defer {w.x=c.x;}";
    let borrow = "defer {w.x=b.x;}";
    let read = "defer println(i);";
    for (left, right, bad) in [
        (call.to_owned(), format!("{write}{call}{clear}"), true),
        (call.to_owned(), format!("{clear}{call}{write}"), false),
        (call.to_owned(), format!("{clear}{call}{borrow}"), false),
        (call.to_owned(), format!("{borrow}{call}{clear}"), true),
        (
            format!("{write}{clear}{call}{read}"),
            format!("{read}{call}{write}"),
            false,
        ),
        (
            format!("{call}{call}"),
            format!("{clear}{call}{write}{call}{read}"),
            true,
        ),
        (
            format!("{call}{call}"),
            format!("{write}{call}{clear}{call}{read}"),
            true,
        ),
        (
            format!("{call}{call}"),
            format!("{clear}{call}{read}{call}{write}"),
            false,
        ),
    ] {
        for (first, second) in [(&left, &right), (&right, &left)] {
            for row in ["a", "[1]"] {
                let src = format!(
                    "{FIELD_PAIR}fn partial(w:&mut W,b:&mut W,c:&mut W){{w.x=b.x;let t=[1];println(t[2]);w.x=c.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{if i==0{{{first}}}else{{{second}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,0);w.x.row[0]=42;}}"
                );
                check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
            }
        }
    }
}

#[test]
fn call_storage_correlated_nested_unwind() {
    use super::replay::REPLAY_WRITES;
    let inner =
        "if i==0{set(&mut w,&mut c);}else{defer println(i);set(&mut w,&mut c);defer println(i);}";
    for (last, bad) in [("c", false), ("b", true)] {
        let src = format!(
            "{FIELD_PAIR}fn set(w:&mut W,v:&mut W){{w.x=v.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{if i==0{{set(&mut w,&mut c);}}else{{defer {{set(&mut w,&mut {last});}}set(&mut w,&mut c);defer {{{inner}}}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row=a;act(&mut w,&mut b,&mut c,0);w.x.row[0]=42;}}"
        );
        REPLAY_WRITES.set(0);
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
        assert_eq!(REPLAY_WRITES.get(), 3);
    }
}

#[test]
fn call_storage_shared_transfers() {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    let register = "defer println(j);";
    for (case, pre, post) in [
        (
            "nested",
            "defer println(j);if j==0{defer println(j);}",
            register,
        ),
        ("trailing", register, "defer println(j);println(j);"),
        (
            "scopes",
            "defer println(j);{defer println(j);",
            "}defer println(j);",
        ),
        (
            "mixed",
            "defer println(j);if j==0{defer println(j);}{defer println(j);",
            "}defer println(j);println(j);",
        ),
    ] {
        for depth in [3, 5, 7, 12, 24] {
            for arms in [2, 4, 8] {
                let defs = forwarding_layout(depth, arms, "j", "j", "", "", |arm| {
                    if arm % 2 == 0 { ("", "") } else { (pre, post) }
                });
                for calls in [1, 2] {
                    let body = format!("s{depth}(&mut v,&mut w,0);").repeat(calls);
                    let src = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_NODES.set(0);
                    REPLAY_WRITES.set(0);
                    REPLAY_REGISTRATIONS.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&src, None);
                    let (w, n, h, v, p) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        REPLAY_REGISTRATIONS.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!("transfer work {case} {depth} {arms} {calls} {w} {n} {h} {v} {p}");
                    let size = (1 + depth * arms) * calls;
                    assert_eq!(w, 2 * calls, "{case} {depth} {arms}");
                    assert!(
                        n <= 48 * size
                            && h >= 2 * depth * calls
                            && h <= 8 * size
                            && v <= 12 * size
                            && p <= 144 * size
                    );
                }
            }
        }
    }
}

#[test]
fn inferred_array_forwarded_variant_constraints() {
    for path in [
        "let b=pass([a])[0];",
        "let mut l=[];l=[a];let b=l[0];",
        "let mut l=[];l=pass(pass([a]));let b=l[0];",
        "let mut l=[];l.push(a);let b=l[0];",
        "let b=[a][0];",
        "let b=pass([[a]])[0][0];",
    ] {
        for consumer in [
            r#"println(format("{:.6f}",b.unwrap()));"#,
            "println(b.unwrap_or(1.0));",
            "println(b.map(|v:f64|v).unwrap());",
            r#"if let Some(y)=b{println(format("{:.6f}",y));}"#,
        ] {
            for (ty, error) in [
                ("Array", None),
                ("Array<f64>", None),
                ("Array<i64>", Some(ErrorCode::E0201)),
            ] {
                let helper = if path.contains("pass") {
                    "fn pass(v:Array)->Array{v}"
                } else {
                    ""
                };
                let src = format!(
                    "fn f(xs:{ty}){{let a=Option::Some(xs[0]);{path}{consumer}}}{helper}fn main(){{f([]);}}"
                );
                check_capabilities(&src, error);
            }
        }
    }
}

#[test]
fn call_storage_shared_transfer_destinations() {
    let call = "partial(&mut w,&mut b,&mut c);";
    let write = "defer {w.x.row[0]=42;}";
    let clear = "defer {w.x=c.x;}";
    let read = "if i==1{defer println(i);}";
    for (first, second, bad) in [
        (
            call.to_owned(),
            format!("{write}{read}{call}{clear}println(i);"),
            true,
        ),
        (
            call.to_owned(),
            format!("{clear}{read}{call}{write}println(i);"),
            false,
        ),
        (
            call.to_owned(),
            format!("{write}{{{clear}{call}}}defer println(i);"),
            false,
        ),
        (
            call.to_owned(),
            format!("{clear}{{{write}{call}}}defer println(i);"),
            true,
        ),
        (
            format!("{write}{clear}{call}"),
            format!("{read}{call}{write}println(i);"),
            false,
        ),
        (
            format!("{call}{call}"),
            format!("{clear}{read}{call}{write}{call}println(i);"),
            true,
        ),
        (call.to_owned(), format!("{write}defer {{{call}}}"), true),
        (
            call.to_owned(),
            format!("{write}{clear}defer {{{call}}}"),
            false,
        ),
        (
            call.to_owned(),
            format!("while true{{{write}defer {{{call}}}break;}}"),
            true,
        ),
        (
            call.to_owned(),
            format!("while true{{{write}{clear}defer {{{call}}}break;}}"),
            false,
        ),
    ] {
        for (left, right) in [(&first, &second), (&second, &first)] {
            for row in ["a", "[1]"] {
                let src = format!(
                    "{FIELD_PAIR}fn partial(w:&mut W,b:&mut W,c:&mut W){{w.x=b.x;let t=[1];println(t[2]);w.x=c.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{if i==0{{{left}}}else{{{right}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,0);w.x.row[0]=42;}}"
                );
                check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
            }
        }
    }
}

#[test]
fn inferred_array_forwarded_payload_chains() {
    for body in [
        "let b=pass([Option::Some(a)])[0].unwrap();",
        "let mut l=[];l=[Option::Some(a)];let b=l[0].unwrap();",
        "let b=pass([a])[0];",
    ] {
        let pass = if body.contains("pass") {
            "fn pass(v:Array)->Array{v}"
        } else {
            ""
        };
        let src = format!(
            r#"{pass}fn f(xs:Array){{let a=Option::Some(xs[0]);{body}println(format("{{:.6f}}",b.unwrap()));}}fn main(){{f([]);}}"#
        );
        check_capabilities(&src, None);
        let ambiguous = src.replace(r#"format("{:.6f}",b.unwrap())"#, "b.unwrap()");
        assert!(
            errors(&ambiguous)
                .iter()
                .any(|d| d.code == ErrorCode::E1001)
        );
    }
}

#[test]
fn inferred_array_callback_identity_context() {
    for path in [
        "a.map(|v|v)",
        "a.map(|v|{return v;})",
        "a.map(|v|{let x=v;return x;})",
        "a.map(|v|v).map(|w|w)",
        "pass([a])[0].map(|v|v)",
        "pass([a.map(|v|v)])[0]",
        "pass([a.map(|v|v)])[0].map(|x|x)",
        "a.and_then(|v|Option::Some(v))",
    ] {
        for (ty, error) in [
            ("Array", None),
            ("Array<f64>", None),
            ("Array<i64>", Some(ErrorCode::E0201)),
        ] {
            let helper = if path.contains("pass") {
                "fn pass(v:Array)->Array{v}"
            } else {
                ""
            };
            let src = format!(
                r#"{helper}fn f(xs:{ty}){{let a=Option::Some(xs[0]);let b={path};println(format("{{:.6f}}",b.unwrap()));}}fn main(){{f([]);}}"#
            );
            check_capabilities(&src, error);
        }
    }
    for body in [
        "println(a.map(|v|v).unwrap());",
        r#"println(format("{:.6f}",a.map(|v|1.0).unwrap()));"#,
    ] {
        let src = format!("fn f(xs:Array){{let a=Option::Some(xs[0]);{body}}}fn main(){{f([]);}}");
        assert!(
            errors(&src).iter().any(|e| e.code == ErrorCode::E1001),
            "{src}"
        );
    }
}

#[test]
fn call_storage_dynamic_scopes() {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for (case, pre, post) in [
        ("while", "while j==0{defer println(j);", "break;}"),
        ("range", "for k in 0..j{defer println(k);", "}"),
        ("defer", "defer {", "}"),
        ("nested", "for k in 0..j{defer {", "}}"),
        ("reverse", "defer {for k in 0..j{", "}}"),
    ] {
        let extra = format!("println(j);{post}");
        for depth in [3, 5, 7, 12, 24] {
            for arms in [2, 4, 8] {
                let defs = forwarding_layout(depth, arms, "j", "j", "", "", |arm| {
                    (pre, if arm % 2 == 0 { post } else { &extra })
                });
                for calls in [1, 2] {
                    let body = format!("s{depth}(&mut v,&mut w,0);").repeat(calls);
                    let src = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_NODES.set(0);
                    REPLAY_WRITES.set(0);
                    REPLAY_REGISTRATIONS.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&src, None);
                    let (w, n, h, v, p) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        REPLAY_REGISTRATIONS.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!("dynamic work {case} {depth} {arms} {calls} {w} {n} {h} {v} {p}");
                    let size = (1 + depth) * calls;
                    assert_eq!(w, 2 * calls, "{case} {depth} {arms}");
                    assert_eq!(h, depth * calls);
                    assert_eq!(v, 2 * (depth * arms + calls));
                    assert!(n <= 16 * size && p <= 48 * size);
                }
            }
        }
    }
}

#[test]
fn call_storage_dynamic_scope_unwind_and_order() {
    for (open, close) in [
        ("while i==0{defer println(i);", "break;}"),
        ("for k in 0..i{defer println(k);", "}"),
        ("defer {", "}"),
    ] {
        let first = format!("{open}set(&mut w,&mut b);set(&mut w,&mut c);{close}");
        for (body, bad) in [
            (
                "set(&mut w,&mut b);println([1][i]);set(&mut w,&mut c);",
                true,
            ),
            (
                "set(&mut w,&mut b);set(&mut w,&mut c);println([1][i]);",
                false,
            ),
            ("set(&mut w,&mut c);set(&mut w,&mut b);", true),
            (
                "set(&mut w,&mut b);set(&mut w,&mut c);set(&mut w,&mut b);",
                true,
            ),
            (
                "set(&mut w,&mut b);set(&mut w,&mut c);set(&mut w,&mut c);",
                false,
            ),
        ] {
            let other = format!("{open}{body}{close}");
            for (left, right) in [(&first, &other), (&other, &first)] {
                for row in ["a", "[1]"] {
                    let src = format!(
                        "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{defer {{w.x.row[0]=42;}}if i==0{{{left}}}else{{{right}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,2);}}"
                    );
                    check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
                }
            }
        }
    }
}

#[test]
fn call_storage_deferred_prefix_scaling() {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for (case, pre, suffix, end) in [
        ("inner", "defer {{defer {", "if j==0{println(j);}", "}"),
        ("inner_reg", "defer {{defer {", "defer println(j);", "}"),
        (
            "inner_loop",
            "defer {{defer {",
            "for k in 0..j{println(k);}",
            "}",
        ),
        ("branch", "defer {", "if j==0{println(j);}", "}"),
        ("register", "defer {", "defer println(j);", "}"),
        ("loop", "defer {", "for k in 0..j{println(k);}", "}"),
        (
            "combined",
            "defer {",
            "if j==0{defer println(j);}for k in 0..j{defer println(k);}",
            "}",
        ),
        ("write", "defer {", "v.row=[1];", "}"),
        ("nested", "defer {defer {", "if j==0{println(j);}", "}}"),
        (
            "child",
            "defer {if j==0{println(j);}",
            "defer println(j);",
            "}",
        ),
        ("range", "for k in 0..j{defer {", "defer println(j);", "}}"),
        (
            "reverse",
            "defer {for k in 0..j{",
            "if j==0{println(j);}",
            "}}",
        ),
    ] {
        let close = if case.starts_with("inner") { "}}" } else { "" };
        let plain = format!("{close}{end}");
        let extra = format!("{close}{suffix}{end}");
        for depth in [3, 5, 7, 12, 24] {
            for arms in [2, 4, 8] {
                let defs = forwarding_layout(depth, arms, "j", "j", "", "", |i| {
                    (pre, if i % 2 == 0 { &plain } else { &extra })
                });
                for calls in [1, 2] {
                    let body = format!("s{depth}(&mut v,&mut w,0);").repeat(calls);
                    let src = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_NODES.set(0);
                    REPLAY_WRITES.set(0);
                    REPLAY_REGISTRATIONS.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    check_capabilities(&src, None);
                    let (w, n, h, v, p) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        REPLAY_REGISTRATIONS.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    println!("prefix work {case} {depth} {arms} {calls} {w} {n} {h} {v} {p}");
                    let size = (1 + depth * arms) * calls;
                    let extra_writes = usize::from(case == "write") * depth * arms / 2;
                    assert_eq!(w, (2 + extra_writes) * calls, "{case} {depth} {arms}");
                    // A choice containing only output can reduce to a
                    // single unwind edge. Registrations around a live
                    // transfer still have to protect the original work.
                    let handlers = if case == "inner_reg" {
                        1 + arms + arms / 2
                    } else {
                        pre.matches("defer").count()
                    };
                    assert_eq!(h, handlers * depth * calls, "{case} {depth} {arms}");
                    assert!(n <= 32 * size && v <= 12 * size && p <= 120 * size);
                }
            }
        }
    }
}

#[test]
fn call_storage_deferred_prefix_destinations() {
    use super::replay::REPLAY_WRITES;
    for (first, second, bad, writes) in [
        (
            "{defer {set(&mut w,&mut c);}}",
            "{defer {set(&mut w,&mut c);}}if i==1{set(&mut w,&mut b);}",
            true,
            2,
        ),
        (
            "set(&mut w,&mut c);",
            "set(&mut w,&mut c);if i==1{set(&mut w,&mut b);}",
            true,
            2,
        ),
        (
            "set(&mut w,&mut c);",
            "set(&mut w,&mut c);defer {set(&mut w,&mut b);}defer {set(&mut w,&mut c);}",
            true,
            3,
        ),
        (
            "set(&mut w,&mut c);",
            "set(&mut w,&mut c);defer {set(&mut w,&mut c);}defer {set(&mut w,&mut b);}",
            false,
            3,
        ),
        (
            "set(&mut w,&mut c);",
            "set(&mut w,&mut c);for k in 0..i{set(&mut w,&mut b);}",
            true,
            2,
        ),
        (
            "set(&mut w,&mut c);",
            "set(&mut w,&mut b);if i==1{println(i);}",
            true,
            2,
        ),
        (
            "set(&mut w,&mut c);",
            "set(&mut w,&mut c);set(&mut w,&mut b);set(&mut w,&mut c);",
            false,
            3,
        ),
        (
            "set(&mut w,&mut b);set(&mut w,&mut c);",
            "set(&mut w,&mut b);println([0][i]);set(&mut w,&mut c);",
            true,
            2,
        ),
        (
            "set(&mut w,&mut b);set(&mut w,&mut c);",
            "set(&mut w,&mut b);set(&mut w,&mut c);println([0][i]);",
            false,
            2,
        ),
    ] {
        for (left, right) in [(first, second), (second, first)] {
            for row in ["a", "[1]"] {
                for exit in ["", "println([0][i]);"] {
                    let src = format!(
                        "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{defer {{w.x.row[0]=42;}}if i==0{{defer {{{left}}}{exit}}}else{{defer {{{right}}}{exit}}}}}fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,2);}}"
                    );
                    REPLAY_WRITES.set(0);
                    check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
                    // Include the indexed write in the outer cleanup.
                    assert_eq!(REPLAY_WRITES.get(), writes + 1, "{src}");
                }
            }
        }
    }
}

#[test]
fn call_storage_neutral_regions_across_dynamic_scopes() {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    use crate::semantic::array_method_effects::storage::FLOW_PEAK;
    let branch = "if j==0{println(j);}";
    let nested = "if j==0{for l in 0..j{defer println(l);}}";
    for (case, layout, extra) in [
        ("while", "while j==0{TAIL CALLbreak;}", branch),
        ("range", "for k in 0..j{TAIL CALL}", branch),
        ("deferred", "defer {{defer {CALL}println(j);}TAIL}", branch),
        ("around", "for k in 0..j{TAIL CALL TAIL}", branch),
        (
            "inside",
            "defer {{defer {TAIL CALL TAIL}println(j);}TAIL}",
            branch,
        ),
        (
            "jump",
            "for k in 0..j{TAIL CALL}",
            "if j==0{while k==0{println(j);break;}}",
        ),
        (
            "reader",
            "for k in 0..j{TAIL CALL TAIL}",
            "if j==0{read(j);}",
        ),
        (
            "stack",
            "for k in 0..j{TAIL CALL TAIL}",
            "defer println(j);if j==0{println(j);}",
        ),
        ("after", "for k in 0..j{CALL TAIL}", branch),
        (
            "protected",
            "while j==0{defer println(j);TAIL CALLbreak;}",
            branch,
        ),
        ("nested", "for k in 0..j{for l in 0..k{TAIL CALL}}", branch),
        ("control", "for k in 0..j{TAIL CALL}", nested),
        (
            "both",
            "while j==0{TAIL CALLbreak;}",
            "if j==0{println(j);}else{println(0);}",
        ),
        (
            "many",
            "for k in 0..j{TAIL CALL}",
            "if j==0{println(j);}if k==1{println(k);}for l in 0..k{println(l);}",
        ),
    ] {
        let alternatives = ["", extra].map(|tail| layout.replace("TAIL", tail));
        let arms_by_parity = alternatives
            .each_ref()
            .map(|arm| arm.split_once("CALL").unwrap());
        for depth in [3, 5, 7, 12, 24] {
            for arms in [2, 4, 8] {
                let defs =
                    forwarding_layout(depth, arms, "j", "j", "", "", |i| arms_by_parity[i % 2]);
                for (args, calls, code) in [
                    ("&mut v,&mut w", 1, None),
                    ("&mut v,&mut w", 2, None),
                    ("&mut a[0],&mut w", 1, Some(ErrorCode::E0301)),
                ] {
                    let body = format!("s{depth}({args},0);").repeat(calls);
                    let src = format!(
                        "fn read(j:i64){{println(j);}}{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_NODES.set(0);
                    REPLAY_WRITES.set(0);
                    REPLAY_REGISTRATIONS.set(0);
                    INSTALLATION_VISITS.set(0);
                    ACCESS_PEAK.set(0);
                    FLOW_PEAK.set(0);
                    check_capabilities(&src, code);
                    let (w, n, h, v, p) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        REPLAY_REGISTRATIONS.get(),
                        INSTALLATION_VISITS.get(),
                        ACCESS_PEAK.get(),
                    );
                    let flow = FLOW_PEAK.get();
                    println!(
                        "neutral work {case} {depth} {arms} {args} {calls} {w} {n} {h} {v} {p} {flow}"
                    );
                    let size = (1 + depth * if case == "stack" { arms } else { 1 }) * calls;
                    assert_eq!(w, 2 * calls, "{case} {depth} {arms}");
                    let handlers = if case == "stack" {
                        arms
                    } else {
                        layout.matches("defer").count()
                    };
                    assert_eq!(h, handlers * depth * calls, "{case} {depth} {arms}");
                    assert_eq!(v, 2 * (depth * arms + calls));
                    assert!(flow <= 96 * size, "{case} {depth} {arms} {flow}");
                    assert!(n <= 16 * size && p <= 64 * size, "{case} {depth} {arms}");
                }
            }
        }
    }
}

#[test]
fn call_storage_neutral_regions_keep_failure_destinations() {
    // The outer handler can observe the borrowed row only while it is
    // installed. Omitting the panic edge or moving it past the clear
    // would make the middle case unsound.
    for region in [
        "if i==1{println([0][i]);}",
        "if i==1{read(i);}",
        "if i==1{while i>0{println([0][i]);break;}}",
        "if i==1{defer println([0][i]);}",
        "if i==1{defer {println([0][i]);}}",
        "for k in 0..i{if k==0{println([0][i]);}}",
        "while i<0{println([0][i]);}",
        "if i==1{for k in 0..i{defer {println([0][i]);}}}",
    ] {
        for (position, bad) in [(0, false), (1, true), (2, false)] {
            let mut steps = vec!["set(&mut w,&mut b);", "set(&mut w,&mut c);"];
            steps.insert(position, region);
            let other = steps.join("");
            let plain = "set(&mut w,&mut b);set(&mut w,&mut c);";
            for (first, second) in [(plain, other.as_str()), (other.as_str(), plain)] {
                for row in ["a", "[1]"] {
                    let src = format!(
                        "{FIELD_PAIR}fn read(i:i64){{println([0][i]);}}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{defer {{w.x.row[0]=42;}}if i==0{{{first}}}else{{{second}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,1);}}"
                    );
                    check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
                }
            }
        }
    }
}

#[test]
fn call_storage_loop_inputs_include_enclosing_back_edges() {
    use super::replay::REPLAY_WRITES;
    // The immediate input agrees. A different update after the inner
    // loop changes the input of its next execution in the outer loop.
    for (tail, writes, borrowed) in [
        ("if i==1{println(i);}", 1, false),
        ("w.x=b.x;", 3, true),
        ("defer {w.x=b.x;}", 3, true),
        ("set(&mut w,&mut b);set(&mut w,&mut c);", 4, false),
        ("set(&mut w,&mut c);set(&mut w,&mut b);", 4, true),
    ] {
        for row in ["a", "[1]"] {
            let src = format!(
                "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{if i==0{{for k in 0..i{{for l in 0..k{{set(&mut w,&mut c);}}}}}}else{{for k in 0..i{{for l in 0..k{{defer println(l);set(&mut w,&mut c);}}{tail}}}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,2);w.x.row[0]=42;}}"
            );
            // Preserve the original source's semantics, including callers
            // whose capabilities can now be pruned after resolving loop types.
            let expected = (borrowed && row == "a").then_some(ErrorCode::E0301);
            check_capabilities(&src, expected);
            // As in the other replay-count tests, keep the caller's graph live
            // with an explicit observation before measuring ordered writes.
            let src = src.replace(
                "fn test(a:Array<i64>){",
                "fn test(a:Array<i64>){let observe=||a.len();observe();",
            );
            REPLAY_WRITES.set(0);
            check_capabilities(&src, expected);
            assert_eq!(REPLAY_WRITES.get(), writes, "{tail}");
        }
    }
}

#[test]
fn inferred_array_task_result_context() {
    for body in [
        "let t:Task<Array<i64>> = spawn id();println(t.join());",
        "let t=spawn id();select{let x=t.join()=>{let y:Array<i64> = x;println(y);}}",
    ] {
        check_capabilities(&format!("fn id()->Array{{[]}}fn main(){{{body}}}"), None);
    }
    for (prefix, result) in [
        ("", "id()"),
        ("let t=spawn id();", "t.join()"),
        ("", "join(spawn id())"),
        ("let t=spawn id();let z=t;", "join(z)"),
        ("let t=spawn id();", "t.join_result().unwrap()"),
        ("let (a,b)=join(spawn id(),spawn id());", "b"),
        ("let mut t=spawn id();t=spawn id();", "t.join()"),
    ] {
        for (ty, code) in [
            ("Array", None),
            ("Array<i64>", None),
            ("Array<bool>", Some(ErrorCode::E0201)),
        ] {
            check_capabilities(
                &format!(
                    "fn id()->{ty}{{[]}}fn main(){{{prefix}let x:Array<i64> = {result};println(x);}}"
                ),
                code,
            );
        }
        let ambiguous = format!("fn id()->Array{{[]}}fn main(){{{prefix}println({result});}}");
        assert!(
            errors(&ambiguous)
                .iter()
                .any(|e| e.code == ErrorCode::E1001),
            "{ambiguous}"
        );
        check_capabilities(
            &format!(
                "fn id()->Array{{[]}}fn main(){{let y:Array<bool> = id();{prefix}let x:Array<i64> = {result};println(x);}}"
            ),
            Some(ErrorCode::E0201),
        );
    }
}

#[test]
fn call_storage_single_execution_transfers() {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    use crate::semantic::array_method_effects::storage::FLOW_PEAK;
    for (case, left, right) in [
        ("deferred", "CALL", "defer {CALL}"),
        ("prefix", "CALL", "if j==0{println(j);}defer {CALL}"),
        (
            "loop",
            "for k in 0..j{CALL}",
            "for k in 0..j{if k==0{println(k);}defer {CALL}}",
        ),
        (
            "nested",
            "defer {CALL}",
            "defer {if j==0{println(j);}defer {CALL}}",
        ),
        ("single", "CALL", "while true{CALL break;}"),
        (
            "read",
            "CALL",
            "while true{if j==0{println(j);}CALL break;}",
        ),
        ("mixed", "defer {CALL}", "while true{defer {CALL}break;}"),
        ("double", "CALL", "defer {defer {CALL}}"),
        (
            "exits",
            "CALL",
            "while j==0{CALL if j==1{break;}else{break;}}",
        ),
        ("optional", "CALL", "for k in 0..j{CALL break;}"),
        ("guard", "CALL", "while true{if j==1{break;}CALL break;}"),
        (
            "outer",
            "for k in 0..j{CALL}",
            "for k in 0..j{while true{CALL break;}}",
        ),
        (
            "combined",
            "CALL",
            "while true{if j==1{println(j);}defer{if j==0{println(j);}CALL}if j==0{println(j);}break;}",
        ),
    ] {
        for depth in [3, 5, 7, 16] {
            for arms in [2, 4, 8] {
                for (args, calls, code, swap) in [
                    ("&mut v,&mut w", 1, None, 0),
                    ("&mut v,&mut w", 2, None, 1),
                    ("&mut a[0],&mut w", 1, Some(ErrorCode::E0301), 0),
                ] {
                    let layout = [left, right].map(|arm| arm.split_once("CALL").unwrap());
                    let defs = forwarding_layout(depth, arms, "j", "j", "", "", |i| {
                        layout[(i + swap) % 2]
                    });
                    let body = format!("s{depth}({args},0);").repeat(calls);
                    let src = format!(
                        "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_NODES.set(0);
                    REPLAY_WRITES.set(0);
                    REPLAY_REGISTRATIONS.set(0);
                    INSTALLATION_VISITS.set(0);
                    FLOW_PEAK.set(0);
                    check_capabilities(&src, code);
                    let (w, n, h, v, flow) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        REPLAY_REGISTRATIONS.get(),
                        INSTALLATION_VISITS.get(),
                        FLOW_PEAK.get(),
                    );
                    println!(
                        "single work {case} {depth} {arms} {args} {calls} {w} {n} {h} {v} {flow}"
                    );
                    let size = (1 + depth * arms) * calls;
                    assert_eq!(w, 2 * calls, "{case} {depth} {arms}");
                    assert_eq!(v, 2 * (depth * arms + calls));
                    // The nested arms factor one common outer registration.
                    let handlers = match case {
                        "nested" => 1 + arms / 2,
                        "double" | "mixed" => arms,
                        "deferred" | "prefix" | "loop" | "combined" => arms / 2,
                        _ => 0,
                    };
                    assert_eq!(h, handlers * depth * calls, "{case} {depth} {arms}");
                    assert!(
                        n <= 24 * size && flow <= 96 * size,
                        "{case} {depth} {arms} {h} {n} {flow}"
                    );
                }
            }
        }
    }
}

#[test]
fn call_storage_single_execution_keeps_changed_inputs() {
    use super::replay::REPLAY_WRITES;
    for (arm, writes, bad) in [
        ("while true{set(&mut w,&mut c);break;}", 1, false),
        (
            "while true{set(&mut w,&mut c);set(&mut w,&mut c);break;}",
            3,
            false,
        ),
        (
            "while true{set(&mut w,&mut c);set(&mut w,&mut b);break;}",
            3,
            true,
        ),
        (
            "while true{set(&mut w,&mut b);set(&mut w,&mut c);break;}",
            3,
            false,
        ),
        (
            "while i>0{set(&mut w,&mut c);if i==1{break;}continue;}",
            2,
            false,
        ),
        ("for k in 0..i{set(&mut w,&mut c);}", 2, false),
        ("for k in 0..i{set(&mut w,&mut c);w.x=b.x;}", 3, true),
        ("defer {set(&mut w,&mut b);}set(&mut w,&mut c);", 2, true),
        ("defer {set(&mut w,&mut c);}set(&mut w,&mut b);", 3, false),
    ] {
        for row in ["a", "[1]"] {
            let src = format!(
                "{FIELD_PAIR}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{if i==0{{set(&mut w,&mut c);}}else{{{arm}}}}}fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,2);w.x.row[0]=42;}}"
            );
            REPLAY_WRITES.set(0);
            check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
            assert_eq!(REPLAY_WRITES.get(), writes, "{arm}");
        }
    }
}

#[test]
fn inferred_array_context_through_composite_positions() {
    let imports = "import std::collections::Array; import std::collections::FrozenArray;";
    for (ty, expr) in [
        ("(Array<i64>,i64)", "(id(),1)"),
        ("(i64,Array<i64>)", "(1,id())"),
        ("(Array<i64>,Array<i64>)", "join(spawn id(),spawn id())"),
        ("(i64,(Array<i64>,bool))", "(1,(id(),true))"),
        ("FrozenArray<i64>", "id().freeze()"),
        (
            "(FrozenArray<i64>,(i64,Array<i64>))",
            "(id().freeze(),(2,id()))",
        ),
        ("Array<(i64,Array<i64>)>", "[(2,id())]"),
        ("Option<(Array<i64>,bool)>", "Some((id(),false))"),
        ("FrozenArray<Array<i64>>", "[id()].freeze()"),
    ] {
        for ret in ["Array", "Array<i64>", "Array<bool>"] {
            let src = format!("{imports}fn id()->{ret}{{[]}}fn main(){{let x:{ty} = {expr};}}");
            let ds = check_imports(&src);
            if ret == "Array<bool>" {
                assert!(
                    !ds.is_empty() && ds.iter().all(|d| d.code == ErrorCode::E0201),
                    "{src} {ds:?}"
                );
            } else {
                assert!(ds.is_empty(), "{src} {ds:?}");
            }
        }
        let src = format!("{imports}fn id()->Array{{[]}}fn main(){{let x={expr};}}");
        assert!(
            check_imports(&src)
                .iter()
                .any(|e| e.code == ErrorCode::E1001),
            "{src}"
        );
    }
    for body in [
        "let mut pair=(id(),1);pair=([1],2);",
        "let mut pair=([1],2);pair=(id(),1);",
        "let x:(bool,(Array<i64>,Array<i64>)) = (true,join(spawn id(),spawn id()));",
        "let x:Array<(Array<i64>,i64)> = [];x.push((id(),1));",
        "let x:Result<(Array<i64>,bool),String> = Ok((id(),true));",
    ] {
        for (ret, code) in [
            ("Array", None),
            ("Array<i64>", None),
            ("Array<bool>", Some(ErrorCode::E0201)),
        ] {
            check_capabilities(&format!("fn id()->{ret}{{[]}}fn main(){{{body}}}"), code);
        }
    }
    for expr in ["(first(),second())", "join(spawn first(),spawn second())"] {
        for second in ["second", "first"] {
            let expr = expr.replace("second", second);
            let decl = if second == "second" {
                "fn second()->Array{[]}"
            } else {
                ""
            };
            let src = format!(
                "fn first()->Array{{[]}}{decl}fn main(){{let x:(Array<i64>,Array<bool>)={expr};}}"
            );
            check_capabilities(&src, (second == "first").then_some(ErrorCode::E0201));
        }
    }
}

#[test]
fn call_storage_helper_write_input_grid() {
    let helpers = "fn fresh(j:i64)->Array<i64>{[j]}fn put(x:&mut V){x.row=[1];}fn make(j:i64)->Array<i64>{fresh(j)}fn either(j:i64)->Array<i64>{j==1?[j]:[0]}fn indirect(x:&mut V){put(&mut x);}fn inside(v:V){let mut x=new V(v.row,[]);put(&mut x);}fn install(x:&mut V,v:&mut V){x.row=v.row;}fn boxed(x:V)->V{new V(x.row,[])}fn same(x:V)->V{x}fn rows(w:V)->Array<Array<i64>>{[w.row]}";
    check_write_inputs(
        helpers,
        &[
            ("fresh", "CALL", "let x=fresh(j);x[0]=j;CALL"),
            ("put", "CALL", "let mut x=new V(w.row,[]);put(&mut x);CALL"),
            ("inline", "CALL", "let mut x=new V(w.row,[]);x.row=[1];CALL"),
            ("fresh_push", "CALL", "fresh(j).push(j);CALL"),
            ("fresh_chain", "CALL", "let x=make(j);x[0]=j;CALL"),
            ("fresh_cond", "CALL", "let x=either(j);x[0]=j;CALL"),
            (
                "put_chain",
                "CALL",
                "let mut x=new V(w.row,[]);indirect(&mut x);CALL",
            ),
            ("private", "CALL", "inside(w);CALL"),
            (
                "put_two",
                "CALL",
                "let mut x=new V(w.row,[]);install(&mut x,&mut v);CALL",
            ),
            (
                "fresh_object",
                "CALL",
                "let mut boxed=boxed(w);put(&mut boxed);CALL",
            ),
            (
                "put_both",
                "CALL",
                "let mut x=new V(w.row,[]);put(&mut x);put(&mut x);CALL",
            ),
            (
                "put_live",
                "CALL",
                "let mut x=new V(w.row,[]);put(&mut x);println(x.row);CALL",
            ),
            (
                "put_exit",
                "CALL",
                "let mut x=new V(w.row,[]);defer {put(&mut x);}CALL",
            ),
            (
                "put_arg",
                "CALL",
                "let mut x=new V(w.row,[]);let mut selected=same(x);put(&mut selected);CALL",
            ),
            ("fresh_rows", "CALL", "let x=rows(w);x[0]=v.row;CALL"),
            (
                "put_selected",
                "CALL",
                "let mut x=[new V(w.row,[])];put(&mut x[0]);CALL",
            ),
        ],
    );
}

#[test]
fn call_storage_selected_write_input_grid() {
    let helpers = "fn put(x:&mut V){x.row=[1];}
        fn nested(j:i64)->Array<Array<i64>>{[[j]]}
        fn first(x:Array<Array<i64>>)->Array<i64>{x[0]}
        fn choose(x:Array<i64>,y:Array<i64>,j:i64)->Array<i64>{j==0?x:y}
        fn editv(x:&mut V){x.row[0]=1;}
        fn relay(x:&mut V){editv(&mut x);}
        fn assign(x:&mut V,y:&mut V){x.row=y.row;}
        fn relay_nested(j:i64)->Array<Array<i64>>{nested(j)}
        fn deep(j:i64)->Array<Array<Array<i64>>>{[nested(j)]}
        fn both(x:&mut V){put(&mut x);editv(&mut x);}";
    check_write_inputs(
        helpers,
        &[
            (
                "select_nested",
                "CALL",
                "let mut x=nested(j);x[0][0]=j;CALL",
            ),
            ("select_literal", "CALL", "let mut x=[[j]];x[0][0]=j;CALL"),
            ("select_first", "CALL", "let mut x=[[j]];first(x)[0]=j;CALL"),
            (
                "select_choose",
                "CALL",
                "let mut x=choose([j],[1],j);x[0]=j;CALL",
            ),
            (
                "select_edit",
                "CALL",
                "let mut x=new V([j],[]);editv(&mut x);CALL",
            ),
            (
                "select_inline",
                "CALL",
                "let mut x=new V([j],[]);x.row[0]=1;CALL",
            ),
            (
                "select_installed",
                "CALL",
                "let mut x=new V([j],[]);put(&mut x);x.row[0]=j;CALL",
            ),
            ("select_composed", "CALL", "first(nested(j))[0]=j;CALL"),
            (
                "select_relay",
                "CALL",
                "let mut x=new V([j],[]);relay(&mut x);CALL",
            ),
            (
                "select_putedit",
                "CALL",
                "let mut x=new V([j],[]);put(&mut x);editv(&mut x);CALL",
            ),
            (
                "select_putarg",
                "CALL",
                "let mut x=new V([j],[]);let mut value=new V([1],[]);assign(&mut x,&mut value);x.row[0]=j;CALL",
            ),
            (
                "select_choosechild",
                "CALL",
                "first([choose([1],[2],j)])[0]=j;CALL",
            ),
            (
                "select_nestedpass",
                "CALL",
                "let mut x=relay_nested(j);x[0][0]=j;CALL",
            ),
            ("select_deep", "CALL", "let mut x=deep(j);x[0][0][0]=j;CALL"),
            (
                "select_both",
                "CALL",
                "let mut x=new V([j],[]);both(&mut x);CALL",
            ),
            (
                "select_edited",
                "CALL",
                "let mut x=new V([j],[]);editv(&mut x);x.row[0]=j;CALL",
            ),
        ],
    );
}

#[test]
fn call_storage_write_input_grid() {
    check_write_inputs(
        "",
        &[
            ("field", "v.row=w.row;CALL", "v.row=w.row;CALL"),
            ("index", "v.row[0]=0;CALL", "v.row[0]=0;CALL"),
            ("nestedlocal", "CALL", "let x=[[1]];x[0][0]=0;CALL"),
            ("projected", "CALL", "let x=new V([1],[]);x.row[0]=0;CALL"),
            ("update", "CALL", "let x=[1];x[0]=x[0]+1;CALL"),
            (
                "alias",
                "CALL",
                "let x=[1];let y=x;y[0]=2;println(x[0]);CALL",
            ),
            ("control", "CALL", "if j==0{let x=[1];x[0]=0;}CALL"),
            ("push", "CALL", "let x=[1];x.push(0);CALL"),
            ("scalar", "CALL", "let x=[j];x[0]=j;CALL"),
            ("replace", "CALL", "let x=[w.row];x[0]=v.row;CALL"),
            ("append", "CALL", "let x=[w.row];x.push(v.row);CALL"),
            ("read_replace", "CALL", "let x=[1];x[0]=identity(j);CALL"),
            ("read_append", "CALL", "let x=[1];x.push(identity(j));CALL"),
            ("direct", "CALL", "let x=[1];x.push(j);CALL"),
            ("holder", "CALL", "let x=[w];let y=x;y[0]=v;CALL"),
            (
                "nested_holder",
                "CALL",
                "let x=[[w.row]];x[0].push(v.row);CALL",
            ),
            (
                "read_nested",
                "CALL",
                "let x=[j];x.push(identity(identity(j)));CALL",
            ),
            (
                "read_arg",
                "CALL",
                "let x=[j];x.push(identity(v.row[0]));CALL",
            ),
            (
                "siblings",
                "CALL",
                "let r=[1];let x=[w.row];x.push(r);r[0]=j;CALL",
            ),
            (
                "literal_siblings",
                "CALL",
                "let r=[1];let x=[w.row,r];r[0]=j;CALL",
            ),
            (
                "row_helper",
                "CALL",
                "let x=[w.row];x.push(pass(v.row));CALL",
            ),
            (
                "arg_reader",
                "CALL",
                "let x=[w.row];x.push(v.row);println(size(x));CALL",
            ),
            (
                "row_receiver",
                "CALL",
                "let x=[w.row];pass_rows(x).push(v.row);CALL",
            ),
            (
                "row_object",
                "CALL",
                "let x=new V(w.row,[]);x.row=v.row;CALL",
            ),
            (
                "joined_holder",
                "CALL",
                "let x=[v.row];let y=true?x:x;y[0]=w.row;CALL",
            ),
            ("local", "CALL", "let x=[1];x[0]=0;CALL"),
            (
                "localboth",
                "let x=[1];x[0]=0;CALL",
                "let x=[1];x[0]=0;CALL",
            ),
            (
                "seq",
                "v.row=w.row;v.row=w.row;CALL",
                "v.row=w.row;v.row=w.row;CALL",
            ),
            ("wrapped", "v.row=w.row;CALL", "v.row=w.row;defer {CALL}"),
            ("localfield", "CALL", "let x=new V([1],[]);x.row=[0];CALL"),
            (
                "combined",
                "v.row=w.row;CALL",
                "let x=[1];x[0]=0;v.row=w.row;CALL",
            ),
        ],
    );
}

fn check_write_inputs(helpers: &str, cases: &[(&str, &str, &str)]) {
    use super::replay::{REPLAY_NODES, REPLAY_REGISTRATIONS, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    use crate::semantic::array_method_effects::storage::FLOW_PEAK;
    for &(case, left, right) in cases {
        for depth in [3, 5, 7, 16] {
            for arms in [2, 4, 8] {
                for calls in [1, 2] {
                    let layout = [left, right].map(|arm| arm.split_once("CALL").unwrap());
                    let defs = forwarding_layout(depth, arms, "j", "j", "", "", |i| {
                        layout[(i + calls + 1) % 2]
                    });
                    let body = format!("s{depth}(&mut v,&mut w,0);").repeat(calls);
                    let readers = "fn pass(x:Array<i64>)->Array<i64>{x}fn pass_rows(x:Array<Array<i64>>)->Array<Array<i64>>{x}fn size(x:Array<Array<i64>>)->i64{x.len()}";
                    let src = format!(
                        "{defs}{readers}{helpers}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    );
                    REPLAY_NODES.set(0);
                    REPLAY_WRITES.set(0);
                    REPLAY_REGISTRATIONS.set(0);
                    INSTALLATION_VISITS.set(0);
                    FLOW_PEAK.set(0);
                    check_capabilities(&src, None);
                    let (w, n, h, v, flow) = (
                        REPLAY_WRITES.get(),
                        REPLAY_NODES.get(),
                        REPLAY_REGISTRATIONS.get(),
                        INSTALLATION_VISITS.get(),
                        FLOW_PEAK.get(),
                    );
                    println!("write input {case} {depth} {arms} {calls} {w} {n} {h} {v} {flow}");
                    let size = (1 + depth * arms) * calls;
                    let per_layer = match case {
                        "field" | "index" | "private" => 1,
                        "seq" => 2,
                        "wrapped" | "localboth" | "siblings" | "put_both" | "select_installed"
                        | "select_putedit" | "select_putarg" | "select_both" | "select_edited" => {
                            arms
                        }
                        "combined" => arms + arms / 2,
                        _ => arms / 2,
                    };
                    assert_eq!(w, (2 + per_layer * depth) * calls, "{case} {depth} {arms}");
                    assert_eq!(
                        h,
                        if matches!(case, "wrapped" | "put_exit") {
                            depth * arms / 2 * calls
                        } else {
                            0
                        }
                    );
                    assert!(
                        n <= 32 * size && flow <= 128 * size && v <= 16 * size,
                        "{case} {depth} {arms} {w} {n} {h} {v} {flow}"
                    );
                }
            }
        }
    }
}

#[test]
fn call_storage_write_inputs_keep_real_differences() {
    use super::replay::REPLAY_WRITES;
    for (left, right, writes, bad) in [
        ("w.x=c.x;", "w.x=c.x;", 2, false),
        ("assign(&mut w,&mut c);", "assign(&mut w,&mut b);", 4, true),
        ("assign(&mut w,&mut c);", "w.x=b.x;", 4, true),
        ("assign(&mut w,&mut c);", "w.x=c.x;", 3, false),
        ("w.x=pass(c.x);", "w.x=pass(b.x);", 4, true),
        ("w.x.row[0]=c.x.row[0];", "w.x.row[0]=c.x.row[1];", 4, false),
        ("w.x.row[0]=id(i);", "w.x.row[0]=id(i+1);", 4, false),
        ("w.x.row[0]=id(i);", "w.x.row[0]=adjust(i);", 4, false),
        ("w.x.row[0]=id(i);", "w.x.row[0]=id(i);", 2, false),
        ("w.x.row[0]=id(i);", "w.x.row[0]=id(id(i));", 2, false),
        ("w.x.row[0]=id(0);", "w.x.row[0]=id(1);", 4, false),
        (
            "w.x.row[0]=id(i);",
            "w.x.row[0]=id(change(&mut w,&mut b));",
            5,
            true,
        ),
        ("w.x=c.x;", "w.x=b.x;", 4, true),
        ("w.x=c.x;w.x=b.x;", "w.x=b.x;w.x=c.x;", 6, true),
        ("w.x=b.x;w.x=c.x;", "w.x=b.x;w.x=c.x;", 3, false),
        ("w.x=new V([1]);", "w.x=new V([1]);", 4, false),
        ("w.x.row[0]=0;", "w.x.row[0]=1;", 4, false),
        ("w.x.row.push(0);", "w.x.row.push(0);", 2, false),
        ("w.x.row.push(0);", "w.x.row.push(1);", 4, false),
        ("w.x.row.push(0);", "w.x.row.fill(0);", 4, false),
        ("w.x.row.swap(0,1);", "w.x.row.swap(1,0);", 4, false),
        ("w.x.row[0]=0;", "w.x.row[1]=0;", 4, false),
        ("", "let vs=[w];vs[0].x=b.x;", 3, true),
        ("", "let x=new W(c.x);w.x=x.x;x.x=b.x;", 4, false),
    ] {
        for row in ["a", "[1]"] {
            let src = format!(
                "{FIELD_PAIR}fn assign(w:&mut W,b:&mut W){{w.x=b.x;}}fn pass(v:V)->V{{v}}fn id(i:i64)->i64{{i}}fn adjust(i:i64)->i64{{id(i+1)}}fn change(w:&mut W,b:&mut W)->i64{{w.x=b.x;return 1;}}fn touch(w:&mut W){{w.x.row[0]=42;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{w.x.row=[0,1];if i==0{{{left}touch(&mut w);}}else{{{right}touch(&mut w);}}}}fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,2);}}"
            );
            REPLAY_WRITES.set(0);
            check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
            // The common row installation enables ordered replay even
            // when both arms only store scalar elements.
            assert_eq!(REPLAY_WRITES.get(), writes + 1, "{src}");
        }
    }
}

#[test]
fn call_storage_write_inputs_keep_binding_versions() {
    use super::replay::REPLAY_WRITES;
    for (value, writes) in [("0", 2), ("1", 4)] {
        let src = format!(
            "class V{{pub row:Array<i64>;}}class W{{pub vs:Array<V>;}}fn edit(v:&mut V){{v.row=[42];}}fn act(w:&mut W,j:i64){{let mut k=j;if j==0{{k=0;edit(&mut w.vs[k]);}}else{{k={value};edit(&mut w.vs[k]);}}}}fn test(a:Array<V>){{let mut w=new W([a[0],new V([0])]);act(&mut w,1);}}"
        );
        REPLAY_WRITES.set(0);
        check_capabilities(&src, Some(ErrorCode::E0301));
        assert_eq!(REPLAY_WRITES.get(), writes, "{src}");
    }
}

#[test]
fn call_storage_local_destinations_preserve_observable_writes() {
    use super::replay::REPLAY_WRITES;
    for (prefix, writes, changed) in [
        ("let mut x=[w];x[0]=b;", 2, false),
        ("let mut x=[w];x.push(b);", 2, false),
        ("let mut x=[w];x[0].x=b.x;", 3, true),
        ("let mut x=[c];x[0]=w;x[0].x=b.x;", 4, true),
        ("let mut x=[c];x.push(w);x[1].x=b.x;", 4, true),
        ("let mut x=[[w]];x[0][0].x=b.x;", 3, true),
        ("let mut x=[w];let y=rows(&mut x);y[0]=b;", 2, false),
        ("let mut x=[w];let y=rows(&mut x);y[0].x=b.x;", 3, true),
        ("let mut x=[0];x[0]=read(set(&mut w,&mut b));", 4, true),
        ("let mut x=[0];x.push(read(set(&mut w,&mut b)));", 4, true),
    ] {
        for row in ["a", "[1]"] {
            let src = format!(
                "{FIELD_PAIR}fn touch(w:&mut W){{w.x.row[0]=42;}}fn rows(x:&mut Array<W>)->Array<W>{{x}}fn read(j:i64)->i64{{j}}fn set(w:&mut W,b:&mut W)->i64{{w.x=b.x;return 1;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{if i==0{{touch(&mut w);}}else{{{prefix}touch(&mut w);}}}}fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,2);}}"
            );
            REPLAY_WRITES.set(0);
            check_capabilities(&src, (changed && row == "a").then_some(ErrorCode::E0301));
            assert_eq!(REPLAY_WRITES.get(), writes, "{src}");
        }
    }
}

#[test]
fn call_storage_local_destinations_preserve_reader_unwind() {
    for store in ["x.push(read(i));", "x[0]=read(i);"] {
        for (position, bad) in [(0, false), (1, true), (2, false)] {
            let mut steps = vec!["set(&mut w,&mut b);", "set(&mut w,&mut c);"];
            steps.insert(position, store);
            let other = steps.join("");
            for row in ["a", "[1]"] {
                let src = format!(
                    "{FIELD_PAIR}fn read(i:i64)->i64{{[0][i]}}fn set(w:&mut W,b:&mut W){{w.x=b.x;}}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{let mut x=[0];defer {{w.x.row[0]=42;}}if i==0{{set(&mut w,&mut b);set(&mut w,&mut c);}}else{{{other}}}}}fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,1);}}"
                );
                check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
            }
        }
    }
}

#[test]
fn call_storage_helper_destinations_preserve_visible_aliases() {
    use super::replay::REPLAY_WRITES;
    for (prefix, writes, changed) in [
        ("let mut x=wrap(&mut w);x[0]=b;", 2, false),
        ("let mut x=wrap(&mut w);x[0].x=b.x;", 3, true),
        ("let mut x=wrap(&mut w);set(&mut x[0],&mut b);", 3, true),
        ("let mut x=copy(&mut w);set(&mut x,&mut b);", 2, false),
        ("let mut x=choose(&mut w,i);set(&mut x,&mut b);", 3, true),
        (
            "let mut x=copy(&mut w);set(&mut x,&mut b);w.x=x.x;",
            4,
            true,
        ),
        (
            "let mut x=copy(&mut w);set(&mut x,&mut b);x.x.row[0]=1;",
            4,
            true,
        ),
        (
            "let mut x=copy(&mut w);let mut result=mutate(&mut w,&mut b);set(&mut x,&mut result);",
            4,
            true,
        ),
        (
            "let mut x=copy(&mut w);both(&mut x,&mut w,&mut b);",
            4,
            true,
        ),
        (
            "let mut x=copy(&mut w);let mut same=x;both(&mut x,&mut same,&mut b);",
            3,
            false,
        ),
        (
            "let mut x=copy(&mut w);set(&mut x,&mut b);set(&mut w,&mut x);",
            4,
            true,
        ),
        (
            "let mut x=copy(&mut w);let mut y=copy(&mut w);set(&mut x,&mut b);set(&mut w,&mut y);",
            4,
            false,
        ),
    ] {
        for row in ["a", "[1]"] {
            let src = format!(
                "{FIELD_PAIR}
            fn touch(w:&mut W){{w.x.row[0]=42;}}
            fn wrap(w:&mut W)->Array<W>{{[w]}}
            fn copy(w:&mut W)->W{{new W(w.x)}}
            fn choose(w:&mut W,i:i64)->W{{i==0?copy(&mut w):w}}
            fn set(w:&mut W,b:&mut W){{w.x=b.x;}}
            fn mutate(w:&mut W,b:&mut W)->W{{w.x=b.x;return b;}}
            fn both(x:&mut W,y:&mut W,b:&mut W){{set(&mut x,&mut b);set(&mut y,&mut b);}}
            fn act(w:&mut W,b:&mut W,i:i64){{if i==0{{touch(&mut w);}}else{{{prefix}touch(&mut w);}}}}
            fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,2);}}"
            );
            REPLAY_WRITES.set(0);
            check_capabilities(&src, (changed && row == "a").then_some(ErrorCode::E0301));
            assert_eq!(REPLAY_WRITES.get(), writes, "{prefix} {row}");
        }
    }
}

#[test]
fn call_storage_helper_destinations_preserve_writer_unwind() {
    for (receiver, borrows) in [("w", true), ("x", false)] {
        for row in ["a", "[1]"] {
            let src=format!("{FIELD_PAIR}
            fn change(w:&mut W,b:&mut W,c:&mut W,i:i64){{w.x=b.x;println([1][i]);w.x=c.x;}}
            fn touch(w:&mut W){{w.x.row[0]=42;}}
            fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{let mut x=new W(c.x);defer {{touch(&mut w);}}if i==0{{touch(&mut w);}}else{{change(&mut {receiver},&mut b,&mut c,i);touch(&mut w);}}}}
            fn test(a:Array<i64>){{{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,2);}}");
            check_capabilities(&src, (borrows && row == "a").then_some(ErrorCode::E0301));
        }
    }
}
#[test]
fn call_storage_selected_destinations_keep_observable_alternatives() {
    use super::replay::REPLAY_WRITES;
    // Each arm still invokes touch. Only a private prefix can share its
    // incoming memory with the first arm. Check both clean and borrowed rows.
    for (prefix, writes, borrowed) in [
        ("let x=wrap(b);x[0][0]=1;", 3, true),
        ("let x=[b.x.row];first(x)[0]=1;", 3, true),
        ("let x=pick([1],b.x.row,i);x[0]=1;", 3, true),
        ("let x=pick(b.x.row,[1],i);x[0]=1;", 3, true),
        ("let x=pick([1],[2],i);x[0]=1;", 2, false),
        ("let mut x=new V(b.x.row);edit(&mut x);", 3, true),
        ("let mut x=new V([1]);edit(&mut x);", 2, false),
        ("let mut x=new V(b.x.row);forward(&mut x);", 3, true),
        ("let mut x=new V([1]);forward(&mut x);", 2, false),
        (
            "let mut x=new V([1]);install(&mut x,&mut b.x);x.row[0]=1;",
            4,
            true,
        ),
        (
            "let mut x=new V([1]);install(&mut x,&mut b.x);edit(&mut x);",
            4,
            true,
        ),
        (
            "let mut x=new V([1]);let mut value=new V([2]);install(&mut x,&mut value);edit(&mut x);",
            3,
            false,
        ),
        (
            "let mut x=new V([1]);install(&mut x,&mut b.x);w.x=x;",
            4,
            true,
        ),
        ("let mut x=new V([1]);install(&mut x,&mut b.x);", 2, false),
        (
            "let mut x=new V([1]);let mut value=change(&mut w,&mut b);install(&mut x,&mut value);",
            4,
            true,
        ),
        ("edit(&mut w.x);", 3, false),
    ] {
        for row in ["a", "[1]"] {
            let src = format!(
                "{FIELD_PAIR}
                fn wrap(b:W)->Array<Array<i64>>{{[b.x.row]}}
                fn first(x:Array<Array<i64>>)->Array<i64>{{x[0]}}
                fn pick(x:Array<i64>,y:Array<i64>,i:i64)->Array<i64>{{i==0?x:y}}
                fn edit(x:&mut V){{x.row[0]=1;}}
                fn forward(x:&mut V){{edit(&mut x);}}
                fn install(x:&mut V,y:&mut V){{x.row=y.row;}}
                fn change(w:&mut W,b:&mut W)->V{{w.x=b.x;return b.x;}}
                fn touch(w:&mut W){{w.x.row[0]=42;}}
                fn act(w:&mut W,b:&mut W,i:i64){{w.x.row=[0];if i==0{{touch(&mut w);}}else{{{prefix}touch(&mut w);}}}}
                fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,2);}}"
            );
            REPLAY_WRITES.set(0);
            check_capabilities(&src, (borrowed && row == "a").then_some(ErrorCode::E0301));
            assert_eq!(REPLAY_WRITES.get(), writes + 1, "{prefix} {row}");
        }
    }
}

#[test]
fn call_storage_writer_bindings_share_projection_only() {
    use super::replay::{REPLAY_WRITES, SERIAL_WRITES};
    use crate::semantic::array_method_effects::returns::{PROJECTED_STORES, WRITER_VISITS};
    for depth in [3, 5, 7] {
        for (setup, arg, result) in [
            ("", "x", ""),
            ("", "x", "x"),
            ("", "nested_writer", "x"),
            ("", "same(x)", ""),
            ("", "same(x)", "x"),
            ("", "same(same(x))", "x"),
            ("", "x", "new V([1],[])"),
            ("", "same(x)", "new V([1],[])"),
            ("", "true?x:x", ""),
            ("", "[x][0]", ""),
            ("", "forward(x)", "x"),
            ("", "wrapped(x).children[0]", ""),
            ("", "pick(x,x)", ""),
            ("let h=[x];", "h[0]", ""),
            ("let h=[x];", "h[0]", "same(x)"),
            ("let h=[x];", "same(h[0])", ""),
            ("let h=[x];", "first(h)", ""),
            ("let h=[[x]];", "h[0][0]", ""),
            ("let h=[[x]];", "read(h)", ""),
            ("let h=[[x]];", "nested_writer", "read(h)"),
            ("let h=[x];", "(x.row[0]==0?h:h)[0]", ""),
            ("let h=[x];", "first(pass(h))", ""),
            ("let h=[x];", "nested_writer", "first(h)"),
            ("let h=wrapped(x);", "first(h.children)", ""),
            ("let h=[x];", "pass(h)[0]", ""),
            ("let h=wrapped(x);", "h.children[0]", ""),
            ("let h=wrapped(x);", "h.children[0]", "h.children[0]"),
            ("", "nested_writer", "same(x)"),
            ("", "nested_writer", "[x][0]"),
            ("", "nested_writer", "same([same(x)][0])"),
            ("", "nested_writer", "wrapped(x).children[0]"),
            ("", "nested_writer", "pick(x,x)"),
            ("", "nested_writer", "x.row[0]==0?x:same(x)"),
            ("let h=[x];", "nested_writer", "h[0]"),
            ("", "both([x],[x])", ""),
            ("", "nested_writer", "both([x],[x])"),
            ("", "nested_writer", "(x.row[0]==1?[x]:[x])[0]"),
            ("", "(x.row[0]==1?[x]:[x])[0]", ""),
            ("", "deep([[x]],[[x]])", ""),
            ("", "nested_writer", "(x.row[0]==1?[[x]]:[[x]])[0][0]"),
            ("", "nested_writer", "choose(x,[x])"),
        ] {
            let prefix = format!("let mut x=new V([0],[]);z{depth}(&mut x);");
            let mut src = forwarding_layout(1, 2, "j", "j", "", "", |i| {
                if i == 0 { ("", "") } else { (&prefix, "") }
            });
            src.push_str(
                "fn same(x:V)->V{x}fn forward(x:V)->V{same(x)}
                fn first(h:Array<V>)->V{h[0]}
                fn pass(h:Array<V>)->Array<V>{h}
                fn read(h:Array<Array<V>>)->V{h[0][0]}
                fn both(a:Array<V>,b:Array<V>)->V{a.len()==1?a[0]:b[0]}
                fn deep(a:Array<Array<V>>,b:Array<Array<V>>)->V{a.len()==1?a[0][0]:b[0][0]}
                fn choose(x:V,a:Array<V>)->V{a.len()==1?a[0]:x}
                fn wrapped(x:V)->V{new V([1],[x])}
                fn pick(x:V,y:V)->V{x.row[0]==1?x:y}
                fn test(a:&mut V,b:&mut V,readonly:Array<i64>){let observe=||readonly.len();observe();s1(&mut a,&mut b,0);}",
            );
            for i in 0..=depth {
                let signature = if result.is_empty() { "" } else { "->V" };
                let body = if i == 0 {
                    "x.row=[0];".into()
                } else if arg == "nested_writer" {
                    format!("let mut inner=z{0}(&mut x);z{0}(&mut inner);", i - 1)
                } else {
                    format!("{{let mut selected={arg};z{}(&mut selected);}}", i - 1).repeat(2)
                };
                src.push_str(&format!(
                    "fn z{i}(x:&mut V){signature}{{{setup}{body}{result}}}"
                ));
            }
            WRITER_VISITS.set(0);
            PROJECTED_STORES.set(0);
            REPLAY_WRITES.set(0);
            SERIAL_WRITES.set(0);
            check_capabilities(&src, None);
            println!(
                "projection writer {setup} {arg} {result} {depth}: writes={} visits={} projected={} serial={}",
                REPLAY_WRITES.get(),
                WRITER_VISITS.get(),
                PROJECTED_STORES.get(),
                SERIAL_WRITES.get()
            );
            // Both serial sites and the two continuation stores remain.
            // Equivalent exclusive continuations can share their stores;
            // retained result bindings may need the original six visits.
            // Keep the original ceiling and check serial multiplicity exactly.
            assert!(
                (4..=6).contains(&REPLAY_WRITES.get()),
                "{setup} {arg} {result} {depth}"
            );
            assert_eq!(
                (
                    WRITER_VISITS.get(),
                    PROJECTED_STORES.get(),
                    SERIAL_WRITES.get()
                ),
                (2 * depth + 1, 1, 2 + (1 << depth)),
                "{setup} {arg} {result} {depth}"
            );
        }
    }
}

#[test]
fn call_storage_writer_bindings_keep_visible_destinations() {
    use super::replay::REPLAY_WRITES;
    for (body, visible) in [
        (
            "{let mut selected=same(x);edit(&mut selected);}{let mut selected=same(x);edit(&mut selected);}",
            false,
        ),
        (
            "{let mut selected=same(x);edit(&mut selected);}{let mut selected=same(y);edit(&mut selected);}",
            true,
        ),
        (
            "{let mut selected=same(y);edit(&mut selected);}{let mut selected=same(x);edit(&mut selected);}",
            true,
        ),
        (
            "{let mut selected=same(x);edit(&mut selected);}{let mut selected=pick(x,y,i);edit(&mut selected);}",
            true,
        ),
        (
            "let h=[x];{let mut selected=h[0];edit(&mut selected);}h[0]=y;{let mut selected=h[0];edit(&mut selected);}",
            true,
        ),
        (
            "let h=[x];{let mut selected=h[0];edit(&mut selected);}h[0]=new V([1]);{let mut selected=h[0];edit(&mut selected);}",
            false,
        ),
        (
            "{let mut selected=same(x);edit(&mut selected);}{let mut selected=second(x,y);edit(&mut selected);}",
            true,
        ),
        (
            "{let mut selected=x;edit(&mut selected);}{let mut selected=project([x],[x],i);edit(&mut selected);}",
            false,
        ),
        (
            "{let mut selected=x;edit(&mut selected);}{let mut selected=project([x],[y],i);edit(&mut selected);}",
            true,
        ),
        (
            "{let mut selected=x;edit(&mut selected);}{let mut selected=(i==0?[x]:[y])[0];edit(&mut selected);}",
            true,
        ),
        (
            "{let mut selected=x;edit(&mut selected);}{let mut selected=(i==0?[x]:[x])[0];edit(&mut selected);}",
            false,
        ),
    ] {
        for row in ["a", "[1]"] {
            let src = format!(
                "{FIELD_PAIR}
                fn same(x:V)->V{{x}}
                fn pick(x:V,y:V,i:i64)->V{{i==0?x:y}}
                fn second(x:V,y:V)->V{{y}}
                fn project(a:Array<V>,b:Array<V>,i:i64)->V{{i==0?a[0]:b[0]}}
                fn edit(x:&mut V)->V{{x.row[0]=3;x}}
                fn both(x:&mut V,y:&mut V,i:i64){{{body}}}
                fn touch(w:&mut W){{w.x.row[0]=42;}}
                fn act(w:&mut W,b:&mut W,i:i64){{w.x.row=[0];if i==0{{touch(&mut w);}}else{{let mut local=new V([0]);both(&mut local,&mut b.x,i);touch(&mut w);}}}}
                fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,2);}}"
            );
            REPLAY_WRITES.set(0);
            check_capabilities(&src, (visible && row == "a").then_some(ErrorCode::E0301));
            let extra = usize::from(body.contains("h[0]="));
            assert_eq!(
                REPLAY_WRITES.get(),
                4 + usize::from(visible) + extra,
                "{body} {row}"
            );
        }
    }
}

#[test]
fn call_storage_writer_origins_preserve_replacement_through_aliases() {
    use super::replay::REPLAY_WRITES;
    for (setup, before, store, after) in [
        ("let h=[x];", "h[0]", "let a=h;a[0]=y;", "h[0]"),
        ("let h=[x];", "h[0]", "pass(h)[0]=y;", "first(h)"),
        ("let h=[[x]];", "h[0][0]", "pass(h[0])[0]=y;", "h[0][0]"),
        ("let mut h=new W(x);", "h.x", "swap(&mut h,&mut y);", "h.x"),
        ("let mut h=new W(x);", "h.x", "let a=h;a.x=y;", "h.x"),
        ("", "x", "", "replace(&mut x,&mut y)"),
    ] {
        for row in ["a", "[1]"] {
            let src = format!(
                "{FIELD_PAIR}
                fn pass(h:Array<V>)->Array<V>{{h}}
                fn first(h:Array<V>)->V{{h[0]}}
                fn swap(w:&mut W,y:&mut V){{w.x=y;}}
                fn replace(x:&mut V,y:&mut V)->V{{let h=[x];pass(h)[0]=y;h[0]}}
                fn edit(x:&mut V)->V{{x.row[0]=3;x}}
                fn both(x:&mut V,y:&mut V){{{setup}let mut before={before};edit(&mut before);{store}let mut after={after};edit(&mut after);}}
                fn touch(w:&mut W){{w.x.row[0]=42;}}
                fn act(w:&mut W,b:&mut W,i:i64){{w.x.row=[0];if i==0{{touch(&mut w);}}else{{let mut fresh=new V([0]);both(&mut fresh,&mut b.x);touch(&mut w);}}}}
                fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,2);}}"
            );
            REPLAY_WRITES.set(0);
            check_capabilities(&src, (row == "a").then_some(ErrorCode::E0301));
            // A returned replacement can reuse the writer already replayed
            // for its call. Pin the work bound independently of that reuse;
            // the capability check above verifies the observable mutation.
            assert!(
                (1..=6).contains(&REPLAY_WRITES.get()),
                "{setup} {store} {after} {row}: {}",
                REPLAY_WRITES.get()
            );
        }
    }
}

#[test]
fn call_storage_equivalent_store_grid() {
    let helpers = "fn edit(x:&mut V,w:&mut V){x.row=w.row;}fn pass(a:Array<i64>)->Array<i64>{a}fn other(x:&mut V,w:&mut V){x.row=pass(w.row);}fn read(w:V)->Array<i64>{w.row}";
    check_store_grid(
        "equivalent",
        helpers,
        &[
            ("edit(&mut v,&mut w);", "edit(&mut v,&mut w);", 1),
            ("edit(&mut v,&mut w);", "v.row=w.row;", 2),
            ("edit(&mut v,&mut w);", "other(&mut v,&mut w);", 2),
            ("v.row[0]=w.row[0];", "v.row[0]=w.row[0];", 1),
            ("v.row[0]=identity(j);", "v.row[0]=identity(j);", 1),
            ("v.row=pass(w.row);", "v.row=pass(w.row);", 1),
            ("v.row=pass(pass(w.row));", "v.row=pass(pass(w.row));", 1),
            (
                "v.row[j]=identity(w.row[j]+1);",
                "v.row[j]=identity(w.row[j]+1);",
                1,
            ),
            ("v.row=read(w);", "v.row=read(w);", 1),
            ("v.row[0]=j;", "v.row[0]=identity(j);", 2),
            (
                "edit(&mut v,&mut w);edit(&mut w,&mut v);",
                "v.row=w.row;w.row=v.row;",
                4,
            ),
        ],
    );
}

#[test]
fn call_storage_ordered_store_grid() {
    let helpers = "fn idx(x:&mut V,y:&mut V){x.row[0]=y.row[0];}
        fn pair(x:&mut V,y:&mut V){x.row=y.row;y.row=x.row;}
        fn head(a:Array<i64>)->i64{a[0]}
        fn at(a:Array<i64>,i:i64)->i64{a[i]}
        fn put_at(x:&mut V,y:&mut V,i:i64){x.row[i]=y.row[i];}
        fn nested_head(x:V)->i64{head(x.row)}
        fn mixed(x:&mut V,y:&mut V){x.row=y.row;y.row[0]=x.row[0];}";
    check_store_grid(
        "ordered",
        helpers,
        &[
            ("idx(&mut v,&mut w);", "v.row[0]=w.row[0];", 2),
            ("pair(&mut v,&mut w);", "v.row=w.row;w.row=v.row;", 4),
            ("v.row[0]=head(w.row);", "v.row[0]=head(w.row);", 1),
            ("v.row[0]=head(w.row);", "v.row[0]=w.row[0];", 2),
            ("v.row[0]=at(w.row,j);", "v.row[0]=at(w.row,j);", 1),
            ("put_at(&mut v,&mut w,0);", "v.row[0]=w.row[0];", 2),
            ("put_at(&mut v,&mut w,j);", "v.row[j]=w.row[j];", 2),
            ("v.row[0]=nested_head(w);", "v.row[0]=nested_head(w);", 1),
            ("mixed(&mut v,&mut w);", "v.row=w.row;w.row[0]=v.row[0];", 4),
        ],
    );
}

#[test]
fn call_storage_composed_effect_grid() {
    let helpers = "fn edit(x:&mut V,y:&mut V){x.row=y.row;}
        fn at(a:Array<i64>,i:i64)->i64{a[i]}
        fn two(x:&mut V,y:&mut V){edit(&mut x,&mut y);edit(&mut y,&mut x);}
        fn zero(a:Array<i64>)->i64{at(a,0)}
        fn next(a:Array<i64>)->i64{a[0]+1}
        fn one()->i64{1}
        fn either(a:Array<i64>,j:i64)->i64{j==0?a[0]:a[0]}
        fn plus(x:&mut V,y:&mut V){x.row[0]=y.row[0]+1;}
        fn layer(a:Array<i64>,j:i64)->i64{at(a,j+1)+1}
        fn nested(a:Array<i64>,j:i64)->i64{let k=j+1;at(a,k)+1}
        fn decide(a:Array<i64>,j:i64)->i64{if j==0{return zero(a);}return a[0];}
        fn label()->String{\"cat\"}
        fn offset(i:i64)->i64{i+1}
        fn shift(a:Array<i64>,i:i64)->i64{at(a,offset(i))}
        fn either_store(x:&mut V,y:&mut V,i:i64){x.row[0]=i==0?zero(y.row):y.row[0];}
        fn inner(x:&mut V,y:&mut V,j:i64){x.row[j]=layer(y.row,j);}
        fn relay(x:&mut V,y:&mut V,j:i64){inner(&mut x,&mut y,j);edit(&mut y,&mut x);}
        fn both(x:&mut V,y:&mut V,j:i64){if j==0{edit(&mut x,&mut y);}else{x.row=y.row;}}";
    check_store_grid(
        "composed",
        helpers,
        &[
            ("two(&mut v,&mut w);", "v.row=w.row;w.row=v.row;", 4),
            ("v.row[0]=zero(w.row);", "v.row[0]=zero(w.row);", 1),
            ("v.row[0]=next(w.row);", "v.row[0]=next(w.row);", 1),
            ("v.row[0]=one();", "v.row[0]=one();", 1),
            ("v.row[0]=either(w.row,j);", "v.row[0]=either(w.row,j);", 1),
            ("plus(&mut v,&mut w);", "v.row[0]=w.row[0]+1;", 2),
            ("v.row[0]=either(w.row,j);", "v.row[0]=w.row[0];", 2),
            ("v.row[0]=next(w.row);", "v.row[0]=w.row[0]+1;", 2),
            ("v.row[0]=one();", "v.row[0]=1;", 2),
            ("v.row[0]=decide(w.row,j);", "v.row[0]=w.row[0];", 2),
            ("v.row[0]=nested(w.row,j);", "v.row[0]=w.row[j+1]+1;", 2),
            ("v.row[0]=layer(w.row,j);", "v.row[0]=w.row[j+1]+1;", 2),
            ("v.row[0]=zero(w.row);", "v.row[0]=w.row[0];", 2),
            ("both(&mut v,&mut w,j);", "v.row=w.row;", 3),
            (
                "v.row[0]=label()==\"dog\"?0:1;",
                "v.row[0]=\"cat\"==\"dog\"?0:1;",
                1,
            ),
            ("v.row[0]=offset(j);", "v.row[0]=j+1;", 2),
            ("v.row[0]=shift(w.row,j);", "v.row[0]=w.row[j+1];", 2),
            ("either_store(&mut v,&mut w,j);", "v.row[0]=w.row[0];", 2),
            (
                "v.row[0]=j==0?w.row[0]:w.row[0];",
                "v.row[0]=zero(w.row);",
                2,
            ),
        ],
    );
    // A composed prefix includes four additional nested frames.
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for depth in [3, 5, 7, 16] {
        for arms in [2, 4, 8] {
            for calls in [1, 2] {
                let defs = forwarding_layout(depth, arms, "j", "j", "", "", |i| {
                    (
                        if i % 2 == 0 {
                            "relay(&mut v,&mut w,j);"
                        } else {
                            "v.row[j]=w.row[j+1]+1;w.row=v.row;"
                        },
                        "",
                    )
                });
                let body = format!("s{depth}(&mut v,&mut w,0);").repeat(calls);
                REPLAY_NODES.set(0);
                INSTALLATION_VISITS.set(0);
                REPLAY_WRITES.set(0);
                check_capabilities(
                    &format!("{defs}{helpers}fn test(v:&mut V,w:&mut V,a:Array<V>){{{body}}}"),
                    None,
                );
                let (w, n, v) = (
                    REPLAY_WRITES.get(),
                    REPLAY_NODES.get(),
                    INSTALLATION_VISITS.get(),
                );
                println!("mixed composition {depth} {arms} {calls} {w} {n} {v}");
                // One shared two-write call and one inline pair per odd arm.
                assert_eq!(w, (2 + (arms + 2) * depth) * calls);
                assert!(
                    n <= (7 + 35 * arms * depth) * calls && v <= (3 + 4 * arms * depth) * calls
                );
            }
        }
    }
}

#[test]
fn call_storage_builtin_match_grid() {
    for (label, body) in [
        ("length", "a.len()"),
        ("wrapped", "identity(a.len())"),
        ("binding", "match j{n=>n}"),
        ("agree", "match j{0=>identity(a.len()),_=>a.len()}"),
        ("read", "match j{0=>a[0],_=>a[0]}"),
        ("literal", "match j{0=>1,_=>1}"),
        ("early", "if j==0{return a[0];}return a[0];"),
        ("guard", "match j{0 if a.len()>0=>a[0],_=>a[0]}"),
        ("many", "match j{0=>1,1=>1,2=>1,_=>1}"),
        ("chain", "a.index_of(j).unwrap_or(j)"),
        ("computed", "a.len()+j"),
        ("saved", "let n=a.len();n"),
        ("nested", "match j{0=>a.len(),_=>a.len()}"),
        ("search", "a.contains(j)?1:0"),
        ("variable", "match j{0=>a[0],_=>a[1]}"),
    ] {
        let helpers = format!("fn foo(a:Array<i64>,j:i64)->i64{{{body}}}");
        check_store_grid(
            &format!("reader {label}"),
            &helpers,
            &[("v.row[0]=foo(w.row,j);", "v.row[0]=foo(w.row,j);", 1)],
        );
    }
    check_store_grid(
        "reader mixed",
        "fn size(a:Array<i64>)->i64{a.len()}
         fn put(x:&mut V,y:V){x.row[0]=size(y.row);}
         fn same(a:Array<i64>,j:i64)->i64{match j{0=>a[0],_=>a[0]}}",
        &[
            ("put(&mut v,w);", "v.row[0]=w.row.len();", 2),
            ("v.row[0]=same(w.row,j);", "v.row[0]=w.row[0];", 2),
            // With no call boundary the equal writes can fold as well.
            ("v.row[0]=match j{0=>1,_=>1};", "v.row[0]=1;", 1),
        ],
    );
}

#[test]
fn call_storage_deterministic_applications() {
    for (name, body, per_level) in [
        ("block", "match j{0=>{return a[0];},_=>{return a[0];}}", 1),
        (
            "locals",
            "match j{0=>{let n=a[0];return n;},_=>{let k=a[0];return k;}}",
            1,
        ),
        (
            "bindings",
            "match j{0=>{let n=j+1;return n;},_=>{let k=j+1;return k;}}",
            1,
        ),
        ("exits", "if j==0{return a[0];}return a[1];", 1),
        ("constants", "if j==0{return 1;}return 2;", 1),
        ("local", "let mut x=1;if j==0{x=2;}return x;", 1),
        ("loop", "for i in 0..a.len(){let x=a[i];}return 1;", 1),
        (
            "sum",
            "let mut x=0;for i in 0..a.len(){x=x+a[i];}return x;",
            2,
        ),
        ("condition", "if a[j]==0{return 1;}return 2;", 1),
        ("control", "j==0?a[0]:a[1]", 1),
    ] {
        let helpers = format!("fn foo(a:Array<i64>,j:i64)->i64{{{body}}}");
        check_store_grid(
            &format!("application {name}"),
            &helpers,
            &[(
                "v.row[0]=foo(w.row,j);",
                "v.row[0]=foo(w.row,j);",
                per_level,
            )],
        );
    }
    check_store_grid(
        "application mixed",
        "fn same(a:Array<i64>,j:i64)->i64{match j{0=>{let x=a[0];return x;},_=>{let n=a[0];return n;}}}",
        &[("v.row[0]=same(w.row,j);", "v.row[0]=w.row[0];", 2)],
    );
}

#[test]
fn call_storage_private_collection_readers() {
    for (name, body, per_level) in [
        ("array", "let x=[0];x[0]=a[j];return x[0];", 2),
        (
            "sum",
            "let x=[0];for i in 0..a.len(){x[0]=x[0]+a[i];}return x[0];",
            2,
        ),
        (
            "map",
            "let m:Map<i64,i64>=Map::new();m.insert(j,a[j]);return m.get(j).unwrap();",
            3,
        ),
        ("fresh", "let x=mk(a,j);return x[0];", 1),
        ("inline", "let x=[a[j]];return x[0];", 1),
        ("push", "let x:Array<i64>=[];x.push(a[j]);return x[0];", 2),
        ("build", "let x=build(a,j);return x[0];", 2),
        ("alias", "let x=mk(a,j);let y=x;y[0]=a[j]+1;return x[0];", 2),
        ("nested", "let x=[[0]];x[0][0]=a[j];return x[0][0];", 2),
        ("copy", "let x=relay(a,j);return x[0];", 1),
        ("pair", "let x=mk(a,j);let y=mk(a,j);x[0]=1;return y[0];", 2),
        ("map_build", "let m=table(a,j);return m.get(j).unwrap();", 3),
        ("swap", "let x=[a[j],j];x.swap(0,1);return x[1];", 2),
    ] {
        let helpers = format!(
            "import std::collections::Map;
             fn mk(a:Array<i64>,j:i64)->Array<i64>{{[a[j]]}}
             fn relay(a:Array<i64>,j:i64)->Array<i64>{{mk(a,j)}}
             fn build(a:Array<i64>,j:i64)->Array<i64>{{let x=[0];x[0]=a[j];return x;}}
             fn table(a:Array<i64>,j:i64)->Map<i64,i64>{{let m:Map<i64,i64>=Map::new();m.insert(j,a[j]);return m;}}
             fn foo(a:Array<i64>,j:i64)->i64{{{body}}}"
        );
        let prefix = "v.row[0]=foo(w.row,j);";
        // A Map-producing call in the reader declaration replays its
        // two installation slots once when that declaration is checked.
        let setup = if name == "map_build" { 2 } else { 0 };
        check_store_grid_with_setup(
            &format!("private {name}"),
            &helpers,
            &[(prefix, prefix, per_level)],
            setup,
        );
    }
}

#[test]
fn call_storage_private_producer_observations() {
    let helpers = "import std::collections::Map;
                   fn table(a:Array<i64>,j:i64)->Map<i64,i64>{let m:Map<i64,i64>=Map::new();m.insert(j,a[j]);return m;}
                   fn mk(a:Array<i64>,j:i64)->Array<i64>{[a[j]]}
                   fn forward(a:Array<i64>,j:i64)->Array<i64>{build(a,j)}
                   fn build(a:Array<i64>,j:i64)->Array<i64>{let x=[0];x[0]=a[j];return x;}";
    for (prefix, count) in [
        ("v.row[0]=mk(w.row,j)[0];", 1),
        ("let z=mk(w.row,j);v.row[0]=z[0];", 1),
        ("v.row[0]=mk(w.row,j).len();", 1),
        ("let z=mk(w.row,j);v.row[0]=z.len();", 1),
        ("v.row[0]=mk(w.row,j)[0]+1;", 1),
        ("v.row[0]=build(w.row,j)[0];", 2),
        ("v.row[0]=forward(w.row,j)[0];", 2),
        ("v.row[0]=table(w.row,j).get(j).unwrap();", 3),
        ("let z=table(w.row,j);v.row[0]=z.get(j).unwrap();", 3),
    ] {
        check_store_grid("producer", helpers, &[(prefix, prefix, count)]);
    }
}

#[test]
fn call_storage_specialized_array_construction() {
    use super::replay::REPLAY_WRITES;
    // The second pass sees a specialized class with no explicit type arguments.
    for owner in ["Array<i64>", "Array"] {
        for depth in [3, 5, 7] {
            let prefix = format!("v.row[0]={owner}::with_len(1,w.row[j])[0];");
            let defs = forwarding_layout(depth, 2, "j", "j", "", "", |_| (&prefix, ""));
            let source = format!(
                "import std::collections::Array;{defs}fn test(v:&mut V,w:&mut V,a:Array<i64>){{s{depth}(&mut v,&mut w,0);}}fn main(){{}}"
            );
            let map = crate::diagnostics::SourceMap::new("<array-construction>.wi", &source);
            let root = std::path::Path::new(".");
            let inputs = crate::compiler_db::inputs::CompilerInputs::native(
                crate::CompilerOptions::debug(),
                root.to_owned(),
            );
            REPLAY_WRITES.set(0);
            crate::run_frontend_revision(
                &source,
                root,
                &map,
                inputs,
                &mut crate::diagnostics::HumanEmitter,
                None,
                None,
            )
            .expect("repeated Array projection");
            let writes = REPLAY_WRITES.get();
            println!("specialized construction {owner} {depth} {writes}");
            assert_eq!(writes, 2 * (depth + 2));
        }
    }
}

#[test]
fn call_storage_construction_paths() {
    let helpers = "class Boxed{pub n:i64;}class Holder{pub row:Array<i64>;}
        fn mk(a:Array<i64>,j:i64)->Array<i64>{[a[j]]}
        fn head(a:Array<i64>)->i64{a[0]}
        fn read_box(b:Boxed)->i64{b.n}";
    for expr in [
        "(j==0?mk(w.row,j):mk(w.row,j))[0]",
        "(j==0?[w.row[j]]:[w.row[j]])[0]",
        "(match j{0=>mk(w.row,j),_=>mk(w.row,j)})[0]",
        "head(j==0?mk(w.row,j):mk(w.row,j))",
        "head(match j{0=>[w.row[j]],_=>[w.row[j]]})",
        "new Boxed(w.row[j]).n",
        "read_box(new Boxed(w.row[j]))",
        "Array<i64>::with_len(1,w.row[j])[0]",
        "head(Array<i64>::with_len(1,w.row[j]))",
        "Array<i64>::new().len()",
        "new Holder(Array<i64>::with_len(2,w.row[j])).row[0]",
        "(j==0?new Boxed(j):new Boxed(j)).n",
        "Array<i64>::with_len(2,w.row[j]).len()",
        "(j==0?mk(w.row,j):mk(w.row,j)).len()",
        "(match j{0=>[j],_=>[j]}).len()",
        "new Holder(j==0?mk(w.row,j):mk(w.row,j)).row[0]",
        "Array<Array<i64>>::with_len(2,j==0?[j]:[j])[0][0]",
        "head(j==0?Array<i64>::with_len(1,j):Array<i64>::with_len(1,j))",
    ] {
        let prefix = format!("v.row[0]={expr};");
        check_store_grid("construction", helpers, &[(&prefix, &prefix, 1)]);
    }
}

#[test]
fn call_storage_content_paths() {
    let helpers = "fn mk(a:Array<i64>,j:i64)->Array<i64>{[a[j]]}
        fn head(x:Array<i64>)->i64{x[0]}
        fn wrap(a:Array<i64>,j:i64)->Array<Array<i64>>{[[a[j]]]}
        fn foo(a:Array<i64>,j:i64)->i64{let f=|| a[j];return f();}
        fn relay(a:Array<i64>,j:i64)->i64{foo(a,j)}
        fn local(a:Array<i64>,j:i64)->i64{let f=|i:i64|a[i];return f(j);}
        fn cap(a:Array<i64>,j:i64)->i64{let x=mk(a,j);let f=||head(x);let g=f;return g();}";
    for expr in [
        "wrap(w.row,j)[0][0]",
        "head(mk(w.row,j))",
        "[w.row[j]][0]",
        "foo(w.row,j)",
        "head(wrap(w.row,j)[0])",
        "[[w.row[j]]][0][0]",
        "head([w.row[j]])",
        "local(w.row,j)",
        "cap(w.row,j)",
        "relay(w.row,j)",
        "head(mk(mk(w.row,j),0))",
        "[w.row[0],w.row[1]][j]",
        "head([[w.row[j]]][0])",
    ] {
        let prefix = format!("v.row[0]={expr};");
        check_store_grid("path", helpers, &[(&prefix, &prefix, 1)]);
    }
}

#[test]
fn call_storage_private_results_keep_aliases() {
    let helpers = "import std::collections::Map;
        fn make(a:Array<i64>)->Array<Array<i64>>{[[a[0]]]}
        fn pack(a:Array<i64>)->Array<Array<i64>>{[a]}
        fn fill(m:&mut Map<i64,V>,b:&mut W)->i64{m.insert(0,b.x);return m.len();}
        class Box{pub items:Array<V>;}fn put(x:&mut Box,b:&mut W)->i64{x.items[0]=b.x;return x.items.len();}
        fn install(w:&mut W,b:&mut W)->i64{let h=[w];h[0].x=b.x;return h.len();}
        fn mutate(w:&mut W)->i64{let mut f:fn()->i64=||{w.x.row[0]=42;return 0;};return f();}
        fn dynamic(f:&mut fn()->i64)->i64{f()}
        fn append(w:&mut W)->i64{let h=[w.x.row];h[0].push(1);return h.len();}";
    for (body, code) in [
        (
            "let x=make(a);let y=make(a);let r=x[0];x[0]=a;r[0]=1;y[0][0]=1;",
            None,
        ),
        (
            "let x=make(a);let y=x;x[0]=a;let r=y[0];r[0]=1;",
            Some(ErrorCode::E0301),
        ),
        (
            "let x=[a];let y=[a];x[0]=[1];y[0][0]=1;",
            Some(ErrorCode::E0301),
        ),
        (
            "w.x.row=a;let mut f:fn()->i64=||{w.x.row[0]=42;return 0;};let n=f();",
            Some(ErrorCode::E0301),
        ),
        ("let n=mutate(&mut w);", None),
        ("w.x.row=a;let n=mutate(&mut w);", Some(ErrorCode::E0301)),
        (
            "w.x.row=a;let mut f:fn()->i64=||{w.x.row[0]=42;return 0;};let n=dynamic(&mut f);",
            Some(ErrorCode::E0301),
        ),
        (
            "w.x.row=a;let mut f:fn()->i64=||w.x.row[0];let n=dynamic(&mut f);",
            None,
        ),
        ("let x=make(a);let y=make(a);x[0]=a;y[0][0]=1;", None),
        (
            "let x=make(a);let y=x;x[0]=a;y[0][0]=1;",
            Some(ErrorCode::E0301),
        ),
        ("let x=pack(a);x[0][0]=1;", Some(ErrorCode::E0301)),
        (
            "let mut x=new Box([w.x]);put(&mut x,&mut b);b.x.row=a;x.items[0].row[0]=1;",
            Some(ErrorCode::E0301),
        ),
        (
            "let mut m:Map<i64,V>=Map::new();fill(&mut m,&mut b);b.x.row=a;m.get(0).unwrap().row[0]=1;",
            Some(ErrorCode::E0301),
        ),
        (
            "b.x.row=a;install(&mut w,&mut b);w.x.row[0]=1;",
            Some(ErrorCode::E0301),
        ),
        ("append(&mut w);", None),
        ("w.x.row=a;append(&mut w);", Some(ErrorCode::E0301)),
    ] {
        check_capabilities(
            &format!("{helpers}{FIELD_PAIR}fn test(a:Array<i64>){{{FIELD_ARGS}{body}}}"),
            code,
        );
    }
}

#[test]
fn call_storage_composed_reductions() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    let helpers =
        "fn reduce(a:Array<i64>)->i64{let mut x=0;for i in 0..a.len(){x=x+a[i];}return x;}
         fn wrap(a:Array<i64>)->i64{reduce(a)}
         fn composed(x:&mut V,y:V){x.row[0]=wrap(y.row);}";
    let right = "v.row[0]=reduce(w.row);";
    // Checking the writer declaration itself replays its reduction once.
    let base = forwarding_layout(0, 2, "j", "j", "", "", |_| ("", ""));
    REPLAY_WRITES.set(0);
    check_capabilities(&format!("{base}{helpers}"), None);
    let setup = REPLAY_WRITES.get();
    println!("reduction setup {setup}");
    for left in ["v.row[0]=wrap(w.row);", "composed(&mut v,w);"] {
        for depth in [3, 5, 7, 16] {
            for calls in [1, 2] {
                let defs = forwarding_layout(depth, 2, "j", "j", "", "", |i| {
                    (if i == 0 { left } else { right }, "")
                });
                let body = format!("s{depth}(&mut v,&mut w,0);").repeat(calls);
                REPLAY_WRITES.set(0);
                REPLAY_NODES.set(0);
                check_capabilities(
                    &format!(
                        "{defs}{helpers}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                    ),
                    None,
                );
                let (w, n) = (REPLAY_WRITES.get(), REPLAY_NODES.get());
                println!("reduction work {left} {depth} {calls} {w} {n}");
                // Each arm can execute both the local assignment and the
                // indexed write. The common suffix executes once per call.
                assert!(
                    (setup + (2 + 2 * depth) * calls..=setup + (2 + 4 * depth) * calls)
                        .contains(&w)
                );
                assert!(n <= 96 * (1 + depth) * calls);
            }
        }
    }
}

fn check_store_grid(name: &str, helpers: &str, cases: &[(&str, &str, usize)]) {
    check_store_grid_with_setup(name, helpers, cases, 0);
}

fn check_store_grid_with_setup(
    name: &str,
    helpers: &str,
    cases: &[(&str, &str, usize)],
    setup: usize,
) {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::INSTALLATION_VISITS;
    for &(left, right, count) in cases {
        for depth in [3, 5, 7, 16] {
            for calls in [1, 2] {
                let defs = forwarding_layout(depth, 2, "j", "j", "", "", |i| {
                    (if i == 0 { left } else { right }, "")
                });
                let body = format!("s{depth}(&mut v,&mut w,0);").repeat(calls);
                let src = format!(
                    "{helpers}{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
                );
                REPLAY_WRITES.set(0);
                REPLAY_NODES.set(0);
                INSTALLATION_VISITS.set(0);
                check_capabilities(&src, None);
                let (w, n, v) = (
                    REPLAY_WRITES.get(),
                    REPLAY_NODES.get(),
                    INSTALLATION_VISITS.get(),
                );
                println!("{name} store {left} {right} {depth} {calls} {w} {n} {v}");
                assert_eq!(
                    w,
                    setup + (2 + count * depth) * calls,
                    "{left} {right} {depth}"
                );
                assert!(n <= 64 * (1 + depth) * calls && v <= 32 * (1 + depth) * calls);
            }
        }
    }
}

fn check_ordered_store_distinctions(cases: &[(&str, &str, usize, bool)]) {
    use super::replay::REPLAY_WRITES;
    let helpers = "class Boxed{pub n:i64;}class Pair{pub n:i64;pub other:i64;}
        fn at(a:Array<i64>,i:i64)->i64{a[i]}
        fn mk(a:Array<i64>,i:i64)->Array<i64>{[a[i]]}
        fn wrap(a:Array<i64>,i:i64)->Array<Array<i64>>{[[a[i]]]}
        fn read(a:Array<i64>,i:i64)->i64{let f=||a[i];return f();}
        fn made(a:Array<i64>,i:i64)->i64{let x=mk(a,i);return x[0];}
        fn saved_copy(a:Array<i64>,i:i64)->i64{let x=[0];x[0]=a[i];return x[0];}
        fn zero(a:Array<i64>)->i64{at(a,0)}
        fn second(a:Array<i64>)->i64{at(a,1)}
        fn inc(a:Array<i64>)->i64{zero(a)+1}
        fn alt(a:Array<i64>,i:i64)->i64{i==0?zero(a):second(a)}
        fn edit(x:&mut V,y:&mut V){x.row=y.row;}
        fn two(x:&mut V,y:&mut V){edit(&mut x,&mut y);edit(&mut y,&mut x);}
        fn idx(x:&mut V,y:&mut V){x.row[0]=y.row[0];}
        fn pair(x:&mut V,y:&mut V){x.row=y.row;y.row=x.row;}
        fn store_at(x:&mut V,y:&mut V,i:i64){x.row[i]=y.row[i];}
        fn saved(x:&mut V,y:&mut V){let old=x.row;x.row=y.row;y.row=old;}
        fn size(a:Array<i64>)->i64{a.len()}
        fn find(a:Array<i64>,j:i64)->i64{a.index_of(j).unwrap_or(j)}
        fn single(j:i64)->i64{match j{n=>n}}
        fn different(j:i64)->i64{match j{0=>1,1=>2,_=>1}}
        fn guard(w:&mut W,b:&mut W)->bool{w.x=b.x;false}
        fn guarded(w:&mut W,b:&mut W,i:i64)->i64{match i{0 if guard(&mut w,&mut b)=>1,_=>1}}
        fn branch(a:Array<i64>,j:i64)->i64{if j==0{return a[0];}return a[1];}
        fn opposite(a:Array<i64>,j:i64)->i64{if j!=0{return a[0];}return a[1];}
        fn assign(i:i64)->i64{let mut x=1;if i==0{x=2;}return x;}
        fn total(a:Array<i64>)->i64{let mut x=0;for i in 0..a.len(){x=x+a[i];}return x;}
        fn loop_write(w:&mut W,b:&mut W)->i64{for i in 0..1{w.x=b.x;}return 1;}
        fn touch(w:&mut W){w.x.row[0]=42;}";
    for &(left, right, writes, bad) in cases {
        for row in ["a", "[1]"] {
            let src = format!(
                "{FIELD_PAIR}{helpers}fn act(w:&mut W,b:&mut W,c:&mut W,i:i64){{w.x.row=[0,1];if i==0{{{left}touch(&mut w);}}else{{{right}touch(&mut w);}}}}fn test(a:Array<i64>){{let observe=||a.len();observe();{FIELD_ARGS}b.x.row={row};act(&mut w,&mut b,&mut c,2);}}"
            );
            REPLAY_WRITES.set(0);
            check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
            assert_eq!(REPLAY_WRITES.get(), writes + 1, "{left} {right} {row}");
        }
    }
}

#[test]
fn call_storage_construction_distinctions() {
    check_ordered_store_distinctions(&[
        (
            "w.x.row[0]=(i==0?[1]:[1])[0];",
            "w.x.row[0]=(i==0?[1]:[2])[0];",
            4,
            false,
        ),
        (
            "w.x.row[0]=(match i{0=>mk(c.x.row,0),_=>mk(c.x.row,0)})[0];",
            "w.x.row[0]=(match i{0=>mk(c.x.row,0),_=>mk(c.x.row,1)})[0];",
            4,
            false,
        ),
        (
            "let x=i==0?[1]:[1];let y=x;y[0]=2;w.x.row[0]=x[0];",
            "let x=i==0?[1]:[1];let y=[1];y[0]=2;w.x.row[0]=x[0];",
            6,
            false,
        ),
        (
            "w.x.row[0]=new Boxed(i).n;",
            "w.x.row[0]=new Boxed(1).n;",
            4,
            false,
        ),
        (
            "w.x.row[0]=new Pair(i,1).n;",
            "w.x.row[0]=new Pair(i,1).other;",
            4,
            false,
        ),
        (
            "let x=new Boxed(i);let y=x;y.n=1;w.x.row[0]=x.n;",
            "let x=new Boxed(i);let y=new Boxed(i);y.n=1;w.x.row[0]=x.n;",
            6,
            false,
        ),
        (
            "w.x.row[0]=Array<i64>::with_len(1,i).len();",
            "w.x.row[0]=Array<i64>::with_len(2,i).len();",
            4,
            false,
        ),
        (
            "w.x.row[0]=Array<i64>::with_len(1,i)[0];",
            "w.x.row[0]=Array<i64>::with_len(1,2)[0];",
            4,
            false,
        ),
        (
            "let x=Array<i64>::with_len(1,i);let y=x;y[0]=1;w.x.row[0]=zero(x);",
            "let x=Array<i64>::with_len(1,i);let y=[i];y[0]=1;w.x.row[0]=zero(x);",
            6,
            false,
        ),
    ]);
}

#[test]
fn call_storage_construction_aliases() {
    let helpers = "class Holder{pub row:Array<i64>;}";
    for (body, bad) in [
        (
            "let x=new Holder(a);let y=new Holder([1]);y.row[0]=1;",
            false,
        ),
        ("let x=new Holder(a);let y=x;y.row[0]=1;", true),
        (
            "let x=new Holder([1]);let y=new Holder([1]);x.row=a;y.row[0]=1;",
            false,
        ),
        ("let x=new Holder([1]);let y=x;x.row=a;y.row[0]=1;", true),
        ("let x=Array<Array<i64>>::with_len(2,a);x[1][0]=1;", true),
        ("let x=Array::with_len(2,a);x[1][0]=1;", true),
        ("let x=Array::with_len(2,[a[0]]);x[1][0]=1;", false),
        (
            "let x=Array<Array<i64>>::with_len(2,[a[0]]);x[1][0]=1;",
            false,
        ),
        ("let x=true?[a]:[[1]];x[0][0]=1;", true),
        ("let x=match i{0=>[[1]],_=>[a]};x[0][0]=1;", true),
        ("let x=match i{0=>[[a[0]]],_=>[[a[0]]]};x[0][0]=1;", false),
    ] {
        check_capabilities(
            &format!("{helpers}fn test(a:Array<i64>,i:i64){{{body}}}"),
            bad.then_some(ErrorCode::E0301),
        );
    }
}

#[test]
fn call_storage_content_distinctions() {
    check_ordered_store_distinctions(&[
        (
            "w.x.row[0]=wrap(c.x.row,0)[0][0];",
            "w.x.row[0]=wrap(c.x.row,1)[0][0];",
            4,
            false,
        ),
        (
            "let x=wrap(c.x.row,i);let y=x[0];y[0]=1;w.x.row[0]=x[0][0];",
            "let x=wrap(c.x.row,i);let y=wrap(c.x.row,i)[0];y[0]=1;w.x.row[0]=x[0][0];",
            6,
            false,
        ),
        (
            "w.x.row[0]=at(mk(c.x.row,0),0);",
            "w.x.row[0]=at(mk(c.x.row,1),0);",
            4,
            false,
        ),
        (
            "let x=mk(c.x.row,i);let n=at(x,0);x[0]=1;w.x.row[0]=n;",
            "let x=mk(c.x.row,i);x[0]=1;w.x.row[0]=at(x,0);",
            6,
            false,
        ),
        ("w.x.row[0]=[i,1][0];", "w.x.row[0]=[1,i][0];", 4, false),
        ("w.x.row[0]=[i,1][0];", "w.x.row[0]=[i,1][1];", 4, false),
        (
            "w.x.row[0]=read(c.x.row,0);",
            "w.x.row[0]=read(c.x.row,1);",
            4,
            false,
        ),
        (
            "let n=read(c.x.row,i);c.x.row[0]=1;w.x.row[0]=n;",
            "c.x.row[0]=1;w.x.row[0]=read(c.x.row,i);",
            6,
            false,
        ),
    ]);
}

#[test]
fn call_storage_ordered_store_distinctions() {
    check_ordered_store_distinctions(&[
        (
            "w.x.row[0]=mk(c.x.row,0)[0];",
            "w.x.row[0]=mk(c.x.row,1)[0];",
            4,
            false,
        ),
        (
            "let x=mk(c.x.row,i);let y=x;y[0]=1;w.x.row[0]=x[0];",
            "let x=mk(c.x.row,i);let y=mk(c.x.row,i);y[0]=1;w.x.row[0]=x[0];",
            6,
            false,
        ),
        (
            "let x=mk(c.x.row,i);let n=x[0];c.x.row[0]=1;w.x.row[0]=n;",
            "c.x.row[0]=1;let x=mk(c.x.row,i);w.x.row[0]=x[0];",
            6,
            false,
        ),
        (
            "w.x.row[0]=made(c.x.row,0);",
            "w.x.row[0]=made(c.x.row,1);",
            4,
            false,
        ),
        (
            "w.x.row[0]=saved_copy(b.x.row,i);",
            "w.x.row[0]=saved_copy(c.x.row,i);",
            6,
            false,
        ),
        (
            "let n=made(c.x.row,i);c.x.row[0]=1;w.x.row[0]=n;",
            "c.x.row[0]=1;w.x.row[0]=made(c.x.row,i);",
            6,
            false,
        ),
        (
            "let n=saved_copy(c.x.row,i);c.x.row[0]=1;w.x.row[0]=n;",
            "c.x.row[0]=1;w.x.row[0]=saved_copy(c.x.row,i);",
            8,
            false,
        ),
        (
            "w.x.row[0]=branch(c.x.row,i);",
            "w.x.row[0]=opposite(c.x.row,i);",
            4,
            false,
        ),
        (
            "w.x.row[0]=branch(c.x.row,0);",
            "w.x.row[0]=branch(c.x.row,1);",
            4,
            false,
        ),
        ("w.x.row[0]=assign(0);", "w.x.row[0]=assign(1);", 4, false),
        (
            "let n=branch(c.x.row,i);c.x.row[0]=1;w.x.row[0]=n;",
            "c.x.row[0]=1;w.x.row[0]=branch(c.x.row,i);",
            6,
            false,
        ),
        (
            "let n=total(c.x.row);c.x.row[0]=1;w.x.row[0]=n;",
            "c.x.row[0]=1;w.x.row[0]=total(c.x.row);",
            8,
            false,
        ),
        (
            "c.x.row[0]=loop_write(&mut w,&mut b);",
            "c.x.row[0]=1;",
            5,
            true,
        ),
        (
            "w.x.row[0]=size(c.x.row);",
            "w.x.row[0]=size(b.x.row);",
            4,
            false,
        ),
        (
            "w.x.row[0]=find(c.x.row,0);",
            "w.x.row[0]=find(c.x.row,1);",
            4,
            false,
        ),
        ("w.x.row[0]=single(0);", "w.x.row[0]=single(1);", 4, false),
        ("w.x.row[0]=different(i);", "w.x.row[0]=1;", 4, false),
        (
            "let n=size(c.x.row);c.x.row.push(1);w.x.row[0]=n;",
            "c.x.row.push(1);w.x.row[0]=size(c.x.row);",
            6,
            false,
        ),
        (
            "c.x.row[0]=guarded(&mut w,&mut b,i);",
            "c.x.row[0]=1;",
            5,
            true,
        ),
        (
            "w.x.row[0]=zero(c.x.row);",
            "w.x.row[0]=second(c.x.row);",
            4,
            false,
        ),
        (
            "w.x.row[0]=inc(c.x.row);",
            "w.x.row[0]=c.x.row[0]+2;",
            4,
            false,
        ),
        (
            "w.x.row[0]=alt(c.x.row,i);",
            "w.x.row[0]=c.x.row[0];",
            4,
            false,
        ),
        (
            "let n=inc(c.x.row);c.x.row[0]=1;w.x.row[0]=n;",
            "c.x.row[0]=1;w.x.row[0]=inc(c.x.row);",
            6,
            false,
        ),
        (
            "two(&mut w.x,&mut c.x);",
            "c.x.row=w.x.row;w.x.row=c.x.row;",
            6,
            false,
        ),
        (
            "two(&mut w.x,&mut c.x);",
            "two(&mut w.x,&mut b.x);",
            6,
            true,
        ),
        (
            "two(&mut w.x,&mut c.x);",
            "two(&mut w.x,&mut c.x);two(&mut w.x,&mut b.x);",
            6,
            true,
        ),
        (
            "w.x.row[0]=at(c.x.row,0);",
            "w.x.row[0]=at(c.x.row,1);",
            4,
            false,
        ),
        (
            "w.x.row[0]=at(c.x.row,i);",
            "w.x.row[0]=at(b.x.row,i);",
            4,
            false,
        ),
        (
            "let n=at(c.x.row,0);c.x.row[0]=1;w.x.row[0]=n;",
            "c.x.row[0]=1;w.x.row[0]=at(c.x.row,0);",
            6,
            false,
        ),
        (
            "store_at(&mut w.x,&mut c.x,0);",
            "store_at(&mut w.x,&mut c.x,0);",
            2,
            false,
        ),
        (
            "store_at(&mut w.x,&mut c.x,0);",
            "store_at(&mut w.x,&mut c.x,1);",
            4,
            false,
        ),
        (
            "idx(&mut w.x,&mut c.x);",
            "w.x.row[1]=c.x.row[0];",
            4,
            false,
        ),
        ("idx(&mut w.x,&mut c.x);", "b.x.row[0]=c.x.row[0];", 4, true),
        (
            "pair(&mut w.x,&mut c.x);",
            "c.x.row=w.x.row;w.x.row=c.x.row;",
            6,
            false,
        ),
        (
            "saved(&mut w.x,&mut c.x);",
            "w.x.row=c.x.row;c.x.row=w.x.row;",
            6,
            false,
        ),
        (
            "pair(&mut w.x,&mut c.x);",
            "w.x.row=b.x.row;b.x.row=w.x.row;",
            6,
            true,
        ),
    ]);
}

#[test]
fn call_storage_bounded_observations() {
    let helpers = "fn mk(a:Array<i64>,j:i64)->Array<i64>{[a[j]]}";
    for (k, prefix) in [
        (1, "v.row[0]=(j==0?[1]:[2])[0];"),
        (1, "v.row[0]=(match j{0=>[1],_=>[2]})[0];"),
        (1, "v.row[0]=(j==0?mk(w.row,j):mk(w.row,0))[0];"),
        (
            1,
            "let x:Option<Array<i64>>=Some([w.row[j]]);v.row[0]=x.unwrap()[0];",
        ),
        (
            1,
            "let x:Result<Array<i64>,String>=Ok([w.row[j]]);v.row[0]=x.unwrap()[0];",
        ),
        (
            1,
            "let x:Result<String,Array<i64>>=Err([w.row[j]]);v.row[0]=x.unwrap_err()[0];",
        ),
        (
            1,
            "let x:Option<Option<Array<i64>>>=Some(Some([w.row[j]]));v.row[0]=x.unwrap().unwrap()[0];",
        ),
        (
            1,
            "let x:Option<Array<i64>>=Some([w.row[j]]);v.row[0]=x.unwrap_or([1])[0];",
        ),
        (1, "let f=|| w.row[j];v.row[0]=f();"),
        (1, "let f=|| w.row[j];let g=f;v.row[0]=g();"),
        (2, "let x=[0];x[0]=w.row[j];v.row[0]=x[0];"),
        (2, "let x=[0];let y=x;y[0]=w.row[j];v.row[0]=x[0];"),
        (3, "let x=[0];x[0]=1;x[0]=w.row[j];v.row[0]=x[0];"),
        (
            2,
            "let x:Option<Array<i64>>=Some(j==0?[1]:[2]);let y=x.unwrap();let z=y;z[0]=w.row[j];let f=|| y[0];v.row[0]=f();",
        ),
    ] {
        check_store_grid("observed", helpers, &[(prefix, prefix, k)]);
    }
}

#[test]
fn call_storage_bounded_graph() {
    use super::replay::{BINDINGS, PORT_PEAK, REPLAY_NODES, REPLAY_WRITES, ROWS, SUBSCRIPTIONS};
    use crate::semantic::array_method_effects::storage::{PAIR_PROBES, WORK};
    let mut series = std::collections::HashMap::<_, Vec<usize>>::new();
    use crate::semantic::array_method_effects::{
        INSTALLATION_VISITS,
        returns::{LEXICAL_WRITES, WITHOUT_PROOFS},
    };
    for (d, b, c, k) in [
        (3, 2, 1, 1),
        (5, 2, 1, 1),
        (7, 2, 1, 1),
        (16, 2, 1, 1),
        (32, 2, 1, 1),
        (64, 2, 1, 1),
        (3, 4, 1, 1),
        (3, 8, 1, 1),
        (3, 2, 2, 1),
        (3, 2, 8, 1),
        (3, 2, 1, 2),
        (3, 2, 1, 3),
        (7, 4, 2, 3),
        (64, 8, 1, 1),
    ] {
        for (disabled, distinct) in [(true, false), (false, true), (false, false)] {
            let prefixes: Vec<_> = (0..b)
                .map(|arm| format!("v.row[0]={};", if distinct { arm } else { 0 }).repeat(k))
                .collect();
            let defs = forwarding_layout(d, b, "j", "j", "", "", |i| (&prefixes[i], ""));
            let body = format!("s{d}(&mut v,&mut w,0);").repeat(c);
            let src = format!(
                "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();{body}}}"
            );
            for x in [
                &ROWS,
                &SUBSCRIPTIONS,
                &BINDINGS,
                &REPLAY_NODES,
                &REPLAY_WRITES,
                &LEXICAL_WRITES,
                &INSTALLATION_VISITS,
            ] {
                x.set(0);
            }
            WORK.set(Default::default());
            PORT_PEAK.set(0);
            PAIR_PROBES.set(0);
            WITHOUT_PROOFS.set(disabled);
            check_capabilities(&src, None);
            WITHOUT_PROOFS.set(false);
            let width = if disabled || distinct { b } else { 1 };
            let edges = width * (1 + (d - 1) * width);
            let counts = (
                LEXICAL_WRITES.get(),
                ROWS.get(),
                SUBSCRIPTIONS.get(),
                REPLAY_WRITES.get(),
            );
            println!(
                "bounded {d} {b} {c} {k} {disabled} {distinct} {counts:?} nodes={} binds={} installs={}",
                REPLAY_NODES.get(),
                BINDINGS.get(),
                INSTALLATION_VISITS.get()
            );
            assert_eq!(
                counts,
                (
                    2 + k * b * d,
                    c * (1 + d * width),
                    c * edges,
                    c * (2 * width + k * edges)
                )
            );
            let m = WORK.get();
            println!(
                "incidence {d} {b} {c} {k} {disabled} {distinct} {m:?} ports={} pairs={}",
                PORT_PEAK.get(),
                PAIR_PROBES.get()
            );
            assert_eq!(BINDINGS.get(), 3 * c * edges);
            assert_eq!(m.calls, d * b + c);
            if (b, c, k) == (2, 1, 1) && [16, 32, 64].contains(&d) {
                for (key, value) in [
                    ("proof", m.proof_steps),
                    ("calls", m.calls),
                    ("keys", m.keys),
                    ("nodes", REPLAY_NODES.get()),
                    ("writes", REPLAY_WRITES.get()),
                    ("bindings", BINDINGS.get()),
                    ("installations", INSTALLATION_VISITS.get()),
                    ("points", m.points),
                    ("edges", m.edges),
                    ("facts", m.facts),
                    ("queued", m.queued),
                    ("links", m.links),
                    ("versions", m.versions),
                ] {
                    series
                        .entry((disabled, distinct, key))
                        .or_default()
                        .push(value);
                }
            }
        }
    }
    for (id, v) in series {
        assert_eq!(v.len(), 3);
        assert!(
            v[2] - v[1] <= 2 * (v[1] - v[0]) + v[0].div_ceil(16),
            "{id:?} {v:?}"
        );
    }
}

#[test]
fn call_storage_bounded_output_receivers() {
    for (second, same, overlap) in [
        ("flag?x:y", false, true),
        ("y", false, false),
        ("x", true, true),
    ] {
        for (first, last) in [("x", "y"), ("y", "x")] {
            for (actions, bad) in [
                ("x.row=a;y.row[0]=9;", overlap),
                ("x.row=[a[0]];y.row[0]=9;", false),
                ("let z=y.row;x.row=a;z[0]=9;", false),
                ("y.row=a;x.row=[5];y.row[0]=9;", !same),
                ("x.row=a;y.row=[5];y.row[0]=9;", false),
            ] {
                check_capabilities(&format!("class V{{pub row:Array<i64>;}}class Pair{{pub x:V;pub y:V;}}
                    fn make(flag:bool)->Pair{{let x=new V([1]);let y=new V([2]);return new Pair(x,{second});}}
                    fn relay(flag:bool)->Pair{{make(flag)}}
                    fn test(a:Array<i64>,flag:bool){{let p=relay(flag);let x=p.{first};let y=p.{last};{actions}}}"),bad.then_some(ErrorCode::E0301));
            }
        }
    }
}

#[test]
fn call_storage_bounded_distinctions() {
    check_ordered_store_distinctions(&[
        (
            "w.x.row[0]=(i==0?[1]:[2])[0];",
            "w.x.row[0]=(i!=0?[1]:[2])[0];",
            4,
            false,
        ),
        (
            "w.x.row[0]=(i==0?[1]:[2])[0];",
            "w.x.row[0]=(i==0?[2]:[1])[0];",
            4,
            false,
        ),
        (
            "w.x.row[0]=(match i{0=>[1],_=>[2]})[0];",
            "w.x.row[0]=(match i{1=>[1],_=>[2]})[0];",
            4,
            false,
        ),
        (
            "let f=|| c.x.row[i];w.x.row[0]=f();",
            "let f=|| b.x.row[i];w.x.row[0]=f();",
            4,
            false,
        ),
        (
            "let f=|| c.x.row[i];w.x.row[0]=f();",
            "let f=|| c.x.row[0];w.x.row[0]=f();",
            4,
            false,
        ),
        (
            "let x=[0];x[0]=1;x[0]=2;w.x.row[0]=x[0];",
            "let x=[0];x[0]=2;x[0]=1;w.x.row[0]=x[0];",
            8,
            false,
        ),
        (
            "let x=[0,0];x[0]=1;w.x.row[0]=x[0];",
            "let x=[0,0];x[1]=1;w.x.row[0]=x[0];",
            6,
            false,
        ),
        (
            "let x:Option<Array<i64>>=Some([i]);let y=x.unwrap();y[0]=1;w.x.row[0]=x.unwrap()[0];",
            "let x:Option<Array<i64>>=Some([i]);let y=[i];y[0]=1;w.x.row[0]=x.unwrap()[0];",
            6,
            false,
        ),
        (
            "let x=[0];let n=x[0];x[0]=1;w.x.row[0]=n;",
            "let x=[0];x[0]=1;let n=x[0];w.x.row[0]=n;",
            6,
            false,
        ),
        (
            "let f=||{w.x=b.x;};f();",
            "let f=||{w.x=c.x;};f();",
            4,
            true,
        ),
    ]);
}

#[test]
fn call_storage_bounded_snapshots_and_dispatch() {
    use crate::semantic::array_method_effects::returns::WITHOUT_PROOFS;
    for off in [false, true] {
        WITHOUT_PROOFS.set(off);
        for row in ["a", "[a[0]]"] {
            for (actions, bad) in [
                ("let z=y.row;y.row=[3];let f=||z;let b=f();b[0]=4;", true),
                ("y.row=[3];let z=y.row;let f=||z;let b=f();b[0]=4;", false),
                ("let z=y.row;let f=||{z[0]=4;};let g=f;y.row=[3];g();", true),
                ("let f=||{y.row[0]=4;};let g=f;y.row=[3];g();", false),
                ("let f=||{y.row[0]=4;};let g=f;g();y.row=[3];", true),
                ("let f=||{y.row[0]=4;};y.row=[3];", false),
            ] {
                check_capabilities(
                    &format!(
                        "class V{{pub row:Array<i64>;}}fn test(a:Array<i64>){{let x:Option<V>=Some(new V({row}));let y=x.unwrap();{actions}}}"
                    ),
                    (row == "a" && bad).then_some(ErrorCode::E0301),
                );
            }
        }
        WITHOUT_PROOFS.set(false);
    }
}

#[test]
fn call_storage_bounded_cycle_ports() {
    use super::replay::{REPLAY_WRITES, ROWS};
    for mutual in [false, true] {
        let next = if mutual { "g" } else { "f" };
        for value in ["a", "[1]"] {
            let src = format!(
                "class V{{pub row:Array<i64>;}}
                fn f(x:&mut V,j:i64)->V{{if j==0{{return x;}}return {next}(&mut x,j-1);}}
                fn g(x:&mut V,j:i64)->V{{f(&mut x,j)}}
                fn set(x:&mut V,j:i64){{x.row[0]=9;if j>0{{set(&mut x,j-1);}}}}
                fn test(a:Array<i64>){{let mut x=new V({value});let mut selected=f(&mut x,2);set(&mut selected,1);}}"
            );
            ROWS.set(0);
            REPLAY_WRITES.set(0);
            check_capabilities(&src, (value == "a").then_some(ErrorCode::E0301));
            println!(
                "cycle {mutual} {value} rows={} writes={}",
                ROWS.get(),
                REPLAY_WRITES.get()
            );
            assert!((1..=8).contains(&ROWS.get()));
        }
    }
}

#[test]
fn call_storage_bounded_relative_pairs() {
    for (ty, read, arg) in [("V", "s.row", ""), ("W", "s.v.row", ".wrap()")] {
        for (first, last, bad) in [
            ("x,p,x,q", "x", false),
            ("x,q,x,p", "x", true),
            ("x,p,x,x", "x", true),
            ("x,q,x,x", "x", false),
            ("x,p,y,q", "x", true),
            ("y,q,x,p", "y", false),
            ("x,p,y,q", "y", false),
            ("y,q,x,p", "x", true),
            ("y,p,x,q", "y", true),
            ("y,p,x,q", "x", false),
        ] {
            let mut it = first.split(',');
            let (a, b, c, d) = (
                it.next().unwrap(),
                it.next().unwrap(),
                it.next().unwrap(),
                it.next().unwrap(),
            );
            let src=format!("class W{{pub v:V;}}class V{{pub row:Array<i64>;pub fn wrap(self)->W{{new W(self)}}}}
                fn set(t:&mut V,s:&mut {ty}){{t.row={read};}}
                fn inner(t:&mut V,s:&mut {ty}){{set(&mut t,&mut s);println(1);}}
                fn outer(t:&mut V,s:&mut {ty}){{inner(&mut t,&mut s);println(2);}}
                fn both(a:&mut V,b:&mut V,c:&mut V,d:&mut V){{let mut first=b{arg};outer(&mut a,&mut first);let mut second=d{arg};outer(&mut c,&mut second);}}
                fn test(a:Array<i64>){{let mut x=new V([0]);let mut y=new V([1]);let mut p=new V(a);let mut q=new V([2]);let mut aa={a};let mut bb={b};let mut cc={c};let mut dd={d};both(&mut aa,&mut bb,&mut cc,&mut dd);{last}.row[0]=42;}}");
            check_capabilities(&src, bad.then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_subscriber_local_projections() {
    for (getter, inner, copy) in [
        ("s.row", "let mut z=new V(s.row);set(&mut t,&mut z);", false),
        ("return true?s.row:s.row;", "set(&mut t,&mut s);", false),
        (
            "let mut z=[s.row];return z[0];",
            "set(&mut t,&mut s);",
            false,
        ),
        (
            "let mut z=[s];return z[0].row;",
            "set(&mut t,&mut s);",
            false,
        ),
        (
            "let z:Option<Array<i64>>=Some(s.row);return z.unwrap();",
            "set(&mut t,&mut s);",
            false,
        ),
        ("return true?[0]:s.row;", "set(&mut t,&mut s);", false),
        (
            "let mut z=[s.row,[0]];return z[0];",
            "set(&mut t,&mut s);",
            false,
        ),
        (
            "let mut z=new V([0]);let a=z;a.row=s.row;return z.row;",
            "set(&mut t,&mut s);",
            false,
        ),
        (
            "let mut z=new V(s.row);let a=z;a.row=[0];return z.row;",
            "set(&mut t,&mut s);",
            true,
        ),
        (
            "let mut z=new V(s.row);return z.row;",
            "set(&mut t,&mut s);",
            false,
        ),
        (
            "if true{return s.row;}return s.row;",
            "set(&mut t,&mut s);",
            false,
        ),
        (
            "let mut z=[s.row];return true?z[0]:[0];",
            "set(&mut t,&mut s);",
            false,
        ),
        (
            "let mut z=[new V(s.row)];return z[0].row;",
            "let mut z=new V(true?s.row:s.row);set(&mut t,&mut z);",
            false,
        ),
        (
            "s.row",
            "let mut z=new V([0]);z.row=s.row;set(&mut t,&mut z);",
            false,
        ),
        (
            "s.row",
            "let mut z=new V(s.row);z.row=[0];set(&mut t,&mut z);",
            true,
        ),
    ] {
        let rhs = if getter == "s.row" { "s.row" } else { "get(s)" };
        for (args, borrowed) in [
            ("x,q,y,p", false),
            ("x,p,x,q", false),
            ("x,q,x,p", true),
            ("x,p,y,q", true),
        ] {
            let bindings = args
                .split(',')
                .enumerate()
                .map(|(i, v)| format!("let mut arg{i}={v};"))
                .collect::<String>();
            let args = (0..4)
                .map(|i| format!("&mut arg{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let src = format!(
                "class V{{pub row:Array<i64>;}}
                fn get(s:V)->Array<i64>{{{getter}}}
                fn set(t:&mut V,s:&mut V){{t.row={rhs};}}
                fn inner(t:&mut V,s:&mut V){{{inner}println(1);}}
                fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}
                fn both(a:&mut V,b:&mut V,c:&mut V,d:&mut V){{outer(&mut a,&mut b);outer(&mut c,&mut d);}}
                fn test(a:Array<i64>){{let mut x=new V([0]);let mut y=new V([1]);let mut p=new V(a);let mut q=new V([2]);{bindings}both({args});x.row[0]=42;}}");
            check_capabilities(&src, (borrowed && !copy).then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_subscriber_definition_sharing() {
    use crate::semantic::array_method_effects::storage::SUBSCRIBER_EDGES;
    for depth in [1, 4, 16] {
        let mut chain = String::from("let z0=[s.row];");
        for i in 1..depth {
            let j = i - 1;
            chain.push_str(&format!("let z{i}=[z{j}[0],z{j}[0]];"));
        }
        for calls in [2, 8, 32] {
            let body = "outer(&mut x,&mut p);outer(&mut x,&mut q);".repeat(calls / 2);
            let last = depth - 1;
            let src=format!("class V{{pub row:Array<i64>;}}
                fn get(s:V)->Array<i64>{{{chain}return z{last}[0];}}
                fn set(t:&mut V,s:&mut V){{t.row=get(s);}}
                fn inner(t:&mut V,s:&mut V){{set(&mut t,&mut s);println(1);}}
                fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}
                fn both(x:&mut V,p:&mut V,q:&mut V){{{body}}}
                fn test(a:Array<i64>){{let mut x=new V([0]);let mut p=new V(a);let mut q=new V([2]);both(&mut x,&mut p,&mut q);x.row[0]=42;}}");
            SUBSCRIBER_EDGES.set(0);
            check_capabilities(&src, None);
            let edges = SUBSCRIBER_EDGES.get();
            println!("subscriber definitions {depth} {calls} {edges}");
            // Each holder contributes one element slot. Each holder
            // after the first also joins two independently evaluated reads.
            assert_eq!(edges, (depth + 2 * (depth - 1)) * calls);
        }
    }
}

#[test]
fn call_storage_subscriber_weak_collection_updates() {
    for getter in [
        "let z=Map<i64,Array<i64>>::new();z.insert(1,s.row);return z.get(1).unwrap();",
        "let mut z=[[0]];z.push(s.row);return z[1];",
        "let z=[[0]];z[0]=s.row;return z[0];",
        "let z=[s.row];z.push([0]);return z[0];",
        "let z=[s.row];let old=z[0];z.push([0]);return old;",
        "let z=[[0]];let alias=z;alias.push(s.row);return z[1];",
        "let z=[[0]];if true{z.push(s.row);}return z[1];",
        "let z=[[0]];z.push(s.row);z.push([0]);return z[1];",
        "let z=Map<i64,Array<i64>>::new();z.insert(1,s.row);z.insert(2,[0]);return z.get(1).unwrap();",
    ] {
        for (args, bad) in [
            ("x,q,y,p", false),
            ("x,p,x,q", false),
            ("x,q,x,p", true),
            ("x,p,y,q", true),
        ] {
            let bindings = args
                .split(',')
                .enumerate()
                .map(|(i, v)| format!("let mut arg{i}={v};"))
                .collect::<String>();
            let args = (0..4)
                .map(|i| format!("&mut arg{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let src = format!(
                "import std::collections::Map;class V{{pub row:Array<i64>;}}
                fn get(s:V)->Array<i64>{{{getter}}}
                fn set(t:&mut V,s:&mut V){{t.row=get(s);}}
                fn inner(t:&mut V,s:&mut V){{set(&mut t,&mut s);println(1);}}
                fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}
                fn both(a:&mut V,b:&mut V,c:&mut V,d:&mut V){{outer(&mut a,&mut b);outer(&mut c,&mut d);}}
                fn test(a:Array<i64>){{let mut x=new V([0]);let mut y=new V([1]);let mut p=new V(a);let mut q=new V([2]);{bindings}both({args});x.row[0]=42;}}"
            );
            check_capabilities(&src, bad.then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_subscriber_loop_updates() {
    for (getter, borrowed) in [
        (
            "let z=[[0]];for i in 0..1 {let v=new V(s.row);z[i]=v.row;}return z[0];",
            true,
        ),
        (
            "let z=[[0]];for i in 0..1 {let v=[s.row];z[i]=v[0];}return z[0];",
            true,
        ),
        (
            "let z=new V([0]);for i in 0..1 {let v=new V(s.row);z.row=v.row;}return z.row;",
            true,
        ),
        (
            "let z=new V([0]);if true {z.row=s.row;return z.row;}return z.row;",
            true,
        ),
        (
            "let z=new V([0]);for i in 0..1 {z.row=s.row;return z.row;}return z.row;",
            true,
        ),
        (
            "let z=new V([0]);for i in 0..2 {let v=[[s.row]];if i==1 {z.row=v[0][0];return z.row;}}return z.row;",
            true,
        ),
        (
            "let m=Map<i64,Array<i64>>::new();for i in 0..2 {let v=new V(s.row);m.insert(i,v.row);if i==1 {return m.get(1).unwrap();}}return [1];",
            true,
        ),
        (
            "let z=new V([0]);if true {z.row=s.row;return [1];}return z.row;",
            false,
        ),
        (
            "let z=new V([0]);for i in 0..1 {z.row=s.row;return [1];}return z.row;",
            false,
        ),
        (
            "let z=new V([0]);for i in 0..2 {let v=new V(z.row);z.row=s.row;if i==1 {return v.row;}}return [1];",
            true,
        ),
        (
            "let m=Map<i64,Array<i64>>::new();for i in 0..2 {let v=[s.row];m.insert(i,v[0]);if i==1 {return m.get(i).unwrap();}}return [0];",
            true,
        ),
        (
            "let z=new V([0]);for i in 0..2 {let v=new V(s.row);if i==1 {z.row=v.row;break;}continue;}return z.row;",
            true,
        ),
        (
            "let z=[[0]];for i in 0..2 {let v=new V(s.row);z[i-i]=v.row;if i==1 {return z[0];}}return z[0];",
            true,
        ),
        (
            "let z=new V(s.row);if true {let saved=z.row;z.row=[1];return saved;}return [0];",
            true,
        ),
        (
            "let z=new V([0]);if true {let saved=z.row;z.row=s.row;return saved;}return z.row;",
            false,
        ),
        (
            "let z=new V([0]);for i in 0..2 {let v=[s.row];if i==0 {z.row=v[0];continue;}return z.row;}return [0];",
            true,
        ),
        ("let z=[[0]];for i in 0..1 {z[i]=s.row;}return z[0];", true),
        (
            "let mut z=[[0]];for i in 0..1 {z.push(s.row);}return z[1];",
            true,
        ),
        (
            "let z=Map<i64,Array<i64>>::new();for i in 0..1 {z.insert(i,s.row);}return z.get(0).unwrap();",
            true,
        ),
        (
            "let z=new V([0]);for i in 0..1 {z.row=s.row;}return z.row;",
            true,
        ),
        (
            "let z=[[0]];for i in 0..1 {println(i);}z[0]=s.row;return z[0];",
            true,
        ),
        (
            "let mut x=new V([0]);let mut y=new V([0]);for i in 0..2 {x.row=y.row;y.row=s.row;}return x.row;",
            true,
        ),
        (
            "let mut x=new V([0]);let mut y=[[0]];for i in 0..2 {x.row=y[0];y[0]=s.row;}return x.row;",
            true,
        ),
        (
            "let mut x=new V([0]);for i in 0..2 {for j in 0..2 {x.row=s.row;}}return x.row;",
            true,
        ),
        (
            "let mut x=new V([0]);for i in 0..2 {x.row=s.row;if i==1 {break;}x.row=[0];}return x.row;",
            true,
        ),
        (
            "let mut x=new V([0]);for i in 0..2 {x.row=s.row;if i==1 {continue;}x.row=[0];}return x.row;",
            true,
        ),
        (
            "let mut x=new V(s.row);for i in 0..s.row.len() {x.row=[0];}return x.row;",
            true,
        ),
        (
            "let mut x=[[0]];for i in 0..2 {x[0]=s.row;x[0]=[1];}return x[0];",
            true,
        ),
        (
            "let mut x=new V([0]);let old=x.row;for i in 0..2 {x.row=s.row;}return old;",
            false,
        ),
        (
            "let mut x=new V([0]);for i in 0..2 {x.row=s.row;}x.row=[2];return x.row;",
            false,
        ),
        (
            "let mut x=new V([0]);for i in 0..2 {x.row=s.row;x.row=[1];}return x.row;",
            false,
        ),
        (
            "let mut x=new V([0]);for i in 0..1 {x.row=[s.row[i]];}return x.row;",
            false,
        ),
        (
            "let mut x=new V([0]);while s.row.len()>0 {x.row=s.row;break;}return x.row;",
            true,
        ),
        (
            "let mut x=new V(s.row);while true {x.row=[1];break;}return x.row;",
            false,
        ),
    ] {
        for (args, bad) in [
            ("x,q,y,p", false),
            ("x,p,x,q", false),
            ("x,q,x,p", true),
            ("x,p,y,q", true),
        ] {
            let bindings = args
                .split(',')
                .enumerate()
                .map(|(i, v)| format!("let mut arg{i}={v};"))
                .collect::<String>();
            let args = (0..4)
                .map(|i| format!("&mut arg{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let src = format!(
                "import std::collections::Map;class V{{pub row:Array<i64>;}}
                fn get(s:V)->Array<i64>{{{getter}}}
                fn set(t:&mut V,s:&mut V){{t.row=get(s);}}
                fn inner(t:&mut V,s:&mut V){{set(&mut t,&mut s);println(1);}}
                fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}
                fn both(a:&mut V,b:&mut V,c:&mut V,d:&mut V){{outer(&mut a,&mut b);outer(&mut c,&mut d);}}
                fn test(a:Array<i64>){{let mut x=new V([0]);let mut y=new V([1]);let mut p=new V(a);let mut q=new V([2]);{bindings}both({args});x.row[0]=42;}}"
            );
            check_capabilities(&src, (bad && borrowed).then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_subscriber_nested_composition() {
    use crate::semantic::array_method_effects::storage::{
        COMPOSE_VISITS, OUTPUT_WRITES, TRANSFER_VISITS,
    };
    for depth in [4, 8, 16, 32, 64] {
        let mut src =
            String::from("class V{pub row:Array<i64>;}fn set(t:&mut V,s:&mut V){t.row=s.row;}");
        let mut prev = "set".to_string();
        for i in 0..depth {
            src.push_str(&format!(
                "fn h{i}(t:&mut V,s:&mut V){{{prev}(&mut t,&mut s);t.row=s.row;println(1);}}"
            ));
            prev = format!("h{i}");
        }
        src.push_str("fn both(x:&mut V,q:&mut V){");
        for i in (0..depth).rev() {
            src.push_str(&format!("h{i}(&mut x,&mut q);"));
        }
        src.push_str(
            "}fn test(a:Array<i64>){let mut x=new V(a);let mut q=new V([1]);both(&mut x,&mut q);x.row[0]=42;}",
        );
        for (case, program, bad) in [
            ("distinct", src.clone(), false),
            (
                "alias",
                src.replace(
                    "both(&mut x,&mut q);",
                    "let mut alias=x;both(&mut x,&mut alias);",
                ),
                true,
            ),
        ] {
            COMPOSE_VISITS.set(0);
            TRANSFER_VISITS.set(0);
            OUTPUT_WRITES.set(0);
            check_capabilities(&program, bad.then_some(ErrorCode::E0301));
            let (compose, visits, writes) = (
                COMPOSE_VISITS.get(),
                TRANSFER_VISITS.get(),
                OUTPUT_WRITES.get(),
            );
            println!("nested transfers {case} {depth} {compose} {visits} {writes}");
            assert!((1..=8 * depth).contains(&compose));
            assert!((1..=8 * depth).contains(&visits));
            assert!((1..=4 * depth).contains(&writes));
        }
    }
}

#[test]
fn call_storage_subscriber_projected_composition() {
    use crate::semantic::array_method_effects::storage::{
        COMPOSE_VISITS, OUTPUT_WRITES, TRANSFER_VISITS,
    };
    for (kind, statement) in [
        (
            "cycle",
            "let mut z=new V(s.row);for i in 0..1 {z.row=s.row;}t.row=z.row;",
        ),
        (
            "combined",
            "let mut z=new V(s.row);for i in 0..2 {let v=[s.row];if i==0 {z.row=v[0];}else{z.row=s.row;}}t.row=z.row;",
        ),
        ("literal", "let mut z=[s.row];t.row=z[0];"),
        ("updated", "let mut z=[[0]];z[0]=s.row;t.row=z[0];"),
        ("nested", "let mut z=[[s.row]];t.row=z[0][0];"),
        (
            "map",
            "let mut z=Map<i64,Array<i64>>::new();z.insert(1,s.row);t.row=z.get(1).unwrap();",
        ),
        (
            "fields",
            "let mut z=new V([0]);if true {z.row=s.row;}else{z.row=s.row;}t.row=z.row;",
        ),
    ] {
        for depth in [4, 8, 16, 32, 64] {
            let mut src = String::from(
                "import std::collections::Map;class V{pub row:Array<i64>;}fn set(t:&mut V,s:&mut V){t.row=s.row;}",
            );
            let mut prev = "set".to_string();
            for i in 0..depth {
                src.push_str(&format!(
                    "fn h{i}(t:&mut V,s:&mut V){{{prev}(&mut t,&mut s);{statement}println(1);}}"
                ));
                prev = format!("h{i}");
            }
            src.push_str("fn both(x:&mut V,q:&mut V){");
            for i in (0..depth).rev() {
                src.push_str(&format!("h{i}(&mut x,&mut q);"));
            }
            src.push_str(
                "}fn test(a:Array<i64>){let mut x=new V(a);let mut q=new V([1]);both(&mut x,&mut q);x.row[0]=42;}",
            );
            for (case, program, bad) in [
                ("distinct", src.clone(), false),
                (
                    "alias",
                    src.replace(
                        "both(&mut x,&mut q);",
                        "let mut alias=x;both(&mut x,&mut alias);",
                    ),
                    true,
                ),
            ] {
                COMPOSE_VISITS.set(0);
                TRANSFER_VISITS.set(0);
                OUTPUT_WRITES.set(0);
                check_capabilities(&program, bad.then_some(ErrorCode::E0301));
                let (compose, visits, writes) = (
                    COMPOSE_VISITS.get(),
                    TRANSFER_VISITS.get(),
                    OUTPUT_WRITES.get(),
                );
                let (group, work, reads, stores) = match kind {
                    "cycle" | "combined" => ("cyclic", 32, 16, 2),
                    "nested" => ("local", 16, 8, 2),
                    "map" => ("local", 26, 12, 2),
                    "fields" => ("local", 40, 20, 6),
                    _ => ("projected", 16, 8, 4),
                };
                println!("{group} transfers {kind} {case} {depth} {compose} {visits} {writes}");
                assert!((1..=work * depth).contains(&compose));
                assert!((1..=reads * depth).contains(&visits));
                assert!((1..=stores * depth).contains(&writes));
            }
        }
    }
}

#[test]
fn call_storage_subscriber_exit_fanout() {
    use crate::semantic::array_method_effects::storage::{
        COMPOSE_VISITS, DEPENDENCY_VISITS, OUTPUT_WRITES, SUBSCRIBER_EDGES, TRANSFER_VISITS,
    };
    for depth in [4, 8, 16, 32] {
        let mut prefix = String::from("class V{pub row:Array<i64>;}
            fn get(s:V)->Array<i64>{let mut z=new V(s.row);for i in 0..1 {let v=[s.row];z.row=v[0];return z.row;}return z.row;}
            fn set(t:&mut V,s:&mut V){t.row=s.row;}");
        let mut prev = "set".to_string();
        for i in 0..depth {
            prefix.push_str(&format!(
                "fn h{i}(t:&mut V,s:&mut V){{{prev}(&mut t,&mut s);t.row=get(s);println(1);}}"
            ));
            prev = format!("h{i}");
        }
        let calls = (0..depth)
            .rev()
            .map(|i| format!("h{i}(&mut x,&mut q);"))
            .collect::<String>();
        let forward = (0..depth)
            .map(|i| format!("h{i}(&mut x,&mut q);"))
            .collect::<String>();
        for order in [&calls, &forward] {
            let paired = order.replace("(&mut x,&mut q)", "(&mut a,&mut b)")
                + &order.replace("(&mut x,&mut q)", "(&mut c,&mut d)");
            for (args, bad) in [
                ("x,q,y,p", false),
                ("x,p,x,q", false),
                ("x,q,x,p", true),
                ("x,p,y,q", true),
            ] {
                let bindings = args
                    .split(',')
                    .enumerate()
                    .map(|(i, v)| format!("let mut arg{i}={v};"))
                    .collect::<String>();
                let args = (0..4)
                    .map(|i| format!("&mut arg{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let src = format!("{prefix}fn both(a:&mut V,b:&mut V,c:&mut V,d:&mut V){{{paired}}}
                fn test(a:Array<i64>){{let mut x=new V([0]);let mut y=new V([1]);let mut p=new V(a);let mut q=new V([2]);{bindings}both({args});x.row[0]=42;}}");
                check_capabilities(&src, bad.then_some(ErrorCode::E0301));
            }
        }
        for fan in [1, 2, 4] {
            let body = calls.repeat(fan);
            for (arg, bad) in [("q", false), ("x", true)] {
                let src = format!("{prefix}fn both(x:&mut V,q:&mut V){{{body}}}
                    fn test(a:Array<i64>){{let mut x=new V(a);let mut q=new V([1]);let mut alias={arg};both(&mut x,&mut alias);x.row[0]=42;}}");
                COMPOSE_VISITS.set(0);
                DEPENDENCY_VISITS.set(0);
                OUTPUT_WRITES.set(0);
                SUBSCRIBER_EDGES.set(0);
                TRANSFER_VISITS.set(0);
                check_capabilities(&src, bad.then_some(ErrorCode::E0301));
                let (compose, dependencies, edges, visits, writes) = (
                    COMPOSE_VISITS.get(),
                    DEPENDENCY_VISITS.get(),
                    SUBSCRIBER_EDGES.get(),
                    TRANSFER_VISITS.get(),
                    OUTPUT_WRITES.get(),
                );
                println!(
                    "exit graph {arg} {depth} {fan} {compose} {dependencies} {edges} {visits} {writes}"
                );
                let size = depth * (fan + 1);
                assert!((1..=32 * size).contains(&compose));
                assert!((1..=128 * size).contains(&dependencies));
                assert!((1..=32 * size).contains(&edges));
                assert!((1..=8 * size).contains(&visits));
                assert!((1..=size).contains(&writes));
            }
        }
    }
}

#[test]
fn call_storage_subscriber_conditional_fields() {
    for (inner, copy) in [
        (
            "let mut z=new V([0]);if true {z.row=s.row;}else{z.row=s.row;}set(&mut t,&mut z);",
            false,
        ),
        (
            "let mut z=new V([0]);if true {z.row=s.row;}set(&mut t,&mut z);",
            false,
        ),
        (
            "let mut z=new V(s.row);if true {z.row=[0];}else{z.row=[1];}set(&mut t,&mut z);",
            true,
        ),
        (
            "let mut z=new V([0]);if true {z.row=s.row;}else{z.row=[1];}set(&mut t,&mut z);",
            false,
        ),
        (
            "let mut z=new V(s.row);if true {z.row=[0];}set(&mut t,&mut z);",
            false,
        ),
        (
            "let mut z=new V([0]);if true {if true {z.row=s.row;}else{z.row=s.row;}}else{z.row=[0];}set(&mut t,&mut z);",
            false,
        ),
    ] {
        for (args, borrowed) in [
            ("x,q,y,p", false),
            ("x,p,x,q", false),
            ("x,q,x,p", true),
            ("x,p,y,q", true),
        ] {
            let bindings = args
                .split(',')
                .enumerate()
                .map(|(i, v)| format!("let mut arg{i}={v};"))
                .collect::<String>();
            let args = (0..4)
                .map(|i| format!("&mut arg{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let src = format!(
                "class V{{pub row:Array<i64>;}}
                fn set(t:&mut V,s:&mut V){{t.row=s.row;}}
                fn inner(t:&mut V,s:&mut V){{{inner}println(1);}}
                fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}
                fn both(a:&mut V,b:&mut V,c:&mut V,d:&mut V){{outer(&mut a,&mut b);outer(&mut c,&mut d);}}
                fn test(a:Array<i64>){{let mut x=new V([0]);let mut y=new V([1]);let mut p=new V(a);let mut q=new V([2]);{bindings}both({args});x.row[0]=42;}}");
            check_capabilities(&src, (borrowed && !copy).then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_subscriber_nested_observations() {
    for (body, bad) in [
        ("let saved=t.row;t.row=[0];u.row=saved;", true),
        (
            "let mut z=new V(t.row);for i in 0..1 {z.row=t.row;}t.row=[0];u.row=z.row;",
            true,
        ),
        (
            "t.row=[0];let mut z=new V(t.row);for i in 0..1 {z.row=t.row;}u.row=z.row;",
            false,
        ),
        ("let mut z=[t.row];t.row=[0];u.row=z[0];", true),
        ("let mut z=[[t.row]];t.row=[0];u.row=z[0][0];", true),
        (
            "let mut z=Map<i64,Array<i64>>::new();z.insert(1,t.row);t.row=[0];u.row=z.get(1).unwrap();",
            true,
        ),
        (
            "let mut z=new V([0]);if true {z.row=t.row;}else{z.row=t.row;}t.row=[0];u.row=z.row;",
            true,
        ),
        ("let mut z=[[0]];z[0]=t.row;t.row=[0];u.row=z[0];", true),
        ("let mut z=[[0]];t.row=[0];z[0]=t.row;u.row=z[0];", false),
        ("let mut z=[t.row,[0]];z[1]=[0];t.row=[0];u.row=z[0];", true),
        (
            "let mut z=[[0]];z[0]=[0];let a=z;a[0]=t.row;t.row=[0];u.row=z[0];",
            true,
        ),
        (
            "let mut z=[[0]];z[0]=[0];if true{z[0]=t.row;}t.row=[0];u.row=z[0];",
            true,
        ),
        ("t.row=[0];let saved=t.row;u.row=saved;", false),
        ("let saved=v.row;t.row=[0];u.row=saved;", true),
        ("t.row=[0];let saved=v.row;u.row=saved;", false),
    ] {
        let src=format!("import std::collections::Map;class V{{pub row:Array<i64>;}}
        fn leaf(t:&mut V,s:&mut V){{t.row=s.row;}}
        fn base(t:&mut V,s:&mut V){{leaf(&mut t,&mut s);println(1);}}
        fn mid(t:&mut V,s:&mut V,u:&mut V,v:&mut V){{base(&mut t,&mut s);{body}}}
        fn top(t:&mut V,s:&mut V,u:&mut V,v:&mut V){{mid(&mut t,&mut s,&mut u,&mut v);println(2);}}
        fn both(t:&mut V,s:&mut V,u:&mut V){{let mut alias=t;top(&mut t,&mut s,&mut u,&mut alias);top(&mut t,&mut s,&mut u,&mut alias);base(&mut t,&mut s);}}
        fn test(a:Array<i64>){{let mut x=new V([0]);let mut y=new V([1]);let mut p=new V(a);both(&mut x,&mut p,&mut y);y.row[0]=42;}}");
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
    }
    for (body, before) in [
        ("let n=[0][9];t.row=[0];", true),
        ("t.row=[0];let n=[0][9];", false),
    ] {
        for (source, borrowed) in [("a", true), ("[a[0]]", false)] {
            let src = format!(
                "class V{{pub row:Array<i64>;}}
                fn set(t:&mut V,s:&mut V){{t.row=s.row;}}
                fn base(t:&mut V,s:&mut V){{t.row=[2];set(&mut t,&mut s);}}
                fn mid(t:&mut V,s:&mut V){{base(&mut t,&mut s);{body}}}
                fn top(t:&mut V,s:&mut V){{mid(&mut t,&mut s);println(2);}}
                fn both(t:&mut V,s:&mut V){{top(&mut t,&mut s);top(&mut t,&mut s);base(&mut t,&mut s);t.row=[0];}}
                fn test(a:Array<i64>){{let mut x=new V([0]);let mut p=new V({source});
                    defer match recover(){{Some(info)=>{{x.row[0]=42;}},None=>{{}}}}
                    both(&mut x,&mut p);}}"
            );
            check_capabilities(&src, (before && borrowed).then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_subscriber_return_versions() {
    for (setter, inner, replaces) in [
        ("", "t.row=get(s);", false),
        ("", "t.row=[get(s)[0]];", true),
        (
            "t.row=s.row;t.row=[get(t)[0]];",
            "set(&mut t,&mut s);",
            true,
        ),
        ("t.row=get(s);", "set(&mut t,&mut s);", false),
        ("t.row=[0];t.row=s.row;", "set(&mut t,&mut s);", false),
        ("t.row=s.row;t.row=s.row;", "set(&mut t,&mut s);", false),
        ("t.row=s.row;t.row=t.row;", "set(&mut t,&mut s);", false),
        (
            "let old=get(s);t.row=[0];t.row=old;",
            "set(&mut t,&mut s);",
            false,
        ),
        ("t.row=[0];t.row=get(s);", "set(&mut t,&mut s);", false),
        ("t.row=s.row;t.row=[0];", "set(&mut t,&mut s);", true),
    ] {
        for (args, bad) in [
            ("x,q,y,p", false),
            ("x,p,x,q", false),
            ("x,q,x,p", true),
            ("x,p,y,q", true),
        ] {
            let bindings = args
                .split(',')
                .enumerate()
                .map(|(i, v)| format!("let mut arg{i}={v};"))
                .collect::<String>();
            let args = (0..4)
                .map(|i| format!("&mut arg{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let src=format!("class V{{pub row:Array<i64>;}}
                fn get(s:V)->Array<i64>{{s.row}}
                fn set(t:&mut V,s:&mut V){{{setter}}}
                fn inner(t:&mut V,s:&mut V){{{inner}println(1);}}
                fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}
                fn both(a:&mut V,b:&mut V,c:&mut V,d:&mut V){{outer(&mut a,&mut b);outer(&mut c,&mut d);}}
                fn test(a:Array<i64>){{let mut x=new V([0]);let mut y=new V([1]);let mut p=new V(a);let mut q=new V([2]);{bindings}both({args});x.row[0]=42;}}");
            check_capabilities(&src, (bad && !replaces).then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_subscriber_aliased_load_time() {
    for (body, bad) in [
        ("let saved=get(s);t.row=[0];t.row=saved;", true),
        ("t.row=[0];let saved=get(s);t.row=saved;", false),
        ("let saved=s.row;t.row=[0];t.row=saved;", true),
        ("t.row=[0];t.row=s.row;", false),
    ] {
        let src = format!(
            "class V{{pub row:Array<i64>;}}
            fn get(s:V)->Array<i64>{{s.row}}
            fn set(t:&mut V,s:&mut V){{{body}}}
            fn inner(t:&mut V,s:&mut V){{set(&mut t,&mut s);println(1);}}
            fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}
            fn both(x:&mut V,p:&mut V){{outer(&mut x,&mut p);let mut alias=x;outer(&mut x,&mut alias);}}
            fn test(a:Array<i64>){{let mut x=new V([0]);let mut p=new V(a);both(&mut x,&mut p);x.row[0]=42;}}"
        );
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
    }
}

#[test]
fn call_storage_reassigned_callback_observes_invocation_version() {
    for (body, bad) in [
        ("cb=||{};run();", false),
        ("run();cb=||{};", true),
        ("cb=||{};run();cb=||{x[0]=1;};run();", true),
        (
            "cb=||{};let mut assign=||{cb=||{x[0]=1;};};assign();run();",
            true,
        ),
        ("let mut assign=||{cb=||{};};assign();run();", false),
    ] {
        let src = format!(
            "fn test(a:Array<i64>){{let x=a;let mut cb=||{{x[0]=42;}};let mut run=||{{cb();}};{body}}}"
        );
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
    }
}

#[test]
fn call_storage_subscriber_partial_commits() {
    for (body, bad) in [
        (
            "if true {t.row=s.row;let n=[0][9];}else{t.row=[0];}t.row=[0];",
            true,
        ),
        ("defer {t.row=s.row;}let n=[0][9];", true),
        ("t.row=s.row;let n=[0][9];t.row=[0];", true),
        ("t.row=s.row;t.row=[0];let n=[0][9];", false),
        (
            "let mut z=new V(s.row);t.row=z.row;let n=[0][9];t.row=[0];",
            true,
        ),
        (
            "let mut z=new V(s.row);t.row=z.row;t.row=[0];let n=[0][9];",
            false,
        ),
    ] {
        let src = format!(
            "class V{{pub row:Array<i64>;}}
            fn set(t:&mut V,s:&mut V){{{body}}}
            fn inner(t:&mut V,s:&mut V){{set(&mut t,&mut s);println(1);}}
            fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}
            fn both(t:&mut V,s:&mut V){{outer(&mut t,&mut s);outer(&mut t,&mut s);}}
            fn test(a:Array<i64>){{let mut x=new V([0]);let mut p=new V(a);
                defer match recover(){{Some(info)=>{{x.row[0]=42;}},None=>{{}}}}
                both(&mut x,&mut p);}}"
        );
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
    }
}

#[test]
fn call_storage_reactivated_callback_check() {
    use super::replay::REACTIVATIONS;
    for row in ["a", "[a[0]]"] {
        for restore in ["", "inner();"] {
            let src = format!(
                "fn test(a:Array<i64>){{let x={row};let mut f=||{{x[0]=42;}};
                let original=f;let mut inner=||{{f=original;}};
                let keep=inner;inner=keep;
                let mut outer=||{{f=||{{}};{restore}}};
                let keep_outer=outer;outer=keep_outer;outer();f();}}"
            );
            REACTIVATIONS.set(0);
            check_capabilities(
                &src,
                (row == "a" && !restore.is_empty()).then_some(ErrorCode::E0301),
            );
            assert_eq!(REACTIVATIONS.get(), usize::from(!restore.is_empty()));
        }
    }
}

#[test]
fn call_storage_nested_callback_rows() {
    use super::replay::{CALLBACK_PROBES, CALLBACK_ROWS};
    for d in [2, 4, 8, 16] {
        for row in ["a", "[a[0]]"] {
            let mut src = format!("fn test(a:Array<i64>){{let x={row};let mut f0=||{{x[0]=42;}};");
            for i in 1..=d {
                let prev = i - 1;
                src.push_str(&format!("let mut f{i}=||{{f{prev}();f{prev}();}};"));
            }
            src.push_str(&format!("f{d}();}}"));
            CALLBACK_ROWS.set(0);
            CALLBACK_PROBES.set(0);
            let ds = errors(&src);
            // The two distinct invocation sites in the first forwarding
            // closure each retain a witness; deeper replay shares those sites.
            assert_eq!(
                ds.iter().map(|d| d.code).collect::<Vec<_>>(),
                vec![ErrorCode::E0301; if row == "a" { 2 } else { 0 }],
                "{src}: {ds:?}"
            );
            if ds.len() == 2 {
                assert_ne!(ds[0].labels[0].span, ds[1].labels[0].span);
            }
            let n = CALLBACK_ROWS.get();
            let probes = CALLBACK_PROBES.get();
            println!("callback rows {d} {row} {n} probes={probes}");
            assert!(probes <= 4 * d + 1, "{d} {probes}");
            assert!((1..=1 + 2 * d).contains(&n));
        }
    }
}

#[test]
fn call_storage_conditional_callback_versions() {
    // Keeping the captures uniform isolates field access from the
    // independent restriction on sharing a task-local closure.
    for (initial, left, right, bad) in [
        ("x[0]=1;", "", "", false),
        ("", "x[0]=2;", "", true),
        ("", "", "x[0]=3;", true),
    ] {
        for row in ["a", "[a[0]]"] {
            let src = format!(
                "fn test(a:Array<i64>){{let x={row};let mut cb=||{{let saved=x[0];{initial}}};
                let mut run=||{{cb();}};let mut invoke=||{{run();}};
                if a.len()==1{{cb=||{{let saved=x[0];{left}}};}}else{{cb=||{{let saved=x[0];{right}}};}}
                if a.len()==2{{invoke=||{{run();}};}}invoke();}}"
            );
            check_capabilities(&src, (bad && row == "a").then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_conditional_callback_keeps_capture_and_write_checks() {
    let src = "fn test(a:Array<i64>){let x=a;let mut cb=||{};
        let mut run=||{cb();};let mut invoke=||{run();};
        if a.len()==1{cb=||{x[0]=2;};}else{cb=||{};}
        if a.len()==2{invoke=||{run();};}invoke();}";
    let codes: Vec<_> = errors(src).into_iter().map(|d| d.code).collect();
    assert_eq!(codes, [ErrorCode::E2402, ErrorCode::E0301]);
}

#[test]
fn call_storage_reassigned_callback_rows() {
    use super::replay::{
        CALLBACK_PROBES, CALLBACK_ROWS, TARGET_EVENTS, TARGET_LOOKUPS, TARGET_SOLVES,
    };
    for d in [2, 4, 8, 16, 32, 64] {
        for row in ["a", "[a[0]]"] {
            for mode in ["last", "all", "branch", "branches"] {
                let mut src =
                    format!("fn test(a:Array<i64>){{let x={row};let mut cb0=||{{x[0]=42;}};");
                for i in 1..=d {
                    let prev = i - 1;
                    let binding = format!("cb{i}=||{{cb{prev}();cb{prev}();}};");
                    src.push_str(&format!("let mut {binding}"));
                    if matches!(mode, "all" | "branches") || i == d {
                        if matches!(mode, "branch" | "branches") {
                            src.push_str(&format!("if a.len()>0{{{binding}}}"));
                        } else {
                            src.push_str(&binding);
                        }
                    }
                }
                src.push_str(&format!("cb{d}();}}"));
                CALLBACK_ROWS.set(0);
                CALLBACK_PROBES.set(0);
                TARGET_LOOKUPS.set(0);
                TARGET_SOLVES.set(0);
                TARGET_EVENTS.set(0);
                let ds = errors(&src);
                assert_eq!(
                    ds.iter().map(|d| d.code).collect::<Vec<_>>(),
                    if row == "a" {
                        vec![ErrorCode::E0301; if mode == "branches" { 4 } else { 2 }]
                    } else {
                        vec![]
                    },
                    "{src}: {ds:?}"
                );
                let (n, p, l, s, e) = (
                    CALLBACK_ROWS.get(),
                    CALLBACK_PROBES.get(),
                    TARGET_LOOKUPS.get(),
                    TARGET_SOLVES.get(),
                    TARGET_EVENTS.get(),
                );
                println!("reassigned {mode} {d} {row} {n} {p} {l} {s} {e}");
                if mode == "branches" {
                    assert!(
                        n <= 8 * d && p <= 16 * d && l <= 32 * d && s == 1 && e <= 196 * d + 48,
                        "{d} {n} {p} {l} {s} {e}"
                    );
                    continue;
                }
                if mode != "branch" {
                    assert_eq!((n, p, l, s), (2 * d + 1, 4 * d - 1, 4 * d - 1, 0));
                }
                assert!(
                    n <= 2 * d + 4
                        && p <= 4 * d + 6
                        && l <= 4 * d + 6
                        && s <= 1
                        && e <= 96 * d + 48,
                    "{mode} {d} {n} {p} {l} {s} {e}"
                );
            }
        }
    }
}

#[test]
fn call_storage_bounded_unproved_prefixes() {
    use super::replay::{REPLAY_WRITES, ROWS};
    for depth in [3, 5, 7, 16, 64] {
        for (left, right) in [
            ("v.row[0]=Global::i;", "v.row[0]=Global::i;"),
            ("v.row=w.row;", "w.row=v.row;"),
            ("v.row[0]=Global::i+j;", "v.row[0]=Global::i+1;"),
        ] {
            let defs = forwarding_layout(depth, 2, "j", "j", "", "", |arm| {
                (if arm == 0 { left } else { right }, "")
            });
            ROWS.set(0);
            REPLAY_WRITES.set(0);
            check_capabilities(
                &format!(
                    "{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{let observe=||a.len();observe();s{depth}(&mut v,&mut w,0);}}"
                ),
                None,
            );
            println!(
                "unproved {depth} {left} {right} {} {}",
                ROWS.get(),
                REPLAY_WRITES.get()
            );
            assert_eq!(ROWS.get(), 1 + 2 * depth);
            assert_eq!(REPLAY_WRITES.get(), 4 * depth + 2);
        }
    }
}

#[test]
fn call_storage_tagged_cleanup_commits() {
    use crate::semantic::array_method_effects::returns::WITHOUT_PROOFS;
    for off in [false, true] {
        WITHOUT_PROOFS.set(off);
        for row in ["a", "[a[0]]"] {
            for (body, bad) in [
                ("w.x=y;let n=[0][9];w.x=c.x;", true),
                ("w.x=y;w.x=c.x;let n=[0][9];", false),
            ] {
                let source = format!(
                    "{FIELD_PAIR}fn test(a:Array<i64>,j:i64){{{FIELD_ARGS}b.x.row={row};
                    let r:Result<V,String>=Ok(match j{{0=>b.x,_=>b.x}});
                    let f=||{{let y=r.unwrap();{body}}};
                    defer match recover(){{Some(info)=>{{w.x.row[0]=42;}},None=>{{}}}}
                    defer {{f();}}}}"
                );
                check_capabilities(&source, (bad && row == "a").then_some(ErrorCode::E0301));
            }
        }
        WITHOUT_PROOFS.set(false);
    }
}

#[test]
fn call_storage_entry_checks_keep_subscriber_identity() {
    use super::replay::REPLAY_WRITES;
    for width in [1, 4] {
        for arms in [2, 4, 8] {
            let mut src = String::from(
                "fn take(a:Array<i64>,k:i64)->i64{a[k]+1}fn bind(a:Array<i64>)->i64{take(a,0)}fn put(x:&mut V,y:&mut V){x.row[0]=bind(y.row);}fn edit(x:&mut V,y:&mut V){x.row=y.row;}fn layer0(x:&mut V,y:&mut V){put(&mut x,&mut y);edit(&mut y,&mut x);}",
            );
            for i in 1..=width {
                let call = format!("layer{}(&mut x,&mut y);", i - 1);
                let mut body = call.clone();
                for j in 0..arms - 1 {
                    body = format!("if x.row[0]=={j}{{{call}}}else{{{body}}}");
                }
                src.push_str(&format!("fn layer{i}(x:&mut V,y:&mut V){{{body}}}"));
            }
            let call = format!("layer{width}(&mut v,&mut w);");
            let defs = forwarding_layout(3, 2, "j", "j", "", "", |i| {
                (
                    if i == 0 {
                        &call
                    } else {
                        "v.row[0]=w.row[0]+1;w.row=v.row;"
                    },
                    "",
                )
            });
            REPLAY_WRITES.set(0);
            check_capabilities(
                &format!(
                    "{src}{defs}fn test(v:&mut V,w:&mut V,a:Array<V>){{s3(&mut v,&mut w,0);}}"
                ),
                None,
            );
            assert_eq!(REPLAY_WRITES.get(), 14, "{arms} {width}");
        }
    }
}

#[test]
fn inferred_array_comparator_and_readiness() {
    for ty in ["Array", "Array<i64>"] {
        for body in [
            "ch.send(xs[0])=>{}default=>{}",
            "let a=ch.recv()=>{println(a);}sleep(xs[0])=>{}",
        ] {
            let test = format!("fn test(xs:{ty}){{let ch=Channel<i64>::new();select{{{body}}}}}");
            check_capabilities(&test, None);
            check_capabilities(
                &format!("{test}fn main(){{test([true]);}}"),
                Some(ErrorCode::E0201),
            );
        }
        for (decl, cmp) in [
            (
                format!("fn less(x:{ty},y:{ty})->bool{{x.len()<y.len()}}"),
                "less",
            ),
            (
                format!("fn size(x:{ty})->i64{{x.len()}}"),
                "|x,y|size(x)<size(y)",
            ),
        ] {
            for (arg, body) in [
                ("", "let v=[[2],[1]];v.sort_by(CMP);"),
                ("v:Array", "let rows=[v];rows.sort_by(CMP);"),
                ("a:Array", "a[0].sort_by(CMP);"),
            ] {
                let main = match arg {
                    "" => "test();",
                    "v:Array" => "test([2]);",
                    _ => "test([[[1],[2]]]);",
                };
                let body = format!(
                    "let mut comparator:fn(Array<i64>,Array<i64>)->bool={cmp};{}",
                    body.replace("CMP", "&mut comparator")
                );
                check_capabilities(
                    &format!("{decl}fn test({arg}){{{body}}}fn main(){{{main}}}"),
                    (arg == "a:Array").then_some(ErrorCode::E0301),
                );
            }
        }
    }
}

#[test]
fn call_storage_factory_identity() {
    for depth in [2, 5, 12] {
        let mut src = String::from(
            "class V{pub row:Array<i64>;}class Pair{pub x:V;pub y:V;}fn h0(s:V)->V{let z=new V([0]);z.row=s.row;return z;}",
        );
        for i in 1..=depth {
            src.push_str(&format!(
                "fn h{i}(s:V)->V{{let v=h{}(s);println(1);return v;}}",
                i - 1
            ));
        }
        for src in [
            &src,
            &src.replace("new V([0]);z.row=s.row;", "new V(s.row);"),
        ] {
            for (args, tail, bad) in [
                ("p,q", "pair.x.row[0]=42;", true),
                ("p,q", "pair.y.row[0]=42;", false),
                ("q,p", "pair.y.row[0]=42;", true),
                ("q,q", "pair.x.row=a;pair.y.row[0]=42;", false),
                ("p,q", "pair.x.row=a;pair.y.row[0]=42;", false),
                ("q,q", "let v=pair.x;v.row=a;pair.x.row[0]=42;", true),
            ] {
                let program=format!("{src}fn both(a:V,b:V)->Pair{{let x=h{depth}(a);let y=h{depth}(b);return new Pair(x,y);}}
            fn test(a:Array<i64>){{let p=new V(a);let q=new V([0]);let pair=both({args});{tail}}}");
                check_capabilities(&program, bad.then_some(ErrorCode::E0301));
                if tail == "pair.x.row=a;pair.y.row[0]=42;" {
                    check_capabilities(
                        &program.replace("new Pair(x,y)", "new Pair(x,x)"),
                        Some(ErrorCode::E0301),
                    );
                }
            }
        }
    }
}

#[test]
fn call_storage_joined_setter_outputs() {
    for body in [
        "if s.row[0]==2 {t.row=s.row;return;} t.row=[5];",
        "defer {t.row=s.row;} if s.row[0]==2 {return;}",
        "if s.row[0]==2 {t.row=s.row;}else{t.row=[5];}",
        "defer {t.row=s.row;}",
        "defer {if s.row[0]==2 {t.row=s.row;}else{t.row=[5];}}",
        "if true {t.row=[5];}else{t.row=s.row;}",
    ] {
        for (args, bad) in [("&mut p,&mut q", false), ("&mut q,&mut p", true)] {
            let program = format!(
                "class V{{pub row:Array<i64>;}}fn set(t:&mut V,s:&mut V){{{body}}}fn inner(t:&mut V,s:&mut V){{set(&mut t,&mut s);println(1);}}fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}fn both(x:&mut V,p:&mut V,q:&mut V){{outer(&mut x,&mut p);outer(&mut x,&mut q);}}fn test(a:Array<i64>){{let mut x=new V([0]);let mut p=new V(a);let mut q=new V([2]);both(&mut x,{args});x.row[0]=42;}}"
            );
            check_capabilities(&program, bad.then_some(ErrorCode::E0301));
        }
    }
    // One path skips the replacement. Its entry value must still reach
    // the caller even though another normal exit includes a commit.
    check_capabilities(
        "class V{pub row:Array<i64>;}fn set(t:&mut V,s:&mut V){if s.row[0]==2{return;}t.row=[5];}fn inner(t:&mut V,s:&mut V){set(&mut t,&mut s);println(1);}fn outer(t:&mut V,s:&mut V){inner(&mut t,&mut s);println(2);}fn both(x:&mut V,q:&mut V){outer(&mut x,&mut q);outer(&mut x,&mut q);}fn test(a:Array<i64>){let mut x=new V(a);let mut q=new V([2]);both(&mut x,&mut q);x.row[0]=42;}",
        Some(ErrorCode::E0301),
    );
}

#[test]
fn call_storage_projection_prefix_reuse() {
    use crate::semantic::array_method_effects::storage::PROJECTION_VISITS;
    for depth in [4, 8, 16, 32] {
        for stores in [1, 4, 8, 16, 32] {
            let src = format!(
                "class V{{pub row:Array<i64>;pub kids:Array<V>;}}fn set(t:&mut V,s:&mut V){{let u=s{}.row;{}}}fn inner(t:&mut V,s:&mut V){{set(&mut t,&mut s);println(1);}}fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}fn both(x:&mut V,p:&mut V,q:&mut V){{outer(&mut x,&mut p);outer(&mut x,&mut q);}}fn test(a:Array<i64>){{let mut x=new V([0],[]);let mut p=new V(a,[]);let mut q=new V([1],[]);p.kids.push(p);q.kids.push(q);both(&mut x,&mut p,&mut q);x.row[0]=42;}}",
                ".kids[0]".repeat(depth),
                "t.row=u;".repeat(stores)
            );
            PROJECTION_VISITS.set(0);
            check_capabilities(&src, None);
            let work = PROJECTION_VISITS.get();
            println!("projection prefixes {depth} {stores} {work}");
            assert!((1..=4 * depth + 2).contains(&work));
            check_capabilities(
                &src.replace("both(&mut x,&mut p,&mut q);", "both(&mut x,&mut q,&mut p);"),
                Some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_repeated_projected_setters_share_getter_proof() {
    use super::replay::GETTER_ELISIONS;
    for invoke in [
        "set(&mut z,&mut source);set(&mut z,&mut source);",
        "let f=||{set(&mut z,&mut source);};let mut g:fn()->void=||{f();};invoke(&mut g);",
    ] {
        let source = format!(
            "class V{{pub row:Array<i64>;}}fn invoke(f:&mut fn()->void){{f();f();}}fn set(t:&mut V,s:&mut V){{if s.row[0]==7{{t.row=s.row;}}else{{t.row=s.row;}}}}fn get(s:&mut V)->Array<i64>{{let mut z=new V([0]);let mut source=s;{invoke}return z.row;}}fn test(a:Array<i64>){{let mut s=new V([7]);get(&mut s)[0]=42;}}"
        );
        GETTER_ELISIONS.set(0);
        check_capabilities(&source, None);
        let elisions = GETTER_ELISIONS.get();
        check_capabilities(
            &source.replace("new V([7])", "new V(a)"),
            Some(ErrorCode::E0301),
        );
        assert!(
            elisions > 0,
            "missing getter reuse after semantic controls passed: {source}"
        );
    }
}

#[test]
fn call_storage_projected_setters_preserve_prefix_versions() {
    use crate::semantic::array_method_effects::returns::order::getters::PREFIXES_DISABLED;
    for body in [
        "apply(&mut target,&mut source);return target.value.row;",
        "target.tag=1;apply(&mut target,&mut source);target.tag=2;return target.value.row;",
        "let old=target.value.row;apply(&mut target,&mut source);return old;",
        "apply(&mut target,&mut source);let old=target.value.row;target.value=new V([8]);return old;",
        "target.value=new V([8]);apply(&mut target,&mut source);return target.value.row;",
        "let alias=target;alias.value=new V([8]);apply(&mut target,&mut source);return target.value.row;",
        "target=new Box(new V([8]),0);apply(&mut target,&mut source);return target.value.row;",
        "source.value=new V([8]);apply(&mut target,&mut source);return target.value.row;",
        "let mut alias=target;apply(&mut target,&mut alias);return target.value.row;",
        "defer{target.value=new V([8]);}apply(&mut target,&mut source);return target.value.row;",
    ] {
        for setter in [
            "t.row=s.row;",
            "t.row=s.row;panic(\"stop\");",
            "if s.row.len()>0{t.row=s.row;}else{t.row=[7];}",
        ] {
            let source = format!(
                "class V{{pub row:Array<i64>;}}class Box{{pub value:V;pub tag:i64;}}fn set(t:&mut V,s:&mut V){{{setter}}}fn apply(t:&mut Box,s:&mut Box){{set(&mut t.value,&mut s.value);}}fn get(s:&mut V)->Array<i64>{{let mut target=new Box(new V([0]),0);let mut source=new Box(s,0);{body}}}fn test(a:Array<i64>){{let mut s=new V(a);let row=get(&mut s);row[0]=42;}}"
            );
            PREFIXES_DISABLED.set(true);
            let baseline = errors(&source);
            PREFIXES_DISABLED.set(false);
            let actual = errors(&source);
            assert_eq!(actual, baseline, "{source}");
            assert!(
                actual.iter().all(|d| d.code == ErrorCode::E0301),
                "{source}: {actual:?}"
            );
        }
    }
}

#[test]
fn call_storage_getter_execution_keeps_all_path_writes() {
    use super::replay::GETTER_ELISION_DISABLED;
    for (operation, escapes) in [
        (
            "if i==0{other.x=source.x;panic(\"stop\");}target.x=source.x;",
            true,
        ),
        (
            "other.x=source.x;println([0][i]);other.x=new V([0]);target.x=source.x;",
            true,
        ),
        ("target.x=source.x;println([0][i]);", false),
        ("target.x=source.x;", false),
    ] {
        for private in [false, true] {
            let receiver = if private { "local_other" } else { "external" };
            let source = format!(
                "{FIELD_PAIR}fn set(target:&mut W,other:&mut W,source:&mut W,i:i64){{{operation}}}
                fn get(external:&mut W,source:&mut W,i:i64)->V{{let mut local=new W(new V([0]));let mut local_other=new W(new V([0]));set(&mut local,&mut {receiver},&mut source,i);return local.x;}}
                fn test(a:Array<i64>){{let mut external=new W(new V([0]));let mut source=new W(new V(a));defer match recover(){{Some(info)=>{{external.x.row[0]=42;}},None=>{{}}}}let value=get(&mut external,&mut source,0);}}"
            );
            GETTER_ELISION_DISABLED.set(true);
            let ordinary = errors(&source);
            GETTER_ELISION_DISABLED.set(false);
            let optimized = errors(&source);
            assert_eq!(optimized, ordinary, "{source}");
            assert_eq!(
                optimized.iter().map(|d| d.code).collect::<Vec<_>>(),
                if escapes && !private {
                    vec![ErrorCode::E0301]
                } else {
                    vec![]
                },
                "{source}: {optimized:?}"
            );
        }
    }
    for tail in [
        "println(row);",
        "row[0]=42;",
        "let ignored=get(a);println(row);",
    ] {
        let source = format!(
            "class V{{pub row:Array<i64>;}}fn get(a:Array<i64>)->Array<i64>{{let local=new V([0]);local.row=a;return local.row;}}fn test(a:Array<i64>){{let row=get(a);{tail}}}"
        );
        GETTER_ELISION_DISABLED.set(true);
        let ordinary = errors(&source);
        GETTER_ELISION_DISABLED.set(false);
        let optimized = errors(&source);
        assert_eq!(optimized, ordinary, "{source}");
    }
}

#[test]
fn call_storage_getter_summaries_preserve_invocation_versions() {
    use super::replay::GETTER_ELISION_DISABLED;
    for (body, count) in [
        ("let before=get(v);v.row=a;before[0]=1;", 0),
        ("v.row=a;get(v)[0]=1;", 1),
        (
            "let before=get(v);v.row=a;let after=get(v);before[0]=1;after[0]=1;",
            1,
        ),
        ("v.row=a;let before=get(v);v.row=[0];before[0]=1;", 1),
        (
            "let alias=v;let before=get(alias);v.row=a;get(alias)[0]=1;before[0]=1;",
            1,
        ),
        ("v.row=a;pair(v,q)[0]=1;", 1),
        ("v.row=a;pair(q,v)[0]=1;", 0),
        ("v.alt=a;pair(q,v)[0]=1;", 1),
        ("v.row=a;pair(v,v)[0]=1;", 1),
    ] {
        let source = format!(
            "class V{{pub row:Array<i64>;pub alt:Array<i64>;}}fn get(s:V)->Array<i64>{{let z=new V([0],[0]);z.row=s.row;return z.row;}}fn pair(s:V,q:V)->Array<i64>{{let z=new V([0],[0]);if s.row[0]==0{{z.row=s.row;}}else{{z.row=q.alt;}}return z.row;}}fn test(a:Array<i64>){{let v=new V([0],[0]);let q=new V([0],[0]);{body}}}"
        );
        GETTER_ELISION_DISABLED.set(true);
        let ordinary = errors(&source);
        GETTER_ELISION_DISABLED.set(false);
        let optimized = errors(&source);
        assert_eq!(optimized, ordinary, "{source}");
        assert_eq!(
            optimized.iter().map(|d| d.code).collect::<Vec<_>>(),
            vec![ErrorCode::E0301; count],
            "{source}: {optimized:?}"
        );
    }
}

#[test]
fn call_storage_getter_summary_selector_depth_and_fanout() {
    use super::replay::GETTER_BIND_EDGES;
    use crate::semantic::array_method_effects::returns::order::getters::{
        GETTER_ANALYSES, GETTER_CERT_STEPS, GETTER_RETAINED, GETTER_SUBSTITUTIONS,
        GETTER_SUMMARY_NODES,
    };
    for depth in [4, 8, 16] {
        let mut source = String::from(
            "class V{pub row:Array<i64>;pub kids:Array<V>;}fn h0(s:V)->Array<i64>{let z=new V([0],[]);z.row=s.row;return z.row;}",
        );
        for i in 1..=depth {
            let child = i - 1;
            source.push_str(&format!("fn h{i}(s:V)->Array<i64>{{let z=new V([0],[]);z.row=h{child}(s.kids[0]);z.row=h{child}(s.kids[0]);return z.row;}}"));
        }
        source.push_str(&format!(
            "fn test(a:Array<i64>){{let v=new V(a,[]);v.kids.push(v);h{depth}(v)[0]=1;}}"
        ));
        GETTER_RETAINED.set(0);
        GETTER_ANALYSES.set(0);
        GETTER_SUMMARY_NODES.set(0);
        GETTER_SUBSTITUTIONS.set(0);
        GETTER_CERT_STEPS.set(0);
        GETTER_BIND_EDGES.set(0);
        check_capabilities(&source, Some(ErrorCode::E0301));
        println!(
            "getter selector depth {depth}: analyses={} nodes={} substitutions={} certificates={} bindings={}",
            GETTER_ANALYSES.get(),
            GETTER_SUMMARY_NODES.get(),
            GETTER_SUBSTITUTIONS.get(),
            GETTER_CERT_STEPS.get(),
            GETTER_BIND_EDGES.get()
        );
        assert_eq!(GETTER_ANALYSES.get(), 1);
        println!("getter retained units {}", GETTER_RETAINED.get());
        assert!(GETTER_SUMMARY_NODES.get() > 0);
        assert!(GETTER_SUMMARY_NODES.get() <= 8 * (depth + 1));
        assert!(GETTER_SUBSTITUTIONS.get() <= 16 * (depth + 1));
        assert!(GETTER_CERT_STEPS.get() <= 40 * (depth + 1));
        // Each declaration observes its own increasingly long selector path.
        assert!(GETTER_BIND_EDGES.get() <= 10 * (depth + 1) * (depth + 1));
        assert!(GETTER_RETAINED.get() <= 80 * (depth + 1));
    }
    for width in [2, 8, 16] {
        let params = (0..width)
            .map(|i| format!("p{i}:V"))
            .collect::<Vec<_>>()
            .join(",");
        let args = (0..width)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let reversed = (0..width)
            .rev()
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let mut source = format!(
            "class V{{pub row:Array<i64>;}}fn h0({params})->Array<i64>{{let z=new V([0]);z.row=p0.row;"
        );
        for i in 0..width {
            source.push_str(&format!("if p{i}.row[0]=={i}{{z.row=p{i}.row;}}"));
        }
        source.push_str("return z.row;}");
        for i in 1..=4 {
            let child = i - 1;
            source.push_str(&format!("fn h{i}({params})->Array<i64>{{let z=new V([0]);if p0.row[0]==0{{z.row=h{child}({args});}}else{{z.row=h{child}({reversed});}}return z.row;}}"));
        }
        let actuals = (0..width)
            .map(|i| if i == 0 { "new V(a)" } else { "new V([0])" })
            .collect::<Vec<_>>()
            .join(",");
        source.push_str(&format!("fn test(a:Array<i64>){{h4({actuals})[0]=1;}}"));
        GETTER_RETAINED.set(0);
        GETTER_ANALYSES.set(0);
        GETTER_SUMMARY_NODES.set(0);
        GETTER_SUBSTITUTIONS.set(0);
        GETTER_CERT_STEPS.set(0);
        GETTER_BIND_EDGES.set(0);
        check_capabilities(&source, Some(ErrorCode::E0301));
        println!(
            "getter fanout {width}: analyses={} nodes={} substitutions={} certificates={} bindings={}",
            GETTER_ANALYSES.get(),
            GETTER_SUMMARY_NODES.get(),
            GETTER_SUBSTITUTIONS.get(),
            GETTER_CERT_STEPS.get(),
            GETTER_BIND_EDGES.get()
        );
        assert_eq!(GETTER_ANALYSES.get(), 1);
        println!("getter retained units {}", GETTER_RETAINED.get());
        assert!(GETTER_SUMMARY_NODES.get() > 0);
        assert!(GETTER_SUMMARY_NODES.get() <= 8 * (width + 1));
        assert!(GETTER_SUBSTITUTIONS.get() <= 32 * (width + 1));
        assert!(GETTER_CERT_STEPS.get() <= 32 * (width + 4));
        assert!(GETTER_BIND_EDGES.get() <= 20 * (width + 1));
        assert!(GETTER_RETAINED.get() <= 80 * (width + 1));
    }
}

#[test]
fn call_storage_private_getter_graph() {
    use super::replay::{GETTER_BIND_EDGES, GETTER_ELISIONS};
    use crate::semantic::array_method_effects::returns::order::getters::{
        GETTER_ANALYSES, GETTER_CERT_STEPS, GETTER_JOIN_WORK, GETTER_RETAINED,
        GETTER_SUBSTITUTIONS, GETTER_SUMMARY_NODES,
    };
    use crate::semantic::array_method_effects::storage::{SUBSCRIBER_EDGES, TRANSFER_VISITS};
    for serial in [true, false] {
        for depth in [3, 5, 7, 9, 16] {
            let params = if serial { "s:V" } else { "s:V,q:V" };
            let mut src = format!(
                "class V{{pub row:Array<i64>;}}fn h0({params})->Array<i64>{{let z=new V([0]);z.row=s.row;return z.row;}}"
            );
            for i in 1..=depth {
                let j = i - 1;
                let body = if serial {
                    format!("z.row=h{j}(s);z.row=h{j}(s);")
                } else {
                    format!("if s.row[0]=={i} {{z.row=h{j}(s,q);}}else{{z.row=h{j}(q,s);}}")
                };
                src.push_str(&format!(
                    "fn h{i}({params})->Array<i64>{{let z=new V([0]);{body}return z.row;}}"
                ));
            }
            let args = if serial { "x" } else { "x,new V([8])" };
            src.push_str(&format!(
                "fn test(a:Array<i64>){{let x=new V([7]);h{depth}({args})[0]=42;}}"
            ));
            GETTER_RETAINED.set(0);
            GETTER_ANALYSES.set(0);
            GETTER_SUMMARY_NODES.set(0);
            GETTER_SUBSTITUTIONS.set(0);
            GETTER_JOIN_WORK.set(0);
            GETTER_CERT_STEPS.set(0);
            GETTER_BIND_EDGES.set(0);
            GETTER_ELISIONS.set(0);
            TRANSFER_VISITS.set(0);
            SUBSCRIBER_EDGES.set(0);
            check_capabilities(&src, None);
            let visits = TRANSFER_VISITS.get();
            let edges = SUBSCRIBER_EDGES.get();
            println!(
                "getter graph {serial} {depth} {visits} {edges} certificates={} bindings={} elisions={}",
                GETTER_CERT_STEPS.get(),
                GETTER_BIND_EDGES.get(),
                GETTER_ELISIONS.get()
            );
            println!(
                "getter summaries analyses={} nodes={} substitutions={} join_work={}",
                GETTER_ANALYSES.get(),
                GETTER_SUMMARY_NODES.get(),
                GETTER_SUBSTITUTIONS.get(),
                GETTER_JOIN_WORK.get()
            );
            assert!(visits <= 8 * depth && edges <= 36 * depth);
            assert_eq!((visits, edges), (0, 0));
            assert!(GETTER_CERT_STEPS.get() > 0 && GETTER_BIND_EDGES.get() > 0);
            assert!(GETTER_ELISIONS.get() > 0);
            assert_eq!(GETTER_ANALYSES.get(), 1);
            assert!(GETTER_CERT_STEPS.get() <= 24 * (depth + 1));
            assert!(GETTER_BIND_EDGES.get() <= 12 * depth);
            assert!(GETTER_SUMMARY_NODES.get() <= 8);
            assert!(GETTER_SUBSTITUTIONS.get() <= 16);
            assert!(GETTER_JOIN_WORK.get() <= 12 * (depth + 1));
            println!("getter retained units {}", GETTER_RETAINED.get());
            assert!(GETTER_RETAINED.get() <= 64 * (depth + 1));
            check_capabilities(
                &src.replace("new V([7])", "new V(a)"),
                Some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_factory_children_keep_shared_and_distinct_roots() {
    for (tail, bad) in [
        ("x.kids[0].row=a;x.kids[1].row[0]=42;", true),
        ("x.kids[0].row=a;y.kids[1].row[0]=42;", false),
        ("x.kids[0].row=a;x.kids[0].row[0]=42;", true),
    ] {
        let source = format!(
            "class V{{pub row:Array<i64>;}}class Holder{{pub kids:Array<V>;}}fn make(s:&mut V)->Holder{{let z=new V([0]);z.row=s.row;return new Holder([z,z]);}}fn test(a:Array<i64>){{let mut s=new V([7]);let x=make(&mut s);let y=make(&mut s);{tail}}}"
        );
        check_capabilities(&source, bad.then_some(ErrorCode::E0301));
    }
    for (tail, bad) in [
        ("p.row=a;result.row[0]=42;", true),
        ("q.row=a;result.row[0]=42;", false),
        ("result.row=a;p.row[0]=42;", true),
    ] {
        let source = format!(
            "class V{{pub row:Array<i64>;}}fn choose(p:&mut V,flag:bool)->V{{let local=new V([0]);if flag{{return p;}}return local;}}fn test(a:Array<i64>,flag:bool){{let mut p=new V([1]);let q=new V([2]);let result=choose(&mut p,flag);{tail}}}"
        );
        check_capabilities(&source, bad.then_some(ErrorCode::E0301));
    }
}

#[test]
fn call_storage_selected_constructor_results_keep_distinct_roots() {
    for (helper, call) in [
        ("fn relay(s:&mut V)->V{h2(&mut s)}", "relay(&mut ARG)"),
        (
            "fn relay(s:&mut V)->V{let f=h2;f(&mut s)}",
            "relay(&mut ARG)",
        ),
        (
            "fn relay<T>(s:&mut V,t:T)->V{h2(&mut s)}",
            "relay(&mut ARG,1)",
        ),
        (
            "class Pass{pub static fn relay(s:&mut V)->V{h2(&mut s)}}",
            "Pass::relay(&mut ARG)",
        ),
        ("", "ARG.forward()"),
    ] {
        for shared in [false, true] {
            let x = call.replace("ARG", "p");
            let y = if shared {
                "x".to_owned()
            } else {
                call.replace("ARG", "q")
            };
            let source = format!(
                "class V{{pub row:Array<i64>;pub fn forward(&mut self)->V{{h2(&mut self)}}}}class Pair{{pub x:V;pub y:V;}}fn h0(s:&mut V)->V{{let z=new V(s.row);return [new V([0]),z][1];}}fn h1(s:&mut V)->V{{let v=h0(&mut s);println(1);return v;}}fn h2(s:&mut V)->V{{let v=h1(&mut s);println(1);return v;}}{helper}fn both(p:&mut V,q:&mut V)->Pair{{let x={x};let y={y};return new Pair(x,y);}}fn test(a:Array<i64>){{let mut p=new V(a);let mut q=new V([0]);let pair=both(&mut p,&mut q);pair.y.row[0]=42;}}"
            );
            check_capabilities(&source, shared.then_some(ErrorCode::E0301));
            check_capabilities(
                &source.replace("pair.y.row[0]=42", "pair.x.row[0]=42"),
                Some(ErrorCode::E0301),
            );
            check_capabilities(
                &source
                    .replace("new V(a)", "new V([0])")
                    .replace("pair.y.row[0]=42", "pair.x.row=a;pair.y.row[0]=42"),
                shared.then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn call_storage_pure_reference_forwarders_share_ordered_analysis() {
    use crate::semantic::array_method_effects::returns::order::{
        ORDER_INPUT_EDGES, ORDER_INPUT_NODES, ORDER_INPUT_STEPS,
    };
    for (depth, width) in [(4, 1), (8, 1), (16, 1), (4, 2), (4, 8), (4, 16)] {
        let mut source =
            String::from("class V{pub row:Array<i64>;}fn h0(s:&mut V)->V{new V(s.row)}");
        for i in 1..=depth {
            source.push_str(&format!("fn h{i}(s:&mut V)->V{{h{}(&mut s)}}", i - 1));
        }
        source.push_str("fn test(a:Array<i64>){let mut p=new V(a);let mut q=new V([0]);");
        for i in 0..width {
            source.push_str(&format!(
                "let x{i}=h{depth}(&mut p);let y{i}=h{depth}(&mut q);y{i}.row[0]=1;"
            ));
        }
        source.push('}');
        ORDER_INPUT_NODES.set(0);
        ORDER_INPUT_STEPS.set(0);
        ORDER_INPUT_EDGES.set(0);
        check_capabilities(&source, None);
        let nodes = ORDER_INPUT_NODES.get();
        let steps = ORDER_INPUT_STEPS.get();
        let edges = ORDER_INPUT_EDGES.get();
        println!(
            "pure reference dimensions {depth} {width}: nodes={nodes} steps={steps} edges={edges}"
        );
        assert!(nodes > 0 && nodes <= 128 * (depth + width + 1));
        assert!(steps > 0 && steps <= 128 * (depth + width + 1));
        assert!(edges > 0 && edges <= 16 * (depth + width + 1));
        check_capabilities(
            &source.replace("y0.row[0]=1", "x0.row[0]=1"),
            Some(ErrorCode::E0301),
        );
    }
}

#[test]
fn call_storage_selected_factory() {
    for exit in [
        "let m=Map<i64,V>::new();m.insert(1,z);return m.get(1).unwrap();",
        "return [new V([0]),z][1];",
        "let m=[new V([1])];m.push(z);return m[1];",
        "let m=[new V([1])];m[0]=z;return m[0];",
        "return [z][0];",
        "let m=new Pair(z,z);return m.x;",
        "let o:Option<V>=Some(z);return o.unwrap();",
        "return Option::Some(z).unwrap();",
        "return first([z]);",
    ] {
        for (tail, bad) in [
            ("pair.x.row[0]=42;", true),
            ("pair.y.row[0]=42;", false),
            ("pair.x.row=a;pair.y.row[0]=42;", false),
            ("pair.y.row=a;pair.y.row[0]=42;", true),
        ] {
            let src = format!(
                "import std::collections::Map;class V{{pub row:Array<i64>;}}class Pair{{pub x:V;pub y:V;}}fn first(v:Array<V>)->V{{v[0]}}fn h0(s:&mut V)->V{{let mut z=new V([0]);z.row=s.row;{exit}}}
                fn h1(s:&mut V)->V{{let v=h0(&mut s);println(1);return v;}}fn h2(s:&mut V)->V{{let v=h1(&mut s);println(1);return v;}}
                fn both(p:&mut V,q:&mut V)->Pair{{let x=h2(&mut p);let y=h2(&mut q);return new Pair(x,y);}}fn test(a:Array<i64>){{let mut p=new V(a);let mut q=new V([0]);let pair=both(&mut p,&mut q);{tail}}}"
            );
            if matches!(
                exit,
                "return [z][0];"
                    | "return first([z]);"
                    | "let m=new Pair(z,z);return m.x;"
                    | "return Option::Some(z).unwrap();"
                    | "let m=Map<i64,V>::new();m.insert(1,z);return m.get(1).unwrap();"
            ) {
                for init in [
                    "set(&mut z,&mut s);",
                    "defer{z.row=s.row;}",
                    "[z][0].row=s.row;",
                    "defer{set(&mut z,&mut s);}",
                    "let old=z.row;z.row=s.row;println(old);",
                ] {
                    let variant = src
                        .replace("z.row=s.row;", init)
                        .replace("fn h0", "fn set(t:&mut V,s:&mut V){t.row=s.row;}fn h0");
                    check_capabilities(&variant, bad.then_some(ErrorCode::E0301));
                }
            }
            check_capabilities(&src, bad.then_some(ErrorCode::E0301));
            check_capabilities(
                &src.replace("new V([0]);z.row=s.row;", "new V(s.row);"),
                bad.then_some(ErrorCode::E0301),
            );
            if tail.starts_with("pair.x.row=a") {
                check_capabilities(
                    &src.replace("new Pair(x,y)", "new Pair(x,x)"),
                    Some(ErrorCode::E0301),
                );
            }
        }
    }
}

#[test]
fn call_storage_indirect_initialization() {
    for init in [
        "z.row=s.row;return z;",
        "let m=[z];let mut holder=new Holder(m);set(&mut holder,&mut s);return m[0];",
        "let m=[z];let write=||{z.row=s.row;};write();return m[0];",
    ] {
        for exit in ["v", "[v][0]", "Option::Some(v).unwrap()", "new Pair(v,v).x"] {
            for (tail, bad) in [
                ("pair.x.row[0]=42;", true),
                ("pair.y.row[0]=42;", false),
                ("pair.x.row=a;pair.y.row[0]=42;", false),
                ("pair.y.row=a;pair.y.row[0]=42;", true),
            ] {
                let src=format!("class V{{pub row:Array<i64>;}}class Pair{{pub x:V;pub y:V;}}class Holder{{pub values:Array<V>;}}
                fn set(v:&mut Holder,src:&mut V){{v.values[0].row=src.row;}}fn h0(s:&mut V)->V{{let mut z=new V([0]);{init}}}
                fn h1(s:&mut V)->V{{let v=h0(&mut s);println(1);return {exit};}}fn h2(s:&mut V)->V{{let v=h1(&mut s);println(1);return {exit};}}
                fn both(p:&mut V,q:&mut V)->Pair{{let x=h2(&mut p);let y=h2(&mut q);return new Pair(x,y);}}fn test(a:Array<i64>){{let mut p=new V(a);let mut q=new V([0]);let pair=both(&mut p,&mut q);{tail}}}");
                check_capabilities(&src, bad.then_some(ErrorCode::E0301));
            }
        }
    }
}

#[test]
fn call_storage_callback_factory_bindings() {
    for action in [
        "let mut g:fn()->void=||{f();};g();",
        "invoke(&mut f);",
        "let mut g:fn()->void=||{relay(&mut f);};invoke(&mut g);",
        "defer{relay(&mut f);}",
        "for i in 0..1{relay(&mut f);}",
        "if s.row[0]==7{f();}else{relay(&mut f);}",
        "let callbacks=[f];let mut selected:fn()->void=callbacks[0];invoke(&mut selected);",
        "z.row=[0];invoke(&mut f);",
        "invoke(&mut f);z.row=[0];",
    ] {
        for exit in [
            "return v;",
            "let r=||v;return r();",
            "let r=||[v];return r()[0];",
            "let mut r:fn()->V=||v;return pass(&mut r);",
        ] {
            for (tail, bad) in [
                ("pair.x.row[0]=42;", !action.ends_with("z.row=[0];")),
                ("pair.y.row[0]=42;", false),
                ("pair.x.row=a;pair.y.row[0]=42;", false),
                ("pair.y.row=a;pair.y.row[0]=42;", true),
            ] {
                let src=format!("class V{{pub row:Array<i64>;}}class Pair{{pub x:V;pub y:V;}}
                    fn invoke(f:&mut fn()->void){{f();}}fn relay(f:&mut fn()->void){{invoke(&mut f);println(1);}}
                    fn pass(f:&mut fn()->V)->V{{f()}}
                    fn h0(s:V)->V{{let z=new V([0]);let m=[z];let mut f:fn()->void=||{{m[0].row=s.row;}};{action}return m[0];}}
                    fn h1(s:V)->V{{let v=h0(s);println(1);{exit}}}fn h2(s:V)->V{{let v=h1(s);println(1);{exit}}}
                    fn both(p:V,q:V)->Pair{{let x=h2(p);let y=h2(q);return new Pair(x,y);}}
                    fn test(a:Array<i64>){{let p=new V(a);let q=new V([0]);let pair=both(p,q);{tail}}}");
                check_capabilities(&src, bad.then_some(ErrorCode::E0301));
                let reverse = src
                    .replace("both(p,q)", "both(q,p)")
                    .replace("pair.x", "pair.other")
                    .replace("pair.y", "pair.x")
                    .replace("pair.other", "pair.y");
                check_capabilities(&reverse, bad.then_some(ErrorCode::E0301));
            }
        }
    }
}

#[test]
fn inferred_array_nested_partial_constructors() {
    for calls in [
        r#"test([Some(Ok(1)),Some(Err("x"))]);test([Some(Ok(x))]);"#,
        r#"test([Some(Ok(x))]);test([Some(Ok(1)),Some(Err("x"))]);"#,
        r#"test([Some(Ok(1)),Some(Err("x")),Some(Ok(x))]);"#,
        r#"test([Some(Ok(x)),Some(Err("x")),Some(Ok(1))]);"#,
        r#"test([Some(Ok(1))]);test([Some(Err("x"))]);test([Some(Ok(x))]);"#,
    ] {
        for sig in ["Array", "Array<Option<Result<i32,String>>>"] {
            let src =
                format!("fn test(xs:{sig}){{println(xs.len());}}fn main(){{let x:i32=1;{calls}}}");
            check_capabilities(&src, None);
            check_capabilities(
                &src.replace("i32", "i8").replace("Ok(1)", "Ok(256)"),
                Some(ErrorCode::E0052),
            );
            check_capabilities(&src.replace("Ok(1)", "Ok(true)"), Some(ErrorCode::E0201));
            let reversed = src
                .replace("Ok(", "Temp(")
                .replace("Err(", "Ok(")
                .replace("Temp(", "Err(")
                .replace("i32,String", "String,i32");
            check_capabilities(&reversed, None);
        }
    }
}

#[test]
fn call_storage_selected_diamonds() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::returns::{
        BOUND_NODES, INSTANCE_NODES, PROJECTED_STORES, WRITER_VISITS,
    };
    use crate::semantic::array_method_effects::storage::{SUBSCRIBER_EDGES, TRANSFER_VISITS};
    for key in [
        "factory",
        "branch_factory",
        "callback_factory",
        "callback_getter",
        "branch_getter",
        "kids",
        "next",
        "conditional",
        "deferred",
        "delegated",
        "cleanup",
        "setter",
        "overwrite",
        "multi",
        "ambiguous",
        "external",
    ] {
        for depth in [3, 5, 7, 9, 16] {
            let factory = matches!(
                key,
                "callback_factory"
                    | "branch_factory"
                    | "factory"
                    | "conditional"
                    | "deferred"
                    | "delegated"
                    | "overwrite"
            );
            let field_name = if key == "kids" { "kids" } else { "next" };
            let ty = if factory { "V" } else { "Array<i64>" };
            let ret = if factory { "z" } else { "z.row" };
            let mut src = format!(
                "class V{{pub row:Array<i64>;pub kids:Array<V>;pub next:Array<V>;}}fn h0(s:V,q:V)->{ty}{{let z=new V([0],[],[]);z.row=s.row;return {ret};}}"
            );
            for i in 1..=depth {
                let j = i - 1;
                let body = if factory {
                    format!("if s.row[0]=={i}{{return h{j}(s,q);}}return h{j}(q,s);")
                } else {
                    format!(
                        "let z=new V([0],[],[]);if s.row[0]=={i}{{z.row=h{j}(s.kids[0],q.kids[0]);}}else{{z.row=h{j}(q.{field_name}[0],s.{field_name}[0]);}}return z.row;"
                    )
                };
                src.push_str(&format!("fn h{i}(s:V,q:V)->{ty}{{{body}}}"));
            }
            let field = if factory { ".row" } else { "" };
            src.push_str(&format!("fn test(a:Array<i64>){{let x=new V([7],[],[]);let y=new V([8],[],[]);x.kids.push(x);x.next.push(x);y.kids.push(y);y.next.push(y);h{depth}(x,y){field}[0]=42;}}"));
            match key {
                "conditional"=>src=src.replace("z.row=s.row;", "if s.row[0]==1 {z.row=s.row;}else{z.row=q.row;}"),
                "callback_getter"|"branch_getter"|"ambiguous"|"cleanup"|"setter"|"multi"=>src=src.replace("x.kids.push(x);","x.kids.push(x);x.kids.push(y);y.next.push(x);"),
                "external"=>src=src.replace("a:Array<i64>){let x=new V([7],[],[]);let y=new V([8],[],[]);x.kids.push(x);x.next.push(x);y.kids.push(y);y.next.push(y);","a:Array<i64>,x:V,y:V){"),
                _=>{}
            }
            match key {
                "callback_factory" | "callback_getter" => {
                    src = src.replace("z.row=s.row;", "let f=||{set(z,s);};let g=||{f();};invoke(g);").replace(
                        "fn h0",
                        "fn invoke(f:fn()->void){f();}fn set(t:V,s:V){if s.row[0]==7{t.row=s.row;}else{t.row=[0];}}fn h0",
                    )
                }
                "branch_factory" | "branch_getter" => {
                    src = src.replace("z.row=s.row;", "set(z,s);").replace(
                        "fn h0",
                        "fn set(t:V,s:V){if s.row[0]==7{t.row=s.row;}else{t.row=[0];}}fn h0",
                    )
                }
                "deferred" => src = src.replace("z.row=s.row;", "defer{z.row=s.row;}"),
                "cleanup" => src = src.replace("z.row=s.row;", "defer{println(1);}z.row=s.row;"),
                "multi" | "overwrite" => {
                    src = src
                        .replace("z.row=s.row;", "set(z,s);")
                        .replace("fn h0", "fn set(t:V,s:V){t.row=[22];t.row=s.row;}fn h0")
                }
                "setter" | "delegated" => {
                    src = src
                        .replace("z.row=s.row;", "set(z,s);")
                        .replace("fn h0", "fn set(t:V,s:V){t.row=s.row;}fn h0")
                }
                _ => {}
            }
            if src.contains("fn set(") {
                src = src
                    .replace("fn set(t:V,s:V)", "fn set(t:&mut V,s:&mut V)")
                    .replace("(s:V,q:V)", "(s:&mut V,q:&mut V)")
                    .replace("set(z,s)", "set(&mut z,&mut s)")
                    .replace("(s,q)", "(&mut s,&mut q)")
                    .replace("(q,s)", "(&mut q,&mut s)")
                    .replace("(s.kids[0],q.kids[0])", "(&mut s.kids[0],&mut q.kids[0])")
                    .replace("(q.kids[0],s.kids[0])", "(&mut q.kids[0],&mut s.kids[0])")
                    .replace("(q.next[0],s.next[0])", "(&mut q.next[0],&mut s.next[0])")
                    .replace("(x,y)", "(&mut x,&mut y)")
                    .replace("let x=", "let mut x=")
                    .replace("let y=", "let mut y=")
                    .replace("let z=", "let mut z=")
                    .replace("fn invoke(f:fn()->void)", "fn invoke(f:&mut fn()->void)")
                    .replace("let f=", "let mut f=")
                    .replace("let g=", "let mut g=")
                    .replace("invoke(g)", "invoke(&mut g)");
                if key.starts_with("callback_") {
                    src = src.replace("{let mut z=", "{let mut s=s;let mut z=");
                }
            }
            if key == "external" {
                src = src.replace("x:V,y:V", "x:&mut V,y:&mut V");
            }
            BOUND_NODES.set(0);
            INSTANCE_NODES.set(0);
            WRITER_VISITS.set(0);
            PROJECTED_STORES.set(0);
            // Keep the benchmark's readonly analysis live after demand pruning.
            src = src.replace(
                "fn test(a:Array<i64>){",
                "fn test(a:Array<i64>){let observe=||a.len();observe();",
            );
            REPLAY_WRITES.set(0);
            REPLAY_NODES.set(0);
            SUBSCRIBER_EDGES.set(0);
            TRANSFER_VISITS.set(0);
            check_capabilities(&src, None);
            let (writes, nodes, edges, visits) = (
                REPLAY_WRITES.get(),
                REPLAY_NODES.get(),
                SUBSCRIBER_EDGES.get(),
                TRANSFER_VISITS.get(),
            );
            let projections = WRITER_VISITS.get();
            let projected = PROJECTED_STORES.get();
            let substituted = BOUND_NODES.get() + INSTANCE_NODES.get();
            println!(
                "selected diamond {key} {depth} {writes} {nodes} {edges} {visits} {projections} {projected} {substituted}"
            );
            // Record work independently of the semantic positive/negative
            // controls below; fixed replay budgets are not correctness rules.
            if key == "external" {
                continue;
            }
            for input in ["[7]", "[8]"] {
                check_capabilities(&src.replace(input, "a"), Some(ErrorCode::E0301));
            }
            if key == "next" && depth == 3 {
                check_capabilities(
                    &src.replace("y.next.push(y)", "y.next.push(new V(a,[],[]))"),
                    Some(ErrorCode::E0301),
                );
            }
        }
    }
}

#[test]
fn inferred_array_match_evidence() {
    for ty in ["Array", "Array<i32>"] {
        let src = format!(
            "fn test(xs:{ty}){{println(match xs[0]{{1=>true,_=>false}});}}fn main(){{let x:i32=1;test([x]);}}"
        );
        check_capabilities(&src, None);
        check_capabilities(
            &src.replace("i32", "i8").replace("1=>", "256=>"),
            Some(ErrorCode::E0201),
        );
    }
    for ty in ["Array", "Array<Option<i64>>"] {
        for input in ["[None]", "[]", "[Some(1)]", "[Some(true)]"] {
            let src = format!(
                "fn take(i:i64)->i64{{i}}fn test(xs:{ty}){{println(match xs[0]{{Option::Some(i)=>take(i),Option::None=>0}});}}fn main(){{test({input});}}"
            );
            check_capabilities(&src, input.contains("true").then_some(ErrorCode::E0201));
        }
    }
    check_capabilities(
        "enum Other{Ok(bool),Err(i64)}fn take(b:bool)->bool{b}fn test(xs:Array){println(match xs[0]{Ok(b)=>take(b),Other::Err(i)=>false});}fn main(){test([Other::Ok(true)]);}",
        None,
    );
    check_capabilities(
        "enum Other{Some(bool),None}fn take(b:bool)->bool{b}fn test(xs:Array){println(match xs[0]{Other::Some(b)=>take(b),Other::None=>false});}fn main(){test([Other::Some(true)]);}",
        None,
    );
}

#[test]
fn call_storage_field_coverage() {
    for body in [
        "t.row=s.row;let u=[t];if s.row[0]==2{t.row=u[0].row;}",
        "t.row=s.row;for i in 0..1{t.row=t.row;}",
        "t.row=s.row;let r=t.row;if s.row[0]==2{t.row=r;}",
        "t.row=s.row;if s.row[0]==2{t.row=[5];}let r=t.row;t.row=r;",
        "t.row=s.row;if t.row[0]==2{t.row=s.row;}",
        "if s.row[0]==2 {t.n=1;} t.row=s.row;",
        "if s.row[0]==2 {t.n=1;t.row=s.row;return;}t.row=[5];",
        "t.row=s.row;if s.row[0]==2 {t.n=1;}",
    ] {
        for (args, bad) in [("&mut p,&mut q", false), ("&mut q,&mut p", true)] {
            let src = format!(
                "class V{{pub row:Array<i64>;pub n:i64;}}fn set(t:&mut V,s:&mut V){{{body}}}fn inner(t:&mut V,s:&mut V){{set(&mut t,&mut s);println(1);}}fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}fn both(x:&mut V,p:&mut V,q:&mut V){{outer(&mut x,&mut p);outer(&mut x,&mut q);}}fn test(a:Array<i64>){{let mut x=new V([0],0);let mut p=new V(a,0);let mut q=new V([2],0);both(&mut x,{args});x.row[0]=42;}}"
            );
            if !bad && body.starts_with("t.row=s.row;let r=") {
                for restore in [
                    "let r=t.row;t.row=s.row;if s.row[0]==2{t.row=r;}",
                    "let u=[t];let r=u[0].row;t.row=s.row;if s.row[0]==2{t.row=r;}",
                    "let r=t.row;t.row=s.row;for i in 0..1{t.row=r;}",
                ] {
                    check_capabilities(&src.replace(body, restore), Some(ErrorCode::E0301));
                }
            }
            check_capabilities(&src, bad.then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn inferred_array_wrapped_evidence() {
    check_capabilities(
        "fn test(xs:Array){println(xs.len());}fn main(){let x:i32=1;let y:i16=2;test([Ok(1),Err(y)]);test([Ok(x),Err(1)]);}",
        None,
    );
    for (ty, first, second) in [
        ("Option<Array<i32>>", "Some([1])", "a"),
        ("Result<i32,String>", "Ok(1),Err(\"a\")", "Ok(x),Err(\"a\")"),
        ("Result<String,i32>", "Err(1),Ok(\"a\")", "Err(x),Ok(\"a\")"),
    ] {
        for sig in ["Array".to_owned(), format!("Array<{ty}>")] {
            let src = format!(
                "fn test(xs:{sig}){{println(xs.len());}}fn main(){{let x:i32=1;let a:Option<Array<i32>>=Some([x]);test([{first}]);test([{second}]);}}"
            );
            check_capabilities(&src, None);
            check_capabilities(
                &src.replace("i32", "i8")
                    .replace(first, &first.replace("1", "256")),
                Some(ErrorCode::E0052),
            );
            check_capabilities(
                &src.replace(first, &first.replace("1", "true")),
                Some(ErrorCode::E0201),
            );
        }
    }

    for ty in ["Array", "Array<Option<i32>>"] {
        let src = format!(
            "fn test(xs:{ty}){{println(match xs[0]{{Option::Some(1)=>true,_=>false}});}}fn main(){{let x:i32=1;test([Option::Some(x)]);}}"
        );
        check_capabilities(&src, None);
        check_capabilities(
            &src.replace("i32", "i8").replace("Some(1)", "Some(256)"),
            Some(ErrorCode::E0201),
        );
        for calls in [
            "test([Some(1)]);test([Some(x)]);",
            "test([Some(x)]);test([Some(1)]);",
        ] {
            let src =
                format!("fn test(xs:{ty}){{println(xs.len());}}fn main(){{let x:i32=1;{calls}}}");
            check_capabilities(&src, None);
            check_capabilities(
                &src.replace("i32", "i8").replace("Some(1)", "Some(256)"),
                Some(ErrorCode::E0052),
            );
            check_capabilities(
                &src.replace("Some(1)", "Some(true)"),
                Some(ErrorCode::E0201),
            );
        }
    }
}
#[test]
fn inferred_array_partial_results() {
    for calls in [
        r#"test([Ok(1),Err("x")]);test([Ok(x)]);"#,
        r#"test([Ok(x)]);test([Ok(1),Err("x")]);"#,
        r#"test([Ok(1),Err("x"),Ok(x)]);"#,
        r#"test([Ok(x),Ok(1),Err("x")]);"#,
        r#"test([Ok(1)]);test([Err("x")]);test([Ok(x)]);"#,
    ] {
        for sig in ["Array", "Array<Result<i32,String>>"] {
            let src =
                format!("fn test(xs:{sig}){{println(xs.len());}}fn main(){{let x:i32=1;{calls}}}");
            check_capabilities(&src, None);
            check_capabilities(
                &src.replace("i32", "i8").replace("Ok(1)", "Ok(256)"),
                Some(ErrorCode::E0052),
            );
            check_capabilities(&src.replace("Ok(1)", "Ok(true)"), Some(ErrorCode::E0201));
            let reversed = src
                .replace("Ok(", "Temp(")
                .replace("Err(", "Ok(")
                .replace("Temp(", "Err(")
                .replace("i32,String", "String,i32");
            check_capabilities(&reversed, None);
        }
    }
}

#[test]
fn inferred_array_reverse_patterns() {
    for (ty, arms, inputs) in [
        (
            "Option<Result<i64,String>>",
            "Some(Ok(i))=>take(i),Some(Err(s))=>msg(s),Option::None=>0",
            [
                r#"[Some(Result::Err("hi"))]"#,
                r#"[Option::Some(Result::Err("hi"))]"#,
                "[Some(Result::Ok(true))]",
            ],
        ),
        (
            "Option<Option<i64>>",
            "Option::Some(Some(i))=>take(i),Option::Some(Option::None)=>0,Option::None=>0",
            ["[]", "[None]", "[Some(Some(true))]"],
        ),
        (
            "Result<Option<i64>,String>",
            "Result::Ok(Some(i))=>take(i),Result::Ok(Option::None)=>0,Result::Err(s)=>msg(s)",
            ["[]", r#"[Err("a")]"#, "[Ok(Some(true))]"],
        ),
        (
            "Result<i64,String>",
            "Ok(i)=>take(i),Err(s)=>msg(s)",
            [
                r#"[Result::Err("hi")]"#,
                "[Result::Ok(1)]",
                "[Result::Err(true)]",
            ],
        ),
        (
            "Option<Result<i64,String>>",
            "Option::Some(Ok(i))=>take(i),Option::Some(Result::Err(s))=>msg(s),Option::None=>0",
            ["[]", "[None]", "[Some(Err(true))]"],
        ),
        (
            "Option<Result<i64,String>>",
            "Option::Some(Err(s))=>msg(s),Option::Some(Result::Ok(i))=>take(i),Option::None=>0",
            ["[]", "[None]", "[Some(Ok(true))]"],
        ),
        (
            "Option<i64>",
            "Some(i)=>take(i),None=>0",
            ["[Option::None]", "[Some(1)]", "[Some(true)]"],
        ),
        (
            "Option<Result<i64,String>>",
            "Option::Some(Result::Ok(i))=>take(i),Option::Some(Result::Err(s))=>msg(s),Option::None=>0",
            ["[]", "[None]", "[Some(Err(true))]"],
        ),
        (
            "Option<i64>",
            "Some(i)=>take(i),Option::None=>0",
            ["[]", "[None]", "[Some(true)]"],
        ),
        (
            "Result<i64,String>",
            "Result::Ok(i)=>take(i),Result::Err(s)=>msg(s)",
            ["[]", "[Ok(1)]", "[Err(true)]"],
        ),
        (
            "Result<i64,String>",
            "Err(s)=>msg(s),Result::Ok(i)=>take(i)",
            ["[]", "[Ok(1)]", "[Err(true)]"],
        ),
    ] {
        for sig in ["Array".to_owned(), format!("Array<{ty}>")] {
            for input in inputs {
                let src = format!(
                    "fn take(i:i64)->i64{{i}}fn msg(s:String)->i64{{s.len()}}fn test(xs:{sig}){{println(match xs[0]{{{arms}}});}}fn main(){{test({input});}}"
                );
                check_capabilities(&src, input.contains("true").then_some(ErrorCode::E0201));
            }
        }
    }
    check_capabilities(
        "enum Other{Ok(bool),Err(i64)}fn take(b:bool)->bool{b}fn test(xs:Array){println(match xs[0]{Ok(b)=>take(b),Other::Err(i)=>false});}fn main(){test([Other::Ok(true)]);}",
        None,
    );
    check_capabilities(
        "enum Other{Some(bool),None}fn take(b:bool)->bool{b}fn test(xs:Array){println(match xs[0]{Some(b)=>take(b),Other::None=>false});}fn main(){test([Other::Some(true)]);}",
        None,
    );
}

#[test]
fn call_storage_journal_shared_bodies() {
    for selections in [false, true] {
        check_journal_table(selections);
    }
}

fn check_journal_table(selections: bool) {
    use crate::semantic::array_method_effects::returns::SUMMARY_VISITS;
    use crate::semantic::array_method_effects::{returns::JOURNAL_BODIES, solve};
    for depth in [4, 8, 16, 32] {
        let mut src = String::from("class V{pub n:i64;}fn h0(x:V){x.n=0;}");
        for i in 1..=depth {
            src.push_str(&format!("fn h{i}(x:V){{x.n={i};h{}(x);}}", i - 1));
        }
        if selections {
            src = String::from("class V{pub kids:Array<V>;}fn h0(x:V)->V{x}");
            for i in 1..=depth {
                src.push_str(&format!("fn h{i}(x:V)->V{{h{}(x).kids[0]}}", i - 1));
            }
        }
        let (program, ds) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(ds.is_empty());
        let facts = solve(&[("", &program)], &HashMap::new());
        let mut spans = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Function(f) => Some(f.span),
                _ => None,
            })
            .collect::<Vec<_>>();
        let journal = precheck_journal::JournalContext::default();
        let record = |spans: &[Span]| {
            let capture = journal.begin();
            for &span in spans {
                journal.read_method(span, facts.get(&span));
            }
            JOURNAL_BODIES.set(0);
            SUMMARY_VISITS.set(0);
            let observed = capture.finish();
            let value = observed.reads.values().next().unwrap().clone();
            assert_eq!(observed.reads.len(), 1);
            if selections {
                assert_eq!(SUMMARY_VISITS.get(), 2 * depth + 1);
                assert_eq!(value[2].as_array().unwrap().len(), 2 * depth + 1);
            }
            let programs = if selections { 0 } else { depth + 1 };
            assert_eq!(JOURNAL_BODIES.get(), programs);
            assert_eq!(value[1].as_array().unwrap().len(), programs);
            value
        };
        let one = record(&spans[depth..]);
        let all = record(&spans);
        spans.reverse();
        assert_eq!(record(&spans), all);
        assert_eq!(
            one[1].as_array().unwrap().len(),
            all[1].as_array().unwrap().len()
        );
        let bytes = serde_json::to_vec(&all).unwrap().len();
        if selections {
            println!("summary journal {depth} {} {bytes}", SUMMARY_VISITS.get());
        } else {
            println!("shared journal {depth} {} {bytes}", JOURNAL_BODIES.get());
        }
        assert!(bytes < 4096 * (depth + 1));
    }
}

#[test]
fn call_storage_conditional_callback_fanout() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES};
    use crate::semantic::array_method_effects::storage::TRANSFER_VISITS;
    for (name, body, invoke) in [
        (
            "full",
            "if s.row[0]==7{t.row=s.row;}else{t.row=[0];}",
            "f();",
        ),
        ("implicit", "if s.row[0]==7{t.row=s.row;}", "f();"),
        ("empty", "if s.row[0]==7{t.row=s.row;}else{}", "f();"),
        ("early", "if s.row[0]!=7{return;}t.row=s.row;", "f();"),
        ("loop", "for i in 0..1{t.row=s.row;}", "f();"),
        (
            "mixed",
            "for i in 0..1{if s.row[0]==7{t.row=s.row;break;}else{continue;}}",
            "f();",
        ),
        (
            "nested",
            "if s.row[0]==7{if s.row[0]>0{t.row=s.row;}else{t.row=[0];}}",
            "f();",
        ),
        (
            "twice",
            "if s.row[0]==7{t.row=s.row;}else{t.row=[0];}",
            "f();f();",
        ),
        ("optional", "t.row=s.row;", "if true{f();}"),
        (
            "loop_arms",
            "for i in 0..1{if s.row[0]==7{t.row=s.row;}else{t.row=[0];}}",
            "f();",
        ),
    ] {
        for factory in [false, true] {
            for width in [2, 4, 8] {
                for depth in [3, 5, 7, 9] {
                    let (ty, exit, field) = if factory {
                        ("V", "z", ".row")
                    } else {
                        ("Array<i64>", "z.row", "")
                    };
                    let mut src=format!("class V{{pub row:Array<i64>;pub kids:Array<V>;pub next:Array<V>;}}
                    fn invoke(f:&mut fn()->void){{{invoke}}}fn set(t:&mut V,s:&mut V){{{body}}}
                    fn h0(s:&mut V,q:&mut V)->{ty}{{let mut z=new V([0],[],[]);let mut source=s;let f=||{{set(&mut z,&mut source);}};let mut g:fn()->void=||{{f();}};invoke(&mut g);return {exit};}}");
                    for i in 1..=depth {
                        let j = i - 1;
                        src.push_str(&format!("fn h{i}(s:&mut V,q:&mut V)->{ty}{{"));
                        if !factory {
                            src.push_str("let mut z=new V([0],[],[]);");
                        }
                        for arm in 1..width {
                            src.push_str(&format!("if s.row[0]=={arm}{{"));
                            if factory {
                                src.push_str(&format!("return h{j}(&mut s,&mut q);}}"));
                            } else {
                                src.push_str(&format!(
                                    "z.row=h{j}(&mut s.kids[0],&mut q.kids[0]);}}else "
                                ));
                            }
                        }
                        if factory {
                            src.push_str(&format!("return h{j}(&mut q,&mut s);}}"));
                        } else {
                            src.push_str(&format!(
                                "{{z.row=h{j}(&mut q.next[0],&mut s.next[0]);}}return z.row;}}"
                            ));
                        }
                    }
                    src.push_str(&format!("fn test(a:Array<i64>){{let mut x=new V([7],[],[]);let mut y=new V([8],[],[]);x.kids.push(x);x.kids.push(y);x.next.push(x);y.kids.push(y);y.next.push(y);y.next.push(x);h{depth}(&mut x,&mut y){field}[0]=42;}}"));
                    REPLAY_NODES.set(0);
                    REPLAY_WRITES.set(0);
                    TRANSFER_VISITS.set(0);
                    check_capabilities(&src, None);
                    let (nodes, writes, visits) = (
                        REPLAY_NODES.get(),
                        REPLAY_WRITES.get(),
                        TRANSFER_VISITS.get(),
                    );
                    println!(
                        "callback fanout {name} {factory} {width} {depth} {writes} {nodes} {visits}"
                    );
                    // The second serial call executes both lexical stores
                    // again. It adds no copies of the forwarding diamond.
                    let serial = if name == "twice" { 2 } else { 0 };
                    assert!(
                        writes <= 2 * depth * width + serial
                            && nodes <= 64 * depth * width
                            && visits <= 16 * width,
                        "{name} factory={factory} w={width} d={depth} writes={writes} nodes={nodes} visits={visits}"
                    );
                    for row in ["[7]", "[8]"] {
                        check_capabilities(&src.replace(row, "a"), Some(ErrorCode::E0301));
                    }
                }
            }
        }
    }
}

#[test]
fn call_storage_sparse_normal_definitions() {
    use crate::semantic::array_method_effects::storage::{DEFINITION_NODES, DEFINITION_VISITS};
    for n in [4usize, 8, 16, 32, 64] {
        for (name, store) in [
            ("plain", "zI.row=s.row;"),
            ("implicit", "if s.row[0]==1{zI.row=s.row;}"),
            ("empty", "if s.row[0]==1{zI.row=s.row;}else{}"),
            ("both", "if s.row[0]==1{zI.row=s.row;}else{zI.row=[0];}"),
            ("loop", "for j in 0..1{if s.row[0]==1{zI.row=s.row;}}"),
        ] {
            let mut src = String::from("class V{pub row:Array<i64>;}fn h0(s:V)->Array<V>{");
            let mut names = Vec::new();
            for i in 0..n {
                src.push_str(&format!("let z{i}=new V([0]);"));
                names.push(format!("z{i}"));
            }
            for i in 0..n {
                src.push_str(&store.replace("I", &i.to_string()));
            }
            src.push_str(&format!("return [{}];}}fn h1(s:V)->Array<V>{{h0(s)}}fn both(x:V)->Array<V>{{let y=h1(x);let z=h1(x);return z;}}fn test(a:Array<i64>){{let x=new V([7]);both(x)[0].row[0]=42;}}",names.join(",")));
            DEFINITION_VISITS.set(0);
            DEFINITION_NODES.set(0);
            check_capabilities(&src, None);
            let (visits, nodes) = (DEFINITION_VISITS.get(), DEFINITION_NODES.get());
            println!("normal outputs {name} {n} {visits} {nodes}");
            assert!(visits > 0 && visits <= 24 * n && nodes <= 48 * n);
            check_capabilities(&src.replace("[7]", "a"), Some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_optional_installations_keep_previous_definitions() {
    for body in [
        "if s.row[0]==1{t.row=s.row;}",
        "if s.row[0]==1{t.row=s.row;}else{}",
        "if s.row[0]==1{t.row=s.row;return;}",
        "for i in 0..1{if s.row[0]==1{t.row=s.row;}}",
        "defer{if s.row[0]==1{t.row=s.row;}}",
    ] {
        for (before, after, bad) in [
            ("", "", true),
            ("z.row=[1];", "", false),
            ("z.row=[1];", "z.row=p.row;", true),
            ("", "z.row=[1];", false),
        ] {
            let src = format!(
                "class V{{pub row:Array<i64>;}}fn set(t:&mut V,s:&mut V){{{body}}}fn relay(t:&mut V,s:&mut V){{set(&mut t,&mut s);}}fn make(p:&mut V,q:&mut V)->V{{let mut z=new V(p.row);{before}relay(&mut z,&mut q);{after}return z;}}fn both(p:&mut V,q:&mut V)->V{{let x=make(&mut q,&mut p);return make(&mut p,&mut q);}}fn test(a:Array<i64>){{let mut p=new V(a);let mut q=new V([0]);both(&mut p,&mut q).row[0]=42;}}"
            );
            check_capabilities(&src, bad.then_some(ErrorCode::E0301));
            check_capabilities(
                &src.replace("both(&mut p,&mut q).", "both(&mut q,&mut p)."),
                after.is_empty().then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn inferred_array_nested_projection_contexts() {
    for (ty, input, expr) in [
        (
            "Result<Option<i32>,String>",
            r#"Ok(Option::None),Err("x")"#,
            "xs[0].unwrap().unwrap_or(1)",
        ),
        (
            "Result<Option<i32>,String>",
            r#"Err("x"),Ok(None)"#,
            "match xs[0]{Result::Ok(m)=>m.unwrap_or(1),Result::Err(s)=>0}",
        ),
        (
            "Result<Option<i32>,String>",
            r#"Err("x"),Ok(Some(1))"#,
            "xs[0].unwrap().unwrap()",
        ),
        (
            "Result<Array<Option<i32>>,String>",
            r#"Ok([Option::None]),Err("x")"#,
            "xs[0].unwrap()[0].unwrap_or(1)",
        ),
        (
            "Option<Result<Option<i32>,String>>",
            r#"Some(Ok(Option::None)),Some(Err("x"))"#,
            "xs[0].unwrap().unwrap().unwrap_or(1)",
        ),
        (
            "Result<String,Option<Array<Option<i32>>>>",
            r#"Ok("x"),Err(Some([None]))"#,
            "xs[0].unwrap_err().unwrap()[0].unwrap_or(1)",
        ),
    ] {
        for sig in ["Array".to_owned(), format!("Array<{ty}>")] {
            let src = format!(
                "fn test(xs:{sig}){{let v:i32={expr};println(v);}}fn main(){{test([{input}]);}}"
            );
            check_capabilities(&src, None);
            check_capabilities(&src.replace(input, &input.replace(",", "]);test([")), None);
            if expr.contains("unwrap_or") {
                check_capabilities(
                    &src.replace("i32", "i8")
                        .replace("unwrap_or(1)", "unwrap_or(256)"),
                    Some(ErrorCode::E0052),
                );
                check_capabilities(
                    &src.replace("unwrap_or(1)", "unwrap_or(true)"),
                    Some(ErrorCode::E0201),
                );
            }
        }
    }
    for arg in ["[]", "[Ok(Option::None)]", r#"[Err("x")]"#] {
        let ds = errors(&format!(
            "fn test(xs:Array){{println(xs.len());}}fn main(){{test({arg});}}"
        ));
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E1001),
            "{arg}: {ds:?}"
        );
    }
}

#[test]
fn call_storage_error_conversion_effects() {
    for (write, bad) in [("self.n=42;", true), ("", false)] {
        let prefix = format!(
            "class E implements Into<i64>{{pub n:i64;pub fn into(self)->i64{{{write}return self.n;}}}}"
        );
        for body in [
            "fn test(a:Array<Result<i64,E>>)->Result<i64,i64>{let n=a[0]?;return Ok(n);}",
            "fn test(a:Array<Result<i64,E>>){a[0].unwrap_err().into();}",
            "fn test(a:Array<E>)->Result<i64,i64>{let r:Result<i64,E>=Err(a[0]);let n=r?;return Ok(n);}",
            "fn cv(r:Result<i64,E>)->Result<i64,i64>{let v=r?;return Ok(v);}fn test(a:Array<Result<i64,E>>){cv(a[0]);}",
            "fn test(a:Array<Result<i64,E>>){let f=||->Result<i64,i64>{let v=a[0]?;return Ok(v);};f();}",
            "fn test(a:Array)->Result<i64,i64>{let n:i64=a[0]?;return Ok(n);}fn main(){test([Ok(1)]);test([Err(new E(1))]);}",
        ] {
            let source = format!("{prefix}{body}");
            let diagnostics = errors(&source);
            // Into's interface receiver is by value: reject the mutation at
            // its declaration as well as every read-only invocation boundary.
            let count = if bad {
                2 + usize::from(body.contains("fn cv("))
            } else {
                0
            };
            assert_eq!(diagnostics.len(), count, "{source}: {diagnostics:?}");
            assert!(
                diagnostics.iter().all(|d| d.code == ErrorCode::E0301),
                "{source}: {diagnostics:?}"
            );
        }
        for body in [
            "fn test(a:Array<Result<i64,E>>){let f=||->Result<i64,i64>{let v=a[0]?;return Ok(v);};}",
            "fn test(a:Array<Result<i64,E>>)->Result<i64,E>{let n=a[0]?;return Ok(n);}",
            "fn test(a:Array<E>)->Result<i64,i64>{let r:Result<i64,E>=Err(new E(a[0].n));let n=r?;return Ok(n);}",
        ] {
            check_capabilities(&format!("{prefix}{body}"), bad.then_some(ErrorCode::E0301));
        }
    }
}

#[test]
fn call_storage_error_conversion_results_and_cleanup() {
    for (value, bad) in [("self", true), ("new E(self.n)", false)] {
        let prefix = format!(
            "class W{{pub src:E;}}class E implements Into<W>{{pub n:i64;pub fn into(self)->W{{return new W({value});}}}}"
        );
        for body in [
            "fn cv(a:Array<Result<i64,E>>)->Result<i64,W>{let n=a[0]?;return Ok(n);}fn test(a:Array<Result<i64,E>>){cv(a).unwrap_err().src.n=42;}",
            "fn test(a:Array<Result<i64,E>>){let f=||->Result<i64,W>{let n=a[0]?;return Ok(n);};f().unwrap_err().src.n=42;}",
            "fn cv(a:Array<Result<i64,E>>)->Result<i64,W>{let f=||->Result<i64,W>{let n=a[0]?;return Ok(n);};return f();}fn test(a:Array<Result<i64,E>>){cv(a).unwrap_err().src.n=42;}",
        ] {
            check_capabilities(&format!("{prefix}{body}"), bad.then_some(ErrorCode::E0301));
        }
    }
    for (op, bad) in [("self.row=self.alt;", true), ("", false)] {
        for code in ["let n=r?;return Ok(n);", "cv(r);return Ok(1);"] {
            let src = format!(
                r#"class E implements Into<i64>{{pub row:Array<i64>;pub alt:Array<i64>;pub fn into(self)->i64{{{op}panic("bad");}}}}
            fn cv(r:Result<i64,E>)->Result<i64,i64>{{let v=r?;return Ok(v);}}
            fn test(a:Array<i64>)->Result<i64,i64>{{let x=new E([0],a);let r:Result<i64,E>=Err(x);{{defer match recover(){{Some(info)=>{{x.row[0]=42;}},None=>{{}}}}{code}}}return Ok(0);}}"#
            );
            let diagnostics = errors(&src);
            // Keep the cleanup witness alongside the illegal Into receiver
            // write and the by-value conversion wrapper's own witness.
            assert_eq!(
                diagnostics.len(),
                if bad { 3 } else { 0 },
                "{src}: {diagnostics:?}"
            );
            assert!(
                diagnostics.iter().all(|d| d.code == ErrorCode::E0301),
                "{src}: {diagnostics:?}"
            );
        }
    }
}

#[test]
fn call_storage_field_version_fanout() {
    use super::replay::{REPLAY_NODES, REPLAY_WRITES, ROWS};
    use crate::semantic::array_method_effects::storage::TRANSFER_VISITS;
    for (name, body, init) in [
        (
            "both",
            "if s.row[0]==7{t.row=s.row;t.alt=s.alt;}",
            "set(&mut z,&mut s);",
        ),
        (
            "self",
            "t.row=s.row;if s.row[0]==7{t.row=t.row;}",
            "set(&mut z,&mut s);",
        ),
        (
            "after",
            "if s.row[0]==7{t.row=s.row;}",
            "set(&mut z,&mut s);let v=z.row;z.row=v;",
        ),
        (
            "saved",
            "t.row=s.row;let v=t.row;t.row=[1];t.row=v;",
            "set(&mut z,&mut s);",
        ),
        (
            "delegated",
            "if s.row[0]==7{t.row=s.row;t.alt=s.alt;}",
            "relay(&mut z,&mut s);let v=z.row;z.row=v;",
        ),
        (
            "loop",
            "t.row=s.row;for i in 0..1{t.alt=t.row;t.row=t.alt;}",
            "set(&mut z,&mut s);",
        ),
        // Indexed mutation requires the executable fallback even when
        // the selected allocation has no independent output template.
        ("indexed", "t.row=s.row;t.alt[0]=1;", "set(&mut z,&mut s);"),
        (
            "projected",
            "let a=[t];a[0].row=s.row;",
            "set(&mut z,&mut s);",
        ),
    ] {
        for width in [2, 4, 8] {
            for depth in [3, 5, 7, 9] {
                let mut src = format!(
                    "class V{{pub row:Array<i64>;pub alt:Array<i64>;}}fn set(t:&mut V,s:&mut V){{{body}}}fn relay(t:&mut V,s:&mut V){{set(&mut t,&mut s);}}fn h0(s:&mut V,q:&mut V)->V{{let mut z=new V([0],[0]);{init}return z;}}"
                );
                for i in 1..=depth {
                    let j = i - 1;
                    src.push_str(&format!("fn h{i}(s:&mut V,q:&mut V)->V{{"));
                    for arm in 1..width {
                        src.push_str(&format!(
                            "if s.row[0]=={arm}{{return h{j}(&mut s,&mut q);}}"
                        ));
                    }
                    src.push_str(&format!("return h{j}(&mut q,&mut s);}}"));
                }
                src.push_str(&format!("fn test(a:Array<i64>){{let mut x=new V([7],[9]);let mut y=new V([8],[0]);h{depth}(&mut x,&mut y).row[0]=42;}}"));
                REPLAY_WRITES.set(0);
                REPLAY_NODES.set(0);
                ROWS.set(0);
                TRANSFER_VISITS.set(0);
                check_capabilities(&src, None);
                let (writes, nodes, rows, visits) = (
                    REPLAY_WRITES.get(),
                    REPLAY_NODES.get(),
                    ROWS.get(),
                    TRANSFER_VISITS.get(),
                );
                println!("field versions {name} {width} {depth} {writes} {nodes} {rows} {visits}");
                assert!(
                    writes <= 8 * width
                        && nodes <= 96 * width * depth
                        && rows <= 8 * width * depth
                        && visits <= 64 * width * depth
                );
                for row in ["[7]", "[8]"] {
                    check_capabilities(&src.replace(row, "a"), Some(ErrorCode::E0301));
                }
                if name == "both" {
                    check_capabilities(&src.replace("[9]", "a"), None);
                    check_capabilities(
                        &src.replace("[9]", "a")
                            .replace("(&mut x,&mut y).row", "(&mut x,&mut y).alt"),
                        Some(ErrorCode::E0301),
                    );
                }
            }
        }
    }
}

#[test]
fn call_storage_field_version_independence() {
    for (set, init, bad) in [
        (
            "let v=t.row;t.row=s.row;t.alt=v;",
            "set(&mut z,&mut s);",
            false,
        ),
        (
            "t.row=s.row;let v=t.row;t.row=[0];t.alt=v;",
            "set(&mut z,&mut s);",
            true,
        ),
        (
            "t.row=s.row;",
            "let v=z.row;set(&mut z,&mut s);z.alt=v;",
            false,
        ),
        (
            "t.row=s.row;",
            "set(&mut z,&mut s);let v=z.row;z.row=[0];z.alt=v;",
            true,
        ),
        (
            "t.row=s.row;t.alt[0]=1;",
            "set(&mut z,&mut s);z.alt=z.row;",
            true,
        ),
    ] {
        let src=format!("class V{{pub row:Array<i64>;pub alt:Array<i64>;}}class Pair{{pub x:V;pub y:V;}}fn set(t:&mut V,s:&mut V){{{set}}}
        fn make(s:&mut V)->V{{let mut z=new V([0],[0]);{init}return z;}}fn one(s:&mut V)->V{{if s.row[0]==1{{return make(&mut s);}}return make(&mut s);}}
        fn both(p:&mut V,q:&mut V)->Pair{{let x=one(&mut p);let y=one(&mut q);return new Pair(x,y);}}
        fn test(a:Array<i64>){{let mut p=new V(a,[0]);let mut q=new V([2],[0]);let pair=both(&mut p,&mut q);pair.x.alt[0]=42;}}");
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
        check_capabilities(
            &src.replace("pair.x.alt[0]", "pair.x.alt=a;pair.y.alt[0]"),
            None,
        );
    }
}

#[test]
fn inferred_array_callback_wrapper_evidence() {
    for (ty, values, expr) in [
        ("Option<i32>", "Some(1)", "xs[0].map(|v|v).unwrap_or(2)"),
        (
            "Option<i32>",
            "Option::None",
            "xs[0].map(|v|v).unwrap_or(2)",
        ),
        (
            "Result<Option<i32>,String>",
            r#"Ok(None),Err("x")"#,
            "xs[0].unwrap().map(|v|v).unwrap_or(1)",
        ),
        (
            "Result<Option<i32>,String>",
            r#"Err("x"),Ok(Some(1))"#,
            "xs[0].map(|v|v.map(|x|x)).unwrap().unwrap_or(1)",
        ),
        (
            "Result<Option<i32>,String>",
            r#"Ok(None),Err("x")"#,
            "xs[0].map_err(|v|v).unwrap().map(|x|x).unwrap_or(1)",
        ),
    ] {
        for sig in ["Array".to_owned(), format!("Array<{ty}>")] {
            let src = format!(
                "fn test(xs:{sig}){{let n:i32={expr};println(n);}}fn main(){{test([{values}]);}}"
            );
            check_capabilities(&src, None);
            check_capabilities(
                &src.replace("i32", "i8")
                    .replace("unwrap_or(1)", "unwrap_or(256)")
                    .replace("unwrap_or(2)", "unwrap_or(256)"),
                Some(ErrorCode::E0052),
            );
        }
    }
}

#[test]
fn inferred_array_propagation_contracts() {
    for (ty, input, ret, body) in [
        (
            "Option<i32>",
            "[]",
            "Option<i32>",
            "if xs.len()==0{return None;}let v:i32=xs[0]?;return Some(v);",
        ),
        (
            "Result<i32,String>",
            "[Result::Ok(1)]",
            "Result<i32,String>",
            "let v:i32=xs[0]?;return Ok(v);",
        ),
        (
            "Result<Option<i32>,String>",
            "[Ok(None)]",
            "Result<i32,String>",
            "let v:i32=xs[0]?.unwrap_or(1);return Ok(v);",
        ),
        (
            "Option<i32>",
            "[]",
            "Result<i32,String>",
            "let f=||->Option<i32>{let v:i32=xs[0]?;return Some(v);};return Ok(1);",
        ),
        (
            "Result<i32,String>",
            "[]",
            "Option<i32>",
            "let f=||->Result<i32,String>{let v:i32=xs[0]?;return Ok(v);};return None;",
        ),
    ] {
        for sig in ["Array".to_owned(), format!("Array<{ty}>")] {
            check_capabilities(
                &format!("fn test(xs:{sig})->{ret}{{{body}}}fn main(){{test({input});}}"),
                None,
            );
        }
    }
}

#[test]
fn inferred_array_inherited_methods() {
    for parents in ["Left,Right", "Right,Left", "Left,Middle", "Middle,Left"] {
        for sig in ["Array", "Array<i64>"] {
            let src = format!(
                "interface Left{{fn l(self)->i64;}}interface Right{{fn r(self)->Array<i64>;}}interface Middle extends Right{{}}interface Both extends {parents}{{}}class C implements Both{{pub fn l(self)->i64{{1}}pub fn r(self)->Array<i64>{{[7]}}}}fn test(xs:{sig}){{println(xs.len());}}fn via(c:Both){{test(c.r());}}fn main(){{via(new C());}}"
            );
            let src = format!("import std::collections::Array;{src}");
            let (mut program, ds) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&src).tokenize().unwrap())
                    .parse();
            assert!(ds.is_empty(), "{ds:?}");
            let pass = crate::desugar::DesugarPass::run(&mut program, &mut []);
            assert!(pass.diagnostics.is_empty(), "{:?}", pass.diagnostics);
            let mut checker = TypeChecker::new();
            crate::register_prelude(&mut checker).unwrap();
            checker.check_program(&program);
            assert!(
                checker.errors.iter().all(|d| d.severity != Severity::Error),
                "{:?}",
                checker.errors
            );
        }
    }
}

#[test]
fn call_storage_exclusive_prefix_grid() {
    use super::replay::{PORT_PEAK, REPLAY_NODES, REPLAY_WRITES, ROWS, SUBSCRIPTIONS};
    use crate::semantic::array_method_effects::returns::{PROJECTED_STORES, WRITER_VISITS};
    use crate::semantic::array_method_effects::storage::{TRANSFER_VISITS, WORK};
    for (label, prefix) in [
        ("base", ""),
        ("read", "touch(s);"),
        ("local", "let tmp=new V([1],[1]);tmp.alt=[2];"),
        (
            "both",
            "touch(s);let tmp=new V([1],[1]);tmp.alt=[2];touch(tmp);",
        ),
        (
            "cleanup",
            "defer{touch(s);}let tmp=new V([1],[1]);tmp.alt=[2];",
        ),
    ] {
        for width in [2, 4, 8] {
            for depth in [3, 5, 7, 9] {
                let mut src="class V{pub row:Array<i64>;pub alt:Array<i64>;}fn touch(x:V){println(x.row[0]);}fn set(t:&mut V,s:&mut V){t.row=s.row;t.alt[0]=1;}fn h0(s:&mut V,q:&mut V)->V{let mut z=new V([0],[0]);set(&mut z,&mut s);return z;}".to_string();
                for i in 1..=depth {
                    let j = i - 1;
                    src.push_str(&format!("fn h{i}(s:&mut V,q:&mut V)->V{{{prefix}"));
                    for arm in 1..width {
                        src.push_str(&format!(
                            "if s.row[0]=={arm}{{return h{j}(&mut s,&mut q);}}"
                        ));
                    }
                    src.push_str(&format!("return h{j}(&mut q,&mut s);}}"));
                }
                src.push_str(&format!("fn test(a:Array<i64>){{let mut x=new V([7],[9]);let mut y=new V([8],[0]);h{depth}(&mut x,&mut y).row[0]=42;}}"));
                for counter in [
                    &REPLAY_NODES,
                    &REPLAY_WRITES,
                    &ROWS,
                    &PORT_PEAK,
                    &SUBSCRIPTIONS,
                    &WRITER_VISITS,
                    &PROJECTED_STORES,
                    &TRANSFER_VISITS,
                ] {
                    counter.set(0);
                }
                WORK.set(Default::default());
                check_capabilities(&src, None);
                let (nodes, writes, rows, ports, edges) = (
                    REPLAY_NODES.get(),
                    REPLAY_WRITES.get(),
                    ROWS.get(),
                    PORT_PEAK.get(),
                    SUBSCRIPTIONS.get(),
                );
                let (projections, stores, visits) = (
                    WRITER_VISITS.get(),
                    PROJECTED_STORES.get(),
                    TRANSFER_VISITS.get(),
                );
                let work = WORK.get();
                println!(
                    "exclusive {label} {width} {depth} {nodes} {writes} {rows} {ports} {edges} {projections} {stores} {visits} {work:?}"
                );
                assert!(
                    nodes <= 40 * width * depth && writes <= depth + 2 && rows <= 4 * depth + 2
                );
                assert!(edges <= (width + 3) * depth + 2 && ports <= 16 * depth + 16);
                assert!(projections <= 4 * depth && stores <= 4 * depth && visits <= 16 * depth);
                assert!(work.versions <= 16 + (width + 12) * depth);
                assert!(work.peak <= 256 * width * depth && work.facts <= 128 * width * depth);
                if label == "base" {
                    // Demand the nested writer as a local destination
                    // while proving the enclosing producer's effects.
                    let used = src
                        .replace("test(a:Array<i64>){", "test(a:Array<i64>)->V{")
                        .replace(".row[0]=42;}", ".row[0]=42;return x;}");
                    WRITER_VISITS.set(0);
                    PROJECTED_STORES.set(0);
                    check_capabilities(&used, None);
                    let (walk, retained) = (WRITER_VISITS.get(), PROJECTED_STORES.get());
                    println!("writer environments {width} {depth} {walk} {retained}");
                    assert!(walk > 1 && walk <= 2 * width * depth + 4 && retained <= 6);
                    check_capabilities(&used.replace("[7]", "a"), Some(ErrorCode::E0301));
                }
                for row in ["[7]", "[8]"] {
                    check_capabilities(&src.replace(row, "a"), Some(ErrorCode::E0301));
                }
            }
        }
    }
}

#[test]
fn call_storage_exclusive_prefix_bindings() {
    for prefix in [
        "touch(s);",
        "let tmp=new V([1],[1]);tmp.alt=[2];",
        "touch(s);let tmp=new V([1],[1]);tmp.alt=[2];defer{touch(tmp);}",
    ] {
        let src=format!("class V{{pub row:Array<i64>;pub alt:Array<i64>;}}class Pair{{pub x:V;pub y:V;}}
        fn touch(s:V){{println(s.row[0]);}}
        fn set(t:&mut V,s:&mut V){{t.row=s.row;t.alt[0]=1;}}
        fn make(s:&mut V)->V{{let mut z=new V([0],[0]);set(&mut z,&mut s);return z;}}
        fn one(s:&mut V)->V{{{prefix}if s.row[0]==1{{return make(&mut s);}}return make(&mut s);}}
        fn both(p:&mut V,q:&mut V)->Pair{{let x=one(&mut p);let y=one(&mut q);return new Pair(x,y);}}
        fn test(a:Array<i64>){{let mut p=new V(a,[0]);let mut q=new V([2],[0]);let pair=both(&mut p,&mut q);pair.x.row[0]=42;}}");
        check_capabilities(&src, Some(ErrorCode::E0301));
        check_capabilities(
            &src.replace("pair.x.row[0]", "pair.x.row=a;pair.y.row[0]"),
            None,
        );
        check_capabilities(
            &src.replace("both(&mut p,&mut q)", "both(&mut q,&mut p)"),
            None,
        );
    }
}

#[test]
fn call_storage_exclusive_prefix_order() {
    for (prefix, bad) in [
        ("s.row=s.alt;", true),
        ("s.row=s.alt;s.row=[0];", false),
        ("s.row=s.alt;let saved=s.row;s.row=[0];s.row=saved;", true),
        ("s.row=s.alt;defer{s.row=[0];}", true),
    ] {
        let src = format!(
            "class V{{pub row:Array<i64>;pub alt:Array<i64>;}}
        fn make(s:&mut V)->V{{let mut z=new V([0],[0]);z.row=s.row;z.alt[0]=1;return z;}}
        fn one(s:&mut V)->V{{{prefix}if s.row[0]==1{{return make(&mut s);}}return make(&mut s);}}
        fn test(a:Array<i64>){{let mut p=new V([1],a);one(&mut p).row[0]=42;}}"
        );
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
    }
}

fn observed_callback_result(kind: &str, w: usize) -> String {
    match kind {
        "closure" => format!("(||v{w})()"),
        "nested_callback" => {
            format!("Option::Some(v{w}).map(|x| (||[x][0])()).unwrap()")
        }
        "mapped" => format!("Option::Some(v{w}).map(|x|x).unwrap()"),
        "choice_callback" => format!("Option::Some(v{w}).map(true ? (|x:V|x) : (|x:V|x)).unwrap()"),
        "array_callback" => {
            format!("Option::Some(v{w}).map([|x:V|x][0]).unwrap()")
        }
        "transform_callback" => {
            format!("Option::Some(v{w}).map(Option::Some(|x:V|x).map(|f|f).unwrap()).unwrap()")
        }
        "returned_callback" => {
            format!("Option::Some(v{w}).map((|| (|x:V|x))()).unwrap()")
        }
        "wrapped_callback" => format!(
            "Option::Some(v{w}).map(Option::Some(|x:V|x).and_then(|f|Option::Some(f)).unwrap()).unwrap()"
        ),
        "named_produced_callback" => {
            format!("Option::Some(v{w}).map((|f:fn(V)->V| (|x:V|f(x)))((||ident)())).unwrap()")
        }
        "named_wrapped_callback" => format!(
            "Option::Some(v{w}).map((|f:fn(V)->V| (|x:V|f(x)))(Option::Some(ident).and_then(|f|Option::Some(f)).unwrap())).unwrap()"
        ),
        "named_selected_callback" => {
            format!("Option::Some(v{w}).map((|f:fn(V)->V| (|x:V|f(x)))([ident][0])).unwrap()")
        }
        "named_captured_callback" => {
            format!("Option::Some(v{w}).map((|f:fn(V)->V| (|x:V|f(x)))(ident)).unwrap()")
        }
        "captured_callback" => {
            format!("Option::Some(v{w}).map((|f:fn(V)->V| (|x:V|f(x)))(|x:V|x)).unwrap()")
        }
        "ident" => format!("ident(v{w})"),
        "array" => format!("[v{w}][0]"),
        "option" => format!("Option::Some(v{w}).unwrap()"),
        "boxed" => format!("new Box(v{w}).x"),
        "serial_combined_edit" => {
            format!("ident([Option::Some(new Box(v{w})).unwrap().x][0])")
        }
        _ => format!("v{w}"),
    }
}

#[test]
fn call_storage_observed_results() {
    use super::replay::{
        PORT_PEAK, REPLAY_NODES, REPLAY_WRITES, ROWS, SERIAL_WRITES, SUBSCRIPTIONS,
    };
    use crate::semantic::array_method_effects::returns::{PROJECTED_STORES, WRITER_VISITS};
    use crate::semantic::array_method_effects::storage::{TRANSFER_VISITS, WORK};
    for kind in [
        "print",
        "read",
        "serial",
        "reader",
        "serial_reader",
        "edit",
        "serial_edit",
        "closure",
        "mapped",
        "nested_callback",
        "choice_callback",
        "array_callback",
        "transform_callback",
        "returned_callback",
        "wrapped_callback",
        "captured_callback",
        "named_captured_callback",
        "named_produced_callback",
        "named_wrapped_callback",
        "named_selected_callback",
        "ident",
        "array",
        "option",
        "boxed",
        "serial_replace_edit",
        "serial_combined_edit",
    ] {
        let serial_calls = kind.starts_with("serial");
        let edit = kind.ends_with("edit");
        let mut by_width = Vec::new();
        for width in [2, 4, 8] {
            let mut facts = Vec::new();
            for depth in [3, 5, 7, 9] {
                let mut src = "class V{pub row:Array<i64>;pub alt:Array<i64>;}
                    fn touch(x:V){println(x.row[0]);}
                    fn set(t:&mut V,s:&mut V){t.row=s.row;t.alt[0]=1;}
                    fn h0(s:&mut V,q:&mut V)->V{let mut z=new V([0],[0]);set(&mut z,&mut s);return z;}"
                    .to_string();
                src.push_str("class Box{pub x:V;}fn ident(v:V)->V{v}");
                for i in 1..=depth {
                    let j = i - 1;
                    src.push_str(&format!("fn h{i}(s:&mut V,q:&mut V)->V{{touch(s);"));
                    for w in 1..=width {
                        let args = if w == width {
                            "&mut q,&mut s"
                        } else {
                            "&mut s,&mut q"
                        };
                        if w < width && !serial_calls {
                            src.push_str(&format!("if s.row[0]=={w}{{"));
                        }
                        src.push_str(&format!("let v{w}=h{j}({args});"));
                        src.push_str(&match kind {
                            "read" => format!("let r{w}=v{w}.row;"),
                            "reader" | "serial_reader" => format!("touch(v{w});"),
                            "edit" => format!("v{w}.alt=[2];"),
                            "serial_replace_edit" | "serial_combined_edit" if w < width => {
                                format!("println(v{w}.row[0]);v{w}.alt=[2];")
                            }
                            "serial_edit" if w < width => format!("v{w}.alt[0]=5;"),
                            _ => format!("println(v{w}.row[0]);"),
                        });
                        if w == width || !serial_calls {
                            let out = observed_callback_result(kind, w);
                            src.push_str(&format!("return {out};}}"));
                        }
                    }
                }
                src.push_str(&format!("fn test(a:Array<i64>)->V{{let observe=||a.len();observe();let mut x=new V([7],[9]);let mut y=new V([8],[0]);h{depth}(&mut x,&mut y).row[0]=42;return x;}}"));
                for c in [
                    &PORT_PEAK,
                    &REPLAY_NODES,
                    &REPLAY_WRITES,
                    &ROWS,
                    &SUBSCRIPTIONS,
                    &SERIAL_WRITES,
                    &WRITER_VISITS,
                    &PROJECTED_STORES,
                    &TRANSFER_VISITS,
                ] {
                    c.set(0);
                }
                WORK.set(Default::default());
                super::replay::PORT_LAYOUT.set((0, 0, 0, 0));
                check_capabilities(&src, None);
                let (nodes, writes, rows, edges, ports, serial) = (
                    REPLAY_NODES.get(),
                    REPLAY_WRITES.get(),
                    ROWS.get(),
                    SUBSCRIPTIONS.get(),
                    PORT_PEAK.get(),
                    SERIAL_WRITES.get(),
                );
                let (visits, stores, transfers, work) = (
                    WRITER_VISITS.get(),
                    PROJECTED_STORES.get(),
                    TRANSFER_VISITS.get(),
                    WORK.get(),
                );
                println!(
                    "observed {kind} {width} {depth} {nodes} {writes} {rows} {edges} {ports} {serial} {visits} {stores} {transfers} {work:?}"
                );
                println!(
                    "port layout {kind} {width} {depth} {:?}",
                    super::replay::PORT_LAYOUT.get()
                );
                facts.push(work.facts);
                assert!(work.facts <= 256 * depth * width && work.peak <= 512 * depth * width);
                assert!(nodes <= 100 * depth * width && rows <= 10 * depth * width);
                assert!(
                    visits <= 12 * depth * width
                        && edges <= 6 * depth * width
                        && ports
                            <= 16 * depth
                                + if kind.ends_with("reader") {
                                    2 * width * depth
                                } else {
                                    0
                                }
                );
                let mut expected = 2;
                for _ in 0..depth {
                    expected = width * expected
                        + match kind {
                            "edit" => width,
                            "serial_edit" | "serial_replace_edit" | "serial_combined_edit" => {
                                width - 1
                            }
                            _ => 0,
                        };
                }
                assert_eq!(serial, expected);
                if edit {
                    assert!(visits <= 5 * width * depth && stores <= 6 * width * depth);
                    assert!(writes <= 4 + 2 * width * depth);
                } else {
                    let store_bound = if matches!(
                        kind,
                        "closure"
                            | "mapped"
                            | "nested_callback"
                            | "choice_callback"
                            | "array_callback"
                            | "transform_callback"
                            | "returned_callback"
                            | "wrapped_callback"
                            | "captured_callback"
                            | "named_captured_callback"
                            | "named_produced_callback"
                            | "named_wrapped_callback"
                            | "named_selected_callback"
                    ) {
                        // Each lexical callback contributes its capture/result
                        // ports; depth must not multiply these dependencies.
                        2 + 2 * width
                    } else {
                        8
                    };
                    assert!(writes <= 4 && stores <= store_bound && edges <= 4 * depth * width);
                }
                for (row, borrow) in [
                    ("[7]", !serial_calls || depth % 2 == 0),
                    ("[8]", !serial_calls || depth % 2 == 1),
                ] {
                    check_capabilities(&src.replace(row, "a"), borrow.then_some(ErrorCode::E0301));
                }
            }
            // The number of distinct storage facts must grow at most
            // linearly even when each layer writes a new private field.
            for window in facts.windows(3) {
                assert!(
                    window[2] + window[0] <= 2 * window[1],
                    "{kind} {width}: {facts:?}"
                );
            }
            by_width.push(facts);
        }
        // Doubling the extra arms can at most double the incremental
        // facts. Transparent successor blocks share the incoming version.
        for ((a, b), c) in by_width[0].iter().zip(&by_width[1]).zip(&by_width[2]) {
            assert!(c + 2 * a <= 3 * b, "{kind} {by_width:?}");
        }
    }
}

#[test]
fn call_storage_callback_conversion_receiver() {
    let check = |source: &str, count: usize| {
        let diagnostics = errors(source);
        assert_eq!(diagnostics.len(), count, "{source}: {diagnostics:?}");
        assert!(
            diagnostics.iter().all(|d| d.code == ErrorCode::E0301),
            "{source}: {diagnostics:?}"
        );
    };
    for case in [
        "eprintln(v);return v;",
        "v.to_string();return v;",
        "let n=v?;return Ok(n);",
        "let n=v.unwrap_err().into();return Ok(n);",
    ] {
        let into = case.contains("return Ok");
        for (input, bad) in [("new Item(x.n)", false), ("x", true)] {
            let (ty, init, output) = if into {
                (
                    "Result<i64,Item>",
                    format!("Err({input})"),
                    "->Result<i64,i64>",
                )
            } else {
                ("Item", input.to_owned(), "")
            };
            for param in ["v".to_owned(), format!("v:{ty}")] {
                let src = format!(
                    r#"class Item implements Into<i64>{{pub n:i64;pub fn to_string(&mut self)->String{{self.n=2;return "item";}}pub fn into(self)->i64{{return self.n;}}}}
fn show(x:Item){{let m:Option<{ty}>=Option::Some({init});m.map(|{param}|{output}{{{case}}});}}
fn test(a:Array<Item>){{show(a[0]);}}"#
                );
                for chain in ["", "map(|b|b).", "map(|b|{return b;}).map(|c|c)."] {
                    let chained = src.replace("m.map(", &format!("m.{chain}map("));
                    // The callback parameter itself is read-only, even for a
                    // fresh input. Sharing x also retains the caller witness.
                    check(&chained, if into { 0 } else { 1 + 2 * usize::from(bad) });
                    if !into {
                        check(
                            &chained.replace(":Option<Item>", ""),
                            1 + 2 * usize::from(bad),
                        );
                        let local =
                            chained.replace(&format!("map(|{param}|{{{case}}});"), "unwrap();");
                        let display = case.replace("return v;", "");
                        check(
                            &local
                                .replace(";m.", ";let v=m.")
                                .replace("unwrap();}", &format!("unwrap();{display}}}")),
                            2 * usize::from(bad),
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn call_storage_selected_receiver() {
    for (order, selected, other) in [("&mut x,&mut y", "s", "q"), ("&mut y,&mut x", "q", "s")] {
        for replace in [true, false] {
            let assign = if replace {
                format!("{selected}.row=[5];")
            } else {
                String::new()
            };
            for (producer, setup) in [
                ("", ""),
                ("make", "z.row=s.row;z.alt[0]=1;"),
                ("make", "set(&mut z,&mut s);"),
                ("make", "set(&mut z,&mut s);println(z.row[0]);"),
            ] {
                let make = if producer.is_empty() {
                    String::new()
                } else {
                    format!(
                        "fn set(t:&mut V,s:&mut V){{t.row=s.row;t.alt[0]=1;}}fn make(s:&mut V)->V{{let mut z=new V([0],[0]);{setup}return z;}}"
                    )
                };
                let selected_result = if producer.is_empty() {
                    selected.to_owned()
                } else {
                    format!("{producer}(&mut {selected})")
                };
                let other_result = if producer.is_empty() {
                    other.to_owned()
                } else {
                    format!("{producer}(&mut {other})")
                };
                let src = format!(
                    "class V{{pub row:Array<i64>;pub alt:Array<i64>;}}{make}
                    fn h(s:&mut V,q:&mut V)->V{{if s.row[0]==1{{{assign}return {selected_result};}}return {other_result};}}
                    fn test(a:Array<i64>){{let mut x=new V(a,[0]);let mut y=new V([2],[0]);h({order}).row[0]=42;}}"
                );
                check_capabilities(&src, (!replace).then_some(ErrorCode::E0301));
                check_capabilities(&src.replace("[2],[0]", "a,[0]"), Some(ErrorCode::E0301));
            }
        }
    }
}

#[test]
fn inferred_array_deferred_collection_methods() {
    for sig in ["Array", "Array<Option<Array<i32>>>"] {
        for data in ["[1]", "[]"] {
            check_capabilities(
                &format!(
                    "import std::collections::FrozenArray;fn test(xs:{sig}){{let f:FrozenArray<i32>=xs[0].unwrap().freeze();println(f.len());}}fn main(){{test([Some({data})]);}}"
                ),
                None,
            );
        }
    }
    for (ty, arg) in [
        ("Option<Array<i32>>", "Some(DATA)"),
        ("Result<Array<i32>,String>", r#"Ok(DATA),Err("x")"#),
    ] {
        for data in ["[1]", "[]"] {
            for body in [
                "let v:i32=xs[0].unwrap().slice(0,1)[0];",
                "let v:i32=xs[0].unwrap().concat([0])[0];",
                "let v:i32=xs[0].unwrap().freeze()[0];",
                "let f=xs[0].unwrap().freeze();let g=true?f:f;let v:i32=g[0];",
                "let f=xs[0].unwrap().freeze();let g=[f];let v:i32=g[0][0];",
                "let f=xs[0].unwrap().freeze();let g=[[true?f:f]];let v:i32=g[0][0][0];",
                "let n:i32=0;xs[0].unwrap().index_of(n);",
                "let n:i32=0;xs[0].unwrap().contains(n);",
                "let n:i32=0;xs[0].unwrap().content_equals([n]);",
            ] {
                for sig in ["Array".to_string(), format!("Array<{ty}>")] {
                    let src = format!(
                        "fn test(xs:{sig}){{{body}}}fn main(){{test([{}]);}}",
                        arg.replace("DATA", data)
                    );
                    if data == "[1]" {
                        let conflict = src.replace("[1]", "[true]");
                        if sig == "Array" && body.contains("concat") {
                            assert_eq!(
                                errors(&conflict).iter().map(|d| d.code).collect::<Vec<_>>(),
                                vec![ErrorCode::E0201, ErrorCode::E0201],
                                "{conflict}"
                            );
                        } else {
                            check_capabilities(&conflict, Some(ErrorCode::E0201));
                        }
                        check_capabilities(
                            &src.replace("i32", "i8").replace("[1]", "[999]"),
                            Some(ErrorCode::E0052),
                        );
                    }
                    check_capabilities(&src, None);
                }
            }
        }
    }
}

#[test]
fn call_storage_observed_order_and_aliases() {
    for (body, bad) in [
        (
            "let p=make(&mut x);let q=make(&mut y);p.row=a;q.row[0]=42;",
            false,
        ),
        (
            "let p=make(&mut x);let q=make(&mut y);p.row=a;p.row[0]=42;",
            true,
        ),
        (
            "let p=make(&mut x);let q=make(&mut y);p.row=a;q.row=p.row;q.row[0]=42;",
            true,
        ),
        ("let z=select_one(&mut x,&mut y);x.row=a;z.row[0]=42;", true),
        ("let z=select_one(&mut x,&mut y);z.row=a;x.row[0]=42;", true),
        (
            "let z=select_one(&mut x,&mut y);z.row=a;z.row=[0];z.row[0]=42;",
            false,
        ),
        (
            "let z=select_one(&mut x,&mut y);let saved=z.row;z.row=a;saved[0]=42;",
            false,
        ),
        ("x.row=a;let z=select_one(&mut x,&mut y);x.row[0]=42;", true),
    ] {
        let src = format!(
            "class V{{pub row:Array<i64>;pub alt:Array<i64>;}}fn set(t:&mut V,s:&mut V){{t.row=s.row;t.alt[0]=1;}}fn make(s:&mut V)->V{{let mut z=new V([0],[0]);set(&mut z,&mut s);return z;}}
            fn select_one(s:&mut V,q:&mut V)->V{{if s.row[0]==1{{s.row=[5];return s;}}return q;}}
            fn test(a:Array<i64>){{let mut x=new V([1],[0]);let mut y=new V([2],[0]);{body}}}"
        );
        check_capabilities(&src, bad.then_some(ErrorCode::E0301));
    }
}

#[test]
fn call_storage_callback_witness() {
    for (owner, variant, method) in [
        ("Option<Item>", "Some", "map"),
        ("Result<Item,String>", "Ok", "map"),
        ("Result<String,Item>", "Err", "map_err"),
    ] {
        for value in ["new Item(x.n)", "x"] {
            for (display, bad) in [("v", true), ("new Item(v.n)", false)] {
                let src = format!(
                    r#"class Item{{pub n:i64;pub fn to_string(&mut self)->String{{self.n=2;return "item";}}}}
fn show(x:Item){{let m:{owner}={variant}({value});m.{method}(|v|{{println({display});return v;}});}}
fn test(a:Array<Item>){{show(a[0]);}}"#
                );
                let ds = errors(&src);
                if bad {
                    // The callback parameter is always read-only; forwarding the
                    // caller's item retains both the enclosing object and array witnesses.
                    let expected = if value == "x" { 3 } else { 1 };
                    assert_eq!(ds.len(), expected, "{src} {ds:?}");
                    assert!(ds.iter().all(|d| d.code == ErrorCode::E0301));
                    assert_eq!(ds[0].code, ErrorCode::E0301);
                    assert!(
                        ds[0]
                            .labels
                            .iter()
                            .any(|l| l.message.contains("field `n` is written here")),
                        "{ds:?}"
                    );
                } else {
                    assert!(ds.is_empty(), "{src} {ds:?}");
                }
            }
        }
    }
}

#[test]
fn inferred_array_deferred_join() {
    for (ty, arg) in [
        ("Option<Array<String>>", "Some(DATA)"),
        ("Result<Array<String>,i64>", "Ok(DATA),Err(2)"),
    ] {
        for sig in ["Array".to_owned(), format!("Array<{ty}>")] {
            for transform in ["", "slice(0,0).", "concat([]).", "slice(0,0).concat([])."] {
                let src = format!(
                    r#"fn test(xs:{sig}){{println(xs[0].unwrap().{transform}join(","));}}fn main(){{test([{}]);}}"#,
                    arg.replace("DATA", "[]")
                );
                check_capabilities(&src, None);
                check_capabilities(
                    &src.replace(&arg.replace("DATA", "[]"), &arg.replace("DATA", "[1]")),
                    Some(ErrorCode::E0201),
                );
            }
        }
    }
}
#[test]
fn call_storage_composed_receiver() {
    for (order, selected, other) in [("&mut x,&mut y", "s", "q"), ("&mut y,&mut x", "q", "s")] {
        for tail in [
            "h(ARGS)",
            "[h(ARGS)][0]",
            "Option::Some(h(ARGS)).unwrap()",
            "new Box(h(ARGS)).x",
            "[Option::Some(h(ARGS))][0].unwrap()",
        ] {
            for body in [
                "if s.row[0]==1{WRITE return SEL;}return OTHER;",
                "let mut r=OTHER;if s.row[0]==1{WRITE r=SEL;}return r;",
                "let mut r=SEL;if s.row[0]==1{WRITE}else{r=OTHER;}return r;",
                "let mut r=OTHER;if s.row[0]==1{r=SEL; WRITE}println(1);return r;",
            ] {
                let src=format!("class V{{pub row:Array<i64>;}}class Box{{pub x:V;}}fn h(s:&mut V,q:&mut V)->V{{{body}}}fn test(a:Array<i64>){{let mut x=new V(a);let mut y=new V([2]);{tail}.row[0]=42;}}").replace("SEL",selected).replace("OTHER",other).replace("ARGS",order);
                check_capabilities(&src.replace("WRITE", &format!("{selected}.row=[5];")), None);
                check_capabilities(&src.replace("WRITE", ""), Some(ErrorCode::E0301));
            }
        }
    }
}

#[test]
fn call_storage_named_callback_result_types() {
    for producer in ["copy", "identity"] {
        for binding in [
            "",
            "let f=PRODUCER;",
            "let f:fn(Item)->Item=PRODUCER;",
            "let f:fn(Item)->Item=PRODUCER;let g=true ? f : PRODUCER;",
            "let f=PRODUCER;let g=f;",
            "let f=true ? PRODUCER : PRODUCER;",
            "let f=[PRODUCER][0];",
            "let f=(||PRODUCER)();",
            "let f=Option::Some(PRODUCER).unwrap();",
        ] {
            let callback = if binding.contains("let g") {
                "g"
            } else if binding.is_empty() {
                producer
            } else {
                "f"
            };
            for use_result in [
                "m.map(CALLBACK).map(|v|{eprintln(v);return v;});",
                "m.map(true ? CALLBACK : CALLBACK).map(|v|{eprintln(v);return v;});",
                "m.map([CALLBACK][0]).map(|v|{eprintln(v);return v;});",
                "m.map((||CALLBACK)()).map(|v|{eprintln(v);return v;});",
                "m.map(Option::Some(CALLBACK).unwrap()).map(|v:Item|{eprintln(v);return v;});",
                "let v=m.map(CALLBACK).unwrap();eprintln(v);",
                "m.map(CALLBACK).map(|v:Item|{v.to_string();return v;});",
            ] {
                let src = String::from(
                    r#"class Item{pub n:i64;pub fn to_string(&mut self)->String{self.n=2;return "item";}}
fn copy(x:Item)->Item{new Item(x.n)}fn identity(x:Item)->Item{x}
fn show(x:Item){BINDING let m=Option::Some(x);USE}
fn test(a:Array<Item>){show(a[0]);}"#,
                )
                .replace("BINDING", &binding.replace("PRODUCER", producer))
                .replace("USE", &use_result.replace("CALLBACK", callback));
                // A map callback receives its result by value, so its own
                // mutation is invalid even when the producer made a fresh object.
                // Identity additionally preserves show's readonly parameter and
                // the caller's readonly array element.
                let count = usize::from(use_result.contains("map(|v"))
                    + 2 * usize::from(producer == "identity");
                let ds = errors(&src);
                assert_eq!(
                    ds.iter().map(|d| d.code).collect::<Vec<_>>(),
                    vec![ErrorCode::E0301; count],
                    "{src}: {ds:?}"
                );
            }
        }
    }
}

#[test]
fn call_storage_selected_callbacks_keep_distinct_origins() {
    for (binding, callback) in [
        ("", "true ? copy : identity"),
        ("", "[copy,identity][1]"),
        (
            "let callbacks=[copy];callbacks[0]=identity;",
            "callbacks[0]",
        ),
        (
            "let callbacks=[copy];let alias=callbacks;alias[0]=identity;",
            "callbacks[0]",
        ),
        ("", "Option::Some(identity).unwrap()"),
        ("let f=|ignored:Item|x;", "f"),
    ] {
        let source = format!(
            r#"
class Item{{pub n:i64;pub fn to_string(&mut self)->String{{self.n=2;return "item";}}}}
fn copy(x:Item)->Item{{new Item(x.n)}}fn identity(x:Item)->Item{{x}}
fn show(x:Item){{{binding} let m=Option::Some(x);m.map({callback}).map(|v:Item|{{eprintln(v);return v;}});}}
fn test(a:Array<Item>){{show(a[0]);}}
"#
        );
        let ds = errors(&source);
        assert_eq!(
            ds.iter().map(|d| d.code).collect::<Vec<_>>(),
            [ErrorCode::E0301; 3],
            "{source}: {ds:?}"
        );
    }
}

#[test]
fn call_storage_selected_callback_capture_results() {
    for callback in [
        "true ? (|x:V|x) : (|x:V|q)",
        "[|x:V|x,|x:V|q][1]",
        "(|| (|x:V|q))()",
        "Option::Some(|x:V|q).map(|f|f).unwrap()",
        "Option::Some(|x:V|q).and_then(|f|Option::Some(f)).unwrap()",
        "(|f:fn(V)->V| (|x:V|f(x)))(|x:V|q)",
        "(|f:fn(V)->V| (|x:V|f(x)))(Option::Some(|x:V|q).and_then(|f|Option::Some(f)).unwrap())",
    ] {
        for (input, error) in [("[1]", None), ("a", Some(ErrorCode::E0301))] {
            check_capabilities(
                &format!(
                    "class V{{pub row:Array<i64>;}}fn h(s:V,q:V)->V{{return Option::Some(s).map({callback}).unwrap();}}fn test(a:Array<i64>){{let s=new V([0]);let q=new V({input});h(s,q).row[0]=42;}}"
                ),
                error,
            );
        }
    }
}

#[test]
fn inferred_array_nested_reverse_integer_context() {
    for depth in 2..=5 {
        for method in ["", ".slice(0,1)"] {
            let indexes = "[0]".repeat(depth - 1);
            for data in ["1", "true", "999"] {
                let input = format!("{}{}{}", "[".repeat(depth), data, "]".repeat(depth));
                for declaration in [1, 2] {
                    let signature = match declaration {
                        1 => ":Array".into(),
                        _ => format!(":{}i8{}", "Array<".repeat(depth), ">".repeat(depth)),
                    };
                    let source = format!(
                        "fn test(xs{signature}){{let x:i8=xs{indexes}{method}[0];println(x);}}fn main(){{test({input});}}"
                    );
                    check_capabilities(
                        &source,
                        match data {
                            "true" => Some(ErrorCode::E0201),
                            "999" => Some(ErrorCode::E0052),
                            _ => None,
                        },
                    );
                }
            }
        }
    }
    check_capabilities(
        "fn test(xs:Array){let x:i32=xs[0][0];println(x);}fn main(){test([[1]]);}",
        None,
    );
    for operation in ["slice(0,1)", "freeze()"] {
        for unrelated in ["", "let o=Option::Some(1);println(o.unwrap());"] {
            check_capabilities(
                &format!(
                    "fn test(xs:Array){{if xs[0].len()>0{{let x:i32=xs[0].{operation}[0];println(x);}}}}fn main(){{{unrelated}test([[]]);}}"
                ),
                None,
            );
        }
    }
}

#[test]
fn call_storage_generic_receiver_results() {
    for generic in [true, false] {
        for writer in ["", "pub fn change(&mut self){self.n=3;}"] {
            for conversion in ["", "self.n=2;"] {
                for copy in [false, true] {
                    for consume in ["println(y.n);", "eprintln(y);"] {
                        let helper = if generic {
                            "fn id<T>(x:T)->T{x}"
                        } else {
                            "fn id(x:Item)->Item{x}"
                        };
                        let value = if copy { "new Item(x.n)" } else { "x" };
                        let source = format!(
                            "class Item{{pub n:i64;pub fn to_string(self)->String{{{conversion}return \"item\";}}{writer}}}{helper}fn show(x:Item){{let y=id({value});{consume}}}fn test(a:Array<Item>){{show(a[0]);}}"
                        );
                        let diagnostics = errors(&source);
                        let expected = usize::from(!conversion.is_empty())
                            + 2 * usize::from(
                                !copy && !conversion.is_empty() && consume == "eprintln(y);",
                            );
                        assert_eq!(
                            diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
                            vec![ErrorCode::E0301; expected],
                            "{source}: {diagnostics:?}"
                        );
                        if !copy && !conversion.is_empty() && consume == "eprintln(y);" {
                            assert!(
                                errors(&source)
                                    .iter()
                                    .flat_map(|d| &d.labels)
                                    .any(|l| l.message.contains("field `n` is written here"))
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn call_storage_nested_callback_dependencies() {
    use crate::semantic::array_method_effects::returns::{
        CLOSURE_NODES, FORWARD_BINDINGS, SUBSTITUTION_PEAK,
    };
    for form in ["CALL", "Option::Some(CALL).unwrap()", "[CALL][0]"] {
        for width in [2, 3, 4] {
            for depth in [3, 6, 9, 13] {
                let mut source = String::from(
                    "class V{pub row:Array<i64>;}fn test(a:Array<i64>){let f0=|v:V,q:V|v;",
                );
                for i in 1..=depth {
                    source.push_str(&format!("let f{i}=|v:V,q:V|{{return "));
                    for j in 1..width {
                        let call = form.replace("CALL", &format!("f{}(v,q)", i - 1));
                        source.push_str(&format!("v.row[0]=={j}?{call}:"));
                    }
                    let call = form.replace("CALL", &format!("f{}(q,v)", i - 1));
                    source.push_str(&format!("{call};}};"));
                }
                source.push_str(&format!(
                    "let x=new V([0]);let y=new V([1]);f{depth}(x,y).row[0]=42;}}"
                ));
                FORWARD_BINDINGS.set(0);
                CLOSURE_NODES.set(0);
                SUBSTITUTION_PEAK.set(0);
                super::CLOSURE_COPIES.set(0);
                check_capabilities(&source, None);
                let work = FORWARD_BINDINGS.get();
                let copies = super::CLOSURE_COPIES.get();
                let weak = CLOSURE_NODES.get();
                let retained = SUBSTITUTION_PEAK.get();
                println!(
                    "callback dependencies {form} {depth} {width} {work} copies={copies} weak={weak} retained={retained}"
                );
                assert!(weak <= 16 * depth * width);
                assert!(retained <= 8 * width + 2);
                assert!(work <= 2 * depth + 2);
                assert_eq!(copies, 0);
                for from in ["[0]", "[1]"] {
                    // Replace only constructor arguments, preserving subscripts.
                    check_capabilities(
                        &source.replace(&format!("new V({from})"), "new V(a)"),
                        Some(ErrorCode::E0301),
                    );
                }
            }
        }
    }
}

#[test]
fn call_storage_forwarded_reader_unwind() {
    check_capabilities(
        "class V{pub row:Array<i64>;}fn test(a:Array<i64>){let w=new V([0]);w.row=a;let f=|v:V|{return v;let z=v.row[0];};defer{w.row[0]=42;}f(w);w.row=[0];}",
        None,
    );
    for (read, expected) in [("v.row", None), ("v.row[0]", Some(ErrorCode::E0301))] {
        check_capabilities(
            &format!(
                "class V{{pub row:Array<i64>;}}fn test(a:Array<i64>){{let w=new V([0]);w.row=a;let f=|v:V|{{let z={read};return v;}};defer{{w.row[0]=42;}}f(w);w.row=[0];}}"
            ),
            expected,
        );
    }
}

#[test]
fn call_storage_dispatched_callbacks_reuse_the_previous_solution() {
    use super::replay::TARGET_SOLVES;
    // The selected body's parameter is fed only by a copy from the old
    // solution, so its call resolves without solving the graph again.
    for (body, code) in [
        ("x[0]=v;v", Some(ErrorCode::E0301)),
        ("println(x[0]);v", None),
    ] {
        let src = format!(
            "fn test(a:Array<i64>){{let x=a;let mut f=|g:&mut fn(i64)->i64|g(1);
            if a.len()>0{{f=|g:&mut fn(i64)->i64|g(2);}}
            let mut callback:fn(i64)->i64=|v:i64|{{{body}}};f(&mut callback);}}"
        );
        TARGET_SOLVES.set(0);
        let ds = errors(&src);
        assert_eq!(
            ds.iter().map(|d| d.code).collect::<Vec<_>>(),
            code.into_iter().flat_map(|c| [c, c]).collect::<Vec<_>>(),
            "{src}: {ds:?}"
        );
        assert_eq!(TARGET_SOLVES.get(), 1, "{src}");
    }
    // A callee read from a cell written by the dispatched body is never
    // answered from the earlier solution.
    for (write, code) in [("x[0]=2;", Some(ErrorCode::E0301)), ("", None)] {
        let src = format!(
            "fn test(a:Array<i64>){{let x=a;let mut cb=||{{}};let mut g=||{{}};
            if a.len()>0{{g=||{{cb=||{{{write}}};cb();}};}}
            g();}}"
        );
        TARGET_SOLVES.set(0);
        // Mutable lambda captures also raise the unrelated task-sharing
        // error; only the provenance verdict is under test here.
        let ds = errors(&src);
        let provenance = ds
            .iter()
            .map(|d| d.code)
            .filter(|c| *c != ErrorCode::E2402)
            .collect::<Vec<_>>();
        assert_eq!(
            provenance,
            code.into_iter().collect::<Vec<_>>(),
            "{src}: {ds:?}"
        );
        assert!(TARGET_SOLVES.get() >= 2, "{src}");
    }
}

// A named function declared after the enclosing function returns a lambda
// whose body is numbered after the nested closure invoking it.
#[test]
fn call_storage_nested_closure_invokes_later_named_lambda() {
    for call in [
        "let m=[make];let h=m[0](&mut p);h();",
        "let m=if p.x.row.len()>0 {make} else {make};let h=m(&mut p);h();",
    ] {
        for (op, code) in [
            ("println(w.x.row[0]);", None),
            ("w.x.row[0]=42;", Some(ErrorCode::E0301)),
        ] {
            check_capabilities(
                &format!(
                    "{FIELD_PAIR}fn test(a:Array<i64>){{{FIELD_ARGS}let g=|p:&mut W|{{let k=||{{}};k();{call}}};let z=make;z(&mut w);w.x.row=a;g(&mut w);}}fn make(w:&mut W)->fn()->void{{||{{{op}}}}}"
                ),
                code,
            );
        }
    }
}

#[test]
fn parameter_capabilities_lexical_reader_modes_preserve_nested_types() {
    for declarations in [
        "class V<T>{pub row:Array<T>;}class W<T>{pub x:V<T>;}",
        "class W<T>{pub x:V<T>;}class V<T>{pub row:Array<T>;}",
    ] {
        for (mode, argument) in [
            ("W<i64>", "w"),
            ("&W<i64>", "&w"),
            ("&mut W<i64>", "&mut w"),
        ] {
            for callee in ["reader", "alias"] {
                let source = format!(
                    "{declarations}fn test(a:Array<i64>){{let mut w=new W<i64>(new V<i64>(a));let reader=|p:{mode}|p.x.row.len();let alias=reader;println({callee}({argument}));}}"
                );
                check_capabilities(&source, None);
            }
        }
    }
}

// A failed installation keeps the call's instantiated nodes, so the return
// value and the remaining installations still name the same allocation.
#[test]
fn failed_installation_keeps_call_namespace() {
    let nodes = std::sync::Arc::new(vec![
        Term::Site(false, vec![]),
        Term::Unknown,
        Term::Join(vec![1, 0]),
    ]);
    let failing = Summary {
        root: 2,
        nodes: nodes.clone(),
    };
    let site = Summary { root: 0, nodes };
    let mut access = Access {
        active: true,
        ..Default::default()
    };
    let call = ExprId::fresh();
    INSTANTIATED_NODES.set(0);
    assert!(!access.instantiate_bound(&failing, |_| None, call, ExprId::fresh(), 0));
    assert_eq!(INSTANTIATED_NODES.get(), 2);
    let (stored, result) = (ExprId::fresh(), ExprId::fresh());
    assert!(access.instantiate_bound(&site, |_| None, call, stored, 0));
    assert!(access.instantiate_output(&site, &[], call, result));
    // Both reuse the site created before the failure.
    assert_eq!(INSTANTIATED_NODES.get(), 2);
    // Another call gets its own allocation.
    assert!(access.instantiate_output(&site, &[], ExprId::fresh(), ExprId::fresh()));
    assert_eq!(INSTANTIATED_NODES.get(), 3);
}

// Blocking cells keep a replaceable slot whose value is handed out by
// reference. Shared synchronized handle operations are permitted, including
// through arrays and interfaces; borrowed payloads retain their restrictions.
#[test]
fn storage_cells_and_sync_interfaces_keep_aliases() {
    let decl = "interface S extends Sync{fn rows(self)->Mutex<Array<i64>>;fn n(self)->i64;}class C implements S{pub l:Mutex<Array<i64>>;pub fn rows(self)->Mutex<Array<i64>>{self.l}pub fn n(self)->i64{1}}";
    for (src, codes) in [
        ("fn f(cs:Array<BlockingCell<Array<i64>>>){let c=cs[0];let v=c.get();v[0]=1;}".to_owned(), vec![ErrorCode::E0301]),
        ("fn f(cs:Array<BlockingCell<Array<i64>>>){let v=cs[0].get();println(v);}".to_owned(), vec![]),
        ("fn f(cs:Array<BlockingCell<Array<i64>>>){let c=cs[0];c.set([9]);}".to_owned(), vec![]),
        ("fn f(cs:Array<BlockingCell<Array<i64>>>){let c=cs[0];c.set([9]);let v=c.get();v[0]=1;}".to_owned(), vec![ErrorCode::E0301]),
        ("fn f(cs:Array<BlockingRwCell<Array<i64>>>){let c=cs[0];let v=c.read();v[0]=1;}".to_owned(), vec![ErrorCode::E0301]),
        ("fn f(cs:Array<BlockingRwCell<Array<i64>>>){let c=cs[0];c.write([9]);}".to_owned(), vec![]),
        ("fn f(cs:Array<BlockingCell<i64>>){let c=cs[0];c.set(c.get()+1);}".to_owned(), vec![]),
        ("fn f(cs:&mut Array<Channel<Array<i64>>>){let c=cs[0];let v=c.recv();v[0]=1;}".to_owned(), vec![]),
        ("fn f(cs:Array<Channel<Array<i64>>>){let c=cs[0];c.send([1]);}".to_owned(), vec![]),
        (format!("{decl}fn f(xs:Array<S>){{let s=xs[0];let l=s.rows();lock l as mut x{{x[0]=1;}}}}"), vec![]),
        (format!("{decl}fn f(xs:Array<C>){{let s=xs[0];let l=s.rows();lock l as mut x{{x[0]=1;}}}}"), vec![]),
        (format!("{decl}fn f(xs:Array<S>){{let s=xs[0];println(s.n());}}"), vec![]),
        ("fn f(cs:&mut Array<BlockingCell<Array<i64>>>){let c=cs[0];c.set([9]);let v=c.get();v[0]=1;}".to_owned(), vec![]),
        ("fn f(cs:&mut Array<BlockingRwCell<Array<i64>>>){let c=cs[0];c.write([9]);}".to_owned(), vec![]),
    ] {
        let ds = errors(&src);
        assert_eq!(ds.iter().map(|d| d.code).collect::<Vec<_>>(), codes, "{src}: {ds:?}");
    }
}
#[test]
fn replaced_mutable_place_reports_each_write_once() {
    const G: &str = "class G{pub static mut g:Array<Array<i64>>=[[0]];}";
    for (src, expected) in [
        // The caller's own place: storing into it is not a write.
        (
            "fn put(out:&mut Array<Array<i64>>){let v=[[0]];out=v;}fn test(a:Array<i64>){let mut l=[[0]];put(&mut l);l[0]=a;}".to_owned(),
            vec![],
        ),
        (
            "fn make(out:&mut Array<Array<i64>>)->Array<Array<i64>>{let v=[[0]];out=v;return v;}fn test(a:Array<i64>,l:&mut Array<Array<i64>>){let r=make(&mut l);r[0]=a;}".to_owned(),
            vec![],
        ),
        ("fn test(a:Array<i64>,l:&mut Array<Array<i64>>){l=[a];}".to_owned(), vec![]),
        // One write witness, one diagnostic, through either alias.
        (
            "fn make(out:&mut Array<Array<i64>>)->Array<Array<i64>>{let v=[[0]];out=v;return v;}fn test(a:Array<i64>){let mut l=[[0]];let r=make(&mut l);r[0]=a;r[0][0]=42;}".to_owned(),
            vec![ErrorCode::E0301],
        ),
        (
            "fn put(out:&mut Array<Array<i64>>){let v=[[0]];out=v;}fn test(a:Array<i64>){let mut l=[[0]];put(&mut l);l[0]=a;l[0][0]=42;}".to_owned(),
            vec![ErrorCode::E0301],
        ),
        // The callee also retains the new value in static storage.
        (
            format!("{G}fn put(out:&mut Array<Array<i64>>){{let v=[[0]];out=v;G::g=v;}}fn test(a:Array<i64>){{let mut l=[[0]];put(&mut l);l[0]=a;}}"),
            vec![ErrorCode::E2408],
        ),
        (
            format!("{G}fn put(out:&mut Array<Array<i64>>){{let v=[[0]];out=v;G::g=v;}}fn test(a:Array<i64>){{let mut l=[[0]];put(&mut l);l[0]=[a[0]];}}"),
            vec![],
        ),
    ] {
        let ds = errors(&src);
        assert_eq!(ds.iter().map(|d| d.code).collect::<Vec<_>>(), expected, "{src}: {ds:?}");
    }
}
#[test]
fn callee_builtin_mutation_keeps_its_witness() {
    // Each certain write in a helper reports E0301 at the call, with the
    // helper's own operation as the secondary witness.
    for (op, label) in [
        ("push(1)", "`push` is a mutating array method"),
        ("sort()", "`sort` is a mutating array method"),
        ("pop()", "`pop` is a mutating array method"),
        (
            "sort_by(&mut compare)",
            "`sort_by` is a mutating array method",
        ),
    ] {
        for call in ["edit(&mut w)", "relay(&mut w,0)", "relay(&mut w,true)"] {
            let src = format!(
                "class W{{pub x:Array<i64>;}}fn cmp(a:i64,b:i64)->bool{{a<b}}fn edit(w:&mut W){{let mut compare:fn(i64,i64)->bool=cmp;w.x.{op};}}fn relay<T>(w:&mut W,value:T){{edit(&mut w);}}fn test(a:Array<i64>){{let mut w=new W(a);{call};}}"
            );
            let ds = errors(&src);
            assert_eq!(
                ds.iter().map(|d| d.code).collect::<Vec<_>>(),
                vec![ErrorCode::E0301],
                "{src}: {ds:?}"
            );
            let at = "import std::collections::Array; ".len()
                + src.find(op.split('(').next().unwrap()).unwrap();
            assert!(
                ds[0]
                    .labels
                    .iter()
                    .any(|l| l.message == label && l.span.start == at),
                "{src}: {ds:?}"
            );
        }
    }
}
// Exports and origin queries after a long write-free region share one
// predecessor walk per (slot, block). Grow the region and the store count
// separately: block visits scale with the region only. A write between
// the stores still separates exposed stores from earlier clean ones.
#[test]
fn storage_live_versions_share_predecessor_walks() {
    use crate::semantic::array_method_effects::storage::LIVE_VISITS;
    let source = |first: &str, blocks: usize, stores: usize, middle: &str| {
        let mut src = String::from(
            "class V{pub row:Array<i64>;}class W{pub x:V;}class G{pub static mut s:V=new V([0]);}fn test(a:&Array<i64>,cond:bool,out:&mut W){let v=new V([0]);",
        );
        src.push_str(first);
        for _ in 0..blocks {
            src.push_str("if cond{println(1);}");
        }
        for i in 0..stores {
            if i == stores / 2 {
                src.push_str(middle);
            }
            src.push_str("out.x=v;G::s=v;");
        }
        src.push('}');
        src
    };
    for first in ["v.row=[1];", "v.row=a;"] {
        let exposed = usize::from(first.contains('a'));
        let mut by_blocks = Vec::new();
        for blocks in [8, 32, 128] {
            for stores in [4, 16, 64] {
                LIVE_VISITS.set(0);
                let ds = errors(&source(first, blocks, stores, ""));
                assert_eq!(ds.len(), 2 * stores * exposed, "{ds:?}");
                assert!(ds.iter().all(|d| d.code == ErrorCode::E2408));
                let visits = LIVE_VISITS.get();
                println!("first={first} blocks={blocks} stores={stores} visits={visits}");
                assert!(visits <= 3 * blocks + 8, "blocks={blocks} visits={visits}");
                by_blocks.push((blocks, visits));
            }
        }
        for pair in by_blocks.chunks(3) {
            assert!(pair.iter().all(|&(_, v)| v == pair[0].1), "{by_blocks:?}");
        }
    }
    for stores in [4, 16] {
        let ds = errors(&source("v.row=[1];", 8, stores, "v.row=a;"));
        // The late write itself exposes through `out.x`, which already
        // aliases `v`; every later store exposes too.
        assert_eq!(ds.len(), 2 * (stores - stores / 2) + 1, "{ds:?}");
        let ds = errors(&source("v.row=a;", 8, stores, "v.row=[1];"));
        assert_eq!(ds.len(), 2 * (stores / 2), "{ds:?}");
    }
}

#[test]
fn parameter_capabilities_reject_reachable_writes() {
    for body in [
        "p.n=1;",
        "p.a[0]=1;",
        "p.a.push(1);",
        "let q=p; q.n=1;",
        "let mut q=p; q.a.push(1);",
        "let q=[p]; q[0].n=1;",
        "let f=|| {p.n=1;}; f();",
        "let q=identity(p); q.n=1;",
        "let q=true?p:new P(0,[0]); q.n=1;",
    ] {
        let source = format!(
            "class P {{pub n:i64;pub a:Array<i64>;}} fn identity(p:P)->P{{p}} fn test(p:P){{{body}}}"
        );
        let diagnostics = errors(&source);
        assert!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E0301),
            "{source}: {diagnostics:?}"
        );
    }
    for body in ["m.insert(0,1);", "m.remove(0);", "m.increment(0);"] {
        let source = format!("import std::collections::Map; fn test(m:Map<i64,i64>){{{body}}}");
        let diagnostics = check_imports(&source);
        assert!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E0301),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn parameter_capabilities_preserve_reader_callbacks() {
    for source in [
        "fn read(f:fn()->i64)->i64{f()} fn scalar()->i64{1} fn test()->i64{read(scalar)}",
        "fn read(f:fn()->i64)->i64{f()} fn test(a:Array<i64>)->i64{read(||a[0])}",
        "fn read(f:fn()->i64)->i64{f()} fn test()->i64{let n=1;read(||n)}",
        "fn read(f:fn()->i64)->i64{f()} fn test(a:Array<i64>)->i64{let inner=||a[0];read(||inner())}",
        "fn read(f:fn()->Array<i64>)->Array<i64>{f()} fn test(){let n=1;let a=read(||[n]);a[0]=2;}",
        "fn read(f:fn()->i64)->i64{f()} fn test(){let a=[1];let mut f:fn()->i64=||a[0];let answer=read(||f());f=||{a.push(2);1};println(answer);}",
    ] {
        let diagnostics = errors(source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
}

#[test]
fn parameter_capabilities_reject_callback_capture_writes() {
    for body in [
        "invoke(||{m.insert(0,1);});",
        "let alias=m;invoke(||{alias.insert(0,1);});",
        "let inner=||{m.insert(0,1);};invoke(||{inner();});",
    ] {
        let source = format!(
            "import std::collections::Map; fn invoke(f:fn()->void){{f();}} fn test(){{let m=Map<i64,i64>::new();{body}}}"
        );
        let diagnostics = check_imports(&source);
        assert!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E0301),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn parameter_capabilities_public_callback_contracts() {
    {
        let source =
            "fn ignore(f:fn()->void){} fn test(){let a=[1];ignore(||{a.push(2);});a.push(3);}";
        let diagnostics = errors(source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
}

#[test]
fn parameter_capabilities_mutable_receiver_preserves_nested_origins() {
    for source in [
        "fn test(a:Array<Array<i64>>){let b=a.concat(a);b.push([2]);}",
        "class Holder { pub a:Array<i64>; pub fn replace(&mut self){self.a=[2];} } fn test(a:Array<i64>){let h=new Holder(a);h.replace();}",
    ] {
        assert!(errors(source).is_empty(), "{source}: {:?}", errors(source));
    }
    let source = "class Holder {pub a:Array<i64>;pub fn write(&mut self){self.a.push(2);}} fn test(a:Array<i64>){let h=new Holder(a);h.write();}";
    assert!(
        errors(source).iter().any(|d| d.code == ErrorCode::E0301),
        "{:?}",
        errors(source)
    );
}

#[test]
fn parameter_capabilities_ordered_callback_cells() {
    for body in [
        "let mut f:fn()->i64=||a[0];let reader=||f();let answer=read(reader);f=||{a.push(2);1};println(answer);",
        "let mut f:fn()->i64=||{a.push(2);1};f=||a[0];let answer=read(||f());println(answer);",
    ] {
        let source = format!("fn read(f:fn()->i64)->i64{{f()}} fn test(){{let a=[1];{body}}}");
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
    for body in [
        "let mut f:fn()->i64=||a[0];f=||{a.push(2);1};read(||f());",
        "let mut f:fn()->i64=||a[0];let reader=||f();f=||{a.push(2);1};read(reader);",
        "let mut f:fn()->i64=||a[0];if flag {f=||{a.push(2);1};}read(||f());",
        "let mut f:fn()->i64=||a[0];while flag {read(||f());f=||{a.push(2);1};}",
    ] {
        let source =
            format!("fn read(f:fn()->i64)->i64{{f()}} fn test(flag:bool){{let a=[1];{body}}}");
        let diagnostics = errors(&source);
        assert!(
            diagnostics
                .iter()
                .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn parameter_capabilities_mutable_callback_arguments() {
    let source = "fn invoke(f:&mut fn()->void){f();} fn test(){let a=[1];let mut f:fn()->void=||{a.push(2);};invoke(&mut f);}";
    let diagnostics = errors(source);
    assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    let source = "fn invoke(f:&mut fn()->void){f();} fn test(a:Array<i64>){let mut f:fn()->void=||{a.push(2);};invoke(&mut f);}";
    let diagnostics = errors(source);
    assert!(
        diagnostics.iter().any(|d| d.code == ErrorCode::E0301),
        "{source}: {diagnostics:?}"
    );
}

#[test]
fn parameter_capabilities_collection_and_receiver_matrix() {
    for source in [
        "import std::set::HashSet; fn test(s:HashSet<i64>){s.insert(1);}",
        "import std::set::HashSet; fn test(s:HashSet<i64>){s.remove(1);}",
        "import std::set::HashSet; fn test(s:HashSet<i64>){s.clear();}",
        "class P {pub n:i64;pub fn change(self){self.n=2;}}",
        "class P {pub n:i64;pub fn change(&mut self){self.n=2;}} fn test(p:P){p.change();}",
        "class P {pub n:i64;pub fn change(&mut self){self.n=2;}} fn test(p:Array<P>){p[0].change();}",
        "interface W {fn change(&mut self);} class P implements W {pub n:i64;pub fn change(&mut self){self.n=2;}} fn test(p:W){p.change();}",
        "interface W {fn change(&mut self);} fn test<T:W>(p:T){p.change();}",
        "enum E {Value(Array<i64>)} fn test(p:E){match p {E::Value(a)=>{a.push(2);}};}",
        "class Inner {pub a:Array<i64>;} class Outer {pub inner:Inner;} fn test(p:Outer){p.inner.a.push(2);}",
        "class P {pub a:Array<i64>;} fn test(p:P){let q=new P(p.a);q.a.push(2);}",
        "class P {pub n:i64;} fn test(p:Array<P>){let q=p.slice(0,p.len());q[0].n=2;}",
    ] {
        let source = source.replace(
            "import std::set::HashSet;",
            include_str!("../../../../std/set.wi"),
        );
        let diagnostics = errors(&source);
        assert!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E0301),
            "{source}: {diagnostics:?}"
        );
    }
    for source in [
        "import std::set::HashSet; fn test(s:&mut HashSet<i64>){s.insert(1);s.remove(1);s.clear();}",
        "class P {pub n:i64;pub fn change(&mut self){self.n=2;}} fn test(p:&mut P){p.change();}",
        "interface W {fn change(&mut self);} class P implements W {pub n:i64;pub fn change(&mut self){self.n=2;}} fn test(p:&mut W){p.change();}",
        "class P {pub n:i64;pub a:Array<i64>;} fn test(p:P){let q=new P(p.n,p.a.slice(0,p.a.len()));q.n=2;q.a.push(2);}",
        "class P {pub n:i64;} fn test(p:P)->i64{let q=new P(p.n);q.n=2;p.n}",
    ] {
        let source = source.replace(
            "import std::set::HashSet;",
            include_str!("../../../../std/set.wi"),
        );
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
}

#[test]
fn parameter_capabilities_creator_fanout_shares_replay() {
    let mut previous = None;
    for n in [16, 32, 64] {
        let mut source = String::new();
        for i in 0..n {
            source.push_str(&format!("fn read{i}(f:fn()->i64)->i64{{f()}}"));
        }
        source.push_str("fn test(){let a=[1];let mut f:fn()->i64=||a[0];");
        for i in 0..n {
            source.push_str(&format!("println(read{i}(||f()));"));
        }
        source.push_str("f=||{a.push(2);1};}");
        replay::ENV_CREATOR_REPLAYS.set(0);
        replay::ENV_SNAPSHOT_VISITS.set(0);
        replay::ENV_RETAINED.set(0);
        crate::semantic::array_method_effects::storage::WORK.set(Default::default());
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let measured = (
            replay::ENV_CREATOR_REPLAYS.get(),
            replay::ENV_SNAPSHOT_VISITS.get(),
            replay::ENV_RETAINED.get(),
        );
        assert_eq!(measured.0, 1, "one abstract creator context: {measured:?}");
        if let Some((visits, state)) = previous {
            assert!(
                measured.1 <= 4 * visits && measured.2 <= 4 * state,
                "{measured:?}"
            );
        }
        previous = Some((measured.1, measured.2));
        let work = crate::semantic::array_method_effects::storage::WORK.get();
        eprintln!(
            "readonly creator fanout {n}: replays={} snapshot_visits={} retained={} storage={work:?}",
            measured.0, measured.1, measured.2
        );
    }
}

#[test]
fn parameter_capabilities_override_modes_are_invariant() {
    for (base, derived) in [("self", "&mut self"), ("&mut self", "self")] {
        let source = format!(
            "open class A{{pub open fn f({base}){{}}}} class B extends A{{pub override fn f({derived}){{}}}}"
        );
        let diagnostics = errors(&source);
        assert!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E0201),
            "{source}: {diagnostics:?}"
        );
    }
    for receiver in ["self", "&self", "&mut self"] {
        let source = format!(
            "open class A{{pub open fn f({receiver}){{}}}} class B extends A{{pub override fn f({receiver}){{}}}}"
        );
        assert!(
            errors(&source).is_empty(),
            "{source}: {:?}",
            errors(&source)
        );
    }
    for mode in ["&", "&mut "] {
        let source = format!(
            "open class A{{pub open fn f(self,x:i64){{}}}} class B extends A{{pub override fn f(self,x:{mode}i64){{}}}}"
        );
        assert!(errors(&source).iter().any(|d| d.code == ErrorCode::E0201));
    }
}

#[test]
fn parameter_capabilities_complete_order_controls() {
    for source in [
        "class W{pub row:Array<i64>;}fn replace(w:&mut W){w.row=[2];}fn test(a:Array<i64>){let mut w=new W(a);replace(&mut w);w.row[0]=3;}",
        "fn map<T,U>(a:Array<T>,f:&mut fn(T)->U)->Array<U>{let b:Array<U>=[];for x in a{b.push(f(x));}b}fn test<T>(a:Array<T>){let mut f:fn(T)->i64=|x:T|1;let b=map(a,&mut f);b[0]=2;}fn main(){test([1]);}",
        "fn map(a:Array<i64>,f:&mut fn(i64)->i64)->Array<i64>{let b:Array<i64>=[];for x in a{b.push(f(x));}b}fn test(a:Array<i64>){let mut f:fn(i64)->i64=|x:i64|x;let b=map(a,&mut f);b[0]=2;}",
        "fn invoke(f:&mut fn()->i64)->i64{f()}fn test(a:Array<i64>){let mut f:fn()->i64=||a[0];invoke(&mut f);}",
    ] {
        let ds = errors(source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
    for source in [
        "class W{pub row:Array<i64>;}fn write(w:&mut W){w.row[0]=2;}fn test(a:Array<i64>){let mut w=new W(a);write(&mut w);}",
        "class W{pub row:Array<i64>;}fn ignore(w:&mut W){}fn test(w:W){ignore(&mut w);}",
        "fn invoke(f:&mut fn()->i64)->i64{f()}fn test(a:Array<i64>){let mut f:fn()->i64=||{a[0]=2;1};invoke(&mut f);}",
        "fn replace(x:&mut Array<i64>,a:Array<i64>){x=a;}fn forward(x:&mut Array<i64>,a:Array<i64>){replace(&mut x,a);}fn test(a:Array<i64>){let mut x=[0];forward(&mut x,a);x[0]=2;}",
        "class Global{pub static mut row:Array<i64>=[];}fn invoke(f:&mut fn()){f();}fn test(a:&Array<i64>){let mut f:fn()=||{Global::row=a;};invoke(&mut f);}",
        "pub fn invoke(f:fn(Array<i64>),a:Array<i64>){f(a);}fn main(){invoke(|x:Array<i64>|{x[0]=1;},[0]);}",
        "class Holder{pub f:fn()->i64;}fn invoke(f:&mut fn()->i64)->i64{f()}fn test(h:Holder){invoke(&mut h.f);}",
        "fn ret(f:fn())->fn(){f}fn invoke(f:&mut fn()){f();}fn test(a:Array<i64>){let mut f=ret(||{a[0]=2;});invoke(&mut f);}",
        "class Global{pub static mut f:fn()=||{};}fn retain(f:fn()){Global::f=f;}fn test(a:&Array<i64>){retain(||{println(a[0]);});}",
    ] {
        let ds = errors(source);
        assert!(
            ds.iter()
                .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
            "{source}: {ds:?}"
        );
    }
}

#[test]
fn parameter_capabilities_creator_depth_preserves_readers() {
    for depth in [8, 16, 32] {
        let mut source = String::from(
            "fn read(f:fn()->i64)->i64{f()}fn test(a:Array<i64>){let f0:fn()->i64=||a[0];",
        );
        for level in 1..=depth {
            source.push_str(&format!("let f{level}:fn()->i64=||f{}();", level - 1));
        }
        source.push_str(&format!("println(read(||f{depth}()));}}"));
        replay::ENV_CREATOR_REPLAYS.set(0);
        replay::ENV_SNAPSHOT_VISITS.set(0);
        replay::ENV_RETAINED.set(0);
        let diagnostics = errors(&source);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let replays = replay::ENV_CREATOR_REPLAYS.get();
        let visits = replay::ENV_SNAPSHOT_VISITS.get();
        let retained = replay::ENV_RETAINED.get();
        assert_eq!(replays, 1);
        assert!(visits <= 8 * (depth + 1), "depth={depth} visits={visits}");
        assert!(
            retained <= 128 * (depth + 1),
            "depth={depth} retained={retained}"
        );
        eprintln!(
            "readonly creator depth {depth}: replays={replays} snapshot_visits={visits} retained={retained}"
        );
    }
}

#[test]
fn parameter_capabilities_reference_forwarding_preserves_results() {
    for input in ["a", "a.slice(0,a.len())"] {
        for call in [
            "touch(&mut w)",
            "forward(&mut w)",
            "W::pass(&mut w)",
            "w.touch()",
        ] {
            let source = format!(
                "class W{{pub n:i64;pub row:Array<i64>;pub static fn pass(w:&mut W)->Array<i64>{{touch(&mut w)}}pub fn touch(&mut self)->Array<i64>{{self.n=1;self.row}}}}fn touch(w:&mut W)->Array<i64>{{w.n=1;w.row}}fn forward(w:&mut W)->Array<i64>{{touch(&mut w)}}fn test(a:Array<i64>){{let mut w=new W(0,{input});let row={call};row[0]=2;}}"
            );
            let ds = errors(&source);
            assert_eq!(ds.is_empty(), input != "a", "{source}: {ds:?}");
            assert!(ds.iter().all(|d| d.code == ErrorCode::E0301), "{ds:?}");
        }
    }
    for call in ["replace(&mut w,other)", "forward(&mut w,other)"] {
        let source = format!(
            "class W{{pub row:Array<i64>;}}fn replace(w:&mut W,other:W){{w=other;}}fn forward(w:&mut W,other:W){{replace(&mut w,other);}}fn test(a:Array<i64>){{let mut w=new W([1]);let other=new W(a);{call};w.row[0]=2;}}"
        );
        assert!(
            errors(&source)
                .iter()
                .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
            "{source}"
        );
    }
}

#[test]
fn parameter_capabilities_synchronized_handles_follow_write_modes() {
    for (ty, operation) in [
        ("AtomicI64", "x.store(1);"),
        ("AtomicI64", "x.add(1);"),
        ("AtomicI64", "x.sub(1);"),
        ("AtomicI64", "x.swap(1);"),
        ("AtomicI64", "x.compare_exchange(0,1);"),
        ("AtomicBool", "x.store(true);"),
        ("Mutex<i64>", "lock x as mut v{v=1;}"),
        ("RwLock<i64>", "lock write x as mut v{v=1;}"),
    ] {
        for mode in ["", "&mut "] {
            let source = format!("fn test(x:{mode}{ty}){{{operation}}}");
            let ds = errors(&source);
            assert!(ds.is_empty(), "{source}: {ds:?}");
            assert!(
                ds.iter().all(|d| d.code == ErrorCode::E0301),
                "{source}: {ds:?}"
            );
        }
        for binding in ["let x=h.value;", "let first=h.value;let x=first;"] {
            let source = format!("class H{{pub value:{ty};}}fn test(h:H){{{binding}{operation}}}");
            assert!(errors(&source).is_empty(), "{source}");
        }
    }
    for source in [
        "fn test(x:AtomicI64)->i64{x.load()}",
        "fn test(x:Mutex<i64>){lock x as v{println(v);}}",
        "fn test(x:RwLock<i64>){lock read x as v{println(v);}}",
        "fn test(){let x=AtomicI64::new(0);x.add(1);}",
        "fn test(){let x=Mutex::new(0);lock x as mut v{v=1;}}",
        "class W{pub n:i64;pub fn add(&mut self){self.n+=1;}}fn test(x:&mut Mutex<W>){lock x as mut v{v.add();}}",
    ] {
        let ds = errors(source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
    for source in [
        "class W{pub n:i64;pub fn add(&mut self){self.n+=1;}}fn test(x:Mutex<W>){lock x as mut v{v.add();}}",
        "fn test(x:AtomicI64){let f=||{x.add(1);};f();}",
    ] {
        assert!(errors(source).is_empty(), "{source}");
    }
}

#[test]
fn parameter_capabilities_local_sites_remain_per_invocation() {
    let mut failures = Vec::new();
    for assignment in ["z.row=s.row;", "if true {z.row=s.row;}else{z.row=s.row;}"] {
        for output in ["t.row=z.row;", "set(&mut t,&mut z);"] {
            for calls in [1, 2] {
                let second = if calls == 2 {
                    "outer(&mut y,&mut p);"
                } else {
                    ""
                };
                for wrapped in [false, true] {
                    let body = format!("outer(&mut x,&mut q);{second}");
                    let run = if wrapped {
                        "both(&mut x,&mut q,&mut y,&mut p);"
                    } else {
                        &body
                    };
                    let source = format!(
                        "class V{{pub row:Array<i64>;}}fn set(t:&mut V,s:&mut V){{t.row=s.row;}}fn inner(t:&mut V,s:&mut V){{let mut z=new V([0]);{assignment}{output}println(1);}}fn outer(t:&mut V,s:&mut V){{inner(&mut t,&mut s);println(2);}}fn both(x:&mut V,q:&mut V,y:&mut V,p:&mut V){{{body}}}fn test(a:Array<i64>){{let mut x=new V([0]);let mut y=new V([1]);let mut p=new V(a);let mut q=new V([2]);{run}x.row[0]=42;}}"
                    );
                    let ds = errors(&source);
                    if !ds.is_empty() {
                        failures.push(format!("{source}: {ds:?}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn parameter_capabilities_local_slot_escape_and_unwind() {
    for row in ["a", "[a[0]]"] {
        for body in [
            "Global::saved=z;z.row=s.row;",
            "z.row=s.row;Global::saved=z;",
        ] {
            let source = format!(
                "class V{{pub row:Array<i64>;}}class Global{{pub static mut saved:V=new V([0]);}}fn expose(s:&mut V){{let z=new V([0]);{body}}}fn test(a:&Array<i64>){{let mut s=new V({row});expose(&mut s);}}"
            );
            let ds = errors(&source);
            assert_eq!(ds.is_empty(), row != "a", "{source}: {ds:?}");
            assert!(
                ds.iter()
                    .all(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
                "{ds:?}"
            );
        }
        for after in [false, true] {
            let update = if after {
                "let n=[0][9];t.row=[0];"
            } else {
                "t.row=[0];let n=[0][9];"
            };
            let source = format!(
                "class V{{pub row:Array<i64>;}}fn set(t:&mut V,s:&mut V){{t.row=s.row;}}fn inner(t:&mut V,s:&mut V){{let mut z=new V([0]);if true{{z.row=s.row;}}else{{z.row=s.row;}}set(&mut t,&mut z);{update}}}fn test(a:&Array<i64>){{let mut t=new V([0]);let mut s=new V({row});defer match recover(){{Some(info)=>{{t.row[0]=42;}},None=>{{}}}}inner(&mut t,&mut s);}}"
            );
            let ds = errors(&source);
            assert_eq!(ds.is_empty(), !(after && row == "a"), "{source}: {ds:?}");
            assert!(ds.iter().all(|d| d.code == ErrorCode::E0301), "{ds:?}");
        }
    }
}

#[test]
fn parameter_capabilities_builtin_reordering_preserves_shared_elements() {
    for operation in ["values.swap(0,1);", "values.sort_by(&mut compare);"] {
        for (tail, bad) in [("println(values[0].n);", false), ("values[0].n=42;", true)] {
            let source = format!(
                "class Item{{pub n:i64;}}fn test(a:Array<Item>){{let values=[a[0],a[1]];let mut compare:fn(Item,Item)->bool=|x:Item,y:Item|x.n<y.n;{operation}{tail}}}"
            );
            check_capabilities(&source, bad.then_some(ErrorCode::E0301));
        }
    }
    check_capabilities(
        "class Item{pub n:i64;}fn test(a:Array<Item>){let values=[a[0],a[1]];let mut compare:fn(Item,Item)->bool=|x:Item,y:Item|{a[0].n=42;x.n<y.n};values.sort_by(&mut compare);}",
        Some(ErrorCode::E0301),
    );
    check_capabilities(
        "class Item{pub n:i64;}class User{pub item:Item;pub fn sort(&mut self){self.item.n=42;}}fn test(a:Array<Item>){let value=new User(a[0]);value.sort();}",
        Some(ErrorCode::E0301),
    );
}

#[test]
fn interface_return_provenance_keeps_readonly_reachability() {
    for parents in ["Left,Right", "Right,Left"] {
        for (result, mutation) in [("[7]", false), ("self.row", true)] {
            let declaration = format!(
                "interface Left{{fn read(self)->Array<i64>;}}interface Right{{fn size(self)->i64;}}interface Both extends {parents}{{}}class C implements Both{{pub row:Array<i64>;pub fn read(self)->Array<i64>{{{result}}}pub fn size(self)->i64{{self.row.len()}}}}"
            );
            check_interface_capabilities(
                &format!("{declaration}fn test(c:Both){{println(c.read().len());}}"),
                None,
            );
            check_interface_capabilities(
                &format!("{declaration}fn test(c:Both){{let value=c.read();value[0]=9;}}"),
                mutation.then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn interface_mixed_returns_preserve_nested_borrowed_storage() {
    for borrowed in [false, true] {
        let value = if borrowed { "self.row" } else { "[8]" };
        let declarations = format!(
            "interface R{{fn read(self)->Array<Array<i64>>;}}class Fresh implements R{{pub fn read(self)->Array<Array<i64>>{{[[7]]}}}}class Other implements R{{pub row:Array<i64>;pub fn read(self)->Array<Array<i64>>{{[{value}]}}}}"
        );
        for body in [
            "println(r.read().len());",
            "let v=r.read();println(v[0].len());",
        ] {
            check_capabilities(&format!("{declarations}fn test(r:R){{{body}}}"), None);
        }
        check_capabilities(
            &format!("{declarations}fn test(r:R){{let v=r.read();v[0][0]=9;}}"),
            borrowed.then_some(ErrorCode::E0301),
        );
    }
}

fn check_interface_capabilities(source: &str, expected: Option<ErrorCode>) {
    let errors = interface_errors(source);
    assert_eq!(
        errors.iter().map(|e| e.code).collect::<Vec<_>>(),
        expected.into_iter().collect::<Vec<_>>(),
        "{source}: {errors:?}"
    );
}

#[test]
fn parameter_capabilities_demand_preserves_fresh_outer_and_borrowed_children() {
    let helpers = "class V{pub row:Array<i64>;}fn replace(v:&mut V){v.row=[1];}fn touch(v:&mut V){v.row[0]=1;}";
    for (body, code) in [
        ("let mut x=new V(v.row);replace(&mut x);", None),
        (
            "let mut x=new V(v.row);touch(&mut x);",
            Some(ErrorCode::E0301),
        ),
        ("let mut x=new V(v.row);x.row=[1];", None),
        ("let mut x=new V(v.row);x.row[0]=1;", Some(ErrorCode::E0301)),
        (
            "let x=v;let mut y=new V(x.row);touch(&mut y);",
            Some(ErrorCode::E0301),
        ),
    ] {
        check_capabilities(&format!("{helpers}fn test(v:V){{{body}}}"), code);
    }
    check_capabilities("fn invalid(a:Array<i64>){a[0]=1;}", Some(ErrorCode::E0301));
}

#[test]
fn parameter_capabilities_default_interface_receiver_modes() {
    for (mode, expected) in [("&mut self", None), ("self", Some(ErrorCode::E0301))] {
        check_interface_capabilities(
            &format!(
                "interface I{{fn write(&mut self);fn relay({mode}){{self.write();}}}}class C implements I{{pub n:i64;pub fn write(&mut self){{self.n=1;}}}}"
            ),
            expected,
        );
    }
}

#[test]
fn parameter_capabilities_fallback_keeps_all_alias_sources() {
    for expression in [
        "Option<Array<i64>>::Some(a).unwrap_or([1])",
        "Option<Array<i64>>::Some([1]).unwrap_or(a)",
        "Result<Array<i64>,String>::Ok(a).unwrap_or([1])",
        "Result<Array<i64>,String>::Ok([1]).unwrap_or(a)",
    ] {
        let source = format!("fn test(a:Array<i64>){{let chosen={expression};chosen[0]=42;}}");
        check_capabilities(&source, Some(ErrorCode::E0301));
        check_capabilities(&source.replace("a:Array<i64>", "a:&mut Array<i64>"), None);
    }
}

#[test]
fn call_storage_edited_factory_projection_regression() {
    use crate::semantic::array_method_effects::returns::{PROJECTED_STORES, WRITER_VISITS};
    for depth in [3, 5, 9, 16] {
        let mut source = String::from(
            "class V{pub row:Array<i64>;pub alt:Array<i64>;}fn touch(x:V){println(x.row[0]);}fn set(t:&mut V,s:&mut V){t.row=s.row;t.alt[0]=1;}fn h0(s:&mut V,q:&mut V)->V{let mut z=new V([0],[0]);set(&mut z,&mut s);return z;}",
        );
        for i in 1..=depth {
            let j = i - 1;
            source.push_str(&format!("fn h{i}(s:&mut V,q:&mut V)->V{{touch(s);if s.row[0]==1{{let v1=h{j}(&mut s,&mut q);v1.alt=[2];return v1;}}let v2=h{j}(&mut q,&mut s);v2.alt=[2];return v2;}}"));
        }
        source.push_str(&format!("fn test(a:Array<i64>){{let observe=||a.len();observe();let mut x=new V([7],[9]);let mut y=new V([8],[0]);h{depth}(&mut x,&mut y).row[0]=42;}}"));
        WRITER_VISITS.set(0);
        PROJECTED_STORES.set(0);
        check_capabilities(&source, None);
        let visits = WRITER_VISITS.get();
        let stores = PROJECTED_STORES.get();
        println!("edited factory {depth}: visits={visits} stores={stores}");
        assert!(visits <= 10 * depth && stores <= 12 * depth);
    }
}

#[test]
fn parameter_capabilities_serial_factories_keep_selected_children() {
    for defs in [
        "class V{pub row:Array<i64>;pub alt:Array<i64>;}fn make(row:Array<i64>,alt:Array<i64>)->V{new V(row,alt)}",
        "class V{pub row:Array<i64>;pub alt:Array<i64>;}fn install(t:&mut V,s:&mut V){t.alt=s.alt;}fn inner(s:&mut V)->V{let mut t=new V(s.row,[0]);install(&mut t,&mut s);return t;}fn make(row:Array<i64>,alt:Array<i64>)->V{let mut s=new V(row,alt);inner(&mut s)}",
    ] {
        for (first, second) in [("a", "[2]"), ("[1]", "a")] {
            for chosen in ["first", "second"] {
                let borrowed = if chosen == "first" {
                    first == "a"
                } else {
                    second == "a"
                };
                for (operation, mutates_child) in [("alt[0]=5", true), ("alt=[5]", false)] {
                    let src = format!(
                        "{defs}fn test(a:Array<i64>){{let first=make([0],{first});let second=make([0],{second});{chosen}.{operation};println(first.row[0]+second.row[0]);}}"
                    );
                    check_capabilities(
                        &src,
                        (borrowed && mutates_child).then_some(ErrorCode::E0301),
                    );
                }
            }
        }
    }
}

#[test]
fn parameter_capabilities_factory_join_keeps_each_returned_child_origin() {
    let defs = "class V{pub row:Array<i64>;}fn pair(a:Array<i64>)->Array<V>{[new V(a),new V([2])]}";
    for selection in [
        "items[0]",
        "items[1]",
        "flag?items[0]:items[1]",
        "flag?items[1]:items[0]",
    ] {
        for write in ["chosen.row=[8];", "chosen.row[0]=8;"] {
            // A dynamic collection selection conservatively includes both
            // elements. Replacing the fresh holder field remains permitted.
            let source = format!(
                "{defs}fn test(a:Array<i64>,flag:bool){{let items=pair(a);let chosen={selection};{write}}}"
            );
            check_capabilities(
                &source,
                (write == "chosen.row[0]=8;").then_some(ErrorCode::E0301),
            );
        }
    }
}

#[test]
fn parameter_capabilities_reader_lambda_preserves_returned_origins() {
    for value in [
        "(|x:Array<i64>|x)(a)",
        "Option::Some(a).map(|x|x).unwrap()",
        "Option::Some(a).map(|x|[x][0]).unwrap()",
        "Option::Some(a).map(|x|(||[x][0])()).unwrap()",
        "Option::Some(a).map(|x|Option::Some(x).unwrap()).unwrap()",
        "(|| (|x:Array<i64>|x))()(a)",
    ] {
        let source = format!("fn test(a:Array<i64>){{let result={value};result[0]=9;}}");
        check_capabilities(&source, Some(ErrorCode::E0301));
        check_capabilities(&source.replace("a:Array<i64>", "a:&mut Array<i64>"), None);
    }
    for body in [
        "x[0]=9;x",
        "x.push(9);x",
        "let y=x;y[0]=9;y",
        "(||{x[0]=9;})();x",
    ] {
        let source = format!("fn test(){{let f=|x:Array<i64>|{{{body}}};f([0]);}}");
        check_capabilities(&source, Some(ErrorCode::E0301));
    }
}

#[test]
fn parameter_capabilities_unused_nested_writer_matches_unpruned_check() {
    let source = "fn test(){let f=|x:Array<i64>|{let bad=||{x[0]=9;};x};f([0]);}";
    super::WITHOUT_LAMBDA_DEMAND.set(true);
    let unpruned = errors(source);
    super::WITHOUT_LAMBDA_DEMAND.set(false);
    let optimized = errors(source);
    assert_eq!(format!("{optimized:?}"), format!("{unpruned:?}"));
    println!("unused nested writer baseline: {unpruned:?}");
}

#[test]
fn parameter_capabilities_closed_lexical_inputs_keep_unknown_and_write_controls() {
    for declaration in ["fn test(a:Array<i64>){", "fn test(a:&mut Array<i64>){"] {
        let source = format!(
            "{declaration}let f=(|g:fn(Array<i64>)->Array<i64>| (|x:Array<i64>|g(x)))(|x:Array<i64>|x);f(a)[0]=9;}}"
        );
        check_capabilities(
            &source,
            (!declaration.contains("&mut")).then_some(ErrorCode::E0301),
        );
    }
    for suffix in [
        "let second=adapt(other);second(a);",
        "let escaped=[adapt];let second=escaped[0](other);second(a);",
    ] {
        let source = format!(
            "fn test(other:fn(Array<i64>)->Array<i64>,a:Array<i64>){{let adapt=|g:fn(Array<i64>)->Array<i64>| (|x:Array<i64>|g(x));let first=adapt(|x:Array<i64>|x);first(a);{suffix}}}"
        );
        super::WITHOUT_LAMBDA_DEMAND.set(true);
        let baseline = errors(&source);
        super::WITHOUT_LAMBDA_DEMAND.set(false);
        let actual = errors(&source);
        assert!(!baseline.is_empty());
        assert_eq!(format!("{actual:?}"), format!("{baseline:?}"));
    }
}

#[test]
fn parameter_capabilities_named_callable_capture_preserves_returned_origins() {
    let source = "class V{pub row:Array<i64>;}fn ident(v:V)->V{v}fn test(a:Array<i64>){let x=new V(a);let cb=(|f:fn(V)->V| (|x:V|f(x)))(ident);let y=Option::Some(x).map(cb).unwrap();y.row[0]=1;}";
    check_capabilities(source, Some(ErrorCode::E0301));
    check_capabilities(&source.replace("a:Array<i64>", "a:&mut Array<i64>"), None);
}

#[test]
fn parameter_capabilities_channel_state_supports_shared_operations() {
    for op in [
        "c.close();",
        "c.send(1);",
        "let value=c.recv();",
        "let value=c.recv_opt();",
        "select { let value=c.recv()=>{} }",
        "select { c.send(1)=>{} }",
    ] {
        for (param, setup) in [
            ("c:Channel<i64>", ""),
            ("input:Channel<i64>", "let c=input;"),
            ("input:Array<Channel<i64>>", "let c=input[0];"),
        ] {
            for closure in [false, true] {
                let body = if closure {
                    format!("let run=||{{{op}}};run();")
                } else {
                    op.to_owned()
                };
                let src = format!("fn f({param}){{{setup}{body}}}");
                let ds = errors(&src);
                assert!(ds.is_empty(), "{src}: {ds:?}");
                let writable = src.replacen(':', ":&mut ", 1);
                let ds = errors(&writable);
                assert!(ds.is_empty(), "{writable}: {ds:?}");
            }
        }
    }
}

#[test]
fn parameter_capabilities_channel_received_payload_is_owned() {
    for body in [
        "let value=c.recv();value[0]=2;",
        "match c.recv_opt(){Some(value)=>{value[0]=2;}None=>{}}",
        "select{let value=c.recv()=>{value[0]=2;}}",
    ] {
        let src = format!("fn f(c:&mut Channel<Array<i64>>){{{body}}}");
        let ds = errors(&src);
        assert!(ds.is_empty(), "{src}: {ds:?}");
    }
}

#[test]
fn parameter_capabilities_default_interface_readers_keep_opaque_self() {
    for parent in ["", " extends Sync"] {
        for result in ["String", "Array<i64>"] {
            let value = if result == "String" {
                "\"read\""
            } else {
                "self.row"
            };
            let fields = if result == "String" {
                ""
            } else {
                "pub row:Array<i64>;"
            };
            let source = format!(
                "interface Reader{parent}{{fn read(self)->{result};fn relay(self)->{result}{{self.read()}}}}class C implements Reader{{{fields}pub fn read(self)->{result}{{{value}}}}}fn observe(r:Reader){{r.relay();}}"
            );
            if result == "Array<i64>" && !parent.is_empty() {
                check_interface_capabilities(&source, Some(ErrorCode::E2402));
                continue;
            }
            check_interface_capabilities(&source, None);
            if result == "Array<i64>" {
                check_interface_capabilities(
                    &source.replace("r.relay();", "r.relay()[0]=1;"),
                    Some(ErrorCode::E0301),
                );
            }
        }
    }
}

#[test]
fn parameter_capabilities_callable_collection_readers() {
    for (setup, selection) in [
        (
            "let fs:Array<fn(i64)->i64>=[inc,slow];",
            "println(apply(fs[0],2));",
        ),
        (
            "let fs:Array<fn(i64)->i64>=[inc,slow];",
            "for f in fs { println(apply(f,2)); }",
        ),
        (
            "let fs:Array<fn(i64)->i64>=[inc,inc,slow];",
            "for f in fs { println(apply(f,-1)); }",
        ),
        (
            "let carrier=new Carrier(inc);",
            "println(apply(carrier.callback,2));",
        ),
        (
            "let carrier=Choice::Hold(inc);",
            "match carrier { Choice::Hold(f)=>{println(apply(f,2));} }",
        ),
    ] {
        let source = format!(
            "class Carrier{{pub callback:fn(i64)->i64;}} enum Choice{{Hold(fn(i64)->i64)}} fn inc(x:i64)->i64{{x+1}} fn slow(x:i64)->i64{{if x<0{{yield();}} x+1}} fn apply(f:fn(i64)->i64,x:i64)->i64{{f(x)}} fn main(){{{setup}{selection}}}"
        );
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
    for selection in ["let f=fs[0];f();", "for f in fs { f(); }"] {
        let source = format!(
            "fn rejected(xs:Array<i64>){{let fs:Array<fn()>=[||{{xs[0]=1;}}];{selection}}}"
        );
        let ds = errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E0301),
            "{source}: {ds:?}"
        );
    }
}

#[test]
fn parameter_capabilities_scalar_captured_reader() {
    for operation in [
        "yield();",
        "sleep(0);",
        "pow(2.0,3.0);",
        "gc_collect();",
        "gc_minor_collect();",
        "gc_allocated_bytes();",
    ] {
        let source = format!(
            "fn apply(f:fn(i64)->i64,x:i64)->i64{{f(x)}} fn main(){{let k=7;let f=|x:i64|->i64{{if x<0{{{operation}}}return x+k;}};println(apply(f,1));println(apply(f,-1));}}"
        );
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
        let method = format!(
            "interface Op extends Sync{{fn run(self)->i64;}} class Impl implements Op{{pub fn run(self)->i64{{{operation} 1}}}} fn read(o:Op)->i64{{o.run()}} fn main(){{println(read(new Impl()));}}"
        );
        let ds = errors(&method);
        assert!(ds.is_empty(), "{method}: {ds:?}");
    }
    for operation in ["yield(&mut xs);", "sleep(&mut xs);", "pow(&mut xs);"] {
        let source = format!(
            "fn yield(xs:&mut Array<i64>){{xs[0]=1;}} fn sleep(xs:&mut Array<i64>){{xs[0]=1;}} fn pow(xs:&mut Array<i64>){{xs[0]=1;}} fn change(xs:&mut Array<i64>)->i64{{xs[0]=1;0}} fn rejected(xs:Array<i64>){{let f=||{{{operation}}};f();}}"
        );
        assert!(
            errors(&source).iter().any(|d| d.code == ErrorCode::E0301),
            "{source}"
        );
    }
    for (ty, value, operation) in [
        ("i64", "0", "sleep(change(&mut xs));"),
        ("f64", "2.0", "pow(change(&mut xs),2.0);"),
    ] {
        let source = format!(
            "fn change(xs:&mut Array<i64>)->{ty}{{xs[0]=1;{value}}} fn rejected(xs:Array<i64>){{let f=||{{{operation}}};f();}}"
        );
        assert!(
            errors(&source).iter().any(|d| d.code == ErrorCode::E0301),
            "{source}"
        );
    }
}

#[test]
fn parameter_capabilities_captured_scalar_cells() {
    for selection in ["f", "alias", "flag ? f : alias"] {
        let source = format!(
            "fn apply(f:fn()->i64)->i64{{f()}} fn test(flag:bool){{let mut k=0;let f=||->i64{{k=k+1;k}};let alias=f;println(apply({selection}));}}"
        );
        let ds = errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E0301
                || (selection.contains('?') && d.code == ErrorCode::E2408)),
            "{source}: {ds:?}"
        );
    }
    for source in [
        "fn apply(f:&mut fn()->i64)->i64{f()} fn test(){let mut k=0;let mut f:fn()->i64=||->i64{k=k+1;k};println(apply(&mut f));}",
        "fn apply(f:fn()->i64)->i64{f()} fn test(){println(apply(||->i64{let mut k=0;k=k+1;k}));}",
        "fn apply(f:fn()->i64)->i64{f()} fn test(){let mut k=0;println(apply(||->i64{let mut k=1;k=k+1;k}));println(k);}",
        "fn apply(f:fn()->i64)->i64{f()} fn test(xs:Array<i64>){println(apply(||->i64{let mut local=xs;local=[3];local[0]}));}",
    ] {
        let ds = errors(source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}

#[test]
fn parameter_capabilities_private_cells_preserve_child_origins() {
    let source = "fn apply(f:fn()->i64)->i64{f()} fn test(xs:Array<i64>){println(apply(||->i64{let mut local=xs;local[0]=3;local[0]}));}";
    let ds = errors(source);
    assert!(ds.iter().any(|d| d.code == ErrorCode::E0301), "{ds:?}");
}

#[test]
fn parameter_capabilities_atomic_readers_preserve_sync_effects() {
    for (ty, ret) in [("AtomicI64", "i64"), ("AtomicBool", "bool")] {
        let source =
            format!("fn read(a:{ty})->{ret}{{a.load()}} fn relay(a:{ty})->{ret}{{read(a)}}");
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}

#[test]
fn parameter_capabilities_task_control_mutations() {
    for (ty, operation) in [
        ("CancellationToken", "cancel()"),
        ("CancellationToken", "child()"),
        ("TaskScope", "cancel()"),
        ("TaskScope", "child()"),
        ("TaskScope", "finish()"),
        ("TaskScope", "next_index()"),
        ("TaskScope", "add(spawn value())"),
        ("TaskScope", "track(spawn value())"),
        ("CancellationToken", "attach(spawn value())"),
        ("Task<i64>", "cancel()"),
    ] {
        for (parameter, receiver) in [
            (ty.to_owned(), "input"),
            (format!("Array<{ty}>"), "input[0]"),
        ] {
            for body in [
                format!("{receiver}.{operation};"),
                format!("let alias={receiver};alias.{operation};"),
                format!("let f=||{{{receiver}.{operation};}};f();"),
            ] {
                let readonly = format!("fn value()->i64{{1}} fn test(input:{parameter}){{{body}}}");
                let ds = errors(&readonly);
                assert!(
                    ds.iter().any(|d| d.code == ErrorCode::E0301),
                    "{readonly}: {ds:?}"
                );
                let writable =
                    format!("fn value()->i64{{1}} fn test(input:&mut {parameter}){{{body}}}");
                let ds = errors(&writable);
                assert!(ds.is_empty(), "{writable}: {ds:?}");
            }
        }
    }
}

#[test]
fn parameter_capabilities_task_control_projections_and_readers() {
    for ty in ["CancellationToken", "TaskScope", "Task<i64>"] {
        for receiver in ["input.value", "input.get()", "identity(input.value)"] {
            let prefix = format!(
                "class Holder{{pub value:{ty};pub fn get(self)->{ty}{{self.value}}}} fn identity(value:{ty})->{ty}{{value}}"
            );
            let source = format!("{prefix} fn rejected(input:Holder){{{receiver}.cancel();}}");
            let ds = errors(&source);
            assert!(
                ds.iter().any(|d| d.code == ErrorCode::E0301),
                "{source}: {ds:?}"
            );
        }
        let source = format!(
            "class Holder{{pub value:{ty};}} fn accepted(input:&mut Holder){{input.value.cancel();}} fn observe(input:{ty})->bool{{input.is_cancelled()}}"
        );
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
    let source = "fn observe(input:Task<i64>)->i64{input.join()} fn observe_result(input:Task<i64>)->Result<i64,Cancelled>{input.join_result()}";
    let ds = errors(source);
    assert!(ds.is_empty(), "{source}: {ds:?}");
}

#[test]
fn synchronized_operation_capabilities() {
    for source in [
        "class Item {pub n:i64;} fn worker(m:Mutex<Item>){lock m as mut item {item.n=1;}} fn relay(m:Mutex<Item>){worker(m);}",
        "fn worker(m:Mutex<Array<i64>>){lock m as mut items {items[0]=1;}} fn relay(m:Mutex<Array<i64>>){worker(m);}",
        "fn worker(m:RwLock<Array<i64>>){lock write m as mut items {items[0]=1;}} fn relay(m:RwLock<Array<i64>>){worker(m);}",
        "fn worker(c: Channel<i64>, m: Mutex<i64>) { c.send(1); lock m as mut n { n = 1; } } fn forward(c: Channel<i64>, m: Mutex<i64>) { worker(c, m); }",
        "fn worker(c: Channel<i64>, m: Mutex<i64>) { c.send(1); lock m as mut n { n = 1; } } fn main() { let c: Channel<i64> = Channel::new(); let m = Mutex::new(0); let task = spawn worker(c, m); task.join(); }",
        "class Item { pub n: i64; } fn worker(m: Mutex<Item>) { lock m as mut item { item.n = 1; } }",
        "fn worker(m: Mutex<Array<i64>>) { lock m as mut items { items[0] = 1; } }",
        "fn worker(m: Mutex<i64>) { lock m as mut n { n = n + 1; } }",
        "fn worker(m: RwLock<i64>) { lock write m as mut n { n = n + 1; } }",
        "fn worker(a: AtomicI64) { a.store(1); a.add(1); a.sub(1); a.swap(2); }",
        "fn worker(a: AtomicBool) { a.store(true); a.swap(false); }",
        "fn worker(c: BlockingCell<i64>) { c.set(1); println(c.get()); }",
        "fn worker(c: BlockingRwCell<i64>) { c.write(1); println(c.read()); }",
        "fn worker(c: Channel<i64>) { c.send(1); c.close(); }",
        "fn worker(c: Channel<i64>) -> i64 { return c.recv(); }",
        "class Holder { pub m: Mutex<i64>; } fn worker(h: Holder) { lock h.m as mut n { n = 2; } }",
    ] {
        let errors = errors(source);
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }
}

#[test]
fn synchronized_operation_preserves_ordinary_write_obligations() {
    for source in [
        "class Holder { pub m: Mutex<i64>; } fn worker(h: Holder) { h.m = Mutex::new(1); }",
        "fn worker(a: Array<i64>, c: Channel<Array<i64>>) { c.send(a); }",
        "fn worker(a: Array<i64>, c: BlockingCell<Array<i64>>) { c.set(a); }",
        "class Delivery{pub values:Array<i64>;pub channel:Channel<Array<i64>>;} fn deliver(d:&mut Delivery){d.channel.send(d.values);} fn worker(a:Array<i64>,c:Channel<Array<i64>>){let mut d=new Delivery(a,c);deliver(&mut d);}",
        "class Delivery{pub values:Array<i64>;pub cell:BlockingCell<Array<i64>>;} fn deliver(d:&mut Delivery){d.cell.set(d.values);} fn worker(a:Array<i64>,c:BlockingCell<Array<i64>>){let mut d=new Delivery(a,c);deliver(&mut d);}",
        "class Item { pub n: i64; } fn worker(x: Item) { x.n = 1; }",
    ] {
        assert!(!errors(source).is_empty(), "{source}");
    }
}

#[test]
fn symbolic_callable_operation_capabilities() {
    for source in [
        "fn twice<T>(f: fn(T)->T, x:T)->T { f(f(x)) } fn main(){println(twice(|x:String|x+\"!\",\"hi\"));}",
        "fn twice<T>(f: fn(T)->T, x:T)->T { f(f(x)) } fn main(){let n=3;println(twice(|x:i64|x+n,1));}",
        "pub fn twice<T>(f: fn(T)->T, x:T)->T { f(f(x)) }",
        "fn twice<T>(f: fn(T)->T, x:T)->T { f(f(x)) } fn main(){println(twice(|x:i64|x+1,1));}",
        "pub fn apply(f: fn(i64) -> i64, x: i64) -> i64 { return f(x); }",
        "pub fn apply(f: fn(i64) -> i64, x: i64) -> i64 { let alias = f; return alias(x); }",
        "class Holder { pub f: fn(i64) -> i64; } pub fn apply(h: Holder, x: i64) -> i64 { return (h.f)(x); }",
        "pub fn apply(fs: Array<fn(i64) -> i64>, x: i64) -> i64 { return fs[0](x); }",
    ] {
        let errors = errors(source);
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }
}

#[test]
fn symbolic_callable_depth_and_fanout_work() {
    for depth in [8, 16, 32] {
        for fanout in [1, 8, 16] {
            let mut source =
                String::from("pub fn apply(f: fn(i64) -> i64, x: i64) -> i64 { let a0 = f;");
            for i in 1..depth {
                source.push_str(&format!("let a{i} = a{};", i - 1));
            }
            for _ in 0..fanout {
                source.push_str(&format!("a{}(x);", depth - 1));
            }
            source.push_str("return x; }");
            SYMBOLIC_STATES.set(0);
            SYMBOLIC_EDGES.set(0);
            SYMBOLIC_VISITS.set(0);
            assert!(errors(&source).is_empty(), "{source}");
            let states = SYMBOLIC_STATES.get();
            let edges = SYMBOLIC_EDGES.get();
            let visits = SYMBOLIC_VISITS.get();
            assert!(states > 0);
            assert!(visits <= 2 * edges, "{states} {edges} {visits}");
            println!("depth={depth} fanout={fanout} states={states} edges={edges} visits={visits}");
        }
    }
}

#[test]
fn callable_formal_contract_rejects_public_and_joined_mutable_captures() {
    for visibility in ["", "pub "] {
        for value in ["f", "flag ? f : alias"] {
            let source = format!(
                "{visibility}fn apply(f:fn()->i64)->i64{{f()}} fn test(flag:bool){{let mut k=0;let f=||->i64{{k=k+1;k}};let alias=f;println(apply({value}));}}"
            );
            let ds = errors(&source);
            assert!(
                ds.iter()
                    .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
                "{source}: {ds:?}"
            );
        }
    }
}

#[test]
fn callable_borrow_views_preserve_owned_callers_and_mutable_controls() {
    for source in [
        "pub fn apply(f:fn()->i64)->i64{f()} fn test(){let k=1;let f=||k;println(apply(f));}",
        "pub fn apply(f:&mut fn()->i64)->i64{f()} fn test(){let mut k=0;let mut f:fn()->i64=||->i64{k=k+1;k};println(apply(&mut f));}",
        "pub fn ignore(f:fn()->i64){} fn test(){let mut k=0;let f=||->i64{k=k+1;k};ignore(f);println(f());}",
        "pub fn identity(f:fn()->i64)->fn()->i64{f} fn test(){let mut k=0;let f=||->i64{k=k+1;k};let g=identity(f);println(g());}",
    ] {
        let ds = errors(source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}

#[test]
fn callable_boundary_demand_matches_conservative_activation() {
    use crate::semantic::array_method_effects::returns::order::CONSERVATIVE_CALLABLE_DEMAND;
    let compare = |source: &str, rejected: bool| {
        let actual = errors(source);
        CONSERVATIVE_CALLABLE_DEMAND.set(true);
        let reference = errors(source);
        CONSERVATIVE_CALLABLE_DEMAND.set(false);
        let signature = |diagnostics: &[crate::diagnostics::Diagnostic]| {
            let mut result: Vec<_> = diagnostics
                .iter()
                .map(|d| {
                    (
                        format!("{:?}", d.code),
                        d.message.clone(),
                        format!("{:?}", d.labels),
                    )
                })
                .collect();
            result.sort();
            result
        };
        assert_eq!(signature(&actual), signature(&reference), "{source}");
        if rejected {
            assert!(
                actual
                    .iter()
                    .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
                "{source}: {actual:?}"
            );
        } else {
            assert!(actual.is_empty(), "{source}: {actual:?}");
        }
    };
    for (mode, argument) in [("", "f"), ("&", "&f"), ("&mut ", "&mut f")] {
        for shape in [
            "direct",
            "alias",
            "lambda",
            "inferred",
            "returned",
            "container",
        ] {
            for writes in [false, true] {
                let formal = format!("{mode}fn()->i64");
                let setup = match shape {
                    "direct" => String::new(),
                    "alias" => "let selected=invoke;".into(),
                    "lambda" => format!("let selected=|g:{formal}|g();"),
                    "inferred" => format!("let selected:fn({formal})->i64=|g|g();"),
                    "returned" => "let selected=make();".into(),
                    "container" => "let selected=[make()][0];".into(),
                    _ => unreachable!(),
                };
                let selected = if shape == "direct" {
                    "invoke"
                } else {
                    "selected"
                };
                let body = if writes { "n=n+1;n" } else { "n" };
                let source = format!(
                    "fn invoke(f:{formal})->i64{{f()}} fn make()->fn({formal})->i64{{|g|g()}} fn relay(f:&mut fn()->i64)->i64{{{setup}{selected}({argument})}} fn main(){{let mut n=0;let mut f:fn()->i64=||->i64{{{body}}};println(relay(&mut f));}}"
                );
                compare(&source, writes && mode != "&mut ");
            }
        }
    }
    // The creator's readonly capture survives return, storage, and a mutable
    // forwarding parameter; its consumer must retain the capability check.
    for value in ["make(a)", "[make(a)][0]", "wrap(a)"] {
        for writes in [false, true] {
            let body = if writes { "a[0]=2;a[0]" } else { "a[0]" };
            let source = format!(
                "fn make(a:Array<i64>)->fn()->i64{{||->i64{{{body}}}}} fn wrap(a:Array<i64>)->fn()->i64{{make(a)}} fn relay(f:&mut fn()->i64)->i64{{f()}} fn test(a:Array<i64>){{let mut f:fn()->i64={value};println(relay(&mut f));}}"
            );
            compare(&source, writes);
        }
    }
}

#[test]
fn callable_official_function_values() {
    let ds = check_imports(include_str!("../../../../example/function_values.wi"));
    assert!(ds.is_empty(), "{ds:?}");
}

#[test]
fn callable_generic_specializations_share_capability_rules() {
    let source = "fn double(x:i64)->i64{x*2} fn twice<T>(f:fn(T)->T,x:T)->T{f(f(x))} fn main(){println(twice(double,1));println(twice(|s:String|s+\"!\",\"hi\"));}";
    let (mut program, ds) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap()).parse();
    assert!(ds.is_empty());
    let mut first = TypeChecker::new();
    first.check_program(&program);
    assert!(first.errors.is_empty(), "{:?}", first.errors);
    while let Some(instance) = first.generics.pending.pop_front() {
        first.check_generic_instance(instance);
    }
    assert!(first.errors.is_empty(), "instances: {:?}", first.errors);
    first.expand_generics(
        &mut program,
        &mut crate::semantic::type_checker::generics::FreshIds::default(),
    );
    let mut second = TypeChecker::new();
    second.check_program(&program);
    assert!(second.errors.is_empty(), "{:?}", second.errors);
}

#[test]
fn callable_method_interface_and_projection_contracts() {
    let declarations = "interface Runner { fn apply(self,f:fn()->i64)->i64; } class Run implements Runner { pub fn apply(self,f:fn()->i64)->i64 {f()} } class Holder { pub f:fn()->i64; } fn through(r:Runner,f:fn()->i64)->i64{r.apply(f)}";
    for call in [
        "new Run().apply(f)",
        "through(new Run(),f)",
        "new Run().apply(new Holder(f).f)",
        "through(new Run(),[f][0])",
    ] {
        for writes in [false, true] {
            let body = if writes { "n=n+1;n" } else { "n" };
            let source = format!(
                "{declarations} fn main(){{let mut n=1;let f=||->i64{{{body}}};println({call});}}"
            );
            let ds = interface_errors(&source);
            if writes {
                assert!(
                    ds.iter()
                        .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
                    "{source}: {ds:?}"
                );
            } else {
                assert!(ds.is_empty(), "{source}: {ds:?}");
            }
        }
    }
}

#[test]
fn synchronized_guarded_payload_origins_and_unrelated_operations() {
    for kind in ["Mutex", "RwLock"] {
        let mode = if kind == "RwLock" { "write " } else { "" };
        let source = format!(
            "fn worker(m:{kind}<Array<i64>>){{lock {mode}m as mut a {{a[0]=2;}}}} fn test(a:Array<i64>){{worker({kind}::new(a));}}"
        );
        let ds = errors(&source);
        assert!(
            ds.iter()
                .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
            "{source}: {ds:?}"
        );
    }
    for body in [
        "let m=Mutex::new(a);lock m as mut item {item[0]=2;}",
        "let m=RwLock::new(a);lock write m as mut item {item[0]=2;}",
        "let m=Mutex::new([a]);lock m as mut item {item[0][0]=2;}",
    ] {
        let source = format!(
            "fn test(a:Array<i64>){{let unrelated=[0];unrelated[0]=1;{body}unrelated[0]=2;}}"
        );
        let ds = errors(&source);
        assert!(
            ds.iter()
                .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
            "{source}: {ds:?}"
        );
    }
    let source = "fn worker(m:Mutex<Array<i64>>){let before=[0];before[0]=1;lock m as mut a {a[0]=2;}before[0]=3;} fn main(){let m=Mutex::new([0]);worker(m);}";
    let ds = errors(source);
    assert!(ds.is_empty(), "{ds:?}");
}

#[test]
fn synchronized_projection_shares_storage_without_sharing_permission() {
    for ordinary in [false, true] {
        for borrowed_payload in [false, true] {
            let mut access = Access {
                active: true,
                ..Default::default()
            };
            let handle = ExprId::fresh();
            let payload = ExprId::fresh();
            let guarded = ExprId::fresh();
            let merged = ExprId::fresh();
            let root = access.node(Key::Value(handle));
            access.nodes[root].site = true;
            access.nodes[root].origin = Some(Span::dummy());
            if borrowed_payload {
                let data = access.node(Key::Value(payload));
                access.nodes[data].origin = Some(Span::dummy());
            }
            access.store_role(payload, handle, Role::cell());
            access.select(handle, guarded, Role::GuardedCell);
            access.alias(guarded, merged);
            if ordinary {
                let raw = ExprId::fresh();
                access.select(handle, raw, Role::cell());
                access.alias(raw, merged);
            }
            access.require_access(merged, Span::dummy(), AccessReason::ElementWrite);
            assert_eq!(
                !access.solve().is_empty(),
                ordinary || borrowed_payload,
                "ordinary={ordinary} borrowed_payload={borrowed_payload}"
            );
        }
    }
}

#[test]
fn callable_capability_environment_work_is_bounded() {
    for writes in [false, true] {
        for distinct in [false, true] {
            let mut previous = None;
            for width in [8, 16, 32] {
                let captured = if writes { "seed=seed+1;seed" } else { "seed" };
                let mut source = format!(
                    "pub fn apply(f:fn()->i64)->i64{{f()}} fn main(){{let mut seed=1;let shared=||->i64{{{captured}}};"
                );
                for i in 0..width {
                    if distinct {
                        let captured = if writes {
                            format!("n{i}=n{i}+1;n{i}")
                        } else {
                            format!("n{i}")
                        };
                        source.push_str(&format!(
                            "let mut n{i}={i};let f{i}=||->i64{{{captured}}};println(apply(f{i}));"
                        ));
                    } else {
                        source.push_str("println(apply(shared));");
                    }
                }
                source.push('}');
                SYMBOLIC_STATES.set(0);
                SYMBOLIC_EDGES.set(0);
                SYMBOLIC_VISITS.set(0);
                ACCESS_PEAK.set(0);
                let ds = errors(&source);
                if writes {
                    assert!(
                        ds.iter()
                            .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
                        "{source}: {ds:?}"
                    );
                } else {
                    assert!(ds.is_empty(), "{ds:?}");
                }
                // Formal, opaque and loan-witness roles are three finite product
                // states per materialized node. Count all solver environments.
                let states = 3 * SYMBOLIC_STATES.get();
                let edges = 3 * SYMBOLIC_EDGES.get();
                let visits = SYMBOLIC_VISITS.get();
                let retained = ACCESS_PEAK.get();
                assert!(visits <= 2 * (states + edges), "{states} {edges} {visits}");
                if let Some((old_states, old_retained)) = previous {
                    assert!(
                        states <= 3 * old_states && retained <= 3 * old_retained,
                        "{states} {retained}"
                    );
                }
                previous = Some((states, retained));
                println!(
                    "writes={writes} distinct={distinct} width={width} product_states={states} product_edges={edges} visits={visits} retained={retained}"
                );
            }
        }
    }
}

#[test]
fn callable_lambda_consumers_preserve_formal_contracts() {
    for value in ["|g:fn()->i64|g()", "make()", "[make()][0]", "inferred()"] {
        for write in [false, true] {
            let body = if write { "n=n+1;n" } else { "n" };
            let source = format!(
                "fn make()->fn(fn()->i64)->i64{{|g:fn()->i64|g()}} fn inferred()->fn(fn()->i64)->i64{{|g|g()}} fn main(){{let mut n=0;let f=||->i64{{{body}}};let invoke={value};println(invoke(f));}}"
            );
            let ds = errors(&source);
            if write {
                assert!(
                    ds.iter()
                        .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
                    "{source}: {ds:?}"
                );
            } else {
                assert!(ds.is_empty(), "{source}: {ds:?}");
            }
        }
    }
    for source in [
        "fn main(){let mut n=0;let mut f:fn()->i64=||->i64{n=n+1;n};let invoke=|g:&mut fn()->i64|g();println(invoke(&mut f));}",
        "fn main(){let mut n=0;let mut f:fn()->i64=||->i64{n=n+1;n};let invoke:fn(&mut fn()->i64)->i64=|g|g();println(invoke(&mut f));}",
        "fn main(){let mut n=0;let f=||->i64{n=n+1;n};let identity=|g:fn()->i64|g;let h=identity(f);println(h());}",
        "fn make()->fn(&mut fn()->i64)->i64{|g|g()} fn main(){let mut n=0;let mut f:fn()->i64=||->i64{n=n+1;n};let invoke=make();println(invoke(&mut f));}",
        "fn make()->fn(&mut fn()->i64)->i64{|g|g()} fn relay(f:&mut fn()->i64)->i64{let invoke=[make()][0];invoke(&mut f)} fn main(){let mut n=0;let mut f:fn()->i64=||->i64{n=n+1;n};println(relay(&mut f));}",
    ] {
        let ds = errors(source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}

#[test]
fn synchronized_callable_capture_operations_share_capabilities() {
    for (setup, operation) in [
        ("let state=Mutex::new(0);", "lock state as mut n {n=n+1;} 1"),
        (
            "let state=RwLock::new(0);",
            "lock write state as mut n {n=n+1;} 1",
        ),
        ("let state=AtomicI64::new(0);", "state.add(1)"),
        (
            "let state=BlockingCell::new(0);",
            "state.set(1);state.get()",
        ),
        ("let state:Channel<i64>=Channel::new();", "state.close();1"),
    ] {
        let source = format!(
            "fn apply(f:fn()->i64)->i64{{f()}} fn main(){{{setup} let f=||->i64{{{operation}}};println(apply(f));}}"
        );
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}

#[test]
fn conditional_storage_capability_cart_and_generic() {
    for helper in [
        "class Cart {pub items:Array<Item>;pub fn add(&mut self,item:Item){self.items.push(item);}} fn main(){let mut cart=new Cart([]);cart.add(new Item(5));cart.items[0].up();}",
        "fn add<T>(xs:&mut Array<T>,x:T){xs.push(x);} fn main(){let mut xs:Array<Item>=[];add(&mut xs,new Item(5));xs[0].up();}",
    ] {
        let source = format!(
            "class Item{{pub price:i64;pub fn up(&mut self){{self.price=self.price+1;}}}} {helper}"
        );
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}

#[test]
fn conditional_storage_capability_sources_and_later_writes() {
    let helpers = "class Item{pub price:i64;pub fn up(&mut self){self.price=self.price+1;}} fn add(xs:&mut Array<Item>,x:Item){xs.push(x);} fn identity(x:Item)->Item{x}";
    for (name, body) in [
        ("direct", "add(&mut xs,x);"),
        ("alias", "let alias=x;add(&mut xs,alias);"),
        ("return", "add(&mut xs,identity(x));"),
        ("nested", "let wrapper=[x];add(&mut xs,wrapper[0]);"),
        (
            "branch_left",
            "let selected=true?x:new Item(0);add(&mut xs,selected);",
        ),
        (
            "branch_right",
            "let selected=true?new Item(0):x;add(&mut xs,selected);",
        ),
        ("closure", "let choose=||x;add(&mut xs,choose());"),
        (
            "before_after",
            "println(xs.len());add(&mut xs,x);println(xs.len());",
        ),
    ] {
        for (mode, after, expected) in [
            ("", "", None),
            ("&", "", Some(ErrorCode::E2408)),
            ("&mut ", "", None),
            ("", "xs[0].up();", Some(ErrorCode::E0301)),
        ] {
            let source =
                format!("{helpers} fn test(xs:&mut Array<Item>,x:{mode}Item){{{body}{after}}}");
            let ds = errors(&source);
            if let Some(code) = expected {
                assert!(
                    ds.iter().any(|d| d.code == code),
                    "{name}: {source}: {ds:?}"
                );
            } else {
                assert!(ds.is_empty(), "{name}: {source}: {ds:?}");
            }
        }
    }
}

#[test]
fn conditional_storage_capability_equivalent_destinations() {
    let item = "class Item{pub price:i64;pub fn up(&mut self){self.price=self.price+1;}} class Boxed{pub value:Item;}";
    for (name, destination, store, load) in [
        ("push", "Array<Item>", "out.push(x);", "out[0]"),
        ("insert", "Array<Item>", "out.insert(0,x);", "out[0]"),
        ("index", "Array<Item>", "out[0]=x;", "out[0]"),
        ("field", "Boxed", "out.value=x;", "out.value"),
        (
            "constructor",
            "Array<Boxed>",
            "out.push(new Boxed(x));",
            "out[0].value",
        ),
        (
            "map",
            "Map<i64,Item>",
            "out.insert(0,x);",
            "out.get(0).unwrap()",
        ),
    ] {
        for (mode, mutate, expected) in [
            ("", false, None),
            ("&", false, Some(ErrorCode::E2408)),
            ("&mut ", false, None),
            ("", true, Some(ErrorCode::E0301)),
        ] {
            let after = if mutate {
                format!("{load}.up();")
            } else {
                String::new()
            };
            let source = format!(
                "import std::collections::Map; {item} fn test(out:&mut {destination},x:{mode}Item){{{store}{after}}}"
            );
            let ds = errors(&source);
            if let Some(code) = expected {
                assert!(
                    ds.iter().any(|d| d.code == code),
                    "{name}: {source}: {ds:?}"
                );
            } else {
                assert!(ds.is_empty(), "{name}: {source}: {ds:?}");
            }
        }
    }
}

#[test]
fn conditional_storage_capability_callbacks_interfaces_and_copies() {
    let item = "class Item{pub price:i64;pub fn up(&mut self){self.price=self.price+1;}}";
    for (name, declarations, body) in [
        (
            "callback",
            "fn add(xs:&mut Array<Item>,x:Item){xs.push(x);} fn apply(f:fn(&mut Array<Item>,Item),xs:&mut Array<Item>,x:Item){f(&mut xs,x);}",
            "apply(add,&mut out,x);",
        ),
        (
            "interface",
            "interface Sink{fn put(&mut self,x:Item);} class Bucket implements Sink{pub values:Array<Item>;pub fn put(&mut self,x:Item){self.values.push(x);}}",
            "let mut sink:Sink=new Bucket(out);sink.put(x);",
        ),
        (
            "shallow",
            "",
            "let source=[x];let copied=source.slice(0,1);out.push(copied[0]);",
        ),
        ("deep", "", "out.push(new Item(x.price));"),
    ] {
        for mode in ["", "&"] {
            let source = format!(
                "{item} {declarations} fn test(out:&mut Array<Item>,x:{mode}Item){{{body}}}"
            );
            let ds = errors(&source);
            if mode == "&" && name != "deep" {
                assert!(
                    ds.iter().any(|d| d.code == ErrorCode::E2408),
                    "{name}: {source}: {ds:?}"
                );
            } else {
                assert!(ds.is_empty(), "{name}: {source}: {ds:?}");
            }
        }
    }
}

#[test]
fn conditional_storage_capability_multiple_formal_obligations() {
    for selected in ["flag?a:b", "flag?b:a"] {
        for modes in [("", ""), ("&", ""), ("", "&")] {
            let source = format!(
                "fn store(out:&mut Array<Array<i64>>,a:{}Array<i64>,b:{}Array<i64>,flag:bool){{let chosen={selected};out.push(chosen);}}",
                modes.0, modes.1
            );
            let ds = errors(&source);
            if modes == ("", "") {
                assert!(ds.is_empty(), "{source}: {ds:?}");
            } else {
                assert!(
                    ds.iter().any(|d| d.code == ErrorCode::E2408),
                    "{source}: {ds:?}"
                );
            }
        }
    }
}

#[test]
fn conditional_storage_capability_depth_and_fanout() {
    use crate::semantic::array_method_effects::storage::{WORK, Work};
    for shape in ["depth", "fanout", "distinct"] {
        for n in [8, 16, 32] {
            let mut source =
                String::from("fn leaf(out:&mut Array<Array<i64>>,x:Array<i64>){out.push(x);}");
            if shape == "depth" {
                for i in 0..n {
                    let callee = if i == 0 {
                        "leaf".to_owned()
                    } else {
                        format!("relay{}", i - 1)
                    };
                    source.push_str(&format!("fn relay{i}(out:&mut Array<Array<i64>>,x:Array<i64>){{{callee}(&mut out,x);}}"));
                }
                source.push_str(&format!("fn test(out:&mut Array<Array<i64>>,x:Array<i64>){{relay{}(&mut out,x);out[0][0]=9;}}",n-1));
            } else if shape == "distinct" {
                source.push_str("fn test(");
                for i in 0..n {
                    source.push_str(&format!("out{i}:&mut Array<Array<i64>>,x{i}:Array<i64>,"));
                }
                source.push_str("){ ");
                for i in 0..n {
                    source.push_str(&format!("leaf(&mut out{i},x{i});"));
                }
                source.push_str("out0[0][0]=9;}");
            } else {
                source.push_str("fn test(out:&mut Array<Array<i64>>,x:Array<i64>){");
                for _ in 0..n {
                    source.push_str("leaf(&mut out,x);");
                }
                source.push_str("out[0][0]=9;}");
            }
            WORK.set(Work::default());
            let ds = errors(&source);
            assert!(
                ds.iter().any(|d| d.code == ErrorCode::E0301),
                "{shape} {n}: {ds:?}"
            );
            let work = WORK.get();
            PUBLICATION_EDGES.set(0);
            PUBLICATION_EDGE_VISITS.set(0);
            INSTANTIATED_NODES.set(0);
            let (prefix, body) = source.rsplit_once("fn test(").unwrap();
            let shared = format!(
                "{prefix}fn test({}",
                body.replace("x:Array<i64>", "x:&Array<i64>")
                    .replace("x0:Array<i64>", "x0:&Array<i64>")
            );
            let ds = errors(&shared);
            assert!(
                ds.iter().any(|d| d.code == ErrorCode::E2408),
                "{shared}: {ds:?}"
            );
            let visits = PUBLICATION_EDGE_VISITS.get();
            let edges = PUBLICATION_EDGES.get();
            assert!(
                visits > 0 && visits <= edges,
                "visits={visits}, edges={edges}"
            );
            println!(
                "conditional publication {shape} n={n}: edges={edges} visits={visits} instantiated={}",
                INSTANTIATED_NODES.get()
            );
            println!("conditional storage {shape} n={n}: {work:?}");
            assert!(work.abstract_addresses > 0);
            assert!(work.abstract_addresses < 64 * (n + 1), "{work:?}");
            assert!(
                work.abstract_transitions <= work.abstract_addresses * (n + 4),
                "{work:?}"
            );
        }
    }
}

#[test]
fn conditional_storage_capability_temporal_and_sibling_controls() {
    let declarations = "class Item{pub price:i64;pub fn up(&mut self){self.price=self.price+1;}} class Container{pub items:Array<Item>;pub ids:Array<i64>;} fn add(xs:&mut Array<Item>,x:Item){xs.push(x);}";
    for (body, expected) in [
        ("out[0].up();add(&mut out,x);", None),
        ("add(&mut out,x);out[0].up();", Some(ErrorCode::E0301)),
        ("let before=out[0];add(&mut out,x);before.up();", None),
        (
            "add(&mut out,x);let after=out[0];after.up();",
            Some(ErrorCode::E0301),
        ),
    ] {
        let source = format!("{declarations} fn test(out:&mut Array<Item>,x:Item){{{body}}}");
        let ds = errors(&source);
        if let Some(code) = expected {
            assert!(ds.iter().any(|d| d.code == code), "{source}: {ds:?}");
        } else {
            assert!(ds.is_empty(), "{source}: {ds:?}");
        }
    }
    for body in [
        "out.ids.push(1);out.items.push(x);out.ids.push(2);",
        "let items=out.items;let ids=out.ids;ids.push(1);items.push(x);ids.push(2);",
    ] {
        let source = format!("{declarations} fn test(out:&mut Container,x:Item){{{body}}}");
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
    let source = format!(
        "{declarations} fn recursive(out:&mut Array<Item>,x:Item,n:i64){{if n==0{{out.push(x);}}else{{recursive(&mut out,x,n-1);}}}} fn test(out:&mut Array<Item>,x:&Item){{recursive(&mut out,x,3);}}"
    );
    assert!(errors(&source).iter().any(|d| d.code == ErrorCode::E2408));
}

#[test]
fn conditional_storage_synchronized_fallback_preserves_transfer() {
    use crate::semantic::array_method_effects::{Effect, Installation};
    let at = Span::new(1, 4, 1, 2);
    let source = ExprId::fresh();
    let target = ExprId::fresh();
    for synchronized in [false, true] {
        let mut access = Access {
            active: true,
            publication_contract: true,
            ..Default::default()
        };
        let id = access.node(Key::Value(source));
        access.note_producer(id);
        access.nodes[id].origin = Some(at);
        let effect = Effect {
            installations: vec![Installation {
                group: 0,
                target: 0,
                path: Default::default(),
                role: Role::Element,
                witness: Some(at),
                value: Summary {
                    root: 0,
                    nodes: std::sync::Arc::new(vec![Term::Parameter(1)]),
                },
                inputs: vec![(1, 1, Default::default())],
            }],
            payload_transfers: synchronized,
            // May-transfer survives even when receiver-safe witnesses were
            // lost in a mixed join.
            ..Default::default()
        };
        let restored: Effect =
            serde_json::from_str(&serde_json::to_string(&effect).unwrap()).unwrap();
        assert_eq!(effect, restored);
        let mut legacy = serde_json::to_value(&effect).unwrap();
        legacy.as_object_mut().unwrap().remove("payload_transfers");
        assert!(serde_json::from_value::<Effect>(legacy).is_err());
        access.apply_stores(&restored, &[target, source], ExprId::fresh(), at);
        let diagnostics = access.solve();
        assert_eq!(
            diagnostics
                .iter()
                .any(|(_, _, reason)| *reason == AccessReason::Transfer(Some(at))),
            synchronized,
            "{diagnostics:?}"
        );
    }
}

#[test]
fn conditional_storage_synchronized_forwarding_and_interfaces() {
    for (ty, method, create) in [
        ("Channel", "send", "Channel::new()"),
        ("BlockingCell", "set", "BlockingCell::new([0])"),
        ("BlockingRwCell", "write", "BlockingRwCell::new([0])"),
    ] {
        let declarations = format!(
            "interface Delivery{{fn deliver(&mut self);}} class Message implements Delivery{{pub values:Array<i64>;pub slot:{ty}<Array<i64>>;pub fn deliver(&mut self){{self.slot.{method}(self.values);}}}} class Reset implements Delivery{{pub values:Array<i64>;pub fn deliver(&mut self){{self.values=[0];}}}} fn helper(d:&mut Message){{d.slot.{method}(d.values);}}"
        );
        for call in [
            "helper(&mut d);",
            "d.deliver();",
            "let mut dispatch:Delivery=d;dispatch.deliver();",
        ] {
            for (parameter, value, valid) in [
                ("a:Array<i64>", "a", false),
                ("a:&Array<i64>", "a", false),
                ("", "[1]", true),
            ] {
                let source = format!(
                    "{declarations} fn worker({parameter}){{let slot:{ty}<Array<i64>>={create};let mut d=new Message({value},slot);{call}}}"
                );
                let ds = errors(&source);
                if valid {
                    assert!(ds.is_empty(), "{source}: {ds:?}");
                } else {
                    assert!(
                        ds.iter().any(|d| d.code == ErrorCode::E2408),
                        "{source}: {ds:?}"
                    );
                }
            }
        }
        // Ordinary conditional publication and strict synchronized transfer
        // coexist in the same ordered body without conflating their operands.
        let source = format!(
            "fn mixed(out:&mut Array<Array<i64>>,a:Array<i64>,slot:{ty}<Array<i64>>){{out.push(a);slot.{method}([1]);}} fn main(){{let mut out:Array<Array<i64>>=[];let slot:{ty}<Array<i64>>={create};mixed(&mut out,[2],slot);}}"
        );
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}

#[test]
fn conditional_storage_external_sibling_and_nested_aliases() {
    let decl = "class Item{pub price:i64;pub fn up(&mut self){self.price=self.price+1;}} class Pair{pub a:Array<Item>;pub b:Array<Item>;} class Nested{pub left:Pair;pub right:Pair;} fn put(xs:&mut Array<Item>,x:Item){xs.push(x);} fn identity(xs:Array<Item>)->Array<Item>{xs}";
    for (ty, a, b) in [
        ("Pair", "out.a", "out.b"),
        ("Pair", "out.b", "out.a"),
        ("Nested", "out.left.a", "out.right.b"),
        ("Nested", "out.left.a", "out.left.b"),
    ] {
        for body in [
            format!("{a}.push(x);{b}[0].up();"),
            format!("let alias={b};put(&mut {a},x);alias[0].up();"),
            format!("put(&mut {a},x);identity({b})[0].up();"),
            format!("let f=||{{{b}[0].up();}};{a}.push(x);f();"),
        ] {
            let source = format!("{decl} fn test(out:&mut {ty},x:Item){{{body}}}");
            let ds = errors(&source);
            assert!(
                ds.iter().any(|d| d.code == ErrorCode::E0301),
                "{source}: {ds:?}"
            );
        }
    }
    for body in [
        "out.b[0].up();out.a.push(x);",
        "let before=out.b[0];out.a.push(x);before.up();",
    ] {
        let source = format!("{decl} fn test(out:&mut Pair,x:Item){{{body}}}");
        let ds = errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
    for (setup, expected) in [
        (
            "let rows:Array<Item>=[new Item(0)];let mut out=new Pair(rows,rows);",
            true,
        ),
        ("let mut out=new Pair([new Item(0)],[new Item(1)]);", false),
    ] {
        let source = format!("{decl} fn test(x:Item){{{setup}out.a.push(x);out.b[0].up();}}");
        let ds = errors(&source);
        assert_eq!(
            ds.iter().any(|d| d.code == ErrorCode::E0301),
            expected,
            "{source}: {ds:?}"
        );
        if !expected {
            assert!(ds.is_empty(), "{ds:?}");
        }
    }
}

#[test]
fn interface_argument_writes_do_not_taint_readonly_receiver() {
    for count in [1, 4, 16] {
        for reverse in [false, true] {
            for inherited in [false, true] {
                let declaration = if inherited {
                    "interface Base { fn apply(self, x: &mut i64, y: &mut i64); } interface Reader extends Base { fn twice(self, x: &mut i64, y: &mut i64) { self.apply(&mut x, &mut y); self.apply(&mut x, &mut y); } }"
                } else {
                    "interface Reader { fn apply(self, x: &mut i64, y: &mut i64); fn twice(self, x: &mut i64, y: &mut i64) { self.apply(&mut x, &mut y); self.apply(&mut x, &mut y); } }"
                };
                let mut classes: Vec<_> = (0..count).map(|i| {
                    let body = if i % 3 == 0 { "x = x + self.n;" } else if i % 3 == 1 { "y = y + self.n;" } else { "println(self.n);" };
                    format!("class R{i} implements Reader {{ pub n: i64; pub fn apply(self, x: &mut i64, y: &mut i64) {{ {body} }} }}")
                }).collect();
                if reverse {
                    classes.reverse();
                }
                let source = format!(
                    "{declaration} {} fn use_reader(r: Reader) {{ let mut x = 1; let mut y = 2; println(x); r.twice(&mut x, &mut y); println(y); }}",
                    classes.join("\n")
                );
                let diagnostics = interface_errors(&source);
                assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
            }
        }
    }
}

#[test]
fn storage_free_replacements_keep_mutable_argument_permissions() {
    for body in ["x = 3;", "x = x + 1;"] {
        let source = format!(
            "interface R {{ fn change(self, x: &mut i64); }} class C implements R {{ pub fn change(self, x: &mut i64) {{ {body} }} }} fn bad(r:R, values:Array<i64>) {{ r.change(&mut values[0]); }}"
        );
        let diagnostics = interface_errors(&source);
        assert!(!diagnostics.is_empty(), "{source}");
        assert!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E0301),
            "{diagnostics:?}"
        );
    }
    let source = "fn clear(x:&mut Option<Array<i64>>) { x=None; } fn good() { let mut x:Option<Array<i64>>=Some([1]); clear(&mut x); }";
    assert!(
        interface_errors(source).is_empty(),
        "{:?}",
        interface_errors(source)
    );
    let source = "fn replace(x:&mut Array<i64>, y:Array<i64>) { x=y; } fn bad(y:Array<i64>) { let mut x=[0]; replace(&mut x,y); x[0]=2; }";
    assert!(!interface_errors(source).is_empty());
}

#[test]
fn mutable_argument_forwarders_preserve_storage_provenance() {
    for (declarations, call) in [
        ("fn set(x:&mut i64) { x=2; }", "set"),
        (
            "class Ops { pub static fn set(x:&mut i64) { x=2; } }",
            "Ops::set",
        ),
        (
            "class Ops { pub fn set(self,x:&mut i64) { x=2; } }",
            "new Ops().set",
        ),
    ] {
        let good =
            format!("{declarations} fn good() {{ let mut x=1; {call}(&mut x); println(x); }}");
        assert!(
            interface_errors(&good).is_empty(),
            "{good}: {:?}",
            interface_errors(&good)
        );
        let bad = format!("{declarations} fn bad(values:Array<i64>) {{ {call}(&mut values[0]); }}");
        assert!(
            interface_errors(&bad)
                .iter()
                .any(|d| d.code == ErrorCode::E0301),
            "{bad}"
        );
    }
    for (declarations, call) in [
        ("fn set(x:&mut Array<i64>, y:Array<i64>) { x=y; }", "set"),
        (
            "class Ops { pub static fn set(x:&mut Array<i64>, y:Array<i64>) { x=y; } }",
            "Ops::set",
        ),
        (
            "class Ops { pub fn set(self,x:&mut Array<i64>, y:Array<i64>) { x=y; } }",
            "new Ops().set",
        ),
    ] {
        let bad = format!(
            "{declarations} fn bad(input:Array<i64>) {{ let mut x=[0]; {call}(&mut x,input); x[0]=2; }}"
        );
        assert!(!interface_errors(&bad).is_empty(), "{bad}");
    }
    for source in [
        "class Ops { pub n:i64; pub fn set(&mut self,x:&mut i64) { self.n=2;x=3; } } fn bad(ops:Ops) { let mut x=0;ops.set(&mut x); }",
        "class Ops {} fn bad() { let mut x=0;Ops::missing(&mut x); }",
    ] {
        assert!(!interface_errors(source).is_empty(), "{source}");
    }
}

#[test]
fn synchronized_witnesses_share_paths_through_forwarding() {
    for calls in [1, 2, 8] {
        let writes = "ch.send(1);".repeat(calls);
        for spawn in ["", "spawn "] {
            check_capabilities(
                &format!(
                    "fn leaf(ch:Channel<i64>){{{writes}}}fn relay0(ch:Channel<i64>){{{spawn}leaf(ch);{spawn}leaf(ch);}}fn relay1(ch:Channel<i64>){{{spawn}relay0(ch);{spawn}relay0(ch);}}"
                ),
                None,
            );
        }
    }
}

#[test]
fn callable_cleanup_registration_keeps_its_unwind_frame() {
    let source = "fn fail() { panic(\"cleanup\"); } fn main() { let mut op: fn(i64) -> i64 = |x| x; defer { recover(); } defer { println(op(1)); } defer { op = |x| x + 1; fail(); } sleep(0); }";
    assert!(errors(source).is_empty());
}

#[test]
fn recursive_wait_witness_identifies_the_waiting_operation() {
    let ds = errors(
        "class C{pub ch:Channel<i64>;pub fn leaf(self)->i64{self.ch.recv();7}pub fn recur(self,n:i64)->i64{if n>0{return self.recur(n-1);}return self.leaf();}pub fn run(self)->i64{self.recur(0)}}fn main(){let c=new C(Channel<i64>::new());let m=Mutex::new(0);lock m as n {println(c.run());}}",
    );
    assert!(
        ds.iter()
            .any(|d| d.code == ErrorCode::E2604 && format!("{d:?}").contains("Channel.recv")),
        "{ds:?}"
    );
}

#[test]
fn nested_readonly_callback_template_growth() {
    for unrelated in ["", "println(1);"] {
        for depth in [8, 16, 32, 64, 128] {
            let source = format!(
                "fn apply<T>(x:T,f:fn(T)->T)->T{{f(x)}}fn test()->i64{{{unrelated}let result={}a{};{unrelated}result}}",
                "apply(1, |a:i64| ".repeat(depth),
                ")".repeat(depth)
            );
            super::CLOSURE_COPIES.set(0);
            super::ACCESS_PEAK.set(0);
            check_capabilities(&source, None);
            let copies = super::CLOSURE_COPIES.get();
            let peak = super::ACCESS_PEAK.get();
            println!(
                "nested readonly depth={depth} unrelated={unrelated:?} copies={copies} peak={peak}"
            );
            assert_eq!(copies, 0);
            assert!(peak <= 16 * depth + 32);
        }
    }
    for width in [4, 16, 64, 128] {
        let source = format!(
            "fn apply<T>(x:T,f:fn(T)->T)->T{{f(x)}}fn test()->i64{{apply(1, |a:i64|{{{}a}})}}",
            "apply(1, |b:i64| b);".repeat(width)
        );
        super::CLOSURE_COPIES.set(0);
        super::ACCESS_PEAK.set(0);
        check_capabilities(&source, None);
        let copies = super::CLOSURE_COPIES.get();
        let peak = super::ACCESS_PEAK.get();
        println!("sibling readonly width={width} copies={copies} peak={peak}");
        assert_eq!(copies, 0);
        assert!(peak <= 32 * width + 32);
    }
}

#[test]
fn extracted_named_callback_inputs_preserve_capture_writes() {
    for visibility in ["", "pub "] {
        for (ty, value) in [
            ("i64", "1"),
            ("i32", "1"),
            ("f64", "1.0"),
            ("bool", "true"),
            ("String", "\"a\""),
        ] {
            for alias in [false, true] {
                for writes in [false, true] {
                    let write = if writes {
                        format!("captured={value};")
                    } else {
                        String::new()
                    };
                    let callback = format!("||{{{write}captured}}");
                    let (binding, actual) = if alias {
                        (
                            format!("let callback={callback};let alias=callback;"),
                            "alias".to_owned(),
                        )
                    } else {
                        (String::new(), callback)
                    };
                    let source = format!(
                        "{visibility}fn invoke<T>(f:fn()->T)->T{{f()}}fn test(){{let mut captured:{ty}={value};{binding}let outer=|n:i64|{{invoke({actual});n}};outer(1);}}"
                    );
                    check_capabilities(&source, writes.then_some(ErrorCode::E0301));
                }
            }
        }
    }
}

#[test]
fn call_storage_independent_callback_results_preserve_unwind() {
    for call in ["f()", "invoke(f)"] {
        let unknown = format!(
            "class V{{pub row:Array<i64>;}}fn invoke(f:fn()->i64)->i64{{f()}}fn test(a:Array<i64>,f:fn()->i64){{let w=new V([0]);w.row=a;defer{{w.row[0]=42;}}{call};w.row=[0];}}"
        );
        check_capabilities(&unknown, Some(ErrorCode::E0301));
        for (body, code) in [
            ("w.n", None),
            ("w.row[0]", Some(ErrorCode::E0301)),
            ("return w.n;let unused=w.row[0];", None),
        ] {
            let source = format!(
                "class V{{pub row:Array<i64>;pub n:i64;}}fn invoke(f:fn()->i64)->i64{{f()}}fn test(a:Array<i64>){{let w=new V([0],1);w.row=a;let f=||{{{body}}};defer{{w.row[0]=42;}}{call};w.row=[0];}}"
            );
            check_capabilities(&source, code);
        }
    }
}

#[test]
fn direct_callback_dispatch_shares_nested_writers() {
    for width in [1, 2, 4, 8, 16] {
        for depth in [4, 8, 16, 32] {
            let mut source = String::from(
                "fn invoke(f:fn()->i64)->i64{f()}fn test(a:Array<i64>){let mut value=0;let w0=||{value=1;};",
            );
            for i in 1..=depth {
                source.push_str(&format!(
                    "let w{i}=||{{{}}};",
                    format!("w{}();", i - 1).repeat(width)
                ));
            }
            source.push_str(&format!("w{depth}();let read=||a[0]+value;invoke(read);}}"));
            super::CLOSURE_COPIES.set(0);
            super::ACCESS_PEAK.set(0);
            check_capabilities(&source, None);
            let copies = super::CLOSURE_COPIES.get();
            let peak = super::ACCESS_PEAK.get();
            println!("direct writer depth={depth} width={width} copies={copies} peak={peak}");
            // Each distinct call site keeps an ordered context for a body
            // containing `width` calls. Bound contexts times body size,
            // independently of the exponentially many execution paths.
            assert!(copies <= 16 * depth * width * (width + 1));
            assert!(peak <= 64 * (depth + 1) * (width + 1) * (width + 1));
        }
    }
}

#[test]
fn function_pointer_arguments_preserve_readonly_dispatch() {
    for declaration in [
        "open class Base {pub open fn run(self,f:fn(i64)->i64)->i64{return f(1);}}",
        "interface Base {fn run(self,f:fn(i64)->i64)->i64;}",
    ] {
        for expression in ["f", "alias"] {
            for result in ["return b.run(CALL);", "let x=b.run(CALL);return x;"] {
                let source = format!(
                    "{declaration} fn dispatch(b:Base,f:fn(i64)->i64)->i64{{let alias=f;{}}}",
                    result.replace("CALL", expression)
                );
                let errors = errors(&source);
                assert!(errors.is_empty(), "{source}: {errors:?}");
            }
        }
    }
    for child in ["return f(1);", "return apply(f);", "return relay(f);"] {
        for expression in ["f", "alias"] {
            let source = format!(
                "fn apply(f:fn(i64)->i64)->i64{{f(1)}} fn relay(f:fn(i64)->i64)->i64{{apply(f)}} open class Base{{pub open fn run(self,f:fn(i64)->i64)->i64{{0}}}} class Child extends Base{{pub override fn run(self,f:fn(i64)->i64)->i64{{{child}}}}} fn dispatch(b:Base,f:fn(i64)->i64)->i64{{let alias=f;b.run({expression})}}"
            );
            let errors = errors(&source);
            assert!(errors.is_empty(), "{source}: {errors:?}");
        }
    }
    for expression in ["a", "alias"] {
        let source = format!(
            "open class Base{{pub open fn run(self,a:&mut Array<i64>){{a[0]=7;}}}} fn dispatch(b:Base,a:Array<i64>){{let alias=a;b.run(&mut {expression});}}"
        );
        let errors = errors(&source);
        assert!(
            errors.iter().any(|e| e.code == ErrorCode::E0301),
            "{source}: {errors:?}"
        );
    }
}

#[test]
fn interface_result_types_preserve_readonly_forwarding() {
    for (ty, value) in [
        ("i64", "3"),
        ("bool", "true"),
        ("String", "\"ok\""),
        ("Array<i64>", "[3]"),
    ] {
        for parents in ["", "Parent", "Parent,Marker", "Marker,Parent"] {
            for alias in [false, true] {
                for spawned in [false, true] {
                    let child = if parents.is_empty() {
                        String::new()
                    } else {
                        format!("interface Child extends {parents} {{}}")
                    };
                    let parameter = if parents.is_empty() {
                        "Parent"
                    } else {
                        "Child"
                    };
                    let receiver = if alias { "alias" } else { "p" };
                    let call = if spawned {
                        format!("let t=spawn {receiver}.read();println(t.join());")
                    } else {
                        format!("println({receiver}.read());")
                    };
                    let source = format!(
                        "interface Parent extends Sync{{fn read(self)->{ty};}} interface Marker{{}} {child} class Worker implements {parameter}{{pub fn read(self)->{ty}{{{value}}}}} fn widened(p:{parameter}){{println(1);let alias=p;{call}println(2);}} fn run(c:{parameter}){{widened(c);}} fn main(){{run(new Worker());}}"
                    );
                    check_interface_capabilities(&source, None);
                }
            }
        }
    }
    for (ty, value) in [("i64", "3"), ("bool", "true")] {
        for default in [false, true] {
            for spawned in [false, true] {
                let method = if default {
                    "fn read(self)->T{self.value()}".to_owned()
                } else {
                    "fn read(self)->T;".into()
                };
                let implementation = if default {
                    String::new()
                } else {
                    format!("pub fn read(self)->{ty}{{{value}}}")
                };
                let call = if spawned {
                    "let t=spawn p.read();println(t.join());"
                } else {
                    "println(p.read());"
                };
                let source = format!(
                    "interface Parent<T> extends Sync{{fn value(self)->T;{method}}}class Worker implements Parent<{ty}>{{pub fn value(self)->{ty}{{{value}}}{implementation}}}fn widened(p:Parent<{ty}>){{{call}}}fn run(c:Parent<{ty}>){{widened(c);}}fn main(){{run(new Worker());}}"
                );
                check_interface_capabilities(&source, None);
            }
        }
    }
    for result in ["self.row", "[7]"] {
        let source = format!(
            "interface Parent{{fn read(self)->Array<i64>;}}interface Child extends Parent{{}}class Worker implements Child{{pub row:Array<i64>;pub fn read(self)->Array<i64>{{{result}}}}}fn widened(p:Parent){{let value=p.read();value[0]=9;}}fn run(c:Child){{widened(c);}}"
        );
        let diagnostics = interface_errors(&source);
        assert_eq!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E0301),
            result == "self.row",
            "{source}: {diagnostics:?}"
        );
        if result != "self.row" {
            assert!(diagnostics.is_empty(), "{diagnostics:?}");
        }
    }
}

#[path = "interface_sync_tests.rs"]
mod interface_sync_tests;
