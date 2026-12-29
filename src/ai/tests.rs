use super::*;

fn attach_call_sites(
    sites: crate::semantic::call_graph::CallSites,
    bodyless: Option<RuntimeEffects>,
    indirect: bool,
    spawned_unknown: Option<bool>,
) -> Function {
    let caller = FunctionId::free("caller");
    let key = (UnitId::ENTRY, caller);
    let unknown_span = sites.unknown_span.unwrap_or(Span::new(20, 30, 1, 1));
    let mut semantic = semantic::Captured::default();
    if let Some(spawned) = spawned_unknown {
        semantic.call_sites.push(semantic::CapturedCallSite {
            caller,
            span: unknown_span,
            target: None,
            operation: "unknown".into(),
        });
        if spawned {
            semantic.spawn_sites.insert(unknown_span, unknown_span);
        }
    }
    let mut graph = CallGraph::default();
    graph.merge(caller, sites);
    let capture = CapturedUnit {
        graph,
        indirect: Default::default(),
        semantic,
        symbols: Default::default(),
        symbol_owners: Default::default(),
        symbol_details: Default::default(),
        declarations: Default::default(),
        identities: Default::default(),
        lambda_names: Default::default(),
        lambda_owners: Default::default(),
        rename_calls: Default::default(),
        direct: Default::default(),
        own_effects: Default::default(),
        dispatches: Default::default(),
        dispatch_sites: Default::default(),
        interfaces: Default::default(),
        templates: Default::default(),
    };
    let node = serde_json::from_value(serde_json::json!({
        "id":"caller", "module":"m", "name":"caller", "locations":[],
        "synthetic":false, "fingerprint":"", "body_fingerprint":"",
        "callees":[], "runtime_effects":0, "unknown":false, "unresolved":[]
    }))
    .unwrap();
    let mut nodes = HashMap::from([(key, node)]);
    let paths = HashMap::from([(UnitId::ENTRY, "main.wi".into())]);
    let resolve = |unit, target| (unit, target);
    let indirect_calls = if indirect {
        HashMap::from([(key, BTreeSet::from(["bucket".into()]))])
    } else {
        HashMap::new()
    };
    let incomplete_indirect = ["bucket"].into();
    let bodyless_target_effects = |_, _: &FunctionId| bodyless;
    let calls = CallSites {
        unit: UnitId::ENTRY,
        capture: &capture,
        paths: &paths,
        resolve: &resolve,
        indirect_calls: &indirect_calls,
        incomplete_indirect: &incomplete_indirect,
        bodyless_target_effects: &bodyless_target_effects,
    };
    let mut edges = HashMap::new();
    calls.attach(&mut nodes, &mut edges);
    nodes.remove(&key).unwrap()
}

#[test]
fn spawned_bodyless_and_missing_targets_mask_only_child_suspension() {
    for bodyless in [Some(RuntimeEffects::ALL), None] {
        for modes in [vec![true], vec![true, false], vec![false, true]] {
            let mut sites = crate::semantic::call_graph::CallSites::default();
            for &spawned in &modes {
                sites.record_target(FunctionId::free("callee"), spawned);
            }
            let node = attach_call_sites(sites, bodyless, false, None);
            let expected = if modes == [true] {
                RuntimeEffects::ALL.difference(RuntimeEffects::MAY_SUSPEND)
            } else {
                RuntimeEffects::ALL
            };
            assert_eq!(node.runtime_effects, expected.bits());
            assert_eq!(node.unknown, bodyless.is_none());
        }
    }
}

#[test]
fn incomplete_indirect_bucket_owns_its_unknown_effects() {
    use crate::semantic::call_graph::{CallSites, UnsupportedInitialization};
    let sites = CallSites {
        has_unknown: true,
        unsupported_initialization: [UnsupportedInitialization::IndirectCall].into(),
        ..Default::default()
    };
    let node = attach_call_sites(sites.clone(), None, true, None);
    assert_eq!(node.runtime_effects, 0);
    assert!(!node.unknown);
    let mut unknown_ordinary = sites;
    unknown_ordinary.unknown_span = Some(Span::new(20, 30, 1, 1));
    let node = attach_call_sites(unknown_ordinary, None, true, None);
    assert_eq!(node.runtime_effects, RuntimeEffects::ALL.bits());
    assert!(node.unknown);
}

#[test]
fn unresolved_local_boundaries_require_explicit_spawn_provenance() {
    use crate::semantic::call_graph::{CallSites, UnsupportedInitialization};
    for spawned in [None, Some(false), Some(true)] {
        let sites = CallSites {
            has_unknown: true,
            unknown_span: Some(Span::new(20, 30, 1, 1)),
            unsupported_initialization: [UnsupportedInitialization::UnresolvedCall].into(),
            ..Default::default()
        };
        let node = attach_call_sites(sites.clone(), None, false, spawned);
        let expected = if spawned == Some(true) {
            RuntimeEffects::ALL.difference(RuntimeEffects::MAY_SUSPEND)
        } else {
            RuntimeEffects::ALL
        };
        assert_eq!(node.runtime_effects, expected.bits());
        assert!(node.unknown);
        let mut other_boundary = sites;
        other_boundary
            .unsupported_initialization
            .insert(UnsupportedInitialization::RuntimeCallback);
        let node = attach_call_sites(other_boundary, None, false, spawned);
        assert_eq!(node.runtime_effects, RuntimeEffects::ALL.bits());
    }
}

#[test]
fn interface_routes_keep_explicit_spawn_locations() {
    let site = Span::new(6, 20, 1, 7);
    let keyword = Span::new(0, 5, 1, 1);
    let mut semantic = SemanticFacts::default();
    let paths = HashMap::from([(crate::module::ModuleId(site.file_id.0), "main.wi".into())]);
    attach_interface_calls(
        &mut semantic,
        vec![interfaces::RoutedCall {
            caller: "caller".into(),
            method: "dispatch".into(),
            target: "dispatch".into(),
            span: site,
        }],
        &paths,
        &HashMap::from([(site, keyword)]),
    );
    let call = &semantic.effect_calls["caller"][0];
    assert_eq!(call.location.start, 6);
    assert_eq!(call.task_site.as_ref().unwrap().start, 0);
    assert_eq!(call.task_site.as_ref().unwrap().end, 20);
}

#[test]
fn unknown_dispatch_stays_shared_behind_call_boundaries() {
    let caller = (UnitId::ENTRY, FunctionId::free("caller"));
    let node = attach_call_sites(Default::default(), None, false, None);
    let nodes = HashMap::from([(caller, node)]);
    let key = ("Owner".into(), "work".into());
    let dispatches = HashMap::from([(key.clone(), BTreeSet::from([caller]))]);
    let mut dispatch = dispatch::Dispatch {
        functions: vec![],
        queries: HashMap::new(),
        visits: 0,
    };
    let mut changed = std::collections::HashSet::new();
    complete_unknown_dispatch(&mut dispatch, &dispatches, &nodes, &mut changed);
    complete_unknown_dispatch(&mut dispatch, &dispatches, &nodes, &mut changed);
    assert_eq!(dispatch.functions.len(), 1);
    let target = &dispatch.queries[&key];
    assert!(changed.contains(target));
    let mut edges = HashMap::new();
    apply_dispatch_queries(dispatches, &dispatch.queries, &mut edges);
    assert_eq!(edges[&caller], BTreeSet::from([target.clone()]));
    assert_eq!(nodes[&caller].runtime_effects, 0);
    assert!(dispatch.functions[0].unknown);
    assert_eq!(
        dispatch.functions[0].runtime_effects,
        RuntimeEffects::ALL.bits()
    );
}

#[test]
fn token_ranges_ignore_offsets_but_detect_changes_with_linear_storage() {
    for n in [16, 64, 256, 1024, 4096] {
        // All nested ranges share one prefix inventory: no repeated hashing
        // of the contents of each increasingly deep enclosing range.
        let source = format!("{}x{}", "(".repeat(n), ")".repeat(n));
        let hashes = TokenHashes::new(&source).unwrap();
        assert_eq!(hashes.spans.len(), 2 * n + 1);
        assert_eq!(hashes.prefix.len(), 2 * n + 2);
        let shifted = format!("// ignored\n{source}");
        let other = TokenHashes::new(&shifted).unwrap();
        for i in 0..n {
            assert_eq!(
                hashes.range(Span::new(i, source.len() - i, 1, 1)),
                other.range(Span::new(i + 11, source.len() - i + 11, 2, 1))
            );
        }
        println!(
            "token-ranges depth={n} tokens={} prefix_entries={} ranges={n}",
            hashes.spans.len(),
            hashes.prefix.len()
        );
    }
    let a = TokenHashes::new("return 1;").unwrap();
    let b = TokenHashes::new("return 2;").unwrap();
    assert_ne!(
        a.range(Span::new(0, 9, 1, 1)),
        b.range(Span::new(0, 9, 1, 1))
    );
}
