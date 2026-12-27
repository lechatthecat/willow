//! Single source of truth for the runtime ABI surface imported by generated
//! code.
//!
//! Every runtime symbol the backend calls into `libwillow_runtime` is listed
//! in [`RUNTIME_SYMBOLS`] together with its parameter, return, and effect
//! kinds. The compiler lowers each row to a Cranelift signature
//! (`willow_compiler::backend::abi`); the runtime pins each row against the
//! Rust `extern "C"` declaration it describes
//! (`crates/willow_runtime/src/abi_signature_tests.rs`). The table lives here,
//! in the crate both sides depend on, so that the runtime can check the
//! *semantic* kinds ([`AbiTy::Word`] vs [`AbiTy::I64`]) of a row and not only
//! the lowered machine types, which coincide on every supported target.
//!
//! Integration link tests keep this table and the actual exported staticlib
//! symbols in sync.

use crate::{AbiTy, RuntimeEffects};

/// One runtime ABI symbol imported by the backend with `Linkage::Import`.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeSymbol {
    /// Exported C symbol name in `libwillow_runtime`.
    pub name: &'static str,
    /// Parameter kinds in declaration order.
    pub params: &'static [AbiTy],
    /// Return kind, or `None` for `void`.
    pub ret: Option<AbiTy>,
    /// Scheduler, GC, and recoverable-panic effects. This lives beside the
    /// signature deliberately: adding an ABI row without classifying its
    /// effects is a macro error, rather than silently falling through to
    /// `NONE` in a second name-based table.
    pub effects: RuntimeEffects,
}

impl RuntimeSymbol {
    /// Scheduler/GC effects used when deciding whether generated code may keep
    /// an unrooted value across this runtime call (preemption spec §21).
    pub const fn effects(&self) -> RuntimeEffects {
        self.effects
    }
}

/// What each effect alias claims, so a new row is classified against a rule
/// rather than against whatever the row above it happens to say.
///
/// `ALLOC` ([`RuntimeEffects::MAY_ALLOCATE`]) means the call can reach the
/// Willow GC allocator — `willow_gc_alloc_layout` and everything that funnels
/// into it, including `willow_string_from_str`, `willow_string_alloc`,
/// `willow_alloc_with_layout`, `willow_alloc_enum_variant`, and
/// `willow_array_new`. The point is not that memory is obtained; it is that a
/// COLLECTION can happen inside the call, so a GC value the caller is holding
/// in an unrooted place does not survive it. A helper that only does
/// `Box::into_raw` onto the native heap therefore stays `NONE` — no
/// safepoint, nothing to root against.
///
/// Over-declaring is safe and under-declaring is not: the effects are read to
/// decide what generated code may keep across a call, so an omission is a
/// silent GC bug the day the bit is wired into a rooting decision, while a
/// spurious bit only costs a root.
const IO: RuntimeEffects = RuntimeEffects::MAY_IO;
const IO_BLOCK: RuntimeEffects = IO.union(BLOCK);
const IO_ALLOC: RuntimeEffects = IO.union(ALLOC);
const IO_BLOCK_ALLOC: RuntimeEffects = IO.union(BLOCK_ALLOC);
const NONE: RuntimeEffects = RuntimeEffects::NONE;
const ALLOC: RuntimeEffects = RuntimeEffects::MAY_ALLOCATE;
const BLOCK: RuntimeEffects = RuntimeEffects::MAY_BLOCK;
const PANIC_ALLOC: RuntimeEffects = RuntimeEffects::MAY_PANIC.union(RuntimeEffects::MAY_ALLOCATE);
const BLOCK_ALLOC: RuntimeEffects = RuntimeEffects::MAY_BLOCK.union(RuntimeEffects::MAY_ALLOCATE);
const SUSPEND: RuntimeEffects = RuntimeEffects::MAY_SUSPEND;
const SUSPEND_ALLOC: RuntimeEffects = SUSPEND.union(ALLOC);
const PREEMPT: RuntimeEffects = RuntimeEffects::MAY_PREEMPT;
const TASK_STACK: RuntimeEffects = RuntimeEffects::MAY_PREEMPT
    .union(RuntimeEffects::MAY_PANIC)
    .union(RuntimeEffects::MAY_ALLOCATE);
const NO_PREEMPT: RuntimeEffects = RuntimeEffects::NO_PREEMPT_REGION;
/// A task wait that parks the running native stack: it suspends the task,
/// blocks a caller outside a task stack, lets other tasks run (and collect)
/// meanwhile, and reports the waiter's cancellation through the unwind check.
const TASK_WAIT: RuntimeEffects = RuntimeEffects::MAY_SUSPEND
    .union(RuntimeEffects::MAY_BLOCK)
    .union(RuntimeEffects::MAY_PREEMPT)
    .union(RuntimeEffects::MAY_PANIC)
    .union(RuntimeEffects::MAY_ALLOCATE);
// A child panic is returned as a poll code; caller cleanup runs only after
// the continuation driver has finished the child's own cleanup.
const CONTINUATION: RuntimeEffects = RuntimeEffects::MAY_ALLOCATE
    .union(RuntimeEffects::MAY_SUSPEND)
    .union(RuntimeEffects::MAY_BLOCK)
    .union(RuntimeEffects::MAY_PREEMPT);
use AbiTy::{F64, I8, I32, I64, Ptr, Word};

/// Declare the backend-facing runtime ABI once and generate the typed table
/// the compiler lowers and the runtime pins. Keeping the compact signatures in one invocation
/// makes additions reviewable and prevents signatures or effects from
/// drifting into separate name-based registries. Every row must state an
/// effect constant explicitly; there is no fail-open default.
macro_rules! runtime_abi_schema {
    ($($effects:ident; $name:ident => ([$($param:ident),* $(,)?] -> $ret:expr);)*) => {
        /// Runtime export names generated from the ABI rows.
        ///
        /// A misspelled export is rejected at compile time:
        /// ```compile_fail,E0425
        /// use willow_abi::runtime_symbols::names;
        /// let _ = names::willow_string_conact;
        /// ```
        #[allow(non_upper_case_globals, reason = "Identifiers retain exported ABI or snapshot field spelling")] // Keep the exported C spelling as the identifier.
        pub mod names {
            $(pub const $name: &str = stringify!($name);)*
        }

        /// The complete generated-code-facing runtime ABI surface.
        pub const RUNTIME_SYMBOLS: &[RuntimeSymbol] = &[
            $(RuntimeSymbol {
                name: names::$name,
                params: &[$($param),*],
                ret: $ret,
                effects: $effects,
            },)*
        ];
    };
}

runtime_abi_schema! {
    // Bootstrap calls must remain scalar-only and usable before Willow GC setup.
    NONE; willow_runtime_abi_hash => ([] -> Some(I64));
    NONE; willow_runtime_check_abi => ([I64] -> None);
    // --- print ---
    // Stdout locking, writing and flushing can block the current OS thread.
    // Native formatting allocations do not enter the Willow GC, and I/O
    // failures are fatal rather than recoverable Willow panics.
    IO_BLOCK; willow_print_values => ([Ptr, I64, I8] -> None);
    IO_BLOCK; willow_print_scalar => ([I64, I64, I8] -> None);
    IO_BLOCK; willow_print_i64 => ([I64] -> None);
    IO_BLOCK; willow_println_i64 => ([I64] -> None);
    IO_BLOCK; willow_print_bool => ([I8] -> None);
    IO_BLOCK; willow_println_bool => ([I8] -> None);
    IO_BLOCK; willow_print_f64 => ([F64] -> None);
    IO_BLOCK; willow_println_f64 => ([F64] -> None);
    IO_BLOCK; willow_print_string => ([Ptr] -> None);
    IO_BLOCK; willow_println_string => ([Ptr] -> None);
    // --- math / float formatting ---
    PANIC_ALLOC; willow_i64_abs => ([I64] -> Some(I64));
    NONE; willow_i64_min => ([I64, I64] -> Some(I64));
    NONE; willow_i64_max => ([I64, I64] -> Some(I64));
    PANIC_ALLOC; willow_i64_clamp => ([I64, I64, I64] -> Some(I64));
    NONE; willow_f64_abs => ([F64] -> Some(F64));
    NONE; willow_f64_min => ([F64, F64] -> Some(F64));
    NONE; willow_f64_max => ([F64, F64] -> Some(F64));
    PANIC_ALLOC; willow_f64_clamp => ([F64, F64, F64] -> Some(F64));
    NONE; willow_f64_sqrt => ([F64] -> Some(F64));
    NONE; willow_f64_floor => ([F64] -> Some(F64));
    NONE; willow_f64_ceil => ([F64] -> Some(F64));
    NONE; willow_f64_round => ([F64] -> Some(F64));
    NONE; willow_f64_sin => ([F64] -> Some(F64));
    NONE; willow_f64_cos => ([F64] -> Some(F64));
    NONE; willow_f64_tan => ([F64] -> Some(F64));
    NONE; willow_f64_asin => ([F64] -> Some(F64));
    NONE; willow_f64_acos => ([F64] -> Some(F64));
    NONE; willow_f64_atan => ([F64] -> Some(F64));
    NONE; willow_f64_atan2 => ([F64, F64] -> Some(F64));
    NONE; willow_f64_exp => ([F64] -> Some(F64));
    NONE; willow_f64_ln => ([F64] -> Some(F64));
    NONE; willow_f64_log2 => ([F64] -> Some(F64));
    NONE; willow_f64_log10 => ([F64] -> Some(F64));
    NONE; willow_f64_sinh => ([F64] -> Some(F64));
    NONE; willow_f64_cosh => ([F64] -> Some(F64));
    NONE; willow_f64_tanh => ([F64] -> Some(F64));
    NONE; willow_f64_from_i64 => ([I64] -> Some(F64));
    NONE; willow_f64_trunc_to_i64 => ([F64] -> Some(I64));
    PANIC_ALLOC; willow_pow_negative_exponent => ([I64, Ptr, I32, I32] -> None);
    ALLOC; willow_f64_to_string => ([F64] -> Some(Ptr));
    ALLOC; willow_i64_to_string => ([I64] -> Some(Ptr));
    ALLOC; willow_scalar_to_string => ([I64, I64] -> Some(Ptr));
    NONE; willow_scalar_parse => ([Ptr, I64, Ptr] -> Some(I8));
    ALLOC; willow_bool_to_string => ([I8] -> Some(Ptr));
    ALLOC; willow_i64_parse => ([Ptr] -> Some(Ptr));
    ALLOC; willow_f64_parse => ([Ptr] -> Some(Ptr));
    ALLOC; willow_format_f64_17g => ([F64] -> Some(Ptr));
    ALLOC; willow_format_f64_16f => ([F64] -> Some(Ptr));
    ALLOC; willow_format_f64_6f => ([F64] -> Some(Ptr));
    // --- string ---
    PANIC_ALLOC; willow_string_from_scalar => ([I64] -> Some(Ptr));
    PANIC_ALLOC; willow_string_concat => ([Ptr, Ptr] -> Some(Ptr));
    PANIC_ALLOC; willow_string_concat_n => ([Ptr, I64] -> Some(Ptr));
    NONE; willow_string_len => ([Ptr] -> Some(I64));
    PANIC_ALLOC; willow_string_byte_at => ([Ptr, I64] -> Some(I64));
    PANIC_ALLOC; willow_string_substring => ([Ptr, I64, I64] -> Some(Ptr));
    PANIC_ALLOC; willow_array_init => ([Ptr, I64, I64, I64] -> None);
    PANIC_ALLOC; willow_array_resize => ([Ptr, I64, I64] -> None);
    PANIC_ALLOC; willow_string_concat_array => ([Ptr] -> Some(Ptr));
    PANIC_ALLOC; willow_container_to_string => ([I64, I64, Ptr] -> Some(Ptr));
    PANIC_ALLOC; willow_string_debug => ([Ptr] -> Some(Ptr));
    PANIC_ALLOC; willow_array_join => ([Ptr, Ptr] -> Some(Ptr));
    PANIC_ALLOC; willow_string_repeat => ([Ptr, I64] -> Some(Ptr));
    ALLOC; willow_string_split => ([Ptr, Ptr] -> Some(Ptr));
    NONE; willow_string_ends_with => ([Ptr, Ptr] -> Some(I64));
    PANIC_ALLOC; willow_string_replace => ([Ptr, Ptr, Ptr] -> Some(Ptr));
    ALLOC; willow_string_trim_start => ([Ptr] -> Some(Ptr));
    ALLOC; willow_string_trim_end => ([Ptr] -> Some(Ptr));
    ALLOC; willow_string_to_lower => ([Ptr] -> Some(Ptr));
    ALLOC; willow_string_to_upper => ([Ptr] -> Some(Ptr));
    ALLOC; willow_string_trim => ([Ptr] -> Some(Ptr));
    NONE; willow_string_contains => ([Ptr, Ptr] -> Some(I64));
    NONE; willow_string_find => ([Ptr, Ptr] -> Some(I64));
    NONE; willow_string_starts_with => ([Ptr, Ptr] -> Some(I64));
    NONE; willow_string_cmp => ([Ptr, Ptr] -> Some(I64));
    NONE; willow_string_eq => ([Ptr, Ptr] -> Some(I64));
    NONE; willow_string_eq_literal => ([Ptr, Ptr, I64] -> Some(I64));
    ALLOC; willow_string_alloc => ([Ptr, I64] -> Some(Ptr));
    ALLOC; willow_string_literal_slot => ([Ptr, Ptr, I64] -> Some(Ptr));
    ALLOC; willow_compiler_frame_prepare => ([Ptr, Ptr] -> Some(Ptr));
    ALLOC; willow_compiler_frame_alloc => ([I64, Ptr] -> Some(Ptr));
    NONE; willow_compiler_frame_enter => ([Ptr, I64, Ptr] -> Some(Ptr));
    NONE; willow_compiler_frame_retire => ([Ptr] -> None);
    ALLOC; willow_function_value_slot => ([Ptr, Ptr, Ptr, Ptr, I64] -> Some(Ptr));
    // --- args ---
    IO; willow_time_now_ns => ([] -> Some(I64));
    IO; willow_runtime_args_len => ([] -> Some(I64));
    IO_ALLOC; willow_runtime_arg => ([I64] -> Some(Ptr));
    IO_ALLOC; willow_runtime_program_name => ([] -> Some(Ptr));
    IO_ALLOC; willow_runtime_args_array => ([] -> Some(Ptr));
    // Reads process state outside the program, like the argument accessors.
    IO_ALLOC; willow_env_var => ([Ptr] -> Some(Ptr));
    // --- path (lexical; no file-system access) ---
    ALLOC; willow_path_join => ([Ptr, Ptr] -> Some(Ptr));
    ALLOC; willow_path_parent => ([Ptr] -> Some(Ptr));
    ALLOC; willow_path_file_name => ([Ptr] -> Some(Ptr));
    ALLOC; willow_path_extension => ([Ptr] -> Some(Ptr));
    ALLOC; willow_path_file_stem => ([Ptr] -> Some(Ptr));
    NONE; willow_path_is_absolute => ([Ptr] -> Some(I64));
    // --- GC allocation ---
    ALLOC; willow_alloc => ([I64] -> Some(Ptr));
    ALLOC; willow_alloc_typed => ([I64, I64] -> Some(Ptr));
    ALLOC; willow_gc_alloc_layout => ([I64, I64, I64, I64] -> Some(Ptr));
    // Arguments: stable layout fingerprint, payload bytes, immutable descriptor.
    ALLOC; willow_gc_alloc_bitmap => ([I64, I64, Ptr] -> Some(Ptr));
    ALLOC; willow_gc_alloc_slow => ([Ptr, I64, I64, I64, I64] -> Some(Ptr));
    NONE; willow_gc_write_barrier => ([Ptr, Ptr, Ptr, I64] -> None);
    // Arguments: buffer payload, element slot address, previous, value, destination.
    NONE; willow_gc_array_write_barrier => ([Ptr, Ptr, Ptr, Ptr, I64] -> None);
    // Argument: a non-null unshared GC payload about to be stored into a
    // shared object; publishes it without storing.
    NONE; willow_gc_publish_stored_value => ([Ptr] -> None);
    PREEMPT; willow_gc_collect => ([] -> None);
    PREEMPT; willow_gc_minor_collect => ([] -> None);
    NONE; willow_gc_stats_snapshot_v1 => ([Ptr] -> Some(I32));
    NONE; willow_gc_stats_size => ([I64] -> Some(I64));
    NONE; willow_gc_stats_snapshot => ([I64, Ptr, I64] -> Some(I64));
    NONE; willow_gc_set_memory_limit => ([I64] -> Some(I64));
    BLOCK; willow_gc_task_frame_diagnostics => ([] -> None);
    NONE; willow_gc_allocated_bytes => ([] -> Some(I64));
    NONE; willow_gc_total_allocated_bytes => ([] -> Some(I64));
    NONE; willow_gc_tlab_fast_allocations => ([] -> Some(I64));
    NONE; willow_gc_tlab_slow_allocations => ([] -> Some(I64));
    NONE; willow_gc_tlab_refills => ([] -> Some(I64));
    NONE; willow_gc_tlab_large_allocations => ([] -> Some(I64));
    NONE; willow_gc_tlab_reserved_bytes => ([] -> Some(I64));
    NONE; willow_sched_local_pop_hits => ([] -> Some(I64));
    NONE; willow_sched_global_pop_hits => ([] -> Some(I64));
    NONE; willow_sched_global_pop_attempts => ([] -> Some(I64));
    NONE; willow_sched_steal_attempts => ([] -> Some(I64));
    NONE; willow_sched_steal_successes => ([] -> Some(I64));
    NONE; willow_sched_steal_failures => ([] -> Some(I64));
    NONE; willow_sched_victim_locks => ([] -> Some(I64));
    NONE; willow_sched_global_pushes => ([] -> Some(I64));
    NONE; willow_sched_local_pushes => ([] -> Some(I64));
    NONE; willow_gc_minor_collections => ([] -> Some(I64));
    NONE; willow_gc_promoted_objects => ([] -> Some(I64));
    NONE; willow_gc_moved_objects => ([] -> Some(I64));
    NONE; willow_gc_pause_count => ([] -> Some(I64));
    NONE; willow_gc_pause_total_ns => ([] -> Some(I64));
    NONE; willow_gc_pause_max_ns => ([] -> Some(I64));
    NONE; willow_gc_survivor_copies => ([] -> Some(I64));
    NONE; willow_gc_survivor_bytes => ([] -> Some(I64));
    NONE; willow_gc_tenured_objects => ([] -> Some(I64));
    NONE; willow_gc_tenured_bytes => ([] -> Some(I64));
    NONE; willow_gc_pinned_promotions => ([] -> Some(I64));
    NONE; willow_gc_survivor_space_reserved => ([] -> Some(I64));
    NONE; willow_gc_survivor_space_live => ([] -> Some(I64));
    NONE; willow_gc_remembered_set_size => ([] -> Some(I64));
    NONE; willow_gc_dirty_card_count => ([] -> Some(I64));
    NONE; willow_gc_write_barrier_hits => ([] -> Some(I64));
    NONE; willow_gc_old_region_count => ([] -> Some(I64));
    NONE; willow_gc_old_region_reserved_bytes => ([] -> Some(I64));
    NONE; willow_gc_old_region_live_bytes => ([] -> Some(I64));
    NONE; willow_gc_old_region_fragmentation_bytes => ([] -> Some(I64));
    NONE; willow_gc_large_object_region_count => ([] -> Some(I64));
    NONE; willow_gc_pinned_region_count => ([] -> Some(I64));
    NONE; willow_gc_old_region_allocations => ([] -> Some(I64));
    NONE; willow_gc_old_region_reuses => ([] -> Some(I64));
    NONE; willow_gc_old_regions_released => ([] -> Some(I64));
    NONE; willow_gc_major_collections => ([] -> Some(I64));
    // --- multi-mutator coordination ---
    NONE; willow_gc_register_static_data => ([Ptr, I64, Ptr] -> None);
    NONE; willow_gc_register_mutator => ([] -> None);
    NONE; willow_gc_unregister_mutator => ([] -> None);
    NONE; willow_gc_stop_flag => ([] -> Some(Ptr));
    PREEMPT; willow_gc_safepoint => ([] -> None);
    // --- arrays (std::collections::Array) ---
    ALLOC; willow_array_new_literal => ([I64, I64] -> Some(Ptr));
    PANIC_ALLOC; willow_array_new => ([I64, I64] -> Some(Ptr));
    PANIC_ALLOC; willow_array_copy => ([Ptr] -> Some(Ptr));
    PANIC_ALLOC; willow_array_copy_scalar_pairs => ([Ptr] -> Some(Ptr));
    PANIC_ALLOC; willow_array_len => ([Ptr] -> Some(I64));
    PANIC_ALLOC; willow_array_get => ([Ptr, I64] -> Some(Word));
    PANIC_ALLOC; willow_array_set => ([Ptr, I64, Word] -> None);
    PANIC_ALLOC; willow_array_push => ([Ptr, Word] -> None);
    PANIC_ALLOC; willow_array_push_scalar_pairs => ([Ptr, Word] -> None);
    PANIC_ALLOC; willow_array_push_owned_pair => ([Ptr, Word] -> None);
    PANIC_ALLOC; willow_array_pop => ([Ptr] -> Some(Word));
    PANIC_ALLOC; willow_array_pop_scalar_pair_into => ([Ptr, Ptr] -> None);
    PANIC_ALLOC; willow_array_to_string => ([Ptr, I64] -> Some(Ptr));
    ALLOC; willow_map_to_string => ([Ptr] -> Some(Ptr));
    PANIC_ALLOC; willow_array_element_addr => ([Ptr, I64] -> Some(Ptr));
    PANIC_ALLOC; willow_array_reference_owner => ([Ptr, I64] -> Some(Ptr));
    // --- maps (std::collections::Map) ---
    ALLOC; willow_map_new => ([I64, I64, I64] -> Some(Ptr));
    ALLOC; willow_map_new_local => ([I64, I64, I64] -> Some(Ptr));
    ALLOC; willow_map_copy => ([Ptr] -> Some(Ptr));
    // (map, key_word, key_is_ref, val_word, val_is_ref): each generic payload
    // word is followed by its own is-reference flag.
    PANIC_ALLOC; willow_map_insert => ([Ptr, Word, I64, Word, I64] -> None);
    PANIC_ALLOC; willow_map_get => ([Ptr, Word, I64, I64] -> Some(Ptr));
    PANIC_ALLOC; willow_map_snapshot => ([Ptr, I64, I64] -> Some(Ptr));
    PANIC_ALLOC; willow_map_remove_into => ([Ptr, Word, I64, Ptr] -> Some(I64));
    PANIC_ALLOC; willow_map_increment => ([Ptr, Word, I64, I64] -> Some(I64));
    PANIC_ALLOC; willow_map_get_into => ([Ptr, Word, I64, Ptr] -> Some(I64));
    NONE; willow_map_len => ([Ptr] -> Some(I64));
    PANIC_ALLOC; willow_map_contains => ([Ptr, Word, I64] -> Some(I64));
    // --- allocation-free generated Future<void> deadline values ---
    NONE; willow_timer_value_sleep => ([I64] -> Some(I64));
    NONE; willow_timer_value_yield => ([] -> Some(I64));
    TASK_WAIT; willow_timer_value_await => ([I64] -> Some(I8));
    // --- legacy native timer handles ---
    NONE; willow_runtime_sleep => ([I64] -> Some(Ptr));
    NONE; willow_runtime_yield => ([] -> Some(Ptr));
    // --- netpoll ---
    NONE; willow_netpoll_init => ([] -> Some(I32));
    NONE; willow_netpoll_register => ([I64, I32] -> Some(I32));
    NONE; willow_netpoll_reregister => ([I64, I32] -> Some(I32));
    NONE; willow_netpoll_deregister => ([I64] -> Some(I32));
    SUSPEND; willow_netpoll_wait => ([I64] -> Some(I64));
    NONE; willow_netpoll_wake => ([I64] -> Some(I64));
    // --- futures ---
    NONE; willow_future_ready_void => ([] -> Some(Ptr));
    NONE; willow_future_ready_i64 => ([I64] -> Some(Ptr));
    NONE; willow_future_ready_bool => ([I8] -> Some(Ptr));
    NONE; willow_future_ready_f64 => ([F64] -> Some(Ptr));
    NONE; willow_future_ready_ptr => ([Ptr] -> Some(Ptr));
    // Park native-stack tasks via the scheduler; sleep only outside a task.
    BLOCK; willow_future_await_void => ([Ptr] -> Some(I8));
    NONE; willow_future_await_i64 => ([Ptr] -> Some(I64));
    NONE; willow_future_await_bool => ([Ptr] -> Some(I8));
    NONE; willow_future_await_f64 => ([Ptr] -> Some(F64));
    NONE; willow_future_await_ptr => ([Ptr] -> Some(Ptr));
    // Release native Box storage, never the borrowed pointer payload or GC heap.
    NONE; willow_future_release_void => ([Ptr] -> None);
    NONE; willow_future_release_i64 => ([Ptr] -> None);
    NONE; willow_future_release_bool => ([Ptr] -> None);
    NONE; willow_future_release_f64 => ([Ptr] -> None);
    NONE; willow_future_release_ptr => ([Ptr] -> None);
    // --- channels ---
    // Atomic primitives. Handles are native pointers;
    // AtomicBool values use the dedicated I8 representation.
    ALLOC; willow_atomic_i64_new => ([I64] -> Some(Ptr));
    NONE; willow_atomic_i64_load => ([Ptr] -> Some(I64));
    NONE; willow_atomic_i64_store => ([Ptr, I64] -> None);
    NONE; willow_atomic_i64_add => ([Ptr, I64] -> Some(I64));
    NONE; willow_atomic_i64_sub => ([Ptr, I64] -> Some(I64));
    NONE; willow_atomic_i64_swap => ([Ptr, I64] -> Some(I64));
    NONE; willow_atomic_i64_compare_exchange => ([Ptr, I64, I64] -> Some(I8));
    NONE; willow_atomic_bool_compare_exchange => ([Ptr, I8, I8] -> Some(I8));
    ALLOC; willow_atomic_bool_new => ([I8] -> Some(Ptr));
    NONE; willow_atomic_bool_load => ([Ptr] -> Some(I8));
    NONE; willow_atomic_bool_store => ([Ptr, I8] -> None);
    NONE; willow_atomic_bool_swap => ([Ptr, I8] -> Some(I8));
    // Blocking cells hold a generic Willow word plus an is-reference flag.
    // The cells are GC-managed payloads: `new` allocates the
    // handle on the GC heap and roots a reference word across that allocation.
    ALLOC; willow_blocking_cell_new => ([Word, I64] -> Some(Ptr));
    BLOCK; willow_blocking_cell_get => ([Ptr] -> Some(Word));
    BLOCK; willow_blocking_cell_set => ([Ptr, Word] -> None);
    ALLOC; willow_blocking_rw_cell_new => ([Word, I64] -> Some(Ptr));
    BLOCK; willow_blocking_rw_cell_read => ([Ptr] -> Some(Word));
    BLOCK; willow_blocking_rw_cell_write => ([Ptr, Word] -> None);
    // Scheduler-aware Mutex<T>: acquire/poll return a status
    // code (1 acquired, 0 pending, -1 recursive, -2 lost, -3 cancelled) and publish the
    // registration token through the out-parameter, so a parked acquire can
    // re-identify its own generation after a wake.
    // Native group records own rooted handles; they never move on the GC heap.
    NONE; willow_lock_group_new => ([] -> Some(Ptr));
    NONE; willow_lock_group_add => ([Ptr, Ptr, I32] -> None);
    SUSPEND; willow_lock_group_acquire => ([Ptr, Ptr] -> Some(I32));
    SUSPEND; willow_lock_group_poll => ([Ptr, I64] -> Some(I32));
    NONE; willow_lock_group_load => ([Ptr, I64] -> Some(Word));
    NONE; willow_lock_group_commit => ([Ptr, I64, Word] -> Some(I32));
    NONE; willow_lock_group_release => ([Ptr, I64] -> Some(I32));
    NONE; willow_lock_group_cancel => ([Ptr] -> None);
    ALLOC; willow_async_mutex_new => ([Word, I64] -> Some(Ptr));
    SUSPEND; willow_async_mutex_acquire => ([Ptr, Ptr] -> Some(I32));
    SUSPEND; willow_async_mutex_acquire_load => ([Ptr, Ptr, Ptr] -> Some(I32));
    SUSPEND; willow_async_mutex_poll_load => ([Ptr, I64, Ptr] -> Some(I32));
    SUSPEND; willow_async_mutex_poll => ([Ptr, I64] -> Some(I32));
    NONE; willow_async_mutex_load => ([Ptr, I64] -> Some(Word));
    NONE; willow_async_mutex_commit => ([Ptr, I64, Word] -> Some(I32));
    // Releasing ownership can wake a waiter and collect under scheduler GC stress.
    ALLOC; willow_async_mutex_commit_release => ([Ptr, I64, Word] -> Some(I32));
    ALLOC; willow_async_mutex_handoff => ([Ptr, I64, I64, I64, Ptr, Word] -> Some(I32));
    PANIC_ALLOC; willow_async_mutex_handoff_panic => ([Ptr, I32, I32] -> None);
    ALLOC; willow_async_mutex_release => ([Ptr, I64] -> Some(I32));
    ALLOC; willow_async_mutex_cancel => ([] -> Some(I32));
    PANIC_ALLOC; willow_async_mutex_recursive_panic => ([Ptr, I32, I32] -> None);
    NONE; willow_async_mutex_invalid_status => ([I32, I32] -> None);
    // Scheduler-aware RwLock<T>. Mode is 1=read, 2=write;
    // handoff wakes either one writer or the contiguous reader prefix.
    ALLOC; willow_async_rwlock_new => ([Word, I64] -> Some(Ptr));
    SUSPEND; willow_async_rwlock_acquire => ([Ptr, I32, Ptr] -> Some(I32));
    SUSPEND; willow_async_rwlock_poll => ([Ptr, I64] -> Some(I32));
    NONE; willow_async_rwlock_load => ([Ptr, I64] -> Some(Word));
    NONE; willow_async_rwlock_commit => ([Ptr, I64, Word] -> Some(I32));
    NONE; willow_async_rwlock_release => ([Ptr, I64] -> Some(I32));
    NONE; willow_async_rwlock_cancel => ([] -> Some(I32));
    PANIC_ALLOC; willow_async_rwlock_recursive_panic => ([Ptr, I32, I32] -> None);
    NONE; willow_async_rwlock_invalid_status => ([I32, I32] -> None);
    ALLOC; willow_channel_new => ([I64] -> Some(Ptr));
    PANIC_ALLOC; willow_channel_send_i64 => ([Ptr, I64] -> None);
    PANIC_ALLOC; willow_channel_send_bool => ([Ptr, I8] -> None);
    PANIC_ALLOC; willow_channel_send_f64 => ([Ptr, F64] -> None);
    PANIC_ALLOC; willow_channel_send_ptr => ([Ptr, Ptr] -> None);
    PANIC_ALLOC; willow_channel_recv_i64 => ([Ptr] -> Some(I64));
    PANIC_ALLOC; willow_channel_recv_bool => ([Ptr] -> Some(I8));
    PANIC_ALLOC; willow_channel_recv_f64 => ([Ptr] -> Some(F64));
    PANIC_ALLOC; willow_channel_recv_ptr => ([Ptr] -> Some(Ptr));
    PANIC_ALLOC; willow_channel_recv_opt_into => ([Ptr, Ptr] -> Some(I64));
    NONE; willow_channel_close => ([Ptr] -> None);
    SUSPEND; willow_channel_recv_ready => ([Ptr] -> Some(I32));
    SUSPEND_ALLOC; willow_channel_recv_take => ([Ptr, Ptr] -> Some(I32));
    ALLOC; willow_channel_unregister_waiter => ([Ptr] -> None);
    ALLOC; willow_channel_select_cleanup => ([Ptr, Ptr, I64] -> None);
    ALLOC; willow_channel_select_cleanup_many => ([Ptr, Ptr, Ptr, I64] -> None);
    ALLOC; willow_channel_select_probe => ([Ptr, Ptr, Ptr, Ptr] -> None);
    ALLOC; willow_channel_select_recv_probe => ([Ptr, Ptr] -> Some(I64));
    PANIC_ALLOC; willow_channel_new_bounded => ([I64, I64] -> Some(Ptr));
    NONE; willow_channel_send_ready => ([Ptr] -> Some(I32));
    PANIC_ALLOC; willow_channel_try_send_i64 => ([Ptr, I64] -> Some(I32));
    PANIC_ALLOC; willow_channel_try_send_bool => ([Ptr, I8] -> Some(I32));
    PANIC_ALLOC; willow_channel_try_send_f64 => ([Ptr, F64] -> Some(I32));
    PANIC_ALLOC; willow_channel_try_send_ptr => ([Ptr, Ptr] -> Some(I32));
    NONE; willow_select_rotation => ([] -> Some(I64));
    NONE; willow_monotonic_millis => ([] -> Some(I64));
    BLOCK; willow_sleep_until_monotonic => ([I64] -> None);
    NONE; willow_sched_unregister_task_waiter => ([I64] -> None);
    // --- GC roots ---
    NONE; willow_reserve_roots => ([I64] -> None);
    NONE; willow_push_root => ([Ptr] -> None);
    NONE; willow_pop_roots => ([I32] -> None);
    NONE; willow_root_depth => ([] -> Some(I32));
    // --- panic ---
    PANIC_ALLOC; willow_nil_deref => ([Ptr, I32, I32, Ptr] -> None);
    PANIC_ALLOC; willow_contract_i64 => ([I64, I64, I64, Ptr, I32, I32] -> Some(I64));
    PANIC_ALLOC; willow_contract_check => ([I64, I64, Ptr, I32, I32] -> None);
    PANIC_ALLOC; willow_int_div_panic => ([I64, Ptr, I32, I32] -> None);
    PANIC_ALLOC; willow_int_overflow_panic => ([I64, Ptr, I32, I32] -> None);
    NONE; willow_panic => ([Ptr] -> None);
    NONE; willow_main_fail => ([Ptr] -> None);
    NONE; willow_panic_at => ([Ptr, Ptr, I32, I32] -> None);
    PANIC_ALLOC; willow_panic_raise => ([Ptr, Ptr, I64, I64] -> None);
    ALLOC; willow_panic_locate => ([Ptr, I64, I64, I64] -> None);
    NONE; willow_unwind_reason => ([] -> Some(I32));
    NONE; willow_panic_active => ([] -> Some(I32));
    NONE; willow_panic_depth => ([] -> Some(I32));
    NONE; willow_panic_enter_defer => ([] -> None);
    NONE; willow_panic_leave_defer => ([] -> None);
    NONE; willow_panic_recover => ([] -> Some(Ptr));
    NONE; willow_panic_release_recovered => ([Ptr] -> None);
    NONE; willow_panic_finish_unhandled => ([] -> None);
    // --- debug call-chain stack ---
    NONE; willow_callstack_push => ([Ptr, I64, Ptr, I64, I32, I32] -> None);
    NONE; willow_callstack_push_pending => ([Ptr, I64, Ptr, I64, I32, I32] -> None);
    NONE; willow_callstack_activate => ([] -> None);
    NONE; willow_callstack_pop => ([] -> None);
    // --- debug fault site: source location for runtime-raised faults ---
    NONE; willow_fault_site_set => ([Ptr, I64, I64, I64] -> None);
    // Static UTF-8 name pointer/byte length; ordinary execution only. The
    // runtime records it only while a task-owned native stack is active.
    NONE; willow_stack_helper_set => ([Ptr, I64] -> None);
    NONE; willow_trace_site_set => ([Ptr, I64, Ptr, I64, I64, I64, I32] -> None);
    NONE; willow_fault_site_clear => ([] -> None);
    // --- reference debug metadata ---
    NONE; willow_debug_reference_call_scope_push => ([] -> None);
    NONE; willow_debug_reference_call => ([Ptr, I32, I32, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr] -> None);
    NONE; willow_debug_reference_call_clear => ([] -> None);
    // Async frame allocator + cooperative scheduler.
    // Imported so the async state-machine lowering can emit frame allocation and
    // cooperative spawn/poll/wake calls.
    ALLOC; willow_async_frame_alloc => ([I64, I64] -> Some(Ptr));
    ALLOC; willow_async_frame_alloc_bitmap => ([I64, I64, Ptr] -> Some(Ptr));
    NO_PREEMPT; willow_sched_spawn => ([Ptr, Ptr] -> Some(I64));
    NO_PREEMPT; willow_sched_require_single_worker_statics => ([] -> None);
    NONE; willow_sched_run => ([] -> Some(I64));
    NONE; willow_sched_run_until => ([I64] -> Some(I64));
    NONE; willow_sched_run_main => ([I64] -> Some(I64));
    NONE; willow_sched_run_until_deadline => ([I64] -> Some(I64));
    // Park/wake waits of a task on its native stack (synchronous fallback
    // outside one).
    SUSPEND_ALLOC; willow_shared_array_finish => ([Ptr] -> None);
    TASK_WAIT; willow_task_join => ([Ptr, I64] -> Some(I32));
    TASK_WAIT; willow_rust_bridge_async_join => ([Ptr, I64] -> Some(I32));
    TASK_WAIT; willow_task_sleep => ([I64] -> None);
    TASK_WAIT; willow_task_yield => ([] -> None);
    TASK_WAIT; willow_select_park => ([I64, I8] -> Some(I8));
    TASK_WAIT; willow_task_lock_park => ([I32, Ptr] -> None);
    NONE; willow_sched_wake => ([I64] -> None);
    NONE; willow_sched_cancel => ([I64] -> None);
    NONE; willow_sched_is_cancelled => ([I64] -> Some(I64));
    NONE; willow_sched_set_spawn_site => ([I64, Ptr, I64] -> None);
    NONE; willow_sched_set_cancel_fn => ([I64, Ptr] -> None);
    NONE; willow_sched_set_cancel_fn_cooperative => ([I64, Ptr, I32] -> None);
    IO_ALLOC; willow_fs_temp_path => ([Ptr] -> Some(Ptr));
    IO_BLOCK_ALLOC; willow_fs_read_to_string => ([Ptr] -> Some(Ptr));
    IO_BLOCK_ALLOC; willow_fs_write_string => ([Ptr, Ptr] -> Some(Ptr));
    IO_BLOCK_ALLOC; willow_fs_exists => ([Ptr] -> Some(I64));
    IO_BLOCK_ALLOC; willow_fs_remove_file => ([Ptr] -> Some(Ptr));
    IO_ALLOC; willow_fs_read_to_string_async => ([Ptr] -> Some(Ptr));
    IO_ALLOC; willow_fs_write_string_async => ([Ptr, Ptr] -> Some(Ptr));
    IO_ALLOC; willow_fs_exists_async => ([Ptr] -> Some(Ptr));
    IO_ALLOC; willow_fs_remove_file_async => ([Ptr] -> Some(Ptr));
    // --- scheduler-aware TCP (`std::net`) ---
    IO_BLOCK_ALLOC; willow_net_bind => ([Ptr] -> Some(Ptr));
    IO_ALLOC; willow_net_local_addr => ([Ptr] -> Some(Ptr));
    IO_ALLOC; willow_net_peer_addr => ([Ptr] -> Some(Ptr));
    IO_ALLOC; willow_net_shutdown => ([Ptr] -> Some(Ptr));
    IO_ALLOC; willow_net_connect_async => ([Ptr] -> Some(Ptr));
    IO_ALLOC; willow_net_accept_async => ([Ptr] -> Some(Ptr));
    IO_ALLOC; willow_net_read_bytes_async => ([Ptr, I64] -> Some(Ptr));
    IO_ALLOC; willow_net_write_bytes_async => ([Ptr, Ptr] -> Some(Ptr));
    IO_ALLOC; willow_net_read_async => ([Ptr, I64] -> Some(Ptr));
    IO_ALLOC; willow_net_write_async => ([Ptr, Ptr] -> Some(Ptr));
    // --- cancellation tokens and structured scopes ---
    ALLOC; willow_cancellation_token_new => ([] -> Some(Ptr));
    ALLOC; willow_cancellation_token_child => ([Ptr] -> Some(Ptr));
    ALLOC; willow_cancellation_token_attach => ([Ptr, Ptr] -> Some(Ptr));
    ALLOC; willow_cancellation_token_cancel => ([Ptr] -> None);
    NONE; willow_cancellation_token_is_cancelled => ([Ptr] -> Some(I64));
    ALLOC; willow_task_scope_new => ([] -> Some(Ptr));
    ALLOC; willow_task_scope_child => ([Ptr] -> Some(Ptr));
    ALLOC; willow_task_scope_add => ([Ptr, Ptr] -> Some(Ptr));
    ALLOC; willow_task_scope_cancel => ([Ptr] -> None);
    NONE; willow_task_scope_is_cancelled => ([Ptr] -> Some(I64));
    ALLOC; willow_task_scope_finish => ([Ptr] -> Some(Ptr));
    ALLOC; willow_task_scope_track => ([Ptr, Ptr] -> Some(I64));
    ALLOC; willow_task_scope_next_index => ([Ptr] -> Some(Ptr));
    // --- bounded parallel collection mapping ---
    // The mapper is a Willow function value: a managed object whose word 0
    // is the code the runtime calls with the value as trailing environment.
    PANIC_ALLOC; willow_parallel_map_i64 => ([Ptr, Ptr] -> Some(Ptr));
    NONE; willow_blocking_current_threads => ([] -> Some(I64));
    NONE; willow_blocking_active_jobs => ([] -> Some(I64));
    NONE; willow_blocking_completed_jobs => ([] -> Some(I64));
    // Bounded blocking-pool queue gauges.
    NONE; willow_blocking_queued_jobs => ([] -> Some(I64));
    NONE; willow_blocking_slot_waiters => ([] -> Some(I64));
    NONE; willow_blocking_queue_capacity => ([] -> Some(I64));
    // Scalar Rust bridge entry gate and contained-panic termination.
    IO_BLOCK; willow_native_symbol_v1 => ([Ptr, Ptr] -> Some(Ptr));
    ALLOC; willow_rust_bridge_async_spawn => ([Ptr, Ptr, Ptr, Ptr, I32] -> Some(Ptr));
    PANIC_ALLOC; willow_rust_bridge_fail => ([Ptr, I64] -> None);
    SUSPEND; willow_rust_bridge_run => ([I64, Ptr, Ptr] -> Some(I64));
    NONE; willow_rust_bridge_enter => ([I32] -> None);
    NONE; willow_rust_bridge_enter_nonblocking => ([I32] -> None);
    NONE; willow_rust_bridge_region_enter => ([] -> Some(I32));
    BLOCK; willow_rust_bridge_region_exit => ([I32] -> None);
    NONE; willow_rust_bridge_panic => ([] -> None);
    NONE; willow_rust_bridge_handle_error => ([I32, I64] -> None);
    NONE; willow_rust_bridge_panic_message => ([Ptr, I64] -> None);
    NONE; willow_debug_record_handle_output => ([I64, Ptr, Ptr, I64, I32] -> None);
    NONE; willow_rust_bridge_frame_new => ([] -> Some(Ptr));
    NONE; willow_rust_bridge_frame_drop => ([Ptr] -> None);
    NONE; willow_rust_bridge_root => ([Ptr, I64] -> None);
    NONE; willow_rust_bridge_string_data => ([I64, Ptr] -> None);
    // Revision 2: bytes_copy accepts packed Array<u8>, checks length once,
    // then copies N bytes into caller-owned native storage without a safepoint.
    // bytes_len also serves general numeric/reference arrays (element count).
    // buffer(string=0) copies native bytes into a rooted packed Array<u8>;
    // buffer(string!=0) validates UTF-8 and returns a rooted String.
    NONE; willow_rust_bridge_bytes_len => ([I64] -> Some(I64));
    NONE; willow_rust_bridge_bytes_copy => ([I64, Ptr, I64] -> None);
    ALLOC; willow_rust_bridge_buffer => ([Ptr, Ptr, I64, I32] -> Some(I64));
    ALLOC; willow_rust_bridge_array_new => ([Ptr, I64, I32] -> Some(I64));
    ALLOC; willow_rust_bridge_array_get => ([I64, I64] -> Some(I64));
    ALLOC; willow_rust_bridge_array_set => ([I64, I64, I64] -> None);
    ALLOC; willow_rust_bridge_record_new => ([Ptr, Ptr, I64, Ptr, I64] -> Some(I64));
    NONE; willow_rust_bridge_record_get => ([I64, I64, I32, Ptr] -> None);
    NONE; willow_rust_bridge_record_set => ([I64, I64, Ptr, I32, I32] -> None);
    NONE; willow_rust_bridge_tag => ([I64] -> Some(I64));
    NONE; willow_rust_bridge_payload => ([I64, I32, Ptr] -> None);
    ALLOC; willow_rust_bridge_enum_new => ([Ptr, I64, I64, Ptr, I64] -> Some(I64));
    ALLOC; willow_rust_bridge_enum => ([Ptr, I64, Ptr, I32, I32] -> Some(I64));
    NONE; willow_sched_current_task => ([] -> Some(I64));
    // Tag the running task with its function name for async stack traces: (name_ptr, name_len).
    //
    NONE; willow_sched_tag_current_task => ([Ptr, I64] -> None);
    SUSPEND; willow_sched_sleep => ([I64] -> None);
    SUSPEND; willow_sched_sleep_start => ([I64] -> Some(I64));
    NONE; willow_sched_yield => ([] -> None);
    SUSPEND; willow_sched_await => ([I64] -> Some(I32));
    NONE; willow_sched_task_state => ([I64] -> Some(I32));
    // --- frame-backed task status. Terminal status lives in
    // the async frame HEADER, so a holder of the task handle answers
    // await/result/is_cancelled with one Acquire load instead of a
    // scheduler-table lookup under the global lock. ---
    CONTINUATION; willow_frame_call => ([Ptr] -> Some(I32));
    CONTINUATION; willow_frame_enter => ([Ptr, Ptr, Ptr] -> Some(I32));
    CONTINUATION; willow_frame_resume => ([Ptr, Ptr] -> Some(I32));
    CONTINUATION; willow_frame_unwind => ([Ptr] -> None);
    SUSPEND_ALLOC; willow_frame_spawn => ([Ptr] -> Some(I64));
    SUSPEND_ALLOC; willow_frame_spawn_local => ([Ptr] -> Some(I64));
    SUSPEND_ALLOC; willow_local_executor_enter => ([] -> Some(I8));
    SUSPEND_ALLOC; willow_local_executor_exit => ([] -> None);
    NONE; willow_frame_status => ([Ptr] -> Some(I64));
    NONE; willow_frame_is_cancelled => ([Ptr] -> Some(I64));
    SUSPEND; willow_frame_await => ([Ptr, I64] -> Some(I32));
    PANIC_ALLOC; willow_frame_await_check => ([Ptr, I64] -> None);
    // --- preemption (preemption primitives, spec §7-9,22-23). Flags are native pointers.
    // Emitted by compiler-inserted safepoints in preemption support; declared here so
    // the runtime ABI surface + symbol-export tests cover them from stage 1. ---
    NONE; willow_preempt_task_budget => ([] -> Some(I64));
    NONE; willow_preempt_time_quantum_ms => ([] -> Some(I64));
    NONE; willow_preempt_flag_new => ([] -> Some(Ptr));
    NONE; willow_preempt_flag_free => ([Ptr] -> None);
    NONE; willow_preempt_request => ([Ptr] -> None);
    NONE; willow_preempt_clear => ([Ptr] -> None);
    NONE; willow_preempt_requested => ([Ptr] -> Some(I32));
    NONE; willow_preempt_begin => ([Ptr] -> None);
    NONE; willow_preempt_end => ([] -> None);
    PREEMPT; willow_preempt_check => ([] -> Some(I32));
    NONE; willow_gc_current_tlab => ([] -> Some(Ptr));
    TASK_STACK; willow_task_stack_enter => ([Ptr, Ptr] -> Some(I32));
    NONE; willow_task_stack_leave => ([] -> None);
    NO_PREEMPT; willow_sched_spawn_cooperative => ([Ptr, Ptr] -> Some(I64));
    PREEMPT; willow_sync_safepoint => ([] -> Some(I32));
    NONE; willow_async_poll_counter => ([] -> Some(Ptr));
    NONE; willow_sync_poll_counter => ([] -> Some(Ptr));
    NONE; willow_sync_cancelled => ([] -> Some(I32));
    NONE; willow_sync_cleanup_enter => ([] -> None);
    NONE; willow_sync_cleanup_leave => ([] -> None);
    PREEMPT; willow_sync_poll_cancel_cleanup => ([] -> None);
    NONE; willow_preempt_enter_no_preempt => ([] -> None);
    NONE; willow_preempt_leave_no_preempt => ([] -> None);
}

/// Look up one generated-code-facing runtime symbol.
///
/// Call emission uses this lookup for effect-sensitive decisions. Keeping the
/// signature and effects in the same row prevents a newly added runtime ABI
/// from silently inheriting `NONE` through a second, permissive name match.
pub fn runtime_symbol(name: &str) -> Option<&'static RuntimeSymbol> {
    RUNTIME_SYMBOLS.iter().find(|symbol| symbol.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_frame_schema_pins_pointer_offsets_and_gc_boundaries() {
        use AbiTy::{I64, Ptr};
        for (name, params, ret, effects) in [
            (
                names::willow_compiler_frame_prepare,
                &[Ptr, Ptr][..],
                Some(Ptr),
                ALLOC,
            ),
            (
                names::willow_compiler_frame_alloc,
                &[I64, Ptr][..],
                Some(Ptr),
                ALLOC,
            ),
            (
                names::willow_compiler_frame_enter,
                &[Ptr, I64, Ptr][..],
                Some(Ptr),
                NONE,
            ),
            (names::willow_compiler_frame_retire, &[Ptr][..], None, NONE),
        ] {
            let symbol = runtime_symbol(name).expect("compiler-frame symbol is registered");
            assert_eq!(symbol.params, params, "{name}");
            assert_eq!(symbol.ret, ret, "{name}");
            assert_eq!(symbol.effects(), effects, "{name}");
        }
        // Preparation can choose heap allocation, even for a known callee.
        // Enter only initializes reserved storage; retirement performs SATB
        // deletion and root release without GC allocation or suspension.
    }

    #[test]
    fn channel_send_commit_effects_include_panic_allocation() {
        for name in [
            names::willow_channel_try_send_i64,
            names::willow_channel_try_send_bool,
            names::willow_channel_try_send_f64,
            names::willow_channel_try_send_ptr,
        ] {
            assert_eq!(
                runtime_symbol(name).unwrap().effects(),
                PANIC_ALLOC,
                "{name}"
            );
        }
        assert_eq!(
            runtime_symbol(names::willow_channel_send_ready)
                .unwrap()
                .effects(),
            NONE
        );
    }

    #[test]
    fn the_aliases_spell_the_combinations_they_are_named_for() {
        assert_eq!(ALLOC, RuntimeEffects::MAY_ALLOCATE);
        assert!(PANIC_ALLOC.contains(ALLOC));
        assert!(PANIC_ALLOC.contains(RuntimeEffects::MAY_PANIC));
        assert!(BLOCK_ALLOC.contains(ALLOC));
        assert!(BLOCK_ALLOC.contains(BLOCK));
        // The remaining aliases deliberately do not imply allocation.
        assert!(!SUSPEND.contains(ALLOC));
        assert!(!PREEMPT.contains(ALLOC));
        assert!(!NO_PREEMPT.contains(ALLOC));
        assert!(NONE.is_empty());
    }
}

#[cfg(test)]
mod io_classification_tests {
    use super::*;
    #[test]
    fn io_contract_external_resource_inventory() {
        let mut classified = 0;
        for row in RUNTIME_SYMBOLS {
            let external = row.name.starts_with("willow_print")
                || row.name.starts_with("willow_fs_")
                || row.name.starts_with("willow_net_")
                || matches!(
                    row.name,
                    "willow_native_symbol_v1"
                        | "willow_runtime_args_len"
                        | "willow_runtime_args_array"
                        | "willow_runtime_program_name"
                        | "willow_runtime_arg"
                        | "willow_env_var"
                        | "willow_time_now_ns"
                );
            assert_eq!(
                row.effects.intersects(RuntimeEffects::MAY_IO),
                external,
                "{}",
                row.name
            );
            classified += usize::from(external);
        }
        assert_eq!(classified, 36);
        assert!(!RuntimeEffects::MAY_CHECKED_PANIC.intersects(RuntimeEffects::ALL));
        assert_eq!(RuntimeEffects::from_bit(6), RuntimeEffects::MAY_IO);
    }
}
