//! One process-wide budget keeps thread-local recycled stacks compatible.
//! Sample before user code, or at the first internal stack allocation in tests.
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

// Published once before any task stack is allocated. Fault handlers must not
// access LazyLock (even after initialization), environment variables or TLS.
static DIAGNOSTIC_BYTES: AtomicUsize =
    AtomicUsize::new(willow_abi::settings::DEFAULT_TASK_STACK_BYTES);

static BYTES: LazyLock<usize> = LazyLock::new(|| {
    let bytes = willow_abi::settings::task_stack_bytes().unwrap_or_else(|message| {
        use std::io::Write;
        // A broken stderr must not turn a configuration error into an FFI panic.
        let _ = writeln!(
            std::io::stderr().lock(),
            "Willow runtime configuration error: {message}"
        );
        crate::exit::terminate_without_teardown(1);
    });
    DIAGNOSTIC_BYTES.store(bytes, Ordering::Relaxed);
    bytes
});

pub(crate) fn bytes() -> usize {
    *BYTES
}

/// Lock-free read of the configured budget, including for recycled task stacks.
pub(crate) fn diagnostic_bytes() -> usize {
    DIAGNOSTIC_BYTES.load(Ordering::Relaxed)
}
