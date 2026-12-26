//! Pin the Rust side of the runtime ABI against the shared schema.
//!
//! Each assignment is checked at compilation: handles and callbacks must remain
//! native pointers while task IDs, lock tokens, counters, and generic payload
//! words retain their declared scalar widths. No runtime entry point is called.
//! This does not establish that storage layouts support 32-bit execution.
//!
//! The Rust types alone cannot tell a generic payload word from a fixed-width
//! integer: both are `i64`, and both lower to the same Cranelift type on every
//! supported target. The semantic tests below therefore pin the
//! [`AbiTy::Word`] / [`AbiTy::I64`] positions of each payload-carrying row in
//! [`willow_abi::RUNTIME_SYMBOLS`] against the order the runtime declares, so a
//! transposed row fails here instead of working by
//! coincidence until the two representations diverge.

use std::collections::BTreeSet;
use std::ffi::c_void;

use willow_abi::AbiTy::{self, F64, I8, I32, I64, Ptr, Word};
use willow_abi::runtime_symbol;
const RUNTIME_SYMBOLS: &[willow_abi::RuntimeSymbol] = willow_abi::RUNTIME_ABI.symbols;

use crate::{
    array, async_frame, async_mutex, async_rwlock, channel, future, gc, lock, map, parallel,
    scheduler, string, task,
};

/// The semantic parameter and return kinds the shared schema declares for
/// `name`, as the compiler will lower them.
fn schema(name: &str) -> (&'static [AbiTy], Option<AbiTy>) {
    let symbol = runtime_symbol(name).unwrap_or_else(|| panic!("{name} is not in RUNTIME_SYMBOLS"));
    (symbol.params, symbol.ret)
}

/// Assert one row of the shared schema, so a failure names the symbol.
#[track_caller]
fn assert_schema(name: &str, params: &[AbiTy], ret: Option<AbiTy>) {
    assert_eq!(schema(name), (params, ret), "{name}");
}

#[test]
fn scheduler_callbacks_and_frame_handles_are_native_pointers() {
    // Bidirectional assignments pin aliases, including their unsafe C ABI.
    fn poll_alias(callback: task::RuntimePollFn) -> unsafe extern "C" fn(*mut c_void) -> i32 {
        callback
    }
    fn cancel_alias(callback: task::RuntimeCancelFn) -> unsafe extern "C" fn(*mut c_void) {
        callback
    }
    let _: fn(unsafe extern "C" fn(*mut c_void) -> i32) -> task::RuntimePollFn = poll_alias;
    let _: fn(unsafe extern "C" fn(*mut c_void)) -> task::RuntimeCancelFn = cancel_alias;
    let _: unsafe extern "C" fn(task::RuntimePollFn, *mut c_void) -> u64 =
        scheduler::willow_sched_spawn;
    let _: unsafe extern "C" fn(u64, task::RuntimeCancelFn) = scheduler::willow_sched_set_cancel_fn;
    let _: unsafe extern "C" fn(u64, task::RuntimeCancelFn, i32) =
        scheduler::willow_sched_set_cancel_fn_cooperative;
    let _: extern "C" fn(u64) = scheduler::willow_sched_wake;
    let _: unsafe extern "C" fn(*const u64, usize) = scheduler::willow_sched_wake_many;
    let _: extern "C" fn() -> u64 = scheduler::willow_sched_current_task;
    let _: extern "C" fn() -> u64 = scheduler::willow_sched_active_workers;
    let _: unsafe extern "C" fn(*mut c_void, u64) -> i32 = scheduler::willow_frame_await;
    let _: unsafe extern "C" fn(*mut c_void, u64) -> i32 = scheduler::willow_task_join;
    let _: unsafe extern "C" fn(*mut c_void) = scheduler::willow_shared_array_finish;
    let _: extern "C" fn(i64) = scheduler::willow_task_sleep;
    let _: extern "C" fn() = scheduler::willow_task_yield;
    let _: extern "C" fn(i64, i8) -> i8 = scheduler::willow_select_park;
    let _: unsafe extern "C" fn(i32, *mut c_void) = scheduler::willow_task_lock_park;
    let _: extern "C" fn(i64, u64) -> *mut c_void = async_frame::willow_async_frame_alloc;
    let _: unsafe extern "C" fn(i64, i64, *const u64) -> *mut u8 =
        async_frame::willow_async_frame_alloc_bitmap;
}

#[test]
fn compiler_frame_entries_preserve_native_pointers_and_scalar_extents() {
    use crate::compiler_frame::{
        willow_compiler_frame_alloc, willow_compiler_frame_enter, willow_compiler_frame_prepare,
        willow_compiler_frame_retire,
    };
    // Assignments pin exact Rust constness, widths and unsafe C calling ABI.
    let _: unsafe extern "C" fn(*mut u8, *const u64) -> *mut u8 = willow_compiler_frame_prepare;
    let _: unsafe extern "C" fn(i64, *const u64) -> *mut u8 = willow_compiler_frame_alloc;
    let _: unsafe extern "C" fn(*mut u8, i64, *const u64) -> *mut u8 = willow_compiler_frame_enter;
    let _: unsafe extern "C" fn(*mut u8) = willow_compiler_frame_retire;
    // Schema positions additionally distinguish native pointers from generic
    // words and fixed-width capacity/offset scalars on every target.
    assert_schema("willow_compiler_frame_prepare", &[Ptr, Ptr], Some(Ptr));
    assert_schema("willow_compiler_frame_alloc", &[I64, Ptr], Some(Ptr));
    assert_schema("willow_compiler_frame_enter", &[Ptr, I64, Ptr], Some(Ptr));
    assert_schema("willow_compiler_frame_retire", &[Ptr], None);
}

#[test]
fn lock_coupling_abi_preserves_pointer_offsets_and_storage_word() {
    let _: unsafe extern "C" fn(*mut u8, i64, i64, i64, *mut u8, i64) -> i32 =
        crate::async_mutex::willow_async_mutex_handoff;
    assert_schema(
        "willow_async_mutex_handoff",
        &[Ptr, I64, I64, I64, Ptr, Word],
        Some(I32),
    );
    let _: unsafe extern "C" fn(*const u8, i32, i32) =
        crate::async_mutex::willow_async_mutex_handoff_panic;
    assert_schema("willow_async_mutex_handoff_panic", &[Ptr, I32, I32], None);
}

#[test]
fn parallel_mapper_is_a_managed_function_value() {
    fn mapper_alias(callback: parallel::I64Mapper) -> unsafe extern "C" fn(i64, *mut u8) -> i64 {
        callback
    }
    let _: fn(unsafe extern "C" fn(i64, *mut u8) -> i64) -> parallel::I64Mapper = mapper_alias;
    let _: unsafe extern "C" fn(*mut u8, *mut u8) -> *mut c_void =
        parallel::willow_parallel_map_i64;
}

#[test]
fn gc_objects_metadata_and_root_slots_are_pointers() {
    let _: extern "C" fn(i64) -> *mut u8 = gc::willow_alloc;
    let _: unsafe extern "C" fn(i64, i64) -> *mut u8 = gc::willow_alloc_object;
    let _: extern "C" fn(i64, u64) -> *mut u8 = gc::willow_alloc_typed;
    let _: unsafe extern "C" fn(i64, i64, *const u64) -> *mut u8 = gc::willow_gc_alloc_bitmap;
    let _: unsafe extern "C" fn(*mut *mut u8) = gc::willow_push_root;
    let _: unsafe extern "C" fn(*mut u8) = gc::willow_gc_add_runtime_root;
    let _: unsafe extern "C" fn(*mut u8) = gc::willow_gc_remove_runtime_root;
    let _: unsafe extern "C" fn(*mut *mut u8) = gc::willow_gc_add_runtime_root_slot;
    let _: unsafe extern "C" fn(*mut *mut u8) = gc::willow_gc_remove_runtime_root_slot;
    let _: unsafe extern "C" fn(*mut u8, *mut u8, *mut u8, i64) = gc::willow_gc_write_barrier;
    let _: unsafe extern "C" fn(*mut u8, *mut u8, *mut u8, *mut u8, i64) =
        gc::willow_gc_array_write_barrier;
    let _: unsafe extern "C" fn(*mut u8) = gc::willow_gc_publish_stored_value;
    let _: extern "C" fn() -> i64 = gc::willow_gc_allocated_bytes;
    let _: extern "C" fn(u64) -> u64 = gc::willow_gc_set_memory_limit;
    assert_schema("willow_gc_set_memory_limit", &[I64], Some(I64));
}

#[test]
fn collection_handles_are_pointers_and_payload_words_remain_i64() {
    let _: unsafe extern "C" fn(
        *const std::sync::atomic::AtomicPtr<u8>,
        *const u8,
        i64,
    ) -> *mut u8 = string::willow_string_literal_slot;
    assert_schema("willow_string_literal_slot", &[Ptr, Ptr, I64], Some(Ptr));
    let _: unsafe extern "C" fn(
        *const std::sync::atomic::AtomicPtr<u8>,
        *const u8,
        *const u8,
        *const u8,
        u64,
    ) -> *mut u8 = crate::function_value::willow_function_value_slot;
    assert_schema(
        "willow_function_value_slot",
        &[Ptr, Ptr, Ptr, Ptr, I64],
        Some(Ptr),
    );
    let _: unsafe extern "C" fn(*const u8, i64) -> *mut u8 = string::willow_string_alloc;
    let _: unsafe extern "C" fn(*const u8, *const u8) -> *mut u8 = string::willow_string_concat;
    let _: unsafe extern "C" fn(*mut u64, i64) -> *mut u8 = string::willow_string_concat_n;
    let _: unsafe extern "C" fn(*const u8, *const u8) -> i64 = string::willow_string_eq;
    let _: unsafe extern "C" fn(*const u8, *const u8, i64) -> i64 =
        string::willow_string_eq_literal;
    assert_schema("willow_string_eq_literal", &[Ptr, Ptr, I64], Some(I64));
    let _: unsafe extern "C" fn(*const u8, *const u8) -> i64 = string::willow_string_cmp;
    let _: unsafe extern "C" fn(*const u8) -> i64 = string::willow_string_len;
    assert_schema("willow_string_len", &[Ptr], Some(I64));
    let _: unsafe extern "C" fn(i64, i64) -> *mut u8 = array::willow_array_new;
    let _: unsafe extern "C" fn(*mut u8) -> *mut u8 = array::willow_array_copy_scalar_pairs;
    let _: unsafe extern "C" fn(*mut u8, *mut i64) = array::willow_array_pop_scalar_pair_into;
    assert_schema("willow_array_pop_scalar_pair_into", &[Ptr, Ptr], None);
    assert_schema("willow_array_copy_scalar_pairs", &[Ptr], Some(Ptr));
    let _: unsafe extern "C" fn(*mut u8) -> i64 = array::willow_array_len;
    let _: unsafe extern "C" fn(*mut u8, i64) -> i64 = array::willow_array_get;
    let _: unsafe extern "C" fn(*mut u8, i64, i64) = array::willow_array_set;
    let _: unsafe extern "C" fn(*mut u8, i64) -> *mut u8 = array::willow_array_element_addr;
    let _: extern "C" fn(i64, i64, i64) -> *mut u8 = map::willow_map_new;
    let _: unsafe extern "C" fn(*mut u8, i64, i64, i64, i64) = map::willow_map_insert;
    let _: unsafe extern "C" fn(*mut u8, i64, i64, i64) -> i64 = map::willow_map_increment;
    assert_schema("willow_map_increment", &[Ptr, Word, I64, I64], Some(I64));
    let _: unsafe extern "C" fn(*mut u8, i64, i64, i64) -> *mut u8 = map::willow_map_get;
    let _: unsafe extern "C" fn(*mut u8, i64, i64, *mut i64) -> i64 = map::willow_map_get_into;
    let _: unsafe extern "C" fn(*mut u8, i64, i64, *mut i64) -> i64 = map::willow_map_remove_into;
    let _: unsafe extern "C" fn(*mut u8, i64, i64) -> *mut u8 = map::willow_map_snapshot;
}

#[test]
fn string_methods_abi_signatures() {
    let _: unsafe extern "C" fn(*const u8, i64) -> i64 = string::willow_string_byte_at;
    assert_schema("willow_string_byte_at", &[Ptr, I64], Some(I64));
    let _: unsafe extern "C" fn(*mut u8, i64, i64) -> *mut u8 = string::willow_string_substring;
    assert_schema("willow_string_substring", &[Ptr, I64, I64], Some(Ptr));
    let _: unsafe extern "C" fn(*mut u8, i64) -> *mut u8 = string::willow_string_repeat;
    assert_schema("willow_string_repeat", &[Ptr, I64], Some(Ptr));
    let _: unsafe extern "C" fn(*mut u8, *const u8) -> *mut u8 = string::willow_string_split;
    assert_schema("willow_string_split", &[Ptr, Ptr], Some(Ptr));
    let _: unsafe extern "C" fn(*mut u8) -> *mut u8 = string::willow_string_trim;
    assert_schema("willow_string_trim", &[Ptr], Some(Ptr));
    for (name, function) in [
        (
            "willow_string_trim_start",
            string::willow_string_trim_start as unsafe extern "C" fn(*mut u8) -> *mut u8,
        ),
        ("willow_string_trim_end", string::willow_string_trim_end),
        ("willow_string_to_lower", string::willow_string_to_lower),
        ("willow_string_to_upper", string::willow_string_to_upper),
    ] {
        let _: unsafe extern "C" fn(*mut u8) -> *mut u8 = function;
        assert_schema(name, &[Ptr], Some(Ptr));
    }
    let _: unsafe extern "C" fn(*mut u8, *mut u8, *mut u8) -> *mut u8 =
        string::willow_string_replace;
    assert_schema("willow_string_replace", &[Ptr, Ptr, Ptr], Some(Ptr));
    for (name, function) in [
        (
            "willow_string_contains",
            string::willow_string_contains as unsafe extern "C" fn(*const u8, *const u8) -> i64,
        ),
        ("willow_string_find", string::willow_string_find),
        ("willow_string_ends_with", string::willow_string_ends_with),
        (
            "willow_string_starts_with",
            string::willow_string_starts_with,
        ),
    ] {
        let _: unsafe extern "C" fn(*const u8, *const u8) -> i64 = function;
        assert_schema(name, &[Ptr, Ptr], Some(I64));
    }
}

#[test]
fn scalar_width_conversion_abi_signatures() {
    let _: extern "C" fn(i64, i64) -> *mut u8 = string::willow_scalar_to_string;
    assert_schema("willow_scalar_to_string", &[I64, I64], Some(Ptr));
    let _: unsafe extern "C" fn(*mut u8, i64, *mut u64) -> u8 = string::willow_scalar_parse;
    assert_schema("willow_scalar_parse", &[Ptr, I64, Ptr], Some(I8));
    assert_eq!(
        runtime_symbol("willow_scalar_parse").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
}

// --- semantic kinds: generic payload `Word` vs fixed-width `I64` ---
//
// Every payload-carrying row is stated twice: the Rust `extern "C"` type,
// which the compiler checks, and the `AbiTy` row the schema must carry, which
// the Rust type cannot express because `Word` and `I64` are both `i64`.

/// The semantic row of every ABI symbol that moves a generic payload word, in
/// the order the runtime declares it. This is the single list the per-row and
/// exhaustiveness checks both read, so a row cannot be counted as pinned
/// without its kinds being asserted.
const WORD_PINS: &[(&str, &[AbiTy], Option<AbiTy>)] = &[
    // (arr, index) -> word; (arr, index, word); (arr, word); (arr) -> word.
    ("willow_array_get", &[Ptr, I64], Some(Word)),
    ("willow_array_set", &[Ptr, I64, Word], None),
    ("willow_array_push", &[Ptr, Word], None),
    ("willow_array_push_scalar_pairs", &[Ptr, Word], None),
    ("willow_array_push_owned_pair", &[Ptr, Word], None),
    ("willow_array_pop", &[Ptr], Some(Word)),
    // (map, key_word, key_is_ref, val_word, val_is_ref): the flag for a word
    // follows that word. The old schema `[Ptr, Word, Word, I64, I64]` only
    // linked because both kinds lower to I64.
    ("willow_map_insert", &[Ptr, Word, I64, Word, I64], None),
    // (map, key_word, key_is_ref, use_niche) and (map, key_word, key_is_ref).
    ("willow_map_get", &[Ptr, Word, I64, I64], Some(Ptr)),
    ("willow_map_increment", &[Ptr, Word, I64, I64], Some(I64)),
    ("willow_map_get_into", &[Ptr, Word, I64, Ptr], Some(I64)),
    ("willow_map_remove_into", &[Ptr, Word, I64, Ptr], Some(I64)),
    ("willow_map_contains", &[Ptr, Word, I64], Some(I64)),
    // Cells: new(value_word, is_ref); get/read(handle) -> word;
    // set/write(handle, word).
    ("willow_blocking_cell_new", &[Word, I64], Some(Ptr)),
    ("willow_blocking_cell_get", &[Ptr], Some(Word)),
    ("willow_blocking_cell_set", &[Ptr, Word], None),
    ("willow_blocking_rw_cell_new", &[Word, I64], Some(Ptr)),
    ("willow_blocking_rw_cell_read", &[Ptr], Some(Word)),
    ("willow_blocking_rw_cell_write", &[Ptr, Word], None),
    // Scheduler locks: new(value_word, is_ref); load(handle, token) -> word;
    // commit(handle, token, word).
    ("willow_async_mutex_new", &[Word, I64], Some(Ptr)),
    ("willow_async_mutex_load", &[Ptr, I64], Some(Word)),
    ("willow_async_mutex_commit", &[Ptr, I64, Word], Some(I32)),
    // (frame, handle_off, token_off, phase_off, next, storage_word) -> status.
    (
        "willow_async_mutex_handoff",
        &[Ptr, I64, I64, I64, Ptr, Word],
        Some(I32),
    ),
    ("willow_lock_group_load", &[Ptr, I64], Some(Word)),
    ("willow_lock_group_commit", &[Ptr, I64, Word], Some(I32)),
    (
        "willow_async_mutex_commit_release",
        &[Ptr, I64, Word],
        Some(I32),
    ),
    ("willow_async_rwlock_new", &[Word, I64], Some(Ptr)),
    ("willow_async_rwlock_load", &[Ptr, I64], Some(Word)),
    ("willow_async_rwlock_commit", &[Ptr, I64, Word], Some(I32)),
];

#[test]
fn word_carrying_rows_keep_i64_payload_types_in_rust() {
    let _: unsafe extern "C" fn(*mut u8, i64) -> i64 = array::willow_array_get;
    let _: unsafe extern "C" fn(*mut u8, i64, i64) = array::willow_array_set;
    let _: unsafe extern "C" fn(*mut u8, i64) = array::willow_array_push;
    let _: unsafe extern "C" fn(*mut u8, i64) = array::willow_array_push_scalar_pairs;
    let _: unsafe extern "C" fn(*mut u8, i64) = array::willow_array_push_owned_pair;
    let _: unsafe extern "C" fn(*mut u8) -> i64 = array::willow_array_pop;
    let _: unsafe extern "C" fn(*mut u8, i64, i64, i64, i64) = map::willow_map_insert;
    let _: unsafe extern "C" fn(*mut u8, i64, i64, i64) -> *mut u8 = map::willow_map_get;
    let _: unsafe extern "C" fn(*mut u8, i64, i64, *mut i64) -> i64 = map::willow_map_get_into;
    let _: unsafe extern "C" fn(*mut u8, i64, i64, *mut i64) -> i64 = map::willow_map_remove_into;
    let _: unsafe extern "C" fn(*mut u8, i64, i64) -> *mut u8 = map::willow_map_snapshot;
    let _: unsafe extern "C" fn(*mut u8, i64, i64) -> i64 = map::willow_map_contains;
    let _: unsafe extern "C" fn(i64, i64) -> *mut c_void = lock::willow_blocking_cell_new;
    let _: unsafe extern "C" fn(*mut c_void) -> i64 = lock::willow_blocking_cell_get;
    let _: unsafe extern "C" fn(*mut c_void, i64) = lock::willow_blocking_cell_set;
    let _: unsafe extern "C" fn(i64, i64) -> *mut c_void = lock::willow_blocking_rw_cell_new;
    let _: unsafe extern "C" fn(*mut c_void) -> i64 = lock::willow_blocking_rw_cell_read;
    let _: unsafe extern "C" fn(*mut c_void, i64) = lock::willow_blocking_rw_cell_write;
    let _: unsafe extern "C" fn(i64, i64) -> *mut c_void = async_mutex::willow_async_mutex_new;
    let _: unsafe extern "C" fn(*mut c_void, i64) -> i64 = async_mutex::willow_async_mutex_load;
    let _: unsafe extern "C" fn(*mut c_void, i64, i64) -> i32 =
        async_mutex::willow_async_mutex_commit;
    let _: unsafe extern "C" fn(*mut c_void, i64, i64) -> i32 =
        async_mutex::willow_async_mutex_commit_release;
    let _: unsafe extern "C" fn(*mut c_void, i64) -> i64 =
        crate::lock_group::willow_lock_group_load;
    let _: unsafe extern "C" fn(*mut c_void, i64, i64) -> i32 =
        crate::lock_group::willow_lock_group_commit;
    let _: unsafe extern "C" fn(i64, i64) -> *mut c_void = async_rwlock::willow_async_rwlock_new;
    let _: unsafe extern "C" fn(*mut c_void, i64) -> i64 = async_rwlock::willow_async_rwlock_load;
    let _: unsafe extern "C" fn(*mut c_void, i64, i64) -> i32 =
        async_rwlock::willow_async_rwlock_commit;
}

#[test]
fn word_pins_match_the_shared_schema() {
    assert_ne!(Word, I64, "the semantic kinds must stay distinguishable");
    for (name, params, ret) in WORD_PINS {
        assert!(
            params.contains(&Word) || *ret == Some(Word),
            "{name} is pinned as payload-carrying but states no Word"
        );
        assert_schema(name, params, *ret);
    }
}

#[test]
fn every_word_carrying_row_is_pinned_by_the_runtime() {
    // Exhaustive: a new row that moves a generic payload word across the ABI
    // must be added to WORD_PINS (and so have its kinds asserted), so the
    // Word/I64 order is stated by the side that defines it.
    let pinned: BTreeSet<&str> = WORD_PINS.iter().map(|(name, _, _)| *name).collect();
    assert_eq!(pinned.len(), WORD_PINS.len(), "WORD_PINS repeats a symbol");
    let declared: BTreeSet<&str> = RUNTIME_SYMBOLS
        .iter()
        .filter(|symbol| symbol.params.contains(&Word) || symbol.ret == Some(Word))
        .map(|symbol| symbol.name)
        .collect();
    assert_eq!(
        declared, pinned,
        "rows carrying AbiTy::Word drifted from the runtime's semantic pins"
    );
}

#[test]
fn payload_free_collection_and_lock_rows_stay_i64() {
    // Constructors, lengths, indexes and lock tokens next to the Word rows
    // above carry kind tags, flags and ids only, never a payload word.
    let _: unsafe extern "C" fn(i64, i64) -> *mut u8 = array::willow_array_new;
    let _: unsafe extern "C" fn(*mut u8, i64) -> *mut u8 = array::willow_array_element_addr;
    let _: extern "C" fn(i64, i64, i64) -> *mut u8 = map::willow_map_new;
    let _: unsafe extern "C" fn(i64, i64) -> *mut u8 = array::willow_array_new_literal;
    assert_schema("willow_array_new_literal", &[I64, I64], Some(Ptr));
    assert_schema("willow_array_new", &[I64, I64], Some(Ptr));
    assert_schema("willow_array_len", &[Ptr], Some(I64));
    assert_schema("willow_array_element_addr", &[Ptr, I64], Some(Ptr));
    assert_schema("willow_map_new", &[I64, I64, I64], Some(Ptr));
    assert_schema("willow_map_snapshot", &[Ptr, I64, I64], Some(Ptr));
    for lock in ["mutex", "rwlock"] {
        assert_schema(&format!("willow_async_{lock}_poll"), &[Ptr, I64], Some(I32));
        assert_schema(
            &format!("willow_async_{lock}_release"),
            &[Ptr, I64],
            Some(I32),
        );
    }
}

#[test]
fn typed_scalar_rows_never_carry_a_word() {
    // Scalar-typed channel, atomic and future entry points are monomorphic
    // `i64` payloads with `_ptr`/`_bool`/`_f64` siblings; they are `I64`, not
    // `Word`, and their pointer siblings are `Ptr`.
    let _: unsafe extern "C" fn(*mut c_void, i64) = channel::willow_channel_send_i64;
    let _: unsafe extern "C" fn(*mut c_void, *mut c_void) = channel::willow_channel_send_ptr;
    assert_schema("willow_channel_send_i64", &[Ptr, I64], None);
    assert_schema("willow_channel_send_ptr", &[Ptr, Ptr], None);
    assert_schema("willow_channel_recv_i64", &[Ptr], Some(I64));
    assert_schema("willow_channel_recv_ptr", &[Ptr], Some(Ptr));
    // (channel, out_payload) -> tag: 0 `Some`, 1 closed and drained.
    assert_schema("willow_channel_recv_opt_into", &[Ptr, Ptr], Some(I64));
    // (channel, out_payload) -> 1 taken, 2 closed and drained, 0 parked.
    assert_schema("willow_channel_recv_take", &[Ptr, Ptr], Some(I32));
    assert_schema("willow_channel_send_bool", &[Ptr, I8], None);
    assert_schema("willow_channel_send_f64", &[Ptr, F64], None);
    assert_schema("willow_atomic_i64_new", &[I64], Some(Ptr));
    assert_schema("willow_atomic_i64_swap", &[Ptr, I64], Some(I64));
    assert_schema("willow_future_ready_i64", &[I64], Some(Ptr));
    assert_schema("willow_future_ready_ptr", &[Ptr], Some(Ptr));
    assert_schema("willow_future_await_i64", &[Ptr], Some(I64));
}

#[test]
fn flags_ids_and_sizes_are_i64_next_to_native_pointers() {
    // Rows that mix pointers with fixed-width integers, pinned so a pointer
    // and an integer cannot swap places behind identical 64-bit lowering.
    assert_schema(
        "willow_gc_alloc_slow",
        &[Ptr, I64, I64, I64, I64],
        Some(Ptr),
    );
    assert_schema("willow_gc_alloc_bitmap", &[I64, I64, Ptr], Some(Ptr));
    assert_schema("willow_gc_write_barrier", &[Ptr, Ptr, Ptr, I64], None);
    assert_schema(
        "willow_gc_array_write_barrier",
        &[Ptr, Ptr, Ptr, Ptr, I64],
        None,
    );
    assert_schema("willow_gc_publish_stored_value", &[Ptr], None);
    assert_schema("willow_gc_stats_snapshot", &[I64, Ptr, I64], Some(I64));
    assert_schema("willow_string_alloc", &[Ptr, I64], Some(Ptr));
    assert_schema("willow_sched_spawn", &[Ptr, Ptr], Some(I64));
    assert_schema("willow_sched_set_spawn_site", &[I64, Ptr, I64], None);
    assert_schema(
        "willow_sched_set_cancel_fn_cooperative",
        &[I64, Ptr, I32],
        None,
    );
    assert_schema("willow_frame_await", &[Ptr, I64], Some(I32));
    assert_schema("willow_task_join", &[Ptr, I64], Some(I32));
    assert_schema("willow_shared_array_finish", &[Ptr], None);
    assert_schema("willow_task_sleep", &[I64], None);
    assert_schema("willow_task_yield", &[], None);
    assert_schema("willow_select_park", &[I64, I8], Some(I8));
    assert_schema("willow_task_lock_park", &[I32, Ptr], None);
    assert_schema(
        "willow_callstack_push",
        &[Ptr, I64, Ptr, I64, I32, I32],
        None,
    );
    assert_schema("willow_panic_raise", &[Ptr, Ptr, I64, I64], None);
    assert_schema("willow_async_frame_alloc", &[I64, I64], Some(Ptr));
    assert_schema(
        "willow_async_frame_alloc_bitmap",
        &[I64, I64, Ptr],
        Some(Ptr),
    );
    assert_schema("willow_parallel_map_i64", &[Ptr, Ptr], Some(Ptr));
}

#[test]
fn legacy_future_release_schema() {
    let _: unsafe extern "C" fn(*mut c_void) = future::willow_future_release_void;
    let _: unsafe extern "C" fn(*mut c_void) = future::willow_future_release_i64;
    let _: unsafe extern "C" fn(*mut c_void) = future::willow_future_release_bool;
    let _: unsafe extern "C" fn(*mut c_void) = future::willow_future_release_f64;
    let _: unsafe extern "C" fn(*mut c_void) = future::willow_future_release_ptr;
    for suffix in ["void", "i64", "bool", "f64", "ptr"] {
        let name = format!("willow_future_release_{suffix}");
        assert_schema(&name, &[Ptr], None);
        assert_eq!(
            runtime_symbol(&name).unwrap().effects(),
            willow_abi::RuntimeEffects::NONE
        );
    }
}

#[test]
fn future_pointer_and_scalar_payloads_have_distinct_signatures() {
    let _: extern "C" fn(*mut c_void) -> *mut c_void = future::willow_future_ready_ptr;
    let _: extern "C" fn(*mut c_void) -> *mut c_void = future::willow_future_await_ptr;
    let _: extern "C" fn() -> *mut c_void = future::willow_future_pending_ptr;
    let _: extern "C" fn(*mut c_void) -> u8 = future::willow_future_is_ready_ptr;
    let _: extern "C" fn(i64) -> *mut c_void = future::willow_future_ready_i64;
    let _: extern "C" fn(*mut c_void) -> i64 = future::willow_future_await_i64;
    let _: extern "C" fn(u8) -> *mut c_void = future::willow_future_ready_bool;
    let _: extern "C" fn(*mut c_void) -> u8 = future::willow_future_await_bool;
    let _: extern "C" fn(f64) -> *mut c_void = future::willow_future_ready_f64;
    let _: extern "C" fn(*mut c_void) -> f64 = future::willow_future_await_f64;
}

#[test]
fn channel_pointer_and_scalar_payloads_have_distinct_signatures() {
    let _: unsafe extern "C" fn(*const *mut *mut c_void, *const u8, *mut u8, usize) =
        channel::willow_channel_select_probe;
    assert_schema("willow_channel_select_probe", &[Ptr, Ptr, Ptr, Ptr], None);
    let _: unsafe extern "C" fn(*const *mut *mut c_void, usize) -> i64 =
        channel::willow_channel_select_recv_probe;
    assert_schema("willow_channel_select_recv_probe", &[Ptr, Ptr], Some(I64));
    let _: unsafe extern "C" fn(*const *mut *mut c_void, usize, *mut c_void, i64) =
        channel::willow_channel_select_cleanup_many;
    assert_schema(
        "willow_channel_select_cleanup_many",
        &[Ptr, Ptr, Ptr, I64],
        None,
    );
    let _: extern "C" fn(i64, i64) -> *mut c_void = channel::willow_channel_new_bounded;
    let _: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32 =
        channel::willow_channel_try_send_ptr;
    let _: unsafe extern "C" fn(*mut c_void, *mut c_void) = channel::willow_channel_send_ptr;
    let _: unsafe extern "C" fn(*mut c_void) -> *mut c_void = channel::willow_channel_recv_ptr;
    let _: unsafe extern "C" fn(*mut c_void, *mut i64) -> i64 =
        channel::willow_channel_recv_opt_into;
    let _: unsafe extern "C" fn(*mut c_void, *mut i64) -> i32 = channel::willow_channel_recv_take;
    let _: unsafe extern "C" fn(*mut c_void, i64) = channel::willow_channel_send_i64;
    let _: unsafe extern "C" fn(*mut c_void) -> i64 = channel::willow_channel_recv_i64;
    let _: unsafe extern "C" fn(*mut c_void, u8) = channel::willow_channel_send_bool;
    let _: unsafe extern "C" fn(*mut c_void) -> u8 = channel::willow_channel_recv_bool;
    let _: unsafe extern "C" fn(*mut c_void, f64) = channel::willow_channel_send_f64;
    let _: unsafe extern "C" fn(*mut c_void) -> f64 = channel::willow_channel_recv_f64;
}

#[test]
fn lock_handles_are_pointers_and_tokens_and_payloads_remain_i64() {
    let _: unsafe extern "C" fn(i64, i64) -> *mut c_void = lock::willow_blocking_cell_new;
    let _: unsafe extern "C" fn(*mut c_void) -> i64 = lock::willow_blocking_cell_get;
    let _: unsafe extern "C" fn(*mut c_void, i64) = lock::willow_blocking_cell_set;
    let _: unsafe extern "C" fn(i64, i64) -> *mut c_void = async_mutex::willow_async_mutex_new;
    let _: unsafe extern "C" fn(*mut c_void, *mut i64) -> i32 =
        async_mutex::willow_async_mutex_acquire;
    let _: unsafe extern "C" fn(*mut c_void, i64) -> i32 = async_mutex::willow_async_mutex_poll;
    let _: unsafe extern "C" fn(*mut c_void, i64) -> i64 = async_mutex::willow_async_mutex_load;
    let _: unsafe extern "C" fn(*mut c_void, i64, i64) -> i32 =
        async_mutex::willow_async_mutex_commit;
    let _: unsafe extern "C" fn(i64, i64) -> *mut c_void = async_rwlock::willow_async_rwlock_new;
    let _: unsafe extern "C" fn(*mut c_void, i32, *mut i64) -> i32 =
        async_rwlock::willow_async_rwlock_acquire;
    let _: unsafe extern "C" fn(*mut c_void, i64) -> i32 = async_rwlock::willow_async_rwlock_poll;
    let _: unsafe extern "C" fn(*mut c_void, i64) -> i64 = async_rwlock::willow_async_rwlock_load;
    let _: unsafe extern "C" fn(*mut c_void, i64, i64) -> i32 =
        async_rwlock::willow_async_rwlock_commit;
}

#[test]
fn interface_dispatch_layout_matches_native_pointer_aggregate() {
    #[repr(C)]
    struct InterfaceBox {
        object: *mut c_void,
        vtable: *const c_void,
    }
    let pointer_bytes = std::mem::size_of::<*const c_void>() as u32;
    assert_eq!(
        willow_abi::schema::SharedLayout::InterfaceBox.size(pointer_bytes) as usize,
        std::mem::size_of::<InterfaceBox>()
    );
    assert_eq!(
        willow_abi::schema::SharedLayout::InterfaceBox
            .field_offset(0, pointer_bytes)
            .unwrap() as usize,
        std::mem::offset_of!(InterfaceBox, object)
    );
    assert_eq!(
        willow_abi::schema::SharedLayout::InterfaceBox
            .field_offset(1, pointer_bytes)
            .unwrap() as usize,
        std::mem::offset_of!(InterfaceBox, vtable)
    );
}

#[test]
fn lazy_task_stack_entrypoints_keep_pointer_callback_abi() {
    let _: unsafe extern "C" fn(crate::task::RuntimePollFn, *mut c_void) -> i64 =
        crate::scheduler::willow_sched_spawn_cooperative;
    let _: unsafe extern "C" fn(crate::task::RuntimePollFn, *mut c_void) -> i32 =
        crate::scheduler::willow_task_stack_enter;
    let _: extern "C" fn() -> *mut crate::gc::GcTlabState = crate::gc::willow_gc_current_tlab;
    let _: extern "C" fn() = crate::scheduler::willow_task_stack_leave;
}

#[test]
fn tlab_storage_size_matches_target_contract() {
    let width = std::mem::size_of::<usize>() as u32;
    assert_eq!(
        willow_abi::tlab::state_size(width) as usize,
        std::mem::size_of::<crate::gc::GcTlabState>()
    );
}

#[test]
fn survivor_counter_abi() {
    let _: extern "C" fn() -> i64 = gc::willow_gc_survivor_copies;
    assert_schema("willow_gc_survivor_copies", &[], Some(I64));
    let _: extern "C" fn() -> i64 = gc::willow_gc_survivor_bytes;
    assert_schema("willow_gc_survivor_bytes", &[], Some(I64));
    let _: extern "C" fn() -> i64 = gc::willow_gc_tenured_objects;
    assert_schema("willow_gc_tenured_objects", &[], Some(I64));
    let _: extern "C" fn() -> i64 = gc::willow_gc_tenured_bytes;
    assert_schema("willow_gc_tenured_bytes", &[], Some(I64));
    let _: extern "C" fn() -> i64 = gc::willow_gc_pinned_promotions;
    assert_schema("willow_gc_pinned_promotions", &[], Some(I64));
    let _: extern "C" fn() -> i64 = gc::willow_gc_survivor_space_reserved;
    assert_schema("willow_gc_survivor_space_reserved", &[], Some(I64));
    let _: extern "C" fn() -> i64 = gc::willow_gc_survivor_space_live;
    assert_schema("willow_gc_survivor_space_live", &[], Some(I64));
}

#[test]
fn abi_handshake_signatures_are_scalar_and_effect_free() {
    let _: extern "C" fn() -> u64 = crate::willow_runtime_abi_hash;
    let _: extern "C" fn(u64) = crate::willow_runtime_check_abi;
    assert_schema("willow_runtime_abi_hash", &[], Some(I64));
    assert_schema("willow_runtime_check_abi", &[I64], None);
    for name in ["willow_runtime_abi_hash", "willow_runtime_check_abi"] {
        assert!(runtime_symbol(name).unwrap().effects.is_empty());
    }
}

#[test]
fn abi_handshake_matching_hash_returns_without_runtime_initialization() {
    assert_eq!(
        crate::willow_runtime_abi_hash(),
        willow_abi::fingerprint::ABI_HASH_64
    );
    crate::willow_runtime_check_abi(willow_abi::fingerprint::ABI_HASH_64);
}

#[test]
fn abi_handshake_mismatch_exits_with_diagnostic() {
    const CHILD: &str = "WILLOW_ABI_MISMATCH_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        crate::willow_runtime_check_abi(willow_abi::fingerprint::ABI_HASH_64 ^ 1);
        panic!("mismatched ABI returned");
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "abi_signature_tests::abi_handshake_mismatch_exits_with_diagnostic",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("Willow compiler/runtime ABI mismatch"),
        "{error}"
    );
    assert!(
        error.contains(&format!(
            "compiler={:016x}",
            willow_abi::fingerprint::ABI_HASH_64 ^ 1
        )),
        "{error}"
    );
    assert!(
        error.contains(&format!(
            "runtime={:016x}",
            willow_abi::fingerprint::ABI_HASH_64
        )),
        "{error}"
    );
    assert!(error.contains("rebuild the program and runtime"), "{error}");
    assert!(!error.contains("mismatched ABI returned"));
}

#[test]
fn timer_value_abi_is_scalar_and_wait_parks_the_task() {
    let _: extern "C" fn(i64) -> u64 = crate::timer::willow_timer_value_sleep;
    let _: extern "C" fn() -> u64 = crate::timer::willow_timer_value_yield;
    let _: extern "C" fn(u64) -> u8 = crate::timer::willow_timer_value_await;
    for (name, params, ret, effects) in [
        (
            "willow_timer_value_sleep",
            &[I64][..],
            Some(I64),
            willow_abi::RuntimeEffects::NONE,
        ),
        (
            "willow_timer_value_yield",
            &[][..],
            Some(I64),
            willow_abi::RuntimeEffects::NONE,
        ),
        (
            "willow_timer_value_await",
            &[I64][..],
            Some(I8),
            // Parks the calling task's native stack; a cancel unwinds from here.
            willow_abi::RuntimeEffects::MAY_SUSPEND
                .union(willow_abi::RuntimeEffects::MAY_BLOCK)
                .union(willow_abi::RuntimeEffects::MAY_PREEMPT)
                .union(willow_abi::RuntimeEffects::MAY_PANIC)
                .union(willow_abi::RuntimeEffects::MAY_ALLOCATE),
        ),
    ] {
        assert_schema(name, params, ret);
        assert_eq!(runtime_symbol(name).unwrap().effects(), effects);
    }
}

#[test]
fn scalar_bridge_runtime_abi_matches_schema() {
    let _: extern "C" fn(u32) = crate::rust_bridge_abi::willow_rust_bridge_enter;
    let _: extern "C" fn(u32) = crate::rust_bridge_abi::willow_rust_bridge_enter_nonblocking;
    let _: extern "C" fn() -> ! = crate::rust_bridge_abi::willow_rust_bridge_panic;
    let enter = willow_abi::runtime_symbol("willow_rust_bridge_enter").unwrap();
    assert_eq!(enter.params, &[willow_abi::AbiTy::I32]);
    assert_eq!(enter.ret, None);
    let bounded = willow_abi::runtime_symbol("willow_rust_bridge_enter_nonblocking").unwrap();
    assert_eq!(bounded.params, enter.params);
    assert_eq!(bounded.ret, enter.ret);
    let panic = willow_abi::runtime_symbol("willow_rust_bridge_panic").unwrap();
    assert!(panic.params.is_empty());
    assert_eq!(panic.ret, None);
    let _: extern "C" fn() -> u32 = crate::rust_bridge_abi::willow_rust_bridge_region_enter;
    let _: extern "C" fn(u32) = crate::rust_bridge_abi::willow_rust_bridge_region_exit;
    let enter = willow_abi::runtime_symbol("willow_rust_bridge_region_enter").unwrap();
    assert!(enter.params.is_empty());
    assert_eq!(enter.ret, Some(willow_abi::AbiTy::I32));
    let exit = willow_abi::runtime_symbol("willow_rust_bridge_region_exit").unwrap();
    assert_eq!(exit.params, &[willow_abi::AbiTy::I32]);
    assert_eq!(exit.ret, None);
}

#[test]
fn blocking_bridge_callback_abi_matches_schema() {
    let _: unsafe extern "C" fn(
        usize,
        unsafe extern "C" fn(usize, u32) -> usize,
        unsafe extern "C" fn(usize),
    ) -> usize = crate::rust_bridge_abi::willow_rust_bridge_run;
    let _: unsafe extern "C" fn(*const u8, usize) = crate::rust_bridge_abi::willow_rust_bridge_fail;
    assert_schema("willow_rust_bridge_run", &[I64, Ptr, Ptr], Some(I64));
    assert_schema("willow_rust_bridge_fail", &[Ptr, I64], None);
    let effects = runtime_symbol("willow_rust_bridge_run").unwrap().effects();
    assert!(effects.contains(willow_abi::RuntimeEffects::MAY_SUSPEND));
    assert!(!effects.contains(willow_abi::RuntimeEffects::MAY_BLOCK));
}

#[test]
fn aggregate_bridge_runtime_abi_matches_schema() {
    use crate::rust_bridge_abi::aggregate::*;
    use willow_abi::{
        AbiTy::*,
        ffi::{WillowBridgeValue, WillowSliceU8},
    };
    let _: extern "C" fn() -> *mut u8 = willow_rust_bridge_frame_new;
    let _: unsafe extern "C" fn(*mut u8) = willow_rust_bridge_frame_drop;
    let _: unsafe extern "C" fn(*mut u8, u64) = willow_rust_bridge_root;
    let _: unsafe extern "C" fn(u64, *mut WillowSliceU8) = willow_rust_bridge_string_data;
    let _: unsafe extern "C" fn(u64) -> usize = willow_rust_bridge_bytes_len;
    let _: unsafe extern "C" fn(u64, *mut u8, usize) = willow_rust_bridge_bytes_copy;
    let _: unsafe extern "C" fn(*mut u8, *const u8, usize, u32) -> u64 = willow_rust_bridge_buffer;
    let _: unsafe extern "C" fn(*mut u8, usize, u32) -> u64 = willow_rust_bridge_array_new;
    let _: unsafe extern "C" fn(u64, usize) -> u64 = willow_rust_bridge_array_get;
    let _: unsafe extern "C" fn(u64, usize, u64) = willow_rust_bridge_array_set;
    let _: unsafe extern "C" fn(*mut u8, *const u64, usize, *const u64, u64) -> u64 =
        willow_rust_bridge_record_new;
    let _: unsafe extern "C" fn(u64, usize, u32, *mut WillowBridgeValue) =
        willow_rust_bridge_record_get;
    let _: unsafe extern "C" fn(u64, usize, *const WillowBridgeValue, u32, u32) =
        willow_rust_bridge_record_set;
    let _: unsafe extern "C" fn(*mut u8, u64, usize, *const u64, u64) -> u64 =
        willow_rust_bridge_enum_new;
    assert_schema(
        "willow_rust_bridge_enum_new",
        &[Ptr, I64, I64, Ptr, I64],
        Some(I64),
    );
    let _: unsafe extern "C" fn(u64) -> u64 = willow_rust_bridge_tag;
    let _: unsafe extern "C" fn(u64, u32, *mut WillowBridgeValue) = willow_rust_bridge_payload;
    let _: unsafe extern "C" fn(*mut u8, u64, *const WillowBridgeValue, u32, u32) -> u64 =
        willow_rust_bridge_enum;
    let _: unsafe extern "C" fn(*const u8, usize) -> ! = willow_rust_bridge_panic_message;
    for (name, params, result) in [
        ("willow_rust_bridge_frame_new", &[][..], Some(Ptr)),
        ("willow_rust_bridge_frame_drop", &[Ptr][..], None),
        ("willow_rust_bridge_root", &[Ptr, I64][..], None),
        ("willow_rust_bridge_string_data", &[I64, Ptr][..], None),
        ("willow_rust_bridge_bytes_len", &[I64][..], Some(I64)),
        ("willow_rust_bridge_bytes_copy", &[I64, Ptr, I64][..], None),
        (
            "willow_rust_bridge_buffer",
            &[Ptr, Ptr, I64, I32][..],
            Some(I64),
        ),
        (
            "willow_rust_bridge_array_new",
            &[Ptr, I64, I32][..],
            Some(I64),
        ),
        ("willow_rust_bridge_array_get", &[I64, I64][..], Some(I64)),
        ("willow_rust_bridge_array_set", &[I64, I64, I64][..], None),
        (
            "willow_rust_bridge_record_new",
            &[Ptr, Ptr, I64, Ptr, I64][..],
            Some(I64),
        ),
        (
            "willow_rust_bridge_record_get",
            &[I64, I64, I32, Ptr][..],
            None,
        ),
        (
            "willow_rust_bridge_record_set",
            &[I64, I64, Ptr, I32, I32][..],
            None,
        ),
        ("willow_rust_bridge_tag", &[I64][..], Some(I64)),
        ("willow_rust_bridge_payload", &[I64, I32, Ptr][..], None),
        (
            "willow_rust_bridge_enum",
            &[Ptr, I64, Ptr, I32, I32][..],
            Some(I64),
        ),
        ("willow_rust_bridge_panic_message", &[Ptr, I64][..], None),
    ] {
        assert_schema(name, params, result);
    }
}

#[test]
fn task_frame_diagnostics_are_void_and_may_block_on_output() {
    let _: extern "C" fn() = crate::frame_lifetime::willow_gc_task_frame_diagnostics;
    assert_schema("willow_gc_task_frame_diagnostics", &[], None);
    assert_eq!(
        runtime_symbol("willow_gc_task_frame_diagnostics")
            .unwrap()
            .effects,
        willow_abi::RuntimeEffects::MAY_BLOCK
    );
}

#[test]
fn fused_mutex_out_slots_have_native_pointer_signatures() {
    let _: unsafe extern "C" fn(*mut c_void, *mut i64, *mut i64) -> i32 =
        async_mutex::willow_async_mutex_acquire_load;
    let _: unsafe extern "C" fn(*mut c_void, i64, *mut i64) -> i32 =
        async_mutex::willow_async_mutex_poll_load;
    assert_schema(
        "willow_async_mutex_acquire_load",
        &[Ptr, Ptr, Ptr],
        Some(I32),
    );
    assert_schema("willow_async_mutex_poll_load", &[Ptr, I64, Ptr], Some(I32));
}

#[test]
fn monotonic_clock_abi() {
    let _: extern "C" fn() -> i64 = crate::timer::willow_time_now_ns;
    assert_schema("willow_time_now_ns", &[], Some(I64));
    assert_eq!(
        runtime_symbol("willow_time_now_ns").unwrap().effects,
        // Reading the clock observes the outside world, so it is I/O.
        willow_abi::RuntimeEffects::MAY_IO
    );
}

#[test]
fn numeric_conversions_abi_and_effects() {
    let _: extern "C" fn(i64) -> f64 = crate::math::willow_f64_from_i64;
    let _: extern "C" fn(f64) -> i64 = crate::math::willow_f64_trunc_to_i64;
    assert_schema("willow_f64_from_i64", &[I64], Some(F64));
    assert_schema("willow_f64_trunc_to_i64", &[F64], Some(I64));
    for name in ["willow_f64_from_i64", "willow_f64_trunc_to_i64"] {
        assert_eq!(
            runtime_symbol(name).unwrap().effects,
            willow_abi::RuntimeEffects::NONE
        );
    }
}

#[test]
fn math_helpers_abi_and_effects() {
    let _: extern "C" fn(i64) -> i64 = crate::math::willow_i64_abs;
    assert_schema("willow_i64_abs", &[I64], Some(I64));
    assert_eq!(
        runtime_symbol("willow_i64_abs").unwrap().effects,
        willow_abi::RuntimeEffects::MAY_PANIC.union(willow_abi::RuntimeEffects::MAY_ALLOCATE)
    );
    let _: extern "C" fn(i64, i64) -> i64 = crate::math::willow_i64_min;
    assert_schema("willow_i64_min", &[I64, I64], Some(I64));
    assert_eq!(
        runtime_symbol("willow_i64_min").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
    let _: extern "C" fn(i64, i64) -> i64 = crate::math::willow_i64_max;
    assert_schema("willow_i64_max", &[I64, I64], Some(I64));
    assert_eq!(
        runtime_symbol("willow_i64_max").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
    let _: extern "C" fn(i64, i64, i64) -> i64 = crate::math::willow_i64_clamp;
    assert_schema("willow_i64_clamp", &[I64, I64, I64], Some(I64));
    assert_eq!(
        runtime_symbol("willow_i64_clamp").unwrap().effects,
        willow_abi::RuntimeEffects::MAY_PANIC.union(willow_abi::RuntimeEffects::MAY_ALLOCATE)
    );
    let _: extern "C" fn(f64) -> f64 = crate::math::willow_f64_abs;
    assert_schema("willow_f64_abs", &[F64], Some(F64));
    assert_eq!(
        runtime_symbol("willow_f64_abs").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
    let _: extern "C" fn(f64, f64) -> f64 = crate::math::willow_f64_min;
    assert_schema("willow_f64_min", &[F64, F64], Some(F64));
    assert_eq!(
        runtime_symbol("willow_f64_min").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
    let _: extern "C" fn(f64, f64) -> f64 = crate::math::willow_f64_max;
    assert_schema("willow_f64_max", &[F64, F64], Some(F64));
    assert_eq!(
        runtime_symbol("willow_f64_max").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
    let _: extern "C" fn(f64, f64, f64) -> f64 = crate::math::willow_f64_clamp;
    assert_schema("willow_f64_clamp", &[F64, F64, F64], Some(F64));
    assert_eq!(
        runtime_symbol("willow_f64_clamp").unwrap().effects,
        willow_abi::RuntimeEffects::MAY_PANIC.union(willow_abi::RuntimeEffects::MAY_ALLOCATE)
    );
    let _: extern "C" fn(f64) -> f64 = crate::math::willow_f64_sqrt;
    assert_schema("willow_f64_sqrt", &[F64], Some(F64));
    assert_eq!(
        runtime_symbol("willow_f64_sqrt").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
    let _: extern "C" fn(f64) -> f64 = crate::math::willow_f64_floor;
    assert_schema("willow_f64_floor", &[F64], Some(F64));
    assert_eq!(
        runtime_symbol("willow_f64_floor").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
    let _: extern "C" fn(f64) -> f64 = crate::math::willow_f64_ceil;
    assert_schema("willow_f64_ceil", &[F64], Some(F64));
    assert_eq!(
        runtime_symbol("willow_f64_ceil").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
    let _: extern "C" fn(f64) -> f64 = crate::math::willow_f64_round;
    assert_schema("willow_f64_round", &[F64], Some(F64));
    assert_eq!(
        runtime_symbol("willow_f64_round").unwrap().effects,
        willow_abi::RuntimeEffects::NONE
    );
}

#[test]
fn debug_handle_output_abi_matches_schema() {
    let _: unsafe extern "C" fn(u64, *const u64, *const u8, usize, u32) =
        crate::rust_bridge_abi::handle_sites::willow_debug_record_handle_output;
    assert_schema(
        "willow_debug_record_handle_output",
        &[I64, Ptr, Ptr, I64, I32],
        None,
    );
    assert!(
        runtime_symbol("willow_debug_record_handle_output")
            .unwrap()
            .effects()
            .is_empty()
    );
}
