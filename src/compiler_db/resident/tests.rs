use super::*;
use crate::{CompilerOptions, compiler_db::inputs::CompilerInputs, diagnostics::SourceMap};

pub(super) fn parse(source: &str) -> Program {
    let (program, errors) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap()).parse();
    assert!(errors.is_empty(), "{errors:?}");
    program
}

pub(super) struct Project(pub(super) std::path::PathBuf);
impl Project {
    pub(super) fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-body-region-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }
    pub(super) fn frontend(&self, source: &str) -> Frontend {
        let path = self.0.join("main.wi");
        std::fs::write(&path, source).unwrap();
        let map = SourceMap::new(path.to_str().unwrap(), source);
        let mut inputs = CompilerInputs::native(CompilerOptions::debug(), self.0.clone());
        inputs.resident_check = true;
        crate::run_frontend_revision(
            source,
            &self.0,
            &map,
            inputs,
            &mut crate::diagnostics::HumanEmitter,
            None,
            None,
        )
        .unwrap()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn retained_regions_match_cold_effects_and_cut_off_equal_summaries() {
    let symbols = crate::semantic::ids::SymbolInterner::new();
    let _symbols = symbols.enter();
    let project = Project::new();
    for (body, edited) in [
        ("return 1;", "return 2;"),
        ("return x + 1;", "return x;"),
        ("return x;", "return x + 1;"),
        ("let a = x; return a;", "let a = x; let b = a; return b;"),
        (
            "if x > 1 { return 1; } return 2;",
            "if x > 2 { return 1; } return 2;",
        ),
        (
            "let m = Mutex::new(1); lock m as v { v; } return 1;",
            "let m = Mutex::new(2); lock m as v { v; } return 1;",
        ),
        (
            "let ch = Channel<i64>::new(); ch.close(); return 1;",
            "let ch = Channel<i64>::new(); ch.close(); return 2;",
        ),
        (
            "while x > 1 { return x; } return 1;",
            "while x > 2 { return x; } return 1;",
        ),
        ("println(x); return 1;", "println(x); return 2;"),
    ] {
        let before = format!(
            "fn leaf(x: i64) -> i64 {{ {body} }}\nfn caller() -> i64 {{ return leaf(1); }}\nfn main() {{ caller(); }}\n"
        );
        let after = before.replacen(body, edited, 1);
        let old = project.frontend(&before);
        let source = source::SourceIndex::new(before, &old.program);
        let retained = RetainedFrontend::new(old).unwrap();
        let old_region = retained
            .evaluate(
                UnitId::ENTRY,
                parse(&format!("fn leaf(x: i64) -> i64 {{ {body} }}")),
            )
            .unwrap();
        let edit = source.edit(after.clone()).unwrap();
        let region = retained.evaluate(UnitId::ENTRY, edit.program).unwrap();
        assert!(
            region.diagnostics.is_empty(),
            "{body} -> {edited}: {:?}",
            region.diagnostics
        );
        assert_eq!(region.body_checks, 1);
        assert!(retained.environments[&UnitId::ENTRY].shares_body_environment(&region.checker));
        if body.replace('1', "2") == edited {
            assert!(
                old_region.boundary(None).unwrap() == region.boundary(None).unwrap(),
                "boundary: {body} -> {edited}"
            );
        }
        let expected = project.frontend(&after);
        let id = FunctionId::free("leaf");
        assert_eq!(
            region.effects.effect_capabilities(UnitId::ENTRY, id),
            expected.db.effects.effect_capabilities(UnitId::ENTRY, id),
            "{body} -> {edited}"
        );
        let delta = retained
            .frontend
            .db
            .effects
            .region_delta(UnitId::ENTRY, &[id], &region.effects)
            .unwrap_or_else(|error| panic!("{body} -> {edited}: {error}"));
        retained.frontend.db.effects.accept_region(delta);
        for name in ["leaf", "caller", "main"] {
            let id = FunctionId::free(name);
            assert_eq!(
                retained
                    .frontend
                    .db
                    .effects
                    .effect_capabilities(UnitId::ENTRY, id),
                expected.db.effects.effect_capabilities(UnitId::ENTRY, id),
                "{name}: {body} -> {edited}"
            );
        }
    }
}

#[test]
fn retained_check_accepts_repeated_body_edits_without_declaration_replay() {
    let symbols = crate::semantic::ids::SymbolInterner::new();
    let _symbols = symbols.enter();
    let project = Project::new();
    for size in [16, 64, 256] {
        let mut source = "fn leaf() -> i64 { return 1; }\n".to_owned();
        for i in 0..size {
            source.push_str(&format!("fn neighbor{i}() -> i64 {{ return leaf(); }}\n"));
        }
        source.push_str("fn main() { leaf(); }\n");
        let mut retained = RetainedFrontend::new(project.frontend(&source)).unwrap();
        let _stats = crate::query_stats::Session::start(true, false);
        for value in ["2", "100000", "3", "1"] {
            let changed = source.replacen("return 1;", &format!("return {value};"), 1);
            assert!(
                retained.update_source(UnitId::ENTRY, changed).unwrap(),
                "{size}: {value}"
            );
            assert_eq!(crate::query_stats::frontend_work().0, 0);
        }
        let invalid = source.replacen("return 1;", "return true;", 1);
        assert!(!retained.update_source(UnitId::ENTRY, invalid).unwrap());
        assert_eq!(retained.sources[&UnitId::ENTRY].source, source);
        let changed = source.replacen("return leaf();", "let x = 1; return leaf();", 1);
        assert!(retained.update_source(UnitId::ENTRY, changed).unwrap());
    }
}

#[test]
fn retained_task_and_lock_rewires_have_bounded_work() {
    let symbols = crate::semantic::ids::SymbolInterner::new();
    let _symbols = symbols.enter();
    let project = Project::new();
    for (prefix, extra) in [
        ("", "spawn task();"),
        (
            "let m = Mutex::new(1); let ch = Channel<i64>::new(); ch.close(); lock m as v { v; }",
            "",
        ),
        (
            "let m = Mutex::new(1); lock m as v { a(); }",
            "spawn task();",
        ),
    ] {
        for count in [8, 32, 128] {
            let mut original = format!(
                "fn task() {{}} fn a() -> i64 {{ return 1; }} fn b() -> i64 {{ return 2; }} fn reader() -> i64 {{ {prefix} return a(); }} fn main() {{ reader(); {extra} }}"
            );
            for index in 0..count {
                original.push_str(&format!("fn other{index}() {{}}\n"));
            }
            let mut retained = RetainedFrontend::new(project.frontend(&original)).unwrap();
            for source in [original.replace("a();", "b();"), original.clone()] {
                let _stats = crate::query_stats::Session::start(true, false);
                assert!(
                    retained
                        .update_source(UnitId::ENTRY, source.clone())
                        .unwrap(),
                    "{count} {prefix}"
                );
                assert_eq!(crate::query_stats::frontend_work().0, 0);
                assert_eq!(retained.work.bodies, 1);
                assert!(retained.work.regions <= 2);
                let expected = project.frontend(&source);
                for name in ["reader", "main"] {
                    let id = FunctionId::free(name);
                    assert_eq!(
                        retained
                            .frontend
                            .db
                            .effects
                            .effect_capabilities(UnitId::ENTRY, id),
                        expected.db.effects.effect_capabilities(UnitId::ENTRY, id)
                    );
                }
            }
        }
    }
}

#[test]
fn retained_recursive_component_changes_and_readers_match_cold() {
    let symbols = crate::semantic::ids::SymbolInterner::new();
    let _symbols = symbols.enter();
    let project = Project::new();
    for count in [16, 64, 256] {
        let mut original = "fn base(x:i64) -> i64 { return x; } fn left(x:i64) -> i64 { if x == 0 { return x; } return right(x); } fn right(x:i64) -> i64 { if x == 1 { return base(x); } return left(x); } fn reader() -> i64 { return left(1); } fn main() { reader(); }".to_owned();
        for index in 0..count {
            original.push_str(&format!("fn other{index}() {{}}\n"));
        }
        let mut retained = RetainedFrontend::new(project.frontend(&original)).unwrap();
        for source in [
            original.replace("0 { return x;", "0 { return x + 1;"),
            original.clone(),
            original.replacen("return x;", "return x + 2;", 1),
            original.clone(),
        ] {
            let _stats = crate::query_stats::Session::start(true, false);
            assert!(
                retained
                    .update_source(UnitId::ENTRY, source.clone())
                    .unwrap(),
                "{count}: {source}"
            );
            assert_eq!(crate::query_stats::frontend_work().0, 0);
            assert!(
                retained.work.bodies <= 7
                    && (4..=5).contains(&retained.work.regions)
                    && retained.work.recomputed <= 32
            );
            let expected = project.frontend(&source);
            for name in ["base", "left", "right", "reader", "main"] {
                let id = FunctionId::free(name);
                let got = &retained.frontend.db.effects;
                let cold = &expected.db.effects;
                let unit = UnitId::ENTRY;
                assert_eq!(
                    got.effect_capabilities(unit, id),
                    cold.effect_capabilities(unit, id),
                    "{name}"
                );
                assert_eq!(got.purity(unit, id), cold.purity(unit, id), "{name}");
                assert_eq!(
                    got.loan_retention(unit, id),
                    cold.loan_retention(unit, id),
                    "{name}"
                );
                assert_eq!(
                    got.contract_summary(unit, id),
                    cold.contract_summary(unit, id),
                    "{name}"
                );
            }
        }
    }
}

#[test]
fn retained_summary_change_updates_only_summary_readers() {
    let symbols = crate::semantic::ids::SymbolInterner::new();
    let _symbols = symbols.enter();
    let project = Project::new();
    for count in [16, 64, 256] {
        let mut original = "fn leaf(x: i64) -> i64 { return x + 1; }\nfn caller() -> i64 { return leaf(1); }\nfn main() { caller(); }\n".to_owned();
        for index in 0..count {
            original.push_str(&format!("fn unrelated{index}() -> i64 {{ return 1; }}\n"));
        }
        let mut retained = RetainedFrontend::new(project.frontend(&original)).unwrap();
        for expression in ["x / 1", "x", "x * 1", "x + 1"] {
            let edited = original.replace("x + 1", expression);
            let _stats = crate::query_stats::Session::start(true, false);
            assert!(
                retained
                    .update_source(UnitId::ENTRY, edited.clone())
                    .unwrap(),
                "{count}: {expression}"
            );
            assert_eq!(crate::query_stats::frontend_work().0, 0);
            assert_eq!(retained.work.bodies, 1);
            assert!(retained.work.regions <= 3);
            let expected = project.frontend(&edited);
            for name in ["leaf", "caller", "main", "unrelated0"] {
                let id = FunctionId::free(name);
                assert_eq!(
                    retained
                        .frontend
                        .db
                        .effects
                        .effect_capabilities(UnitId::ENTRY, id),
                    expected.db.effects.effect_capabilities(UnitId::ENTRY, id),
                    "{count} {expression} {name}"
                );
                assert_eq!(
                    retained.frontend.db.effects.purity(UnitId::ENTRY, id),
                    expected.db.effects.purity(UnitId::ENTRY, id)
                );
                assert_eq!(
                    retained
                        .frontend
                        .db
                        .effects
                        .loan_retention(UnitId::ENTRY, id),
                    expected.db.effects.loan_retention(UnitId::ENTRY, id)
                );
                assert_eq!(
                    retained
                        .frontend
                        .db
                        .effects
                        .contract_summary(UnitId::ENTRY, id),
                    expected.db.effects.contract_summary(UnitId::ENTRY, id)
                );
            }
        }
    }
}

#[test]
fn retained_summary_propagation_stops_at_unchanged_reader() {
    let symbols = crate::semantic::ids::SymbolInterner::new();
    let _symbols = symbols.enter();
    let project = Project::new();
    let mut measured = None;
    for count in [16, 64, 256] {
        let mut source = "fn cutoff(x: i64) -> i64 { let a = x / 1; let b = x + 1; return leaf(x); }\nfn leaf(x: i64) -> i64 { return x + 1; }\nfn main() { cutoff(1); }\n".to_owned();
        for index in 0..count {
            source.push_str(&format!(
                "fn dependent{index}(x:i64) -> i64 {{ return cutoff(x); }}\n"
            ));
        }
        let mut retained = RetainedFrontend::new(project.frontend(&source)).unwrap();
        let edited = source.replace(
            "fn leaf(x: i64) -> i64 { return x + 1; }",
            "fn leaf(x: i64) -> i64 { return x / 1; }",
        );
        let _stats = crate::query_stats::Session::start(true, false);
        assert!(
            retained
                .update_source(UnitId::ENTRY, edited.clone())
                .unwrap()
        );
        let work = (
            retained.work.bodies,
            retained.work.regions,
            retained.work.compared,
            retained.work.recomputed,
        );
        assert_eq!(work.0, 1);
        assert_eq!(work.1, 2);
        assert_eq!(crate::query_stats::frontend_work().0, 0);
        if let Some(previous) = measured {
            assert_eq!(work, previous);
        }
        measured = Some(work);
        let expected = project.frontend(&edited);
        for name in ["leaf", "cutoff", "main", "dependent0"] {
            let id = FunctionId::free(name);
            assert_eq!(
                retained
                    .frontend
                    .db
                    .effects
                    .effect_evidence(UnitId::ENTRY, id),
                expected.db.effects.effect_evidence(UnitId::ENTRY, id)
            );
            assert_eq!(
                retained
                    .frontend
                    .db
                    .effects
                    .contract_summary(UnitId::ENTRY, id),
                expected.db.effects.contract_summary(UnitId::ENTRY, id)
            );
        }
    }
}

#[test]
fn retained_body_environment_checks_only_changed_function() {
    let symbols = crate::semantic::ids::SymbolInterner::new();
    let _symbols = symbols.enter();
    let root = std::env::temp_dir().join(format!("willow-resident-body-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for size in [16, 64, 256] {
        let mut source = String::from("fn leaf() -> i64 { return 1; }\n");
        for index in 0..size {
            source.push_str(&format!("fn other{index}() -> i64 {{ return leaf(); }}\n"));
        }
        source.push_str("fn main() {}\n");
        let path = root.join("main.wi");
        std::fs::write(&path, &source).unwrap();
        let map = SourceMap::new(path.to_str().unwrap(), &source);
        let mut inputs = CompilerInputs::native(CompilerOptions::debug(), root.clone());
        inputs.resident_check = true;
        let frontend = crate::run_frontend_revision(
            &source,
            &root,
            &map,
            inputs,
            &mut crate::diagnostics::HumanEmitter,
            None,
            None,
        )
        .unwrap();
        let retained = RetainedFrontend::new(frontend).unwrap();
        let _counts = crate::query_stats::Session::start(true, false);
        let region = retained
            .evaluate(UnitId::ENTRY, parse("fn leaf() -> i64 { return 2; }"))
            .unwrap();
        assert!(region.diagnostics.is_empty(), "{:?}", region.diagnostics);
        assert_eq!(region.body_checks, 1);
        assert_eq!(crate::query_stats::frontend_work().0, 0);
        assert!(
            retained.same_effects(UnitId::ENTRY, FunctionId::free("leaf"), &region),
            "old={:?}/{:?}; new={:?}/{:?}",
            retained
                .frontend
                .db
                .effects
                .effect_capabilities(UnitId::ENTRY, FunctionId::free("leaf")),
            retained
                .frontend
                .db
                .effects
                .effect_evidence(UnitId::ENTRY, FunctionId::free("leaf")),
            region
                .effects
                .effect_capabilities(UnitId::ENTRY, FunctionId::free("leaf")),
            region
                .effects
                .effect_evidence(UnitId::ENTRY, FunctionId::free("leaf"))
        );
        let delta = retained
            .frontend
            .db
            .effects
            .region_delta(UnitId::ENTRY, &[FunctionId::free("leaf")], &region.effects)
            .unwrap();
        assert!(delta.affected.is_empty());
        assert_eq!(delta.recomputed, 0);
        assert_eq!(delta.compared, 2);
        retained.frontend.db.effects.accept_region(delta);
        let region = retained
            .evaluate(
                UnitId::ENTRY,
                parse("fn other0() -> i64 { let a = 2; return leaf(); }"),
            )
            .unwrap();
        assert!(region.diagnostics.is_empty(), "{:?}", region.diagnostics);
        assert!(retained.same_effects(UnitId::ENTRY, FunctionId::free("other0"), &region));
        let delta = retained
            .frontend
            .db
            .effects
            .region_delta(
                UnitId::ENTRY,
                &[FunctionId::free("other0")],
                &region.effects,
            )
            .unwrap();
        assert!(delta.affected.is_empty());
        assert_eq!(delta.recomputed, 0);
        retained.frontend.db.effects.accept_region(delta);
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn retained_check_recomputes_only_bodies_naming_methods_with_type_parameters() {
    // Expansion strips the templates of methods with their own type
    // parameters from the retained classes and interfaces. A reparsed body
    // that names one is handed to the authoritative frontend (a recompute,
    // never an accepted or rejected candidate); any other edit in the same
    // project stays incremental. Covers a class method, a static method and
    // a bound-only interface with a generic caller.
    let symbols = crate::semantic::ids::SymbolInterner::new();
    let _symbols = symbols.enter();
    let project = Project::new();
    for (declarations, call, edited_call) in [
        (
            "class U { pub init(self) {} pub fn id<T>(self, t: T) -> T { return t; } }\nfn main() { let u = new U(); println(u.id(1)); println(leaf()); }\n",
            "u.id(1)",
            "u.id(5)",
        ),
        (
            "class U { pub static fn id<T>(t: T) -> T { return t; } }\nfn main() { println(U::id(1)); println(leaf()); }\n",
            "U::id(1)",
            "U::id(5)",
        ),
        (
            "interface M { fn id<T>(self, t: T) -> T; }\nclass K implements M { pub init(self) {} pub fn id<T>(self, t: T) -> T { return t; } }\nfn twice<X: M>(x: X) -> i64 { return x.id(1) + x.id(1); }\nfn main() { println(twice(new K())); println(leaf()); }\n",
            "x.id(1) + x.id(1)",
            "x.id(5) + x.id(1)",
        ),
    ] {
        let source = format!("fn leaf() -> i64 {{ return 1; }}\n{declarations}");
        // An unrelated edit is accepted incrementally, twice in a row.
        let mut retained = RetainedFrontend::new(project.frontend(&source)).unwrap();
        let first = source.replacen("return 1;", "return 2;", 1);
        assert!(
            retained
                .update_source(UnitId::ENTRY, first.clone())
                .unwrap(),
            "{declarations}"
        );
        assert!(retained.rejected.is_none(), "{declarations}");
        let second = first.replacen("return 2;", "return 3;", 1);
        assert!(
            retained
                .update_source(UnitId::ENTRY, second.clone())
                .unwrap(),
            "{declarations}"
        );
        // A body that names the method is recomputed, not re-checked
        // against the stripped declarations.
        assert!(
            !retained
                .update_source(UnitId::ENTRY, second.replacen(call, edited_call, 1))
                .unwrap(),
            "{declarations}"
        );
        assert!(retained.rejected.is_none(), "{declarations}");
    }
}

#[test]
fn array_evidence_witness_replay_preserves_source_coordinate_provenance() {
    use crate::diagnostics::{ErrorCode, FileId, Label, Severity};
    for file in [0, 1] {
        for start in [10, 100, 1000] {
            for offset in [1, 20] {
                for replay in [false, true] {
                    let origin = Span::in_file(FileId(file), start, start + 8, 1, start + 1);
                    let witness = Span::in_file(FileId(file), start + 2, start + 4, 1, start + 3);
                    let mut diagnostic =
                        Diagnostic::new(Severity::Error, ErrorCode::E0301, "write")
                            .with_label(Label::secondary(witness, "callee writes here"))
                            .with_array_evidence_witness(witness);
                    if replay {
                        diagnostic =
                            serde_json::from_value(serde_json::to_value(&diagnostic).unwrap())
                                .unwrap();
                    }
                    let current = Span {
                        start: start + offset,
                        end: start + offset + 8,
                        col: start + offset + 1,
                        ..origin
                    };
                    for span in diagnostic_spans(&mut diagnostic) {
                        rebase(origin, current, span);
                    }
                    assert_eq!(
                        diagnostic.array_evidence_witness,
                        Some(diagnostic.labels[0].span)
                    );
                    assert_eq!(diagnostic.labels[0].span.start, witness.start + offset);
                    assert!(
                        serde_json::to_value(diagnostic.public_view())
                            .unwrap()
                            .get("array_evidence_witness")
                            .is_none()
                    );
                    let restored: Diagnostic =
                        serde_json::from_value(serde_json::to_value(&diagnostic).unwrap()).unwrap();
                    assert_eq!(diagnostic, restored);
                }
            }
        }
    }
}
