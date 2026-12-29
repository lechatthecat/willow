//! Task-boundary safety: rejected sharing and supported ownership patterns.
use crate::diagnostics::label::LabelKind;
use crate::diagnostics::{Diagnostic, ErrorCode, Severity};

const DECLARATIONS: &str = r#"
import std::collections::Array;
class Cell { pub n: i64; pub fn set(&mut self, n: i64) { self.n = n; } }
class Holder { pub cell: Cell; pub fn change(&mut self) { self.cell.set(1); } }
class Immutable { pub n: i64; }
fn array(xs: Array<i64>) { let observed = xs[0]; }
fn locked(m: Mutex<Cell>) { lock m as c { c.set(1); } }
fn receive(ch: Channel<Cell>) { let c = ch.recv(); c.set(1); }
fn read(c: Immutable) -> i64 { return c.n; }
fn local() { let mut c = new Cell(0); c.set(1); }
fn pair(a: Cell, b: Cell) { println(a.n + b.n); }
fn observe(c: Cell) { println(c.n); }
"#;

fn check(body: &str) -> (String, Vec<Diagnostic>) {
    let source = format!("{DECLARATIONS}\nfn main() {{ {body} }}");
    let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let mut checker = super::TypeChecker::new();
    checker.set_enforce_send_sync(true);
    crate::register_prelude(&mut checker).unwrap();
    checker.check_program(&program);
    let errors = checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    (source, errors)
}

#[test]
fn shared_access_rejects_with_boundary_witnesses() {
    // Each case identifies the earlier ownership boundary, not just an error code.
    for (name, body, code, boundary) in [
        (
            "two writers",
            "let mut c = new Cell(0); let a = spawn c.set(1); let b = spawn c.set(1); a.join(); b.join();",
            ErrorCode::E2408,
            "c",
        ),
        (
            "writer and parent reader",
            "let mut c = new Cell(0); let a = spawn c.set(1); println(c.n); a.join();",
            ErrorCode::E2408,
            "c",
        ),
        (
            "writer and parent writer",
            "let mut c = new Cell(0); let a = spawn c.set(1); c.set(2); a.join();",
            ErrorCode::E2408,
            "c",
        ),
        (
            "capture alias",
            "let mut c = new Cell(0); let alias = c; let a = spawn c.set(1); alias.set(2); a.join();",
            ErrorCode::E2408,
            "c",
        ),
        (
            "shared field",
            "let mut h = new Holder(new Cell(0)); let a = spawn h.change(); h.cell.set(2); a.join();",
            ErrorCode::E2408,
            "h",
        ),
        (
            "field alias",
            "let mut h = new Holder(new Cell(0)); let alias = h.cell; let a = spawn h.change(); alias.set(2); a.join();",
            ErrorCode::E2408,
            "h",
        ),
        (
            "array writer",
            "let xs = [0]; let a = spawn array(xs); xs[0] = 2; a.join();",
            ErrorCode::E2408,
            "xs",
        ),
        (
            "channel writer",
            "let ch: Channel<Cell> = Channel::new(); let a = spawn receive(ch); let mut c = new Cell(0); ch.send(c); c.set(2); a.join();",
            ErrorCode::E2408,
            "c",
        ),
        (
            "channel reader",
            "let ch: Channel<Cell> = Channel::new(); let mut c = new Cell(0); ch.send(c); println(c.n);",
            ErrorCode::E2408,
            "c",
        ),
        (
            "channel alias",
            "let ch: Channel<Cell> = Channel::new(); let mut c = new Cell(0); let alias = c; ch.send(c); alias.set(2);",
            ErrorCode::E2408,
            "c",
        ),
        (
            "channel nested alias",
            "let ch: Channel<Holder> = Channel::new(); let mut h = new Holder(new Cell(0)); let alias = h.cell; ch.send(h); alias.set(2);",
            ErrorCode::E2408,
            "h",
        ),
        (
            "two channel transfers",
            "let ch: Channel<Cell> = Channel::new(); let mut c = new Cell(0); ch.send(c); ch.send(c);",
            ErrorCode::E2408,
            "c",
        ),
        (
            "mutex old alias",
            "let mut c = new Cell(0); let m = Mutex::new(c); let a = spawn locked(m); c.set(2); a.join();",
            ErrorCode::E2408,
            "c",
        ),
    ] {
        let (source, errors) = check(body);
        let diagnostic = errors
            .iter()
            .find(|d| {
                d.code == code
                    && d.labels.iter().any(|l| {
                        l.kind == LabelKind::Secondary && l.message.contains("ownership boundary")
                    })
            })
            .unwrap_or_else(|| panic!("{name}: no boundary witness: {errors:?}"));
        let witness = diagnostic
            .labels
            .iter()
            .find(|l| l.kind == LabelKind::Secondary && l.message.contains("ownership boundary"))
            .unwrap();
        assert_eq!(
            &source[witness.span.start..witness.span.end],
            boundary,
            "{name}"
        );
        assert!(
            witness.span.start < diagnostic.primary_span().unwrap().start,
            "{name}"
        );
    }
}

#[test]
fn shared_access_accepts_safe_patterns() {
    for (name, body) in [
        (
            "mutex writers",
            "let m = Mutex::new(new Cell(0)); let a = spawn locked(m); let b = spawn locked(m); a.join(); b.join();",
        ),
        (
            "channel transfer",
            "let ch: Channel<Cell> = Channel::new(); let a = spawn receive(ch); ch.send(new Cell(0)); a.join();",
        ),
        (
            "immutable sharing",
            "let c = new Immutable(7); let a = spawn read(c); let b = spawn read(c); println(a.join() + b.join());",
        ),
        (
            "independent task locals",
            "let a = spawn local(); let b = spawn local(); a.join(); b.join();",
        ),
        (
            "sequential loan",
            "let mut c = new Cell(0); (spawn c.set(1)).join(); c.set(2); (spawn c.set(1)).join();",
        ),
        (
            "alias after join",
            "let mut c = new Cell(0); let alias = c; let a = spawn c.set(1); a.join(); alias.set(2);",
        ),
        (
            "independent objects",
            "let mut x = new Cell(0); let mut y = new Cell(0); let a = spawn x.set(1); let b = spawn y.set(1); a.join(); b.join();",
        ),
        (
            "channel receive owns",
            "let ch: Channel<Cell> = Channel::new(); ch.send(new Cell(0)); let c = ch.recv(); c.set(2); let m = Mutex::new(c); (spawn locked(m)).join();",
        ),
        (
            "field after join",
            "let mut h = new Holder(new Cell(0)); (spawn h.change()).join(); h.cell.set(2);",
        ),
        (
            "local mutation",
            "let mut c = new Cell(0); c.set(2); println(c.n);",
        ),
        (
            "scalar copied from lock",
            "let m = Mutex::new(new Cell(0)); let mut n = 0; lock m as c { c.set(2); n = c.n; } println(n);",
        ),
        (
            "array after join",
            "let xs = [0]; (spawn array(xs)).join(); xs[0] = 2;",
        ),
    ] {
        let (_, errors) = check(body);
        assert!(errors.is_empty(), "{name}: {errors:?}");
    }
}

#[test]
fn shared_access_witness_distinguishes_arguments_of_one_task() {
    for used in ["left", "right"] {
        let (source, errors) = check(&format!(
            "let mut left = new Cell(0); let mut right = new Cell(0); let t = spawn pair(left, right); {used}.set(3); t.join();"
        ));
        let diagnostic = errors.iter().find(|d| d.code == ErrorCode::E2408).unwrap();
        let origin = diagnostic
            .labels
            .iter()
            .find(|l| l.message.contains("ownership boundary"))
            .unwrap();
        assert_eq!(
            &source[origin.span.start..origin.span.end],
            used,
            "{diagnostic:?}"
        );
    }
}

#[test]
fn shared_access_independent_scaling_dimensions() {
    use super::transfer_ownership::TOTAL_COUNTS;
    for shape in [
        "objects",
        "escape_edges",
        "tasks",
        "alias_chain",
        "alias_fanout",
        "conflicts",
    ] {
        for n in [16, 64, 256] {
            let mut body = String::from("let mut c0 = new Cell(0); let mut owned = new Cell(0);");
            for i in 0..n {
                match shape {
                    "objects" => body.push_str(&format!("let mut object{i} = new Cell(0);")),
                    "escape_edges" => body.push_str("observe(c0);"),
                    "tasks" => body.push_str("(spawn owned.set(1)).join();"),
                    "alias_chain" => body.push_str(&format!("let c{} = c{i};", i + 1)),
                    "alias_fanout" => body.push_str(&format!("let a{i} = c0;")),
                    _ => body.push_str(&format!(
                        "let mut v{i} = new Cell(0); let t{i} = spawn v{i}.set(1); v{i}.set(2); t{i}.join();"
                    )),
                }
            }
            body.push_str("(spawn owned.set(1)).join();");
            TOTAL_COUNTS.with(|c| c.set((0, 0, 0)));
            let (_, errors) = check(&body);
            if shape == "conflicts" {
                assert_eq!(errors.len(), n);
                assert!(errors.iter().all(|d| {
                    d.labels
                        .iter()
                        .any(|l| l.message.contains("ownership boundary"))
                }));
            } else {
                assert!(errors.is_empty(), "{shape}: {errors:?}");
            }
            let (events, nodes, roots) = TOTAL_COUNTS.with(|c| c.get());
            eprintln!(
                "shared access {shape} n={n}: events={events} nodes={nodes} root_steps={roots} diagnostics={}",
                errors.len()
            );
            assert!(events <= 60 * n + 500, "{shape}: {events}");
            assert!(nodes <= 12 * n + 100, "{shape}: {nodes}");
            assert!(roots <= 30 * n + 200, "{shape}: {roots}");
        }
    }
}
