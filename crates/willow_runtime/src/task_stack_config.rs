//! One process-wide budget keeps thread-local recycled stacks compatible.
//! Sample before user code, or at the first internal stack allocation in tests.
use std::sync::LazyLock;

static BYTES: LazyLock<usize> = LazyLock::new(|| {
    willow_abi::settings::task_stack_bytes().unwrap_or_else(|message| {
        use std::io::Write;
        // A broken stderr must not turn a configuration error into an FFI panic.
        let _ = writeln!(
            std::io::stderr().lock(),
            "Willow runtime configuration error: {message}"
        );
        crate::exit::terminate_without_teardown(1);
    })
});

pub(crate) fn bytes() -> usize {
    *BYTES
}
