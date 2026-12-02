//! Runtime functions linked with Cranelift-generated object files.
//!
//! # Runtime instances
//!
//! Supported programs use the process-default runtime. Non-default runtimes
//! are internal test fixtures; concurrent fixture isolation is not a public
//! embedding API. Host-managed creation, selection and destruction of multiple
//! runtimes are unsupported. See `crates/willow_runtime/EMBEDDING.md`.
//!
//! # Failure policy
//!
//! RecoverableLanguageFault: set the current language panic context and return
//! the ABI sentinel. Generated code performs cleanup/recover dispatch. Never
//! implement a language fault by Rust unwinding.
//! Expected ABI validation rejections and I/O errors keep their documented
//! return values; these are not unexpected Rust panics. Unhandled language
//! faults and legacy fatal panic entry points retain their terminal behavior.
//!
//! ResourceExhausted: terminate, never return an allocation-failure null to
//! generated code. Managed allocation failures exit with status 1, including
//! configured memory limits. Infallible Rust container allocations use Rust's
//! allocation-error abort. Neither path is recoverable or allocates PanicInfo.
//!
//! FatalInvariant: abort with a diagnostic. Unexpected Rust panics inside
//! runtime-owned C entry points are caught before the C boundary and classified
//! here. No recovery is attempted after partially mutating runtime state.
//!
//! Null remains valid where the individual ABI defines an optional value,
//! validation rejection, or language-fault sentinel, never managed storage
//! exhaustion. An invalid required pointer is an invariant
//! violation. Raw-pointer ABI calls retain their valid-pointer preconditions;
//! this policy is not a validator for arbitrary foreign pointers.
//!
//! Region and TLAB allocators align object starts for `GcHeader`. Its size
//! is a multiple of its alignment, so the following payload is also word-aligned.
//! A field cast additionally needs an offset aligned for that field and a live
//! allocation containing it. Native handles created by Box retain their original
//! type alignment when erased to a byte pointer.
//!
//! Every ordinary C function uses `ffi_boundary`, including callbacks. Native
//! signal/exception handlers instead obey their audited no-panic discipline:
//! unwinding, allocation and Rust stderr locks are not signal-safe.

#![deny(clippy::undocumented_unsafe_blocks)]
// The `extern "C"` ABI exports take raw pointers from Cranelift-generated code
// and dereference them; they are the unsafe FFI boundary by design, so
// `not_unsafe_ptr_arg_deref` (which wants `unsafe fn`, incompatible with the
// exported C symbol contract) is allowed crate-wide.
#![allow(
    clippy::not_unsafe_ptr_arg_deref,
    reason = "Runtime exports are the raw-pointer boundary for generated code"
)]
// FFI-boundary code casts raw pointers explicitly to document intent even when
// the source and target type already match; allow the resulting no-op casts.
#![allow(
    clippy::unnecessary_cast,
    reason = "Explicit FFI casts document the ABI types across targets"
)]
// Some f64 formatting tests use `3.14` as a sample value, not an approximation
// of pi; the lint is a false positive there.
#![allow(
    clippy::approx_constant,
    reason = "Formatting tests use decimal samples rather than mathematical constants"
)]

#[cfg(test)]
mod abi_signature_tests;
pub mod args;
pub mod array;
pub mod async_frame;
pub mod async_mutex;
pub mod async_rwlock;
pub mod atomic;
pub mod blocking;
pub mod cancellation;
pub mod channel;
mod diagnostic_settings;
pub(crate) mod exit;
pub(crate) mod failure;
pub mod frame_lifetime;
pub(crate) mod frame_reclaim;
pub mod fs;
pub mod function_value;
pub mod future;
pub mod gc;
pub mod gc_mark_queue;
pub mod gc_telemetry;
mod generated_context;
pub(crate) mod id_hash;
pub mod lock;
pub mod lock_group;
pub mod lock_wait;
pub mod map;
pub mod math;
pub(crate) mod native_frame;
pub mod native_library;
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
mod native_stack;
pub mod net;
pub mod netpoll;
pub mod object;
pub mod observability;
mod observation;
pub mod panic;
pub mod panic_context;
pub mod parallel;
pub mod path;
pub mod plugin;
pub mod preempt;
pub mod print;
pub mod reference_debug;
mod runtime;
pub mod scheduler;
pub(crate) mod stack_overflow;
pub mod stack_trace;
pub mod string;
pub mod sync;
pub mod task;
pub mod task_state;
#[cfg(feature = "deterministic-test-clock")]
pub(crate) mod test_clock;
#[cfg(test)]
pub(crate) mod test_sync;
pub mod timer;
pub(crate) mod timer_queue;
pub mod trace;
pub mod wait_queue;

use std::ffi::c_char;

#[cfg(not(test))]
unsafe extern "C" {
    fn willow_user_main();
    // Generated by the compiler: checks the ABI, then initializes all `static`
    // properties before `main`. Always emitted.
    fn __willow_static_init();
}

#[cfg(test)]
#[unsafe(no_mangle)]
unsafe extern "C" fn willow_user_main() {}

#[cfg(test)]
#[unsafe(no_mangle)]
unsafe extern "C" fn __willow_static_init() {}

/// Stable compiler/runtime contract fingerprint (all supported targets are 64-bit).
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_runtime_abi_hash() -> u64 {
    willow_abi::fingerprint::ABI_HASH_64
}

/// Bootstrap ABI: keep this scalar signature stable across schema revisions.
/// A mismatch is fatal before any generated static initializer or main runs.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_runtime_check_abi(expected: u64) {
    let actual = willow_runtime_abi_hash();
    if expected != actual {
        eprintln!(
            "Willow compiler/runtime ABI mismatch: compiler={expected:016x}, runtime={actual:016x}; rebuild the program and runtime with the same toolchain"
        );
        std::process::exit(1);
    }
}

/// # Safety
/// For positive argc and non-null argv, provide an aligned array of argc initialized
/// pointers. Each non-null entry must address a NUL-terminated C string. Keep the array and
/// strings readable, immutable and at stable addresses through their last runtime use,
/// including any readers still in flight after replacement. Startup must own the runtime
/// exclusively, before any other mutator or outstanding heap borrow, because it resets the heap.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn runtime_start(argc: i32, argv: *mut *mut c_char) {
    stack_overflow::protect_current_thread();
    // SAFETY: The startup caller retains the argv array and its C strings through all runtime
    // argument reads.
    unsafe { args::willow_runtime_store_args(argc, argv) };
    // SAFETY: The entry contract gives startup sole access to this runtime before user code
    // or other mutators start.
    unsafe { gc::willow_gc_init() };
    // Synchronous top-level code owns a standalone execution context. Task
    // polls temporarily replace this TLS cache with their task-owned context;
    // the scheduler restores it when a nested/outer drive returns.
    let sync_panic_context = std::sync::Arc::new(panic_context::PanicContext::new(0));
    let previous_panic_context = panic_context::replace_current_context(Some(sync_panic_context));
    // This thread runs generated code until `main` returns, so runtime string
    // results may use its young TLAB.
    let runtime_tlab = gc::RuntimeTlabOwner::enter();
    // Static properties are initialized once, after the GC is ready and before
    // user `main` runs (static member support §11).
    // SAFETY: The compiler emits this entry with the bridge's startup calling convention and no
    // frame argument.
    unsafe { generated_context::invoke(__willow_static_init as *const (), std::ptr::null_mut()) };
    run_user_main();
    drop(runtime_tlab);
    gc::report_publication_stats_if_requested();
    gc::shutdown_mark_workers();
    gc_telemetry::flush_observations();
    rust_bridge_abi::report_normal_exit();
    panic_context::replace_current_context(previous_panic_context);
}

/// Run user `main` as the program's first logical task, then drive the
/// scheduler until that task ends. `main` runs on its own native task stack
/// like every spawned task, so each of its waits parks it instead of driving
/// the scheduler from inside the wait. Targets without native task stacks call
/// it directly and keep each wait's synchronous fallback.
fn run_user_main() {
    if !cfg!(any(
        all(
            target_os = "linux",
            target_env = "gnu",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "macos",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "windows",
            target_env = "msvc",
            target_arch = "x86_64"
        )
    )) {
        // SAFETY: The compiler emits this entry with the bridge's startup calling convention
        // and no frame argument.
        unsafe { generated_context::invoke(willow_user_main as *const (), std::ptr::null_mut()) };
        return;
    }
    // Main carries no task frame: nothing joins it, so it needs no result or
    // status word and allocates no managed object.
    // SAFETY: `main_task_poll` never reads its frame argument, and the scheduler accepts a
    // null frame for tasks without one.
    let id = unsafe { scheduler::willow_sched_spawn(main_task_poll, std::ptr::null_mut()) };
    scheduler::willow_sched_run_main(id);
}

/// Poll of the main task: one call runs all of `main` on the task's stack.
/// A panic in `main` has already been reported and ended the process before
/// this returns; a cancellation unwind returns here like any task body.
extern "C" fn main_task_poll(_frame: *mut std::ffi::c_void) -> i32 {
    scheduler::name_current_task(std::borrow::Cow::Borrowed("main"));
    // SAFETY: The compiler emits this entry with the bridge's startup calling convention and no
    // frame argument.
    unsafe { generated_context::invoke(willow_user_main as *const (), std::ptr::null_mut()) };
    task::RUNTIME_POLL_READY
}

/// # Safety
/// For positive argc and non-null argv, provide an aligned array of argc initialized
/// pointers. Each non-null entry must address a NUL-terminated C string. Keep the array and
/// strings readable, immutable and at stable addresses through their last runtime use,
/// including any readers still in flight after replacement. Startup must own the runtime
/// exclusively, before any other mutator or outstanding heap borrow, because it resets the heap.
#[cfg(not(test))]
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn main(argc: i32, argv: *mut *mut c_char) -> i32 {
    // SAFETY: Native process entry has sole access to the runtime before startup and
    // retains the argument vector and strings through all runtime argument reads.
    unsafe { runtime_start(argc, argv) };
    // Returning here would hand the exit to the CRT, which terminates every
    // still-running runtime thread and then takes teardown locks those
    // threads may have been holding — a deadlock that stranded two Windows CI
    // jobs. The runtime owns its own exit instead.
    exit::terminate_without_teardown(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_start_stores_arguments_before_user_main() {
        let _guard = gc::isolated_runtime();
        let program = std::ffi::CString::new("willow-test").unwrap();
        let first = std::ffi::CString::new("one").unwrap();
        let second = std::ffi::CString::new("two").unwrap();
        let mut argv = vec![
            program.as_ptr() as *mut c_char,
            first.as_ptr() as *mut c_char,
            second.as_ptr() as *mut c_char,
        ];

        // SAFETY: The pointer array and its C strings remain in this fixture until every
        // argument read has completed. The isolated runtime has no other heap users.
        unsafe { runtime_start(argv.len() as i32, argv.as_mut_ptr()) };

        assert_eq!(args::willow_runtime_args_len(), 2);
        let arg0 = args::willow_runtime_arg(0);
        assert!(!arg0.is_null());
        // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
        assert_eq!(unsafe { string::willow_string_as_str(arg0) }, "one");
        args::reset_for_tests();
    }
}

mod native_memory;

mod rust_bridge_abi;

mod worker_affinity;
