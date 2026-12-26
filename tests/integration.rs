#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! End-to-end compiler tests, grouped by the phase or subsystem they exercise.
//!
//! The modules also form practical test tiers: frontend-focused checks can run
//! independently from native-code and runtime checks with Cargo's test filter.

#[path = "integration/allocation_scalar_paths.rs"]
mod allocation_scalar_paths;

#[path = "integration/compiled_scalar_paths.rs"]
mod compiled_scalar_paths;

#[path = "integration/support.rs"]
mod support;

#[path = "integration/explicit_receivers.rs"]
mod explicit_receivers;

#[path = "integration/task_groups.rs"]
mod task_groups;

#[path = "integration/completed_results.rs"]
mod completed_results;

#[path = "integration/leaf_closure_return.rs"]
mod leaf_closure_return;

#[path = "integration/array_argument_access.rs"]
mod array_argument_access;

#[path = "integration/packed_byte_arrays.rs"]
mod packed_byte_arrays;

#[path = "integration/cleanup_cfg.rs"]
mod cleanup_cfg;

#[path = "integration/preemption_completeness.rs"]
mod preemption_completeness;

#[path = "integration/constant_division.rs"]
mod constant_division;
#[path = "integration/diagnostics.rs"]
mod diagnostics;
#[path = "integration/lexer.rs"]
mod lexer;
#[path = "integration/parser.rs"]
mod parser;
#[path = "integration/typecheck.rs"]
mod typecheck;

#[path = "integration/channel_element_inference.rs"]
mod channel_element_inference;
#[path = "integration/class_dispatch_filter.rs"]
mod class_dispatch_filter;
#[path = "integration/class_inheritance_cycle.rs"]
mod class_inheritance_cycle;
#[path = "integration/class_layout_order.rs"]
mod class_layout_order;
#[path = "integration/class_vtable_dispatch.rs"]
mod class_vtable_dispatch;
#[path = "integration/codegen.rs"]
mod codegen;
#[path = "integration/codegen_invariants.rs"]
mod codegen_invariants;
#[path = "integration/codegen_scaling.rs"]
mod codegen_scaling;
#[path = "integration/cross_module_default_receiver_names.rs"]
mod cross_module_default_receiver_names;
#[path = "integration/cross_module_default_receiver_signatures.rs"]
mod cross_module_default_receiver_signatures;
#[path = "integration/cross_module_generic_interface_defaults.rs"]
mod cross_module_generic_interface_defaults;
#[path = "integration/cross_module_interface_defaults.rs"]
mod cross_module_interface_defaults;
#[path = "integration/cross_module_qualified_interface_conformance.rs"]
mod cross_module_qualified_interface_conformance;
#[path = "integration/defer_panic_termination.rs"]
mod defer_panic_termination;
#[path = "integration/enum_identity_aliases.rs"]
mod enum_identity_aliases;
#[path = "integration/frozen_map_gc.rs"]
mod frozen_map_gc;
#[path = "integration/function_value_unification.rs"]
mod function_value_unification;
#[path = "integration/gc_enum_payload_roots.rs"]
mod gc_enum_payload_roots;
#[path = "integration/gc_mutator_registration.rs"]
mod gc_mutator_registration;
#[path = "integration/gc_pause_stats.rs"]
mod gc_pause_stats;
#[path = "integration/generic_interface_default_self.rs"]
mod generic_interface_default_self;
#[path = "integration/imported_enum_match.rs"]
mod imported_enum_match;
#[path = "integration/imported_enum_payload.rs"]
mod imported_enum_payload;
#[path = "integration/interface_box_dynamic_dispatch.rs"]
mod interface_box_dynamic_dispatch;
#[path = "integration/interface_default_inheritance.rs"]
mod interface_default_inheritance;
#[path = "integration/interface_default_self_signature.rs"]
mod interface_default_self_signature;
#[path = "integration/interface_super_coercion.rs"]
mod interface_super_coercion;
#[path = "integration/lambda_shadowing.rs"]
mod lambda_shadowing;
#[path = "integration/leaf_closure_calls.rs"]
mod leaf_closure_calls;
#[path = "integration/leaf_method_calls.rs"]
mod leaf_method_calls;
#[path = "integration/lir_async.rs"]
mod lir_async;
#[path = "integration/lir_atomics.rs"]
mod lir_atomics;
#[path = "integration/lir_class_inheritance.rs"]
mod lir_class_inheritance;
#[path = "integration/lir_class_methods.rs"]
mod lir_class_methods;
#[path = "integration/lir_defer_block_order.rs"]
mod lir_defer_block_order;
#[path = "integration/lir_defer_scopes.rs"]
mod lir_defer_scopes;
#[path = "integration/lir_gc_stats.rs"]
mod lir_gc_stats;
#[path = "integration/lir_io.rs"]
mod lir_io;
#[path = "integration/lir_local_binding_order.rs"]
mod lir_local_binding_order;
#[path = "integration/lir_locks.rs"]
mod lir_locks;
#[path = "integration/lir_main_result.rs"]
mod lir_main_result;
#[path = "integration/lir_module_calls.rs"]
mod lir_module_calls;
#[path = "integration/lir_namespace_aliases.rs"]
mod lir_namespace_aliases;
#[path = "integration/lir_self_statics.rs"]
mod lir_self_statics;
#[path = "integration/lir_stage5_cutover.rs"]
mod lir_stage5_cutover;
#[path = "integration/lir_static_initializers.rs"]
mod lir_static_initializers;
#[path = "integration/lir_static_property_bodies.rs"]
mod lir_static_property_bodies;
#[path = "integration/method_receiver_roots.rs"]
mod method_receiver_roots;
#[path = "integration/run_queue_metrics.rs"]
mod run_queue_metrics;
#[path = "integration/shareable_captures.rs"]
mod shareable_captures;
#[path = "integration/static_dependency_graph.rs"]
mod static_dependency_graph;
#[path = "integration/super_method_calls.rs"]
mod super_method_calls;

#[path = "integration/module_lir_bodies.rs"]
mod module_lir_bodies;

#[path = "integration/missing_return.rs"]
mod missing_return;
#[path = "integration/module_alias_spellings.rs"]
mod module_alias_spellings;
#[path = "integration/module_checker_tables.rs"]
mod module_checker_tables;
#[path = "integration/module_enum_tables.rs"]
mod module_enum_tables;
#[path = "integration/module_inherited_interfaces.rs"]
mod module_inherited_interfaces;

#[path = "integration/lir_scope_roots.rs"]
mod lir_scope_roots;

#[path = "integration/module_lambdas.rs"]
mod module_lambdas;

#[path = "integration/module_alias_identity.rs"]
mod module_alias_identity;
#[path = "integration/module_base_short_name.rs"]
mod module_base_short_name;
#[path = "integration/module_class_visibility.rs"]
mod module_class_visibility;
#[path = "integration/module_cross_module_types.rs"]
mod module_cross_module_types;
#[path = "integration/module_import_scope.rs"]
mod module_import_scope;
#[path = "integration/module_item_imports.rs"]
mod module_item_imports;
#[path = "integration/module_static_properties.rs"]
mod module_static_properties;

#[path = "integration/module_call_frames.rs"]
mod module_call_frames;
#[path = "integration/module_class_values.rs"]
mod module_class_values;
#[path = "integration/module_typecheck.rs"]
mod module_typecheck;

#[path = "integration/module_virtual_dispatch.rs"]
mod module_virtual_dispatch;

#[path = "integration/lir_match_arm_control_flow.rs"]
mod lir_match_arm_control_flow;

#[path = "integration/constructor_reference_args.rs"]
mod constructor_reference_args;
#[path = "integration/lir_match_bodies.rs"]
mod lir_match_bodies;
#[path = "integration/lir_match_suspend.rs"]
mod lir_match_suspend;
#[path = "integration/lir_parallel_map.rs"]
mod lir_parallel_map;
#[path = "integration/match_binding_gc_roots.rs"]
mod match_binding_gc_roots;

#[path = "integration/lir_reference_args.rs"]
mod lir_reference_args;
#[path = "integration/lock_arm_and_lambda.rs"]
mod lock_arm_and_lambda;
#[path = "integration/panic_effects.rs"]
mod panic_effects;
#[path = "integration/panic_recover.rs"]
mod panic_recover;
#[path = "integration/panic_recover_matrix.rs"]
mod panic_recover_matrix;
#[path = "integration/panic_recover_review.rs"]
mod panic_recover_review;
#[path = "integration/panic_recover_stress.rs"]
mod panic_recover_stress;
#[path = "integration/process_exit_teardown.rs"]
mod process_exit_teardown;
#[path = "integration/runtime.rs"]
mod runtime;
#[path = "integration/runtime_safety_matrix.rs"]
mod runtime_safety_matrix;

#[path = "integration/bitwise_operators.rs"]
mod bitwise_operators;
#[path = "integration/concurrency.rs"]
mod concurrency;
#[path = "integration/constant_tables.rs"]
mod constant_tables;
#[path = "integration/exponentiation.rs"]
mod exponentiation;
#[path = "integration/integer_overflow.rs"]
mod integer_overflow;
#[path = "integration/match_guards_if_let.rs"]
mod match_guards_if_let;
#[path = "integration/nested_patterns.rs"]
mod nested_patterns;
#[path = "integration/option_interface_context.rs"]
mod option_interface_context;
#[path = "integration/option_nil_deprecation.rs"]
mod option_nil_deprecation;
#[path = "integration/option_repr_niche.rs"]
mod option_repr_niche;
#[path = "integration/option_shorthand_diagnostics.rs"]
mod option_shorthand_diagnostics;
#[path = "integration/option_sugar_normalization.rs"]
mod option_sugar_normalization;
#[path = "integration/scheduler_wakeup.rs"]
mod scheduler_wakeup;
#[path = "integration/stack_switch_capability.rs"]
mod stack_switch_capability;
#[path = "integration/string_patterns.rs"]
mod string_patterns;
#[path = "integration/symbol_conflicts.rs"]
mod symbol_conflicts;
#[path = "integration/toolchain.rs"]
mod toolchain;
#[path = "integration/top_level_const.rs"]
mod top_level_const;

#[path = "integration/gc_scalable_bitmap.rs"]
mod gc_scalable_bitmap;

#[path = "integration/native_stack_overflow.rs"]
mod native_stack_overflow;

#[path = "integration/lir_constant_folding.rs"]
mod lir_constant_folding;

#[path = "integration/checked_recursion.rs"]
mod checked_recursion;

#[path = "integration/enum_recursive_sum.rs"]
mod enum_recursive_sum;

#[path = "integration/type_argument_arity.rs"]
mod type_argument_arity;

#[cfg(any(
    all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(
        target_os = "macos",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_env = "msvc", target_arch = "x86_64")
))]
#[path = "integration/native_sync_stack.rs"]
mod native_sync_stack;

#[path = "integration/constructor_flow.rs"]
mod constructor_flow;

#[path = "integration/array_fast_paths.rs"]
mod array_fast_paths;
#[path = "integration/array_loop_safepoints.rs"]
mod array_loop_safepoints;
#[path = "integration/array_reference_store.rs"]
mod array_reference_store;
#[path = "integration/array_store_runs.rs"]
mod array_store_runs;
#[path = "integration/async_frame_store.rs"]
mod async_frame_store;
#[path = "integration/never_values.rs"]
mod never_values;
#[path = "integration/object_field_store.rs"]
mod object_field_store;
#[path = "integration/relocatable_roots.rs"]
mod relocatable_roots;
#[path = "integration/task_publication.rs"]
mod task_publication;

#[path = "integration/literal_slots.rs"]
mod literal_slots;

#[path = "integration/task_blocking.rs"]
mod task_blocking;

#[path = "integration/package_identity.rs"]
mod package_identity;

#[path = "integration/buildgraph_regressions.rs"]
mod buildgraph_regressions;

#[path = "integration/module_inference_regressions.rs"]
mod module_inference_regressions;

#[path = "integration/std_named_user_modules.rs"]
mod std_named_user_modules;

#[path = "integration/generic_constructor_inference.rs"]
mod generic_constructor_inference;

#[path = "integration/type_parameter_bounds.rs"]
mod type_parameter_bounds;

#[path = "integration/panic_exit_status.rs"]
mod panic_exit_status;

#[path = "integration/static_mut_policy.rs"]
mod static_mut_policy;

#[path = "integration/scalar_adt_pairs.rs"]
mod scalar_adt_pairs;

#[path = "integration/interface_pairs.rs"]
mod interface_pairs;

#[path = "integration/reference_equality.rs"]
mod reference_equality;

#[path = "integration/future_values.rs"]
mod future_values;

#[path = "integration/nonnegative_induction.rs"]
mod nonnegative_induction;

#[path = "integration/generic_closer_equals.rs"]
mod generic_closer_equals;

#[path = "integration/native_stack_slots.rs"]
mod native_stack_slots;

#[path = "integration/tuples.rs"]
mod tuples;

#[path = "integration/if_expressions.rs"]
mod if_expressions;

#[path = "integration/frozen_iteration.rs"]
mod frozen_iteration;

#[path = "integration/user_generics.rs"]
mod user_generics;

#[path = "integration/assignable_representations.rs"]
mod assignable_representations;

#[path = "integration/generic_methods.rs"]
mod generic_methods;
#[path = "integration/module_generic_members.rs"]
mod module_generic_members;

#[path = "integration/release_fault_sites.rs"]
mod release_fault_sites;
#[path = "integration/string_concat_fusion.rs"]
mod string_concat_fusion;

#[path = "integration/interface_default_provider_signatures.rs"]
mod interface_default_provider_signatures;

#[path = "integration/generic_class_self.rs"]
mod generic_class_self;

#[path = "integration/module_downcast_payload.rs"]
mod module_downcast_payload;

#[path = "integration/imported_generic_callable.rs"]
mod imported_generic_callable;

#[path = "integration/async_frame_safepoints.rs"]
mod async_frame_safepoints;

#[path = "integration/imported_error_identity.rs"]
mod imported_error_identity;

#[path = "integration/memberwise_owner.rs"]
mod memberwise_owner;

#[path = "integration/closed_world_dispatch.rs"]
mod closed_world_dispatch;

#[path = "integration/uppercase_static_properties.rs"]
mod uppercase_static_properties;

#[path = "integration/sync_poll_gates.rs"]
mod sync_poll_gates;

#[path = "integration/string_metadata.rs"]
mod string_metadata;

#[path = "integration/monotonic_clock.rs"]
mod monotonic_clock;

#[path = "integration/fixed_arrays.rs"]
mod fixed_arrays;

#[path = "integration/constrained_methods.rs"]
mod constrained_methods;

#[path = "integration/numeric_conversions.rs"]
mod numeric_conversions;

#[path = "integration/reachable_generic_methods.rs"]
mod reachable_generic_methods;

#[path = "integration/array_utilities.rs"]
mod array_utilities;

#[path = "integration/math_helpers.rs"]
mod math_helpers;

#[path = "integration/contextual_new.rs"]
mod contextual_new;

#[path = "integration/runtime_contracts.rs"]
mod runtime_contracts;

#[path = "integration/static_verification.rs"]
mod static_verification;

#[path = "integration/json.rs"]
mod json;

#[path = "integration/std_additions.rs"]
mod std_additions;

#[path = "integration/sequence_text.rs"]
mod sequence_text;

#[path = "integration/u8_scalar.rs"]
mod u8_scalar;

#[path = "integration/scalar_widths.rs"]
mod scalar_widths;

#[path = "integration/static_task_sharing.rs"]
mod static_task_sharing;

#[path = "integration/standalone_blocks.rs"]
mod standalone_blocks;

#[path = "integration/concise_surface.rs"]
mod concise_surface;
#[path = "integration/new_only_construction.rs"]
mod new_only_construction;

#[path = "integration/builtin_name_resolution.rs"]
mod builtin_name_resolution;

#[path = "integration/interface_leaf_return.rs"]
mod interface_leaf_return;

#[path = "integration/cancellation_epoch_return.rs"]
mod cancellation_epoch_return;

#[path = "integration/task_stack_size.rs"]
mod task_stack_size;

#[path = "integration/multi_value_output.rs"]
mod multi_value_output;

#[path = "integration/call_reference_markers.rs"]
mod call_reference_markers;

#[path = "integration/std_function_values.rs"]
mod std_function_values;

#[path = "integration/char_helpers.rs"]
mod char_helpers;

#[path = "integration/everyday_collections.rs"]
mod everyday_collections;
