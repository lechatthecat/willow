use super::*;

fn errors(source: &str) -> Vec<Diagnostic> {
    let source = format!("import std::collections::Array; {source}");
    let (program, errors) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap()).parse();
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
    let definitions = "class Holder { pub a: Array<i64>; pub fn inspect(self) -> i64 { self.a[0] } pub fn push(self) {} pub static fn inspect_static(h: Holder) {} } class Sink { pub init(self, h: Holder) {} } class Copier { pub fn extend(self, values: Array<i64>) {} } class Globals { pub static mut a: Array<i64> = []; } fn inspect(h: Holder) {} fn callback(f: fn() -> Array<i64>) {} fn forward(a: &mut Array<i64>) {} fn scalar(x: &mut i64) {}";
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
        "let g=self;{let g=other;g.cost();}return g.cost();",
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
