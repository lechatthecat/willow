#![allow(
    clippy::unwrap_used,
    reason = "Deterministic proposal fixtures fail directly"
)]
use super::*;

fn primitive(name: &str) -> d::Type {
    d::Type::Primitive { name: name.into() }
}
fn standard(name: &str, arguments: Vec<d::Type>) -> d::Type {
    d::Type::Standard {
        name: name.into(),
        arguments,
    }
}
fn reference(ty: d::Type) -> d::Type {
    d::Type::Reference {
        mutable: false,
        lifetime: None,
        referent: Box::new(ty),
    }
}
fn fixture() -> d::Document {
    let mut doc: d::Document = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/rust_discovery/normalized.json"
    ))
    .unwrap();
    let root = doc
        .items
        .iter()
        .find(|i| i.kind == d::Kind::Module && i.path.len() == 1)
        .unwrap()
        .clone();
    doc.items.retain(|i| i.path == ["fixture", "double"]);
    doc.items.push(root);
    let sig = doc.items[0].signature.as_mut().unwrap();
    sig.inputs = vec![primitive("i64")];
    sig.output = primitive("i64");
    doc.module_children.clear();
    doc.reexports.clear();
    doc.type_paths.clear();
    doc
}
fn select() -> Selection {
    Selection {
        item: "fixture::double".into(),
        name: "double".into(),
    }
}
fn proposal(doc: &d::Document) -> Proposal {
    plan(
        doc,
        &[select()],
        "renamed",
        &HashSet::new(),
        Limits::default(),
    )
    .unwrap()
}
fn assert_reason(doc: &d::Document, reason: Reason) {
    assert_eq!(proposal(doc).items[0].reason, Some(reason));
}
fn named(doc: &d::Document, id: &str) -> d::Type {
    d::Type::Named {
        path_identity: id.into(),
        package: Some(doc.identity.package.identity.clone()),
    }
}

#[test]
fn proposals_positive_scalar_owned_borrowed_and_nested_categories() {
    let types = [
        primitive("i64"),
        primitive("f64"),
        primitive("bool"),
        standard("String", vec![]),
        standard("Vec", vec![primitive("u8")]),
        reference(primitive("str")),
        reference(d::Type::Slice {
            element: Box::new(primitive("u8")),
        }),
        standard(
            "Option",
            vec![standard(
                "Result",
                vec![
                    standard("String", vec![]),
                    standard("Vec", vec![primitive("u8")]),
                ],
            )],
        ),
        standard("Option", vec![reference(primitive("str"))]),
    ];
    for ty in types {
        let mut doc = fixture();
        doc.items[0].signature.as_mut().unwrap().inputs = vec![ty];
        let p = proposal(&doc);
        assert_eq!(p.items[0].status, Status::Supported, "{p:?}");
        assert_eq!(
            p.effects,
            RustBridgeSymbol::new("x".into(), vec![], Scalar::Void).effects
        );
        assert!(!p.rust_source.contains("unsafe") && !p.rust_source.contains("assume"));
    }
    let mut doc = fixture();
    doc.items[0].signature.as_mut().unwrap().output = d::Type::Tuple { elements: vec![] };
    assert_eq!(proposal(&doc).items[0].status, Status::Supported);
}
#[test]
fn proposals_reject_function_categories() {
    for (label, change, reason) in [
        ("unsafe", 0, Reason::Type),
        ("async", 1, Reason::Type),
        ("variadic", 2, Reason::Type),
        ("generic or where", 3, Reason::Generic),
        ("extern C", 4, Reason::Type),
        ("method", 5, Reason::Type),
    ] {
        let mut doc = fixture();
        let s = doc.items[0].signature.as_mut().unwrap();
        match change {
            0 => s.is_unsafe = true,
            1 => s.is_async = true,
            2 => s.variadic = true,
            3 => s.generic_facts_known = false,
            4 => s.abi = Some("C".into()),
            _ => s.free_function = false,
        }
        assert_eq!(proposal(&doc).items[0].reason, Some(reason), "{label}");
    }
}
#[test]
fn proposals_reject_type_ownership_and_lifetime_categories() {
    let mut lifetime = reference(primitive("str"));
    if let d::Type::Reference { lifetime, .. } = &mut lifetime {
        *lifetime = Some("'a".into());
    }
    let mut mutable = reference(primitive("str"));
    if let d::Type::Reference { mutable, .. } = &mut mutable {
        *mutable = true;
    }
    for (ty, reason) in [
        (primitive("u64"), Reason::Type),
        (d::Type::Never, Reason::Type),
        (d::Type::Unknown, Reason::Type),
        (d::Type::Tuple { elements: vec![] }, Reason::Type),
        (
            d::Type::Tuple {
                elements: vec![primitive("i64")],
            },
            Reason::Type,
        ),
        (lifetime, Reason::Lifetime),
        (mutable, Reason::Ownership),
        (reference(primitive("i64")), Reason::Ownership),
        (standard("Vec", vec![primitive("i64")]), Reason::Type),
        (standard("Option", vec![]), Reason::Type),
    ] {
        let mut doc = fixture();
        doc.items[0].signature.as_mut().unwrap().inputs = vec![ty];
        assert_reason(&doc, reason);
    }
    for ty in [
        reference(primitive("str")),
        standard("Option", vec![reference(primitive("str"))]),
    ] {
        let mut doc = fixture();
        doc.items[0].signature.as_mut().unwrap().output = ty;
        assert_reason(&doc, Reason::Ownership);
    }
}
#[test]
fn proposals_visibility_missing_metadata_and_arbitrary_items_fail_closed() {
    for visibility in [
        d::Visibility::Private,
        d::Visibility::Restricted,
        d::Visibility::Unknown,
    ] {
        let mut doc = fixture();
        doc.items[0].visibility = visibility;
        assert_reason(&doc, Reason::Visibility);
    }
    for kind in [
        d::Kind::Struct,
        d::Kind::Enum,
        d::Kind::Trait,
        d::Kind::Implementation,
        d::Kind::Unknown,
    ] {
        let mut doc = fixture();
        doc.items[0].kind = kind;
        assert_reason(&doc, Reason::Type);
    }
    let mut doc = fixture();
    doc.items[0].signature = None;
    assert_reason(&doc, Reason::Type);
    doc.items.clear();
    assert_eq!(proposal(&doc).items[0].status, Status::Ambiguous);
}
#[test]
fn proposals_explicit_adapter_precedes_even_missing_or_unsupported_metadata() {
    let mut doc = fixture();
    doc.items.clear();
    let p = plan(
        &doc,
        &[select()],
        "renamed",
        &HashSet::from(["double".into()]),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(p.items[0].reason, Some(Reason::Collision));
    assert!(p.items[0].detail.contains("explicit adapter"));
    assert!(p.rust_source.is_empty());
}
#[test]
fn proposals_duplicate_leaves_require_distinct_names_and_output_is_deterministic() {
    let mut doc = fixture();
    let mut second = doc.items[0].clone();
    second.identity = "second".into();
    second.path = vec!["fixture".into(), "other".into(), "double".into()];
    let mut module = doc.items[1].clone();
    module.identity = "other_module".into();
    module.path.push("other".into());
    doc.items.push(module);
    doc.items.push(second);
    let mut selection = vec![
        select(),
        Selection {
            item: "fixture::other::double".into(),
            name: "double".into(),
        },
    ];
    let p = plan(
        &doc,
        &selection,
        "renamed",
        &HashSet::new(),
        Limits::default(),
    )
    .unwrap();
    assert!(p.items.iter().all(|i| i.reason == Some(Reason::Collision)));
    selection[1].name = "other_double".into();
    let first = serde_json::to_vec(
        &plan(
            &doc,
            &selection,
            "renamed",
            &HashSet::new(),
            Limits::default(),
        )
        .unwrap(),
    )
    .unwrap();
    doc.items.reverse();
    selection.reverse();
    assert_eq!(
        first,
        serde_json::to_vec(
            &plan(
                &doc,
                &selection,
                "renamed",
                &HashSet::new(),
                Limits::default()
            )
            .unwrap()
        )
        .unwrap()
    );
}
#[test]
fn proposals_identity_includes_target_features_cfg_versions_and_signature() {
    let original = proposal(&fixture()).items[0].identity.clone();
    for change in 0..6 {
        let mut doc = fixture();
        match change {
            0 => doc.identity.target = "aarch64-apple-darwin".into(),
            1 => doc.identity.features.push("extra".into()),
            2 => doc.identity.cfg.push("custom".into()),
            3 => doc.identity.package.version = "2.0.0".into(),
            4 => doc.identity.package.identity.push('x'),
            _ => doc.items[0].signature.as_mut().unwrap().output = primitive("f64"),
        }
        assert_ne!(original, proposal(&doc).items[0].identity);
    }
    let mut doc = fixture();
    doc.schema = 99;
    assert!(
        plan(
            &doc,
            &[select()],
            "renamed",
            &HashSet::new(),
            Limits::default()
        )
        .is_err()
    );
}
#[test]
fn proposals_public_reexports_use_public_route_not_private_definition_path() {
    let mut doc = fixture();
    let mut alias = doc.items[0].clone();
    alias.identity = "reexport".into();
    alias.kind = d::Kind::Reexport;
    alias.signature = None;
    doc.items[0].path = vec!["fixture".into(), "hidden".into(), "double".into()];
    doc.items[0].publicly_reachable = true;
    doc.reexports.push(d::Reexport {
        unambiguous: true,
        from: alias.identity.clone(),
        target: doc.items[0].identity.clone(),
        visibility: d::Visibility::Public,
        glob: false,
    });
    doc.items.push(alias);
    let p = proposal(&doc);
    assert_eq!(p.items[0].status, Status::Supported);
    assert!(p.rust_source.contains("r#renamed::r#double"));
    assert!(!p.rust_source.contains("hidden"));
    let canonical = plan(
        &doc,
        &[Selection {
            item: "fixture::hidden::double".into(),
            name: "canonical".into(),
        }],
        "renamed",
        &HashSet::new(),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(canonical.items[0].status, Status::Supported);
    assert!(canonical.rust_source.contains("r#renamed::r#double"));
    doc.reexports[0].target = "reexport".into();
    assert_eq!(proposal(&doc).items[0].status, Status::Ambiguous);
}
#[test]
fn proposals_alias_cycles_missing_targets_and_visibility() {
    let mut doc = fixture();
    let a = named(&doc, "a");
    let b = named(&doc, "b");
    doc.type_paths = vec![
        d::TypePath {
            identity: "a".into(),
            path: vec![],
            alias: Some(b),
            alias_public: true,
        },
        d::TypePath {
            identity: "b".into(),
            path: vec![],
            alias: Some(a.clone()),
            alias_public: true,
        },
    ];
    doc.items[0].signature.as_mut().unwrap().inputs = vec![a];
    assert!(proposal(&doc).items[0].detail.contains("cycle"));
    doc.type_paths[1].alias = None;
    assert!(proposal(&doc).items[0].detail.contains("target"));
    doc.type_paths[1].alias = Some(primitive("i64"));
    assert_eq!(proposal(&doc).items[0].status, Status::Supported);
    doc.type_paths[1].alias_public = false;
    assert_reason(&doc, Reason::Visibility);
}
#[test]
fn proposals_shared_alias_analysis_counts_at_one_eight_and_sixty_four() {
    for rejected in [false, true] {
        for count in [1, 8, 64] {
            let mut doc = fixture();
            doc.type_paths.push(d::TypePath {
                identity: "shared".into(),
                path: vec![],
                alias: Some(if rejected {
                    d::Type::Unknown
                } else {
                    standard("Option", vec![standard("String", vec![])])
                }),
                alias_public: true,
            });
            doc.items[0].signature.as_mut().unwrap().inputs = vec![named(&doc, "shared")];
            let original = doc.items.remove(0);
            let mut selections = Vec::new();
            for i in 0..count {
                let mut item = original.clone();
                item.identity = format!("id{i}");
                item.path[1] = format!("f{i}");
                selections.push(Selection {
                    item: item.path.join("::"),
                    name: format!("f{i}"),
                });
                doc.items.push(item);
            }
            let p = plan(
                &doc,
                &selections,
                "renamed",
                &HashSet::new(),
                Limits::default(),
            )
            .unwrap();
            assert_eq!(p.counts.alias_resolutions, 1);
            assert_eq!(p.counts.item_visits, count);
            assert_eq!(
                p.counts.type_visits,
                if rejected { count + 2 } else { 2 * count + 4 }
            );
            assert_eq!(
                p.rust_source.matches("pub fn ").count(),
                if rejected { 0 } else { count }
            );
        }
    }
}
#[test]
fn proposals_all_configurable_limits_fail_before_generation() {
    let doc = fixture();
    let mut limits = Limits {
        arity: 1,
        ..Limits::default()
    };
    let mut wide = doc.clone();
    wide.items[0]
        .signature
        .as_mut()
        .unwrap()
        .inputs
        .push(primitive("bool"));
    assert_eq!(
        plan(&wide, &[select()], "renamed", &HashSet::new(), limits)
            .unwrap()
            .items[0]
            .reason,
        Some(Reason::Limit)
    );
    limits = Limits::default();
    limits.depth = 1;
    wide.items[0].signature.as_mut().unwrap().output = standard("Option", vec![primitive("i64")]);
    assert_eq!(
        plan(&wide, &[select()], "renamed", &HashSet::new(), limits)
            .unwrap()
            .items[0]
            .reason,
        Some(Reason::Limit)
    );
    for change in 0..4 {
        let mut limits = Limits::default();
        match change {
            0 => limits.source_bytes = 1,
            1 => limits.nodes = 1,
            2 => limits.items = 1,
            _ => limits.output_bytes = 1,
        }
        let selections = if change == 2 {
            vec![
                select(),
                Selection {
                    item: select().item,
                    name: "second".into(),
                },
            ]
        } else {
            vec![select()]
        };
        let result = plan(&doc, &selections, "renamed", &HashSet::new(), limits);
        assert!(
            result.is_err()
                || result
                    .unwrap()
                    .items
                    .iter()
                    .all(|i| i.reason == Some(Reason::Limit))
        );
    }
    for change in 0..6 {
        let mut limits = Limits::default();
        match change {
            0 => limits.source_bytes = usize::MAX,
            1 => limits.nodes = usize::MAX,
            2 => limits.depth = usize::MAX,
            3 => limits.arity = usize::MAX,
            4 => limits.items = usize::MAX,
            _ => limits.output_bytes = usize::MAX,
        }
        assert!(limits.validate().is_err());
    }
}

#[test]
fn proposals_deep_alias_chains_and_fanout_remain_linear_and_bounded() {
    for count in [8, 64, 512] {
        let mut doc = fixture();
        for i in 0..count {
            let target = if i == 0 {
                primitive("i64")
            } else {
                named(&doc, &format!("a{}", i - 1))
            };
            doc.type_paths.push(d::TypePath {
                identity: format!("a{i}"),
                path: vec![],
                alias: Some(target),
                alias_public: true,
            });
        }
        doc.items[0].signature.as_mut().unwrap().inputs =
            vec![named(&doc, &format!("a{}", count - 1))];
        let first = proposal(&doc);
        assert_eq!(first.items[0].status, Status::Supported);
        assert_eq!(first.counts.alias_resolutions, count);
        assert_eq!(first.counts.type_visits, 2 * count + 2);
        doc.type_paths.reverse();
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&proposal(&doc)).unwrap()
        );
    }
    let mut doc = fixture();
    for i in 0..24 {
        let target = if i == 0 {
            primitive("i64")
        } else {
            let child = named(&doc, &format!("a{}", i - 1));
            standard("Result", vec![child.clone(), child])
        };
        doc.type_paths.push(d::TypePath {
            identity: format!("a{i}"),
            path: vec![],
            alias: Some(target),
            alias_public: true,
        });
    }
    doc.items[0].signature.as_mut().unwrap().inputs = vec![named(&doc, "a23")];
    let p = proposal(&doc);
    assert_eq!(p.items[0].reason, Some(Reason::Limit));
    assert_eq!(p.counts.alias_resolutions, 24);
    assert!(p.counts.type_visits < 24 * 7);
    assert!(p.rust_source.is_empty());
}

#[test]
fn proposals_aliases_inside_byte_containers_and_borrows_resolve_without_widening() {
    let mut doc = fixture();
    for (name, ty) in [("byte", primitive("u8")), ("text", primitive("str"))] {
        doc.type_paths.push(d::TypePath {
            identity: name.into(),
            path: vec![],
            alias: Some(ty),
            alias_public: true,
        });
    }
    let byte = named(&doc, "byte");
    let text = named(&doc, "text");
    doc.items[0].signature.as_mut().unwrap().inputs = vec![
        standard("Vec", vec![byte.clone()]),
        reference(d::Type::Slice {
            element: Box::new(byte.clone()),
        }),
        reference(text.clone()),
    ];
    assert_eq!(proposal(&doc).items[0].status, Status::Supported);
    for ty in [byte, text, standard("Option", vec![primitive("u8")])] {
        doc.items[0].signature.as_mut().unwrap().inputs = vec![ty];
        assert_reason(&doc, Reason::Type);
    }
}

#[test]
fn proposals_duplicate_selections_do_not_clone_wrappers() {
    let selections = [
        select(),
        Selection {
            item: select().item,
            name: "second".into(),
        },
    ];
    let p = plan(
        &fixture(),
        &selections,
        "renamed",
        &HashSet::new(),
        Limits::default(),
    )
    .unwrap();
    assert!(p.items.iter().all(|i| i.reason == Some(Reason::Collision)));
    assert!(p.rust_source.is_empty());
}

#[test]
fn proposals_public_module_aliases_and_globs_supply_callable_paths() {
    for glob in [false, true] {
        let mut doc = fixture();
        let mut module = doc.items[1].clone();
        module.identity = "inner_module".into();
        module.path = vec!["fixture".into(), "hidden".into(), "inner".into()];
        doc.items[0].path = vec![
            "fixture".into(),
            "hidden".into(),
            "inner".into(),
            "double".into(),
        ];
        let mut export = module.clone();
        export.identity = "module_export".into();
        export.path = vec!["fixture".into(), "api".into()];
        export.kind = d::Kind::Reexport;
        doc.reexports.push(d::Reexport {
            unambiguous: true,
            from: export.identity.clone(),
            target: module.identity.clone(),
            visibility: d::Visibility::Public,
            glob,
        });
        if glob {
            module.visibility = d::Visibility::Private;
            export.path[1] = "*".into();
        }
        doc.items.push(module);
        doc.items.push(export);
        let selection = Selection {
            item: "fixture::hidden::inner::double".into(),
            name: "exposed".into(),
        };
        let p = plan(
            &doc,
            &[selection],
            "renamed",
            &HashSet::new(),
            Limits::default(),
        )
        .unwrap();
        assert_eq!(p.items[0].status, Status::Supported);
        assert!(p.rust_source.contains(if glob {
            "r#renamed::r#double"
        } else {
            "r#renamed::r#api::r#double"
        }));
        assert!(p.counts.access_visits <= doc.items.len() + doc.reexports.len());
    }
}

#[test]
fn proposals_stripped_private_glob_modules_require_edges_and_unambiguous_proof() {
    let mut doc = fixture();
    let function_id = doc.items[0].identity.clone();
    doc.items[0].path = vec!["fixture".into(), "hidden".into(), "double".into()];
    let mut module = doc.items[1].clone();
    module.identity = "private_module".into();
    module.path.clear();
    module.path_known = false;
    module.visibility = d::Visibility::Private;
    let mut export = doc.items[1].clone();
    export.identity = "glob".into();
    export.kind = d::Kind::Reexport;
    export.path.push("hidden".into());
    doc.module_children = vec![
        d::ModuleChildren {
            parent: doc.items[1].identity.clone(),
            children: vec![export.identity.clone()],
        },
        d::ModuleChildren {
            parent: module.identity.clone(),
            children: vec![function_id],
        },
    ];
    doc.reexports.push(d::Reexport {
        unambiguous: true,
        from: export.identity.clone(),
        target: module.identity.clone(),
        visibility: d::Visibility::Public,
        glob: true,
    });
    doc.items.push(module);
    doc.items.push(export);
    let selections = [Selection {
        item: "fixture::hidden::double".into(),
        name: "exposed".into(),
    }];
    let p = plan(
        &doc,
        &selections,
        "renamed",
        &HashSet::new(),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(p.items[0].status, Status::Supported);
    assert!(p.rust_source.contains("r#renamed::r#double"));
    doc.reexports[0].unambiguous = false;
    let p = plan(
        &doc,
        &selections,
        "renamed",
        &HashSet::new(),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(p.items[0].reason, Some(Reason::Visibility));
    assert!(p.rust_source.is_empty());
    doc.reexports[0].unambiguous = true;
    doc.module_children.clear();
    let p = plan(
        &doc,
        &selections,
        "renamed",
        &HashSet::new(),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(p.items[0].reason, Some(Reason::Visibility));
}

#[test]
fn proposals_review_public_routes_ignore_equivalent_edge_orderings() {
    for count in [1, 8, 64] {
        let mut doc = fixture();
        doc.items[0].path = vec!["fixture".into(), "hidden".into(), "double".into()];
        let mut children = Vec::new();
        for i in 0..count {
            let mut export = doc.items[0].clone();
            export.identity = format!("export-{i}");
            export.path = vec!["fixture".into(), format!("route_{i:02}")];
            export.kind = d::Kind::Reexport;
            export.signature = None;
            children.push(export.identity.clone());
            doc.reexports.push(d::Reexport {
                unambiguous: true,
                from: export.identity.clone(),
                target: doc.items[0].identity.clone(),
                visibility: d::Visibility::Public,
                glob: false,
            });
            doc.items.push(export);
        }
        doc.module_children.push(d::ModuleChildren {
            parent: doc.items[1].identity.clone(),
            children,
        });
        let selections = [Selection {
            item: "fixture::hidden::double".into(),
            name: "exposed".into(),
        }];
        let first = plan(
            &doc,
            &selections,
            "renamed",
            &HashSet::new(),
            Limits::default(),
        )
        .unwrap();
        assert_eq!(first.items[0].status, Status::Supported);
        assert!(first.rust_source.contains("r#renamed::r#route_00"));
        assert_eq!(first.counts.access_visits, 2 * count + 1);
        doc.module_children[0].children.reverse();
        doc.module_children.reverse();
        doc.items.reverse();
        doc.reexports.reverse();
        let second = plan(
            &doc,
            &selections,
            "renamed",
            &HashSet::new(),
            Limits::default(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(&second).unwrap()
        );
    }
}

#[test]
fn proposals_review_value_namespace_coexists_with_macro_and_type_names() {
    for reexport in [false, true] {
        let mut doc = fixture();
        let mut candidate = doc.items[0].clone();
        if reexport {
            doc.items[0].path = vec!["fixture".into(), "hidden".into(), "double".into()];
            candidate.identity = "value-export".into();
            candidate.kind = d::Kind::Reexport;
            candidate.signature = None;
            doc.reexports.push(d::Reexport {
                unambiguous: true,
                from: candidate.identity.clone(),
                target: doc.items[0].identity.clone(),
                visibility: d::Visibility::Public,
                glob: false,
            });
            doc.items.push(candidate.clone());
        }
        for (namespace, kind) in [
            (d::Namespace::Macro, d::Kind::Macro),
            (d::Namespace::Type, d::Kind::Struct),
        ] {
            let mut other = candidate.clone();
            other.namespace = namespace;
            other.kind = kind;
            other.identity = format!("other-{namespace:?}");
            other.signature = None;
            doc.items.push(other);
        }
        assert_eq!(proposal(&doc).items[0].status, Status::Supported);
        // A constructor in the value namespace is a real ambiguity.
        doc.items.last_mut().unwrap().namespace = d::Namespace::TypeAndValue;
        assert_eq!(proposal(&doc).items[0].status, Status::Ambiguous);
    }
}

#[test]
fn proposals_review_willow_keywords_and_generated_names_are_collisions() {
    for name in [
        "class",
        "interface",
        "i64",
        "u8",
        "true",
        "main",
        "proposed",
    ] {
        let p = plan(
            &fixture(),
            &[Selection {
                item: select().item,
                name: name.into(),
            }],
            "renamed",
            &HashSet::new(),
            Limits::default(),
        )
        .unwrap();
        assert_eq!(p.items[0].status, Status::Unsupported, "{name}");
        assert_eq!(p.items[0].reason, Some(Reason::Collision), "{name}");
        assert!(
            p.items[0].identity.is_none() && p.rust_source.is_empty() && p.willow_source.is_empty()
        );
    }
    for name in ["main_value", "class_value", "scalar_alias"] {
        let p = plan(
            &fixture(),
            &[Selection {
                item: select().item,
                name: name.into(),
            }],
            "renamed",
            &HashSet::new(),
            Limits::default(),
        )
        .unwrap();
        assert_eq!(p.items[0].status, Status::Supported, "{name}");
    }
}
