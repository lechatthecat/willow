use super::*;

#[test]
fn disk_json_buffers_preserve_exact_bytes_without_numeric_arrays() {
    for text in [
        "null",
        "\"日本語 🦀\"",
        " {\"escaped\":\"\\n\\\"\\\\\",\"x\":[1,2]} ",
    ] {
        let original = CompactJson::from_bytes(text.as_bytes().to_vec());
        let encoded = serde_json::to_vec(&original).unwrap();
        let shape: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(shape["bytes"][0], 0);
        assert_eq!(
            packed_buffer::decode_bytes(shape["bytes"][1].as_str().unwrap()).unwrap(),
            text.as_bytes()
        );
        let decoded: CompactJson = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.bytes, original.bytes);
        assert_eq!(decoded.bytes.fingerprint(), original.bytes.fingerprint());
    }
    assert!(serde_json::from_str::<CompactJson>(r#"{"bytes":[0,255]}"#).is_err());
}

fn fixture() -> (SyntaxQueries, BodyId) {
    let mut queries = SyntaxQueries::default().candidate().unwrap();
    let path = Path::new("disk-entry.wi");
    queries
        .parse(path, FileId::ENTRY, "fn f() -> i64 { return 1; }")
        .unwrap();
    let body = BodyId::fresh();
    queries.register_body(UnitId::ENTRY, body, path, "Function:f");
    queries
        .publish_body(UnitId::ENTRY, body, Value::Null, vec![], vec![])
        .unwrap();
    (queries, body)
}

#[test]
fn disk_snapshot_typed_closure_reuses_and_invalidates() {
    let (queries, body) = fixture();
    let bytes = serde_json::to_vec(&queries.disk_snapshot().unwrap()).unwrap();
    for (source, expected) in [
        ("fn f() -> i64 { return 1; }", true),
        ("fn f() -> i64 { return 2; }", false),
    ] {
        let snapshot = serde_json::from_slice(&bytes).unwrap();
        let restored = SyntaxQueries::from_disk(snapshot).unwrap();
        let mut next = restored.candidate().unwrap();
        let path = Path::new("disk-entry.wi");
        next.parse(path, FileId::ENTRY, source).unwrap();
        assert_eq!(
            next.validate_body(UnitId::ENTRY, body, path, "Function:f", vec![])
                .unwrap(),
            expected
        );
    }
}

#[test]
fn disk_snapshot_retains_body_analysis_and_invalidates_changed_dependencies() {
    let (mut queries, body) = fixture();
    let nodes = [
        QueryNode::NormalizedBody(body),
        QueryNode::DirectEffects(body),
        QueryNode::DefiniteAssignment(body),
        QueryNode::AsyncBorrowReport(body),
        QueryNode::ResolvedReferences(body),
    ];
    let dependencies = vec![QueryNode::BodySyntax(
        PathBuf::from("disk-entry.wi"),
        "Function:f".into(),
    )];
    for node in &nodes {
        queries
            .publish_derived(node.clone(), serde_json::json!([42]), dependencies.clone())
            .unwrap();
    }
    let bytes = serde_json::to_vec(&queries.disk_snapshot().unwrap()).unwrap();
    for (source, retained) in [
        ("fn f() -> i64 { return 1; }", true),
        ("fn f() -> i64 { return 2; }", false),
        ("fn other() -> i64 { return 1; }", false),
    ] {
        let mut next = SyntaxQueries::from_disk(serde_json::from_slice(&bytes).unwrap())
            .unwrap()
            .candidate()
            .unwrap();
        next.parse(Path::new("disk-entry.wi"), FileId::ENTRY, source)
            .unwrap();
        for node in &nodes {
            let result = next
                .validate_derived_typed::<Vec<i32>>(node.clone(), dependencies.clone())
                .unwrap();
            assert_eq!(result, retained.then_some(vec![42]), "{node:?}: {source}");
        }
    }
}

#[test]
fn disk_snapshot_rejects_missing_cycle_timestamp_and_wrong_payload() {
    let (queries, _) = fixture();
    let pristine = serde_json::to_value(queries.disk_snapshot().unwrap()).unwrap();
    let mut missing = pristine.clone();
    missing["table"]["inputs"] = serde_json::json!([]);
    let mut timestamp = pristine.clone();
    timestamp["table"]["revision"] = serde_json::json!(0);
    let mut wrong = pristine.clone();
    let value = wrong["table"]["memos"][0]["value"].as_u64().unwrap() as usize;
    wrong["table"]["values"][value][0]["kind"] = serde_json::json!("Children");
    let mut cycle = pristine.clone();
    let node = cycle["table"]["memos"][0]["node"].clone();
    let revision = cycle["table"]["memos"][0]["changed_at"].clone();
    cycle["table"]["memos"][0]["dependencies"] = serde_json::json!([
        {"node":{"Query":node}, "observed_changed_at": revision}
    ]);
    for invalid in [missing, timestamp, wrong, cycle] {
        let snapshot = serde_json::from_value(invalid).unwrap();
        assert!(SyntaxQueries::from_disk(snapshot).is_err());
    }
}

#[test]
fn disk_effect_inventory_keeps_unchanged_owners_across_process_boundaries() {
    use crate::compiler_db::effects::{CapturedEffect, EffectCapabilities, EffectEvidence};
    use crate::semantic::effects::{EffectSummary, RuntimeEffects};
    let capture = |io| CapturedEffect {
        capabilities: EffectCapabilities {
            runtime: RuntimeEffects::NONE,
            may_io: io,
        },
        evidence: EffectEvidence {
            summary: std::sync::Arc::new(EffectSummary::default()),
        },
        helper: None,
        loop_bodies: Vec::new(),
    };
    for size in [32, 256, 2000] {
        let mut first = SyntaxQueries::default().candidate().unwrap();
        let ids: Vec<_> = (0..size)
            .map(|i| FunctionId::free(format!("item_{i}")))
            .collect();
        first
            .publish_effect_delta(
                UnitId::ENTRY,
                vec![],
                vec![],
                ids.iter().map(|&id| (id, Some(capture(false)))).collect(),
                vec![],
            )
            .unwrap();
        first.finish().unwrap();
        let wire = serde_json::to_vec(&first.disk_snapshot().unwrap()).unwrap();
        let restored = SyntaxQueries::from_disk(serde_json::from_slice(&wire).unwrap()).unwrap();
        let mut next = restored.candidate().unwrap();
        assert!(next.validate_effects(UnitId::ENTRY, vec![]).unwrap());
        assert_eq!(next.stats().recomputed, 0);
        assert_eq!(next.stats().validated, 0);
        // Start an edited candidate before capturing its effect epoch.
        let mut edited = restored.candidate().unwrap();
        edited
            .changed_body_units
            .update(UnitId::ENTRY, |bodies| bodies.insert(BodyId::fresh()));
        assert!(!edited.validate_effects(UnitId::ENTRY, vec![]).unwrap());
        edited
            .publish_effect_delta(
                UnitId::ENTRY,
                vec![],
                vec![],
                [(ids[0], Some(capture(true)))].into(),
                vec![],
            )
            .unwrap();
        assert_eq!(edited.effect_inventory_owners(), 1);
        assert!(
            edited
                .effect_capabilities(UnitId::ENTRY, ids[0])
                .unwrap()
                .may_io
        );
        assert!(
            !edited
                .effect_capabilities(UnitId::ENTRY, ids[size - 1])
                .unwrap()
                .may_io
        );
        assert_eq!(edited.stats().recomputed, 2);
        // The inventory is first deferred, then published; the changed
        // capability is validated once. Unchanged owners need no validation.
        assert!(edited.stats().validated <= 3, "{:?}", edited.stats());
        assert!(edited.stats().invalidation_edges_visited <= 4);
        println!(
            "persisted effects owners={size} no_op_recomputed=0 edit_recomputed=2 edit_owners=1"
        );
    }
}

#[test]
fn packed_query_buffers_preserve_bytes_and_reject_invalid_expansion() {
    for bytes in [
        vec![],
        b"small text".to_vec(),
        vec![0x7f; 8000],
        (0..=255).cycle().take(32000).collect(),
    ] {
        if let Some(packed) = super::packed_buffer::compress(&bytes).unwrap() {
            assert_eq!(
                super::packed_buffer::expand(bytes.len(), &packed).unwrap(),
                bytes
            );
            assert!(super::packed_buffer::expand(bytes.len() + 1, &packed).is_err());
            assert!(
                super::packed_buffer::expand(bytes.len(), &packed[..packed.len() - 2]).is_err()
            );
            assert!(super::packed_buffer::expand(usize::MAX, &packed).is_err());
        }
    }
    assert!(super::packed_buffer::decode_bytes("0").is_err());
    assert!(super::packed_buffer::decode_bytes("xz").is_err());
}

#[test]
fn disk_snapshot_shares_owner_and_query_buffers_and_rejects_bad_references() {
    let (queries, _) = fixture();
    let snapshot = queries.disk_snapshot().unwrap();
    let wire = serde_json::to_vec(&snapshot).unwrap();
    let restored = SyntaxQueries::from_disk(serde_json::from_slice(&wire).unwrap()).unwrap();
    let path = PathBuf::from("disk-entry.wi");
    let parsed = restored
        .table
        .peek(&QueryNode::Parse(path.clone()))
        .unwrap();
    let parsed = parsed.get::<ParsedValue>();
    let body = restored
        .table
        .peek(&QueryNode::BodySyntax(path, "Function:f".into()))
        .unwrap();
    assert!(Bytes::ptr_eq(
        &parsed.owners["Function:f"].1.bytes,
        &body.get::<CompactJson>().bytes
    ));
    let mut malformed: Value = serde_json::from_slice(&wire).unwrap();
    malformed["table"]["buffers"] = serde_json::json!([]);
    assert!(SyntaxQueries::from_disk(serde_json::from_value(malformed).unwrap()).is_err());
}
