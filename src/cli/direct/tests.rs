use super::*;

use willow_compiler::ai::{
    self,
    evidence::{Cause, ExplainedEffect},
    query_result::{EffectBounds, EffectResult, UnknownCause},
};

// Fixtures omit byte offsets when only presentation coordinates matter.
fn fixture_locations(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if object.get("path").is_some_and(Value::is_string) {
                object.entry("start").or_insert(json!(0));
                object.entry("end").or_insert(json!(0));
            }
            for value in object.values_mut() {
                fixture_locations(value);
            }
        }
        Value::Array(values) => {
            for value in values {
                fixture_locations(value);
            }
        }
        _ => {}
    }
}
fn fixture_location(value: &Value) -> Option<ai::Location> {
    if value.is_null() {
        return None;
    }
    let mut value = value.clone();
    fixture_locations(&mut value);
    Some(serde_json::from_value(value).unwrap())
}
fn fixture_cause(value: &Value) -> Cause {
    let mut value = value.clone();
    fixture_locations(&mut value);
    serde_json::from_value(value).unwrap()
}
fn fixture_fact(value: &Value) -> ExplainedEffect {
    let witness = value.get("witness").filter(|v| !v.is_null()).map(|v| {
        let mut v = v.clone();
        v.as_object_mut()
            .unwrap()
            .entry("kind")
            .or_insert(json!("unknown"));
        fixture_locations(&mut v);
        serde_json::from_value(v).unwrap()
    });
    ExplainedEffect {
        effect: value["effect"].as_u64().unwrap() as u16,
        status: value["status"].as_str().map(Into::into),
        witness,
        via_function: value["via_function"].as_str().map(str::to_owned),
        reason: value["reason"].as_str().map(str::to_owned),
        paths: None,
        task_relationship: None,
        call_chain: value.get("call_chain").map(|chain| {
            serde_json::from_value::<Vec<String>>(chain.clone())
                .unwrap()
                .into()
        }),
    }
}
fn fixture_effects(value: &Value) -> EffectResult {
    EffectResult {
        interactions: None,
        schema: "willow.effects.v4",
        effects: Vec::new(),
        reason: None,
        assumptions: None,
        unknown_causes: value["unknown_causes"].as_array().map(|causes| {
            causes
                .iter()
                .map(|cause| UnknownCause {
                    function: String::new(),
                    name: cause["name"].as_str().unwrap().into(),
                    module: String::new(),
                    locations: cause["locations"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|location| fixture_location(location).unwrap())
                        .collect(),
                    unresolved: Vec::new(),
                    call_sites: None,
                    caller_location: fixture_location(&cause["caller_location"]),
                    reason: None,
                })
                .collect()
        }),
        bounds: value.get("bounds").map(|bounds| EffectBounds {
            runtime: bounds["runtime"].as_u64().unwrap() as u16,
            compiler: bounds["compiler"].as_u64().map(|bits| bits as u16),
            judged: None,
        }),
        effect_evidence: value["effect_evidence"]
            .as_array()
            .map(|facts| facts.iter().map(fixture_fact).collect()),
        compiler_witnesses: value.get("compiler_witnesses").map(|facts| {
            facts
                .as_array()
                .map(|facts| facts.iter().map(fixture_fact).collect())
        }),
        builtin_path_count: None,
        no_panic: None,
        witness: None,
        meaning: value["meaning"].as_str().map(|meaning| {
            assert_eq!(meaning, "");
            ""
        }),
        flow_fallbacks: Vec::new(),
    }
}
fn fixture_selected() -> willow_compiler::ai::direct::SelectedSymbol {
    use willow_compiler::ai::direct::SelectedSymbol;
    SelectedSymbol {
        id: "α猫".into(),
        identity: None,
        kind: SymbolKind::Function,
        location: None,
        name: "α猫".into(),
        qualified_name: None,
        selector: "α猫".into(),
        position_selector: None,
        is_static: None,
        call_form: None,
    }
}

#[test]
fn ambiguity_hints_scale_per_candidate_and_survive_output_caps() {
    let mut options = Options::parse(&["symbol".into(), "shared".into()]).unwrap();
    for n in [2, 16, 128, 1024] {
        let candidates = (0..n)
            .map(|i| {
                let mut selected = fixture_selected();
                selected.selector = format!("module::Owner{i}::shared");
                selected.position_selector = Some(format!("src/猫 file.wi:{}:1", i + 1));
                selected
            })
            .collect();
        let mut output = CommandOutput::new(DirectCommand::Symbol, Status::Ambiguous);
        output.result = Some(CommandResult::Query(Box::new(DirectQueryResult::new(
            Status::Ambiguous,
            DirectQueryData::Ambiguous { candidates },
        ))));
        options.max_chars = None;
        let text = human(&output, &options);
        assert_eq!(text.matches("hint: retry").count(), n);
        assert_eq!(text.matches("position selector").count(), n);
        assert_eq!(human_items(&output, &options).len(), n + 1);
        for format in [
            OutputFormat::Human,
            OutputFormat::Json,
            OutputFormat::Ndjson,
        ] {
            options.format = format;
            options.max_chars = Some(1400);
            let capped = render(&output, &options).unwrap();
            assert!(capped.chars().count() <= 1400);
            if format == OutputFormat::Human {
                for line in capped.lines().filter(|line| line.starts_with("  ")) {
                    assert!(line.contains("--kind function"), "{line}");
                    assert!(line.contains("position selector"), "{line}");
                }
            } else {
                let value: Value = serde_json::from_str(&capped).unwrap();
                for candidate in value["result"]["candidates"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    assert_eq!(candidate["kind"], "function");
                    assert!(candidate["selector"].is_string());
                    assert!(candidate["position_selector"].is_string());
                }
            }
        }
        println!(
            "candidates={n} hints={n} position_selectors={n} human_items={}",
            n + 1
        );
    }
}
fn fixture_diff(diffs: Vec<&str>) -> CommandOutput {
    let mut output = CommandOutput::new(DirectCommand::Rename, Status::Ok);
    output.result = Some(CommandResult::Diff {
        preview: RenamePreviewResult {
            preview: ai::edit::RenamePreview {
                status: Status::Ok,
                files_changed: 1,
                work: Default::default(),
                dry_run: true,
                revision: String::new(),
                changes: Some(
                    diffs
                        .into_iter()
                        .map(|diff| ai::edit::DiffChange {
                            path: "α猫.wi".into(),
                            diff: diff.into(),
                        })
                        .collect(),
                ),
            },
            edits: 3,
            declarations_updated: 1,
            references_updated: 2,
            selected: fixture_selected(),
        },
        summary: RenameSummary {
            files: 1,
            edits: 3,
            declarations: 1,
            references: 2,
            collisions: 0,
            unresolved: 0,
        },
    });
    output
}
fn fixture_command(command: DirectCommand) -> CommandOutput {
    if command == DirectCommand::Rename {
        return fixture_diff(vec!["--- α猫\n+++ β犬\n- old\n+ new\n"]);
    }
    let data = if command == DirectCommand::Impact {
        DirectQueryData::Impact {
            symbol: fixture_selected(),
            impact: ai::Impact {
                schema: "willow.impact.v1",
                rust_dependencies: Vec::new(),
                dependency_boundary: Vec::new(),
                external_dependencies: Vec::new(),
                revision: String::new(),
                nodes: ["α猫", "β犬"]
                    .into_iter()
                    .map(|name| ai::ImpactNode {
                        interactions: None,
                        identity: None,
                        id: name.into(),
                        level: 0,
                        distance: 0,
                        graph_distance: 0,
                        effects: Vec::new(),
                        selector: Some(name.into()),
                        kind: None,
                        relation: None,
                    })
                    .collect(),
                truncated: false,
                unknown: false,
                reason: None,
                edge_visits: 0,
            },
        }
    } else {
        DirectQueryData::Unknown {
            suggestions: vec!["α猫".into(), "β犬".into()],
            suggestion_candidates: Vec::new(),
        }
    };
    let mut result = DirectQueryResult::new(Status::Ok, data);
    result.selected = Some(fixture_selected());
    result.type_display = Some("α猫\"\\[]{}".into());
    let mut output = CommandOutput::new(command, Status::Ok);
    output.result = Some(CommandResult::Query(Box::new(result)));
    output
}
#[test]
fn borrowed_record_stream_writes_one_bounded_row_per_record() {
    #[derive(Default)]
    struct Writes {
        calls: usize,
        bytes: usize,
        largest: usize,
    }
    impl std::io::Write for Writes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            self.bytes += bytes.len();
            self.largest = self.largest.max(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let node = ai::ImpactNode {
        interactions: None,
        identity: None,
        id: "function:é猫".into(),
        level: 1,
        distance: 2,
        graph_distance: 3,
        effects: Vec::new(),
        selector: Some("main::é猫".into()),
        kind: None,
        relation: Some(ai::ImpactRelation::DirectCaller),
    };
    let record_bytes = serde_json::to_vec(&serde_json::to_value(&node).unwrap())
        .unwrap()
        .len();
    for count in [1, 64, 1024, 4096] {
        let mut destination = Writes::default();
        let mut output = StreamOutput::new(&mut destination, None);
        stream_json_rows(
            &mut output,
            std::iter::repeat_n(&node, count),
            0,
            encode_impact_row,
        )
        .unwrap();
        assert_eq!(output.total_boundaries, count);
        assert_eq!(destination.calls, 2 * count + 1);
        assert_eq!(destination.bytes, count * record_bytes + count + 1);
        assert_eq!(destination.largest, record_bytes);
    }
}

#[test]
fn literal_impact_encoding_preserves_dynamic_escaping_and_package_sources() {
    use willow_compiler::ai::query_result::{EffectState, EvidenceKind, State};
    let dynamic = "é猫\"\\\n\t";
    for source in [
        json!({"kind":"path", "path":dynamic}),
        json!({"kind":"git", "url":dynamic}),
        json!({"kind":"git_subdirectory", "url":dynamic, "path":dynamic}),
    ] {
        for revision in [None, Some(dynamic)] {
            let identity = serde_json::from_value(json!({
                "module": dynamic, "symbol": dynamic,
                "package":{"name":dynamic,"version":dynamic,"revision":revision,"source":source},
            }))
            .unwrap();
            let mut node = ai::ImpactNode {
                interactions: None,
                identity: Some(identity),
                id: dynamic.into(),
                level: usize::MAX,
                distance: 0,
                graph_distance: usize::MAX,
                effects: (0..8)
                    .map(|bit| EffectState {
                        assumption: None,
                        effect: 1u16 << bit,
                        evidence_kind: EvidenceKind::CompilerProven,
                        state: State::None,
                        unknown_reasons: Vec::new(),
                        witness: None,
                    })
                    .collect(),
                selector: None,
                kind: None,
                relation: None,
            };
            for kind in [
                None,
                Some(ai::ImpactKind::Lambda),
                Some(ai::ImpactKind::DefaultMethod),
            ] {
                node.kind = kind;
                for relation in [
                    None,
                    Some(ai::ImpactRelation::Definition),
                    Some(ai::ImpactRelation::DirectCaller),
                    Some(ai::ImpactRelation::IndirectCaller),
                ] {
                    node.relation = relation;
                    for selector in [None, Some(dynamic)] {
                        node.selector = selector.map(str::to_owned);
                        let mut bytes = Vec::new();
                        encode_impact_row(&mut bytes, &node).unwrap();
                        assert_eq!(
                            bytes,
                            serde_json::to_vec(&serde_json::to_value(&node).unwrap()).unwrap()
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn fixed_absent_effect_encodings_preserve_all_bits_and_rich_fallbacks() {
    use willow_compiler::ai::query_result::{
        EffectState, EvidenceKind, State, UnknownReason, UnknownReasonCode, WitnessEvidence,
    };
    for effect in [
        0, 1, 2, 3, 4, 7, 8, 16, 32, 64, 128, 255, 256, 512, 1024, 2048, 4096, 8192, 16384,
    ] {
        for state in [State::None, State::May, State::Unknown] {
            for evidence_kind in [
                EvidenceKind::CompilerProven,
                EvidenceKind::Unknown,
                EvidenceKind::Assumption,
            ] {
                let mut value: EffectState = EffectState {
                    assumption: None,
                    effect,
                    evidence_kind,
                    state,
                    unknown_reasons: Vec::new(),
                    witness: None,
                };
                let check = |value: &EffectState| {
                    assert_eq!(
                        serde_json::to_vec(&EffectJson(value)).unwrap(),
                        serde_json::to_vec(&serde_json::to_value(value).unwrap()).unwrap()
                    );
                };
                check(&value);
                value.unknown_reasons.push(UnknownReason {
                    code: UnknownReasonCode::MissingBody,
                    callee: Some("é猫".into()),
                    fallback: Vec::new(),
                    location: None,
                });
                check(&value);
                value.unknown_reasons.clear();
                value.witness = Some(WitnessEvidence {
                    function: "main::é猫".into(),
                    location: ai::Location {
                        path: "main.wi".into(),
                        start: 1,
                        end: 3,
                        display: None,
                    },
                    operation: None,
                });
                check(&value);
            }
        }
    }
    assert_eq!(
        ABSENT_EFFECT_JSON.len(),
        willow_abi::RuntimeEffects::BIT_COUNT as usize
    );
    assert!(
        ABSENT_EFFECT_JSON
            .iter()
            .map(|value| value.get().len())
            .sum::<usize>()
            < 2048
    );
}

#[test]
fn borrowed_identity_json_matches_all_sources_and_nullable_revisions() {
    use willow_compiler::package::{PackageIdentity, PackageSourceIdentity};
    for source in [
        PackageSourceIdentity::Path {
            path: std::path::PathBuf::from("local/é猫\"directory"),
        },
        PackageSourceIdentity::Git {
            url: "https://example.invalid/repo?q=é猫".into(),
        },
        PackageSourceIdentity::GitSubdirectory {
            url: "ssh://example.invalid/repo".into(),
            path: "nested/é猫".into(),
        },
    ] {
        for revision in [None, Some("revision-\"é猫".into())] {
            let identity = ai::SymbolIdentity {
                module: "mod::é猫".into(),
                symbol: "function:sample".into(),
                package: PackageIdentity {
                    name: "fixture".into(),
                    version: "1.0.0".into(),
                    source: source.clone(),
                    revision,
                },
            };
            assert_eq!(
                serde_json::to_vec(&SymbolIdentityJson::from(&identity)).unwrap(),
                serde_json::to_vec(&serde_json::to_value(&identity).unwrap()).unwrap()
            );
            assert_eq!(
                serde_json::to_vec(&PackageIdentityJson::from(&identity.package)).unwrap(),
                serde_json::to_vec(&serde_json::to_value(&identity.package).unwrap()).unwrap()
            );
            assert_eq!(
                serde_json::to_vec(&PackageSourceJson(&identity.package.source)).unwrap(),
                serde_json::to_vec(&serde_json::to_value(&identity.package.source).unwrap())
                    .unwrap()
            );
        }
    }
}

#[test]
fn borrowed_impact_and_reference_json_match_canonical_rich_records() {
    use willow_compiler::ai::{
        AssumedEffect, AssumptionKind, AssumptionLocation,
        query_result::{
            Assumption, EffectState, EvidenceKind, ReferenceCertainty, ReferenceRecord, State,
            UnknownReason, UnknownReasonCode, WitnessEvidence,
        },
    };
    let location = ai::Location {
        path: "src/é猫.wi".into(),
        start: 7,
        end: 19,
        display: Some(Box::new(ai::DisplayPosition { line: 3, column: 4 })),
    };
    let identity: ai::SymbolIdentity = serde_json::from_value(json!({
            "package":{"name":"fixture","version":"1.0.0","source":{"kind":"path","path":"/fixture"},"revision":null},
            "module":"main", "symbol":"function:sample"
        })).unwrap();
    let effects = [State::None, State::May, State::Unknown]
        .into_iter()
        .map(|state| EffectState {
            assumption: Some(Assumption {
                effect: AssumedEffect::NoIo,
                function: "foreign::sample".into(),
                kind: AssumptionKind::Assumption,
                location: Some(AssumptionLocation {
                    display: location.display.clone(),
                    end: 19,
                    path: Some(location.path.clone()),
                    start: 7,
                }),
            }),
            effect: 1,
            evidence_kind: EvidenceKind::Assumption,
            state,
            unknown_reasons: vec![UnknownReason {
                code: UnknownReasonCode::IndirectCall,
                callee: Some("callback".into()),
                fallback: vec!["flow-unknown".into()],
                location: Some(location.clone()),
            }],
            witness: Some(WitnessEvidence {
                function: "main::sample".into(),
                location: location.clone(),
                operation: None,
            }),
        })
        .collect::<Vec<_>>();
    for flags in 0..16 {
        let mut node = ai::ImpactNode {
            interactions: (flags & 8 != 0).then(|| serde_json::from_value(json!({"names":["store::db"],"unknown":false,"declaration":"uses { store::db }","declared":{"builtins":0,"markers":["store::db"],"parameters":[],"unknown_builtin":false,"unknown_custom":false}})).unwrap()),
            identity: (flags & 1 != 0).then(|| identity.clone()),
            id: "function:sample".into(),
            level: 2,
            distance: 3,
            graph_distance: 4,
            effects: effects.clone(),
            selector: (flags & 2 != 0).then(|| "main::sample".into()),
            kind: (flags & 4 != 0).then_some(ai::ImpactKind::Lambda),
            relation: (flags & 1 != 0).then_some(ai::ImpactRelation::IndirectCaller),
        };
        if flags == 0 {
            for effect in &mut node.effects {
                effect.assumption = None;
                effect.witness = None;
                effect.unknown_reasons.clear();
            }
        }
        assert_eq!(
            serde_json::to_vec(&ImpactJson(&node)).unwrap(),
            serde_json::to_vec(&serde_json::to_value(&node).unwrap()).unwrap()
        );
        let mut encoded = Vec::new();
        encode_impact_row(&mut encoded, &node).unwrap();
        assert_eq!(
            encoded,
            serde_json::to_vec(&serde_json::to_value(&node).unwrap()).unwrap()
        );
        let mut reference = ReferenceRecord {
            identity: node.identity.clone(),
            target: (flags & 1 != 0).then(|| "target".into()),
            location: location.clone(),
            role: "call".into(),
            ty: (flags & 2 != 0).then_some(None),
            certainty: (flags & 1 != 0).then_some(ReferenceCertainty::PossibleDispatch),
            reason: (flags & 2 != 0).then(|| "reason".into()),
            function: (flags & 4 != 0).then(|| "main::sample".into()),
            operation: (flags & 4 != 0).then_some(None),
            fingerprint: (flags & 2 != 0).then(|| "fingerprint".into()),
            flow: (flags & 1 != 0).then_some(2),
            node: (flags & 4 != 0).then_some(5),
            occurrences: (flags & 2 != 0).then(|| vec![1, 3, 7]),
        };
        if flags & 4 == 0 {
            reference.location.display = None;
        }
        assert_eq!(
            serde_json::to_vec(&ReferenceJson(&reference)).unwrap(),
            serde_json::to_vec(&serde_json::to_value(&reference).unwrap()).unwrap()
        );
        for limit in [None, Some(80), Some(300), Some(1024)] {
            let mut output = Vec::new();
            let mut stream = StreamOutput::new(&mut output, limit);
            stream_json_rows(
                &mut stream,
                [&node, &node].into_iter(),
                0,
                encode_impact_row,
            )
            .unwrap();
            assert_eq!(stream.total_boundaries, 2);
            if limit.is_none() {
                assert_eq!(
                    output,
                    serde_json::to_vec(&serde_json::to_value([&node, &node]).unwrap()).unwrap()
                );
            }
        }
    }
}

#[test]
fn capped_stream_retains_bounded_metadata_as_output_grows() {
    for count in [64, 1024, 16384] {
        let mut output = Vec::new();
        let mut stream = StreamOutput::new(&mut output, Some(32));
        for _ in 0..count {
            stream.write_all(b"a\n").unwrap();
            stream.boundary(0);
        }
        assert!(stream.prefix.len() <= 33);
        assert!(stream.boundaries.len() <= 16);
        assert_eq!(stream.total_boundaries, count);
        stream.finish(false).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.chars().count() <= 32);
        let shown = text.lines().filter(|line| *line == "a").count();
        assert!(text.ends_with(&format!("... {} more\n", count - shown)));
    }
}

#[test]
fn streamed_output_matches_canonical_bytes_and_caps() {
    for command in [
        DirectCommand::Effects,
        DirectCommand::Symbol,
        DirectCommand::Impact,
    ] {
        let mut value = fixture_command(command);
        if command == DirectCommand::Effects {
            let Some(CommandResult::Query(query)) = &mut value.result else {
                unreachable!()
            };
            query.data = DirectQueryData::Semantic(QueryData::Effects(fixture_effects(&json!({
                "effect_evidence": [
                    {"effect":1,"reason":"α猫\"\\[]{}","call_chain":["α猫","β犬"]},
                    {"effect":2,"reason":"line\nsecond","call_chain":[]}
                ],
                "compiler_witnesses":[{"effect":1,"reason":"local","call_chain":["α猫"]}]
            }))));
        }
        let mut options = Options::parse(&[
            command.to_string(),
            "α猫".into(),
            "--all".into(),
            "--explain".into(),
        ])
        .unwrap();
        for format in [OutputFormat::Json, OutputFormat::Human] {
            options.format = format;
            for limit in [
                None,
                Some(0),
                Some(24),
                Some(50),
                Some(100),
                Some(250),
                Some(500),
                Some(5000),
            ] {
                options.max_chars = limit;
                let expected = render(&value, &options);
                let mut bytes = Vec::new();
                let actual = if format == OutputFormat::Human {
                    stream_human(&value, &options, &mut bytes)
                } else {
                    stream_json(&mut value, &mut bytes, limit)
                };
                assert_eq!(actual.is_ok(), expected.is_ok(), "{command} {limit:?}");
                if let Ok(expected) = expected {
                    assert_eq!(
                        String::from_utf8(bytes).unwrap(),
                        expected,
                        "{command} {limit:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn max_chars_all_commands_unicode_boundaries_and_compatibility() {
    for command in ["refs", "symbol", "type", "effects", "impact", "rename"] {
        let mut args = vec![command.into(), "α猫".into()];
        if command == "rename" {
            args.extend(["new".into(), "--dry-run".into(), "--diff".into()]);
        }
        let mut options = Options::parse(&args).unwrap();
        let value = json!({"schema":1,"kind":command,"status":"ok","result":{
            "files":1,"references":2,"collisions":0,"unresolved":0,
            "changes":[{"diff":"--- α猫\n+++ β犬\n- old\n+ new\n"}],
            "type_display":"α猫\"\\[]{}", "selected":{"selector":"α猫","kind":"function"},
            "suggestions":["α猫","β犬"], "impact":{"nodes":[{"selector":"α猫"},{"selector":"β犬"}]}
        }});
        let typed = fixture_command(options.command);
        for format in ["human", "json", "ndjson"] {
            options.format = OutputFormat::parse(format).unwrap();
            options.max_chars = None;
            let baseline = if format == "human" {
                render(&typed, &options)
            } else {
                render_json(&value, options.max_chars)
            }
            .unwrap();
            let expected = if format == "human" {
                human(&typed, &options)
            } else {
                serde_json::to_string(&value).unwrap()
            };
            assert_eq!(baseline, format!("{expected}\n"));
            let len = baseline.chars().count();
            for cap in 0..=len + 1 {
                options.max_chars = Some(cap);
                match if format == "human" {
                    render(&typed, &options)
                } else {
                    render_json(&value, options.max_chars)
                } {
                    Err(_) => assert!(cap < 40),
                    Ok(output) => {
                        assert!(
                            output.chars().count() <= cap,
                            "{command} {format} {cap}: {output}"
                        );
                        assert!(output.ends_with('\n'));
                        if cap >= len {
                            assert_eq!(output, baseline);
                        } else if format == "human" {
                            let (prefix, marker) = output.rsplit_once("... ").unwrap();
                            assert!(baseline.starts_with(prefix));
                            assert!(marker.ends_with(" more\n"));
                            let omitted: usize =
                                marker.trim_end_matches(" more\n").parse().unwrap();
                            assert!(omitted > 0);
                            if command == "rename" && prefix.contains("---") {
                                assert!(prefix.contains("+ new\n"));
                            }
                        } else {
                            let parsed: Value = serde_json::from_str(&output).unwrap();
                            assert_eq!(parsed["truncated"], true);
                            assert!(parsed["omitted"].as_u64().unwrap() > 0);
                            if let Some(items) = parsed["result"]["changes"].as_array() {
                                assert_eq!(items[0], value["result"]["changes"][0]);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn max_chars_item_counts_scale_linearly() {
    for count in [1, 16, 64, 256, 1024] {
        let value = json!({"result":{"items":(0..count).map(|_| json!({"text":"猫\"{}[]\\","nested":[1,2]})).collect::<Vec<_>>()}});
        let mut text = String::new();
        let mut boundaries = Vec::new();
        let mut chars = 0;
        json_items(&value, &mut text, &mut boundaries, &mut chars, 0);
        assert_eq!(text, serde_json::to_string(&value).unwrap());
        assert_eq!(chars, text.chars().count());
        assert_eq!(boundaries.len(), count);
        assert!(boundaries.iter().all(|b| b.closing == 3));
        text.push('\n');
        let output = capped_prefix(&text, &boundaries, 160, true).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        let kept = parsed["result"]["items"].as_array().map_or(0, Vec::len);
        if count > 1 {
            assert_eq!(parsed["omitted"].as_u64().unwrap() as usize + kept, count);
        }
    }
}

#[test]
fn max_chars_empty_containers_deep_objects_and_exact_marker() {
    for depth in [1, 8, 32, 64] {
        let mut value = json!({"a":[],"b":{},"c":[{"escaped":"\"\\[]{}猫"},{}],"d":null});
        for _ in 0..depth {
            value = json!({"nested":value});
        }
        let mut text = String::new();
        let mut boundaries = Vec::new();
        let mut chars = 0;
        json_items(&value, &mut text, &mut boundaries, &mut chars, 0);
        text.push('\n');
        assert_eq!(boundaries.len(), 5);
        for cap in 0..=chars + 1 {
            let result = capped_prefix(&text, &boundaries, cap, true);
            if cap < marker(true, 5, false).len() {
                assert!(result.is_err());
            } else {
                let output = result.unwrap();
                assert!(output.chars().count() <= cap);
                let parsed: Value = serde_json::from_str(&output).unwrap();
                if cap == chars + 1 {
                    assert_eq!(parsed, value);
                } else {
                    assert_eq!(parsed["truncated"], true);
                }
            }
        }
    }
    let options =
        Options::parse(&["rename", "old", "new", "--dry-run", "--diff"].map(str::to_owned))
            .unwrap();
    for (diffs, expected) in [
        (vec![], ""),
        (vec![""], "\n"),
        (vec!["", ""], "\n"),
        (vec!["one", "", "two\n\n"], "one\ntwo\n\n"),
    ] {
        let value = fixture_diff(diffs);
        assert_eq!(
            human(&value, &options),
            format!(
                "{expected}1 file / 3 edits (1 declaration, 2 references) / 0 collisions / 0 unresolved"
            )
        );
    }
}

#[test]
fn max_chars_parser_rejects_invalid_and_mutating_rename() {
    for extra in [
        vec!["--max-chars"],
        vec!["--max-chars=-1"],
        vec!["--max-chars=abc"],
        vec!["--max-chars=1", "--max-chars=2"],
    ] {
        let args: Vec<_> = [vec!["refs", "foo"], extra]
            .concat()
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert!(Options::parse(&args).is_err());
    }
    assert!(
        Options::parse(&["rename", "foo", "bar", "--max-chars=100"].map(str::to_owned)).is_err()
    );
    assert_eq!(
        Options::parse(&["refs", "foo", "--max-chars", "100"].map(str::to_owned))
            .unwrap()
            .max_chars,
        Some(100)
    );
}

#[test]
fn type_failure_kinds_have_distinct_explanations() {
    for selector in ["main.wi:1:1", "main::summarize::a"] {
        let options = Options::parse(&["type".into(), selector.into()]).unwrap();
        for (status, reason) in [
            (
                Status::Unknown,
                if selector.contains("::") {
                    "No symbol matches this selector"
                } else {
                    "No typed expression"
                },
            ),
            (Status::Unanalyzed, "type is unavailable"),
            (Status::Ambiguous, "Multiple semantic candidates"),
        ] {
            let mut value = CommandOutput::new(DirectCommand::Type, status);
            value.result = Some(CommandResult::Query(Box::new(DirectQueryResult::new(
                status,
                DirectQueryData::Empty {},
            ))));
            let text = human(&value, &options);
            assert!(text.contains(reason), "{text}");
            if status == Status::Ambiguous {
                assert!(
                    text.contains(if selector.contains("::") {
                        "match this selector"
                    } else {
                        "overlap this position"
                    }),
                    "{text}"
                );
                assert!(
                    !text.contains(if selector.contains("::") {
                        "this position"
                    } else {
                        "this selector"
                    }),
                    "{text}"
                );
            }
        }
    }
}
#[test]
fn unknown_effect_origins_are_bounded_and_missing_source_is_explicit() {
    for count in [0, 1, 16, 64, 256] {
        let causes: Vec<_> = (0..count)
            .map(|i| {
                json!({"name":format!("m::callee{i}"),
                "locations":[], "caller_location":{"path":"m.wi","line":i+1,"column":1}})
            })
            .collect();
        for all in [false, true] {
            let mut lines = Vec::new();
            effect_lines(
                &fixture_effects(&json!({"unknown_causes":causes})),
                None,
                all,
                false,
                &mut lines,
            );
            let shown = if all { count } else { count.min(50) };
            assert_eq!(
                lines
                    .iter()
                    .filter(|l| l.starts_with("Incomplete effect summary: m::callee"))
                    .count(),
                shown
            );
            assert_eq!(
                lines
                    .iter()
                    .filter(|l| l.contains("No declaration source"))
                    .count(),
                shown
            );
            assert_eq!(
                lines
                    .iter()
                    .filter(|l| l.contains("Referenced from caller at m.wi:"))
                    .count(),
                shown
            );
            assert_eq!(
                lines
                    .iter()
                    .any(|l| l.contains("unknown causes omitted; use --all")),
                !all && count > 50
            );
        }
    }
}
#[test]
fn lock_evidence_names_locked_value_type_and_mode() {
    let at = json!({"path":"arena.wi","line":116,"column":9});
    let lock = |mode: &str, expression: Option<&str>, ty: Option<&str>| {
        let mut lock = json!({"mode":mode,"target":at});
        if let Some(expression) = expression {
            lock["expression"] = json!(expression);
        }
        if let Some(ty) = ty {
            lock["type_display"] = json!(ty);
        }
        json!({"operation":"lock","location":at,"lock":lock})
    };
    for (cause, label) in [
        (
            lock("lock", Some("seen"), Some("Mutex<Map<i64, i64>>")),
            "seen: Mutex<Map<i64, i64>>",
        ),
        (
            lock("lock read", Some("self.cache"), Some("RwLock<Cfg>")),
            "self.cache: RwLock<Cfg> (read)",
        ),
        (
            lock("lock write", Some("h.cache"), Some("RwLock<Cfg>")),
            "h.cache: RwLock<Cfg> (write)",
        ),
        (lock("lock", Some("m"), None), "m"),
        (lock("lock", None, Some("Mutex<i64>")), "Mutex<i64>"),
        (lock("lock read", None, None), "unknown (read)"),
    ] {
        assert_eq!(
            locked_label(Some(&fixture_cause(&cause))),
            Some(label.into())
        );
        // Compact and explained renderings both name the value once,
        // even when runtime and compiler evidence merge at one site.
        let fact = json!({"effect":4,"status":"compiler-fact",
                "witness":{"kind":"wait","owner":"arena::play","cause":cause}});
        let value = json!({"effect_evidence":[fact],"compiler_witnesses":[fact],
                "bounds":{"runtime":4,"compiler":4},"meaning":""});
        let mut lines = Vec::new();
        compact_effect_evidence(&fixture_effects(&value), "arena::play", false, &mut lines);
        let line = &lines[1];
        assert!(
            line.contains(&format!(
                "operation=lock; locked={label}; at arena.wi:116:9"
            )),
            "{line}"
        );
        assert_eq!(line.matches("locked=").count(), 1, "{line}");
        let mut lines = Vec::new();
        effect_lines(&fixture_effects(&value), None, false, true, &mut lines);
        let explained: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("operation=lock"))
            .collect();
        assert_eq!(explained.len(), 1, "{lines:?}");
        assert!(
            explained
                .iter()
                .all(|l| l.contains(&format!("; locked={label} at arena.wi:116:9"))),
            "{lines:?}"
        );
    }
    // Other waits carry no lock and render no `locked=` field.
    assert!(locked_label(Some(&fixture_cause(&json!({"operation":"await"})))).is_none());
    let fact = json!({"effect":4,"witness":{"kind":"wait",
            "cause":{"operation":"await","location":at}}});
    let mut lines = Vec::new();
    compact_effect_evidence(
        &fixture_effects(&json!({"effect_evidence":[fact]})),
        "f",
        false,
        &mut lines,
    );
    assert!(!lines.join("\n").contains("locked="), "{lines:?}");
}

#[test]
fn explained_effect_evidence_deduplicates_sites_linearly() {
    for count in [1, 16, 64, 256, 1024] {
        let facts: Vec<_> = (0..count)
            .map(|i| {
                json!({"effect":4,
                "witness":{"kind":"wait","cause":{"operation":"lock",
                    "location":{"path":"pool.wi","line":i+1,"column":1}}}})
            })
            .collect();
        let mut runtime = facts.clone();
        for fact in &mut runtime {
            fact["via_function"] = json!("pool::worker");
        }
        let value = json!({"effect_evidence":runtime,"compiler_witnesses":facts});
        for all in [false, true] {
            let mut lines = Vec::new();
            effect_lines(&fixture_effects(&value), None, all, true, &mut lines);
            let text = lines.join("\n");
            let shown = if all { count } else { count.min(50) };
            assert_eq!(text.matches("operation=lock").count(), shown);
            assert_eq!(text.matches("via=pool::worker").count(), shown);
            assert!(text.contains("Local evidence (compiler facts and runtime capabilities) for selected function: 0"), "{text}");
        }
    }
    let first = json!({"effect":4,"witness":{"kind":"wait","cause":{"operation":"lock","location":{"path":"a.wi","line":1,"column":1}}}});
    let mut other_operation = first.clone();
    other_operation["witness"]["cause"]["operation"] = json!("channel-send");
    let mut other_effect = first.clone();
    other_effect["effect"] = json!(2);
    let mut other_file = first.clone();
    other_file["witness"]["cause"]["location"]["path"] = json!("b.wi");
    let mut other_column = first.clone();
    other_column["witness"]["cause"]["location"]["column"] = json!(2);
    let value = json!({"effect_evidence":[first.clone(),first],"compiler_witnesses":[other_operation,other_effect,other_file,other_column,{"effect":1,"status":"missing-witness"}]});
    let mut lines = Vec::new();
    effect_lines(&fixture_effects(&value), None, true, true, &mut lines);
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("operation="))
            .count(),
        5,
        "{lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("missing-witness"))
            .count(),
        1
    );
}

#[test]
fn compact_effect_evidence_merges_sites_and_interns_reasons() {
    for count in [1, 16, 64, 256, 1024] {
        let facts: Vec<_> = (0..count).map(|i| json!({"effect":1,
                "witness":{"kind":"runtime-capability","reason":"shared reason",
                    "cause":{"operation":"send","location":{"path":"pool.wi","line":i+1,"column":1}}}})).collect();
        let mut runtime = facts.clone();
        for fact in &mut runtime {
            fact["effect"] = json!(4);
        }
        let value = json!({"effect_evidence":runtime,"compiler_witnesses":facts});
        for all in [false, true] {
            let mut lines = Vec::new();
            compact_effect_evidence(&fixture_effects(&value), "pool::worker", all, &mut lines);
            let text = lines.join("\n");
            let shown = if all { count } else { count.min(50) };
            assert_eq!(text.matches("operation=send").count(), shown);
            assert_eq!(text.matches("may-allocate, may-suspend").count(), shown);
            assert_eq!(text.matches("shared reason").count(), 1);
            assert_eq!(text.matches("reason=[1]").count(), shown);
            assert_eq!(lines.len(), shown + 2 + usize::from(shown < count));
        }
    }
    let fact = json!({"effect":1,"reason":"outer","witness":{"reason":"inner",
            "cause":{"operation":"send","location":{"path":"a.wi","line":1,"column":1}}}});
    for count in [1, 16, 64, 256, 1024] {
        let repeated = vec![fact.clone(); count];
        let value = json!({"effect_evidence":repeated,"compiler_witnesses":repeated});
        let mut lines = Vec::new();
        compact_effect_evidence(&fixture_effects(&value), "worker", true, &mut lines);
        assert_eq!(lines.len(), 4); // header, one site, two distinct reasons
        assert_eq!(lines[0], "Evidence for worker: 1");
    }
    let mut other = fact.clone();
    other["witness"]["cause"]["operation"] = json!("recv");
    let mut file = fact.clone();
    file["witness"]["cause"]["location"]["path"] = json!("b.wi");
    let mut column = fact.clone();
    column["witness"]["cause"]["location"]["column"] = json!(2);
    let value = json!({"effect_evidence":[fact,other,file,column,
            {"effect":1,"status":"missing-witness"},{"effect":4,"status":"missing-witness"}]});
    let mut lines = Vec::new();
    compact_effect_evidence(&fixture_effects(&value), "worker", true, &mut lines);
    assert_eq!(lines[0], "Evidence for worker: 6");
    let text = lines.join("\n");
    assert_eq!(text.matches("outer").count(), 1);
    assert_eq!(text.matches("inner").count(), 1);
    assert_eq!(text.matches("reason=[1]; reason=[2]").count(), 4);
    assert_eq!(text.matches("missing-witness").count(), 2);
}

#[test]
fn compact_effect_evidence_lists_each_key_once_per_merged_site() {
    let at = json!({"path":"m.wi","line":2,"column":5});
    let runtime = json!({"effect":8,"status":"conservative-bound","via_function":"m::f",
            "witness":{"kind":"runtime-capability","reason":"parks",
                "cause":{"operation":"await","location":at}}});
    let wait = json!({"effect":4,"status":"compiler-fact","via_function":"m::f",
            "witness":{"kind":"wait","owner":"m::f","reason":"parks",
                "cause":{"operation":"await","location":at}}});
    for (first, second) in [(&runtime, &wait), (&wait, &runtime)] {
        let value = json!({"effect_evidence":[first, second, first],"compiler_witnesses":[second]});
        let mut lines = Vec::new();
        compact_effect_evidence(&fixture_effects(&value), "m::f", false, &mut lines);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0], "Evidence for m::f: 1");
        let line = &lines[1];
        assert!(
            line.starts_with("  may-suspend, may-preempt: status="),
            "{line}"
        );
        for key in [
            "status=",
            "kind=",
            "via=",
            "owner=",
            "operation=",
            " at ",
            "reason=[1]",
        ] {
            assert_eq!(line.matches(key).count(), 1, "{key}: {line}");
        }
        assert!(
            line.contains("status=conservative-bound, compiler-fact")
                || line.contains("status=compiler-fact, conservative-bound"),
            "{line}"
        );
        assert!(
            line.ends_with("operation=await; at m.wi:2:5; reason=[1]"),
            "{line}"
        );
        assert_eq!(lines[2], "  [1] parks");
    }
}

#[test]
fn unavailable_compiler_witness_is_shown_only_for_unexplained_bits() {
    let site = json!({"effect":32,"status":"conservative-bound","witness":{"kind":"runtime-capability",
            "cause":{"operation":"indirect-call","location":{"path":"main.wi","line":16,"column":45}}}});
    let unavailable = |effect: u64| json!({"effect":effect,"witness":{"kind":"unavailable"}});
    for (compiler, entries) in [
        (vec![unavailable(32)], 1),
        (vec![unavailable(32 | 4)], 2),
        (vec![unavailable(4)], 2),
        (vec![unavailable(32), unavailable(4)], 2),
    ] {
        let value = json!({"effect_evidence":[site.clone()],"compiler_witnesses":compiler});
        let mut lines = Vec::new();
        compact_effect_evidence(&fixture_effects(&value), "main::relay", true, &mut lines);
        assert_eq!(lines[0], format!("Evidence for main::relay: {entries}"));
        assert_eq!(lines.len(), entries + 1);
    }
    let value = json!({"compiler_witnesses":[unavailable(32)]});
    let mut lines = Vec::new();
    compact_effect_evidence(&fixture_effects(&value), "main::relay", true, &mut lines);
    assert_eq!(
        lines,
        [
            "Evidence for main::relay: 1",
            "  may-panic: kind=unavailable"
        ]
    );
}

#[test]
fn short_effect_output_budget_ignores_evidence_volume() {
    for count in [0, 1, 16, 64, 256, 1024] {
        let facts: Vec<_> = (0..count).map(|i| json!({"effect":1,"witness":{"kind":"runtime-capability","cause":{"operation":"allocate","location":{"path":"main.wi","line":i+1,"column":1}}}})).collect();
        let mut result = fixture_effects(&json!({"effect_evidence":facts}));
        use willow_compiler::ai::query_result::{
            EffectState, EvidenceKind, State, UnknownReason, UnknownReasonCode, WitnessEvidence,
        };
        result.effects = [State::May, State::None, State::Unknown, State::Unknown]
            .into_iter()
            .zip([1, 2, 4, 32])
            .map(|(state, effect)| EffectState {
                assumption: None,
                effect,
                evidence_kind: EvidenceKind::CompilerProven,
                state,
                witness: (effect == 1).then(|| WitnessEvidence {
                    function: "main".into(),
                    operation: None,
                    location: fixture_location(&json!({"path":"main.wi","line":2,"column":3}))
                        .unwrap(),
                }),
                unknown_reasons: if effect == 4 {
                    vec![UnknownReason {
                        code: UnknownReasonCode::IndirectCall,
                        callee: None,
                        fallback: vec![],
                        location: fixture_location(&json!({"path":"main.wi","line":4,"column":5})),
                    }]
                } else {
                    vec![]
                },
            })
            .collect();
        let mut lines = Vec::new();
        short_effect_lines(&result, &mut lines);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "may-allocate: may at main.wi:2:3");
        assert_eq!(lines[1], "may-suspend: unknown at main.wi:4:5");
        assert!(lines[2].starts_with("may-panic: unknown at "));
        assert!(lines.join("\n").len() < 120);
        assert!(lines.join("\n").split_whitespace().count() < 20);
    }
    let mut lines = Vec::new();
    short_effect_lines(&fixture_effects(&json!({"effects":[]})), &mut lines);
    assert!(lines.is_empty());
}

#[test]
fn effect_evidence_output_is_bounded_and_all_is_linear() {
    for count in [0, 1, 16, 64, 256, 1024] {
        let facts: Vec<_> = (0..count).map(|i| json!({"effect":1,"witness":{"kind":"runtime-capability","cause":{"operation":format!("op-{i}"),"location":{"path":"main.wi","line":i+1,"column":1}}}})).collect();
        let value = json!({"bounds":{"runtime":1,"compiler":0},"compiler_witnesses":facts});
        for all in [false, true] {
            let mut lines = Vec::new();
            effect_lines(&fixture_effects(&value), None, all, false, &mut lines);
            let shown = if all { count } else { count.min(50) };
            assert_eq!(
                lines
                    .iter()
                    .filter(|l| l.starts_with("  may-allocate:"))
                    .count(),
                shown
            );
            assert_eq!(
                lines.iter().any(|l| l.contains("omitted; use --all")),
                !all && count > 50
            );
            assert_eq!(lines.len(), 1 + shown + usize::from(!all && count > 50));
        }
    }
    let bits = willow_abi::RuntimeEffects::NO_PREEMPT_REGION.bits();
    assert_eq!(effect_names(Some(bits)), "may-run-without-preemption");
    let mut lines = Vec::new();
    effect_lines(
        &fixture_effects(&json!({"bounds":{"runtime":bits,"compiler":0}})),
        None,
        false,
        true,
        &mut lines,
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("does not mean the entire function"))
    );
    assert_eq!(effect_names(Some(0)), "none");
    assert_eq!(effect_names(None), "unavailable");
    assert_eq!(effect_names(Some(63)).split(", ").count(), 6);
}
