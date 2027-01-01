use super::*;

fn report(base: &str, target: &str) -> SemanticDiff {
    let (a, b) = super::super::tests::captures(base, target);
    let mut report = compare(&a, &b, true).unwrap();
    report.human_locations = locations::HumanLocations::new(
        &report,
        &[("main.wi".into(), base.as_bytes().to_vec())].into(),
        &[("main.wi".into(), target.as_bytes().to_vec())].into(),
    );
    report
}

fn assert_clean(text: &str) {
    for internal in [
        "io-operation:",
        "io-callee:",
        "::function::",
        "exact",
        "digest",
    ] {
        assert!(!text.contains(internal), "{internal}: {text}");
    }
}

#[test]
fn semantic_diff_text_direct_propagated_and_reduced() {
    let base = "fn score(x:i64)->i64 { x*x+1 }\nfn total(n:i64)->i64 { score(n) }\nfn main() { total(10); }";
    let target = base.replace("x*x+1", "println(x); x*x+1");
    for (a, b, action) in [
        (base, target.as_str(), "now may:"),
        (target.as_str(), base, "no longer may:"),
    ] {
        let report = report(a, b);
        let json = serde_json::to_string(&report).unwrap();
        let text = report.human(false);
        assert_clean(&text);
        assert!(
            text.contains(&format!(
                "score (main.wi:1:24-31) {action} write to the console (println), block"
            )),
            "{text}"
        );
        assert_eq!(text.matches("write to the console").count(), 1, "{text}");
        assert!(text.contains("also reaches: main, total"), "{text}");
        assert_eq!(
            text.matches(" now may:").count() + text.matches(" no longer may:").count(),
            1,
            "{text}"
        );
        assert_eq!(serde_json::to_string(&report).unwrap(), json);
        let full = report.human(true);
        for evidence in [
            "io-operation:console:println",
            "::function::",
            "exact",
            "Impacted callers:",
            "cause:",
        ] {
            assert!(full.contains(evidence), "{full}");
        }
    }
}

#[test]
fn semantic_diff_text_retains_caller_only_facts_and_shared_roots() {
    let mut r = report(
        "fn score() {} fn total() { score(); } fn main() { total(); }",
        "fn score() { println(1); } fn total() { score(); } fn main() { total(); }",
    );
    let total = r
        .changes
        .iter_mut()
        .find(|c| c.symbol.contains("::total#"))
        .unwrap();
    total
        .effects
        .as_mut()
        .unwrap()
        .added
        .extend(["may-panic".into(), "may-io:net".into()]);
    let text = r.human(false);
    assert!(text.contains("now may: use the network, panic"), "{text}");
    assert_eq!(text.matches("write to the console").count(), 1);
    assert_clean(&text);
    // Two edited roots reaching one caller do not duplicate its presentation.
    let mut extra = r.changes.iter().find(|c| c.body_changed).unwrap().clone();
    extra.symbol = "main.wi::function::other#0".into();
    extra.effects.as_mut().unwrap().added = vec!["may-io:net".into()];
    r.changes.push(extra);
    let text = r.human(false);
    assert_eq!(text.matches("use the network").count(), 1, "{text}");
    assert_eq!(
        r.human(false).matches("also reaches: main, total").count(),
        2
    );
}

#[test]
fn semantic_diff_text_effect_specificity_and_resource_matrix() {
    let strings = |values: &[&str]| values.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    for (effects, expected) in [
        (vec!["may-io"], "perform I/O"),
        (vec!["may-io", "may-io:console"], "use the console"),
        (
            vec![
                "may-io",
                "may-io:console",
                "io-operation:console:println",
                "io-operation:console:print",
            ],
            "write to the console (print, println)",
        ),
        (
            vec![
                "may-io",
                "may-io:fs-read",
                "io-operation:fs-read:fs::read_to_string resource=\"a:b\"",
            ],
            "read files (fs::read_to_string resource=\"a:b\")",
        ),
        (
            vec!["may-io:net", "may-io:process"],
            "use the network, interact with processes",
        ),
        (vec!["io-callee:main.wi::function::f#0"], ""),
        (
            vec!["may-block", "may-suspend", "may-panic"],
            "block, panic, suspend",
        ),
    ] {
        let f = Facts::new(&strings(&effects));
        assert_eq!(f.remaining(None), expected);
    }
    let parent = Facts::new(&strings(&[
        "may-io",
        "may-io:console",
        "io-operation:console:println",
    ]));
    assert_eq!(
        Facts::new(&strings(&["may-io", "may-io:console"])).remaining(Some(&parent)),
        ""
    );
    assert_eq!(
        Facts::new(&strings(&["may-io:net"])).remaining(Some(&parent)),
        "use the network"
    );
}

#[test]
fn semantic_diff_text_names_files_classes_and_aliases() {
    let keys = [
        "a.wi::function::score#0",
        "b.wi::function::score#0",
        "a.wi::method::C::f#0",
        "a.wi::method::D::f#0",
        "a.wi::function::main#0",
        "a.wi::function::score",
    ];
    let names = Names::new(&[], keys.into_iter(), &Default::default(), &[]);
    for (key, expected) in keys.into_iter().zip([
        "a.wi: score",
        "b.wi: score",
        "C::f",
        "D::f",
        "main",
        "a.wi: score",
    ]) {
        assert_eq!(names.get(key), expected);
    }
}

#[test]
fn semantic_diff_text_source_controls_recursion_and_contracts() {
    let cases = [
        (
            "fn f() {} fn main() {}",
            "fn f() {} fn main() {}",
            "policy violations: 0",
        ),
        (
            "fn f(n:i64) { if n>0 { f(n-1); } } fn main() { f(2); }",
            "fn f(n:i64) { println(n); if n>0 { f(n-1); } } fn main() { f(2); }",
            "recursive",
        ),
        (
            "@effects(no_io) fn f() {} fn main() {}",
            "fn f() {} fn main() {}",
            "Contract removed: no_io -> none",
        ),
        (
            "@effects(no_wait) fn f() {} fn main() {}",
            "@effects(no_block) fn f() {} fn main() {}",
            "Contract weakened: no_wait -> no_block",
        ),
        (
            "@effects(no_io) fn f() {} fn main() {}",
            "@effects(no_io) fn f() { println(1); } fn main() {}",
            "Contract violations: base",
        ),
        (
            "fn before() {} fn f()->i64 { 1 } fn after() {} fn main() {}",
            "fn before() {} fn f()->i64 { 2 } fn after() {} fn main() {}",
            "Result change: not checked",
        ),
        (
            "class C { pub fn f(self) {} } fn main() {}",
            "class C { pub fn f(self) { println(1); } } fn main() {}",
            "write to the console (println)",
        ),
        (
            "fn f<T>(x:T) {} fn main() { f(1); f(true); }",
            "fn f<T>(x:T) { println(1); } fn main() { f(1); f(true); }",
            "write to the console (println)",
        ),
    ];
    for (a, b, expected) in cases {
        let text = report(a, b).human(false);
        assert_clean(&text);
        assert!(text.contains(expected), "{expected}: {text}");
        assert!(text.contains("Not checked: static field initializer expressions"));
        assert!(!text.contains("before"));
        assert!(!text.contains("after"));
    }
    let text = SemanticDiff::incomplete("missing-source: main.wi::function::f".into()).human(false);
    assert!(text.contains("Incomplete: missing-source: main.wi: f"));
    assert_clean(&text);
}

#[test]
fn semantic_diff_text_grouping_work_depth_and_fanout() {
    let template = report(
        "fn f() {} fn main() {}",
        "fn f() { println(1); } fn main() {}",
    )
    .changes
    .remove(0);
    for depth in [1, 16, 64] {
        for fanout in [1, 16, 64] {
            let count = 1 + depth * fanout;
            let mut changes = vec![template.clone(); count];
            for (i, c) in changes.iter_mut().enumerate() {
                c.symbol = format!("main.wi::function::node{i}#0");
                c.body_changed = i == 0;
                c.impacted_callers.clear();
                // Input cause-chain depth must not induce a graph walk.
                for cause in &mut c.cause {
                    cause.chain = vec!["node".into(); depth];
                }
            }
            changes[0].impacted_callers = changes[1..].iter().map(|c| c.symbol.clone()).collect();
            let names = Names::new(&changes, std::iter::empty(), &Default::default(), &[]);
            let plan = Plan::new(&changes, &names);
            assert_eq!(plan.visits, (count * 2, count - 1));
            assert_eq!(plan.owner.len(), count - 1);
            assert_eq!(plan.children.iter().map(Vec::len).sum::<usize>(), count - 1);
            assert_eq!(plan.roots, [0]);
            let text = super::changes(&changes, &names, &Default::default());
            assert_eq!(text.matches("write to the console").count(), 1);
            eprintln!(
                "summary depth={depth} fanout={fanout} changes={count} change_visits={} caller_visits={} retained_indices={} output_bytes={}",
                plan.visits.0,
                plan.visits.1,
                plan.owner.len()
                    + plan.children.iter().map(Vec::len).sum::<usize>()
                    + plan.roots.len(),
                text.len()
            );
        }
    }
}

#[test]
fn semantic_diff_text_nested_source_names() {
    for (source, expected) in [
        (
            "main.wi::function::f<Map<a::A, b::B>>#0",
            "f<Map<a::A, b::B>>",
        ),
        (
            "main.wi::function::f<Map<b::B, a::A>>#0",
            "f<Map<b::B, a::A>>",
        ),
        (
            "main.wi::function::<lambda I::$default$f@59:106>",
            "<lambda in I::f> (source offset 59:106)",
        ),
        (
            "main.wi::function::<lambda I::$default$f@77:88>",
            "<lambda in I::f> (source offset 77:88)",
        ),
        ("main.wi::method::C<Map<a::A, b::B>>::f#0", "f"),
        ("main.wi::method::C<Map<b::B, a::A>>::f#0", "f"),
        (
            "main.wi::function::f<fn(a::A)->b::B>#0",
            "f<fn(a::A)->b::B>",
        ),
    ] {
        let names = Names::new(&[], std::iter::once(source), &Default::default(), &[]);
        assert_eq!(names.get(source), expected);
    }
}

#[test]
fn semantic_diff_text_method_forwarders_share_source_presentation() {
    let base = "class C { pub fn f(self) {} } class D { pub fn f(self) {} } fn main() { let c=new C(); let d=new D(); c.f(); d.f(); }";
    let target = base.replace("f(self) {}", "f(self) { println(1); }");
    let text = report(base, &target).human(false);
    assert!(text.contains("C::f (main.wi:"), "{text}");
    assert!(text.contains("D::f (main.wi:"), "{text}");
    assert_eq!(text.matches("write to the console").count(), 2, "{text}");
    assert!(!text.contains("call targets or analysis changed"), "{text}");
    assert_clean(&text);
}

#[test]
fn semantic_diff_text_inherited_forwarders_use_captured_source() {
    let base =
        "interface I { fn f(self) {} } class C implements I {} fn main() { let c=new C(); c.f(); }";
    let target = base.replace("f(self) {}", "f(self) { println(1); }");
    let text = report(base, &target).human(false);
    assert_eq!(text.matches("write to the console").count(), 1, "{text}");
    assert_eq!(text.matches("Result change:").count(), 1, "{text}");
    assert!(!text.contains("call targets or analysis changed"), "{text}");
    assert_clean(&text);
}

#[test]
fn semantic_diff_text_many_edited_roots_keep_one_owner_per_caller() {
    let template = report(
        "fn f() {} fn main() {}",
        "fn f() { println(1); } fn main() {}",
    )
    .changes
    .remove(0);
    for count in [8, 32, 128] {
        let mut changes = vec![template.clone(); count];
        for (i, c) in changes.iter_mut().enumerate() {
            c.symbol = format!("main.wi::function::f{i}#0");
            c.impacted_callers = (i + 1..count)
                .map(|j| format!("main.wi::function::f{j}#0"))
                .collect();
        }
        let names = Names::new(&changes, std::iter::empty(), &Default::default(), &[]);
        let plan = Plan::new(&changes, &names);
        assert_eq!(plan.visits, (2 * count, count * (count - 1) / 2));
        assert_eq!(plan.owner.len(), count - 1);
        assert_eq!(plan.roots.len(), count);
        assert!(plan.children.iter().all(Vec::is_empty));
        eprintln!(
            "summary edited_roots={count} change_visits={} caller_visits={} retained_owners={}",
            plan.visits.0,
            plan.visits.1,
            plan.owner.len()
        );
    }
}

#[test]
fn semantic_diff_text_mixed_effect_locations_keep_revision_sides() {
    let base = "fn main() { println(1); }";
    let target = "\n\nfn main() { println(1); }";
    let mut r = report("fn main() {}", base);
    let c = &mut r.changes[0];
    let template = c.cause[0].clone();
    c.cause.clear();
    for (side, source) in [(Side::Base, base), (Side::Target, target)] {
        let mut cause = template.clone();
        cause.side = Some(side);
        cause.effect = vec![
            if side == Side::Target {
                "may-allocate"
            } else {
                "may-io:console"
            }
            .into(),
        ];
        let start = source.find("println").unwrap();
        let loc = cause.location.as_mut().unwrap();
        loc.start = start;
        loc.end = start + 7;
        c.cause.push(cause);
    }
    let effects = c.effects.as_mut().unwrap();
    effects.added = vec!["may-allocate".into()];
    effects.removed = vec!["may-io".into(), "may-io:console".into()];
    r.human_locations = locations::HumanLocations::new(
        &r,
        &[("main.wi".into(), base.as_bytes().to_vec())].into(),
        &[("main.wi".into(), target.as_bytes().to_vec())].into(),
    );
    let text = r.human(false);
    assert!(text.contains("target main.wi:3:"), "{text}");
    assert!(text.contains("base main.wi:1:"), "{text}");
}

#[test]
fn semantic_diff_text_unchanged_names_disambiguate_edited_methods() {
    let base =
        "class C { pub fn f(self)->i64 { 1 } } class D { pub fn f(self)->i64 { 1 } } fn main() {}";
    let target = base.replacen("{ 1 }", "{ 2 }", 1);
    let text = report(base, &target).human(false);
    assert!(text.contains("C::f body changed"), "{text}");
    assert!(!text.contains("D::f body changed"), "{text}");
}

#[test]
fn semantic_diff_text_unchanged_name_context_scales() {
    let (mut before, mut after) = super::super::tests::captures("fn f() {}", "fn f() {}");
    let fact = before.baseline.facts["main.wi::function::f#0"].clone();
    let mut change = report("fn f() {}", "fn f() { println(1); }")
        .changes
        .remove(0);
    change.symbol = "m0.wi::function::f#0".into();
    for count in [8, 32, 128, 1024] {
        before.baseline.facts.clear();
        after.baseline.facts.clear();
        for i in 0..count {
            let key = format!("m{i}.wi::function::f#0");
            before.baseline.facts.insert(key.clone(), fact.clone());
            after.baseline.facts.insert(key, fact.clone());
        }
        let context = source_names(&before.baseline, &after.baseline);
        assert_eq!(context.len(), count);
        let changes = [change.clone()];
        let names = Names::new(&changes, std::iter::empty(), &Default::default(), &context);
        assert_eq!(names.labels.len(), count);
        assert_eq!(names.get(&change.symbol), "m0.wi: f");
        eprintln!(
            "summary source_facts={} unique_context={} retained_labels={}",
            count * 2,
            context.len(),
            names.labels.len()
        );
    }
}

#[test]
fn semantic_diff_text_skips_propagated_caller_inventories() {
    let template = report("fn f() {}", "fn f() { println(1); }")
        .changes
        .remove(0);
    for count in [8, 32, 128] {
        let symbols: Vec<_> = (0..count)
            .map(|i| format!("main.wi::function::f{i}#0"))
            .collect();
        let mut changes = vec![template.clone(); count];
        for (i, c) in changes.iter_mut().enumerate() {
            c.symbol = symbols[i].clone();
            c.body_changed = i == 0;
            c.impacted_callers = symbols.clone();
        }
        let names = Names::new(&changes, std::iter::empty(), &Default::default(), &[]);
        assert_eq!(names.symbol_visits, 2 * count);
        assert_eq!(names.labels.len(), count);
        let text = super::changes(&changes, &names, &Default::default());
        assert_eq!(text.matches("also reaches:").count(), 1);
        assert_eq!(text.matches("write to the console").count(), 1);
        eprintln!(
            "summary supplied_memberships={} name_visits={} retained_labels={}",
            count * count,
            names.symbol_visits,
            names.labels.len()
        );
    }
}

#[test]
fn semantic_diff_text_forwarding_policy_uses_source_functions() {
    for bodies in ["log();", "log(); other();"] {
        let base = format!(
            "fn log() {{}} fn other() {{}} class C {{ pub fn f(self) {{ {bodies} }} }} fn main() {{ let c=new C(); c.f(); }}"
        );
        let target = base
            .replace("fn log() {}", "fn log() { println(1); }")
            .replace("fn other() {}", "fn other() { panic(\"bad\"); }");
        let r = report(&base, &target);
        let text = r.human(false);
        assert!(
            !text.contains("declarations") && !text.contains("function records"),
            "{text}"
        );
        assert!(
            !text.contains("(function)") && !text.contains("(method)"),
            "{text}"
        );
        assert!(text.contains("f"), "{text}");
        assert_eq!(text.matches("write to the console").count(), 1, "{text}");
    }
    let r = report(
        "class C { pub fn f(self) {} } fn main() {}",
        "class C { pub fn f(self) { println(1); } } fn main() {}",
    );
    let text = r.human(false);
    assert!(
        text.contains("1 function broke --fail-on effect-growth: f"),
        "{text}"
    );
    assert_eq!(r.summary.policy_violations(), 1);
}

#[test]
fn semantic_diff_text_propagated_details_and_recursion() {
    let r = report(
        "fn score() {} @effects(no_io) fn total() { score(); } fn main() { total(); }",
        "fn score() { println(1); } @effects(no_io) fn total() { score(); } fn main() { total(); }",
    );
    let text = r.human(false);
    assert!(text.contains("\n  total"), "{text}");
    assert!(text.contains("\n    Contract violations:"), "{text}");
    let r = report(
        "fn score() {} fn total(n:i64) { score(); if n>0 { total(n-1); } } fn main() { total(1); }",
        "fn score() { println(1); } fn total(n:i64) { score(); if n>0 { total(n-1); } } fn main() { total(1); }",
    );
    let text = r.human(false);
    assert!(text.contains("total (recursive)"), "{text}");
    assert!(!text.contains("\n  total"), "{text}");
}

#[test]
fn semantic_diff_text_incomplete_names_use_source_spellings() {
    let mut r = SemanticDiff::incomplete("missing-source: main.wi::function::f#0".into());
    r.summary
        .uncertainty
        .push("missing-source: main.wi::function::$dispatch$C::f#0".into());
    r.display_names.0.insert(
        "main.wi::function::$dispatch$C::f#0".into(),
        "main.wi::function::C::f".into(),
    );
    r.summary
        .uncertainty
        .push("missing-source: main.wi::function::<lambda f@123>#0".into());
    let text = r.human(false);
    assert!(
        !text.contains("#0") && !text.contains("$dispatch$") && !text.contains("@123"),
        "{text}"
    );
}

#[test]
fn semantic_diff_text_locations_follow_visible_effects() {
    let source = "fn main() {\nprintln(1);\nprintln(2);\nprintln(3);\n}";
    let mut r = report("fn main() {}", source);
    let c = &mut r.changes[0];
    let template = c.cause[0].clone();
    c.cause.clear();
    for (effect, token) in [
        ("may-allocate", "println(1)"),
        ("may-io:console", "println(2)"),
        ("may-panic", "println(3)"),
    ] {
        let mut cause = template.clone();
        cause.effect = vec![effect.into()];
        cause.side = Some(Side::Target);
        let loc = cause.location.as_mut().unwrap();
        loc.start = source.find(token).unwrap();
        loc.end = loc.start + 7;
        c.cause.push(cause);
    }
    c.effects.as_mut().unwrap().added = vec![
        "may-allocate".into(),
        "may-io:console".into(),
        "io-operation:console:println".into(),
    ];
    r.human_locations = locations::HumanLocations::new(
        &r,
        &Default::default(),
        &[("main.wi".into(), source.as_bytes().to_vec())].into(),
    );
    let text = r.human(false);
    assert!(text.contains("allocate (target main.wi:2:"), "{text}");
    assert!(
        text.contains("write to the console (println) (target main.wi:3:"),
        "{text}"
    );
    assert!(!text.contains("main.wi:4:"), "{text}");
    // Broad I/O evidence can belong to an existing, unrelated operation.
    let c = &mut r.changes[0];
    c.cause
        .retain(|cause| !cause.effect.iter().any(|e| e == "may-io:console"));
    c.cause[0].effect = vec!["may-io".into()];
    c.effects.as_mut().unwrap().added = vec!["io-operation:console:println".into()];
    let text = r.human(false);
    assert!(!text.contains("main.wi:"), "{text}");
}

#[test]
fn semantic_diff_text_existing_violation_does_not_choose_effect_line() {
    let base = "@effects(no_alloc) fn f() {\nlet a=[1];\n} fn main() {}";
    let target = "@effects(no_alloc) fn f() {\nlet a=[1];\nprintln(1);\n} fn main() {}";
    let text = report(base, target).human(false);
    assert!(text.contains("write to the console"), "{text}");
    assert!(text.contains("main.wi:3:"), "{text}");
    assert!(!text.contains("main.wi:2:"), "{text}");
}

#[test]
fn semantic_diff_text_shifted_and_distinct_lambdas() {
    let base =
        "fn score(x:i64)->i64 { x*x+1 } fn main() { let f=|x:i64| score(x); println(f(2)); }";
    let text = report(base, &base.replace("x*x+1", "println(x); x*x+1")).human(false);
    assert!(!text.contains("Renamed to:"), "{text}");
    assert!(
        !text
            .lines()
            .any(|line| line.trim_start().starts_with("<lambda")),
        "{text}"
    );
    let base = "fn main() { let f=|| {}; let g=|| {}; f(); g(); }";
    let r = report(base, &base.replace("|| {}", "|| { println(1); }"));
    assert!(
        r.human(false)
            .contains("3 functions broke --fail-on effect-growth"),
        "{}",
        r.human(false)
    );
    let names = Names::new(
        &r.changes,
        std::iter::empty(),
        &r.display_names,
        &r.summary.human_names,
    );
    let lambdas: Vec<_> = r
        .changes
        .iter()
        .filter(|c| {
            c.symbol.contains("<lambda ")
                && r.summary.human_policy["effect-growth"].contains(&c.symbol)
        })
        .collect();
    assert_eq!(lambdas.len(), 2);
    assert_ne!(names.get(&lambdas[0].symbol), names.get(&lambdas[1].symbol));
    let ids = policy_sources(
        "effect-growth",
        &lambdas.iter().map(|c| c.symbol.clone()).collect::<Vec<_>>(),
        &names,
    );
    assert_eq!(ids.len(), 2);
    let mut policy = r.summary.clone();
    policy.human_policy = [(
        "effect-growth",
        lambdas.iter().map(|c| c.symbol.clone()).collect(),
    )]
    .into();
    policy.policy_violations = Some(2);
    let mut text = String::new();
    summary(&mut text, &policy, &names, &r.display_names);
    assert!(
        text.contains("2 functions broke --fail-on effect-growth"),
        "{text}"
    );
    assert!(text.contains("policy violations: 2"), "{text}");
}

#[test]
fn semantic_diff_text_candidate_only_policy_names_source_caller() {
    let base = "fn main() { let f=|| {}; let g=|| {}; f(); g(); }";
    let mut r = report(base, &base.replace("|| {}", "|| { println(1); }"));
    let symbols = r.summary.human_policy.get_mut("effect-growth").unwrap();
    symbols.retain(|key| {
        matching::human_name(key, &r.display_names).contains("<function value call>")
    });
    assert_eq!(symbols.len(), 1);
    r.summary.policy_violations = Some(1);
    let text = r.human(false);
    assert!(
        text.contains("1 function broke --fail-on effect-growth: main"),
        "{text}"
    );
    assert!(text.contains("policy violations: 1"), "{text}");
}

#[test]
fn semantic_diff_text_io_call_only_explains_growth_and_reduction() {
    let base = "fn log() { println(1); } fn f() { println(2); } fn main() {}";
    let target = base.replace("println(2);", "println(2); log();");
    for (a, b, verb) in [
        (base, target.as_str(), "now calls I/O function: log"),
        (target.as_str(), base, "no longer calls I/O function: log"),
    ] {
        let r = report(a, b);
        let text = r.human(false);
        assert!(text.contains(verb), "{text}");
        assert_clean(&text);
    }
}

#[test]
fn semantic_diff_text_operation_locations_require_unique_changed_category() {
    let a = "@effects(no_console) fn f() {\nprintln(1);\n} fn main() {}";
    let b = "@effects(no_console) fn f() {\nprintln(1);\nprint(2);\n} fn main() {}";
    let empty = "fn f() {} fn main() {}";
    let both = "fn f() {\nprintln(1);\nprint(2);\n} fn main() {}";
    for (a, b) in [(a, b), (b, a), (empty, both), (both, empty)] {
        let text = report(a, b).human(false);
        let console = text
            .lines()
            .find(|l| l.contains("write to the console"))
            .unwrap();
        assert!(
            !console.contains("println) (target") && !console.contains("print) (target"),
            "{text}"
        );
        assert!(!console.starts_with("f (main.wi:"), "{text}");
    }
}

#[test]
fn semantic_diff_text_multiple_dispatch_implementations() {
    let programs = [
        "open class C { pub open fn f(self) {} } class D extends C { pub override fn f(self) { } } class E extends C { pub override fn f(self) { } } fn call(c:C) { c.f(); } fn main() { call(new D()); call(new E()); }",
        "interface I { fn f(self); } class D implements I { pub fn f(self) { } } class E implements I { pub fn f(self) { } } fn call(c:I) { c.f(); } fn main() { call(new D()); call(new E()); }",
    ];
    for base in programs {
        let target = base.replace("f(self) { }", "f(self) { println(1); }");
        let r = report(base, &target);
        let text = r.human(false);
        assert!(!text.contains("C::f") && !text.contains("I::f"), "{text}");
        assert!(text.contains("D::f") && text.contains("E::f"), "{text}");
        assert_eq!(text.matches("write to the console").count(), 2, "{text}");
        assert!(text.contains("broke --fail-on effect-growth"), "{text}");
        let mut extra = r;
        let dispatch = extra.changes.iter_mut().find(|c| c.forwarding).unwrap();
        dispatch
            .effects
            .as_mut()
            .unwrap()
            .added
            .push("may-panic".into());
        dispatch
            .impacted_callers
            .push("main.wi::function::extra_caller#0".into());
        let text = extra.human(false);
        assert!(text.contains("panic"), "{text}");
        assert!(text.contains("extra_caller"), "{text}");
    }
}

#[test]
fn semantic_diff_text_dispatch_fanout_scaling() {
    for count in [2, 4, 8] {
        let mut base = String::from(
            "open class C { pub open fn f(self) {} } fn call(c:C) { c.f(); } fn main() {",
        );
        for i in 0..count {
            base.push_str(&format!("call(new D{i}());"));
        }
        base.push('}');
        for i in 0..count {
            base.push_str(&format!(
                "class D{i} extends C {{ pub override fn f(self) {{ }} }}"
            ));
        }
        let r = report(
            &base,
            &base.replace("f(self) { }", "f(self) { println(1); }"),
        );
        let text = r.human(false);
        assert_eq!(
            text.matches("write to the console").count(),
            count,
            "{text}"
        );
        assert!(!text.contains("C::f"), "{text}");
        let (_, represented, visits) = r.summary.human_graph.metrics();
        assert!(represented <= 12 * count + 20, "{represented}");
        assert!(visits <= represented);
        eprintln!(
            "summary implementations={count} retained_direct_edges={represented} output_bytes={}",
            text.len()
        );
    }
}

#[test]
fn semantic_diff_text_real_rename_keeps_old_and_new_names() {
    let r = report(
        "fn old()->i64 { 1 } fn main() { old(); }",
        "fn new_name()->i64 { 1 } fn main() { new_name(); }",
    );
    let text = r.human(false);
    assert!(text.contains("Renamed to: new_name"), "{text}");
    assert!(text.lines().any(|line| line.starts_with("old")), "{text}");
}

#[test]
fn semantic_diff_text_dispatch_activation_and_source_lifecycle() {
    for interface in [false, true] {
        for effect in ["", "println(1);"] {
            let (header, ty) = if interface {
                ("interface I { fn f(self); } class C implements I", "I")
            } else {
                ("class C", "C")
            };
            let declarations = format!(
                "{header} {{ pub fn f(self) {{ {effect} }} }} class D {{ pub fn f(self) {{ println(9); }} }}"
            );
            let base =
                format!("{declarations} fn call(c:{ty}) {{ }} fn main() {{ call(new C()); }}");
            let target = base.replace(
                &format!("call(c:{ty}) {{ }}"),
                &format!("call(c:{ty}) {{ c.f(); }}"),
            );
            for (a, b) in [(&base, &target), (&target, &base)] {
                let text = report(a, b).human(false);
                assert!(
                    !text.contains("declaration added") && !text.contains("declaration removed"),
                    "{text}"
                );
                assert!(!text.contains("D::f"), "{text}");
                assert!(!text.contains("0 functions broke"), "{text}");
                assert!(
                    !text.lines().any(|l| l.trim_start().starts_with("now may:")),
                    "{text}"
                );
            }
            let edited = target.replace(
                &format!("f(self) {{ {effect} }}"),
                "f(self) { println(2); }",
            );
            let text = report(&base, &edited).human(false);
            assert!(!text.contains("declaration added"), "{text}");
        }
    }
    let base = "class C {} fn main() { let c=new C(); }";
    let target = "class C { pub fn f(self) { println(1); } } fn main() { let c=new C(); c.f(); }";
    for (a, b, word) in [
        (base, target, "declaration added"),
        (target, base, "declaration removed"),
    ] {
        let text = report(a, b).human(false);
        assert_eq!(text.matches(word).count(), 1, "{text}");
    }
    let base = "fn log() { println(1); } class C { pub fn f(self) { log(); } } fn main() { let c=new C(); println(0); }";
    let target = base
        .replace("println(1)", "println(2)")
        .replace("println(0);", "println(0); c.f();");
    let text = report(base, &target).human(false);
    assert!(!text.contains("0 functions broke"), "{text}");
    assert!(!text.contains("declaration added"), "{text}");
    assert!(!text.contains("now calls I/O function: main\n"), "{text}");
    assert_eq!(text.matches("now calls I/O function:").count(), 1, "{text}");
}

#[test]
fn semantic_diff_text_dispatch_inheritance_depth_scaling() {
    for depth in [2, 4, 8, 16] {
        let mut base = String::from("open class C0 { pub open fn f(self) { } }");
        for i in 1..depth {
            base.push_str(&format!(
                "open class C{i} extends C{} {{ pub override fn f(self) {{ }} }}",
                i - 1
            ));
        }
        base.push_str(&format!(
            "fn call(c:C0) {{ c.f(); }} fn main() {{ call(new C{}()); }}",
            depth - 1
        ));
        let r = report(
            &base,
            &base.replace("f(self) { }", "f(self) { println(1); }"),
        );
        let (nodes, edges, visits) = r.summary.human_graph.metrics();
        assert!(
            nodes <= 8 * depth + 20 && edges <= 8 * depth + 20 && visits <= edges,
            "{nodes}/{edges}/{visits}"
        );
        let before = r.summary.human_graph.work();
        assert_eq!(
            r.human(false).matches("write to the console").count(),
            depth
        );
        let work = r.summary.human_graph.work() - before;
        assert!(work <= 70 * edges, "{work}/{edges}");
        eprintln!("dispatch depth={depth} total_resolution_edges={work}");
        eprintln!("dispatch depth={depth} nodes={nodes} edges={edges} traversal_edges={visits}");
    }
}

#[test]
fn semantic_diff_text_forwarded_residual_keeps_propagated_source_parent() {
    let base = "fn log() {} class C { pub fn f(self) { log(); } } fn main() { new C().f(); }";
    let mut r = report(base, &base.replace("log() {}", "log() { println(1); }"));
    let dispatch = r.changes.iter_mut().find(|c| c.forwarding).unwrap();
    dispatch
        .effects
        .as_mut()
        .unwrap()
        .added
        .push("may-panic".into());
    let text = r.human(false);
    assert!(
        text.contains("  f\n    call analysis now may: panic"),
        "{text}"
    );
}

#[test]
fn semantic_diff_text_executable_initializer_groups_source_callers() {
    let base = "class C { pub init(self) { let n=1; } } fn main() { let c=new C(); }";
    let text = report(base, &base.replace("let n=1;", "let n=1; println(n);")).human(false);
    assert_eq!(text.matches("write to the console").count(), 1, "{text}");
    assert!(text.contains("also reaches: main"), "{text}");
    assert!(text.contains("Result change: not checked"), "{text}");
}

#[test]
fn semantic_diff_text_interface_callee_preserves_candidate_set_identity() {
    let base = "interface I { fn f(self); } class D implements I { pub fn f(self) { println(1); } } class E implements I { pub fn f(self) { println(2); } } fn call(c:I) { println(0); } fn main() { call(new E()); }";
    let target = base.replace("println(0);", "println(0); c.f();");
    for (a, b, verb) in [
        (base, target.as_str(), "now calls"),
        (target.as_str(), base, "no longer calls"),
    ] {
        let text = report(a, b).human(false);
        let line = text
            .lines()
            .find(|line| line.contains(verb))
            .unwrap_or_else(|| panic!("{text}"));
        assert_eq!(line.trim(), format!("{verb} I/O function: I::f"), "{text}");
        assert!(!line.contains("D::f") && !line.contains("E::f"), "{text}");
    }
}

#[test]
fn semantic_diff_text_activation_fact_counts() {
    for (header, ty) in [
        ("class C", "C"),
        ("interface I { fn f(self); } class C implements I", "I"),
    ] {
        for effect in ["", "println(1);"] {
            for existing in ["", "println(0);"] {
                let base = format!(
                    "{header} {{ pub fn f(self) {{ {effect} }} }} class D {{ pub fn f(self) {{ println(9); }} }} fn call(c:{ty}) {{ {existing} }} fn main() {{ call(new C()); }}"
                );
                let target = base.replace(
                    &format!("call(c:{ty}) {{ {existing} }}"),
                    &format!("call(c:{ty}) {{ {existing} c.f(); }}"),
                );
                for (a, b) in [(&base, &target), (&target, &base)] {
                    let text = report(a, b).human(false);
                    let expected = usize::from(!effect.is_empty() && existing.is_empty());
                    assert_eq!(
                        text.matches("use the console").count()
                            + text.matches("write to the console").count(),
                        expected,
                        "{text}"
                    );
                    assert_eq!(text.matches("call analysis now may").count(), 0, "{text}");
                    assert_eq!(
                        text.matches("call analysis no longer may").count(),
                        0,
                        "{text}"
                    );
                    assert!(!text.contains("also reaches: call"), "{text}");
                    for line in text.lines().filter(|l| l.contains("calls I/O function:")) {
                        assert!(
                            matches!(
                                line.trim(),
                                "now calls I/O function: C::f"
                                    | "no longer calls I/O function: C::f"
                            ),
                            "{text}"
                        );
                    }
                    assert!(
                        !text.contains("(method)") && !text.contains("(function)"),
                        "{text}"
                    );
                    assert!(
                        text.matches("compiler candidate-set changes").count() <= 1,
                        "{text}"
                    );
                }
            }
        }
    }
}

#[test]
fn semantic_diff_text_residual_deduplication_work() {
    let base = "fn log() {} class C { pub fn f(self) { log(); } } fn main() { new C().f(); }";
    let r = report(base, &base.replace("log() {}", "log() { println(1); }"));
    let template = r.changes.iter().find(|c| c.forwarding).unwrap();
    let source = r
        .changes
        .iter()
        .find(|c| !c.forwarding && c.symbol.contains("::method::"))
        .unwrap();
    for count in [1, 8, 64, 512] {
        let mut changes = vec![source.clone()];
        for i in 0..count {
            let mut c = template.clone();
            c.symbol = format!("forwarder{i}");
            c.effects.as_mut().unwrap().added = vec!["may-panic".into()];
            c.impacted_callers = vec![source.symbol.clone()];
            changes.push(c);
        }
        let mut names = Names::new(&changes, std::iter::empty(), &r.display_names, &[]);
        for (i, change) in changes.iter().enumerate().skip(1) {
            names.forwarding.insert(i, 0);
            names
                .sources
                .insert(change.symbol.clone(), vec![source.symbol.clone()]);
        }
        let text = forwarding_details(&changes, &names, &r.human_locations)
            .remove(&0)
            .unwrap();
        assert_eq!(text.matches("panic").count(), 1, "{text}");
        assert!(!text.contains("also reaches"), "{text}");
        assert_eq!(names.detail_visits.get(), count);
        eprintln!(
            "residual records={count} fact_visits={}",
            names.detail_visits.get()
        );
        changes[0]
            .effects
            .as_mut()
            .unwrap()
            .base
            .push("may-panic".into());
        assert!(forwarding_details(&changes, &names, &r.human_locations).is_empty());
    }
}

#[test]
fn semantic_diff_text_method_reachability_labels_are_source_labels() {
    let base = "fn log() {} class C { pub fn f(self) { log(); } } class D { pub fn f(self) {} } fn main() { new C().f(); }";
    let text = report(base, &base.replace("log() {}", "log() { println(1); }")).human(false);
    let line = text.lines().find(|l| l.contains("also reaches:")).unwrap();
    let names: BTreeSet<_> = line
        .split_once("also reaches: ")
        .unwrap()
        .1
        .split(", ")
        .collect();
    assert_eq!(names, BTreeSet::from(["C::f", "main"]), "{text}");
}

#[test]
fn semantic_diff_text_inherited_candidate_attribution() {
    for generic in [false, true] {
        let (decl, ty) = if generic {
            ("I<T>", "I<i64>")
        } else {
            ("I", "I")
        };
        for calls in [false, true] {
            let base = format!(
                "interface {decl} {{ fn f(self) {{ println(1); }} }} class C implements {ty} {{}} {}",
                if calls {
                    format!("fn call(c:{ty}) {{ c.f(); }} fn main() {{ call(new C()); }}")
                } else {
                    "fn main() {}".into()
                }
            );
            let target = format!("{base} class E implements {ty} {{}}");
            for (label, target) in [
                ("add", target.clone()),
                ("body", target.replace("println(1)", "println(2)")),
                (
                    "main",
                    if calls {
                        target.replace("call(new C());", "call(new C()); call(new E());")
                    } else {
                        target.clone()
                    },
                ),
            ] {
                let r = report(&base, &target);
                let text = r.human(false);
                eprintln!("inherited generic={generic} calls={calls} variant={label}\n{text}");
                if generic {
                    assert_eq!(r.exit_code(), 0, "{text}");
                    assert!(!text.contains("broke --fail-on effect-growth:"), "{text}");
                    assert!(!text.contains("compiler candidate-set changes"), "{text}");
                    continue;
                }
                assert_eq!(r.exit_code(), 1, "{text}");
                let name = if calls { "call" } else { "I::f" };
                let line = format!("1 function broke --fail-on effect-growth: {name}");
                assert_eq!(text.lines().filter(|l| *l == line).count(), 1, "{text}");
                assert_eq!(
                    text.matches("compiler candidate-set changes").count(),
                    1,
                    "{text}"
                );
                assert!(
                    text.contains(&format!(
                        "  {name}: Policy effect-growth includes compiler candidate-set changes;"
                    )),
                    "{text}"
                );
                assert!(line.starts_with("1 function broke"), "{text}");
            }
            for (a, b) in [
                (target.clone(), base.clone()),
                (
                    base.replace("println(1);", ""),
                    target.replace("println(1);", ""),
                ),
            ] {
                let r = report(&a, &b);
                let text = r.human(false);
                assert_eq!(r.exit_code(), 0, "{text}");
                assert_eq!(
                    text.matches("broke --fail-on effect-growth").count(),
                    0,
                    "{text}"
                );
                assert_eq!(
                    text.matches("compiler candidate-set changes").count(),
                    0,
                    "{text}"
                );
            }
            let own =
                format!("{base} class E implements {ty} {{ pub fn f(self) {{ println(2); }} }}");
            let r = report(&base, &own);
            let text = r.human(false);
            assert_eq!(r.exit_code(), 1, "{text}");
            assert_eq!(
                text.lines()
                    .filter(|l| *l == "1 function broke --fail-on effect-growth: E::f")
                    .count(),
                1,
                "{text}"
            );
            assert_eq!(
                text.matches("compiler candidate-set changes").count(),
                0,
                "{text}"
            );
        }
    }
}

#[test]
fn semantic_diff_text_inherited_candidate_scaling() {
    for (decl, ty) in [("I", "I"), ("I<T>", "I<i64>")] {
        for (kind, body) in [
            ("scalar", "println(1);"),
            (
                "nested",
                "let outer=|x:i64| { let inner=|y:i64| y+1; println(inner(x)); }; outer(1);",
            ),
        ] {
            let base = format!(
                "interface {decl} {{ fn f(self) {{ {body} }} }} class C implements {ty} {{}} fn call(c:{ty}) {{ c.f(); }} fn main() {{ call(new C()); }}"
            );
            for count in [1, 4, 16, 64] {
                let mut target = base.to_owned();
                for n in 0..count {
                    target.push_str(&format!(" class E{n} implements {ty} {{}}"));
                }
                let r = report(&base, &target);
                let mut names = Names::new(
                    &r.changes,
                    std::iter::empty(),
                    &r.display_names,
                    &r.summary.human_names,
                );
                let before = r.summary.human_graph.work();
                names.resolve(&r.changes, &r.summary, &r.display_names);
                let visits = r.summary.human_graph.work() - before;
                let (nodes, edges, _) = r.summary.human_graph.metrics();
                assert!(
                    visits <= 70 * edges && nodes <= 12 * count + 30 && edges <= 12 * count + 30
                );
                // At this wider generic input, the analysis reports changes to
                // the source functions themselves, rather than only copies.
                let source_growth = decl == "I<T>" && kind == "nested" && count == 64;
                let explanations = usize::from((decl == "I" || kind == "nested") && !source_growth);
                assert_eq!(
                    names.candidate_policies.len(),
                    explanations,
                    "{}",
                    r.human(false)
                );
                assert!(names.policy_aliases.len() <= 8 * count + 20);
                assert_eq!(
                    r.human(false)
                        .matches("compiler candidate-set changes")
                        .count(),
                    explanations
                );
                let text = r.human(false);
                assert!(!text.contains("<lambda in E"), "{text}");
                if source_growth {
                    assert!(
                        text.contains("3 functions broke --fail-on effect-growth: call, f, main"),
                        "{text}"
                    );
                    assert_eq!(
                        text.matches("now may: be preempted, enter a non-preemptible region")
                            .count(),
                        3,
                        "{text}"
                    );
                }
                eprintln!(
                    "inherited interface={decl} kind={kind} classes={count} nodes={nodes} edges={edges} attribution_visits={visits} aliases={} explanations={}",
                    names.policy_aliases.len(),
                    names.candidate_policies.len()
                );
            }
        }
    }
}

#[test]
fn semantic_diff_text_inherited_closures_use_declaring_source() {
    for (decl, ty) in [("I", "I"), ("I<T>", "I<i64>")] {
        for nested in [false, true] {
            let body = if nested {
                "let outer=|x:i64| { let inner=|y:i64| y+1; println(inner(x)); }; outer(1);"
            } else {
                "let outer=|x:i64| { println(x); }; outer(1);"
            };
            let base = format!(
                "interface {decl} {{ fn f(self) {{ {body} }} }} class C implements {ty} {{}} fn call(c:{ty}) {{ c.f(); }} fn main() {{ call(new C()); }}"
            );
            let target = format!("{base} class E implements {ty} {{}}");
            if nested {
                let edited = target.replace("y+1", "y+2");
                let r = report(&target, &edited);
                let text = r.human(false);
                let mut names = Names::new(
                    &r.changes,
                    std::iter::empty(),
                    &r.display_names,
                    &r.summary.human_names,
                );
                names.resolve(&r.changes, &r.summary, &r.display_names);
                let labels: BTreeSet<_> = r.changes.iter().map(|c| names.get(&c.symbol)).collect();
                let mut heading = None;
                for line in text.lines() {
                    if !line.starts_with(' ') {
                        heading = labels
                            .iter()
                            .filter(|label| {
                                line == label.as_str()
                                    || line
                                        .strip_prefix(label.as_str())
                                        .is_some_and(|suffix| suffix.starts_with(' '))
                            })
                            .max_by_key(|label| label.len())
                            .map(String::as_str);
                    }
                    if let Some(callers) = line.strip_prefix("  also reaches: ") {
                        assert!(
                            !callers.split(", ").any(|caller| Some(caller) == heading),
                            "{text}"
                        );
                    }
                }
                assert!(!text.contains("$default$"), "{text}");
            }
            for (added, before, after) in [(true, &base, &target), (false, &target, &base)] {
                let r = report(before, after);
                let text = r.human(false);
                eprintln!("inherited closures {decl} nested={nested} added={added}\n{text}");
                assert_eq!(r.exit_code(), i32::from(added));
                assert!(
                    !text.contains("<lambda in E::f>") && !text.contains("<lambda in C::f>"),
                    "{text}"
                );
                assert!(
                    !text.contains("now may:") && !text.contains("no longer may:"),
                    "{text}"
                );
                assert_eq!(
                    text.matches("compiler candidate-set changes").count(),
                    usize::from(added),
                    "{text}"
                );
                if added {
                    let line = text
                        .lines()
                        .find(|l| l.contains("broke --fail-on effect-growth:"))
                        .unwrap();
                    assert!(
                        line.starts_with("1 function broke --fail-on effect-growth: "),
                        "{text}"
                    );
                    let name = line.split_once(": ").unwrap().1;
                    assert_eq!(text.matches(&format!("  {name}: Policy effect-growth includes compiler candidate-set changes;")).count(), 1, "{text}");
                }
            }
        }
    }
}
