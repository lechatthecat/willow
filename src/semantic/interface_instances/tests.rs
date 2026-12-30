use super::*;
use crate::semantic::ids::SymbolInterner;

#[test]
fn interface_selection_index_matches_linear_queries_with_output_bounded_work() {
    let interner = SymbolInterner::new();
    let _scope = interner.enter();
    for count in [1, 8, 32] {
        for key_count in [1, 8, 32] {
            for mode in ["known", "wildcard", "mixed", "empty"] {
                for overlapping in [false, true] {
                    let selections: HashMap<_, _> = (0..count)
                        .map(|i| {
                            let target = FunctionId::method(TypeId::local(format!("C{i}")), "work");
                            let keys = (0..key_count)
                                .filter(|&key| overlapping || key == i % key_count)
                                .map(|key| format!("I<{key}>"))
                                .filter(|_| mode != "empty")
                                .collect();
                            (
                                target,
                                Selection {
                                    keys,
                                    complete: mode != "wildcard"
                                        && !(mode == "mixed" && i % 2 == 0),
                                },
                            )
                        })
                        .collect();
                    let targets = selections.keys().copied().collect();
                    let mut classifications = 0;
                    KEY_SELECTION_WORK.set(0);
                    let index = ImplementationIndex::new(&targets, |target| {
                        classifications += 1;
                        selections[&target].clone()
                    });
                    assert_eq!(classifications, count);
                    let memberships: usize = selections
                        .values()
                        .filter(|s| s.complete)
                        .map(|s| s.keys.len())
                        .sum();
                    let retained = index.all.len()
                        + index.wildcard.len()
                        + index.keyed.values().map(Vec::len).sum::<usize>();
                    assert!(retained <= 2 * count + memberships);
                    assert_eq!(KEY_SELECTION_WORK.get(), count + memberships);
                    let mut emitted = 0;
                    for _ in 0..3 {
                        for key in 0..=key_count {
                            let key = format!("I<{key}>");
                            let mut reference: Vec<_> = targets
                                .iter()
                                .copied()
                                .filter(|target| {
                                    let selection = &selections[target];
                                    !selection.complete || selection.keys.contains(&key)
                                })
                                .collect();
                            if reference.is_empty() {
                                reference.extend(&targets);
                            }
                            let actual = index.select(&key);
                            assert_eq!(
                                actual, reference,
                                "count={count} keys={key_count} mode={mode} overlapping={overlapping} key={key}"
                            );
                            emitted += actual.len();
                        }
                    }
                    assert_eq!(KEY_SELECTION_WORK.get(), count + memberships + emitted);
                    assert_eq!(classifications, count);
                }
            }
        }
    }
}

#[test]
fn mixed_membership_producers_preserve_wildcards_in_every_order() {
    for reverse in [false, true] {
        for incomplete in [false, true] {
            let mut selections = [
                Selection {
                    keys: ["i64".into()].into(),
                    complete: true,
                },
                Selection {
                    keys: ["bool".into()].into(),
                    complete: !incomplete,
                },
            ];
            if reverse {
                selections.reverse();
            }
            let mut members = HashMap::new();
            for selection in &selections {
                selection.record(&mut members, 1);
            }
            assert_eq!(
                members[&1],
                if incomplete {
                    None
                } else {
                    Some(["i64".into(), "bool".into()].into())
                }
            );
        }
    }
}
