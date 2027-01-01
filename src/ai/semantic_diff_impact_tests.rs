//! Caller identity, recursion, rendering, and shared graph work regressions.
use super::*;

fn check(before: &str, after: &str, symbol: &str, callers: &[&str], recursive: bool) {
    let r = report(before, after);
    assert_eq!(r.exit_code(), 0, "{r:?}");
    let change = r.changes.iter().find(|c| c.symbol == symbol).unwrap();
    assert_eq!(change.impacted_callers, callers, "{}", r.human(true));
    assert_eq!(wire(change)["recursive"], recursive, "{change:?}");
    let display = matching::human_name(symbol, &r.display_names);
    let text = r.human(true);
    let section = text.split_once(&format!("\n{display}: ")).unwrap().1;
    let line = section
        .lines()
        .find(|line| line.starts_with("  Impacted callers:"))
        .unwrap();
    assert_eq!(line.contains("(recursive)"), recursive, "{line}");
    if recursive {
        assert_eq!(line.matches(&format!("{display} (recursive)")).count(), 1);
    }
    assert!(!r.human(false).contains("::function::"));
    if callers.iter().any(|caller| *caller != symbol) {
        assert!(r.human(false).contains("also reaches:"));
    }
    let distinct: BTreeSet<_> = r.changes.iter().flat_map(|c| &c.impacted_callers).collect();
    assert_eq!(r.summary.impacted_callers, Some(distinct.len()));
}

#[test]
fn semantic_diff_impacted_callers_source_graphs() {
    let f = "main.wi::function::f#0";
    let g = "main.wi::function::g#0";
    let h = "main.wi::function::h#0";
    // Each row changes f's effects without changing its identity.
    for (label, body, rest, callers, recursive) in [
        ("isolated", "", "", vec![], false),
        ("plain", "", "fn g(n:i64) { f(n); }", vec![g], false),
        (
            "chain",
            "",
            "fn g(n:i64) { f(n); } fn h(n:i64) { g(n); }",
            vec![g, h],
            false,
        ),
        (
            "fanout",
            "",
            "fn g(n:i64) { f(n); } fn h(n:i64) { f(n); }",
            vec![g, h],
            false,
        ),
        (
            "duplicate calls",
            "",
            "fn g(n:i64) { f(n); f(n); }",
            vec![g],
            false,
        ),
        ("self", "if n > 0 { f(n-1); }", "", vec![f], true),
        (
            "repeated self",
            "if n > 0 { f(n-1); f(n-1); }",
            "",
            vec![f],
            true,
        ),
        (
            "self with caller",
            "if n > 0 { f(n-1); }",
            "fn g(n:i64) { f(n); }",
            vec![f, g],
            true,
        ),
        (
            "mutual",
            "if n > 0 { g(n-1); }",
            "fn g(n:i64) { f(n); }",
            vec![g],
            false,
        ),
        (
            "three node cycle",
            "if n > 0 { g(n-1); }",
            "fn g(n:i64) { h(n); } fn h(n:i64) { f(n); }",
            vec![g, h],
            false,
        ),
        (
            "direct and mutual",
            "if n > 0 { f(n-1); g(n-1); }",
            "fn g(n:i64) { f(n); }",
            vec![f, g],
            true,
        ),
        (
            "mutual with external caller",
            "if n > 0 { g(n-1); }",
            "fn g(n:i64) { f(n); } fn h(n:i64) { g(n); }",
            vec![g, h],
            false,
        ),
        (
            "other recursive caller",
            "",
            "fn g(n:i64) { if n > 0 { g(n-1); } f(n); }",
            vec![g],
            false,
        ),
        (
            "other cycle",
            "",
            "fn g(n:i64) { if n > 0 { h(n-1); } f(n); } fn h(n:i64) { g(n); }",
            vec![g, h],
            false,
        ),
    ] {
        let a = format!("fn f(n:i64) {{ {body} }} {rest} fn main() {{}}");
        let b = a.replacen("{", "{ println(n);", 1);
        eprintln!("caller perspective: {label}");
        check(&a, &b, f, &callers, recursive);
    }
}

#[test]
fn semantic_diff_impacted_callers_revision_boundaries() {
    let plain = "fn f(n:i64) {} fn g(n:i64) { f(n); } fn main() {}";
    let recursive = plain.replace("fn f(n:i64) {}", "fn f(n:i64) { if n > 0 { f(n-1); } }");
    let f = "main.wi::function::f#0";
    let g = "main.wi::function::g#0";
    // Added/removed self edges must be read from both sides.
    check(plain, &recursive, f, &[f, g], true);
    check(&recursive, plain, f, &[f, g], true);
    let isolated = "fn f(n:i64) { if n > 0 { f(n-1); } } fn main() {}";
    check("fn main() {}", isolated, f, &[f], true);
    check(isolated, "fn main() {}", f, &[f], true);
    // Rename aliases are one declaration, including in a cycle.
    check(
        &recursive,
        &recursive.replace("f(", "renamed("),
        f,
        &[f, g],
        true,
    );
    let mutual = "fn f(n:i64) { if n > 0 { g(n-1); } } fn g(n:i64) { f(n); } fn main() {}";
    check(mutual, &mutual.replace("f(", "renamed("), f, &[g], false);
    // A cycle created only by unioning revisions is not direct recursion.
    check(
        "fn f(n:i64) { g(n); } fn g(n:i64) {} fn main() {}",
        "fn f(n:i64) {} fn g(n:i64) { f(n); } fn main() {}",
        f,
        &[g],
        false,
    );
}

#[test]
fn semantic_diff_impacted_callers_methods_and_dispatch() {
    let method = "main.wi::method::Pos::eval#0";
    let caller = "main.wi::function::caller#0";
    for (openness, body, recursive) in [
        ("", "", false),
        ("open ", "", false),
        ("", "if n > 0 { self.eval(n-1); }", true),
        ("open ", "if n > 0 { self.eval(n-1); }", true),
    ] {
        let a = format!(
            "{openness}class Pos {{ pub {openness}fn eval(self,n:i64) {{ {body} }} }} fn caller(p:Pos) {{ p.eval(1); }} fn main() {{}}"
        );
        let b = a.replace("fn eval(self,n:i64) {", "fn eval(self,n:i64) { println(n);");
        let expected = if recursive {
            vec![caller, method]
        } else {
            vec![caller]
        };
        check(&a, &b, method, &expected, recursive);
    }
    let a = "class Pos { pub fn eval(self,n:i64) { if n > 0 { self.other(n-1); } } pub fn other(self,n:i64) { self.eval(n); } } fn main() {}";
    check(
        a,
        &a.replace("if n > 0", "println(n); if n > 0"),
        method,
        &["main.wi::method::Pos::other#0"],
        false,
    );
    let plain = "open class Pos { pub open fn eval(self,n:i64) {} } fn caller(p:Pos) { p.eval(1); } fn main() {}";
    let recursive = plain.replace(
        "fn eval(self,n:i64) {}",
        "fn eval(self,n:i64) { if n > 0 { self.eval(n-1); } }",
    );
    check(plain, &recursive, method, &[caller, method], true);
    check(&recursive, plain, method, &[caller, method], true);
}

#[test]
fn semantic_diff_impacted_callers_cold_and_retained_agree() {
    for body in [
        "",
        "if n > 0 { self.eval(n-1); }",
        "if n > 0 { self.other(n-1); }",
    ] {
        let a = format!(
            "open class Pos {{ pub open fn eval(self,n:i64) {{ {body} }} pub fn other(self,n:i64) {{ self.eval(n); }} }} fn caller(p:Pos) {{ p.eval(1); }} fn main() {{}}"
        );
        let b = a.replace("fn eval(self,n:i64) {", "fn eval(self,n:i64) { println(n);");
        let (base, retained) = captures(&a, &b);
        let (cold_base, cold) = captures_mode(&a, &b, false);
        let retained = compare(&base, &retained, false).unwrap();
        let cold = compare(&cold_base, &cold, false).unwrap();
        let callers = |r: &SemanticDiff| {
            r.changes
                .iter()
                .map(|c| (&c.symbol, &c.impacted_callers, c.recursive))
                .map(|v| wire(&v))
                .collect::<Vec<_>>()
        };
        assert_eq!(callers(&retained), callers(&cold), "{body}");
    }
}

#[test]
fn semantic_diff_impacted_callers_scaling_cycles() {
    let (mut a, b) = captures(
        "fn f() {} fn main() {}",
        "fn f() { println(1); } fn main() {}",
    );
    let template = report(
        "fn f() {} fn main() {}",
        "fn f() { println(1); } fn main() {}",
    )
    .changes
    .remove(0);
    for n in [16, 64, 128] {
        a.baseline.callers.clear();
        let mut changes = Vec::new();
        for i in 0..n {
            let mut c = template.clone();
            c.symbol = format!("node{i:03}");
            c.impacted_callers.clear();
            a.baseline.callers.insert(
                c.symbol.clone(),
                [c.symbol.clone(), format!("node{:03}", (i + 1) % n)]
                    .into_iter()
                    .collect(),
            );
            changes.push(c);
        }
        let unions = impact::assign(&mut changes, &a, &b).unwrap();
        assert_eq!(unions, 0, "one SCC needs no inter-component unions");
        assert_eq!(
            changes
                .iter()
                .map(|c| c.impacted_callers.len())
                .sum::<usize>(),
            n * n
        );
        for c in &changes {
            assert!(c.recursive);
            assert_eq!(
                c.impacted_callers
                    .iter()
                    .filter(|name| *name == &c.symbol)
                    .count(),
                1
            );
        }
        eprintln!("caller-cycle n={n} unions={unions} emitted={}", n * n);
    }
}

#[test]
fn semantic_diff_impacted_callers_interface_forwarding() {
    for (source, symbol) in [
        (
            "interface I { fn eval(self,n:i64) { if n>0 { self.eval(n-1); } } } class C implements I {} fn main() { let c=new C(); c.eval(2); }",
            "main.wi::method::I::eval#0",
        ),
        (
            "interface I { fn eval(self,n:i64); } class Child implements I { pub fn eval(self,n:i64) { if n>0 { let b:I=self; b.eval(n-1); } } } fn main() { let c=new Child(); c.eval(2); }",
            "main.wi::method::Child::eval#0",
        ),
        (
            "interface I<T> { fn eval(self,n:i64) { if n>0 { self.eval(n-1); } } } class C implements I<i64> {} fn main() { let c=new C(); c.eval(2); }",
            "main.wi::method::I::eval#0",
        ),
        (
            "interface I<T> { fn eval(self,n:i64); } class Child implements I<i64> { pub fn eval(self,n:i64) { if n>0 { let b:I<i64> = self; b.eval(n-1); } } } fn main() { let c=new Child(); c.eval(2); }",
            "main.wi::method::Child::eval#0",
        ),
    ] {
        let edited = source.replace("if n>0", "println(n); if n>0");
        let plain = source
            .replace("if n>0", "if false")
            .replace("self.eval(n-1);", "")
            .replace("b.eval(n-1);", "");
        let plain_edit = plain.replace("if false", "println(n); if false");
        for (a, b, recursive) in [
            (plain.as_str(), plain_edit.as_str(), false),
            (source, edited.as_str(), true),
            (plain.as_str(), source, true),
            (source, plain.as_str(), true),
        ] {
            let r = report(a, b);
            assert_eq!(r.exit_code(), 0, "{r:?}");
            let source_change = r
                .changes
                .iter()
                .find(|c| c.symbol == symbol)
                .unwrap_or_else(|| panic!("missing {symbol}: {a} -> {b}: {r:?}"));
            assert_eq!(
                wire(source_change)["recursive"],
                recursive,
                "{}",
                r.human(true)
            );
            let expected = if recursive {
                vec!["main.wi::function::main#0", symbol]
            } else {
                vec!["main.wi::function::main#0"]
            };
            assert_eq!(source_change.impacted_callers, expected);
            assert!(!source_change.forwarding);
            let text = r.human(true);
            assert_eq!(
                text.matches("(recursive)").count(),
                usize::from(recursive),
                "{text}"
            );
            for c in &r.changes {
                if c.forwarding {
                    assert!(!c.recursive);
                    assert!(
                        !c.impacted_callers.iter().any(|name| name == symbol),
                        "{c:?}"
                    );
                    let heading = format!(
                        "{} (forwarding summary):",
                        matching::human_name(&c.symbol, &r.display_names)
                    );
                    assert!(text.contains(&heading), "{text}");
                }
                assert!(
                    c.impacted_callers
                        .iter()
                        .all(|name| !name.contains("$dispatch$")
                            && !name.contains("::function::I::eval")
                            && !name.contains("::function::C::eval")),
                    "{c:?}"
                );
            }
        }
    }
}

#[test]
fn semantic_diff_impacted_callers_every_mutual_section() {
    for source in [
        "class Pos { pub fn eval(self,n:i64) { if n>0 { self.other(n-1); } } pub fn other(self,n:i64) { self.eval(n); } } fn main() {}",
        "interface Pos { fn eval(self,n:i64) { if n>0 { self.other(n-1); } } fn other(self,n:i64) { self.eval(n); } } class C implements Pos {} fn main() {}",
    ] {
        let r = report(source, &source.replace("if n>0", "println(n); if n>0"));
        assert_eq!(r.exit_code(), 0, "{r:?}");
        let text = r.human(true);
        assert!(!text.contains("(recursive)"), "{text}");
        for change in &r.changes {
            assert!(!change.recursive, "{change:?}");
            let method = if change.symbol.contains("::eval") {
                "main.wi::method::Pos::eval#0"
            } else if change.symbol.contains("::other") {
                "main.wi::method::Pos::other#0"
            } else {
                continue;
            };
            assert!(
                !change.impacted_callers.iter().any(|name| name == method),
                "{text}"
            );
            assert!(
                change
                    .impacted_callers
                    .iter()
                    .all(|name| name.starts_with("main.wi::method::Pos::")),
                "{text}"
            );
        }
    }
}

#[test]
fn semantic_diff_impacted_callers_default_reference_order() {
    let scratch = tree::Scratch::new().unwrap();
    let path = scratch.0.join("main.wi");
    let source = "interface Pos { fn eval(self,n:i64) { if n>0 { self.other(n-1); } } fn other(self,n:i64) { self.eval(n); } } class C implements Pos {} class D implements Pos {} fn main() {}";
    let capture = |source: &str| {
        fs::write(&path, source).unwrap();
        crate::compiler_db::revision::AnalysisRevision::default()
            .analyze_verification(
                crate::CompilerSession::new(
                    path.to_str().unwrap(),
                    "",
                    &crate::CompilerOptions::debug(),
                    None,
                ),
                &mut Diagnostics::default(),
            )
            .unwrap()
    };
    let mut before = capture(source);
    let mut after = capture(&source.replace("if n>0", "println(n); if n>0"));
    let mut expected = None;
    // Force both tie orders instead of depending on randomized map iteration.
    for source_first in [false, true] {
        for snapshot in [&mut before, &mut after] {
            snapshot.functions.sort_by_key(|f| {
                (
                    (f.synthetic_kind == crate::qualified_name::SyntheticKind::InterfaceDefault)
                        != source_first,
                    f.id.clone(),
                )
            });
        }
        fs::write(&path, source).unwrap();
        let base = Capture::from_snapshot(&before, vec![]).unwrap();
        fs::write(&path, source.replace("if n>0", "println(n); if n>0")).unwrap();
        let cold = Capture::from_snapshot(&after, vec![]).unwrap();
        let retained = base.update(&after, &[], &[], &[], vec![]).unwrap();
        for target in [&cold, &retained] {
            let report = compare(&base, target, false).unwrap();
            assert_eq!(report.exit_code(), 0);
            assert!(report.changes.iter().all(|c| !c.recursive));
            assert!(!report.human(true).contains("(recursive)"));
            let actual = wire(&report);
            if let Some(expected) = &expected {
                assert_eq!(&actual, expected);
            }
            expected = Some(actual);
        }
    }
}

#[test]
fn semantic_diff_generic_default_effect_boundary_matches_cold() {
    let plain = "interface I<T> { fn eval(self,n:i64) {} } class C implements I<i64> {} fn main() { let c=new C(); c.eval(2); }";
    for (body, effect) in [
        ("println(n);", "may-io"),
        ("let xs = [n];", "may-allocate"),
        ("if n>0 { self.eval(n-1); }", "may-panic"),
    ] {
        let edited = plain.replace(
            "fn eval(self,n:i64) {}",
            &format!("fn eval(self,n:i64) {{ {body} }}"),
        );
        for (a, b, direction) in [
            (plain, edited.as_str(), "added"),
            (edited.as_str(), plain, "removed"),
        ] {
            let (base, retained) = captures(a, b);
            let (cold_base, cold) = captures_mode(a, b, false);
            let retained = compare(&base, &retained, false).unwrap();
            let cold = compare(&cold_base, &cold, false).unwrap();
            assert_eq!(retained.exit_code(), 0, "{retained:?}");
            assert_eq!(wire(&retained), wire(&cold), "{body}: {a} -> {b}");
            assert!(retained.changes.iter().map(wire).any(|change| {
                change["effects"][direction]
                    .as_array()
                    .is_some_and(|effects| effects.iter().any(|value| value == effect))
            }));
        }
    }
}

#[test]
fn semantic_diff_generic_default_shared_copies_scale() {
    for size in [8, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let entry = Path::new("main.wi");
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some(entry.into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let mut source = "interface I<T> { fn eval(self,n:i64) {} } fn main() {}".to_owned();
        for i in 0..size {
            source.push_str(&format!(" class C{i} implements I<i64> {{}}"));
        }
        fs::write(scratch.0.join(entry), &source).unwrap();
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        let before = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        fs::write(
            scratch.0.join(entry),
            source.replace(
                "fn eval(self,n:i64) {}",
                "fn eval(self,n:i64) { println(n); }",
            ),
        )
        .unwrap();
        let after = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        let functions = revision.incremental_stats["snapshot_functions_rebuilt"]
            .as_u64()
            .unwrap();
        let symbols = revision.incremental_stats["snapshot_symbols_rebuilt"]
            .as_u64()
            .unwrap();
        println!(
            "generic default copies={size} captured_functions={functions} captured_symbols={symbols}"
        );
        assert!(functions <= 2 * size + 8, "{functions}");
        assert!(symbols <= 3 * size + 8, "{symbols}");
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            entry,
        )
        .unwrap();
        assert_eq!(
            wire(&compare(&before, &after, false).unwrap()),
            wire(&compare(&before, &cold, false).unwrap()),
            "copies={size}"
        );
    }
}

#[test]
fn semantic_diff_impacted_callers_shared_forwarding_chain_work() {
    let (template, after) = captures("fn f() {} fn main() {}", "fn main() {}");
    let change = report(
        "fn f() {} fn main() {}",
        "fn f() { println(1); } fn main() {}",
    )
    .changes
    .remove(0);
    for n in [16usize, 64, 128] {
        let mut before = template.clone();
        before.baseline.callers.clear();
        let mut changes = Vec::new();
        for i in 0..n {
            let body = format!("body{i:03}");
            let forward = format!("forward{i:03}");
            let fact = before.baseline.facts["main.wi::function::f#0"].clone();
            before.baseline.facts.insert(body.clone(), fact.clone());
            let mut forwarding_fact = (*fact).clone();
            forwarding_fact.signature = None;
            before
                .baseline
                .facts
                .insert(forward.clone(), Arc::new(forwarding_fact));
            before
                .kinds
                .insert(body.clone(), SymbolKind::Function.into());
            before
                .kinds
                .insert(forward.clone(), SymbolKind::Function.into());
            before.baseline.callers.insert(
                body.clone(),
                [format!("forward{:03}", n - 1)].into_iter().collect(),
            );
            before.baseline.callers.insert(
                forward.clone(),
                if i == 0 {
                    (0..n).map(|j| format!("body{j:03}")).collect()
                } else {
                    [format!("forward{:03}", i - 1)].into_iter().collect()
                },
            );
            for symbol in [body, forward] {
                let mut c = change.clone();
                c.symbol = symbol;
                c.impacted_callers.clear();
                changes.push(c);
            }
        }
        let unions = impact::assign(&mut changes, &before, &after).unwrap();
        // Two bounded forwarder propagations. Ordinary caller reachability is
        // one SCC and requires zero unions; no per-body chain walk is added.
        assert_eq!(unions, 2 * (2 * n - 1) * (2 * n).div_ceil(64));
        for c in &changes {
            assert_eq!(c.recursive, !c.forwarding);
            assert_eq!(c.impacted_callers.len(), if c.forwarding { 0 } else { n });
        }
        eprintln!(
            "forward-chain n={n} all_word_unions={unions} emitted={}",
            n * n
        );
    }
}
