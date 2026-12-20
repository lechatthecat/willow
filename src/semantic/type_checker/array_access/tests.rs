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
        "let b = new Holder([0]); b.a = a;",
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
        "class Globals { pub static mut a: Array<i64> = []; } fn bad(a: Array<i64>) { Globals::a = a; }",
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
    let definitions = "class Holder { pub a: Array<i64>; pub fn inspect(self) -> i64 { self.a[0] } pub fn push(self) {} pub static fn inspect_static(h: Holder) { h.a.push(1); } } class Sink { pub init(self, h: Holder) {} } class Copier { pub fn extend(self, values: Array<i64>) {} } class Globals { pub static mut a: Array<i64> = []; } fn inspect(h: Holder) { h.a.push(1); } fn callback(f: fn() -> Array<i64>) { f(); } fn forward(a: &mut Array<i64>) {} fn scalar(x: &mut i64) {}";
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
            "let h = new Holder(a); inspect(h);",
            "inspect(h)",
            AccessReason::UnprovenCall,
        ),
        (
            "let h = new Holder(a); Holder::inspect_static(h);",
            "Holder::inspect_static(h)",
            AccessReason::UnprovenCall,
        ),
        (
            "let h = new Holder(a); let sink = new Sink(h);",
            "new Sink(h)",
            AccessReason::UnprovenCall,
        ),
        (
            "callback(|| a);",
            "callback(|| a)",
            AccessReason::UnprovenCall,
        ),
        (
            "let h = new Holder([0]); h.a = a;",
            "a;",
            AccessReason::Store,
        ),
        ("Globals::a = a;", "Globals::a = a", AccessReason::Store),
        ("let m = Mutex::new(a);", "a", AccessReason::Transfer),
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
            "a.sort_by(|x: i64, y: i64| x < y);",
            "a.sort_by(|x: i64, y: i64| x < y)",
            AccessReason::MutatingMethod("sort_by"),
        ),
    ]);
    for mode in ["", "&"] {
        for (body, operation, reason) in &cases {
            let program = format!("{definitions} fn test(a: {mode}Array<i64>) {{ {body} }}");
            let source = format!("import std::collections::Array; {program}");
            let errors = errors(&program);
            assert_eq!(errors.len(), 1, "{program}: {errors:?}");
            let diagnostic = &errors[0];
            let expected_code = match reason {
                AccessReason::Store | AccessReason::Transfer | AccessReason::UnprovenCall => {
                    ErrorCode::E2408
                }
                _ => ErrorCode::E0301,
            };
            assert_eq!(diagnostic.code, expected_code);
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
            "class G {{pub c:i64;pub fn write(self) {{self.c=3;}} pub fn change(self) {{{body}}}}} fn total(gs:Array<G>) {{gs[0].change();}} fn main(){{}}"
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
            let source = format!(
                "open class G {{pub c:i64;pub open fn cost(self)->i64 {{return self.c;}}}} class H extends G {{pub override fn cost(self)->i64 {{{body}}}}} fn total(gs:{mode}Array<G>)->i64 {{return gs[0].cost();}} fn main(){{let g=new G(3);g.c=2;}}"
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
            "class G<T>{pub c:T;pub fn set(self,x:T){self.c=x;}} fn read(a:Array<G<i64>>){a[0].set(2);} fn main(){}",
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
            "class G{pub c:i64;pub fn set(self){self.c=2;}} fn write(a:&mut Array<G>){a[0].set();} fn main(){let mut a=[new G(1)];write(&mut a);}",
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
            "class G{pub c:i64;pub fn set(self){self.c=2;}} fn write(a:Array<G>){let b=a;let g=b[0];g.set();} fn main(){}",
            true,
        ),
        (
            "recursive read",
            "class G{pub c:i64;pub fn cost(self,n:i64)->i64{if n==0{return self.c;}return self.cost(n-1);}} fn read(a:Array<G>)->i64{return a[0].cost(2);} fn main(){let g=new G(1);g.c=2;}",
            false,
        ),
        (
            "recursive write",
            "class G{pub c:i64;pub fn set(self,n:i64){if n==0{self.c=2;}else{self.set(n-1);}}} fn write(a:Array<G>){a[0].set(2);} fn main(){}",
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
            "class G{{pub c:i64;pub fn cost(self)->i64{{return self.c;}}pub fn change(self){{self.c=3;}}}} fn check(a:Array<G>,ch:Channel<G>){{{call}}} fn main(){{let g=new G(1);g.c=2;}}"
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
        let source = format!(
            "class G{{pub c:i64;pub fn cost(self)->i64{{return helper(self);}}}} fn helper(g:G)->i64{{{body}}} fn read(a:Array<G>)->i64{{return a[0].cost();}} fn main(){{let g=new G(1);g.c=2;}}"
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
        "class G{pub c:i64;pub fn change(self){self.c=9;}} fn check(a:Array<G>){a.freeze()[0].change();}fn main(){}",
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
                let source = format!(
                    "class G{{pub c:i64;pub fn cost(self)->i64{{return self.c;}}pub fn change(self)->i64{{self.c=3;return self.c;}}pub fn indirect(self)->i64{{{alias}return g.{operation}();}}}} fn read(a:{mode}Array<G>)->i64{{return a[0].indirect();}}fn main(){{let g=new G(1);g.c=2;}}"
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
fn array_method_effects_receiver_alias_shadow_and_rebind_fail_closed() {
    for body in [
        "let mut g=self;g=other;return g.cost();",
        "let mut g=self;while false{g.cost();g=other;}return 1;",
    ] {
        let source = format!(
            "class G{{pub c:i64;pub fn cost(self)->i64{{return self.c;}}pub fn indirect(self,other:G)->i64{{{body}}}}}fn read(a:Array<G>,g:G)->i64{{return a[0].indirect(g);}}fn main(){{let g=new G(1);g.c=2;}}"
        );
        assert!(!errors(&source).is_empty(), "{source}");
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
fn array_interface_dispatch_names_unsafe_implementation() {
    for body in [
        "self.n=1;1",
        "let f=|| {self.n=2;self.n}; f()",
        "self.n=other();self.n",
    ] {
        let source = format!(
            "fn other()->i64 {{1}} interface R {{fn read(self)->i64;}} class Bad implements R {{pub n:i64;pub fn read(self)->i64 {{{body}}}}} fn total(a:Array<R>)->i64 {{a[0].read()}}"
        );
        let diagnostics = interface_errors(&source);
        let diagnostic = diagnostics
            .iter()
            .find(|e| e.message.contains("interface dispatch"))
            .unwrap_or_else(|| panic!("{source}: {diagnostics:?}"));
        let rendered = format!("{diagnostic:?}");
        assert!(
            rendered.contains("Bad")
                && rendered.contains("FrozenArray")
                && !rendered.contains("copy-only"),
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
fn array_interface_dispatch_exposure_is_rejected() {
    for (declarations, body) in [
        (
            "class Sink {pub static mut value:i64=0;}",
            "Sink::value=self.n;1",
        ),
        ("class Sink {pub n:i64;}", "let x=new Sink(self.n);x.n"),
        ("fn worker(n:i64)->i64{n}", "let t=spawn worker(self.n);1"),
        ("", "let f=|| {self.n=2;};f();1"),
    ] {
        let source = format!(
            "{declarations} interface R {{fn read(self)->i64;}} class Bad implements R {{pub n:i64;pub fn read(self)->i64 {{{body}}}}} fn total(a:Array<R>)->i64 {{a[0].read()}}"
        );
        let diagnostics = interface_errors(&source);
        assert!(
            diagnostics
                .iter()
                .any(|e| e.message.contains("interface dispatch")),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn array_interface_dispatch_returned_storage_is_rejected() {
    let source = "interface R {fn leak(self)->Array<i64>;} class Bad implements R {pub data:Array<i64>;pub fn leak(self)->Array<i64>{self.data}} fn take(a:Array<R>)->Array<i64>{a[0].leak()}";
    let diagnostics = interface_errors(source);
    assert!(
        diagnostics
            .iter()
            .any(|e| e.message.contains("interface dispatch") && format!("{e:?}").contains("Bad")),
        "{diagnostics:?}"
    );
}

#[test]
fn array_interface_dispatch_inherited_span_keeps_unsafe_sibling() {
    let diagnostics = interface_errors(
        "interface R {fn read(self)->i64;} interface S extends R {} class Bad implements R {pub n:i64;pub fn read(self)->i64{self.n=1;1}} class Good implements S {pub fn read(self)->i64{2}} fn total(a:Array<R>)->i64{a[0].read()}",
    );
    assert!(
        diagnostics
            .iter()
            .any(|e| e.message.contains("interface dispatch") && format!("{e:?}").contains("Bad")),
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
    let source = "class Hold { pub seats:Array<i64>; } class Engine { pub holds:Array<Hold>; pub ids:Array<i64>; pub fn tick(self) {} pub fn hold(self,seats:Array<i64>) { self.tick(); self.holds.push(new Hold(seats)); self.ids.push(1); } }";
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
            "class Engine {{pub rows:Array<Array<i64>>;pub ids:Array<i64>;pub fn tick(self) {{}} pub fn add(self,xs:Array<i64>) {{self.tick();{store};self.ids.push(1);self.tick();}}}}"
        );
        let found = errors(&source);
        assert_eq!(found.len(), 1, "{source}: {found:?}");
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
                let source = format!(
                    "enum P{{Blob(Array<i64>)}} {interface} class S implements {implementation}{{pub rows:Array<P>;pub fn name(self)->String{{return \"s\";}}pub fn put(self,p:P){{{body}}}}}fn run(s:{target},xs:Array<P>){{println(s.name());for p in xs{{s.put(p);}}println(s.name());}}"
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
                    let start = full.find("s.put(p)").unwrap();
                    assert!((start..start + 8).contains(&span.start), "{d:?}");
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
            "class Engine{{pub rows:Array<Array<i64>>;pub ids:Array<i64>;pub fn tick(self){{}}pub fn add(self,xs:Array<i64>){{self.tick();self.rows[0]={value};self.ids.push(1);}}}}"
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
            found[0].message.contains("cannot mutate a read-only"),
            "{found:?}"
        );
    }
}

#[test]
fn array_aggregate_generic_fields_keep_instantiation_identity() {
    let declarations = "class Wrapped<T>{pub value:T;}class Writer{pub n:i64;pub fn len(self)->i64 {self.n=9;self.n}} fn safe(p:Wrapped<Array<i64>>)->i64 {p.value.len()} fn unsafe_read(p:Wrapped<Writer>)->i64 {p.value.len()}";
    for (element, call, valid) in [
        ("Array<i64>", "safe", true),
        ("Writer", "unsafe_read", false),
    ] {
        let source =
            format!("{declarations}fn run(xs:Array<Wrapped<{element}>>)->i64 {{{call}(xs[0])}}");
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
            for (helper, call) in [
                (String::new(), format!("{output}(a[0]);")),
                (
                    format!("fn show(x:Item) {{ {output}(x); }}"),
                    "show(a[0]);".to_owned(),
                ),
            ] {
                let source = format!(
                    r#"{imports} class Item {{pub n:i64; pub fn to_string(self)->String {{{write} "item"}}}} {helper} fn test(a:Array<Item>){{{call}}}"#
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
        "fn copy(xs:Array)->Array{let out:Array<i64>=[];out.push(xs[0]);return out;} enum Payload{Blob(Array<i64>)} class Cache{pub rows:Array<Payload>;pub fn put(self,p:Payload){self.rows.push(p);}} fn test(a:Array<Array<i64>>,c:Cache){c.put(Payload::Blob(copy(a[0])));} fn main(){test([[1]],new Cache([]));}",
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
            r#"class Item {{pub n:i64;pub fn to_string(self)->String {{self.n=2;"item"}}}}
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
            fn change(x:Item){{x.n=1;}} fn show(x:Item){{eprintln({expr});}}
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
        let change = if write { "self.n=2;" } else { "" };
        let source = format!(
            r#"import std::collections::Map;class Item{{pub n:i64;pub fn to_string(self)->String{{{change}"item"}}}}fn show(x:Map<i64,Item>){{println(x.get(1).unwrap());}}fn test(a:Array<Map<i64,Item>>){{show(a[0]);}}"#
        );
        let diagnostics = errors(&source);
        assert_eq!(
            diagnostics.len(),
            usize::from(write),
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
            r#"class Item{{pub n:i64;pub fn to_string(self)->String{{self.n=2;"item"}}}}fn id(x:Item)->Item{{x}}fn show(x:Item){{{body}}}fn test(a:Array<Item>){{show(a[0]);}}"#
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
            r#"class Item{{pub n:i64;pub fn to_string(self)->String{{self.n=2;"item"}}}}fn show(x:Item){{let y={value};println(y);}}fn test(a:Array<Item>){{show(a[0]);}}"#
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
    let diagnostics =
        check_imports("import std::collections as c;fn bad(a:Array<i64>){println(a.len());}");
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
            let source = format!(
                r#"class Item{{pub n:i64;pub fn change(self){{self.n=2;}}pub fn to_string(self)->String{{{change}"item"}}}}fn show(x:Item,z:Item){{let y={value};println(y);}}fn test(a:Array<Item>){{show(a[0],a[1]);}}"#
            );
            let ds = errors(&source);
            assert_eq!(
                ds.len(),
                usize::from(!change.is_empty()),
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
