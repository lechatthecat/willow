use super::*;

#[path = "examples/check.rs"]
mod check;

// ── Example files ───────────────────────────────────────────────────────────

#[allow(
    clippy::too_many_lines,
    reason = "this function is a static path/expected-output catalog; keeping pairs in one table makes example coverage reviewable without splitting data into helper functions"
)]
fn runnable_example_cases() -> &'static [(&'static str, &'static str)] {
    &[
        ("example/interface_synchronization.wi", "43\n43\n43\n"),
        ("example/callback_relative_effects.wi", "42\n7\n"),
        ("example/argument_selected_lock_order.wi", "7\n7\n"),
        ("example/interface_result_forwarding.wi", "3\n3\ncounter\n"),
        ("example/loop_local_task_loans.wi", ""),
        ("example/mutable_receiver_identity.wi", "7\n7\n"),
        (
            "example/projected_scalar_loans.wi",
            "projected scalar loans passed\n",
        ),
        ("example/typed_callback_storage.wi", "7\ntrue\n"),
        (
            "example/channel_constructor_context.wi",
            "constructor context ok\n",
        ),
        ("example/debug_register_pressure.wi", "56\n"),
        (
            "example/debug_function_addresses.wi",
            "debug addresses\n13\n1\n2\n7\n-7\n",
        ),
        ("example/fault_only_no_alloc.wi", "3\n9\n0.0\n"),
        ("example/for_patterns.wi", "Ada\n9\n5\n9\nagain\nagain\n"),
        ("example/io_category_contracts.wi", "true\n"),
        ("example/local_identity.wi", "inner\nouter\nouter\nouter\n"),
        ("example/member_suggestions.wi", "true\n7\n"),
        (
            "example/pow_integral_accuracy.wi",
            "2.6881038582144647e43\n2.6881038582144647e43\n3.7200943592418933e-44\n5e-324\n",
        ),
        ("example/self_type.wi", "42\n"),
        ("example/sending_array_with_len.wi", "4\n"),
        ("example/shared_task_stats.wi", "2\n"),
        ("example/store_returned_function.wi", "7\n"),
        ("example/unconditional_loop.wi", "9\n"),
        (
            "example/verified_heap_entry_state.wi",
            "entry-state contract passed\n",
        ),
        ("example/verified_result_comparison.wi", "10\n"),
        ("example/verify_edit_body.wi", "295\n"),
        ("example/verify_edit_demos/score/main.wi", "295\n"),
        ("example/verify_edit_demos/chess/main.wi", "100\n"),
        ("example/shared_default_bodies.wi", "42\n42\n42\n42\n"),
        (
            "example/verify_edit_io.wi",
            "verify-edit checks save without executing its file write\n",
        ),
        (
            "example/array_argument_access.wi",
            "1\n1\n9\n2\n100\n9\n77\n9\n",
        ),
        ("example/effect_contract_edit.wi", "1\n"),
        (
            "example/everyday_collections.wi",
            "6\n0\n2.5\nfalse\ntrue\ntrue\n",
        ),
        ("example/readonly_parameters.wi", "2\n1\n9\n"),
        ("example/storing_objects.wi", "1\n"),
        ("example/lock_nonwaiting_argument.wi", "7\n"),
        ("example/parallel_log_aggregation.wi", "2\n2\n2\n"),
        ("example/parallel_frozen_counts.wi", "2\n2\n1304\n"),
        (
            "example/console_collections.wi",
            "[\"hello\", \"a\\n\\\"b\"]\n{\"/\": 33390}\nSome([\"hello\", \"a\\n\\\"b\"])\nSome(7)\nSome(Some(7))\n[[\"x\"], [\"y\"]]\n",
        ),
        (
            "example/fresh_container_readers.wi",
            "{\"/\": 1, \"/a\": 1}\n",
        ),
        ("example/array_aggregate_readers.wi", "3\n"),
        ("example/array_element_read_methods.wi", "12\n"),
        ("example/array_interface_readers.wi", "3\n"),
        (
            "example/bounded_function_value_loop.wi",
            "10000\n1000000\n0\n",
        ),
        ("example/semantic_queries.wi", "42\n"),
        ("example/spawn_distribution.wi", "36\n"),
        ("example/array_bulk_init.wi", "bulk initialization ok\n"),
        ("example/mixed_function_value_loop.wi", "10000\n10000\n0\n"),
        ("example/indexed_method_contracts.wi", "42\ntrue\n"),
        ("example/shared_effect_summaries.wi", "42\n42\n"),
        ("example/allocation_scalar_paths.wi", "8128\n128\n8128\n"),
        (
            "example/compiled_scalar_paths.wi",
            "20\n2.5\n3.5\n4.5\n4.5\n20\n",
        ),
        ("example/parallel_human_output.wi", "235\n3\n"),
        ("example/select_ownership.wi", "400\n1000\n"),
        ("example/proof_recovery.wi", "42\n"),
        ("example/async_fault_location.wi", "located=true\n"),
        ("example/channel_handoff.wi", "10000\n42\n"),
        (
            "example/channel_ownership_cycle.wi",
            "ping\nping\nping\nping\nping\nping\nping\nping\ntrue\nabsent\n",
        ),
        ("example/compiler_identity_tables.wi", "42\n7\n"),
        ("example/constant_tables.wi", "knight\n8\n8\n8\n2\n"),
        ("example/incremental_build.wi", "84\n"),
        (
            "example/standalone_blocks.wi",
            "inner=42\nleaving inner\nouter=40\n42\n",
        ),
        ("example/verify_edit_callers.wi", "4\n3\n3\n5\n"),
        ("example/verify_edit_locations.wi", "first\nsecond\n"),
        ("example/completed_task_results.wi", "125250\n2\n1\n"),
        ("example/debug_session.wi", "6\n"),
        (
            "example/debug_storage.wi",
            "hello world!\n11\n7\nhello world!\n5\n",
        ),
        ("example/diagnostic_rules.wi", "42\n"),
        ("example/explicit_reference_calls.wi", "42\n42\n43\n"),
        (
            "example/joined_panic.wi",
            "integer overflow: `+`\nrecovered at join\n",
        ),
        ("example/local_tasks.wi", "41\n42\n42\n"),
        ("example/parallel_benefit.wi", "500000332040\n"),
        ("example/parallel_builtin_methods.wi", "48\nWILLOW\n"),
        ("example/parallel_loop_effects.wi", "2\n2\n"),
        ("example/parallel_method_benefit.wi", "16\n"),
        ("example/parallel_queries.wi", "42\ndone\n"),
        (
            "example/parallel_readonly_arrays.wi",
            "10\n4\n2\n10\n4\n2\n",
        ),
        ("example/read_only_array_copy.wi", "9\n1\n0\ntrue\n128\n"),
        ("example/std_function_values.wi", "true\nA\nB\nfalse\n"),
        ("example/task_frame_lifetime.wi", "84\ntrue\n"),
        (
            "example/explicit_receivers.wi",
            "22\n44\nexplicit\n22\n7\n22\n",
        ),
        (
            "example/empty_array_inference.wi",
            "7\n0\n9\n42\n0\nhello\n",
        ),
        (
            "example/expense_report.wi",
            "Expense report\ncount=3\ntotal=400\n",
        ),
        ("example/incremental_syntax.wi", "7\n"),
        ("example/interface_leaf_calls.wi", "42\n43\n42\n"),
        (
            "example/leaf_closure_callbacks.wi",
            "41\n42\n[40, 40, 42]\n",
        ),
        (
            "example/output_identity.wi",
            "text:hello\n4243\n2.53.5\ntruefalse\n\n日本語!\n1844674407370955161518446744073709551615\nλ!\n255255\n9\nargument:78\ndone\n",
        ),
        (
            "example/parallel_private_regions.wi",
            "1\n1\n7\n7\n7\n7\n7\n1\n7\n7\n7\n7\n7\nok\nok\n7\n7\n",
        ),
        ("example/parallel_proof_scopes.wi", "1\n2\n"),
        ("example/parallel_stdlib_origins.wi", "a|b\ndone\n"),
        ("example/recursive_return.wi", "6765\nbottom\ndone\n"),
        ("example/source_encoding.wi", "UTF-8: café 日本 🙂\n"),
        ("example/task_group_transfers.wi", "922\n1078\n2000\n"),
        ("example/typed_symbol_markers.wi", "42\n44\n"),
        ("example/unconditional_recursion.wi", "0\n"),
        ("example/unicode_literals.wi", "変数 😀 é\n😀\n42\n"),
        ("tests/regressions/parallel_suggestions.wi", ""),
        ("example/modular_verification/main.wi", "42\ntrue\n"),
        (
            "example/channel_closed_send.wi",
            "send on closed channel\nsend on closed channel\naccepted\ntrue\n",
        ),
        ("example/channel_wait_protocol.wi", "42\ntrue\n"),
        ("example/concurrency_core.wi", "42\n"),
        ("example/continuation_calls.wi", "12\n42\n"),
        ("example/continuation_combinators.wi", "42\n42\n42\n"),
        ("example/select_sync_handoff.wi", "42\n"),
        ("example/semantic_default_effects.wi", "true\ntrue\nfalse\n"),
        ("example/shareable_captures.wi", "20\n20\n14\n17\n"),
        ("example/static_task_sharing.wi", "2\n2\n2\n"),
        (
            "example/verified_strings.wi",
            "unknown\n雪🌲\ntrue\nfalse\n7\n3\n0\n",
        ),
        ("tests/regressions/abi_handshake.wi", "42\n"),
        (
            "tests/regressions/builtin_method_contracts.wi",
            "true\ntrue\n4\n9\n5\n3\n6\ntrue\ntrue\n16\nbad!\n3\n5\ntrue\n1\n5\n2\n2\n10\ntrue\n15\n6\n11\ntrue\n7\ntrue\n7\ntrue\n",
        ),
        (
            "tests/regressions/enum_array_payload.wi",
            "0\n1\n0\n0\n0\n0\n0\n",
        ),
        ("example/io_contracts.wi", "value=42\n"),
        (
            "example/packed_byte_arrays.wi",
            "255\ntrue\n393\n[7, 128, 255]\n255\n4\n",
        ),
        ("example/proven_no_panic.wi", "42\n9\n99\n"),
        (
            "example/board_coordinates.wi",
            "a1\nh8\ntrue\ntrue\nfalse\nλ\n",
        ),
        (
            "example/scalar_widths.wi",
            "-128\n-32768\n-2147483648\n65535\n4294967295\n18446744073709551615\n-128\ntrue\n-1\n65535\n18446744073709551615\n\u{1f332}\n127794\ntrue\ntrue\ntree\n",
        ),
        (
            "example/u8_scalar.wi",
            "255\n255\n255\n255\n0\ntrue\n0\ntrue\ntrue\n127\nmax\n",
        ),
        (
            "example/json.wi",
            "Willow\n{\"name\":\"Willow\",\"count\":18446744073709551615,\"tags\":[true,null]}\n3\n",
        ),
        (
            "example/hash_set.wi",
            "6\n2\ntrue\ntrue\nfalse\n{1, 2, 3, 4, 6, 8}\n{2, 4}\n{1, 3}\ntrue\n",
        ),
        (
            "example/sorted_map.wi",
            "alice=95\nbob=85\ncarol=72\n30\n40\n[20, 30, 40]\nremoved event@10\n20\n4\n",
        ),
        (
            "example/string_builder.wi",
            "row 1: 10 ok=true\nrow 2: 20, 21 ok=false\nrow 3: 30, 31, 32 ok=true\n0.25 \u{2713} done\n81\n",
        ),
        (
            "example/byte_buffer.wi",
            "15\n2026\nh\u{e9}llo!\ninvalid UTF-8 at 2\n[254, 255, 255, 255, 255, 255, 255, 255]\n-2\n",
        ),
        (
            "example/path_ops.wi",
            "release.tar.gz\ngz\nrelease.tar\nassets/images\n(none)\n(none)\nfalse\nnotes.txt\n",
        ),
        (
            "example/env_var.wi",
            "unset, using default\ntrue\ntrue\ntrue\n",
        ),
        ("example/owned_class_task_loans.wi", "11\n13\n23\n14\n"),
        ("example/owned_task_loans.wi", "11\n13\n23\n1\n"),
        (
            "example/same_task_await.wi",
            "1\n2\n2\n1000\n6\n10\n30\nitem 7\n",
        ),
        ("example/ownership_transfer.wi", "42\n7\n"),
        ("example/shared_object_safety.wi", "3\n8\n11\n"),
        ("example/lock_coupling.wi", "6\n6\n"),
        ("example/semantic_dispatch_effects.wi", "1\n2\ndone\n"),
        ("example/semantic_type_parameters.wi", "5\nba\n7\nT\n"),
        ("tests/regressions/parallel_allocation_scaling.wi", "true\n"),
        (
            "tests/regressions/permanent_wait_escapes.wi",
            "42\ntrue\ntimeout\ndefault\ntask timeout\n",
        ),
        (
            "example/verified_data.wi",
            "4\n7\n0\n3\n3\ntrue\ntrue\nfalse\ntrue\n",
        ),
        ("example/primitive_type_names.wi", "32\n64.0\ntrue\n"),
        (
            "example/builtin_name_resolution.wi",
            "user:42\nbuiltin:42\nrecovered:message 42\n42\n",
        ),
        ("example/parallel_suggestions.wi", "1\ntrue\n1\ntrue\n"),
        ("example/parallel_query.wi", "1\n-1\n1\n-1\n"),
        (
            "example/parallel_dependency_levels.wi",
            "1\n1\n2\n1\n1\n2\n1\n1\n2\n",
        ),
        ("example/parallel_scalar.wi", "1\ntrue\n1\ntrue\n"),
        (
            "example/parallel_overlap.wi",
            "1\n766\n1\n766\n1\n766\n1\n254\n",
        ),
        ("example/contextual_open.wi", "5\n8\n1\n3\n3\n3\n3\n3\n"),
        (
            "example/array_utilities.wi",
            "7\n[2, 7, 7]\n[7, 7]\ntrue\n1\n[4, 4, 4]\nfirst\nsecond\nthird\n",
        ),
        (
            "example/array_join.wi",
            "日本 / Willow / 😀\n119999\ntrue\n",
        ),
        ("tests/regressions/async_growing_string.wi", "120000\n"),
        (
            "example/builtin_method_surface.wi",
            "a\n5\n1.5\ntrue\n3\n1\n1\n18\n",
        ),
        ("example/class_private_scope.wi", "true\n"),
        ("tests/regressions/closure_chain_stack.wi", "1000\n"),
        ("tests/regressions/constructor_closure_types.wi", "true\n"),
        (
            "example/constructor_type_annotations.wi",
            "7\ntrue\nfail missing\n",
        ),
        (
            "example/function_closure_wrappers.wi",
            "true\ntrue\ntrue\ntrue\n",
        ),
        (
            "example/function_values.wi",
            "11449\n20\n205\nhi!!\n20\n17\ndouble 84\nshift -58\n2\n200\n42\n",
        ),
        ("tests/regressions/gc_inline_satb.wi", "8128\n"),
        ("tests/regressions/gc_mark_worker_count.wi", "120000\n"),
        (
            "tests/regressions/generic_parameter_methods.wi",
            "6\nhello\n9\n",
        ),
        (
            "tests/regressions/generic_signature_queries.wi",
            "7\n8\n9\n10\n11\n4\n",
        ),
        ("example/interface_sync_contracts.wi", "3\n7\n"),
        ("example/literal_payload_guards.wi", "2\n0\n3\n1\n"),
        ("example/persistent_query_cache.wi", "42"),
        ("tests/regressions/recursive_type_modules/main.wi", "0\n0\n"),
        ("example/return_annotation.wi", "1\n"),
        ("example/runtime_source_names.wi", "7\n9\n"),
        ("example/static_frozen_array.wi", "static frozen array ok\n"),
        (
            "example/string_find.wi",
            "本\ntrue\ntrue\n0\n語 at byte 6\n",
        ),
        (
            "example/method_naming.wi",
            "42 2.5 true\n[1, 2, 3]\n{\"ada\": 36}\n(3, 4)\nkey / value\ntrue\n8\n",
        ),
        ("example/string_metadata.wi", "0\n9\n2\n3\n4\n0\n18\n"),
        ("example/string_pattern_if_else.wi", "1\n2\n0\n"),
        ("example/string_patterns.wi", "1\n2\n3\n4\n5\n0\n"),
        ("tests/regressions/sync_poll_gates.wi", "1\n2\n4\n8\n"),
        (
            "tests/regressions/task_dispatch_effect_evidence.wi",
            "20\n10\n40\n30\n50\n",
        ),
        ("tests/regressions/task_effect_evidence.wi", "8\n"),
        ("example/fixed_arrays.wi", "42\nsecond\n0\n"),
        (
            "tests/regressions/source_arrays.wi",
            "source methods\nmethods\n2\n[\"source\"]\n42\n",
        ),
        (
            "tests/regressions/array_literal_allocation.wi",
            "0\ntrue\nabcd\n8\n2016\n36\nouter\n42\n",
        ),
        (
            "tests/regressions/async_allocation_churn.wi",
            "12795904\ntrue\n",
        ),
        (
            "tests/regressions/async_array_push_churn.wi",
            "10000000\ntrue\ntrue\ntrue\ntrue\n",
        ),
        ("tests/regressions/async_dead_locals.wi", "42\n42\n2\n3\n"),
        (
            "tests/regressions/closed_world_dispatch.wi",
            "12\n2.0\nitem!\n7\n",
        ),
        (
            "tests/regressions/diagnostic_recovery_if.wi",
            "7\na.b\nnone\n",
        ),
        (
            "tests/regressions/generic_variant_context.wi",
            "7\n9\nhello\ntrue\n11\n13\n15\n16\n18\n19\ntrue\n",
        ),
        (
            "tests/regressions/imported_error_identity/main.wi",
            "3\nneg\n",
        ),
        (
            "tests/regressions/lambda_result_context.wi",
            "42\ntrue\ntrue\ntrue\n7\n",
        ),
        ("example/lambda_result_expression.wi", "2\nfailed\n"),
        (
            "tests/regressions/map_string_local.wi",
            "9\n7\n3\nfalse\n2\n",
        ),
        ("tests/regressions/memberwise_owner/main.wi", "1\n2\nkept\n"),
        (
            "example/rwlock_class_update.wi",
            "snapshot 1\nreplacement 2\nmutex 2\n",
        ),
        ("tests/regressions/string_literal_fast_path.wi", "é水🦀\n"),
        (
            "example/uppercase_static_properties.wi",
            "tables\n10\n6\n10\n16\nonce\nsixteen\n",
        ),
        (
            "tests/regressions/array_owned_pair_growth.wi",
            "7\n7\n99\n7\n",
        ),
        (
            "tests/regressions/async_frame_safepoints.wi",
            "20\n20\n390\n6\n",
        ),
        ("tests/regressions/atomic_inline.wi", "20000\n20000\n42\n"),
        (
            "tests/regressions/guarded_fn_values.wi",
            "4\n1\n6\n2\nrecovered\n-1\n1\n-3.0\nfalse\n",
        ),
        (
            "tests/regressions/imported_constructor_effects.wi",
            "1\n1\n1\n1\n2\n1\n1\n1\n5\n",
        ),
        (
            "tests/regressions/indirect_call_preemption.wi",
            "fn resumed\nclosure resumed\n",
        ),
        (
            "tests/regressions/gc_barrier_variants.wi",
            "7\n1\n14\n2\n21\n3\n28\n4\n35\n5\n42\n6\n49\n7\n56\n8\n",
        ),
        ("tests/regressions/inline_panic_depth.wi", "inner\nouter\n"),
        (
            "tests/regressions/inline_shadow_roots.wi",
            "true\ntrue\ntrue\n",
        ),
        ("tests/regressions/interface_effect_evidence/main.wi", "7\n"),
        (
            "tests/regressions/gc_old_cycle.wi",
            "499500\n499500\n499500\n",
        ),
        (
            "tests/regressions/generic_nominal_bindings.wi",
            "17\n79\n80\n",
        ),
        (
            "tests/regressions/generic_receiver_type_queries.wi",
            "1\n3\n9\n5\n",
        ),
        (
            "tests/regressions/standalone_generic_aliases/main.wi",
            "17\n",
        ),
        (
            "tests/regressions/assignable_representations.wi",
            "value:8\nvalue:7\n9\ntrue\n",
        ),
        ("tests/regressions/canonical_identity.wi", "42\n"),
        ("tests/regressions/imported_interface_default.wi", "42\n"),
        (
            "tests/regressions/imported_generic_preemption.wi",
            "4\nkept\n",
        ),
        (
            "tests/regressions/interface_default_provider_signatures.wi",
            "42\n7\n",
        ),
        (
            "tests/regressions/interface_default_receiver_names.wi",
            "provider point\n1019\nprovider point\n1007\n",
        ),
        (
            "tests/regressions/interface_default_receiver_signatures.wi",
            "109\n101\n",
        ),
        (
            "tests/regressions/interface_qualified_self_reference.wi",
            "36\n16\n25\n",
        ),
        (
            "tests/regressions/interface_default_self_signature.wi",
            "beta\nbeta\n14\n12\nbeta\n",
        ),
        ("tests/regressions/generic_class_self.wi", "5\nsecond\n"),
        (
            "tests/regressions/generic_interface_default_self.wi",
            "300\n3\n[tank]\nfull\n[sign]\n",
        ),
        (
            "tests/regressions/imported_generic_interface_default.wi",
            "20\n27\n7\nwillow\n",
        ),
        ("tests/regressions/lock_imported_effects/main.wi", "7\n"),
        (
            "tests/regressions/module_generic_members/main.wi",
            "5\n5\n7\n7\nkept\n",
        ),
        ("example/semantic_generic_queries.wi", "7\ngeneric\n11\n"),
        ("example/semantic_cli_local_selectors.wi", "1\n3\n5\nab\n"),
        ("example/semantic_constructor_selectors.wi", "5\n5\n"),
        (
            "example/builtin_constructors.wi",
            "11\nchannel\nbounded\nmutex\nrwlock\ncell\nrwcell\n42\ntrue\nfalse\nfalse\n7\n",
        ),
        ("example/map_nested_insertion.wi", "2\n2\n4\n"),
        ("example/output_effects.wi", "1\n2\n3\n014\n"),
        ("example/parallel_map_suggestions.wi", "[1, 0, 1, 0, 1]\n"),
        ("example/task_stack_size.wi", "256\n256\n"),
        ("example/verified_heap_frames.wi", "3\n5\n"),
        ("example/verified_lock_invariants.wi", "1\n3\n"),
        (
            "example/semantic_generic_closure_calls.wi",
            "4\nab\n12\nq!!\n",
        ),
        ("tests/regressions/task_frame_lifetime.wi", "8484\ntrue\n"),
        ("tests/regressions/codegen_unit_context/main.wi", "42\n"),
        ("tests/regressions/interface_pairs.wi", "7\n11\n7\n11\n"),
        (
            "tests/regressions/leaf_closure_calls.wi",
            "3025\n25\ntotal=3025\n",
        ),
        ("tests/regressions/leaf_method_calls.wi", "385\n1210\n7\n"),
        ("example/map_confined.wi", "false\n128\n99\n2.5\ntrue\n"),
        ("example/map_scalar_aliases.wi", "8192\ntrue\n12288\ntrue\n"),
        (
            "tests/regressions/map_scalar_storage.wi",
            "-9\n42\n0\n-1\n2\n{0: 0, 7: 42}\ntrue\nfalse\n1\n-2.5\n",
        ),
        (
            "tests/regressions/native_memory_accounting.wi",
            "1024\n1024\n523776\n",
        ),
        (
            "example/reference_equality.wi",
            "true\nfalse\ntrue\ntrue\ntrue\ntrue\ntrue\nfalse\n",
        ),
        (
            "tests/regressions/relocatable_roots.wi",
            "42\n7\n1225\n7\n25\n820\n36\n9\n6\n200\n45\n0\n0\ntrue\n",
        ),
        (
            "tests/regressions/runtime_failure_policy.wi",
            "explicit recovered\nbounds recovered\nasync recovered\ndone\n",
        ),
        (
            "tests/regressions/scalar_adt_pairs.wi",
            "42\ntrue\n43\ntrue\n44\n45\n",
        ),
        ("tests/regressions/session_symbols.wi", "42\n"),
        ("example/static_atomic.wi", "2\n"),
        ("example/string_bytes.wi", "123\n42\ntrue\n"),
        ("example/static_dependency_graph.wi", "42\n"),
        (
            "example/string_methods.wi",
            "18\n日本\n語\n10\ntrue\ntrue\n4\nWillowWillow\n0\n0\n日本語,Willow,,\n",
        ),
        ("example/interface_marker_contract.wi", "3\n2\n"),
        (
            "tests/regressions/module_inference/src/main.wi",
            "42\n42\n42\n",
        ),
        (
            "tests/regressions/item_import_prefix/src/main.wi",
            "42\nx != y\n==\n",
        ),
        ("example/diagnostic_recovery.wi", "3\n"),
        ("example/parse_cascade_recovery.wi", "7\n"),
        ("example/call_result_binding.wi", "5\n5.5\n"),
        ("tests/regressions/reference_roles.wi", "1\n9\n6\n"),
        ("example/overview.wi", "counter\n2\n"),
        (
            "tests/regressions/assignment_target_types.wi",
            "10\n10\n12\n9\n",
        ),
        ("tests/regressions/effect_explanations.wi", "4\n2\n"),
        ("example/void_tasks_frozen_iteration.wi", "2\n60\n"),
        (
            "tests/regressions/async_frame_reclaim.wi",
            "199990000\ntrue\n108890\ntrue\ntrue\ntrue\n2001000\ntrue\n",
        ),
        (
            "tests/regressions/async_frame_store.wi",
            "201200\n106\n1835976\n",
        ),
        (
            "tests/regressions/shared_cancellation_cleanup.wi",
            "shared cleanup\nouter cleanup\nasync cleanup\ndone\n",
        ),
        ("example/async_capture_diagnostics.wi", "3\n42\n"),
        ("example/immediate_await_capture.wi", "3\n2\n3\n2\n"),
        (
            "example/compound_and_multiline.wi",
            "compound assignment\nand a multi-line string\n1\n",
        ),
        (
            "tests/regressions/buildgraph_regressions.wi",
            "1\n0\n0\n0\n0\n0\n2\nsafe\nsafe\n3\n",
        ),
        ("tests/regressions/language_gaps/main.wi", "idle\n6\n9\n"),
        ("example/semantic_cli/src/main.wi", "3\n"),
        ("example/semantic_cli_diagnostics.wi", "1\n0\n0\n"),
        (
            "tests/regressions/contextual_interface_arrays.wi",
            "30\n30\n30\n30\n30\n30\n",
        ),
        (
            "example/contextual_interface_values.wi",
            "always\ncmp price\nnot cmp deep\nnot always\nalways\ncmp t\ncmp arg\ncmp let\ncmp field\nnot cmp set\n20\ncmp w\nalways\n6999\n",
        ),
        (
            "example/match_loop_exit_arms.wi",
            "6\n3\n66\nfound 7 after 2\n",
        ),
        ("tests/regressions/open_prefixed_names.wi", "true\ntrue\n"),
        ("example/semantic_contract_queries.wi", "3\n"),
        ("tests/regressions/semantic_scope/main.wi", "19\n"),
        ("example/semantic_local_lock_queries.wi", "1\n2\n"),
        ("example/lock_effect_targets.wi", "2\n15\n"),
        (
            "example/else_if_chains.wi",
            "A\nB\nC\nF\nfizzbuzz\n1\n2\nfizz\n4\nbuzz\nfizz\n7\n8\nfizz\nbuzz\ndone\n",
        ),
        (
            "tests/regressions/incremental_dispatch_gc.wi",
            "child\nchild\nretained\n",
        ),
        (
            "example/run_queue_metrics.wi",
            "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n",
        ),
        (
            "example/arithmetic.wi",
            "27\n15\n126\n3\n3\n54\n3.0\ntrue\n1024\n1\n",
        ),
        (
            "tests/regressions/array_fast_paths.wi",
            "42\ntrue\ntrue\n42\n7\n",
        ),
        ("example/array_growth.wi", "5\n55\n25\n16\n3\n"),
        (
            "tests/regressions/array_literal_churn.wi",
            "50005000\n43\n6\nalphabetagamma\n10\n5050\n507840\n87\n1999000\n",
        ),
        (
            "tests/regressions/array_loop_safepoints.wi",
            "499500\nsummed\n499500\n3\n5\n16\n6\n31415\n8\n12\ntrue\n3\ntrue\n12\n180\n460\n6765\n",
        ),
        (
            "tests/regressions/array_store_runs.wi",
            "499500\ntrue\ntrue\n21\n69\n9\n41\n78\n41\n81\n21\n14\n31\n18\nfilled\n18\n23\n21\n60\n210\n200\n6\ntrue\n7\n101\n303\n",
        ),
        (
            "tests/regressions/array_push_growth.wi",
            "true\ntrue\ntrue\ntrue\ntrue\ntrue\n",
        ),
        (
            "tests/regressions/array_reference_store.wi",
            "33\n200\n2101\nleft-right\n36\n9\n5\n8\n42\n12\n79990\ncaught\n",
        ),
        ("example/arrays.wi", "4\n10\n40\n100\n99\n2\nbob\ntrue\n"),
        (
            "example/concise_surface.wi",
            "score=2\n4\n7\n5\n2.0\n-0.0\n",
        ),
        ("example/function_field_effects.wi", "1\n2\n3\n"),
        (
            "example/function_value_flow.wi",
            "42\n42\n42\n42\n42\n42\n42\n42\n42\n",
        ),
        ("example/semantic_await_types.wi", "42\n"),
        (
            "example/string_literal_effects.wi",
            "hello\nhello\nargument\nlabel\ngeneric label\nhello suffix\nleftright\n",
        ),
        ("example/verification_diagnostics.wi", "0\n5\n"),
        ("example/async_sleep.wi", "42\n"),
        ("example/async_sleep_ordering.wi", "1\n2\n3\n6\ntrue\n210\n"),
        ("example/async_yield.wi", "1\n2\n11\n12\n3\n"),
        ("example/async_concurrent.wi", "465\n"),
        ("example/async_preemption.wi", "42\n"),
        ("example/task_sync_preemption.wi", "42\n"),
        ("tests/regressions/preemption_acceptance.wi", "true\ntrue\n"),
        (
            "example/task_sync_cancel.wi",
            "sync inner\nsync outer\nlock defer\nasync outer\n42\n",
        ),
        ("tests/regressions/task_owned_shadow_roots.wi", "76\n"),
        ("example/async_scoped_borrow.wi", "40\n80\n3\n42\n"),
        ("example/async_borrow_unwind.wi", "41\n41\n42\n42\n"),
        ("tests/regressions/async_borrow_migration.wi", "42\n"),
        (
            "tests/regressions/pow_bit_preserving_dispatch.wi",
            "1.1642177654608983\n",
        ),
        (
            "tests/regressions/async_mut_sync_preemption.wi",
            "1000000\n1000000\n",
        ),
        ("example/async_fn_pointer.wi", "42\n14\n"),
        (
            "tests/regressions/release_fault_sites.wi",
            "500500\n999000\n14950\n",
        ),
        ("example/lock_function_values.wi", "41\n42\n100\n"),
        (
            "example/imported_function_values/main.wi",
            "42\n8\n42\ntrue\n",
        ),
        ("example/higher_order_contracts/main.wi", "6\n5\n12\n5\n"),
        (
            "tests/regressions/async_frame_narrowing.wi",
            "2\n1\n102\n13\n12\n3\n30\ntask\n4\n7\nhello\n6\n",
        ),
        ("example/atomics.wi", "9\n9\n100\ntrue\n"),
        (
            "tests/regressions/lir_atomics.wi",
            "10\n15\n12\n19\ntrue\n48\n23\n18\n18\n100\nfalse\n50\ntrue\ntrue\nfalse\n",
        ),
        ("example/async_cooperative.wi", "1\n2\n3\n"),
        ("tests/regressions/async_string_param.wi", "hello, willow\n"),
        ("example/booleans.wi", "true\nfalse\ntrue\ntrue\n"),
        ("example/classes_objects.wi", "Alice\n33\n"),
        ("example/class_hierarchy.wi", "3\n"),
        (
            "example/class_inheritance_chain.wi",
            "Leaf: 1 2 3\nsum: 6\n",
        ),
        ("example/class.wi", "42\n"),
        (
            "tests/regressions/class_method_dispatch.wi",
            "100\n220\n300\n22000\nledger\n",
        ),
        (
            "tests/regressions/class_layout_declaration_order.wi",
            "6\n1\n2\n3\n1001\n2,4,8\n",
        ),
        (
            "tests/regressions/class_vtable_dispatch.wi",
            "shape=4\nshape=16\nshape=16\ncircle=48\n5\ninvoice\n",
        ),
        ("example/command_line_args.wi", "0\n0\ntrue\ntrue\n"),
        (
            "tests/regressions/codegen_invariants.wi",
            "2\ntrue\n2\n-1\nhello Alice\n11\n12\nBob\n12\nBob scored 12\n14\n8\n21\n-1\n12\n7\n",
        ),
        ("example/constructor_flow.wi", "zero\n0\none\n1\nmany\n2\n"),
        (
            "tests/regressions/constructor_flow_effects.wi",
            "guarded cleanup\n3\n0\ninner recovered\n7\n",
        ),
        ("example/constructor_lambdas.wi", "8\n402\n"),
        (
            "example/constructor_self_use.wi",
            "16\nshape:square(4)\n#box\n",
        ),
        (
            "example/map_float_keys.wi",
            "true\n1\n20\n20\n{0.0: 20}\ntrue\nfalse\nNaN cannot be used as a Map key\n1\n",
        ),
        ("example/constructor_visibility.wi", "pub\n42\n7\n"),
        ("example/constructors.wi", "John\n20\n7\n"),
        ("example/control_flow.wi", "120\n"),
        ("tests/regressions/debug_source_map.wi", "12\n"),
        (
            "example/defer_panic_termination.wi",
            "body\ncleanup starts\nrecovered: cleanup failed\nafter scope\n",
        ),
        ("example/early_return.wi", "7\n0\n12\n"),
        ("example/let_bindings.wi", "50\ntrue\n"),
        ("example/fib.wi", "6765\n"),
        (
            "example/checked_recursion.wi",
            "6765\n3628800\ninteger overflow: `*`\ndone\n",
        ),
        (
            "example/i64_parse.wi",
            "42\n-9223372036854775808\nparse failed\n",
        ),
        ("example/f64_parse.wi", "3.5\ntrue\nNaN\nparse failed\n"),
        (
            "example/f64_integral_display.wi",
            "0.0\n0.0\n0.0\n0.0\ntrue\n-0.0\n-0.0\n-0.0\n-0.0\ntrue\n2.0\n2.0\n2.0\n2.0\ntrue\n-2.0\n-2.0\n-2.0\n-2.0\ntrue\n1.0\n1.0\n1.0\n1.0\ntrue\n1.25\n1.25\n1.25\n1.25\ntrue\n-Infinity\n",
        ),
        (
            "example/f64_exponent_display.wi",
            "5.3622168208462125e-20\n1e30\n-1.5e-7\n0.000001 true\n9.99e-7 true\n100000000000000000000.0 true\n1e21 true\n5e-324 true\n1.7976931348623157e308 true\n0.30000000000000004 true\n2.0 true\n[1e-9, 0.5, 2.5e22]\nloss=3.2e-12\ntrue\n",
        ),
        ("example/floats.wi", "4.0\ntrue\n-4.0\n"),
        (
            "example/float_exponents.wi",
            "1.0\n6.02214076\ntrue\n250.0\ntrue\n",
        ),
        ("example/contextual_ctor_args.wi", "9\n2\n0\n1\n2\n1\n"),
        ("example/fn_values.wi", "20\n25\n30\n107\n104\n"),
        ("example/lambda_shadowing.wi", "101\n201\n102\n"),
        ("example/for_loops.wi", "6\n1\n2\n3\n5050\n9\n"),
        ("example/frozen_array.wi", "5\n4\n10\n"),
        (
            "example/map_iteration.wi",
            "a\n1\nb\n2\n1\nc\n3\n3\n3\n-1\n",
        ),
        ("example/frozen_map.wi", "3\n2\ntrue\n150\n"),
        (
            "tests/regressions/frozen_map_gc.wi",
            "449\ntwo!\n?\n1536\n2\n",
        ),
        (
            "example/parallel_map.wi",
            "[25, 1, 16, 4, 9]\n[10, 2, 8, 4, 6]\n",
        ),
        (
            "example/parallel_map_cancel.wi",
            "cancelled\n5997\n2997\n[15, 3, 12, 6, 9]\n320\n",
        ),
        (
            "tests/regressions/lir_parallel_map.wi",
            "[25, 1, 16, 4, 9]\n[15, 11, 14, 12, 13]\n[10, 2, 8, 4, 6]\n\
             [35, 11, 26, 14, 19]\n46\n[25, 1, 16, 4, 9] [15, 11, 14, 12, 13]\n\
             []\ncancelled\n",
        ),
        ("example/gc_linked_list.wi", "6\n"),
        (
            "tests/regressions/gc_mutator_registration.wi",
            "ledger\n288\n",
        ),
        (
            "example/enum_match.wi",
            "north\nwest\n78.53975\n12.0\n0.0\nzero\nnonzero\nyes\nno\n",
        ),
        ("tests/regressions/generic_enum_empty/main.wi", "1\n2\n"),
        ("example/unqualified_enum_pair.wi", "42\n"),
        ("example/unqualified_enum_variant.wi", "42\n1007\n-1\n"),
        (
            "tests/regressions/interface_box_dynamic_dispatch.wi",
            "20\n60\n200\n90\n140\n18\n9\n",
        ),
        ("example/leibniz_pi.wi", "3.141592663589326\n"),
        ("example/locks.wi", "5\ndev\nprod\nfalse\ntrue\n"),
        (
            "tests/regressions/blocking_cell_gc.wi",
            "1999000\n6\ntrue\n",
        ),
        (
            "example/lock_match_arm.wi",
            "10\n6\n6\ncredited\ndebited\n10\n100\n20\n3\n123\n\
             draft\nfinal\n120\n",
        ),
        (
            "tests/regressions/lir_local_binding_order.wi",
            "41\n10\n307\n10\nheld\nboxed\n42\nmany\n16\n5\n-1\n",
        ),
        (
            "tests/regressions/lir_locks.wi",
            "true\nfalse\n809\n4\n48\n3\n9\n42\n1. inside the section\n\
             2. still holding the lock\n3. lock released, write published\n\
             4. outside the section\nok\nrecovered: inside the section\n3\n\
             111\npublished\ntrue\nbuild/done\n",
        ),
        (
            "example/scheduler_aware_lock.wi",
            "true\nfalse\n115\n1115\n2\n3\nwillow\n1. inside the section\n\
         2. still holding the lock\n3. lock released, write published\n\
         4. outside the section\n2\n",
        ),
        (
            "example/scheduler_aware_rwlock.wi",
            "true\nfalse\n7\n1000\nwillow\n",
        ),
        ("example/match_color.wi", "green\n"),
        (
            "tests/regressions/method_receiver_roots.wi",
            "original!\nreplacement!\n",
        ),
        ("example/functions.wi", "25\ntrue\n"),
        ("example/hello_world.wi", "Hello, world!\n"),
        (
            "tests/regressions/gc_scalable_bitmap.wi",
            "x\nxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n",
        ),
        ("tests/regressions/compiler_scalability/main.wi", "3\n42\n"),
        (
            "tests/regressions/iterative_scoped_traversal.wi",
            "value=13\ndone\n",
        ),
        ("tests/regressions/frontend_continuations.wi", "42\n"),
        ("tests/regressions/current_unit_memory/main.wi", "42\n"),
        (
            "tests/regressions/iterative_operator_validation.wi",
            "16\n20\ntrue\n19\n",
        ),
        (
            "tests/regressions/imported_class_lambdas/main.wi",
            "42\n7\n",
        ),
        ("example/import_demo/main.wi", "30\n42\n42\n99\n3\n42\n"),
        ("example/item_import_demo/main.wi", "7\n25\n"),
        ("example/interfaces.wi", "woof\n4\ntweet\n2\nwoof\ntweet\n"),
        ("example/trait_like_interfaces.wi", "3\n4\npoint\n"),
        ("example/generic_interfaces.wi", "10\nhello\nhello\nworld\n"),
        (
            "example/generic_interface_multi_instantiation.wi",
            "file\nfile\n",
        ),
        ("example/default_methods.wi", "Hello, Rex!\nBEEP Unit-7!\n"),
        (
            "example/interface_inheritance.wi",
            "Rex / Sam\n<Rex>\n<Rex>\n",
        ),
        (
            "tests/regressions/interface_super_coercion.wi",
            "11\n21\n41\n21\n22\n21\n22\n21\n22\n22\n21\n22\n21\n22\n31\n11\n12\n21\n22\n",
        ),
        (
            "tests/regressions/interface_diamond_widening.wi",
            "700\n7\n70\ncard\n7\n7\ncard\n",
        ),
        (
            "example/interface_downcast.wi",
            "woof\nmeow\nNemo is quiet\n",
        ),
        ("example/subclass_interface.wi", "dog\n4\npuppy\n4\n"),
        ("example/virtual_dispatch.wi", "19\n"),
        ("example/error_conversion.wi", "14\n1042\n"),
        ("example/main_result.wi", "42\n"),
        (
            "example/to_string.wi",
            "answer = 42\nok = true\npi = 3.5\np = (3, 4)\n",
        ),
        (
            "tests/regressions/string_concat_fusion.wi",
            "willow v8 build -29!\n  evaluating a\n  evaluating b\n  evaluating c\nab1c\n\
             [é水🌲]\nmin=-9223372036854775808 max=9223372036854775807\nL8|L8|2\n\
             0=0;1=1;2=4;3=9;4=16;\nwillow:8:-29\n",
        ),
        ("example/many_tasks.wi", "55\n"),
        (
            "example/match_arm_control_flow.wi",
            "negative\nzero\npositive\nempty\nbatch\nmissing\n9\neven sample\n\
             odd sample\nrising batch\n?\nno reading\n6\n7\n5\n6\n9\n",
        ),
        ("example/lambda_context.wi", "20\n12\n12\nyes\n"),
        ("example/async_reference_lifetime.wi", "42\n"),
        (
            "tests/regressions/async_scalar_reference.wi",
            "42\n2.5\ntrue\n43\n4.25\nfalse\n",
        ),
        (
            "tests/regressions/async_string_reference.wi",
            "moved string\nmoved string\nreplacement\nold alias\n",
        ),
        (
            "tests/regressions/stable_borrowed_scalars.wi",
            "42\n4.25\ntrue\n",
        ),
        ("tests/regressions/generic_import_usage.wi", "7\n7\n7\n"),
        ("example/mutable_captures.wi", "2\n"),
        ("example/mutable_capture_references.wi", "1\n2\n"),
        ("tests/regressions/lazy_task_stack.wi", "cleanup\n210\n"),
        (
            "tests/regressions/reference_width.wi",
            "reference\n4294967297\n4294967298\nreference!\n",
        ),
        (
            "tests/regressions/match_binding_gc_roots.wi",
            "99\n10\n55\n9\n[note] kept!\n300\n7\n",
        ),
        (
            "tests/regressions/constructor_reference_args.wi",
            "42\n22\n6\n20\nhi!/hi!\n31\n6\n",
        ),
        ("example/map_inference.wi", "42\n2\n"),
        (
            "tests/regressions/map_key_value_kinds.wi",
            "16\n1\n37\ntwo\n42\ntrue\nfalse\n",
        ),
        ("example/maps.wi", "2\n31\n25\n-1\ntrue\nfalse\ntwo\n"),
        ("example/module_alias_demo/main.wi", "5\n16\n"),
        (
            "tests/regressions/imported_generic_callable/main.wi",
            "true\ntrue\ntrue\ntrue\n",
        ),
        (
            "tests/regressions/module_interface_defaults/main.wi",
            "<hello ada>\n<hello robot>\n41\n[local]\n",
        ),
        (
            "tests/regressions/module_alias_spellings/main.wi",
            "high\nlow\n42\n10\ntrue\n7\ntrue\n",
        ),
        (
            "tests/regressions/module_base_short_name/main.wi",
            "3\n12\n7\n5\n20\n50\n3\n12\n42\n1\n0\n",
        ),
        (
            "example/module_call_demo/main.wi",
            "5\n11\n12\nAlice: 12\n7\nBob=7\n=0\ntwo\n5\nrecovered: negative score\ntotal: 12\n",
        ),
        (
            "example/module_frame_demo/main.wi",
            "10\n3\n4\nnegative: negative reading\nempty: empty reading\n9\n\
             side: negative side\nzero: zero side\n1\n2\nbump: bumped past the limit\n6\n",
        ),
        ("example/module_class_demo/main.wi", "42\n12\n"),
        (
            "tests/regressions/module_class_values/main.wi",
            "7\n12\n10\n12\n(2, 2) -> (10, 10)\norigin\n7\n12\n",
        ),
        (
            "example/module_class_inheritance_demo/main.wi",
            "1005\n6\n1005\n",
        ),
        (
            "tests/regressions/module_inherited_interfaces/main.wi",
            "30\n100\n40\nparcel\nentry\n7\n21\n120\n",
        ),
        (
            "tests/regressions/module_item_imports/main.wi",
            "25\n275\n0\n1100\n1100\n",
        ),
        (
            "tests/regressions/module_cross_module_types/main.wi",
            "4\n12\n24\n9\nexpress\n",
        ),
        (
            "tests/regressions/module_alias_identity/main.wi",
            "120\n60\n110\n60\n5\npremium\n",
        ),
        (
            "tests/regressions/module_static_properties/main.wi",
            "1\n2\n8\nvault\n2\nledger\n4\ntrue\n",
        ),
        ("example/module_demo/main.wi", "12\n14\n"),
        (
            "tests/regressions/module_dispatch_demo/main.wi",
            "300\n5400\n400\n50\n",
        ),
        (
            "tests/regressions/module_typecheck_demo/main.wi",
            "3\n30\n6\n60\n60\n13\n",
        ),
        ("example/module_enum_demo/main.wi", "1\n2\n42\n"),
        // Option<i64> Some/None across a module, Wrap<i64> Val/Empty into
        // Result<i64, String>, a plain enum, a generic interface at i64.
        (
            "tests/regressions/type_argument_arity/main.wi",
            "5\n0\n7\nempty\nnone\n2\n42\nmaybe\n1\n12\n",
        ),
        (
            "tests/regressions/module_lir_bodies/main.wi",
            "12\n10\n7\nwin:rect\n1\n9\n30\n90\n12\n12\n12\n20\n13\n",
        ),
        (
            "tests/regressions/module_class_visibility/main.wi",
            "7\n23\ncell:2,5\n7\n",
        ),
        ("example/module_import_scope/main.wi", "7\nsale:3\n9\n100\n"),
        (
            "tests/regressions/enum_identity_aliases/main.wi",
            "3\n10\n2\n3\n2\n3\n3\nmid\nhigh\n7\n0\ntrue\nfalse\n4\ntrue\ntrue\n200\n",
        ),
        (
            "example/imported_enum_match/main.wi",
            "1\n42\n200\n8\nink\n2\n20\n",
        ),
        ("example/std_named_module/main.wi", "6\n5\n3\nA\n"),
        ("example/sending_results.wi", "3\n3\n5\n"),
        ("example/task_loans_in_loops.wi", "1\n3\n3\n4\n6\n5\n7\n7\n"),
        (
            "tests/regressions/imported_enum_payload/main.wi",
            "3\n14\n25\n2\n3\nhi!\n25\nhi\nhi!\n42\n25\n",
        ),
        (
            "tests/regressions/module_enum_tables/main.wi",
            "high[]\nlow[]\nloud{}\n-{}\nfar()\n.low.low.low.low\n11\n10\nloud/ok\ntrue\nlow\nloud\n",
        ),
        (
            "tests/regressions/module_enum_identity/main.wi",
            "signal:high\nsignal:low\nother:off\nother:on\nother:extra\nsignal:high\nother:extra\ncarried\n",
        ),
        ("example/direct_import_demo/main.wi", "7\n1\n99\n"),
        (
            "example/direct_import_iface_enum_demo/main.wi",
            "25\n12\n3\n",
        ),
        (
            "tests/regressions/generic_iface_class_args/main.wi",
            "true\n1\ntrue\n",
        ),
        ("example/interface_advanced_demo/main.wi", "11\n10\n42\n"),
        ("example/mutability.wi", "6\n15\ntrue\n"),
        ("example/nested_loops.wi", "30\n"),
        (
            "example/option_guard_demo.wi",
            "42\n-7\n0\ntrue\nfalse\nfalse\n126\n99\n",
        ),
        ("example/option_node_fields.wi", "0\n10\n20\ntrue\n10\n"),
        ("example/option_linked_chain.wi", "60\n3\n30\n-1\n120\n"),
        ("example/object_argument.wi", "42\n42\n99\n41\n"),
        ("example/ordered_locks.wi", "105\n15\n"),
        ("example/parent_child_locks.wi", "3\n6\n100\n101\n7\n3\n"),
        (
            "tests/regressions/task_publication.wi",
            "499500\n2190\n50\n26\n1006\n2000\n",
        ),
        (
            "tests/regressions/object_field_store.wi",
            "11\nfield-store\n36\n5\n9\n3\n200\nnone\n200\nsubclass\n42\n1999000\n",
        ),
        (
            "example/option_result.wi",
            "true\ntrue\n10\n10\n10\n99\n20\ntrue\n2\ntrue\n42\n10\ntrue\ntrue\n8\n8\n8\n99\nsomething failed\n24\ntrue\nprefix: something failed\n8\n2\nnot even\n0\n8\n",
        ),
        (
            "example/option_result_inference.wi",
            "true\n10\ntrue\n7\n5\ntrue\n42\n-1\n",
        ),
        (
            "example/option_contextual_nested.wi",
            "-1\n-2\n42\n-2\ntrue\n",
        ),
        (
            "example/option_interface_context.wi",
            "dog:rex\nnone\nrobot:7\ndog:spot\n",
        ),
        (
            "tests/regressions/option_repr_niche.wi",
            "text\nmissing\n4\ntrue\ntrue\ntrue\nmap\ntrue\nasync\n",
        ),
        (
            "example/option_absence.wi",
            "true\ntrue\nvalue: willow\nmissing\ntrue\ntrue\n",
        ),
        ("example/prot_demo.wi", "10\n9\n20\n18\n17\n15\n14\n"),
        ("example/result_propagation.wi", "84\n-1\n52\n-1\n-1\n"),
        (
            "example/print_and_println.wi",
            "1230\n42\ntrue\nfalsetrue\nx = 7 true 2.0\njoined values\n\n",
        ),
        (
            "tests/regressions/closure_enum_identity/main.wi",
            "true\ntrue\nfalse\n",
        ),
        (
            "example/constants/main.wi",
            "hello from willow-demo\n99\n199\n299\n5.0\nquiet\n",
        ),
        ("example/native_stack_overflow.wi", "8\n"),
        ("example/task_stack_overflow.wi", "8\n"),
        ("example/recursion.wi", "3628800\n1024\n6\n"),
        ("example/enum_recursive_sum.wi", "4950\n100\n"),
        ("example/range_value.wi", "2\n6\n4\n14\n0\n1\n2\n"),
        (
            "tests/regressions/reference_args_control_flow.wi",
            "10\n15\n12\n14\n3.0\n9\n",
        ),
        (
            "example/references.wi",
            "11\n22\ntrue\nhi!\nhi?\nold box\nold box!\nnew box\n3\n",
        ),
        (
            "tests/regressions/rust_runtime_smoke.wi",
            "rust runtime\n42\n10.0\n21\n0\n",
        ),
        ("example/channel_producer.wi", "10\n20\n30\n"),
        (
            "example/channel_close_drain.wi",
            "60\nlast\nclosed\nselect saw close\n",
        ),
        (
            "tests/regressions/channel_element_inference.wi",
            "value 0;value 1;value 2;value 3;\n6 note 0;note 1;note 2;note 3;\n30\n\
             value 0;value 1;value 2;value 3;\n\
             bounded 0;bounded 1;bounded 2;bounded 3;\nab\n",
        ),
        ("example/concurrent_counts.wi", "concurrent output"),
        ("example/coop_select.wi", "100\n200\n300\n"),
        ("example/parallel_tasks.wi", "55\n144\n610\n42\nfalse\n"),
        ("example/select.wi", "0\n42\n7\nclosed\n"),
        (
            "example/select_blocking.wi",
            "got 42\n0\n1\n2\nnothing ready\ndone\n",
        ),
        ("example/self_demo.wi", "10\n10\n10\n"),
        ("example/send_sync_markers.wi", "36\n81\n"),
        (
            "example/sync_field_reassignment.wi",
            "hits 800\ntotal 1600\nboxed 1600\n",
        ),
        (
            "example/spawn_await.wi",
            "9\n16\n25\n42\n13\ndetached task finished\n",
        ),
        (
            "example/user_scheduler_names.wi",
            "user sleep\n42\nuser yield\nuser sleep\n10\n",
        ),
        ("example/static_inheritance.wi", "base\nbase\n3\nok\n"),
        ("example/static_members.wi", "3\n25\n40\n42\n"),
        ("example/static_mut.wi", "0\n10\n42\nstart\ndone\n"),
        (
            "example/static_properties.wi",
            "1\nwillow\ntrue\n1.5\n20\n100\n",
        ),
        (
            "example/exponentiation.wi",
            "1024\n64\n512\n64\n18\n-4\n4\n1\n1\n32\n64\n0\ntrue\n\
             recovered: negative exponent in integer `**`: -3\ndone\n1024.0\n0.125\n\
             1.414213562373095\n3.0\n4.0\n",
        ),
        (
            "example/integer_overflow.wi",
            "-9223372036854775808\n9223372036854775807\n-2\n-9223372036854775808\n\
             None\nSome(42)\nNone\nSome(42)\nrecovered: integer overflow: `+`\ndone\n",
        ),
        (
            "example/bitwise_operators.wi",
            "true\nfalse\n5\n52\n255\n40\n24\ntrue\n3\n-4\n-7\n1\n34\n12\n-4611686018427387904\n\
             recovered: integer overflow: `<<` shift amount outside 0..64\ndone\n",
        ),
        (
            "example/if_let_guards.wi",
            "square\nrectangle\npoint\nnegative\nzero\n8080\n8081\n7\n",
        ),
        (
            "example/nested_patterns.wi",
            "red circle 2\nsquare\ngreen 10\nred other\nplain 3\nnothing\nzero\nnumber 7\nempty\nerror bad input\n5\n-1\n-1\n24\n",
        ),
        ("example/grouped_imports.wi", "42\n"),
        ("example/std_imports.wi", "1\n42\n7\n-1\n"),
        ("example/strings.wi", "Hello, Willow\nstring concat\n"),
        ("example/string_greeting.wi", "hello, willow\ntrue\n"),
        (
            "tests/regressions/symbol_namespace_demo/main.wi",
            "42\n100\n10\n40\n5\n15\nhi Alice\n6\n42\n121\n1\n2\n",
        ),
        ("example/task_sharing.wi", "6\n1\n2\n"),
        ("example/ternary.wi", "1\n-1\n0\n20\n99\n15\n8\n1\n"),
        ("example/types.wi", "10\n2.5\n10.0\n78.53975\ntrue\n"),
        ("example/super_class.wi", "3 cats:\nann\njohn\nben\n"),
        (
            "example/super_method_calls.wi",
            "shipment 4kg costs 8\nshipment 4 kg (parcel) costs 13\nexpress shipment 4 kg (parcel) costs 39\n",
        ),
        (
            "tests/regressions/gc_safety_temporaries.wi",
            "Hx!\na!b!\nv!\np!q!r!\nn!\nbad!\n7!\n",
        ),
        ("example/comments.wi", "30\n9223372036854775807\n"),
        ("example/hir_demo.wi", "55\n"),
        ("example/ternary_variants.wi", "10\n-1\n7\n1\n"),
        ("example/nested_assignment.wi", "5\n42\n0\n9\n"),
        ("example/pattern_matching.wi", "42\nmissing value\n0\n"),
        ("example/array_iteration.wi", "4\n4\n15\n"),
        ("example/break_continue.wi", "64\n27\n6\n"),
        (
            "example/select_timeout.wi",
            "no message in time\n42\ngave up on the slow worker\n",
        ),
        (
            "tests/regressions/channel_temporaries.wi",
            "nothing arrived\nitem-x\nitem-x\nitem-x\n3\n",
        ),
        (
            "tests/regressions/lir_gc_strings.wi",
            "[core]\nl1|r2\nabababab\ntrue\nhit:zz\nhit:none\nn=big\nn=small\ntrue\n",
        ),
        (
            "tests/regressions/lir_async_await.wi",
            "42\n10\nannounced\n[core]\n41\n46\n4\n42\n1\n[willow]!\n12\n[mid]?\n41\n[loud]!\n3\nbranched\ndone\n",
        ),
        (
            "tests/regressions/lir_async_recovery.wi",
            "scalar: clean\n100\nscalar: no count\n7\ntext: clean\nreplaced\n\
             text: no label\nkept\nitems: clean\n20\nitems: no items\n9\n\
             holder: clean\nBob:20\nholder: no account\nAlice:10\n\
             inner: clean\nouter: clean\n11\ninner: inner stop\nouter: clean\n10\n\
             inner: clean\nouter: outer stop\n1\n\
             loop: ok\nloop: iteration 1\nloop: ok\n2\n\
             piped: clean\n5\npiped: dropped 5\n-1\n\
             scalar: no count\n7\n3\ndone\n",
        ),
        (
            "tests/regressions/lir_gc_arrays.wi",
            "[0, 2, 4, 6, 8]\n5\n20\n<head>|<item>|<item>\n[\"<head>\"]\n[4, 3, 7]\n9\n13\n",
        ),
        (
            "tests/regressions/lir_gc_objects.wi",
            "7\n10\n5\nitem!:ab\n16\n14\n30\n",
        ),
        (
            "tests/regressions/lir_gc_collections.wi",
            "3\n{\"alpha:1\": 0, \"beta:1\": 1, \"gamma:1\": 2}\ntrue\nfalse\n\
             {1: \"one\", 2: \"two\", 3: \"three\"}\n3\nfalse\n4\n3\nabtail\n2\n4\n",
        ),
        (
            "example/gc_pause_stats.wi",
            "true\ntrue\ntrue\ntrue\ntrue\n",
        ),
        (
            "tests/regressions/lir_gc_stats.wi",
            "true\ntrue\ntrue\ntrue\ntrue\n3\ntrue\nheap: ok\n",
        ),
        (
            "tests/regressions/lir_scope_roots.wi",
            "0\n0\n0\n0\n0\n0\n0\n100\n101\n0\n6\nescapes into `kept`\n\
             inner: the inner label\ninner: the inner label\nthe outer label\n",
        ),
        (
            "tests/regressions/lir_enum_match.wi",
            "north\neast\nsouth\nwest\nnorth\n0\n48\n15\n0\n\
             nothing\ncircle\nrect\nlabeled plate/plate\n3\n-1\n2.5\n1.0\n\
             100\n200\n21\nyes\nno\nnorth star\nuntagged\n\
             going north\ngoing elsewhere\n63\neast:rect\n",
        ),
        (
            "tests/regressions/lir_option_result.wi",
            "5\n-1\nsome\nnone\n2\n-1\n2\n3\nalice\nunknown\ntrue\nfalse\ntrue\n\
             bob\nunknown\nbob/bob\n?\n25\n-2\n-1\n7\n-1\nok\nnot a digit: x\n\
             true\ntrue\n1\n-1\nnot a digit: x\n7\n9\n-1\n-1\n10\n-1\nsum!sum!\n\
             err:not a digit: q\n800\n500\nalice!\n(none)\n3\n-1\nq\n(none)\n10\n\
             -1\nal\n(none)\nleft\nnegative\n21\n0\n8\n",
        ),
        (
            "tests/regressions/lir_divergence.wi",
            "zero\none\nmany\nnothing\ndescribing 2\nsome (many)\n5\n5\n\
             low\nhigh\norigin\ntop\nbody\n42\n2.5\ntrue\nwillow\n\
             3 items\nleft and right\ntrue / false\n3.141593\n{literal} 9\n\
             no placeholders\n",
        ),
        (
            "tests/regressions/lir_function_values.wi",
            "42\n49\n42\n102\n81\n10\n-20\n5\n100\n-10\n17\n\
             hi!!\n[[core]]\nsay hello\n<there>\n\
             40\n-1\nbig\n?\n5\n-1\n4\n99\n\
             40\n-1\n4\ne:odd\n2\nodd\n4\n0\n4\n8\n",
        ),
        (
            "tests/regressions/lir_closures.wi",
            "8\n15\n5\n18\n9\narea=12\n11.25\n0.0\n1\n42\n42\n25\n14\n63\n20\n",
        ),
        (
            "tests/regressions/lir_interface_boxing.wi",
            "alpha/#7\ngamma/#8\ndelta/#9\n4\nthree!#2three#4\nsolo/#11\n3\n11\nHHTT\n",
        ),
        (
            "tests/regressions/lir_interface_dispatch.wi",
            "36\n40\n[square]\n[rect]\n18\n20\n10\n35\n72\n[rect]\n[square]\n",
        ),
        (
            "tests/regressions/lir_class_inheritance.wi",
            "5\n25\n25\n75\nshape=9u\nshape=9u\ncircle=27u\n16\n9\n23\n4\n\
             36\n36\n6\nC:circle/circle2\nB:hi\nu\nu\nu\n",
        ),
        (
            "tests/regressions/lir_class_methods.wi",
            "12\n12\n- left ops\nops:12\n30\n60\nmany\n- left pay\npay:30\n\
             - left void\nvoid:empty\nops+pay\n42\n*seal7*\n112\n24\n11\n",
        ),
        (
            "tests/regressions/lir_self_statics.wi",
            "1\n2\n2\nseat 2\n12\nseat\nrow\nclosed 2\n2\n42\n4\n3\n103\nseat 9\n",
        ),
        (
            "tests/regressions/lir_static_initializers.wi",
            "42\n-5\ntrue\n3.0\nwillow\n42\n4\n0\n3\n7\n1\n8\n43\n1\n10\n3\n5\np8\n84\n11\n",
        ),
        (
            "tests/regressions/lir_static_property_bodies.wi",
            "6\n3\n20\nbig\none\nmany\n2\n5\n0\n10\n7\n9\n10\n",
        ),
        (
            "tests/regressions/lir_stage5_cutover.wi",
            "42\nboom at line 33\ncleaned up 8\n15\nnot positive\n99\n1\n",
        ),
        (
            "tests/regressions/interface_reference_params.wi",
            "15\n20\n15\n75\n45\n5\n25\n<name!>\n6\n1\n6\n11\n18\n105\n300\n",
        ),
        (
            "example/file_io.wi",
            "saved by willow\nmissing file handled\nfalse\nsaved asynchronously\nfalse\n",
        ),
        ("example/tcp_echo.wi", "hello from Willow\n"),
        (
            "tests/regressions/lir_io.wi",
            "on disk\nfalse\ntrue\nwritten by a task\nfalse\nhello over loopback\n",
        ),
        (
            "tests/regressions/lir_namespace_aliases.wi",
            "aliased on disk\nfalse\naliased by a task\nfalse\n0\n[16, 4, 9]\ntrue\n",
        ),
        (
            "tests/regressions/lir_match_bodies.wi",
            "halt\nstep 6\nlabel x\n101\n12\nlabelled here!\n0\n33 20!50!\n\
             step(2)\nstep\nstep/9\nasync step 12\nok\nrecovered: bad input\n\
             nothing queued\ngot 21\n",
        ),
        (
            "example/return_paths.wi",
            "1\n-1\n0\n16\n12\n16\n12\n5\n21\n4\n6\n8\n-1\n40\n0\n4\n9\n18\n1\n",
        ),
        (
            "tests/regressions/lir_defer_scopes.wi",
            "leave doubled\n6\nleave positive\nleave pick\n1\nleave pick\n0\n0\n1\n2\n3\n\
             leave first_big\n3\n0\nleave inner\n1\nleave inner\n2\nleave deep\n2\n\
             0\n100\n200\n300\n2\n\
             else\nleave merged\n2\nleave merged\n1\n\
             scoped else\n70\nleave merged_scope\n2\n70\nleave merged_scope\n1\n\
             0\n10\n20\nleave merged_loop\n1\n\
             leave parse\nleave parse\nleave scaled\n30\n\
             leave parse\nleave parse\nleave scaled\nnegative\nbye\n",
        ),
        (
            "tests/regressions/lir_main_result.wi",
            "4\n70\nin range\nlevel must not be negative\n60\nnormal\ndone\n",
        ),
        (
            "tests/regressions/lir_match_suspend.wi",
            "30\n60\n0\n13\n21\n0\n21\n-1\nhello, willow\nhello, stranger\n\
             6\n0\n15\n21\n-2\n-1\n42\n0\n15\n-1\ncleanup\n12\n0\n21\n",
        ),
        (
            "example/structured_tasks.wi",
            "token cancelled\nscope complete\n30\n",
        ),
        (
            "example/channel_consumer.wi",
            "consumer 1 done\n42\nconsumer 2 done\ntrue\n",
        ),
        ("example/bounded_channel.wi", "10\n6\n100\n400\n7\n"),
        (
            "tests/regressions/channel_many_waiters.wi",
            "500500\ntrue\n1\n3\n",
        ),
        (
            "tests/regressions/task_status_frame.wi",
            "false\n42\nfalse\n42\ntrue\n0\ntrue\n0\n56\n",
        ),
        (
            "example/task_await.wi",
            "42\n42\ntick done\nhello!\n42\n100\n-5\n8\ncancelled\n\
             12\n30\nchoosing once\n200\n",
        ),
        (
            "example/async_defer.wi",
            "closed conn-1\n10\nclosed conn-100\ntrue\n",
        ),
        (
            "example/defer_cleanup.wi",
            "2\n1\nclosed db\n42\nclosed db\nread failed\n0\n0\n1\n10\nbye\n",
        ),
        (
            "example/defer_result_handling.wi",
            "ignored body\nhandled body\ncleanup failed\nblock body\nblock: cleanup failed\n",
        ),
        (
            "example/string_compare.wi",
            "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n",
        ),
        ("example/task_cancel.wi", "10\ntrue\n"),
        // fib_task(10), fib_task(15), then fib_task(20) = 6765 clamped to 1000.
        // The recursive helpers the example documents are deliberately not
        // called from its async `main` — that is the point of the example.
        ("example/task_sync_recursion.wi", "55\n610\n1000\n"),
        ("example/task_aware_imported_helper.wi", "4950\n"),
        ("example/task_fan_in.wi", "125250\n9\n900\ntrue\n11\n"),
        (
            "example/collections_display.wi",
            "[3, 1, 4, 1, 5]\n[\"ann\", \"ben\"]\n{\"ann\": 87, \"ben\": 92}\nall 5 of [3, 1, 4, 1, 5]\n",
        ),
        (
            "example/panic_format.wi",
            "5\n(3, 4)\npi ~ 3.141593\nwillow is true\n{braces} and 7\n",
        ),
        (
            "example/panic_recover_diagnostics.wi",
            concat!(
                "in-range read:\n20\n",
                "out-of-range read:\n",
                "  message: array index out of bounds: the length is 3 but the index is 9\n",
                "  file set: true\n",
                // The location of the faulting statement inside `lookup`, not
                // of the caller that invoked it.
                "  raised at line 23\n",
                "-1\n",
                "missing value:\n",
                "  message: called `Option::unwrap()` on a `None` value\n",
                "-1\n",
                "present value:\n7\n",
                "after recovery:\n  received 99\n",
            ),
        ),
        (
            "tests/regressions/panic_effect_self_dispatch.wi",
            "recovered:child hook\nafter\n",
        ),
        ("tests/regressions/panic_allocation_contracts.wi", "42\n"),
        (
            "tests/regressions/shared_ast_walk.wi",
            concat!(
                "ternary <- ternary\n",
                "binary <- binary\n",
                "array-element <- array-element\n",
                "match-arm <- match-arm\n",
                "method-argument <- method-argument\n",
                "new-argument <- new-argument\n",
                "static-argument <- static-argument\n",
                "unary-operand <- unary-operand\n",
                "nested-statement <- nested-statement\n",
                "control survived with 42\n",
                "control <- clean\n",
                "5\n",
            ),
        ),
        // One shared virtual-dispatch union feeding both the may-panic and the
        // lock-effect analyses. `recovered:` proves the
        // landing pad survived a panic that only a subclass override raises;
        // the three balances prove the locked sections still run.
        (
            "tests/regressions/shared_call_graph.wi",
            concat!(
                "11\n",
                "12\n",
                "recovered: BadStep has no amount\n",
                "after the recover\n",
                "103\n",
                "108\n",
                "110\n",
            ),
        ),
        // One effect lattice and one fixpoint behind may-panic, E2604, and
        // E0810. `no panic` proves the pure chain kept its
        // proof, `recovered: division by zero` proves a seed on `ratio`
        // propagated two hops to `guarded_average`, and `111` proves the eager
        // async call left the critical section wait-free.
        //
        // The `2 / 6 / 1 / recovered: Loud has no value` run pins the call
        // graph's lexical scope stack. `6` is the real `weigh` reached again
        // after its shadow's scope closed; the recover proves the outer
        // `sample` still dispatched on its own class, which the old flat
        // local-name map got wrong in the fail-open direction.
        (
            "tests/regressions/shared_effect_fixpoint.wi",
            concat!(
                "20\n",
                "5\n",
                "no panic\n",
                "recovered: division by zero\n",
                "after the recover\n",
                "2\n",
                "6\n",
                "1\n",
                "recovered: Loud has no value\n",
                "after the shadowed scopes\n",
                "55\n",
                "111\n",
            ),
        ),
        (
            "example/panic_recover_service.wi",
            concat!(
                "sync requests:\n",
                "  finished request 1\n200 body=42\n",
                "  finished request 2\n",
                "  recovered: invalid payload -7 in request 2\n500\n",
                "  finished request 3\n200 body=10\n",
                "async requests:\n",
                "200 body=20\n500 recovered: invalid payload -1 in request 5\n200 body=6\n",
            ),
        ),
        // Every intrinsic family the resolver owns, in source order
        // (shared compiler infrastructure, catalog item 7). A lowering that goes missing changes a
        // line here instead of failing silently.
        (
            "tests/regressions/intrinsic_methods.wi",
            concat!(
                // scalar to_string: i64, f64, bool, String
                "42 1.5\n",
                "true willow\n",
                // Array: to_string, pop, len, freeze; FrozenArray: len
                "[1, 2, 3, 4]\n4\n3\n4\n3\n",
                // Map: to_string, contains, len, get, freeze
                "{\"ann\": 87, \"ben\": 92}\ntrue\n2\n92\n3\n",
                // FrozenMap: len, contains, get
                "2\nfalse\n87\n",
                // AtomicI64: add, sub, swap return the previous value
                "5\n8\n6\n100\n",
                // AtomicBool: load, store, swap
                "false\ntrue\nfalse\n",
                // BlockingRwCell read/write, then BlockingCell get/set
                "dev\nprod\nfalse\ntrue\n",
                // Channel: recv, recv, awaited producer
                "7\n8\n2\n",
                // Task: is_cancelled, result, cancel
                "false\n10\ntrue\n",
                // CancellationToken: a child inherits cancellation downward only
                "false\ntrue\ntoken cancelled\nfalse\n",
                // TaskScope: is_cancelled, child, add, finish, then cancel
                "false\nscope complete\n30\ntrue\nscope task cancelled\n",
            ),
        ),
        ("tests/regressions/ai_source_types.wi", "7\ntrue\ndocs\n"),
        (
            "tests/regressions/callee_type_queries.wi",
            "4\n5\n15\n7\n9\n1.5\n10\n",
        ),
        ("tests/regressions/diagnostic_collections.wi", "2\nb\n"),
        (
            "tests/regressions/diagnostic_workarounds.wi",
            "9\n6\n2\n4\n7\n",
        ),
        (
            "tests/regressions/effect_precision.wi",
            "3.0\n1\neffect precision\n1\n",
        ),
        ("tests/regressions/preemption_complete.wi", "[41, 42]\n"),
        (
            "tests/regressions/effect_witness_precision.wi",
            "slowly\n1\n2\n",
        ),
        (
            "tests/regressions/freeze_inference.wi",
            "0\n0\n0\n0\n1\n7\n42\n0\n0\n",
        ),
        (
            "tests/regressions/frozen_iteration.wi",
            "1\n2\n3\n6\nmade\n4\n5\n1\n2\n3\n6\n",
        ),
        ("example/future_values.wi", "future values ok\n"),
        (
            "tests/regressions/generic_closer_equals.wi",
            "41\n42\n7\n8\n3\ntrue\n8\n",
        ),
        (
            "example/if_expressions.wi",
            "negative\nzero\npositive\n42\n",
        ),
        (
            "example/interface_extends_specialization.wi",
            "positive\ntrue\nfalse\n",
        ),
        ("example/match_arm_diagnostics.wi", "3\n7\n9\n"),
        ("tests/regressions/method_owner_cache.wi", "14\n16\n"),
        ("tests/regressions/native_stack_slots.wi", "6\n15\n820\n"),
        (
            "tests/regressions/nested_match_arm_leaves.wi",
            "11\n12\n20\n1\n2\n",
        ),
        (
            "tests/regressions/nonnegative_induction.wi",
            "5005000\n2515000\n790\n791\n792\n793\n794\n795\n796\n797\n798\n799\n800\n801\n802\n803\n804\n805\n806\n",
        ),
        (
            "tests/regressions/runtime_direct_calls.wi",
            "38890\n10000\n9999\nruntime direct calls\n",
        ),
        ("example/subclass_constructor.wi", "base:checked\n"),
        (
            "example/tuples.wi",
            "Willow\n42\none\n1\ntwo\n2\ntrue\n2.5\nnested\n7\n",
        ),
        ("example/generic_lambda_annotations.wi", "1\n2\n3\n14\n"),
        (
            "example/generic_lambda_inference.wi",
            "6\n102\nneg\n210\ntrue\n",
        ),
        ("example/generic_lambda_generic_callers.wi", "3\n2\n2\n6\n"),
        (
            "example/generic_constructor_inference.wi",
            "1\napple\nanswer\n42\n2.5\n",
        ),
        (
            "example/generic_interface_alternatives.wi",
            "(1,2) willow \n(3,4) \n10 20 30 \n",
        ),
        (
            "example/generic_bounds.wi",
            "9\npear\nv1.10\n1 4 5 \napple fig pear \nv1.9 v1.10 v2.0 \nc 3\nv0.7\n",
        ),
        (
            "example/generic_methods.wi",
            "42\n0.5\nn21\n<true>\nstatic\n3\n80\ntrue\n",
        ),
        ("example/user_generics.wi", "42\nhello\n7\nwillow\n20\n"),
        (
            "tests/regressions/module_tuple_calls/main.wi",
            "5\n5\n5\n5\n5\n5\n5\n5\n5\n5\nfive\n2.5\ntrue\n5\n5\n5\n5\n5\n5\n5\n",
        ),
        ("tests/regressions/rename_values/main.wi", "14\n7\n9\n"),
        // Examples added without a catalog entry (found by the example audit).
        (
            "tests/regressions/array_runtime_marker.wi",
            "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n",
        ),
        (
            "example/atomic_permit.wi",
            "true\nfalse\ntrue\nfalse\ntrue\nfalse\n200\n",
        ),
        (
            "example/block_arm_control_tails.wi",
            "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n",
        ),
        ("tests/regressions/channel_effect_witnesses.wi", "7\n7\n2\n"),
        ("example/channel_option_pattern.wi", "30\n"),
        ("tests/regressions/closure_effects.wi", "true\nfalse\n"),
        ("example/closure_field_binding.wi", "10\n21\n"),
        ("example/const_array_alternative.wi", "alpha\nbeta\n"),
        (
            "tests/regressions/gc_allocation_counters.wi",
            "true\ntrue\ntrue\ntrue\ntrue\n",
        ),
        ("tests/regressions/generic_diagnostics.wi", "42\nok\n"),
        (
            "tests/regressions/match_import_diagnostics.wi",
            "7\n42\n2.5\n",
        ),
        (
            "tests/regressions/parallel_context_bridge.wi",
            "4294967297\n-4294967297\n9223372036854775807\n-9223372036854775807\n0\n",
        ),
        ("example/result_void.wi", "validated\nunfinished\n"),
        ("tests/regressions/revision_nested_lambdas.wi", "42\n"),
        ("example/self_capture.wi", "11\n12\n42\n51\n"),
        (
            "tests/regressions/module_downcast_payload/main.wi",
            "2\n2\n2\n",
        ),
        (
            "tests/regressions/impact_override_family/src/main.wi",
            "3\n",
        ),
        (
            "tests/regressions/closure_impact/src/main.wi",
            "false\nfalse\ntrue\n",
        ),
        (
            "tests/regressions/lock_project_methods/src/main.wi",
            "1\n7\n",
        ),
        (
            "tests/regressions/semantic_cli_minor/src/main.wi",
            "1\n1\n2\n",
        ),
        (
            "tests/regressions/sync_field_identity/src/main.wi",
            "7\n8000\n16000\n24000\n",
        ),
        ("tests/regressions/async_compute_quantum.wi", "213177131\n"),
        ("tests/regressions/default_body_fanout.wi", "792\n"),
        (
            "tests/regressions/cleanup_cfg.wi",
            "0\n1\n90\n-1\n0\n1\n90\n1\nrecovered\nresumed\n",
        ),
        ("tests/regressions/semantic_facts/main.wi", "42\n"),
        (
            "tests/regressions/semantic_facts/references.wi",
            "1\n2\n9\n9\n",
        ),
        (
            "tests/regressions/array_card_remembering.wi",
            "true\ntrue\n-4030\ntrue\n-4000\n9096\n8383500\n8033426\n",
        ),
        ("example/async_task_values.wi", "42\n"),
        ("tests/regressions/builtin_callee_type_queries.wi", "1a b\n"),
        ("example/contextual_new.wi", "3\n3\n3\n3\n"),
        ("example/contract_comparison.wi", "7\n"),
        ("example/contract_repair.wi", "0\n7\n"),
        ("tests/regressions/effect_contract_dispatch.wi", "42\n"),
        ("example/effect_contracts.wi", "42\n"),
        ("example/positive_effect_bounds.wi", "42\n7\n"),
        ("tests/regressions/effect_inventory_editor/m2.wi", "ok\n"),
        ("example/effect_states.wi", "7\n"),
        (
            "tests/regressions/imported_enum_stack.wi",
            "2\nsaved\n42\ntrue\n",
        ),
        ("tests/regressions/inherited_method_effects.wi", "1\n"),
        (
            "example/integer_division.wi",
            "-3\n-1\n-3\n1\ninteger overflow: `i64::MIN / -1`\ninteger overflow: `i64::MIN % -1`\nafter\n",
        ),
        ("tests/regressions/lock_await_effects.wi", "3\n"),
        ("example/math_helpers.wi", "math helpers ok\n"),
        ("example/math_transcendental.wi", "math transcendental ok\n"),
        ("example/numeric_conversions.wi", "4.5\n-4\n"),
        (
            "tests/regressions/open_method_effect_queries.wi",
            "3\n2\n3\n",
        ),
        (
            "example/option_method_handling.wi",
            "true\n6\nfallback\nWILLOW\n",
        ),
        ("example/pure_functions.wi", "30\n"),
        (
            "tests/regressions/reachable_generic_methods.wi",
            "42\nhello\n0\n",
        ),
        ("example/rename_semantic_verification.wi", "5\n"),
        (
            "tests/regressions/runtime_contracts.wi",
            "90\ncontract violation: requires\nrecovered\n",
        ),
        ("example/select_arm_blocks.wi", "7\n7\n"),
        ("example/semantic_edit_preview.wi", "42\n"),
        ("example/semantic_verification.wi", "42\n"),
        ("example/static_verification.wi", "9\n-3\n-1\n"),
        ("example/string_effect_queries.wi", "198\n"),
        (
            "example/string_transforms.wi",
            "true\ntwo two\ntrue\ntrue\nwillow É日本\nWILLOW é日本\n|é|😀|\n",
        ),
        ("example/verified_loops.wi", "0\n0\n7\n"),
        ("example/builtin_allocation_paths.wi", "2\n121\n"),
        ("example/effect_evidence_consistency.wi", "3\n3\n3\n7\n"),
        ("example/higher_order_effects.wi", "14.0\n28.0\n"),
        ("example/inherited_field_selectors.wi", "7\n9\n"),
        ("example/inherited_selectors.wi", "true\nfalse\n1\n2\n"),
        (
            "example/parallel_extended.wi",
            "7\n7\n7\n7\n1\n2\n3\n4\n9\n2\n5\n6\n7\n7\n7\n7\n7\n7\n[9]\n",
        ),
        ("example/rename_member_namespaces.wi", "3\n4\n5\n"),
        ("example/rename_nominal_types.wi", "10\n"),
        ("example/renamed_owner_selectors.wi", "7\n9\n"),
        ("example/semantic_ambiguity.wi", "1\n2\n"),
        (
            "example/semantic_static_methods.wi",
            "1\n4\n2\n2\n3\n3\n5\n7\n6\n",
        ),
        ("example/storage_diagnostics.wi", "42\n"),
        ("example/task_loan_sending.wi", "6\n1\n"),
        ("example/task_void_types.wi", "done\n"),
        ("example/verified_tasks.wi", "42\n42\n"),
    ]
}

// Each project example lists the directories its run needs (the project and
// any path dependencies), copied with their layout under `example/` intact.
type ProjectExampleCase = (
    &'static [&'static str],
    &'static str,
    &'static str,
    &'static str,
);

fn runnable_project_example_cases() -> &'static [ProjectExampleCase] {
    &[
        (
            &["example/current_revision_dispatch"],
            "example/current_revision_dispatch",
            "example/current_revision_dispatch/src/main.wi",
            "2\n",
        ),
        (
            &["example/recursive_dispatch"],
            "example/recursive_dispatch",
            "example/recursive_dispatch/src/main.wi",
            "4\n",
        ),
        (
            &["example/foreign_interface_effects"],
            "example/foreign_interface_effects",
            "example/foreign_interface_effects/src/main.wi",
            "7\n",
        ),
        (
            &["example/imported_callback_storage"],
            "example/imported_callback_storage",
            "example/imported_callback_storage/src/main.wi",
            "7\n",
        ),
        (
            &["example/package_paths"],
            "example/package_paths/app",
            "example/package_paths/app/src/main.wi",
            "11\n22\n11\n1\n13\n",
        ),
        (
            &["example/package_maintenance", "example/package_paths"],
            "example/package_maintenance",
            "example/package_maintenance/src/main.wi",
            "11\n",
        ),
    ]
}

// Rust bridge examples are kept separate so focused offline bridge tests can
// use their existing path dependencies without pretending to test crates.io.
fn runnable_rust_project_example_cases() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            "example/rust_api_discovery",
            "example/rust_api_discovery/src/main.wi",
            "42\n",
        ),
        (
            "example/rust_api_proposals",
            "example/rust_api_proposals/src/main.wi",
            "42\nproposal!\n6\n3\n42\n",
        ),
        (
            "example/rust_sandbox",
            "example/rust_sandbox/src/main.wi",
            "42\n",
        ),
        (
            "example/rust_enum",
            "example/rust_enum/src/main.wi",
            "missing\nhello\nmissing\n42\nerror\n1\nmarker\nnamed unit\n",
        ),
        (
            "example/rust_owned_record",
            "example/rust_owned_record/src/main.wi",
            "40\n41\n42\n40\n41\n42\n",
        ),
        (
            "example/rust_handles",
            "example/rust_handles/src/main.wi",
            "42\n42\n1\n7\n2\n",
        ),
        (
            "example/rust_blocking_pool",
            "example/rust_blocking_pool/src/main.wi",
            "42\n42\n",
        ),
        (
            "example/rust_foreign_region",
            "example/rust_foreign_region/src/main.wi",
            "42\nunknown input survives\n42\nblocking input survives\n",
        ),
        (
            "example/rust_interop_queries",
            "example/rust_interop_queries/src/main.wi",
            "true\n",
        ),
        ("example/rust_lock", "example/rust_lock/src/main.wi", "42\n"),
        (
            "example/rust_async_pull",
            "example/rust_async_pull/src/main.wi",
            "handled request-0\nhandled request-1\nhandled request-2\n",
        ),
        (
            "example/rust_record_bridge",
            "example/rust_record_bridge/src/main.wi",
            // 22 round-trip checks, as in widened_bridge_values_roundtrip.
            "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n",
        ),
        (
            "example/rust_task_bridge",
            "example/rust_task_bridge/src/main.wi",
            "true\nfalse\n",
        ),
        (
            "example/rust_opaque_bridge",
            "example/rust_opaque_bridge/src/main.wi",
            "true\nfalse\n",
        ),
        (
            "example/rust_assume",
            "example/rust_assume/src/main.wi",
            "42\n42\n",
        ),
        (
            "example/rust_modules",
            "example/rust_modules/src/main.wi",
            "true\ntrue\nWillow\n",
        ),
        (
            "example/rust_regex",
            "example/rust_regex/src/main.wi",
            "true\nErr\ntrue\n",
        ),
        (
            "example/rust_scalar_bridge",
            "example/rust_scalar_bridge/src/main.wi",
            "42\n",
        ),
        (
            "example/rust_value_bridge",
            "example/rust_value_bridge/src/main.wi",
            // 25 bridge round-trip checks.
            "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n",
        ),
    ]
}

fn run_rust_project_examples() {
    for &(project, _, expected) in runnable_rust_project_example_cases() {
        let copy = PathBuf::from(temp_path(format!(
            "willow_rust_example_{}",
            unique_test_id()
        )));
        let project_dir = Path::new(project);
        let project_copy = copy.join(project_dir.file_name().unwrap());
        copy_dir(project_dir, &project_copy);
        // Reviewed Rust examples bind their approval to these resolved inputs.
        // They are shipped fixtures, unlike generated build/cache directories.
        if project_dir.join("rust-review.toml").is_file() {
            for lock in ["project.lock", ".willow/rust/Cargo.lock"] {
                let destination = project_copy.join(lock);
                fs::create_dir_all(destination.parent().unwrap()).unwrap();
                fs::copy(project_dir.join(lock), destination).unwrap();
            }
        }
        // Relative `path = "..."` Rust dependencies (for example a sibling
        // example's native crate) keep the same layout beside the copy.
        let manifest = fs::read_to_string(project_dir.join("project.toml")).unwrap();
        for dependency in manifest
            .split("path = \"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .filter(|path| path.starts_with(".."))
        {
            copy_dir(
                &project_dir.join(dependency),
                &project_copy.join(dependency),
            );
        }
        // Capture diagnostics: missing cargo/rustc and unavailable registry
        // access must fail explicitly, never silently skip the example.
        let original_home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .expect("Rust example audit requires a home directory");
        let home = copy.join("home");
        fs::create_dir_all(&home).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("WILLOW_HOME", home.join(".willow"))
            .env(
                "RUSTUP_HOME",
                std::env::var_os("RUSTUP_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(&original_home).join(".rustup")),
            )
            .env(
                "CARGO_HOME",
                std::env::var_os("CARGO_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(&original_home).join(".cargo")),
            )
            .arg("run")
            .arg(&project_copy)
            .test_output();
        let _ = fs::remove_dir_all(&copy);
        let output = output.expect("failed to launch Willow for Rust example audit");
        assert!(
            output.status.success(),
            "{project}: Rust example audit FAILED (requires cargo, rustc, native linker, and crates.io access or a populated Cargo cache):\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{project}"
        );
    }
}

#[test]
fn test_rust_regex_project_example() {
    run_rust_project_examples();
}

#[test]
fn test_package_paths_project_example() {
    for &(dirs, project, _, expected) in runnable_project_example_cases() {
        // Run from a copy of the project and its path dependencies so the
        // generated project.lock never lands in the tree.
        let copy = PathBuf::from(temp_path(format!(
            "willow_project_example_{}",
            unique_test_id()
        )));
        for dir in dirs {
            copy_dir(Path::new(dir), &copy.join(dir));
        }
        let copied_project = copy.join(project);
        let project = Path::new(project);
        let (out, ok) = compile_file_and_run(copied_project.to_str().unwrap());
        let _ = fs::remove_dir_all(&copy);
        assert!(ok, "{} failed", project.display());
        assert_eq!(out, expected);
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        // Skip build state a local run may have left in an example.
        if matches!(
            entry.file_name().to_str(),
            Some(".willow" | "target" | "project.lock")
        ) {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn prepare_native_library_example(shared: bool) -> PathBuf {
    let copy = PathBuf::from(temp_path(format!(
        "willow_native_example_{}",
        unique_test_id()
    )));
    let mut prepare = Command::new(if cfg!(windows) { "python" } else { "python3" });
    prepare.arg("example/native_library/prepare.py").arg(&copy);
    if shared {
        prepare.arg("--shared");
    }
    #[cfg(all(windows, target_env = "msvc"))]
    {
        let compiler = cc::windows_registry::find_tool(&target_lexicon::HOST.to_string(), "cl.exe")
            .expect("native example requires MSVC");
        prepare.env("CC", compiler.path());
        for (key, value) in compiler.get_envs() {
            prepare.env(key, value);
        }
    }
    let output = prepare
        .test_output()
        .expect("native example requires Python and a C toolchain");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    copy
}

fn run_native_library_example() {
    for shared in [false, true] {
        let copy = prepare_native_library_example(shared);
        for frozen in [false, true] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
            command.arg("run").arg(&copy);
            if frozen {
                command.arg("--frozen");
            }
            let output = command.test_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
        }
        fs::remove_dir_all(copy).unwrap();
    }
}

#[test]
fn test_native_library_project_example() {
    run_native_library_example();
}

#[test]
fn test_native_shared_library_distribution_and_negotiation() {
    let project = prepare_native_library_example(true);
    // Two aliases share a source. Validate it once; publish distinct policy
    // names in dependency-first order, without flattening the native graph.
    let manifest_path = project.join("project.toml");
    let manifest = willow_compiler::project::ProjectManifest::load(&manifest_path).unwrap();
    let mut native = manifest.native.unwrap();
    let mut support = native.libraries["addition"].clone();
    support.name = "support".into();
    let target = target_lexicon::HOST.to_string();
    let loader = support
        .targets
        .get_mut(&target)
        .unwrap()
        .loader
        .as_mut()
        .unwrap();
    loader.distribution_name = format!("support-{}", loader.distribution_name);
    native
        .libraries
        .get_mut("addition")
        .unwrap()
        .dependencies
        .push("support".into());
    native.libraries.insert("support".into(), support);
    let plan =
        willow_compiler::toolchain::native::resolve(&project, &native, &target, true).unwrap();
    assert_eq!(plan.work.payloads, 1);
    assert_eq!(
        plan.shared
            .iter()
            .map(|a| a.library.name.as_str())
            .collect::<Vec<_>>(),
        ["support", "addition"]
    );
    let mut document: toml::Table =
        toml::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    document.insert("native".into(), toml::Value::try_from(native).unwrap());
    fs::write(&manifest_path, toml::to_string(&document).unwrap()).unwrap();
    let output = project.join(if cfg!(windows) { "app.exe" } else { "app" });
    let build = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("build")
        .arg(&project)
        .arg("-o")
        .arg(&output)
        .test_output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let relocated = project.join("relocated");
    fs::create_dir(&relocated).unwrap();
    let executable = relocated.join(output.file_name().unwrap());
    fs::copy(&output, &executable).unwrap();
    let distribution = willow_abi::native::directory(&executable).unwrap();
    copy_dir(
        &willow_abi::native::directory(&output).unwrap(),
        &distribution,
    );
    // Prove loading uses the copied distribution, not source/build paths.
    fs::remove_dir_all(project.join("artifacts")).unwrap();
    let run = || {
        Command::new(&executable)
            .current_dir(&relocated)
            .test_output()
            .unwrap()
    };
    let success = run();
    assert!(
        success.status.success(),
        "{}",
        String::from_utf8_lossy(&success.stderr)
    );
    assert_eq!(success.stdout, b"42\n");
    let policy_path = distribution.join(willow_abi::native::POLICY_FILE);
    let original = fs::read(&policy_path).unwrap();
    let policy: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let index = policy["libraries"]
        .as_array()
        .unwrap()
        .iter()
        .position(|l| l["name"] == "addition")
        .unwrap();
    for (field, value, expected) in [
        ("version", serde_json::json!(2), "native_abi_mismatch"),
        (
            "abi-symbol",
            serde_json::json!("absent_negotiation"),
            "native_symbol_missing",
        ),
        (
            "symbols",
            serde_json::json!(["absent_export"]),
            "native_symbol_missing",
        ),
        (
            "symbols",
            serde_json::json!(["native_negotiate"]),
            "native_symbol_not_permitted",
        ),
    ] {
        let mut changed = policy.clone();
        changed["libraries"][index]["policy"][field] = value;
        fs::write(&policy_path, serde_json::to_vec(&changed).unwrap()).unwrap();
        let failure = run();
        assert!(!failure.status.success());
        assert!(
            String::from_utf8_lossy(&failure.stderr).contains(expected),
            "{}",
            String::from_utf8_lossy(&failure.stderr)
        );
    }
    let mut changed = policy.clone();
    changed["libraries"][index]["name"] = serde_json::json!("different");
    fs::write(&policy_path, serde_json::to_vec(&changed).unwrap()).unwrap();
    let failure = run();
    assert!(String::from_utf8_lossy(&failure.stderr).contains("native_symbol_not_permitted"));
    fs::write(&policy_path, &original).unwrap();
    let payload = distribution.join(
        policy["libraries"][index]["policy"]["distribution-name"]
            .as_str()
            .unwrap(),
    );
    fs::write(payload, b"tampered library").unwrap();
    let failure = run();
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("native_digest_mismatch"));
    fs::remove_dir_all(project).unwrap();
}

#[test]
fn recent_runnable_examples_preserve_output() {
    for path in [
        "example/array_bulk_init.wi",
        "example/async_fault_location.wi",
        "example/channel_handoff.wi",
        "example/channel_ownership_cycle.wi",
        "example/compiler_identity_tables.wi",
        "example/empty_array_inference.wi",
        "example/incremental_syntax.wi",
        "example/output_identity.wi",
        "example/parallel_private_regions.wi",
        "example/source_encoding.wi",
        "example/typed_symbol_markers.wi",
        "example/unconditional_recursion.wi",
        "example/unicode_literals.wi",
        "tests/regressions/parallel_suggestions.wi",
    ] {
        let (_, expected) = runnable_example_cases()
            .iter()
            .find(|(name, _)| *name == path)
            .unwrap();
        let (out, ok) = compile_file_and_run(path);
        assert!(ok, "{path}: {out}");
        assert_eq!(out, *expected, "{path}");
    }
}

#[test]
fn interface_sync_example_preserves_output() {
    let path = "example/interface_synchronization.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(name, _)| *name == path)
        .unwrap();
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path}: {out}");
    assert_eq!(out, *expected, "{path}");
}

#[test]
fn generic_methods_example_preserves_output() {
    let path = "example/generic_methods.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(name, _)| *name == path)
        .unwrap();
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path}: {out}");
    assert_eq!(out, *expected, "{path}");
}

#[test]
fn test_runnable_example_catalog_is_complete() {
    let mut expected_paths = runnable_example_cases()
        .iter()
        .map(|(path, _)| path.to_string())
        .chain(
            runnable_project_example_cases()
                .iter()
                .map(|(_, _, entry, _)| entry.to_string()),
        )
        .chain(
            runnable_rust_project_example_cases()
                .iter()
                .map(|(_, entry, _)| entry.to_string()),
        )
        .collect::<Vec<_>>();
    expected_paths.push("example/native_library/src/main.wi".into());
    // Prepared by their own script; tests/native_adapters.rs asserts their output.
    expected_paths.push("example/native_adapters/c/src/main.wi".into());
    expected_paths.push("example/native_adapters/cpp/src/main.wi".into());
    expected_paths.sort();
    let actual_paths = collect_runnable_example_entries();
    assert_eq!(
        actual_paths, expected_paths,
        "every runnable non-future example entrypoint should have an output assertion"
    );
}

#[test]
fn test_concurrency_and_contract_example_catalog_entries() {
    let mut remaining: std::collections::HashSet<_> = [
        "example/channel_closed_send.wi",
        "example/channel_wait_protocol.wi",
        "example/concurrency_core.wi",
        "example/select_sync_handoff.wi",
        "example/semantic_default_effects.wi",
        "example/shareable_captures.wi",
        "example/static_task_sharing.wi",
        "example/verified_strings.wi",
    ]
    .into_iter()
    .collect();
    for &(path, expected) in runnable_example_cases() {
        if remaining.remove(path) {
            let (out, ok) = compile_file_and_run(path);
            assert!(ok, "{path} failed to compile or run: {out}");
            assert_eq!(out, expected, "{path} output mismatch");
        }
    }
    assert!(
        remaining.is_empty(),
        "missing catalog entries: {remaining:?}"
    );
}

#[test]
fn test_async_array_push_churn_stays_young() {
    let path = "tests/regressions/async_array_push_churn.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_string_concat_fusion_example() {
    let path = "tests/regressions/string_concat_fusion.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_additional_example_catalog_entries() {
    for path in [
        "example/constant_tables.wi",
        "example/incremental_build.wi",
        "example/standalone_blocks.wi",
        "example/verify_edit_callers.wi",
        "example/verify_edit_locations.wi",
    ] {
        let (_, expected) = runnable_example_cases()
            .iter()
            .find(|(entry, _)| *entry == path)
            .expect("example must be cataloged");
        let (out, ok) = compile_file_and_run(path);
        assert!(ok, "{path} failed to compile or run: {out}");
        assert_eq!(out, *expected, "{path} output mismatch");
    }
}

#[test]
fn test_character_example_catalog_entries() {
    for path in [
        "example/board_coordinates.wi",
        "example/std_function_values.wi",
        "example/string_builder.wi",
    ] {
        let (_, expected) = runnable_example_cases()
            .iter()
            .find(|(entry, _)| *entry == path)
            .expect("example must be cataloged");
        let (out, ok) = compile_file_and_run(path);
        assert!(ok, "{path} failed to compile or run: {out}");
        assert_eq!(out, *expected, "{path} output mismatch");
    }
}

#[test]
fn test_std_named_module_example() {
    let path = "example/std_named_module/main.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_nested_patterns_example() {
    let path = "example/nested_patterns.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_method_naming_example() {
    let path = "example/method_naming.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_string_find_example() {
    let path = "example/string_find.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_string_methods_example() {
    let path = "example/string_methods.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_builtin_method_surface_example() {
    let path = "example/builtin_method_surface.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_contextual_ctor_args_example() {
    let path = "example/contextual_ctor_args.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_f64_exponent_display_example() {
    let path = "example/f64_exponent_display.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run: {out}");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_float_exponents_example() {
    let path = "example/float_exponents.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_compound_and_multiline_example() {
    let path = "example/compound_and_multiline.wi";
    let (_, expected) = runnable_example_cases()
        .iter()
        .find(|(entry, _)| *entry == path)
        .expect("example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected, "{path} output mismatch");
}

#[test]
fn test_pure_imported_interface_scope_example() {
    let (out, ok) = compile_file_and_run("tests/regressions/semantic_scope/main.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "19\n");
}

#[test]
fn test_semantic_constructor_selectors_example() {
    let (out, ok) = compile_file_and_run("example/semantic_constructor_selectors.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "5\n5\n");
}

#[test]
fn test_added_runnable_catalog_entries() {
    for path in [
        "example/builtin_constructors.wi",
        "example/map_nested_insertion.wi",
        "example/output_effects.wi",
        "example/parallel_map_suggestions.wi",
        "example/task_stack_size.wi",
        "example/verified_heap_frames.wi",
        "example/verified_lock_invariants.wi",
    ] {
        let (_, expected) = runnable_example_cases()
            .iter()
            .find(|(entry, _)| *entry == path)
            .unwrap();
        let (out, ok) = compile_file_and_run(path);
        assert!(ok, "{path}: {out}");
        assert_eq!(out, *expected, "{path}");
    }
}

#[test]
fn test_recent_cli_and_language_examples() {
    for path in [
        "tests/regressions/language_gaps/main.wi",
        "example/semantic_cli/src/main.wi",
        "example/semantic_cli_diagnostics.wi",
        "tests/regressions/contextual_interface_arrays.wi",
        "example/contextual_interface_values.wi",
        "example/match_loop_exit_arms.wi",
        "tests/regressions/open_prefixed_names.wi",
        "example/semantic_contract_queries.wi",
        "tests/regressions/semantic_scope/main.wi",
        "example/semantic_local_lock_queries.wi",
        "example/semantic_cli_local_selectors.wi",
    ] {
        let (_, expected) = runnable_example_cases()
            .iter()
            .find(|(entry, _)| *entry == path)
            .expect("example must be cataloged");
        let (out, ok) = compile_file_and_run(path);
        assert!(ok, "{path} failed to compile or run");
        assert_eq!(out, *expected, "{path} output mismatch");
    }
}

#[test]
fn test_panic_allocation_contracts_example() {
    let (path, expected) = runnable_example_cases()
        .iter()
        .find(|(path, _)| *path == "tests/regressions/panic_allocation_contracts.wi")
        .expect("panic allocation contracts example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected);
}

#[test]
fn test_lock_effect_targets_example() {
    let (path, expected) = runnable_example_cases()
        .iter()
        .find(|(path, _)| *path == "example/lock_effect_targets.wi")
        .expect("lock effect targets example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected);
}

#[test]
fn test_array_push_growth_example() {
    let (path, expected) = runnable_example_cases()
        .iter()
        .find(|(path, _)| *path == "tests/regressions/array_push_growth.wi")
        .expect("array push growth example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected);
}

#[test]
fn test_array_fast_paths_example() {
    let (path, expected) = runnable_example_cases()
        .iter()
        .find(|(path, _)| *path == "tests/regressions/array_fast_paths.wi")
        .expect("array fast paths example must be cataloged");
    let (out, ok) = compile_file_and_run(path);
    assert!(ok, "{path} failed to compile or run");
    assert_eq!(out, *expected);
}

#[test]
fn test_defer_documentation_examples() {
    for path in [
        "example/defer_cleanup.wi",
        "example/defer_panic_termination.wi",
        "example/panic_recover_service.wi",
        "example/panic_format.wi",
    ] {
        let (_, expected) = runnable_example_cases()
            .iter()
            .find(|(entry, _)| *entry == path)
            .expect("defer documentation example must be cataloged");
        let (out, ok) = compile_file_and_run(path);
        assert!(ok, "{path}: {out}");
        assert_eq!(out, *expected, "{path}");
    }
}

#[test]
fn test_constructor_flow_example() {
    let (out, ok) = compile_file_and_run("example/constructor_flow.wi");
    assert!(ok, "constructor flow example failed to compile or run");
    assert_eq!(out, "zero\n0\none\n1\nmany\n2\n");
}

#[test]
fn test_runnable_example_files_compile_and_run() {
    check::run_official_example_checks();
    run_rust_project_examples();
    run_native_library_example();
    for &(path, expected) in runnable_example_cases() {
        let (out, ok) = if matches!(
            path,
            "tests/regressions/lir_self_statics.wi"
                | "tests/regressions/gc_barrier_variants.wi"
                | "example/typed_symbol_markers.wi"
        ) {
            // `static mut` state with task execution requires one worker.
            let source = fs::read_to_string(path).unwrap();
            compile_and_run_with_env(&source, &[("WILLOW_WORKERS", "1")])
        } else if path == "example/spawn_distribution.wi" {
            compile_and_run_with_program_args(&fs::read_to_string(path).unwrap(), &["8"])
        } else {
            compile_file_and_run(path)
        };
        assert!(ok, "{path} failed to compile or run: {out}");
        if path == "example/concurrent_counts.wi" {
            let lines = out.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), 31, "{path} output mismatch: {out}");
            assert_eq!(lines[30], "1", "{path} must print the awaited result last");
            for task in 1..=3 {
                let mut previous = None;
                for count in 1..=10 {
                    let value = (task * 100 + count).to_string();
                    let at = lines[..30]
                        .iter()
                        .position(|line| *line == value)
                        .unwrap_or_else(|| panic!("{path} missing {value}: {out}"));
                    if let Some(previous) = previous {
                        assert!(previous < at, "{path} reordered task {task}: {out}");
                    }
                    previous = Some(at);
                }
            }
        } else if path == "example/task_sharing.wi" {
            let lines = out.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), 3, "{path} output mismatch: {out}");
            assert_eq!(lines[0], "6", "{path} lost an atomic increment: {out}");
            assert!(
                matches!(&lines[1..], ["1", "2"] | ["2", "1"]),
                "{path} channel results mismatch: {out}"
            );
        } else if path == "example/coop_select.wi" {
            // Independent producers can become runnable together; select is
            // allowed to consume either ready channel first.
            assert!(
                matches!(out.as_str(), "100\n200\n300\n" | "200\n100\n300\n"),
                "{path} channel values or final sum mismatch: {out}"
            );
        } else if path == "example/async_sleep_ordering.wi" {
            // Deadline promotion does not order execution on parallel workers.
            let lines = out.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), 6, "{path} output mismatch: {out}");
            assert_eq!(&lines[3..], &["6", "true", "210"], "{path}: {out}");
            let mut workers = lines[..3].to_vec();
            workers.sort_unstable();
            assert_eq!(workers, ["1", "2", "3"], "{path}: {out}");
        } else if path == "example/async_yield.wi" {
            let lines = out.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), 5, "{path} output mismatch: {out}");
            assert_eq!(lines[4], "3", "{path} must print the awaited sum last");
            for (start, finish) in [("1", "11"), ("2", "12")] {
                let start_at = lines[..4].iter().position(|line| *line == start).unwrap();
                let finish_at = lines[..4].iter().position(|line| *line == finish).unwrap();
                assert!(start_at < finish_at, "{path} reordered task {start}: {out}");
            }
        } else {
            assert_eq!(out, expected, "{path} output mismatch");
        }
    }
}

#[test]
fn test_future_examples_are_documented_not_compiled() {
    let future_examples = collect_wi_files("example/future");
    assert!(
        future_examples.len() >= 8,
        "future example catalog should stay broad"
    );

    for path in future_examples {
        let source = fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!("failed to read future example {path}: {err}");
        });

        assert!(
            source.contains("// status: future"),
            "{path} must be marked as a future example"
        );
        assert!(
            source.contains("// feature:"),
            "{path} must name the language feature it documents"
        );
    }
}

#[test]
fn test_future_example_catalog_covers_planned_features() {
    let combined = collect_wi_files("example/future")
        .iter()
        .map(|path| fs::read_to_string(path).unwrap())
        .collect::<Vec<_>>()
        .join("\n");

    // `enum`/`match` graduated from future/ when statement-position match
    // shipped (statement-position matching, example/pattern_matching.wi).
    let required_fragments = ["import ", "class ", "extends ", "String", "[i64]", "for "];

    for fragment in required_fragments {
        assert!(
            combined.contains(fragment),
            "future examples should cover `{fragment}`"
        );
    }
}

#[test]
fn test_future_example_catalog_covers_constructor_init_diagnostics() {
    let source = fs::read_to_string("example/future/diagnostic_constructor_init_rules.wi")
        .expect("missing constructor init diagnostic example");
    assert!(source.contains("// status: future"));
    assert!(source.contains("// feature: constructor init diagnostics"));
    assert!(source.contains("static init(self)"));
    assert!(source.contains("fn init(self)"));
    assert!(source.contains("static fn init()"));
}

#[test]
fn test_future_private_member_diagnostic_example_reports_only_privacy_error() {
    let stderr = compile_file_error_stderr("example/future/diagnostic_private_member.wi");
    assert!(stderr.contains("error[E0402]"), "{stderr}");
    assert!(
        stderr.contains("field `balance` of class `Account` is private"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("error[E0835]"),
        "future diagnostic example should not include stale static-call error:\n{stderr}"
    );
}

#[test]
fn test_exponentiation_example_has_both_numeric_forms() {
    let source = fs::read_to_string("example/exponentiation.wi")
        .expect("missing runnable exponentiation example");
    assert!(source.contains("float_power(2.0, 0.5)"));
    assert!(source.contains("powf(16.0, 0.5)"));
}

/// Stage 5 graduates the RwLock forms to a runnable root example and removes
/// the old future/gate contract.
#[test]
fn test_scheduler_aware_rwlock_example_has_both_modes() {
    let source = fs::read_to_string("example/scheduler_aware_rwlock.wi")
        .expect("missing scheduler-aware rwlock example");
    assert!(source.contains("lock read settings as value"));
    assert!(source.contains("lock write settings as mut value"));
    assert!(source.contains("add_many(counter, 250)"));
    assert!(source.contains("gc_collect()"));
}

#[test]
fn test_example_readme_explains_runnable_and_future_examples() {
    let readme = fs::read_to_string("example/README.md").expect("missing example README");

    assert!(readme.contains("Root `*.wi` files"));
    assert!(readme.contains("future/**/*.wi"));
    assert!(readme.contains("// status: future"));
}

#[test]
fn test_release_example_build_runs() {
    let (out, ok) = compile_file_and_run_with_args("example/functions.wi", &["--release"]);
    assert!(ok, "release compilation failed");
    assert_eq!(out, "25\ntrue\n");
}

#[test]
fn test_diagnostic_recovery_example() {
    let (out, ok) = compile_file_and_run("example/diagnostic_recovery.wi");
    assert!(ok);
    assert_eq!(out, "3\n");
}

#[test]
fn test_async_capture_diagnostics_example() {
    let (out, ok) = compile_file_and_run("example/async_capture_diagnostics.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "3\n42\n");
}

#[test]
fn test_immediate_await_capture_example() {
    let source = fs::read_to_string("example/immediate_await_capture.wi").unwrap();
    for workers in ["1", "4"] {
        let (out, ok) = compile_and_run_with_env(&source, &[("WILLOW_WORKERS", workers)]);
        assert!(ok, "workers={workers}: {out}");
        assert_eq!(out, "3\n2\n3\n2\n", "workers={workers}");
    }
}

#[test]
fn test_integral_float_display_examples() {
    for &(path, expected) in runnable_example_cases() {
        if matches!(
            path,
            "example/f64_integral_display.wi"
                | "tests/regressions/closed_world_dispatch.wi"
                | "tests/regressions/guarded_fn_values.wi"
                | "example/arithmetic.wi"
                | "example/map_float_keys.wi"
                | "example/f64_exponent_display.wi"
                | "example/floats.wi"
                | "example/float_exponents.wi"
                | "example/enum_match.wi"
                | "example/constants/main.wi"
                | "tests/regressions/reference_args_control_flow.wi"
                | "tests/regressions/rust_runtime_smoke.wi"
                | "example/types.wi"
                | "tests/regressions/lir_closures.wi"
                | "tests/regressions/lir_static_initializers.wi"
                | "tests/regressions/effect_precision.wi"
                | "example/exponentiation.wi"
                | "tests/regressions/lir_enum_match.wi"
        ) {
            let (out, ok) = compile_file_and_run(path);
            assert!(ok, "{path}: {out}");
            assert_eq!(out, expected, "{path}");
        }
    }
}

#[test]
fn test_repaired_example_catalog_entries() {
    for &(path, expected) in runnable_example_cases() {
        if matches!(
            path,
            "tests/regressions/reference_roles.wi"
                | "example/overview.wi"
                | "example/async_capture_diagnostics.wi"
                | "tests/regressions/assignment_target_types.wi"
                | "tests/regressions/effect_explanations.wi"
                | "example/void_tasks_frozen_iteration.wi"
                | "tests/regressions/shared_cancellation_cleanup.wi"
        ) {
            let (out, ok) = compile_file_and_run(path);
            assert!(ok, "{path}: {out}");
            assert_eq!(out, expected, "{path}");
        }
    }
}

#[test]
fn test_october_ci_catalog_additions() {
    for &(path, expected) in runnable_example_cases() {
        if matches!(
            path,
            "tests/regressions/assignable_representations.wi"
                | "tests/regressions/canonical_identity.wi"
                | "tests/regressions/imported_interface_default.wi"
                | "tests/regressions/imported_generic_interface_default.wi"
                | "tests/regressions/interface_default_receiver_names.wi"
                | "tests/regressions/interface_default_receiver_signatures.wi"
                | "tests/regressions/interface_qualified_self_reference.wi"
                | "tests/regressions/interface_default_self_signature.wi"
                | "tests/regressions/generic_interface_default_self.wi"
                | "tests/regressions/generic_class_self.wi"
                | "tests/regressions/lock_imported_effects/main.wi"
                | "tests/regressions/module_generic_members/main.wi"
                | "example/semantic_generic_queries.wi"
                | "example/semantic_generic_closure_calls.wi"
                | "tests/regressions/task_frame_lifetime.wi"
        ) {
            let (out, ok) = compile_file_and_run(path);
            assert!(ok, "{path}: {out}");
            assert_eq!(out, expected, "{path}");
        }
    }
}

#[test]
fn test_parse_cascade_recovery_example() {
    let (output, ok) = compile_file_and_run("example/parse_cascade_recovery.wi");
    assert!(ok);
    assert_eq!(output, "7\n");
}

#[test]
fn test_task_completion_regression_examples() {
    for path in [
        "tests/regressions/async_frame_reclaim.wi",
        "tests/regressions/intrinsic_methods.wi",
    ] {
        let expected = runnable_example_cases()
            .iter()
            .find(|(entry, _)| *entry == path)
            .unwrap()
            .1;
        let source = fs::read_to_string(path).unwrap();
        for workers in ["1", "4"] {
            let (out, ok) = compile_and_run_with_env(&source, &[("WILLOW_WORKERS", workers)]);
            assert!(ok, "{path}, workers={workers}: {out}");
            assert_eq!(out, expected, "{path}, workers={workers}");
        }
    }
}

#[test]
fn test_interface_marker_contract_example() {
    let (out, ok) = compile_file_and_run("example/interface_marker_contract.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "3\n2\n");
}

#[test]
fn test_standalone_generic_aliases_example() {
    let (out, ok) = compile_file_and_run("tests/regressions/standalone_generic_aliases/main.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "17\n");
}

#[test]
fn test_gc_old_cycle_example() {
    let (out, ok) = compile_file_and_run("tests/regressions/gc_old_cycle.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "499500\n499500\n499500\n");
}

#[test]
fn test_async_scalar_reference_catalog_entries() {
    for path in [
        "tests/regressions/async_scalar_reference.wi",
        "tests/regressions/stable_borrowed_scalars.wi",
        "tests/regressions/generic_import_usage.wi",
        "example/mutable_captures.wi",
    ] {
        let (_, expected) = runnable_example_cases()
            .iter()
            .find(|(entry, _)| *entry == path)
            .unwrap();
        let (out, ok) = compile_file_and_run(path);
        assert!(ok, "{path}: {out}");
        assert_eq!(out, *expected, "{path}");
    }
}

// Stage G: run only the examples restored from the general E0810 workaround.
#[test]
fn a9_restored_sync_helper_examples() {
    let restored = [
        "example/parallel_tasks.wi",
        "example/task_sync_recursion.wi",
        "example/task_aware_imported_helper.wi",
        "tests/regressions/lir_atomics.wi",
        "tests/regressions/lir_class_methods.wi",
        "tests/regressions/lir_parallel_map.wi",
        "tests/regressions/channel_element_inference.wi",
        "tests/regressions/shared_effect_fixpoint.wi",
        "tests/regressions/shared_ast_walk.wi",
    ];
    for path in restored {
        let expected = runnable_example_cases()
            .iter()
            .find(|(p, _)| *p == path)
            .unwrap()
            .1;
        let (out, ok) = compile_file_and_run(path);
        assert!(ok, "{path}: {out}");
        assert_eq!(out, expected, "{path}");
    }
}

#[test]
fn test_contextual_open_example() {
    let (out, ok) = compile_file_and_run("example/contextual_open.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "5\n8\n1\n3\n3\n3\n3\n3\n");
}

#[test]
fn test_primitive_type_names_example() {
    let (out, ok) = compile_file_and_run("example/primitive_type_names.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "32\n64.0\ntrue\n");
}

#[test]
fn typed_symbol_markers_single_worker_example() {
    let source = fs::read_to_string("example/typed_symbol_markers.wi").unwrap();
    let (out, ok) = compile_and_run_with_env(&source, &[("WILLOW_WORKERS", "1")]);
    assert!(ok, "{out}");
    assert_eq!(out, "42\n44\n");
}

#[test]
fn test_console_collection_catalog_additions() {
    let paths = [
        "example/effect_contract_edit.wi",
        "example/everyday_collections.wi",
        "example/readonly_parameters.wi",
        "example/lock_nonwaiting_argument.wi",
        "example/parallel_log_aggregation.wi",
        "example/parallel_frozen_counts.wi",
        "example/console_collections.wi",
    ];
    for &(path, expected) in runnable_example_cases() {
        if paths.contains(&path) {
            let (out, ok) = compile_file_and_run(path);
            assert!(ok, "{path}: {out}");
            assert_eq!(out, expected, "{path}");
        }
    }
}

#[test]
fn test_conditional_object_storage_example() {
    let (out, ok) = compile_file_and_run("example/storing_objects.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "1\n");
}
