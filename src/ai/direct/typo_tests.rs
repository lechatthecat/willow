use super::{selector_suggestion_score, selector_typo_distance};

#[test]
fn exact_and_ambiguous_selectors_skip_fuzzy_work_on_increasing_symbols() {
    use super::*;
    for size in [16, 64, 256] {
        let mut snapshot = Snapshot {
            edit_context: None,
            version: 1,
            compiler: storage::compiler_stamp(),
            compatibility: String::new(),
            workspace: std::env::temp_dir().to_string_lossy().into_owned(),
            revision: String::new(),
            sources: BTreeMap::new(),
            semantic: Default::default(),
            functions: vec![],
        };
        for index in 0..size + 2 {
            snapshot.semantic.symbols.push(symbols::Symbol {
                identity: None,
                id: format!("constant-{index}"),
                name: if index < size {
                    format!("value{index}")
                } else {
                    "shared".into()
                },
                source_name: None,
                origin: Default::default(),
                kind: SymbolKind::Const,
                location: None,
                ty: None,
                details: Default::default(),
            });
        }
        snapshot.revision = snapshot.digest().unwrap();
        let mut session = DirectSession::new(snapshot).unwrap();
        for selector in ["value0", "shared"] {
            SEGMENTS.set(0);
            CELLS.set(0);
            let result = session
                .resolve_typed(selector, &SelectorFilter::default())
                .unwrap();
            match result {
                Resolution::Ok { symbol } => assert_eq!(symbol.name, "value0"),
                Resolution::Ambiguous { candidates } => {
                    assert_eq!(selector, "shared");
                    assert_eq!(candidates.len(), 2);
                }
                Resolution::Unknown { .. } => panic!("exact selector missing"),
            }
            assert_eq!(SEGMENTS.get(), 0, "size={size} selector={selector}");
            assert_eq!(CELLS.get(), 0);
        }
        SEGMENTS.set(0);
        let missing = session
            .resolve_typed("vaule0", &SelectorFilter::default())
            .unwrap();
        let Resolution::Unknown { suggestions, .. } = missing else {
            panic!("typo resolved");
        };
        assert!(suggestions.iter().any(|name| name == "value0"));
        assert!(SEGMENTS.get() > 0);
    }
}

#[test]
fn local_suggestion_normalization_streams_once_with_bounded_candidates() {
    for n in [16, 32, 64, 128] {
        for anchored in [false, true] {
            let visits = std::cell::Cell::new(0);
            let spelling = |name: &str| {
                if anchored {
                    name.to_owned()
                } else {
                    super::without_local_offset(name).to_owned()
                }
            };
            let mut suggestions = ["m::f::unique@0", "m::f::shadow@1", "m::f::other@2"]
                .map(spelling)
                .to_vec();
            let counts = super::normalize_local_suggestions(
                &mut suggestions,
                (0..n).map(|i| {
                    visits.set(visits.get() + 1);
                    spelling(&match i {
                        0 => "m::f::unique@0".into(),
                        1 => "m::f::other@2".into(),
                        _ => format!("m::f::shadow@{i}"),
                    })
                }),
            );
            assert_eq!(visits.get(), n);
            assert_eq!(counts, [1, n - 2, 1, 0, 0]);
            assert_eq!(
                suggestions,
                [
                    "m::f::unique",
                    if anchored {
                        "m::f::shadow@1"
                    } else {
                        "m::f::shadow"
                    },
                    "m::f::other"
                ]
            );
            println!(
                "locals={n} anchored={anchored} visits={} comparison_bound={}",
                visits.get(),
                3 * n
            );
        }
    }
}

thread_local! { pub(super) static SEGMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
thread_local! { pub(super) static CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
thread_local! { pub(super) static OWNER_SEGMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
fn score(name: &str, selector: &str) -> Option<usize> {
    selector_suggestion_score(
        name,
        &selector
            .split("::")
            .map(|s| (s, s.chars().collect()))
            .collect::<Vec<_>>(),
    )
}
#[test]
fn renamed_owner_local_matching_preserves_leaf_and_ancestor_scope() {
    for (name, selector, expected) in [
        ("m::Activity::choose::a", "m::Activity::pick::a", true),
        ("m::Activity::choose::a", "Activity::pick::a", true),
        ("m::evaluate::a", "m::search::a", true),
        ("pkg::m::evaluate::a", "pkg::m::search::a", true),
        ("pkg::m::evaluate::a", "m::search::a", true),
        ("日本::計算::値", "日本::探す::値", true),
        ("m::Activity::choose::a", "other::Activity::pick::a", false),
        ("m::Activity::choose::a", "m::Other::pick::a", false),
        ("m::Activity::choose::b", "m::Activity::pick::a", false),
        ("m::Activity::choose::a", "m::pick::a", false),
        ("m::evaluate::a", "pkg::m::search::a", false),
        ("m::evaluate::a", "search::a", false),
        ("m::evaluate::a", "a", false),
        ("m::evaluate::a", "m::::a", false),
        ("m::evaluate::a", "::search::a", false),
    ] {
        let segments = selector
            .split("::")
            .map(|s| (s, vec![]))
            .collect::<Vec<_>>();
        assert_eq!(
            super::renamed_owner_local_matches(name, &segments),
            expected,
            "{name}/{selector}"
        );
    }
}

#[test]
fn renamed_owner_local_work_scales_with_candidates_and_depth() {
    for depth in [1, 4, 16, 64] {
        let prefix = vec!["scope"; depth].join("::");
        let selector = format!("{prefix}::pick::a");
        let name = format!("{prefix}::choose::a");
        let segments = selector
            .split("::")
            .map(|s| (s, vec![]))
            .collect::<Vec<_>>();
        for candidates in [1, 8, 64, 256] {
            OWNER_SEGMENTS.set(0);
            for _ in 0..candidates {
                assert!(super::renamed_owner_local_matches(&name, &segments));
            }
            let visits = OWNER_SEGMENTS.get();
            assert_eq!(visits, candidates * (depth + 2));
            println!(
                "owner-fallback candidates={candidates} depth={depth} segment_visits={visits}"
            );
        }
    }
}

#[test]
fn wrong_module_suggestions_preserve_the_entire_declaration_path() {
    for (name, module, selector, expected) in [
        ("ow::Base::count", "ow", "main::Base::count", true),
        ("ow::Base::count", "ow", "other::nested::Base::count", true),
        ("pkg::ow::Base::count", "pkg::ow", "main::Base::count", true),
        ("ow::count", "ow", "main::count", true),
        ("ow::Base::count", "ow", "main::Other::count", false),
        ("ow::Base::count", "ow", "main::Base::coun", false),
        ("ow::Base::count", "ow", "Base::count", false),
        ("ow::Base::count", "ow", "::Base::count", false),
        ("ow::Base::count", "ow", "ow::Base::count", false),
    ] {
        assert_eq!(
            super::wrong_module_suggestion(name, module, selector),
            expected
        );
    }
}

#[test]
fn segment_scores_cover_edits_suffixes_and_ranking() {
    for (name, selector, expected) in [
        ("eval::Recursive::cell", "eval::Recursive::cell", Some(0)),
        ("eval::Recursive::cell", "Recursive::cell", Some(0)),
        ("eval::Recursive::cell", "cell", Some(0)),
        ("eval::Recursive::cell", "evl::Recursive::cell", Some(3)),
        ("eval::Recursive::cell", "eval::Recursiv::cell", Some(1)),
        ("eval::Recursive::cell", "eval::Recursive::cel", Some(1)),
        ("eval::Recursive::cell", "eval::Recursive::celll", Some(2)),
        ("eval::Recursive::cell", "eval::Recursive::clle", Some(4)),
        ("eval::Recursive::cell", "evl::Recursiv::cell", Some(4)),
        ("eval::Recursive::cell", "different::Recursive::cell", None),
        ("Recursive::cell", "eval::Recursive::cel", None),
        ("eval::Recursive::cell", "eval::cell", None),
        ("eval::Recursive::cell", "eval::Recursive::unrelated", None),
        ("a::B::c", "a::C::c", Some(3)),
        ("sim::run", "sim::rnu", Some(3)),
        ("sim::run", "sim::urn", Some(3)),
        ("sim::run", "smi::run", Some(3)),
        ("sim::run", "sim::nur", None),
        ("eval::Recursive::cell", "eval::Recursive::clel", Some(3)),
        ("eval::Recursive::cell", "eval::Rceursive::cell", Some(3)),
        ("eval::Recursive::cell", "eval::Rceursive::clel", Some(6)),
        ("日本語::計算式", "日本::計算式", Some(1)),
        ("日本語::計算式", "日本語::計算値", Some(3)),
    ] {
        assert_eq!(score(name, selector), expected, "{name}/{selector}");
    }
    assert!(
        score("eval::Recursive::cell", "eval::Recursiv::cell")
            < score("eval::Recursive::cells", "eval::Recursiv::cell")
    );
}
#[test]
fn segment_work_scales_with_candidates_and_depth_without_suffix_rescans() {
    for depth in [1, 4, 16, 64] {
        let selector = vec!["Recursive"; depth].join("::");
        let name = format!("{}x", selector);
        let parts: Vec<_> = selector
            .split("::")
            .map(|s| (s, s.chars().collect()))
            .collect();
        for candidates in [1, 8, 64] {
            SEGMENTS.with(|count| count.set(0));
            for _ in 0..candidates {
                assert_eq!(selector_suggestion_score(&name, &parts), Some(1));
            }
            let visits = SEGMENTS.with(|count| count.get());
            assert_eq!(visits, candidates * depth);
            println!("candidates={candidates} depth={depth} segment_visits={visits}");
        }
    }
}
#[test]
fn band_work_scales_linearly_with_identifier_length() {
    for n in [16, 64, 256, 1024] {
        let a = "a".repeat(n);
        let mut b: Vec<_> = a.chars().collect();
        b[n - 1] = 'b';
        CELLS.with(|count| count.set(0));
        assert_eq!(selector_typo_distance(&a, &b), Some(1));
        let cells = CELLS.with(|count| count.get());
        assert_eq!(cells, 5 * n - 4);
        println!("identifier_scalars={n} distance_cells={cells}");
    }
}
#[test]
fn bounded_distance_matches_full_distance() {
    // Full-matrix optimal string alignment distance.
    fn full(a: &str, b: &str) -> usize {
        let (a, b): (Vec<_>, Vec<_>) = (a.chars().collect(), b.chars().collect());
        let mut d = vec![vec![0; b.len() + 1]; a.len() + 1];
        for i in 0..=a.len() {
            for j in 0..=b.len() {
                d[i][j] = if i == 0 || j == 0 {
                    i + j
                } else {
                    let mut v = (d[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]))
                        .min(d[i - 1][j] + 1)
                        .min(d[i][j - 1] + 1);
                    if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                        v = v.min(d[i - 2][j - 2] + 1);
                    }
                    v
                };
            }
        }
        d[a.len()][b.len()]
    }
    let words = [
        "",
        "a",
        "abc",
        "acb",
        "bac",
        "run",
        "rnu",
        "urn",
        "ca",
        "abcd",
        "badc",
        "slot",
        "slto",
        "transfer",
        "tranfer",
        "running",
        "runing",
        "関数名",
        "関数",
        "abcdefghijk",
        "xabcdefghijkz",
    ];
    for a in words {
        for b in words {
            let d = full(a, b);
            let limit = if a.chars().count().min(b.chars().count()) < 4 {
                1
            } else {
                2
            };
            assert_eq!(
                selector_typo_distance(a, &b.chars().collect::<Vec<_>>()),
                (d <= limit).then_some(d),
                "{a}/{b}"
            );
        }
    }
}
