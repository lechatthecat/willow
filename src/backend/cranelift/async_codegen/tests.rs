use super::*;

#[test]
fn cooperative_root_snapshot_work_scales_with_roots_and_suspensions() {
    use cranelift_codegen::ir::StackSlot;
    for root_count in [0, 1, 8, 64, 256, 1024] {
        for suspensions in [1, 16, 128, 1024] {
            let mut tracker = CoopShadowRoots::default();
            for index in 0..root_count {
                tracker.push_binding(StackSlot::from_u32(index));
            }
            let saved = tracker.active.clone();
            let mut snapshots = Vec::new();
            for _ in 0..suspensions {
                let snapshot = tracker.active.clone();
                if root_count > 64 {
                    assert!(
                        snapshot.ptr_eq(&saved),
                        "large snapshots must share storage"
                    );
                }
                snapshots.push(snapshot);
                // Shared panic cleanup truncates to a lexical prefix, then
                // emission restores the outer root state for another path.
                tracker.active.truncate(root_count as usize / 2);
                snapshots.push(tracker.active.clone());
                tracker.active = saved.clone();
            }
            COOP_ROOT_GROUP_IDENTITIES.with(|count| count.set(0));
            let groups = coop_root_groups(&snapshots);
            assert_eq!(
                COOP_ROOT_GROUP_IDENTITIES.with(std::cell::Cell::get),
                2 * suspensions
            );
            assert_eq!(groups.len(), if root_count == 0 { 1 } else { 2 });
            assert_eq!(groups[0].0.len(), root_count as usize);
            assert_eq!(
                groups.iter().map(|(_, states)| states.len()).sum::<usize>(),
                2 * suspensions
            );
            let restored_slots: usize = groups.iter().map(|(roots, _)| roots.len()).sum();
            assert_eq!(
                restored_slots,
                root_count as usize + root_count as usize / 2
            );
            for (roots, states) in &groups {
                let expected: Vec<_> = (0..roots.len() as u32).map(StackSlot::from_u32).collect();
                assert_eq!(roots.iter().copied().collect::<Vec<_>>(), expected);
                for &state in states {
                    assert_eq!(snapshots[state], **roots);
                }
            }
            eprintln!(
                "cooperative-root-snapshots roots={root_count} suspensions={suspensions} identities={} restore_slots={restored_slots}",
                2 * suspensions
            );
        }
    }
}

#[test]
fn cooperative_root_snapshot_identity_survives_cleanup_push_and_restore() {
    use cranelift_codegen::ir::StackSlot;
    let mut tracker = CoopShadowRoots::default();
    for index in 0..4 {
        tracker.push_binding(StackSlot::from_u32(index));
    }
    let outer = tracker.active.clone();
    tracker.active.truncate(2);
    let prefix = tracker.active.clone();
    tracker.push_binding(StackSlot::from_u32(4));
    let cleanup = tracker.active.clone();
    tracker.active = outer.clone();
    let snapshots = [
        outer.clone(),
        prefix.clone(),
        cleanup,
        tracker.active.clone(),
    ];
    let groups = coop_root_groups(&snapshots);
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].1, [0, 3]);
    assert_eq!(groups[1].1, [1]);
    assert_eq!(groups[2].1, [2]);
    assert_eq!(
        groups[2]
            .0
            .iter()
            .map(|slot| slot.as_u32())
            .collect::<Vec<_>>(),
        [0, 1, 4]
    );
    tracker.active.truncate(2);
    assert_eq!(tracker.active, prefix);
    assert_eq!(
        outer.iter().map(|slot| slot.as_u32()).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
}

#[test]
#[should_panic(expected = "binding root slots must be allocated and tracked once")]
fn cooperative_root_snapshot_rejects_reused_binding_identity() {
    use cranelift_codegen::ir::StackSlot;
    let mut tracker = CoopShadowRoots::default();
    tracker.push_binding(StackSlot::from_u32(0));
    tracker.active.clear();
    tracker.push_binding(StackSlot::from_u32(0));
}

#[cfg(test)]
mod async_mutex_abi_tests {
    use super::*;

    /// Perspective 1: the values codegen compares against are the WIRE values
    /// the runtime returns. Asserting the literals rather than re-deriving them
    /// from `LockAcquireStatus` is the whole point: the constants are defined
    /// as those enum casts, so comparing them to the same casts would hold for
    /// any renumbering. Change a discriminant and this fails here and in
    /// `willow_abi`'s own test, which is what forces the runtime to be updated
    /// with it.
    #[test]
    fn status_constants_are_the_documented_wire_values() {
        assert_eq!(MUTEX_STATUS_ACQUIRED, 1);
        assert_eq!(MUTEX_STATUS_PENDING, 0);
        assert_eq!(MUTEX_STATUS_RECURSIVE, -1);
        assert_eq!(MUTEX_STATUS_LOST, -2);
        assert_eq!(MUTEX_STATUS_CANCELLED, -3);
    }

    /// Perspective 2: the five statuses must stay mutually distinct, or the
    /// `brif` chain in the acquisition lowering folds two outcomes into one.
    #[test]
    fn status_constants_are_distinct() {
        let all = [
            MUTEX_STATUS_ACQUIRED,
            MUTEX_STATUS_PENDING,
            MUTEX_STATUS_RECURSIVE,
            MUTEX_STATUS_LOST,
            MUTEX_STATUS_CANCELLED,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b, "async-mutex statuses must be distinct: {all:?}");
            }
        }
    }

    /// Perspective 3: `park_b` returns the scheduler's Pending code, whose wire
    /// value is 0. Pinned as a literal for the reason perspective 1 gives.
    #[test]
    fn poll_pending_is_the_documented_wire_value() {
        assert_eq!(RUNTIME_POLL_PENDING, 0);
    }

    /// Perspective 4: PENDING is shared by both protocols — the acquisition
    /// status and the poll status. The lowering reuses one comparison for both,
    /// so if they ever diverge that shortcut becomes a bug.
    #[test]
    fn pending_status_and_poll_pending_agree() {
        assert_eq!(MUTEX_STATUS_PENDING, RUNTIME_POLL_PENDING);
    }

    /// Perspective 5: the fail-closed phase tags a bad status is reported with.
    /// Pinned as literals for the reason perspective 1 gives — the runtime
    /// prints these, so renumbering them silently changes a diagnostic.
    #[test]
    fn invalid_status_phase_constants_are_the_documented_wire_values() {
        assert_eq!(MUTEX_STATUS_PHASE_ACQUIRE, 0);
        assert_eq!(MUTEX_STATUS_PHASE_POLL, 1);
    }

    /// Perspective 6: acquire and poll diagnostics must remain distinguishable.
    #[test]
    fn invalid_status_phase_constants_are_distinct() {
        assert_ne!(MUTEX_STATUS_PHASE_ACQUIRE, MUTEX_STATUS_PHASE_POLL);
    }
}

#[cfg(test)]
mod task_boundary_callback_tests {
    use super::*;

    fn print_frame_layout(
        source: &str,
    ) -> (LirFunction, AsyncFrameLayout, HashMap<LirLocalId, i32>) {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = crate::semantic::TypeChecker::new();
        crate::register_prelude(&mut checker).unwrap();
        checker.check_program(&program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let tables = crate::ir::lower::SemanticFacts::from_checker(&checker);
        let (hir, errors) = crate::ir::lower::lower_program_with(&program, &tables);
        assert!(errors.is_empty(), "{errors:?}");
        let mut lir = crate::ir::lowered::lower_program(&hir).functions.remove(0);
        let mut backend = Codegen::for_tests(&crate::CompilerOptions::debug()).unwrap();
        let codegen = backend.declaration_context();
        codegen.prepare_suspension_lir(&mut lir);
        let mut reserved = vec![
            AsyncFrameSlot::scalar_padding(),
            AsyncFrameSlot::scalar_padding(),
        ];
        reserved.extend(
            lir.locals
                .iter()
                .filter(|local| local.parameter)
                .map(|local| AsyncFrameSlot {
                    storage_kind: local.storage_kind,
                    source_span: local.source_span,
                    name: local.name.clone(),
                    ty: local.ty.clone(),
                }),
        );
        let LirAsyncLayoutPlan {
            layout, offsets, ..
        } = codegen.lir_async_layout(&lir, reserved, 2).unwrap();
        (lir, layout, offsets)
    }

    #[test]
    fn async_scalar_reference_frame_scaling() {
        for mode in ["&", "&mut"] {
            for count in [1, 8, 64, 128] {
                let params = (0..count)
                    .map(|i| format!("p{i}: {mode} i64"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let source = format!("fn read({params}) -> i64 {{ sleep(1); return p0; }}");
                let (lir, layout, offsets) = print_frame_layout(&source);
                let parameters: Vec<_> =
                    lir.locals.iter().filter(|local| local.parameter).collect();
                assert_eq!(parameters.len(), count);
                for (i, local) in parameters.iter().enumerate() {
                    assert_eq!(
                        local.storage_kind,
                        crate::ir::lowered::LirStorageKind::ReferenceCell
                    );
                    assert_eq!(offsets[&local.id], async_frame_slot_offset(2 + 2 * i, 8));
                    assert!(layout.slot_is_gc_ref(2 + 2 * i));
                    assert!(!layout.slot_is_gc_ref(2 + 2 * i + 1));
                }
                assert_eq!(
                    layout
                        .slots
                        .iter()
                        .filter(|slot| slot.storage_kind
                            == crate::ir::lowered::LirStorageKind::ReferenceCell)
                        .count(),
                    count
                );
                println!(
                    "mode={mode} references={count} parameter_words={} traced_owners={count}",
                    2 * count
                );
                let encoded = serde_json::to_vec(&lir).unwrap();
                assert_eq!(
                    serde_json::from_slice::<LirFunction>(&encoded).unwrap(),
                    lir
                );
            }
        }
    }

    #[test]
    fn async_gc_reference_frame_scaling() {
        for ty in ["String", "Array<String>", "Box"] {
            let import = if ty.starts_with("Array") {
                "import std::collections::Array;"
            } else {
                ""
            };
            for mode in ["&", "&mut"] {
                for count in [1, 8, 64, 128] {
                    let params = (0..count)
                        .map(|i| format!("p{i}: {mode} {ty}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let source = format!(
                        "{import} class Box {{ pub value: String; }} fn read({params}) {{ sleep(1); }}"
                    );
                    let (lir, layout, offsets) = print_frame_layout(&source);
                    let parameters: Vec<_> =
                        lir.locals.iter().filter(|local| local.parameter).collect();
                    assert_eq!(parameters.len(), count);
                    for (i, local) in parameters.iter().enumerate() {
                        assert_eq!(
                            local.storage_kind,
                            crate::ir::lowered::LirStorageKind::ReferenceCell
                        );
                        assert_eq!(offsets[&local.id], async_frame_slot_offset(2 + 2 * i, 8));
                        assert!(layout.slot_is_gc_ref(2 + 2 * i));
                        assert!(!layout.slot_is_gc_ref(2 + 2 * i + 1));
                    }
                    assert_eq!(
                        layout
                            .slots
                            .iter()
                            .filter(|slot| slot.storage_kind
                                == crate::ir::lowered::LirStorageKind::ReferenceCell)
                            .count(),
                        count
                    );
                    println!(
                        "type={ty} mode={mode} references={count} parameter_words={} traced_owners={count}",
                        2 * count
                    );
                    let encoded = serde_json::to_vec(&lir).unwrap();
                    assert_eq!(
                        serde_json::from_slice::<LirFunction>(&encoded).unwrap(),
                        lir
                    );
                }
            }
        }
    }

    #[test]
    fn scalar_pair_send_scratch_grows_once_per_send_site() {
        for count in [1, 16, 128] {
            let mut source = String::from("fn main() { let ch = Channel<Option<i64>>::new();");
            for _ in 0..count {
                source.push_str(" ch.send(Option::Some(7));");
            }
            source.push('}');
            let (lir, _, _) = print_frame_layout(&source);
            let mut backend = Codegen::for_tests(&crate::CompilerOptions::debug()).unwrap();
            let codegen = backend.declaration_context();
            let LirAsyncLayoutPlan {
                layout,
                send_offsets: scratch,
                ..
            } = codegen
                .lir_async_layout(
                    &lir,
                    vec![
                        AsyncFrameSlot::scalar_padding(),
                        AsyncFrameSlot::scalar_padding(),
                    ],
                    2,
                )
                .unwrap();
            assert_eq!(scratch.len(), count);
            assert_eq!(
                scratch
                    .values()
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                count
            );
            for offset in scratch.values() {
                let word = (*offset as usize / 8) - ASYNC_FRAME_HEADER_WORDS;
                assert!(layout.slot_is_gc_ref(word));
            }
        }
    }

    #[test]
    fn scalar_pair_frame_words_preserve_task_id_and_reference_masks() {
        let (lir, _, _) = print_frame_layout("fn main() {}");
        let mut backend = Codegen::for_tests(&crate::CompilerOptions::debug()).unwrap();
        let codegen = backend.declaration_context();
        let slot = |name: &str, ty: Type| AsyncFrameSlot {
            storage_kind: crate::ir::lowered::LirStorageKind::Value,
            source_span: None,
            name: name.to_string(),
            ty,
        };
        let pair = Type::Generic("Option".into(), vec![Type::I64]);
        for count in [1, 16, 128] {
            let mut reserved = vec![slot("__result", pair.clone()), slot("__task_id", Type::I64)];
            for _ in 0..count {
                reserved.push(slot("pair", pair.clone()));
                reserved.push(slot("reference", Type::String));
            }
            let LirAsyncLayoutPlan { layout, .. } =
                codegen.lir_async_layout(&lir, reserved, 2).unwrap();
            assert_eq!(layout.slot_count(), 3 + count * 3);
            assert_eq!(layout.slots[1].name, "__task_id");
            for word in 0..layout.slot_count() {
                assert_eq!(
                    layout.slot_is_gc_ref(word),
                    word >= 5 && (word - 5) % 3 == 0
                );
            }
        }
    }
}
