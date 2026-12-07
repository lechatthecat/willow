use super::*;
use serde_json::{Value, json};

// Independent oracle for the previous JSON-boundary accounting algorithm.
fn legacy_bound(value: &impl Serialize) -> usize {
    fn slack(value: &Value) -> usize {
        match value {
            Value::Object(fields) => fields
                .iter()
                .map(|(key, value)| {
                    if matches!(key.as_str(), "start" | "end") && value.is_u64() {
                        20usize.saturating_sub(value.to_string().len())
                    } else {
                        slack(value)
                    }
                })
                .sum(),
            Value::Array(values) => values.iter().map(slack).sum(),
            _ => 0,
        }
    }
    let value = serde_json::to_value(value).unwrap();
    serde_json::to_vec(&value).unwrap().len() + slack(&value)
}

// Count the former full-JSON writer's work without retaining its output.
fn counted_wire(value: &impl Serialize) -> (usize, usize) {
    struct Count {
        bytes: usize,
        writes: usize,
    }
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes += bytes.len();
            self.writes += 1;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count {
        bytes: 0,
        writes: 0,
    };
    serde_json::to_writer(&mut count, value).unwrap();
    (count.bytes, count.writes)
}

fn fixture(n: usize, start: usize, end: usize) -> Snapshot {
    let location = Location {
        path: "test.wi".into(),
        start,
        end,
        display: None,
    };
    let span = Span::new(start, end, 1, 1);
    let function: Function = serde_json::from_value(json!({
        "identity":null,"id":"f","module":"test","name":"f",
        "locations":[location],"synthetic":false,"fingerprint":"f",
        "body_fingerprint":"body","callees":[],"runtime_effects":1,
        "unknown":false,"unresolved":[]
    }))
    .unwrap();
    let mut semantic = SemanticFacts::default();
    semantic.higher_order.insert(
        "f".into(),
        super::super::higher_order::Body {
            unrepresented_indirect: false,
            params: vec![0],
            calls: vec![
                super::super::higher_order::Call {
                    forwarded: vec![],
                    location: location.clone(),
                    target: super::super::higher_order::Value::Parameter(0),
                    args: vec![],
                };
                n
            ],
        },
    );
    let symbol = serde_json::from_value(json!({
        "id":"f","name":"f","kind":"function","location":location,"ty":null
    }))
    .unwrap();
    semantic.symbols = vec![symbol; n];
    let reference = serde_json::from_value(json!({
        "target":"f","location":location,"role":"call"
    }))
    .unwrap();
    semantic.references = vec![reference; n];
    let expression = serde_json::from_value(json!({
        "function":"f","location":location,"ty":null,"target":null,
        "operation":"call:f","fingerprint":"expression","flow":0,"node":0,
        "occurrences":[]
    }))
    .unwrap();
    semantic.expressions = vec![expression; n];
    let flow = serde_json::from_value(json!({
        "function":"f","nodes":[{"location":location,"successors":[],"loop_header":false}],
        "entry":0,"complete":true
    }))
    .unwrap();
    semantic.flows = vec![flow; n];
    let lock_type: Type = Type::I64;
    let located = serde_json::from_value(json!({
        "effect":1,"witness":{"kind":"wait","cause":{
            "location":location,"operation":"await",
            "lock":{"mode":"lock read","target":location,"type":lock_type}
        }},"paths":{"normal":{"may_allocate":"none"},
            "panic":{"may_allocate":"may"},"scope":"operation","location":location}
    }))
    .unwrap();
    let captured = serde_json::from_value(json!({
        "effect":1,"witness":{"kind":"wait","cause":{
            "span":span,"operation":"await",
            "lock":{"mode":"lock","target":span}
        }}
    }))
    .unwrap();
    semantic.witnesses.insert(
        "f".into(),
        [located, captured]
            .into_iter()
            .cycle()
            .take(n * 2)
            .collect(),
    );
    semantic.effect_calls.insert(
        "f".into(),
        vec![
            semantic::EffectCall {
                indirect: None,
                fallback: Vec::new(),
                target: "f".into(),
                location: location.clone(),
                task_site: Some(location.clone()),
            };
            n
        ],
    );
    semantic.unresolved_calls.insert(
        "f".into(),
        vec![
            semantic::UnresolvedCall {
                operation: super::super::operation::Operation::IndirectCall,
                target: Some("unavailable".into()),
                task_site: Some(location.clone()),
                location: location.clone()
            };
            n
        ],
    );
    let mut bridge = crate::rust_bridge_ir::RustBridgeSymbol::new(
        "foreign".into(),
        vec![],
        crate::rust_bridge_ir::Scalar::Void,
    );
    bridge.assumption_span = Some(span);
    semantic.rust_bridges = vec![bridge.clone(); n];
    semantic.interop.bridges = vec![
        super::super::interop::Bridge {
            function: "foreign".into(),
            identity: None,
            declaration: vec![location.clone()],
            declaration_text: String::new(),
            symbol: bridge,
        };
        n
    ];
    semantic.interop.crates = vec![
        super::super::interop::RustCrateIdentity {
            name: "opaque".into(),
            version: None,
            source: super::super::interop::RustCrateSource::Other(json!({
                "start":start,"end":end,"nested":[{"start":-1,"end":true},
                    {"start":{"end":999},"end":[{"start":0},{"end":null}]}],
                "unrecognized":"retained"
            })),
        };
        n
    ];
    // These live-only fields must not reserve bytes absent from serialization.
    semantic
        .rename_scopes
        .insert("test.wi".into(), vec![(start, end); n]);
    let mut snapshot = Snapshot {
        edit_context: None,
        version: 1,
        compiler: String::new(),
        compatibility: String::new(),
        workspace: String::new(),
        revision: String::new(),
        sources: BTreeMap::new(),
        functions: vec![function; n],
        semantic,
    };
    for function in &mut snapshot.functions {
        function.body_location = Some(location.clone());
        function.rename_calls = vec![location.clone()];
        function.rename_imports = vec![location.clone()];
    }
    snapshot
}

#[test]
fn typed_snapshot_quota_matches_wire_bound_and_scales() {
    for (start, end) in [(0, 0), (9, 10), (99, 100), (usize::MAX - 1, usize::MAX)] {
        let single_slack = snapshot_slack(&fixture(1, start, end));
        for n in [1, 8, 64] {
            let snapshot = fixture(n, start, end);
            assert_eq!(snapshot_slack(&snapshot), single_slack * n);
            assert_eq!(
                bounded_encoded(&snapshot, snapshot_slack(&snapshot)).unwrap(),
                legacy_bound(&snapshot)
            );
            let (wire_bytes, writer_calls) = counted_wire(&snapshot);
            let structural_bound = bounded_encoded(&snapshot, snapshot_slack(&snapshot)).unwrap();
            assert_eq!(structural_bound, wire_bytes + snapshot_slack(&snapshot));
            eprintln!(
                "quota_metadata records={n} start={start} end={end} bytes={wire_bytes} bound={structural_bound} old_writer_calls={writer_calls}"
            );
            let projection = Projection {
                anchor: None,
                key: None,
                root: None,
                order: 0,
                order_path: vec![],
                function: snapshot.functions[0].clone(),
                semantic: snapshot.semantic,
            };
            assert_eq!(
                encoded(&projection).unwrap(),
                legacy_bound(&(&projection.function, &projection.semantic))
            );
            let (wire_bytes, writer_calls) =
                counted_wire(&(&projection.function, &projection.semantic));
            eprintln!(
                "quota_projection records={n} bytes={wire_bytes} bound={} old_writer_calls={writer_calls}",
                encoded(&projection).unwrap()
            );
        }
    }
}

#[test]
fn typed_snapshot_relocation_preserves_all_witness_coordinates() {
    let snapshot = fixture(1, 2, 3);
    let mut projection = Projection {
        anchor: None,
        key: None,
        root: None,
        order: 0,
        order_path: vec![],
        function: snapshot.functions[0].clone(),
        semantic: snapshot.semantic,
    };
    let prior_bound = encoded(&projection).unwrap();
    relocate_projection(
        &mut projection,
        &RelocationBatch::new(&[VerificationRelocation {
            path: "test.wi".into(),
            old_start: 0,
            old_end: 10,
            new_start: 100,
            new_end: 110,
        }]),
    );
    let fact = &projection.semantic.witnesses["f"][0];
    let location = &projection.semantic.higher_order["f"].calls[0].location;
    assert_eq!((location.start, location.end), (102, 103));
    let cause = fact.witness.cause.as_ref().unwrap();
    assert_eq!(cause.location().map(|l| (l.start, l.end)), Some((102, 103)));
    let target = cause.lock.as_ref().unwrap().target.as_ref().unwrap();
    let super::super::evidence::SourcePoint::Located(target) = target else {
        panic!("located lock target");
    };
    assert_eq!((target.start, target.end), (102, 103));
    let path = fact
        .paths
        .as_ref()
        .unwrap()
        .location
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap();
    assert_eq!((path.start, path.end), (102, 103));
    for task in [
        projection.semantic.effect_calls["f"][0]
            .task_site
            .as_ref()
            .unwrap(),
        projection.semantic.unresolved_calls["f"][0]
            .task_site
            .as_ref()
            .unwrap(),
    ] {
        assert_eq!((task.start, task.end), (102, 103));
    }
    // Captured spans have no path and were never relocated by the wire visitor.
    let captured = &projection.semantic.witnesses["f"][1];
    let super::super::evidence::CauseSource::Captured { span } =
        captured.witness.cause.as_ref().unwrap().source
    else {
        panic!("captured span");
    };
    assert_eq!((span.start, span.end), (2, 3));
    assert_eq!(encoded(&projection).unwrap(), prior_bound);
    assert_eq!(
        encoded(&projection).unwrap(),
        legacy_bound(&(&projection.function, &projection.semantic))
    );
}

#[test]
fn structural_quota_conservative_fallback_accepts_exact_limit_and_rejects_excess() {
    const LIMIT: usize = 64 * 1024 * 1024;
    let mut snapshot = fixture(1, 0, 1);
    snapshot.sources.insert("padding".into(), String::new());
    // Exercise the same split and accounting used by cold capture.
    let (metadata, records) = split(&snapshot);
    let mut state = VerificationSnapshotState {
        metadata: Some(Arc::new(metadata)),
        records: records
            .into_iter()
            .map(|(id, record)| (id, Arc::new(record)))
            .collect(),
        ..Default::default()
    };
    let exact = serde_json::to_vec(&state.materialize().unwrap())
        .unwrap()
        .len();
    Arc::make_mut(state.metadata.as_mut().unwrap())
        .sources
        .insert("padding".into(), "x".repeat(LIMIT - exact));
    for extra in [0, 1] {
        if extra != 0 {
            Arc::make_mut(state.metadata.as_mut().unwrap())
                .sources
                .get_mut("padding")
                .unwrap()
                .push('x');
        }
        let metadata = state.metadata.as_ref().unwrap();
        state.bytes = bounded_encoded(metadata.as_ref(), snapshot_slack(metadata)).unwrap()
            + state
                .records
                .values()
                .map(|record| encoded(record).unwrap())
                .sum::<usize>();
        assert!(
            state.bytes > LIMIT,
            "conservative slack must trigger exact fallback"
        );
        let actual =
            super::super::json_size::size(&state.materialize().unwrap(), u64::MAX).unwrap();
        assert_eq!(actual, (LIMIT + extra) as u64);
        let result = state.enforce_size();
        if extra == 0 {
            result.unwrap();
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("verification snapshot exceeds 64 MiB")
            );
        }
        eprintln!(
            "quota_fallback actual={actual} bound={} accepted={}",
            state.bytes,
            extra == 0
        );
    }
    assert!(bounded_encoded(&0, usize::MAX).is_err());
}

#[test]
fn structural_quota_cold_and_delta_accounting_matches_legacy_wire() {
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let directory = Fixture(std::env::temp_dir().join(format!(
        "willow-size-accounting-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )));
    std::fs::create_dir(&directory.0).unwrap();
    let path = directory.0.join("main.wi");
    let opts = crate::CompilerOptions::debug();
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    let mut deltas = 0;
    for (step, padding, value) in [(0, 0, 1), (1, 120, 1), (2, 120, 22), (3, 0, 3)] {
        std::fs::write(
            &path,
            format!(
                "{}fn value() -> i64 {{ return {value}; }} fn main() {{ println(value()); }}",
                " ".repeat(padding)
            ),
        )
        .unwrap();
        let update = revision
            .analyze_verification_delta(
                crate::CompilerSession::new(path.to_str().unwrap(), "", &opts, None),
                &mut crate::diagnostics::HumanEmitter,
            )
            .unwrap();
        match update {
            SnapshotOutcome::Done(VerificationSnapshotUpdate::Full(_)) => assert_eq!(step, 0),
            SnapshotOutcome::Done(VerificationSnapshotUpdate::Delta { .. }) => deltas += 1,
            SnapshotOutcome::Retry(reason) => panic!("unexpected retry: {reason}"),
        }
        let state = &mut revision.snapshot_state;
        let metadata = state.metadata.as_ref().unwrap();
        let mut expected = legacy_bound(metadata.as_ref());
        for (id, record) in &state.records {
            let bound = legacy_bound(&(&record.function, &record.semantic));
            assert_eq!(state.encoded[id], bound);
            expected += bound;
        }
        assert_eq!(state.bytes, expected);
        let materialized = state.materialize().unwrap();
        assert!(
            materialized
                .semantic
                .witnesses
                .values()
                .any(|facts| !facts.is_empty())
        );
        let bytes = serde_json::to_vec(&materialized).unwrap().len();
        assert_eq!(
            super::super::json_size::size(&materialized, u64::MAX).unwrap(),
            bytes as u64
        );
        assert!(bytes <= state.bytes + state.instance_bytes);
        state.enforce_size().unwrap();
        eprintln!(
            "quota_revision step={step} records={} bytes={bytes} bound={} instance_bound={}",
            state.records.len(),
            state.bytes,
            state.instance_bytes
        );
    }
    assert_eq!(deltas, 3);
}
