//! Body reporting uses the same capture, comparison and impact paths as effects.
use super::*;

#[test]
fn semantic_diff_body_shared_impact_scaling() {
    let (mut before, after) = captures(
        "fn f()->i64 { 1 } fn main() {}",
        "fn f()->i64 { 2 } fn main() {}",
    );
    let template = compare(&before, &after, false).unwrap().changes.remove(0);
    assert!(template.body_changed);
    for fanout in [false, true] {
        for n in [16usize, 64, 128] {
            before.baseline.callers.clear();
            let mut changes = Vec::new();
            for i in 0..n {
                let mut change = template.clone();
                change.symbol = format!("node{i:03}");
                changes.push(change);
                let callers = if fanout && i == 0 {
                    (1..n).map(|j| format!("node{j:03}")).collect()
                } else if !fanout && i + 1 < n {
                    [format!("node{:03}", i + 1)].into_iter().collect()
                } else {
                    Default::default()
                };
                before
                    .baseline
                    .callers
                    .insert(format!("node{i:03}"), callers);
            }
            let unions = impact::assign(&mut changes, &before, &after).unwrap();
            assert_eq!(unions, (n - 1) * n.div_ceil(64));
            let emitted: usize = changes.iter().map(|c| c.impacted_callers.len()).sum();
            assert_eq!(emitted, if fanout { n - 1 } else { n * (n - 1) / 2 });
            eprintln!(
                "body-impact fanout={fanout} n={n} word_unions={unions} emitted={emitted} inferred_bitset_bytes={}",
                n * n.div_ceil(64) * 8
            );
        }
    }
}

#[test]
fn semantic_diff_body_matrix() {
    for source in [
        "fn score(x:i64)->i64 { x*x+1 } fn total(n:i64)->i64 { let mut sum=0; for i in 0..n { sum=sum+score(i); } sum } fn main() { println(total(10)); }",
        "fn f()->i64 { return 1; } fn main() {}",
        "pub fn f()->i64 { 1 } fn main() {}",
        "fn f()->bool { 1==0 } fn main() {}",
        "fn f()->String { \"1\" } fn main() {}",
        "fn f()->i64 { let x=1; x } fn main() {}",
        "fn f(n:i64)->i64 { if n>0 { return f(n-1); } return 1; } fn main() {}",
        "fn f()->i64 { 1 } fn g()->i64 { f() } fn h()->i64 { f() } fn main() {}",
        "fn f()->i64 { 1 } fn g()->i64 { f()+f() } fn main() {}",
        "fn f<T>(x:T)->T { let n=1; return x; } fn main() { f(true); f(0); }",
        "class C { pub fn f(self)->i64 { 1 } } fn main() { let c=new C(); c.f(); }",
        "class C<T> { pub fn f(self,x:T)->T { let n=1; x } } fn main() { let c=new C<i64>(); c.f(0); }",
        "class C { pub init(self) { let n=1; } } fn main() { let c=new C(); }",
        "interface I { fn f(self)->i64 { 1 } } class C implements I {} fn main() {}",
        "fn main() { let f=|x:i64| x+1; f(0); }",
        "fn main() { let f=|x:i64| { let g=|y:i64| y+1; g(x) }; f(0); }",
        "@effects(no_io) fn f()->i64 { 1 } fn main() {}",
        "@pure @verified fn f()->i64 ensures result>=0 { 1 } fn main() {}",
        "fn untouched()->i64 { 99 } fn f()->i64 { 1 } fn after()->i64 { 88 } fn main() {}",
        "const N:i64=5; fn f()->i64 { N+1 } fn main() {}",
    ] {
        let target = source.replace('1', "2");
        let (before, after) = captures(source, &target);
        let r = compare(&before, &after, false).unwrap();
        assert_eq!(r.exit_code(), 0, "{source}: {r:?}");
        assert!(r.changes.iter().any(|c| c.body_changed), "{source}: {r:?}");
        for c in r.changes.iter().filter(|c| c.body_changed) {
            assert_eq!(wire(c)["result_change"], "not checked");
        }
        assert!(
            r.human(false).contains("Result change: not checked"),
            "{source}: {}",
            r.human(false)
        );
        assert!(r.human(true).contains("body changed"));
        assert!(
            !r.changes
                .iter()
                .any(|c| c.symbol.contains("untouched") || c.symbol.contains("after#"))
        );
        if source.contains("score") {
            assert_eq!(compare(&before, &after, true).unwrap().exit_code(), 0);
            let c = r
                .changes
                .iter()
                .find(|c| c.symbol.contains("score#"))
                .unwrap();
            assert_eq!(
                c.impacted_callers,
                ["main.wi::function::main#0", "main.wi::function::total#0"]
            );
            for text in [r.human(false), r.human(true)] {
                assert!(text.contains("total"));
                assert!(text.contains("main"));
            }
        }
    }
}

#[test]
fn semantic_diff_body_trivia_and_combined_edits() {
    let source = "fn f()->i64 { 1 } fn main() { f(); }";
    for target in [
        "// comment\nfn f () -> i64 { /* inner */ 1 } fn main() { f(); }",
        source,
    ] {
        assert!(report(source, target).changes.is_empty());
    }
    for target in [
        "fn g()->i64 { 2 } fn main() { g(); }",
        "fn f()->i64 { println(2); 2 } fn main() { f(); }",
        "fn f()->i64 { 1 } fn added()->i64 { 2 } fn main() { f(); }",
        "fn main() {}",
    ] {
        let r = report(source, target);
        assert_eq!(r.exit_code(), 0, "{r:?}");
        assert!(r.changes.iter().any(|c| c.body_changed), "{r:?}");
    }
    let r = report("const N:i64=1; fn main() {}", "const N:i64=2; fn main() {}");
    assert!(
        r.changes
            .iter()
            .any(|c| c.matching == MatchKind::SignatureChanged),
        "{r:?}"
    );
}

#[test]
fn semantic_diff_body_imports_and_v4() {
    let dir = repository();
    fs::write(dir.0.join("math.wi"), "pub fn score()->i64 { 1 }").unwrap();
    fs::write(
        dir.0.join("main.wi"),
        "import math; fn main() { println(math::score()); }",
    )
    .unwrap();
    git(&dir.0, &["add", "main.wi", "math.wi"]);
    git(&dir.0, &["commit", "-qm", "Imported body fixture"]);
    fs::write(dir.0.join("math.wi"), "pub fn score()->i64 { 2 }").unwrap();
    let opts = options(&dir.0);
    let report = verify(&opts).unwrap();
    assert_eq!(report.exit_code(), 0);
    let change = report.changes.iter().find(|c| c.body_changed).unwrap();
    assert_eq!(change.impacted_callers, ["main.wi::function::main#0"]);
    let report = contracts::verify(
        &opts,
        &contracts::Policy {
            protected_base: Some(git(&dir.0, &["rev-parse", "HEAD"]).trim().into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(report.exit_code(), 0, "{report:?}");
    assert!(
        report
            .human_summary()
            .contains("Result change: not checked")
    );
    let changes = &report.summary.effects.as_ref().unwrap().changes;
    assert!(
        changes
            .iter()
            .any(|c| c.body_changed && wire(c)["result_change"] == "not checked")
    );
}

#[test]
fn semantic_diff_body_static_initializer_coverage_is_explicit() {
    let report = report(
        "class C { pub static x:i64=1; } fn main() {}",
        "class C { pub static x:i64=2; } fn main() {}",
    );
    assert_eq!(report.exit_code(), 0, "{report:?}");
    assert!(
        report
            .human(false)
            .contains("Not checked: static field initializer expressions")
    );
    assert_eq!(
        wire(&report.summary)["unchecked"],
        json!(["static field initializer expressions"])
    );
}
