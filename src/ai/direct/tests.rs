use super::*;
thread_local! {
    pub(super) static INHERITED_SYMBOL_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static INHERITED_HINT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static INHERITED_SCOPE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static INHERITED_POINT_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn inherited_selector_scopes_scale_without_owner_times_scope_walks() {
    for n in [16usize, 64, 256, 1024] {
        for shape in ["chain", "fanout", "fragmented"] {
            let points: Vec<_> = (0..n).map(|i| i * 2).collect();
            let scopes = (0..n).map(|i| match shape {
                "chain" => (i * 2, n * 2),
                "fanout" => (i * 2, i * 2 + 1),
                _ => (i * 2 + 1, i * 2 + 2),
            });
            INHERITED_SCOPE_VISITS.set(0);
            INHERITED_POINT_PROBES.set(0);
            let rank = inherited_member_rank(scopes, &points);
            assert_eq!(
                rank,
                match shape {
                    "chain" => Some(2),
                    "fanout" => Some(1),
                    _ => None,
                }
            );
            assert_eq!(INHERITED_SCOPE_VISITS.get(), n);
            assert!(INHERITED_POINT_PROBES.get() <= n * (n.ilog2() as usize + 2));
            println!(
                "shape={shape} owners={n} scopes={} point_probes={}",
                INHERITED_SCOPE_VISITS.get(),
                INHERITED_POINT_PROBES.get()
            );
        }
    }
    assert_eq!(inherited_member_rank([(1, 2)].into_iter(), &[]), None);
    assert_eq!(inherited_member_rank([(0, 2)].into_iter(), &[2]), None);
}

#[test]
fn inherited_field_suggestions_scan_symbols_and_history_once() {
    for n in [16, 64, 256] {
        for shape in ["chain", "fanout", "fragmented"] {
            let mut snapshot = Snapshot {
                edit_context: None,
                version: 1,
                compiler: storage::compiler_stamp(),
                compatibility: String::new(),
                workspace: "/virtual".into(),
                revision: String::new(),
                sources: BTreeMap::new(),
                semantic: Default::default(),
                functions: vec![],
            };
            let mut hints = Vec::new();
            for i in 0..n {
                let path = format!("/virtual/m{i}.wi");
                snapshot.sources.insert(path.clone(), hash("x"));
                for (kind, name, start) in [
                    (SymbolKind::Class, "Leaf", 0),
                    (SymbolKind::Field, "Root::renamed", 1),
                ] {
                    let id = format!("{i}-{kind}");
                    if kind == SymbolKind::Class {
                        snapshot
                            .semantic
                            .selector_owners
                            .insert(id.clone(), vec![i * 2]);
                    } else {
                        let scope = match shape {
                            "chain" => (i * 2, n * 2),
                            "fanout" => (i * 2, i * 2 + 1),
                            _ => (i * 2 + 1, i * 2 + 2),
                        };
                        snapshot
                            .semantic
                            .rename_scopes
                            .insert(id.clone(), vec![scope]);
                    }
                    snapshot.semantic.symbols.push(symbols::Symbol {
                        identity: None,
                        id,
                        name: name.into(),
                        source_name: Some(name.into()),
                        origin: Default::default(),
                        kind,
                        location: Some(Location {
                            display: None,
                            path: path.clone(),
                            start,
                            end: start + 1,
                        }),
                        ty: None,
                        details: symbols::DeclarationDetails {
                            is_public: i % 2 == 0,
                            ..Default::default()
                        },
                    });
                }
                hints.push(edit::RenameHint {
                    selector: format!("m{i}::Root::value"),
                    path,
                    start: 1,
                    digest: String::new(),
                });
            }
            snapshot.revision = snapshot.digest().unwrap();
            let session = DirectSession::new(snapshot).unwrap();
            for _ in 0..3 {
                INHERITED_SYMBOL_VISITS.set(0);
                INHERITED_HINT_VISITS.set(0);
                INHERITED_SCOPE_VISITS.set(0);
                INHERITED_POINT_PROBES.set(0);
                let candidates = session.inherited_member_suggestions(
                    "Leaf::value",
                    &SelectorFilter::default(),
                    &hints,
                );
                assert_eq!(candidates.len(), if shape == "fragmented" { 0 } else { 5 });
                assert!(
                    candidates
                        .iter()
                        .all(|c| c.kind == SymbolKind::Field
                            && c.selector.ends_with("Root::renamed"))
                );
                assert_eq!(INHERITED_SYMBOL_VISITS.get(), n * 4);
                assert_eq!(INHERITED_HINT_VISITS.get(), n);
                assert_eq!(INHERITED_SCOPE_VISITS.get(), n);
                assert!(INHERITED_POINT_PROBES.get() <= n * (n.ilog2() as usize + 2));
            }
            println!(
                "shape={shape} owners={n} symbols={} hints={} scopes={} probes={}",
                INHERITED_SYMBOL_VISITS.get(),
                INHERITED_HINT_VISITS.get(),
                INHERITED_SCOPE_VISITS.get(),
                INHERITED_POINT_PROBES.get()
            );
        }
    }
}

thread_local! { pub(super) static CONSTRUCTOR_MATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[test]
fn constructor_local_aliases_scan_each_candidate_once() {
    for n in [16, 64, 256] {
        for depth in [1, 16, 64] {
            let owner = format!("{}C", "nested::".repeat(depth));
            let mut snapshot = Snapshot {
                edit_context: None,
                version: 1,
                compiler: storage::compiler_stamp(),
                compatibility: String::new(),
                workspace: "/virtual".into(),
                revision: String::new(),
                sources: BTreeMap::from([("/virtual/main.wi".into(), hash("x".repeat(n)))]),
                semantic: Default::default(),
                functions: vec![],
            };
            snapshot.semantic.symbols = (0..n)
                .map(|i| symbols::Symbol {
                    identity: None,
                    id: format!("local{i}"),
                    name: "value".into(),
                    source_name: Some(if i % 2 == 0 {
                        format!("{owner}::init#{i}::value@{i}")
                    } else {
                        format!("{owner}::init#{i}::value")
                    }),
                    origin: Default::default(),
                    kind: SymbolKind::Binding,
                    location: Some(Location {
                        display: None,
                        path: "/virtual/main.wi".into(),
                        start: i,
                        end: i + 1,
                    }),
                    ty: None,
                    details: Default::default(),
                })
                .collect();
            snapshot.revision = snapshot.digest().unwrap();
            let mut session = DirectSession::new(snapshot).unwrap();
            CONSTRUCTOR_MATCHES.set(0);
            let Resolution::Ambiguous { candidates } = session
                .resolve_typed(
                    &format!("main::{owner}::init::value"),
                    &SelectorFilter::default(),
                )
                .unwrap()
            else {
                panic!("all overloads must remain candidates")
            };
            assert_eq!(candidates.len(), n);
            assert_eq!(CONSTRUCTOR_MATCHES.get(), n);
            let selectors: std::collections::HashSet<_> =
                candidates.iter().map(|c| &c.selector).collect();
            assert_eq!(selectors.len(), n);
            println!(
                "overloads={n} depth={depth} alias_checks={} distinct_candidates={}",
                CONSTRUCTOR_MATCHES.get(),
                selectors.len()
            );
        }
    }
}

#[test]
fn constructor_local_aliases_preserve_scope_and_explicit_ordinals() {
    for (local, selector, expected) in [
        ("m::C::init#0::x", "m::C::init::x", true),
        ("m::C::init#12::x", "C::init::x", true),
        ("m::C::init#12::x", "init::x", true),
        ("m::C::init#0::x", "m::D::init::x", false),
        ("m::C::init#0::x", "m::C::init::y", false),
        ("m::C::init#0::x", "C::init#1::x", false),
        ("m::C::other#0::x", "C::other::x", false),
        ("m::C::init#::x", "C::init::x", false),
        ("m::C::init#x::x", "C::init::x", false),
        ("m::C::init::x", "C::init::x", false),
        ("m::C::init#0::x", "x", false),
        ("x", "init::x", false),
    ] {
        assert_eq!(
            constructor_local_matches(local, selector),
            expected,
            "{local} / {selector}"
        );
    }
}

#[test]
fn default_method_projection_is_linear_and_unions_copy_evidence() {
    use super::super::effect_states::{
        EffectState, EvidenceKind, State, UnknownReason, UnknownReasonCode,
    };
    for n in [16, 64, 256, 1024] {
        let location = Location {
            display: None,
            path: "/virtual/main.wi".into(),
            start: 0,
            end: 8,
        };
        let mut snapshot = Snapshot {
            edit_context: None,
            version: 1,
            compiler: storage::compiler_stamp(),
            compatibility: String::new(),
            workspace: "/virtual".into(),
            revision: String::new(),
            sources: BTreeMap::from([(location.path.clone(), hash("flatxxxx"))]),
            semantic: Default::default(),
            functions: (0..n)
                .map(|i| Function {
                    synthetic_kind: if i == 0 {
                        crate::qualified_name::SyntheticKind::InterfaceDefault
                    } else {
                        crate::qualified_name::SyntheticKind::Source
                    },
                    identity: None,
                    source_name: None,
                    body_id: None,
                    body_location: None,
                    rename_calls: vec![],
                    rename_imports: vec![],
                    id: format!("f{i}"),
                    module: location.path.clone(),
                    name: if i == 0 {
                        "Shape::$default$flat".into()
                    } else {
                        format!("Copy{i}::flat")
                    },
                    locations: vec![location.clone()],
                    synthetic: false,
                    fingerprint: String::new(),
                    body_fingerprint: String::new(),
                    callees: vec![],
                    runtime_effects: 0,
                    unknown: false,
                    unresolved: vec![],
                })
                .collect(),
        };
        snapshot.semantic.symbols.push(symbols::Symbol {
            origin: Default::default(),
            identity: None,
            id: "f0".into(),
            name: "flat".into(),
            source_name: Some("Shape::flat".into()),
            details: Default::default(),
            kind: SymbolKind::Method,
            location: Some(location),
            ty: None,
        });
        snapshot.revision = snapshot.digest().unwrap();
        let digest = snapshot.revision.clone();
        let session = DirectSession::new(snapshot).unwrap();
        assert_eq!(session.source_methods.len(), n);
        assert_eq!(session.default_methods.len(), 1);
        for reverse in [false, true] {
            let mut nodes: Vec<_> = (0..n)
                .map(|i| super::super::graph::ImpactNode {
                    interactions: None,
                    identity: None,
                    id: format!("f{i}"),
                    level: 3,
                    distance: n - i,
                    graph_distance: n - i,
                    effects: [1, 2]
                        .into_iter()
                        .map(|effect| EffectState {
                            assumption: None,
                            effect,
                            evidence_kind: EvidenceKind::Unknown,
                            state: if effect == 1 && i == n - 1 {
                                State::May
                            } else {
                                State::Unknown
                            },
                            unknown_reasons: vec![UnknownReason {
                                code: if i % 2 == 0 {
                                    UnknownReasonCode::IndirectCall
                                } else {
                                    UnknownReasonCode::MissingBody
                                },
                                callee: None,
                                fallback: Vec::new(),
                                location: None,
                            }],
                            witness: None,
                        })
                        .collect(),
                    selector: None,
                    kind: None,
                    relation: None,
                })
                .collect();
            if reverse {
                nodes.reverse();
            }
            let visits = session.project_method_nodes(&mut nodes);
            assert_eq!(visits, n + 2 * (n - 1));
            assert_eq!(nodes.len(), 1);
            assert_eq!(nodes[0].id, "f0");
            assert_eq!(nodes[0].distance, 1);
            assert_eq!(nodes[0].level, 2);
            assert_eq!(nodes[0].effects[0].state, State::May);
            assert_eq!(nodes[0].effects[1].state, State::Unknown);
            assert_eq!(nodes[0].effects[1].unknown_reasons.len(), 2);
            println!(
                "default-projection copies={n} reverse={reverse} visits={visits} emitted={}",
                nodes.len()
            );
        }
        assert_eq!(session.snapshot().digest().unwrap(), digest);
    }
}

#[test]
fn type_parameter_position_miss_never_mislabels_identifiers() {
    let text = "T fn (  // 型\n";
    let mut snapshot = Snapshot {
        edit_context: None,
        version: 1,
        compiler: storage::compiler_stamp(),
        compatibility: String::new(),
        workspace: "/virtual".into(),
        revision: String::new(),
        sources: BTreeMap::new(),
        semantic: Default::default(),
        functions: vec![],
    };
    snapshot.revision = snapshot.digest().unwrap();
    let mut session = DirectSession::new(snapshot).unwrap();
    session
        .sources
        .insert("/virtual/main.wi".into(), SourceIndex::new(text.into()));
    for (byte, found) in [
        (0, "token `T`"),
        (2, "token `fn`"),
        (5, "token `(`"),
        (6, "whitespace"),
        (8, "a comment"),
        (11, "a comment"),
        (14, "end of line"),
    ] {
        let reason = session
            .missing_symbol_reason("/virtual/main.wi", byte)
            .unwrap();
        assert!(reason.contains(found), "{reason}");
        assert!(
            reason.contains("No semantic declaration or reference"),
            "{reason}"
        );
        assert!(
            !reason.contains("Place the cursor on an identifier"),
            "{reason}"
        );
    }
}

#[test]
fn cached_effects_locations_use_guarded_entry_and_verify_revision() {
    let path = "/virtual/entry.wi";
    let text = "fn main() {}";
    let mut snapshot = Snapshot {
        edit_context: None,
        version: 1,
        compiler: storage::compiler_stamp(),
        compatibility: String::new(),
        workspace: "/virtual".into(),
        revision: String::new(),
        sources: BTreeMap::from([(path.into(), hash(text))]),
        semantic: Default::default(),
        functions: vec![],
    };
    snapshot.revision = snapshot.digest().unwrap();
    let mut session = DirectSession::new(snapshot).unwrap();
    session.bind_cached_entry(crate::diagnostics::SourceMap::new(path, "changed"));
    assert!(
        session
            .source(path)
            .err()
            .unwrap()
            .to_string()
            .contains("stale")
    );
    session.bind_cached_entry(crate::diagnostics::SourceMap::new(path, text));
    assert_eq!(session.source(path).unwrap().position(3).unwrap(), (1, 4));
    assert_eq!(session.source(path).unwrap().position(4).unwrap(), (1, 5));
}

#[test]
fn bundled_source_locations_use_embedded_bytes_and_verify_hash() {
    let path = "<std>/collections.wi";
    let mut snapshot = Snapshot {
        edit_context: None,
        version: 1,
        compiler: storage::compiler_stamp(),
        compatibility: String::new(),
        workspace: "/virtual".into(),
        revision: String::new(),
        sources: BTreeMap::from([(path.into(), hash(bundled_source(path).unwrap()))]),
        semantic: Default::default(),
        functions: vec![],
    };
    snapshot.revision = snapshot.digest().unwrap();
    let mut session = DirectSession::new(snapshot).unwrap();
    assert_eq!(
        session.location(&format!("{path}:1:1")).unwrap(),
        Some((path.into(), 0))
    );
    assert!(session.location("<std>/missing.wi:1:1").is_err());
    session.sources.clear();
    session
        .session
        .snapshot
        .sources
        .insert(path.into(), "stale".into());
    let error = session.location(&format!("{path}:1:1")).unwrap_err();
    assert!(error.to_string().contains("stale: source changed"));
}

#[test]
fn lambda_projection_deduplicates_positions_and_preserves_snapshot() {
    for n in [16usize, 64, 256, 1024] {
        let path = "/virtual/main.wi";
        let text = "日|| 1;\r\n".repeat(n);
        let mut snapshot = Snapshot {
            edit_context: None,
            version: 1,
            compiler: storage::compiler_stamp(),
            compatibility: String::new(),
            workspace: "/virtual".into(),
            revision: String::new(),
            sources: BTreeMap::from([(path.into(), hash(&text))]),
            semantic: Default::default(),
            functions: (0..n)
                .map(|i| {
                    let start = i * "日|| 1;\r\n".len() + "日".len();
                    Function {
                        synthetic_kind: crate::qualified_name::SyntheticKind::Lambda,
                        identity: None,
                        source_name: None,
                        body_id: None,
                        body_location: None,
                        rename_calls: vec![],
                        rename_imports: vec![],
                        id: format!("f{i}"),
                        module: path.into(),
                        name: format!("<lambda main@{start}:{}>", start + 4),
                        locations: vec![Location {
                            display: None,
                            path: path.into(),
                            start,
                            end: start + 4,
                        }],
                        synthetic: false,
                        fingerprint: String::new(),
                        body_fingerprint: String::new(),
                        callees: vec![],
                        runtime_effects: 0,
                        unknown: false,
                        unresolved: vec![],
                    }
                })
                .collect(),
        };
        snapshot.revision = snapshot.digest().unwrap();
        let before = snapshot.revision.clone();
        let mut session = DirectSession::new(snapshot).unwrap();
        session.sources.insert(path.into(), SourceIndex::new(text));
        let mut once = 0;
        for repeats in [1, 8] {
            session.sources[path].search_steps.set(0);
            use super::super::{
                evidence::{ExplainedEffect, Witness, WitnessKind},
                query_result::{EffectResult, QueryData, Status},
            };
            let facts = (0..n * repeats)
                .map(|i| {
                    let id = format!("f{}", i % n);
                    let mut witness = Witness::new(WitnessKind::RuntimeCapability);
                    witness.owner = Some(id.clone());
                    ExplainedEffect::new(1, witness, id)
                })
                .collect();
            let effects = EffectResult {
                interactions: None,
                schema: super::super::effect_states::SCHEMA,
                effects: vec![],
                reason: None,
                assumptions: None,
                unknown_causes: None,
                bounds: None,
                effect_evidence: Some(facts),
                builtin_path_count: None,
                no_panic: None,
                witness: None,
                compiler_witnesses: None,
                meaning: None,
                flow_fallbacks: Vec::new(),
            };
            let mut result = DirectQueryResult::new(
                Status::Ok,
                DirectQueryData::Semantic(QueryData::Effects(effects)),
            );
            session
                .display_function_targets(&mut result, false)
                .unwrap();
            for (i, fact) in result
                .effects()
                .unwrap()
                .effect_evidence
                .as_ref()
                .unwrap()
                .iter()
                .enumerate()
            {
                let anchor = format!("main.wi:{}:2", i % n + 1);
                assert_eq!(fact.via_function.as_deref(), Some(anchor.as_str()));
                assert_eq!(
                    fact.witness.as_ref().unwrap().owner.as_deref(),
                    Some(anchor.as_str())
                );
            }
            let steps = session.sources[path].search_steps.get();
            if repeats == 1 {
                once = steps;
            } else {
                assert_eq!(steps, once);
            }
            let bound = n * 2 * ((n * 10).ilog2() as usize + 2);
            assert!(steps <= bound);
            println!(
                "lambda-projection lambdas={n} rows={} position_search_steps={steps} bound={bound}",
                n * repeats
            );
        }
        assert_eq!(session.snapshot().digest().unwrap(), before);
        assert_eq!(session.sources.len(), 1);
    }
}
#[test]
fn repeated_positions_have_linear_indexes_and_logarithmic_lookup_work() {
    for size in [16usize, 64, 256, 1024] {
        for fragment in ["日", "日\r\n"] {
            let index = SourceIndex::new(fragment.repeat(size));
            let positions = index.characters.len();
            assert!(positions <= index.text.len() + 1);
            assert_eq!(index.lines.len(), index.line_characters.len());
            for &byte in &index.characters {
                index.position(byte).unwrap();
            }
            let bound = positions * 2 * (positions.ilog2() as usize + 2);
            assert!(index.search_steps.get() <= bound);
            println!(
                "source-index chars={positions} lines={} lookups={positions} search_steps={} bound={bound}",
                index.lines.len(),
                index.search_steps.get()
            );
        }
    }
}
#[test]
fn source_positions_report_exact_ranges_at_boundaries() {
    for text in [
        "",
        "a",
        "日本😀",
        "e\u{301}",
        "\r",
        "\n",
        "\r\n",
        "a\n\n日\r\nlast\r",
        "a\r\r\n",
    ] {
        let source = SourceIndex::new(text.into());
        let lines: Vec<_> = text.split('\n').collect();
        for line in [0, lines.len() + 1, usize::MAX] {
            for column in [0, 7, usize::MAX] {
                assert_eq!(
                    source.byte(line, column).unwrap_err().to_string(),
                    format!(
                        "invalid-location: line is out of range: requested line {line}, column {column}; source has {} lines (valid line range: 1..={})",
                        lines.len(),
                        lines.len()
                    ),
                    "source {text:?}",
                );
            }
        }
        let mut start = 0;
        for (i, raw) in lines.iter().enumerate() {
            let line = i + 1;
            let content = raw.strip_suffix('\r').unwrap_or(raw);
            let max_column = content.chars().count() + 1;
            for column in [0, max_column + 1, usize::MAX] {
                assert_eq!(
                    source.byte(line, column).unwrap_err().to_string(),
                    format!(
                        "invalid-location: column is out of range: requested line {line}, column {column}; valid column range: 1..={max_column} (Unicode scalar values, end-of-line position included)"
                    ),
                    "source {text:?}",
                );
            }
            for (i, byte) in content
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(content.len()))
                .enumerate()
            {
                assert_eq!(
                    source.byte(line, i + 1).unwrap(),
                    start + byte,
                    "source {text:?}"
                );
            }
            start += raw.len() + 1;
        }
    }
}
#[test]
fn source_positions_are_strict_and_unicode_aware() {
    let source = SourceIndex::new("a日本😀\r\n\nlast\n".into());
    for (line, column, byte) in [
        (1, 1, 0),
        (1, 2, 1),
        (1, 3, 4),
        (1, 4, 7),
        (1, 5, 11),
        (2, 1, 13),
        (3, 1, 14),
        (3, 5, 18),
        (4, 1, 19),
    ] {
        assert_eq!(source.byte(line, column).unwrap(), byte);
        assert_eq!(source.position(byte).unwrap(), (line, column));
    }
    for (line, column) in [(0, 1), (1, 0), (1, 6), (2, 2), (4, 2), (5, 1)] {
        assert!(source.byte(line, column).is_err());
    }
    for byte in [2, 3, 5, 6, 8, 9, 10, 20] {
        assert!(source.position(byte).is_err());
    }
    assert_eq!(
        split_location("C:\\work\\main.wi:12:3"),
        Some(("C:\\work\\main.wi", "12", "3"))
    );
    assert_eq!(split_location("order::Order::qty"), None);
    assert_eq!(SourceIndex::new(String::new()).byte(1, 1).unwrap(), 0);
}
