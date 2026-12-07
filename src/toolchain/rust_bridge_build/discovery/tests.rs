#![allow(clippy::unwrap_used, reason = "Synthetic fixtures fail directly")]
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../tests/fixtures/rust_discovery/format61.json"
    ))
    .unwrap()
}
fn identity(bytes: &[u8]) -> Identity {
    Identity {
        schema: SCHEMA,
        package: Package {
            identity: hash(b"fixture 1.0.0"),
            name: "fixture".into(),
            version: "1.0.0".into(),
            aliases: vec!["renamed".into()],
        },
        source_digest: hash(b"source"),
        lock_digest: hash(b"lock"),
        cargo_version: "cargo fixture".into(),
        compiler_version: "rustc fixture".into(),
        provider_version: "rustdoc fixture".into(),
        provider_format: PROVIDER_FORMAT,
        target: "x86_64-unknown-linux-gnu".into(),
        features: vec!["enabled".into()],
        cfg: vec!["unix".into()],
        cfg_complete: true,
        policy_digest: hash(b"offline"),
        provider_digest: hash(bytes),
    }
}
fn parse(value: &Value) -> Result<Document> {
    let bytes = serde_json::to_vec(value).unwrap();
    normalize(&bytes, identity(&bytes), Limits::default())
}
pub(super) struct Temp(pub(super) PathBuf);
impl Temp {
    pub(super) fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "willow-discovery-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn supported_provider_snapshot_has_no_provider_ids() {
    let doc = parse(&fixture()).unwrap();
    assert_eq!(doc.completeness, Completeness::Complete);
    assert_eq!(doc.items.len(), 6);
    assert_eq!(doc.reexports.len(), 2);
    let mut value = serde_json::to_value(&doc).unwrap();
    // Content hashes and deterministic counters are tested independently; the
    // public shape is pinned by a checked-in normalized snapshot.
    value["identity"]["provider_digest"] = json!("<provider digest>");
    let expected: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/rust_discovery/normalized.json"
    ))
    .unwrap();
    assert_eq!(value, expected);
    let encoded = serde_json::to_string(&doc).unwrap();
    assert!(!encoded.contains("crate_id") && !encoded.contains("\"id\""));
    assert_eq!(doc.binding_authority, "compiled_explicit_adapter");
}
#[test]
fn unsupported_provider_versions_fail_closed() {
    for version in [0, 37, 60, 62, u32::MAX] {
        let mut f = fixture();
        f["format_version"] = json!(version);
        assert!(
            parse(&f)
                .unwrap_err()
                .to_string()
                .contains("DiscoveryUnavailable")
        );
    }
}
#[test]
fn missing_required_provider_fields_are_invalid() {
    for key in ["root", "format_version", "target", "index", "paths"] {
        let mut f = fixture();
        f.as_object_mut().unwrap().remove(key);
        assert!(parse(&f).is_err(), "{key}");
    }
    for key in ["sig", "header", "generics"] {
        let mut f = fixture();
        f["index"]["1"]["inner"]["function"]
            .as_object_mut()
            .unwrap()
            .remove(key);
        assert!(parse(&f).is_err(), "{key}");
    }
}
#[test]
fn private_modules_and_public_reexports_have_distinct_visibility() {
    let doc = parse(&fixture()).unwrap();
    assert!(
        !doc.items
            .iter()
            .find(|i| i.path.last().unwrap() == "hidden")
            .unwrap()
            .publicly_reachable
    );
    assert!(
        doc.items
            .iter()
            .find(|i| i.path.last().unwrap() == "inside")
            .unwrap()
            .publicly_reachable
    );
    let mut f = fixture();
    f["index"]["5"]["visibility"] = json!("default");
    assert!(
        !parse(&f)
            .unwrap()
            .items
            .iter()
            .find(|i| i.path.last().unwrap() == "inside")
            .unwrap()
            .publicly_reachable
    );
}
#[test]
fn cycles_terminate_and_alias_edges_retain_canonical_targets() {
    let mut f = fixture();
    f["index"]["2"]["inner"]["use"]["id"] = json!(4);
    f["index"]["4"]["inner"]["use"]["id"] = json!(2);
    let doc = parse(&f).unwrap();
    assert_eq!(doc.reexports.len(), 2);
    for edge in &doc.reexports {
        assert!(doc.items.iter().any(|i| i.identity == edge.target));
    }
}
#[test]
fn malformed_references_are_rejected_even_in_unknown_types() {
    for pointer in ["/index/2/inner/use/id", "/index/0/inner/module/items/0"] {
        let mut f = fixture();
        *f.pointer_mut(pointer).unwrap() = json!(999);
        assert!(parse(&f).is_err());
    }
    let mut f = fixture();
    f["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"unsupported_type":{"id":999}});
    assert!(parse(&f).is_err());
}
#[test]
fn duplicate_provider_ids_and_mismatched_ids_are_invalid() {
    let bytes = serde_json::to_vec(&fixture()).unwrap();
    let text = String::from_utf8(bytes)
        .unwrap()
        .replace("\"index\":{", "\"index\":{\"0\":{},");
    assert!(
        normalize(
            text.as_bytes(),
            identity(text.as_bytes()),
            Limits::default()
        )
        .is_err()
    );
    let mut f = fixture();
    f["index"]["1"]["id"] = json!(99);
    assert!(parse(&f).is_err());
}
#[test]
fn canonical_collisions_are_invalid() {
    let mut f = fixture();
    f["paths"]["5"] = f["paths"]["1"].clone();
    assert!(parse(&f).unwrap_err().to_string().contains("ambiguous"));
}
#[test]
fn byte_node_depth_budgets_reject_before_publication() {
    let bytes = serde_json::to_vec(&fixture()).unwrap();
    for limits in [
        Limits {
            bytes: bytes.len() - 1,
            ..Limits::default()
        },
        Limits {
            nodes: 5,
            ..Limits::default()
        },
        Limits {
            depth: 3,
            ..Limits::default()
        },
    ] {
        assert!(normalize(&bytes, identity(&bytes), limits).is_err());
    }
    assert!(
        bounded_json(
            br#"["escaped \" brackets [[["]"#,
            Limits {
                depth: 1,
                ..Limits::default()
            }
        )
        .is_ok()
    );
}
#[test]
fn truncated_inputs_never_publish_a_document() {
    let temp = Temp::new();
    let bytes = serde_json::to_vec(&fixture()).unwrap();
    let prior = publish(&temp.0, &parse(&fixture()).unwrap()).unwrap();
    let original = fs::read(&prior).unwrap();
    for length in [0, 1, bytes.len() / 2, bytes.len() - 1] {
        let input = &bytes[..length];
        let result = normalize(input, identity(input), Limits::default())
            .and_then(|doc| publish(&temp.0, &doc));
        assert!(result.is_err());
    }
    assert_eq!(fs::read_dir(temp.0.join("discovery")).unwrap().count(), 1);
    assert_eq!(fs::read(prior).unwrap(), original);
}
#[test]
fn schema_target_and_input_digest_mismatches_fail_closed() {
    let bytes = serde_json::to_vec(&fixture()).unwrap();
    for field in ["schema", "target", "provider_digest", "provider_format"] {
        let mut value = serde_json::to_value(identity(&bytes)).unwrap();
        value[field] = if field == "schema" || field == "provider_format" {
            json!(999)
        } else {
            json!("changed")
        };
        assert!(
            normalize(
                &bytes,
                serde_json::from_value(value).unwrap(),
                Limits::default()
            )
            .is_err()
        );
    }
}
#[test]
fn unknown_types_and_generics_are_partial_without_safety_claims() {
    let mut f = fixture();
    f["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"generic":"T"});
    f["index"]["1"]["inner"]["function"]["generics"]["params"] = json!([{"name":"T"}]);
    let doc = parse(&f).unwrap();
    assert_eq!(doc.completeness, Completeness::Partial);
    let sig = doc
        .items
        .iter()
        .find(|i| i.path.last().unwrap() == "double")
        .unwrap()
        .signature
        .as_ref()
        .unwrap();
    assert_eq!(sig.output, Type::Unknown);
    assert!(!sig.generic_facts_known);
}
#[test]
fn structured_reference_tuple_and_shared_named_types() {
    let mut f = fixture();
    f["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"tuple":[{"borrowed_ref":{"lifetime":"'a","is_mutable":false,"type":{"slice":{"primitive":"u8"}}}},{"resolved_path":{"id":5,"path":"inside","args":null}}]});
    let doc = parse(&f).unwrap();
    assert_eq!(doc.completeness, Completeness::Complete);
    let encoded = serde_json::to_string(&doc).unwrap();
    assert!(encoded.contains("referent") && encoded.contains("named"));
}
#[test]
fn external_type_versions_are_unknown_instead_of_guessed() {
    let mut f = fixture();
    f["paths"]["99"] = json!({"crate_id":9,"path":["foreign","Thing"],"kind":"struct"});
    f["index"]["1"]["inner"]["function"]["sig"]["output"] =
        json!({"resolved_path":{"id":99,"path":"Thing","args":null}});
    assert_eq!(parse(&f).unwrap().completeness, Completeness::Partial);
}
#[test]
fn cfg_disabled_items_are_absent_not_candidates() {
    let mut f = fixture();
    f["index"].as_object_mut().unwrap().remove("1");
    f["paths"].as_object_mut().unwrap().remove("1");
    f["index"]["0"]["inner"]["module"]["items"] = json!([3, 4]);
    f["index"].as_object_mut().unwrap().remove("2");
    assert!(
        !parse(&f)
            .unwrap()
            .items
            .iter()
            .any(|i| i.path.last().unwrap() == "double")
    );
}
#[test]
fn numeric_id_renumbering_keeps_canonical_identity() {
    let mut f = fixture();
    let original = parse(&f).unwrap();
    let mut item = f["index"].as_object_mut().unwrap().remove("1").unwrap();
    item["id"] = json!(90);
    f["index"]["90"] = item;
    let path = f["paths"].as_object_mut().unwrap().remove("1").unwrap();
    f["paths"]["90"] = path;
    f["index"]["0"]["inner"]["module"]["items"][0] = json!(90);
    f["index"]["2"]["inner"]["use"]["id"] = json!(90);
    let changed = parse(&f).unwrap();
    assert_eq!(original.items, changed.items);
    assert_eq!(original.reexports, changed.reexports);
}
#[test]
fn signatures_and_package_versions_separate_identity() {
    let original = parse(&fixture()).unwrap();
    let mut f = fixture();
    f["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"primitive":"i64"});
    let changed = parse(&f).unwrap();
    assert_ne!(original.items, changed.items);
    let bytes = serde_json::to_vec(&fixture()).unwrap();
    let mut id = identity(&bytes);
    id.package.identity = hash(b"fixture 2.0.0");
    id.package.version = "2.0.0".into();
    let other = normalize(&bytes, id, Limits::default()).unwrap();
    assert!(
        original
            .items
            .iter()
            .all(|a| other.items.iter().all(|b| a.identity != b.identity))
    );
}
#[test]
fn every_cache_identity_dimension_changes_key() {
    let bytes = serde_json::to_vec(&fixture()).unwrap();
    let id = identity(&bytes);
    let value = serde_json::to_value(&id).unwrap();
    for (key, old) in value.as_object().unwrap() {
        let mut changed = value.clone();
        changed[key] = match old {
            Value::Number(_) => json!(999),
            Value::Bool(value) => json!(!value),
            Value::Array(_) => json!(["changed"]),
            Value::Object(_) => {
                let mut p = old.clone();
                p["identity"] = json!("changed");
                p
            }
            _ => json!("changed"),
        };
        let changed: Identity = serde_json::from_value(changed).unwrap();
        assert_ne!(id.digest(), changed.digest(), "{key}");
    }
}
#[test]
fn lock_network_and_sandbox_policy_change_identity() {
    let mut options = BridgeOptions::new(BuildMode::Debug).unwrap();
    let original = collect::policy_digest(&options);
    options.offline = true;
    let offline = collect::policy_digest(&options);
    assert_ne!(original, offline);
    options.locked = true;
    let frozen = collect::policy_digest(&options);
    assert_ne!(offline, frozen);
    options.sandbox = Some(Default::default());
    assert_ne!(frozen, collect::policy_digest(&options));
}
#[test]
fn missing_provider_and_policy_denial_never_start_cargo() {
    let temp = Temp::new();
    let manifest: Result<ProjectManifest, _> =
        toml::from_str("[project]\nname='empty'\nversion='0.1.0'\n");
    let manifest = manifest.unwrap();
    let mut options = BridgeOptions::new(BuildMode::Debug).unwrap();
    options.cargo = temp.0.join("absent");
    let request = Request {
        toolchain: temp.0.join("missing"),
        package: "fixture".into(),
        limits: Limits::default(),
    };
    assert!(
        discover(&manifest, &temp.0, &options, &request)
            .unwrap_err()
            .to_string()
            .contains("DiscoveryUnavailable")
    );
    options.sandbox = Some(Default::default());
    assert!(
        discover(&manifest, &temp.0, &options, &request)
            .unwrap_err()
            .to_string()
            .contains("DiscoveryPolicyDenied")
    );
}
#[test]
fn normalized_cache_publication_is_complete_and_schema_checked() {
    let temp = Temp::new();
    let mut doc = parse(&fixture()).unwrap();
    let path = publish(&temp.0, &doc).unwrap();
    assert_eq!(
        serde_json::from_slice::<Document>(&fs::read(&path).unwrap()).unwrap(),
        doc
    );
    assert_eq!(publish(&temp.0, &doc).unwrap(), path);
    doc.schema = 999;
    assert!(publish(&temp.0, &doc).is_err());
    assert_eq!(fs::read_dir(temp.0.join("discovery")).unwrap().count(), 1);
}
#[test]
fn secret_text_and_absolute_source_paths_are_not_exported() {
    let mut f = fixture();
    f["index"]["1"]["docs"] = json!("TOKEN=supersecret https://user:password@host");
    f["index"]["1"]["span"] = json!({"filename":"/home/user/secret.rs","begin":[1,1],"end":[2,1]});
    let doc = parse(&f).unwrap();
    let text = serde_json::to_string(&doc).unwrap();
    assert!(
        !text.contains("supersecret") && !text.contains("password") && !text.contains("/home/user")
    );
}
#[test]
fn graph_operation_counts_are_linear_for_chain_cycle_fanout_and_shared_types() {
    for size in [1, 8, 64] {
        let mut f = fixture();
        f["index"]["0"]["inner"]["module"]["items"] = json!([1]);
        f["index"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key == "0" || key == "1");
        f["paths"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key == "0" || key == "1");
        for i in 0..size {
            let id = 100 + i;
            f["index"][id.to_string()] = json!({"id":id,"crate_id":0,"name":null,"visibility":"public","span":null,"inner":{"use":{"name":format!("alias{i}"),"source":"fixture","id": if i+1==size {100} else {id+1},"is_glob":false}}});
            f["index"]["0"]["inner"]["module"]["items"]
                .as_array_mut()
                .unwrap()
                .push(json!(id));
        }
        let cycle = parse(&f).unwrap();
        assert!(cycle.graph_visits <= 100 + 24 * size);
        for i in 0..size {
            f["index"][(100 + i).to_string()]["inner"]["use"]["id"] = json!(1);
        }
        let fanout = parse(&f).unwrap();
        assert!(fanout.graph_visits <= 100 + 24 * size);
        eprintln!(
            "discovery graph size={size} cycle_visits={} fanout_visits={}",
            cycle.graph_visits, fanout.graph_visits
        );
    }
}

#[test]
fn deep_modules_and_repeated_type_references_stay_bounded() {
    for size in [1usize, 8, 64] {
        let mut f = fixture();
        f["index"]["0"]["inner"]["module"]["items"] = json!([100]);
        f["index"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key == "0" || key == "1");
        f["paths"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key == "0");
        let mut path = vec!["fixture".to_owned()];
        for i in 0..size {
            let id = 100 + i;
            let name = format!("m{i}");
            path.push(name.clone());
            f["index"][id.to_string()] = json!({"id":id,"crate_id":0,"name":name,"span":null,"visibility":"public","inner":{"module":{"items":[if i+1==size {1} else {id+1}]}}});
            f["paths"][id.to_string()] = json!({"crate_id":0,"path":path,"kind":"module"});
        }
        path.push("double".into());
        f["paths"]["1"] = json!({"crate_id":0,"path":path,"kind":"function"});
        f["index"]["1"]["inner"]["function"]["sig"]["inputs"] = json!(
            (0..size)
                .map(|_| json!(["value",{"resolved_path":{"id":1,"args":null,"path":"double"}}]))
                .collect::<Vec<_>>()
        );
        let doc = parse(&f).unwrap();
        assert_eq!(doc.type_paths.len(), 1);
        assert_eq!(doc.items.len(), size + 2);
        assert!(doc.graph_visits < 40 * size + 100);
        eprintln!(
            "discovery deep/shared size={size} visits={} stored_type_paths={}",
            doc.graph_visits,
            doc.type_paths.len()
        );
        let bytes = serde_json::to_vec(&f).unwrap();
        assert!(
            normalize(
                &bytes,
                identity(&bytes),
                Limits {
                    depth: 1,
                    ..Limits::default()
                }
            )
            .is_err()
        );
    }
}
#[test]
fn target_feature_configuration_is_normalized_and_separates_cache() {
    let mut f = fixture();
    let first = parse(&f).unwrap();
    f["target"]["target_features"] = json!([{"name":"avx2","globally_enabled":true}]);
    let changed = parse(&f).unwrap();
    assert!(
        changed
            .identity
            .cfg
            .iter()
            .any(|c| c == "target_feature=\"avx2\"")
    );
    assert_ne!(first.identity.digest(), changed.identity.digest());
}
#[test]
fn external_reexport_targets_are_explicit_unknown_vertices() {
    let mut f = fixture();
    f["paths"]["99"] = json!({"crate_id":9,"path":["foreign","Thing"],"kind":"struct"});
    f["index"]["2"]["inner"]["use"]["id"] = json!(99);
    let doc = parse(&f).unwrap();
    assert_eq!(doc.completeness, Completeness::Partial);
    for edge in &doc.reexports {
        assert!(doc.items.iter().any(|i| i.identity == edge.target));
    }
    let item = doc
        .items
        .iter()
        .find(|i| i.provenance == "external_package_unknown")
        .unwrap();
    assert!(!item.publicly_reachable);
    assert_eq!(item.visibility, Visibility::Unknown);
}

#[test]
fn provider_primitive_reexport_without_item_id_is_partial() {
    let mut f = fixture();
    f["index"]["2"]["inner"]["use"]["id"] = Value::Null;
    let doc = parse(&f).unwrap();
    assert_eq!(doc.completeness, Completeness::Partial);
    assert_eq!(doc.reexports.len(), 1);
}

#[test]
fn public_globs_expose_private_module_children_once() {
    for size in [1usize, 8, 64] {
        let mut f = fixture();
        f["index"]["0"]["inner"]["module"]["items"] = json!([3]);
        f["index"].as_object_mut().unwrap().remove("2");
        f["index"].as_object_mut().unwrap().remove("4");
        for i in 0..size {
            let id = 100 + i;
            f["index"][id.to_string()] = json!({"id":id,"crate_id":0,"name":null,"visibility":"public","span":null,"inner":{"use":{"name":format!("glob{i}"),"source":"hidden","id":3,"is_glob":true}}});
            f["index"]["0"]["inner"]["module"]["items"]
                .as_array_mut()
                .unwrap()
                .push(json!(id));
        }
        let doc = parse(&f).unwrap();
        assert!(
            doc.items
                .iter()
                .find(|i| i.path.last().unwrap() == "inside")
                .unwrap()
                .publicly_reachable
        );
        assert!(
            !doc.items
                .iter()
                .find(|i| i.path.last().unwrap() == "hidden")
                .unwrap()
                .publicly_reachable
        );
        assert!(doc.graph_visits < 100 + 24 * size);
        eprintln!(
            "discovery shared glob size={size} visits={}",
            doc.graph_visits
        );
    }
}

#[test]
fn discovery_error_classes_are_machine_readable_without_raw_provider_text() {
    let mut unsupported = fixture();
    unsupported["format_version"] = json!(62);
    let error = parse(&unsupported).unwrap_err();
    let value = crate::package::CommandErrorFamily::Rust.render(&error);
    assert_eq!(value["error"]["kind"], "DiscoveryUnavailable");
    assert_eq!(value["error"]["reason"], "unsupported_schema");
    let mut invalid = fixture();
    invalid["index"]["2"]["inner"]["use"]["id"] = json!(999);
    assert_eq!(
        crate::package::CommandErrorFamily::Rust.render(&parse(&invalid).unwrap_err())["error"]["kind"],
        "DiscoveryInvalidData"
    );
    let mut restricted = fixture();
    restricted["index"]["1"]["visibility"] = json!({"restricted":{"parent":999,"path":"private"}});
    assert!(parse(&restricted).is_err());
}

#[test]
fn opaque_provider_fields_are_bounded_and_duplicate_references_fail_closed() {
    let f = fixture();
    let source = serde_json::to_string(&f).unwrap();
    let duplicate = source.replacen("\"is_glob\":false", "\"id\":999,\"is_glob\":false", 1);
    assert!(
        normalize(
            duplicate.as_bytes(),
            identity(duplicate.as_bytes()),
            Limits::default()
        )
        .is_err()
    );
    let mut f = fixture();
    let function = f["index"]["1"]["inner"]["function"]
        .as_object_mut()
        .unwrap();
    for i in 0..65 {
        function.insert(format!("extra{i}"), Value::Null);
    }
    assert!(parse(&f).is_err());
}

#[test]
fn distinct_opaque_namespaces_do_not_create_false_identity_ambiguity() {
    let mut f = fixture();
    f["index"]["1"]["inner"] = json!({"macro":"macro_rules! double {}"});
    f["index"]["5"]["inner"] = json!({"struct":{}});
    f["paths"]["5"] = f["paths"]["1"].clone();
    let doc = parse(&f).unwrap();
    assert_eq!(doc.completeness, Completeness::Partial);
    assert!(doc.items.iter().any(|i| i.kind == Kind::Macro));
    assert!(doc.items.iter().any(|i| i.kind == Kind::Struct));
}

fn stripped_nested_fixture() -> Value {
    let mut f = fixture();
    f["index"]["0"]["inner"]["module"]["items"] = json!([1, 2, 4]);
    f["paths"].as_object_mut().unwrap().remove("3");
    f["index"]["3"]["visibility"] = json!("crate");
    f["index"]["3"]["span"] = json!({"filename":"src/lib.rs","begin":[1,1],"end":[5,1]});
    f["index"]["3"]["inner"]["module"]["items"] = json!([6]);
    f["index"]["4"]["inner"]["use"] =
        json!({"name":"hidden","source":"hidden","id":3,"is_glob":true});
    f["index"]["6"] = json!({"id":6,"crate_id":0,"name":null,"visibility":"public","span":{"filename":"src/lib.rs","begin":[4,1],"end":[4,22]},"inner":{"use":{"name":"inner","source":"inner","id":7,"is_glob":true}}});
    f["index"]["7"] = json!({"id":7,"crate_id":0,"name":"inner","visibility":{"restricted":{"parent":3,"path":"::hidden"}},"span":{"filename":"src/lib.rs","begin":[2,1],"end":[3,1]},"inner":{"module":{"items":[5],"is_stripped":true}}});
    f["paths"]["5"]["path"] = json!(["fixture", "hidden", "inner", "inside"]);
    f
}
fn renumber_provider(f: &Value) -> Value {
    fn visit(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    if matches!(key.as_str(), "id" | "root" | "parent") && value.is_u64() {
                        *value = json!(value.as_u64().unwrap() + 1000);
                    } else if matches!(
                        key.as_str(),
                        "items" | "variants" | "fields" | "impls" | "implementations"
                    ) && value.is_array()
                    {
                        for id in value.as_array_mut().unwrap() {
                            if let Some(n) = id.as_u64() {
                                *id = json!(n + 1000);
                            }
                        }
                    } else {
                        visit(value);
                    }
                }
            }
            Value::Array(values) => {
                for value in values {
                    visit(value);
                }
            }
            _ => {}
        }
    }
    let mut changed = f.clone();
    visit(&mut changed);
    for table in ["index", "paths"] {
        let original = changed[table].take();
        let mut remapped = serde_json::Map::new();
        for (id, value) in original.as_object().unwrap() {
            remapped.insert(
                (id.parse::<u64>().unwrap() + 1000).to_string(),
                value.clone(),
            );
        }
        changed[table] = Value::Object(remapped);
    }
    changed
}
#[test]
fn stripped_nested_reexport_graph_uses_definition_anchors_and_stable_ids() {
    let f = stripped_nested_fixture();
    let original = parse(&f).unwrap();
    assert!(
        original
            .items
            .iter()
            .find(|i| i.path.last().is_some_and(|n| n == "inside"))
            .unwrap()
            .publicly_reachable
    );
    assert_eq!(original.items.iter().filter(|i| !i.path_known).count(), 3);
    for item in original.items.iter().filter(|i| !i.path_known) {
        assert!(item.path.is_empty());
        assert_eq!(item.provenance, "rustdoc_json_path_unknown");
    }
    for edge in &original.reexports {
        assert!(original.items.iter().any(|i| i.identity == edge.target));
    }
    let changed = parse(&renumber_provider(&f)).unwrap();
    assert_eq!(original.items, changed.items);
    assert_eq!(original.reexports, changed.reexports);
}
#[test]
fn unlocated_stripped_containers_do_not_block_known_public_children() {
    let mut f = stripped_nested_fixture();
    f["index"]["3"]["span"] = Value::Null;
    f["index"]["7"]["span"] = Value::Null;
    let doc = parse(&f).unwrap();
    assert_eq!(doc.completeness, Completeness::Partial);
    assert!(
        doc.items
            .iter()
            .find(|i| i.path.last().is_some_and(|n| n == "inside"))
            .unwrap()
            .publicly_reachable
    );
    assert!(
        doc.reexports
            .iter()
            .all(|e| doc.items.iter().any(|i| i.identity == e.target))
    );
}
fn namespace_fixture() -> Value {
    let mut f = fixture();
    f["index"]["0"]["inner"]["module"]["items"] = json!([1, 2, 4, 8]);
    for id in ["3", "5"] {
        f["index"].as_object_mut().unwrap().remove(id);
        f["paths"].as_object_mut().unwrap().remove(id);
    }
    f["index"]["8"] = json!({"id":8,"crate_id":0,"name":"E","visibility":"public","span":null,"inner":{"enum":{"variants":[9]}}});
    f["index"]["9"] = json!({"id":9,"crate_id":0,"name":"A","visibility":"default","span":null,"inner":{"variant":{"kind":"plain"}}});
    f["paths"]["8"] = json!({"crate_id":0,"path":["fixture","E"],"kind":"enum"});
    f["paths"]["9"] = json!({"crate_id":0,"path":["fixture","E","A"],"kind":"variant"});
    f["index"]["2"]["inner"]["use"]["name"] = json!("Shared");
    f["index"]["4"]["inner"]["use"] = json!({"name":"Shared","source":"E","id":8,"is_glob":false});
    f
}
#[test]
fn reexport_namespaces_distinguish_type_and_value_and_reject_overlap() {
    let f = namespace_fixture();
    let doc = parse(&f).unwrap();
    let imports: Vec<_> = doc
        .items
        .iter()
        .filter(|i| i.kind == Kind::Reexport)
        .collect();
    assert_eq!(imports.len(), 2);
    assert_ne!(imports[0].identity, imports[1].identity);
    assert!(imports.iter().any(|i| i.namespace == Namespace::Type));
    assert!(imports.iter().any(|i| i.namespace == Namespace::Value));
    let remapped = parse(&renumber_provider(&f)).unwrap();
    assert_eq!(doc.items, remapped.items);
    assert_eq!(doc.reexports, remapped.reexports);
    let mut duplicate = f.clone();
    duplicate["index"]["4"]["inner"]["use"]["id"] = json!(1);
    assert!(
        parse(&duplicate)
            .unwrap_err()
            .to_string()
            .contains("ambiguous")
    );
    let mut overlap = f;
    overlap["index"]["8"]["inner"] = json!({"struct":{"kind":"unit"}});
    assert!(
        parse(&overlap)
            .unwrap_err()
            .to_string()
            .contains("ambiguous")
    );
}
#[test]
fn default_visibility_inherits_enum_and_trait_and_is_unknown_without_owner() {
    let mut f = namespace_fixture();
    let doc = parse(&f).unwrap();
    let variant = doc.items.iter().find(|i| i.kind == Kind::Variant).unwrap();
    assert_eq!(variant.visibility, Visibility::Public);
    assert!(variant.publicly_reachable);
    f["index"]["8"]["visibility"] = json!("crate");
    assert_eq!(
        parse(&f)
            .unwrap()
            .items
            .iter()
            .find(|i| i.kind == Kind::Variant)
            .unwrap()
            .visibility,
        Visibility::Private
    );
    f["index"]["8"]["inner"]["enum"]["variants"] = json!([]);
    assert_eq!(
        parse(&f)
            .unwrap()
            .items
            .iter()
            .find(|i| i.kind == Kind::Variant)
            .unwrap()
            .visibility,
        Visibility::Unknown
    );
    let mut f = fixture();
    f["index"]["0"]["inner"]["module"]["items"] = json!([3]);
    f["index"]["3"]["visibility"] = json!("public");
    f["index"]["3"]["inner"] = json!({"trait":{"items":[5]}});
    f["index"]["5"]["visibility"] = json!("default");
    let doc = parse(&f).unwrap();
    let method = doc
        .items
        .iter()
        .find(|i| i.path.last().is_some_and(|n| n == "inside"))
        .unwrap();
    assert_eq!(method.visibility, Visibility::Public);
    assert!(method.publicly_reachable);
}
#[test]
fn never_is_a_known_type_in_supported_provider_signatures() {
    let mut f = fixture();
    f["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"primitive":"never"});
    let doc = parse(&f).unwrap();
    let f = doc
        .items
        .iter()
        .find(|i| i.path.last().is_some_and(|n| n == "double"))
        .unwrap();
    assert_eq!(f.signature.as_ref().unwrap().output, Type::Never);
}
#[test]
fn namespace_chain_resolution_is_linear_and_cycles_remain_unknown() {
    for size in [1usize, 8, 64] {
        let mut f = fixture();
        f["index"]["0"]["inner"]["module"]["items"] = json!([1]);
        f["index"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key == "0" || key == "1");
        f["paths"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key == "0" || key == "1");
        for i in 0..size {
            let id = 100 + i;
            f["index"][id.to_string()] = json!({"id":id,"crate_id":0,"name":null,"visibility":"public","span":null,"inner":{"use":{"name":format!("alias{i}"),"source":"double","id":if i+1==size{1}else{id+1},"is_glob":false}}});
            f["index"]["0"]["inner"]["module"]["items"]
                .as_array_mut()
                .unwrap()
                .push(json!(id));
        }
        let doc = parse(&f).unwrap();
        assert!(
            doc.items
                .iter()
                .filter(|i| i.kind == Kind::Reexport)
                .all(|i| i.namespace == Namespace::Value)
        );
        assert!(doc.graph_visits <= 100 + 24 * size);
        f["index"][(99 + size).to_string()]["inner"]["use"]["id"] = json!(100);
        let cycle = parse(&f).unwrap();
        assert!(
            cycle
                .items
                .iter()
                .filter(|i| i.kind == Kind::Reexport)
                .all(|i| i.namespace == Namespace::Unknown)
        );
        assert!(cycle.graph_visits <= 100 + 24 * size);
        eprintln!(
            "discovery namespaces size={size} chain_visits={} cycle_visits={}",
            doc.graph_visits, cycle.graph_visits
        );
    }
}

#[test]
fn external_same_path_type_and_value_reexports_keep_distinct_targets() {
    let mut f = fixture();
    for (id, kind) in [(98, "enum"), (99, "function")] {
        f["paths"][id.to_string()] = json!({"crate_id":9,"path":["foreign","Foo"],"kind":kind});
    }
    f["index"]["2"]["inner"]["use"]["id"] = json!(98);
    f["index"]["4"]["inner"]["use"]["id"] = json!(99);
    f["index"]["2"]["inner"]["use"]["name"] = json!("Foo");
    f["index"]["4"]["inner"]["use"]["name"] = json!("Foo");
    let doc = parse(&f).unwrap();
    assert_ne!(doc.reexports[0].target, doc.reexports[1].target);
    let targets: Vec<_> = doc
        .items
        .iter()
        .filter(|i| i.provenance == "external_package_unknown")
        .collect();
    assert_eq!(targets.len(), 2);
    assert!(targets.iter().any(|i| i.namespace == Namespace::Type));
    assert!(targets.iter().any(|i| i.namespace == Namespace::Value));
    assert_eq!(doc.items, parse(&renumber_provider(&f)).unwrap().items);
}

#[test]
fn glob_and_anonymous_import_ids_are_stable_declaration_identities() {
    for anonymous in [false, true] {
        let mut f = fixture();
        for id in ["2", "4"] {
            f["index"][id]["inner"]["use"]["name"] = json!(if anonymous { "_" } else { "inner" });
            f["index"][id]["inner"]["use"]["is_glob"] = json!(!anonymous);
        }
        let original = parse(&f).unwrap();
        assert_eq!(original.reexports.len(), 2);
        assert_ne!(original.reexports[0].from, original.reexports[1].from);
        let remapped = parse(&renumber_provider(&f)).unwrap();
        assert_eq!(original.items, remapped.items);
        assert_eq!(original.reexports, remapped.reexports);
        // Even a repeated import with identical source/target and absent spans
        // has a stable position within its containing declaration list.
        f["index"]["4"]["inner"] = f["index"]["2"]["inner"].clone();
        let duplicate = parse(&f).unwrap();
        assert_eq!(duplicate.reexports.len(), 2);
        assert_ne!(duplicate.reexports[0].from, duplicate.reexports[1].from);
        assert_eq!(
            duplicate.items,
            parse(&renumber_provider(&f)).unwrap().items
        );
    }
}
#[test]
fn unknown_external_packages_never_share_named_type_or_target_identity() {
    let mut f = fixture();
    for (id, crate_id, import_id, function_id) in [(98, 9, "2", "1"), (99, 10, "4", "5")] {
        f["paths"][id.to_string()] =
            json!({"crate_id":crate_id,"path":["foreign","E"],"kind":"enum"});
        f["index"][import_id]["inner"]["use"]["id"] = json!(id);
        f["index"][function_id]["inner"]["function"]["sig"]["output"] =
            json!({"resolved_path":{"id":id,"path":"E","args":null}});
    }
    let doc = parse(&f).unwrap();
    assert_ne!(doc.reexports[0].target, doc.reexports[1].target);
    assert!(doc.type_paths.is_empty());
    assert!(
        doc.items
            .iter()
            .filter_map(|i| i.signature.as_ref())
            .all(|s| s.output == Type::Unknown)
    );
    let remapped = parse(&renumber_provider(&f)).unwrap();
    assert_eq!(doc.items, remapped.items);
    assert_eq!(doc.reexports, remapped.reexports);
}
#[test]
fn glob_scope_conflicts_are_unknown_but_explicit_routes_remain_proved() {
    let mut f = fixture();
    f["index"]["0"]["inner"]["module"]["items"] = json!([4]);
    f["index"]["3"]["visibility"] = json!("crate");
    f["index"]["4"]["inner"]["use"] =
        json!({"name":"hidden","source":"hidden","id":3,"is_glob":true});
    let proved = parse(&f).unwrap();
    assert!(
        proved
            .items
            .iter()
            .find(|i| i.path.last().is_some_and(|n| n == "inside"))
            .unwrap()
            .publicly_reachable
    );
    // An explicit binding can shadow the glob; conservatively do not flatten
    // transitive export sets or infer that omitted provider candidates are safe.
    f["index"]["0"]["inner"]["module"]["items"] = json!([1, 4]);
    f["index"]["1"]["name"] = json!("inside");
    f["paths"]["1"]["path"] = json!(["fixture", "inside"]);
    let doc = parse(&f).unwrap();
    let hidden = doc
        .items
        .iter()
        .find(|i| i.path == ["fixture", "hidden", "inside"])
        .unwrap();
    assert!(!hidden.publicly_reachable && !hidden.reachability_known);
    assert!(
        doc.items
            .iter()
            .find(|i| i.path == ["fixture", "inside"])
            .unwrap()
            .publicly_reachable
    );
}

#[test]
fn glob_scope_analysis_shares_large_targets_across_many_scopes() {
    for size in [1usize, 8, 64] {
        let mut f = fixture();
        let function = f["index"]["1"].clone();
        f["index"]
            .as_object_mut()
            .unwrap()
            .retain(|id, _| id == "0" || id == "3");
        f["paths"]
            .as_object_mut()
            .unwrap()
            .retain(|id, _| id == "0" || id == "3");
        f["index"]["3"]["visibility"] = json!("crate");
        f["index"]["3"]["inner"]["module"]["items"] = json!([]);
        f["index"]["0"]["inner"]["module"]["items"] = json!([3]);
        for i in 0..size {
            let member = 100 + i;
            let mut item = function.clone();
            item["id"] = json!(member);
            item["name"] = json!(format!("member{i}"));
            f["index"][member.to_string()] = item;
            f["index"]["3"]["inner"]["module"]["items"]
                .as_array_mut()
                .unwrap()
                .push(json!(member));
            let scope = 1000 + i * 3;
            let export = scope + 1;
            let own = scope + 2;
            f["index"][scope.to_string()] = json!({"id":scope,"crate_id":0,"name":format!("api{i}"),"visibility":"public","span":null,"inner":{"module":{"items":[export,own]}}});
            f["index"][export.to_string()] = json!({"id":export,"crate_id":0,"name":null,"visibility":"public","span":null,"inner":{"use":{"name":"hidden","source":"hidden","id":3,"is_glob":true}}});
            let mut own_item = function.clone();
            own_item["id"] = json!(own);
            own_item["name"] = json!("own");
            f["index"][own.to_string()] = own_item;
            f["index"]["0"]["inner"]["module"]["items"]
                .as_array_mut()
                .unwrap()
                .push(json!(scope));
        }
        let doc = parse(&f).unwrap();
        assert!(
            doc.items
                .iter()
                .filter(|i| i.kind == Kind::Function)
                .all(|i| i.publicly_reachable)
        );
        assert!(doc.graph_visits < 200 + 180 * size);
        eprintln!(
            "discovery scoped shared target size={size} visits={}",
            doc.graph_visits
        );
    }
}

#[test]
fn unresolved_external_aliases_do_not_multiply_path_storage_or_output() {
    for aliases in [1usize, 8, 64] {
        let mut serialized_size = None;
        for path_bytes in [1usize, 1024, 65536] {
            let mut f = fixture();
            f["paths"]["99"] =
                json!({"crate_id":9,"path":["foreign","E".repeat(path_bytes)],"kind":"enum"});
            f["index"]["0"]["inner"]["module"]["items"] = json!([]);
            f["index"]
                .as_object_mut()
                .unwrap()
                .retain(|id, _| id == "0");
            f["paths"]
                .as_object_mut()
                .unwrap()
                .retain(|id, _| id == "0" || id == "99");
            for alias in 0..aliases {
                let id = 100 + alias;
                f["index"][id.to_string()] = json!({"id":id,"crate_id":0,"name":null,"visibility":"public","span":null,"inner":{"use":{"name":format!("Alias{alias}"),"source":"Short","id":99,"is_glob":false}}});
                f["index"]["0"]["inner"]["module"]["items"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(id));
            }
            let doc = parse(&f).unwrap();
            let targets: Vec<_> = doc
                .items
                .iter()
                .filter(|i| i.provenance == "external_package_unknown")
                .collect();
            assert_eq!(targets.len(), aliases);
            assert!(targets.iter().all(|i| !i.path_known && i.path.is_empty()));
            let distinct: std::collections::HashSet<_> =
                doc.reexports.iter().map(|e| &e.target).collect();
            assert_eq!(distinct.len(), aliases);
            let encoded = serde_json::to_vec(&doc).unwrap();
            // Vary P independently of R. Only fixed-width input digests change;
            // neither the unresolved vertices nor their serialization grow in P.
            if let Some(size) = serialized_size {
                assert_eq!(encoded.len(), size);
            } else {
                serialized_size = Some(encoded.len());
            }
            assert!(encoded.len() < 3000 + 1500 * aliases);
            assert!(doc.graph_visits < 100 + 40 * aliases);
            let remapped = parse(&renumber_provider(&f)).unwrap();
            assert_eq!(doc.items, remapped.items);
            assert_eq!(doc.reexports, remapped.reexports);
            eprintln!(
                "discovery external aliases={aliases} path_bytes={path_bytes} external_path_bytes=0 serialized_bytes={} visits={}",
                encoded.len(),
                doc.graph_visits
            );
        }
    }
}

#[test]
fn proposal_discovery_normalizes_standard_types_and_aliases_without_leaf_guessing() {
    let mut f = fixture();
    f["paths"]["90"] = json!({"crate_id":1,"path":["alloc","string","String"],"kind":"struct"});
    f["paths"]["91"] = json!({"crate_id":1,"path":["core","option","Option"],"kind":"enum"});
    let string = json!({"resolved_path":{"path":"String","id":90,"args":null}});
    f["index"]["1"]["inner"]["function"]["sig"]["output"] = json!({"resolved_path":{"path":"Option","id":91,"args":{"angle_bracketed":{"args":[{"type":string}],"constraints":[]}}}});
    let doc = parse(&f).unwrap();
    let sig = doc.items.iter().find_map(|i| i.signature.as_ref()).unwrap();
    assert!(sig.free_function);
    assert!(
        matches!(&sig.output, Type::Standard {name, arguments} if name == "Option" && matches!(&arguments[0], Type::Standard { name, .. } if name == "String"))
    );
    f["paths"]["90"]["path"] = json!(["another", "string", "String"]);
    let doc = parse(&f).unwrap();
    assert!(
        matches!(&doc.items.iter().find_map(|i| i.signature.as_ref()).unwrap().output, Type::Standard { arguments, .. } if arguments[0] == Type::Unknown)
    );
    f["index"]["10"] = json!({"id":10,"crate_id":0,"name":"Number","visibility":"public","span":null,"inner":{"type_alias":{"type":{"primitive":"i64"},"generics":{"params":[],"where_predicates":[]}}}});
    f["index"]["0"]["inner"]["module"]["items"]
        .as_array_mut()
        .unwrap()
        .push(json!(10));
    f["paths"]["10"] = json!({"crate_id":0,"path":["fixture","Number"],"kind":"type_alias"});
    f["index"]["1"]["inner"]["function"]["sig"]["output"] =
        json!({"resolved_path":{"path":"Number","id":10,"args":null}});
    let doc = parse(&f).unwrap();
    assert_eq!(doc.type_paths.len(), 1);
    assert_eq!(
        doc.type_paths[0].alias,
        Some(Type::Primitive { name: "i64".into() })
    );
    assert!(doc.type_paths[0].alias_public);
}

#[test]
fn proposal_discovery_rejected_provider_type_categories_never_gain_authority() {
    for ty in [
        json!({"impl_trait":[]}),
        json!({"dyn_trait":{"traits":[],"lifetime":null}}),
        json!({"raw_pointer":{"is_mutable":false,"type":{"primitive":"i64"}}}),
        json!({"function_pointer":{"sig":{"inputs":[],"output":null,"is_c_variadic":false},"generic_params":[],"header":{"is_const":false,"is_unsafe":false,"is_async":false,"abi":"Rust"}}}),
        json!({"generic":"T"}),
    ] {
        let mut f = fixture();
        f["index"]["1"]["inner"]["function"]["sig"]["output"] = ty;
        let doc = parse(&f).unwrap();
        assert_eq!(
            doc.items
                .iter()
                .find_map(|i| i.signature.as_ref())
                .unwrap()
                .output,
            Type::Unknown
        );
    }
}

#[test]
fn proposal_discovery_where_clauses_and_lifetime_parameters_are_not_concrete() {
    for generics in [
        json!({"params":[], "where_predicates":[{"bound_predicate":{"type":{"primitive":"i64"},"bounds":[],"generic_params":[]}}]}),
        json!({"params":[{"name":"'a","kind":{"lifetime":{"outlives":[]}}}], "where_predicates":[]}),
    ] {
        let mut f = fixture();
        f["index"]["1"]["inner"]["function"]["generics"] = generics;
        let doc = parse(&f).unwrap();
        assert!(
            !doc.items
                .iter()
                .find_map(|i| i.signature.as_ref())
                .unwrap()
                .generic_facts_known
        );
    }
}
