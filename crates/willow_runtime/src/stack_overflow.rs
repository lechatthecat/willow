//! Fatal diagnostics for native stack exhaustion in generated code.
//!
//! The compiler emits page-by-page stack probes, including for large frames.
//! Protection must be established on every thread before entering generated
//! code. Signal handlers deliberately avoid Rust TLS, allocation, and locks.
//! On musl with an unlimited main-thread stack, no finite guard address can be
//! classified: stack probes remain enabled, but the OS handles exhaustion.

use std::cell::RefCell;

const DIAGNOSTIC: &[u8] = b"Willow runtime error: native stack overflow; reduce recursion depth or use an iterative algorithm\n";

/// Static generated name, copied at task switches; never read through Rust TLS
/// by a fault handler. `None` distinguishes an OS stack from a task stack.
pub(crate) type TaskHelper = Option<&'static [u8]>;

const TASK_DIAGNOSTIC: &[u8] =
    b"Willow runtime error: task stack overflow while executing function ";

// Fixed automatic storage and integer arithmetic only: usable on the alternate
// signal stack and Windows' overflow guarantee. No formatting machinery, TLS,
// allocation, initialization, or locks are reachable from this writer.
fn write_decimal(mut value: usize, write: &mut impl FnMut(&[u8])) {
    let mut buffer = [0u8; 20]; // enough for every supported 64-bit usize
    let mut digits = 0;
    for byte in buffer.iter_mut().rev() {
        *byte = b'0' + (value % 10) as u8;
        digits += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    write(&buffer[buffer.len() - digits..]);
}

fn write_diagnostic(helper: Option<&[u8]>, bytes: usize, mut write: impl FnMut(&[u8])) {
    if let Some(name) = helper {
        write(TASK_DIAGNOSTIC);
        write(if name.is_empty() { b"<unknown>" } else { name });
        write(b"; reduce recursion depth or use an iterative algorithm\n");
        write(b"Hint: increase WILLOW_TASK_STACK_BYTES (current: ");
        write_decimal(bytes, &mut write);
        write(b" bytes; valid range: ");
        write_decimal(willow_abi::settings::MIN_TASK_STACK_BYTES, &mut write);
        write(b"..");
        write_decimal(willow_abi::settings::MAX_TASK_STACK_BYTES, &mut write);
        write(b" bytes).\n");
    } else {
        write(DIAGNOSTIC);
    }
}

#[derive(Default)]
struct DiagnosticState {
    context: std::sync::atomic::AtomicPtr<crate::generated_context::Context>,
    task: std::sync::atomic::AtomicBool,
    name: std::sync::atomic::AtomicPtr<u8>,
    len: std::sync::atomic::AtomicUsize,
}

impl DiagnosticState {
    fn replace(&self, helper: TaskHelper) -> TaskHelper {
        let previous = self.get();
        self.publish(helper);
        previous
    }

    fn publish(&self, helper: TaskHelper) {
        use std::sync::atomic::{Ordering::Relaxed, compiler_fence};
        // A synchronous fault interrupting publication can see an empty name,
        // but never a new length paired with an old pointer. All bytes are
        // process-lifetime static data. Only the owning thread writes, and only
        // that thread's fault handler reads: program order is the only order
        // needed, so compiler fences replace hardware fences on this hot path.
        self.len.store(0, Relaxed);
        compiler_fence(std::sync::atomic::Ordering::SeqCst);
        let name = helper.unwrap_or_default();
        self.name.store(name.as_ptr().cast_mut(), Relaxed);
        compiler_fence(std::sync::atomic::Ordering::SeqCst);
        self.len.store(name.len(), Relaxed);
        self.task.store(helper.is_some(), Relaxed);
        compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }

    fn get(&self) -> TaskHelper {
        use std::sync::atomic::Ordering::SeqCst;
        if !self.task.load(SeqCst) {
            return None;
        }
        let context = self.context.load(SeqCst);
        if !context.is_null() {
            // SAFETY: resume installs a stable native-stack context for only
            // the interval in which this thread owns that stack.
            if let Some(helper) = unsafe { &*context }.helper() {
                return Some(helper);
            }
        }
        let len = self.len.load(SeqCst);
        Some(if len == 0 {
            b"<unknown>"
        } else {
            // SAFETY: published only from process-lifetime generated literals.
            unsafe { std::slice::from_raw_parts(self.name.load(SeqCst), len) }
        })
    }
}

pub(crate) fn replace_generated_context(
    context: *const crate::generated_context::Context,
) -> *const crate::generated_context::Context {
    PROTECTION.with(|slot| {
        slot.borrow()
            .as_ref()
            .map_or(std::ptr::null(), |protection| {
                // Same-thread publication, as in `DiagnosticState::publish`.
                let slot = &protection.diagnostic().context;
                let previous = slot.load(std::sync::atomic::Ordering::Relaxed);
                slot.store(context.cast_mut(), std::sync::atomic::Ordering::Relaxed);
                std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
                previous
            })
    })
}

pub(crate) fn replace_task_helper(helper: TaskHelper) -> TaskHelper {
    PROTECTION.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|protection| protection.diagnostic().replace(helper))
    })
}

/// Record the executing helper outside signal/exception context. Generated
/// code passes process-lifetime UTF-8 bytes. OS-stack execution stays untagged.
///
/// # Safety
/// For each non-null pointer with a positive length, provide that many initialized immutable
/// bytes in a single allocation at a stable address for the lifetime of the process.
/// Diagnostics retain the address.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_stack_helper_set(name: *const u8, len: i64) {
    PROTECTION.with(|slot| {
        if let Some(protection) = slot.borrow().as_ref() {
            let state = protection.diagnostic();
            let context = state.context.load(std::sync::atomic::Ordering::SeqCst);
            if !context.is_null() {
                // SAFETY: The current activation keeps its installed generated context live.
                unsafe { &*context }.clear_helper();
            }
            if state.task.load(std::sync::atomic::Ordering::SeqCst) {
                let name = if name.is_null() || len <= 0 {
                    &b"<unknown>"[..]
                } else {
                    // SAFETY: the runtime ABI requires static data.
                    unsafe { std::slice::from_raw_parts(name, len as usize) }
                };
                state.publish(Some(name));
            }
        }
    });
}

thread_local! {
    // Rust TLS is used only in ordinary execution, never in fault handlers.
    static PROTECTION: RefCell<Option<platform::Protection>> = const { RefCell::new(None) };
}

pub(crate) fn protect_current_thread() {
    install_thread_protection(platform::Protection::new);
}

fn install_thread_protection(create: impl FnOnce() -> Result<platform::Protection, String>) {
    PROTECTION.with(|slot| {
        let mut protection = slot.borrow_mut();
        if protection.is_none() {
            *protection = Some(create().unwrap_or_else(|error| {
                // OS setup can fail under resource limits or denied operations.
                // Generated code cannot run safely without its stack protection.
                crate::failure::resource_exhausted(format_args!(
                    "cannot initialize Willow native stack protection: {error}"
                ))
            }));
        }
    });
}

/// Change the signal handler's guard range while entering a task-owned stack.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn replace_guard(lower: usize, upper: usize) -> (usize, usize) {
    protect_current_thread();
    PROTECTION.with(|slot| {
        slot.borrow()
            .as_ref()
            .expect("protect_current_thread installed thread protection")
            .replace_guard(lower, upper)
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform {
    use std::io;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};

    #[cfg(test)]
    use super::DIAGNOSTIC;

    const CLAIMED: usize = usize::MAX;
    const ALT_STACK_BYTES: usize = 128 * 1024;

    /// Nodes are never freed while the process runs, making handler traversal
    /// independent of reclamation. Vacant nodes are reused under the setup
    /// mutex, so retained node count is bounded by peak simultaneous threads.
    struct ThreadSlot {
        key: AtomicUsize,
        lower: AtomicUsize,
        upper: AtomicUsize,
        next: *mut ThreadSlot,
        diagnostic: super::DiagnosticState,
    }

    impl ThreadSlot {
        fn claim(&self, key: usize, bounds: Bounds) -> bool {
            if self
                .key
                .compare_exchange(0, CLAIMED, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                return false;
            }
            self.diagnostic.replace(None);
            self.lower.store(bounds.lower, Ordering::Relaxed);
            self.upper.store(bounds.upper, Ordering::Relaxed);
            self.key.store(key, Ordering::Release);
            true
        }
    }

    static SLOTS: AtomicPtr<ThreadSlot> = AtomicPtr::new(ptr::null_mut());
    static SETUP: Mutex<()> = Mutex::new(());
    static INITIALIZED: OnceLock<Result<(), String>> = OnceLock::new();
    static PREVIOUS: AtomicPtr<Previous> = AtomicPtr::new(ptr::null_mut());

    struct Previous {
        segv: libc::sigaction,
        bus: libc::sigaction,
        segv_reset: AtomicBool,
        bus_reset: AtomicBool,
    }

    #[derive(Clone, Copy, Debug)]
    struct Bounds {
        lower: usize,
        upper: usize,
    }

    impl Bounds {
        fn around(base: usize, below: usize, above: usize) -> Result<Self, String> {
            let lower = base
                .checked_sub(below)
                .ok_or("stack guard address underflow")?;
            let upper = base
                .checked_add(above)
                .ok_or("stack guard address overflow")?;
            if lower >= upper {
                return Err("empty native stack guard range".into());
            }
            Ok(Self { lower, upper })
        }

        fn contains(self, address: usize) -> bool {
            address != 0 && address >= self.lower && address < self.upper
        }
    }

    fn thread_key() -> usize {
        // POSIX permits pthread_self in an asynchronous signal handler. Its
        // representation on these two targets is a nonzero integer/pointer.
        // SAFETY: This scalar POSIX query takes no caller-managed buffer.
        unsafe { libc::pthread_self() as usize }
    }

    fn page_size() -> Result<usize, String> {
        // SAFETY: This scalar POSIX query takes no caller-managed buffer.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if size < 4096 {
            return Err("native page size is smaller than compiler stack probes".into());
        }
        Ok(size as usize)
    }

    fn system_error(operation: &str) -> String {
        format!("{operation}: {}", io::Error::last_os_error())
    }

    fn install_handlers() -> Result<(), String> {
        INITIALIZED
            // SAFETY: Installation initializes and retains the previous signal dispositions for
            // the lifetime of the handler.
            .get_or_init(|| unsafe {
                let mut previous = Box::new(Previous {
                    segv: std::mem::zeroed(),
                    bus: std::mem::zeroed(),
                    segv_reset: AtomicBool::new(false),
                    bus_reset: AtomicBool::new(false),
                });
                if libc::sigaction(libc::SIGSEGV, ptr::null(), &mut previous.segv) != 0
                    || libc::sigaction(libc::SIGBUS, ptr::null(), &mut previous.bus) != 0
                {
                    return Err(system_error("reading previous fault handlers"));
                }
                // Publish immutable dispositions before either handler can run.
                let previous = Box::into_raw(previous);
                PREVIOUS.store(previous, Ordering::Release);
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = signal_handler as *const () as usize;
                action.sa_flags = libc::SA_SIGINFO
                    | libc::SA_ONSTACK
                    | ((*previous).segv.sa_flags & libc::SA_RESTART);
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(libc::SIGSEGV, &action, ptr::null_mut()) != 0 {
                    return Err(system_error("installing SIGSEGV handler"));
                }
                action.sa_flags = libc::SA_SIGINFO
                    | libc::SA_ONSTACK
                    | ((*previous).bus.sa_flags & libc::SA_RESTART);
                if libc::sigaction(libc::SIGBUS, &action, ptr::null_mut()) != 0 {
                    let error = system_error("installing SIGBUS handler");
                    libc::sigaction(libc::SIGSEGV, &(*previous).segv, ptr::null_mut());
                    return Err(error);
                }
                Ok(())
            })
            .clone()
    }

    unsafe extern "C" fn signal_handler(
        signal: libc::c_int,
        info: *mut libc::siginfo_t,
        context: *mut libc::c_void,
    ) {
        // All allocations and publication happen during setup. The handler
        // uses only native pointer-sized atomics and POSIX signal-safe calls.
        // SAFETY: The OS invokes this handler with a valid signal or exception record for this
        // delivery.
        let address = unsafe { (*info).si_addr() as usize };
        // SAFETY: The OS invokes this handler with a valid signal or exception record for this
        // delivery.
        if unsafe { (*info).si_code } > 0 && address != 0 {
            let key = thread_key();
            let mut node = SLOTS.load(Ordering::Acquire);
            while !node.is_null() {
                // SAFETY: Published slot nodes have process lifetime. The registration protocol
                // synchronizes their per-thread state.
                let slot = unsafe { &*node };
                if slot.key.load(Ordering::Acquire) == key {
                    let bounds = Bounds {
                        lower: slot.lower.load(Ordering::Relaxed),
                        upper: slot.upper.load(Ordering::Relaxed),
                    };
                    if bounds.contains(address) {
                        // SAFETY: Each write uses the pointer and byte count from the same
                        // slice. The diagnostic literals and the published helper name have
                        // static storage; decimal buffers stay live through the write. POSIX
                        // specifies both write and _exit as async-signal-safe.
                        unsafe {
                            super::write_diagnostic(
                                slot.diagnostic.get(),
                                crate::task_stack_config::diagnostic_bytes(),
                                |bytes| {
                                    libc::write(
                                        libc::STDERR_FILENO,
                                        bytes.as_ptr().cast(),
                                        bytes.len(),
                                    );
                                },
                            );
                            libc::_exit(101);
                        }
                    }
                    break;
                }
                node = slot.next;
            }
        }

        let previous = PREVIOUS.load(Ordering::Acquire);
        if !previous.is_null() {
            // SAFETY: Installation initializes and retains the previous signal dispositions for
            // the lifetime of the handler.
            let (action, reset) = unsafe {
                if signal == libc::SIGBUS {
                    (&(*previous).bus, &(*previous).bus_reset)
                } else {
                    (&(*previous).segv, &(*previous).segv_reset)
                }
            };
            let consumed =
                action.sa_flags & libc::SA_RESETHAND != 0 && reset.swap(true, Ordering::AcqRel);
            if action.sa_sigaction == libc::SIG_IGN && !consumed {
                return;
            }
            if action.sa_sigaction == libc::SIG_DFL || consumed {
                // Restore the fatal disposition and redeliver explicitly.
                // Darwin can report SEGV_ACCERR even for raise(SIGSEGV), so
                // si_code cannot tell us whether an instruction will repeat.
                // SAFETY: the flags and handler union in a zeroed sigaction permit SIG_DFL.
                let mut default: libc::sigaction = unsafe { std::mem::zeroed() };
                default.sa_sigaction = libc::SIG_DFL;
                // SAFETY: sa_mask is writable, and sigaction copies the initialized record.
                unsafe {
                    libc::sigemptyset(&mut default.sa_mask);
                    libc::sigaction(signal, &default, ptr::null_mut());
                }
                // SAFETY: the kernel passed SIGSEGV or SIGBUS to this handler. raise is
                // async-signal-safe and requeues it on this thread under the restored SIG_DFL
                // disposition. The signal is blocked until this handler returns.
                unsafe { libc::raise(signal) };
                return;
            }

            // A custom handler may recover. Invoke it with the original
            // siginfo/ucontext while retaining Willow's process disposition,
            // so subsequent overflows still reach us. Reproduce its blocking
            // mask and one-shot semantics without allocating or locking.
            // SAFETY: The native signal record or mask has a valid zero representation. The OS
            // call receives live initialized inputs or writable outputs.
            let mut saved_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
            // SAFETY: The native signal record or mask has a valid zero representation. The OS
            // call receives live initialized inputs or writable outputs.
            unsafe { libc::sigprocmask(libc::SIG_BLOCK, &action.sa_mask, &mut saved_mask) };
            if action.sa_flags & libc::SA_NODEFER != 0
                // SAFETY: The native signal record or mask has a valid zero representation. The OS
                // call receives live initialized inputs or writable outputs.
                && unsafe { libc::sigismember(&action.sa_mask, signal) } == 0
            {
                // SAFETY: The native signal record or mask has a valid zero representation. The OS
                // call receives live initialized inputs or writable outputs.
                let mut signal_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
                // SAFETY: The native signal record or mask has a valid zero representation. The OS
                // call receives live initialized inputs or writable outputs.
                unsafe {
                    libc::sigemptyset(&mut signal_mask);
                    libc::sigaddset(&mut signal_mask, signal);
                    libc::sigprocmask(libc::SIG_UNBLOCK, &signal_mask, ptr::null_mut());
                }
            }
            if action.sa_flags & libc::SA_SIGINFO != 0 {
                let handler: unsafe extern "C" fn(
                    libc::c_int,
                    *mut libc::siginfo_t,
                    *mut libc::c_void,
                    // SAFETY: The saved disposition's SA_SIGINFO bit selects the handler signature.
                    // OS-provided arguments remain live through chaining.
                ) = unsafe { std::mem::transmute(action.sa_sigaction) };
                // SAFETY: The saved disposition's SA_SIGINFO bit selects the handler signature.
                // OS-provided arguments remain live through chaining.
                unsafe { handler(signal, info, context) };
            } else {
                let handler: unsafe extern "C" fn(libc::c_int) =
                    // SAFETY: The saved disposition's SA_SIGINFO bit selects the handler
                    // signature. OS-provided arguments remain live through chaining.
                    unsafe { std::mem::transmute(action.sa_sigaction) };
                // SAFETY: The saved disposition's SA_SIGINFO bit selects the handler signature.
                // OS-provided arguments remain live through chaining.
                unsafe { handler(signal) };
            }
            // SAFETY: The native signal record or mask has a valid zero representation. The OS
            // call receives live initialized inputs or writable outputs.
            unsafe { libc::sigprocmask(libc::SIG_SETMASK, &saved_mask, ptr::null_mut()) };
        }
    }

    fn register(bounds: Bounds) -> Result<*mut ThreadSlot, String> {
        let key = thread_key();
        if key == 0 || key == CLAIMED {
            return Err("unsupported native thread identifier".into());
        }
        let _setup = willow_abi::sync::recover_lock(SETUP.lock());
        let mut node = SLOTS.load(Ordering::Acquire);
        while !node.is_null() {
            // SAFETY: Published slot nodes have process lifetime. The registration protocol
            // synchronizes their per-thread state.
            let slot = unsafe { &*node };
            if slot.claim(key, bounds) {
                return Ok(node);
            }
            node = slot.next;
        }
        let node = Box::into_raw(Box::new(ThreadSlot {
            key: AtomicUsize::new(key),
            lower: AtomicUsize::new(bounds.lower),
            upper: AtomicUsize::new(bounds.upper),
            next: SLOTS.load(Ordering::Relaxed),
            diagnostic: Default::default(),
        }));
        SLOTS.store(node, Ordering::Release);
        Ok(node)
    }

    struct AlternateStack {
        mapping: *mut libc::c_void,
        mapping_size: usize,
        stack: *mut libc::c_void,
        previous: libc::stack_t,
    }

    impl AlternateStack {
        fn install(page: usize) -> Result<Option<Self>, String> {
            // SAFETY: The current thread owns the alternate-stack registration and its backing
            // mapping through restoration.
            unsafe {
                let mut previous: libc::stack_t = std::mem::zeroed();
                if libc::sigaltstack(ptr::null(), &mut previous) != 0 {
                    return Err(system_error("reading alternate signal stack"));
                }
                if previous.ss_flags & libc::SS_DISABLE == 0 {
                    return Ok(None);
                }
                // Darwin validates the size even when disabling a stack.
                previous.ss_size = previous.ss_size.max(libc::MINSIGSTKSZ as usize);
                let needed = ALT_STACK_BYTES.max(libc::SIGSTKSZ as usize);
                let stack_size = needed.div_ceil(page) * page;
                let mapping_size = stack_size + page;
                let mapping = libc::mmap(
                    ptr::null_mut(),
                    mapping_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                );
                if mapping == libc::MAP_FAILED {
                    return Err(system_error("allocating alternate signal stack"));
                }
                if libc::mprotect(mapping, page, libc::PROT_NONE) != 0 {
                    let error = system_error("protecting alternate signal stack guard");
                    libc::munmap(mapping, mapping_size);
                    return Err(error);
                }
                let stack = mapping.cast::<u8>().add(page).cast();
                let installed = libc::stack_t {
                    ss_sp: stack,
                    ss_flags: 0,
                    ss_size: stack_size,
                };
                if libc::sigaltstack(&installed, ptr::null_mut()) != 0 {
                    let error = system_error("installing alternate signal stack");
                    libc::munmap(mapping, mapping_size);
                    return Err(error);
                }
                Ok(Some(Self {
                    mapping,
                    mapping_size,
                    stack,
                    previous,
                }))
            }
        }
    }

    impl Drop for AlternateStack {
        fn drop(&mut self) {
            // SAFETY: The current thread owns the alternate-stack registration and its backing
            // mapping through restoration.
            unsafe {
                let mut current: libc::stack_t = std::mem::zeroed();
                if libc::sigaltstack(ptr::null(), &mut current) != 0 {
                    // Prefer retaining memory to unmapping a live signal stack.
                    return;
                }
                if current.ss_sp == self.stack
                    && current.ss_flags & libc::SS_DISABLE == 0
                    && libc::sigaltstack(&self.previous, ptr::null_mut()) != 0
                {
                    return;
                }
                libc::munmap(self.mapping, self.mapping_size);
            }
        }
    }

    pub(super) struct Protection {
        slot: *mut ThreadSlot,
        _alternate_stack: Option<AlternateStack>,
    }

    impl Protection {
        pub(super) fn diagnostic(&self) -> &super::DiagnosticState {
            // SAFETY: Published slot nodes have process lifetime. The registration protocol
            // synchronizes their per-thread state.
            unsafe { &(*self.slot).diagnostic }
        }

        pub(super) fn replace_guard(&self, lower: usize, upper: usize) -> (usize, usize) {
            // SAFETY: Published slot nodes have process lifetime. The registration protocol
            // synchronizes their per-thread state.
            let slot = unsafe { &*self.slot };
            let previous = (
                slot.lower.load(Ordering::Relaxed),
                slot.upper.load(Ordering::Relaxed),
            );
            slot.lower.store(lower, Ordering::Relaxed);
            slot.upper.store(upper, Ordering::Relaxed);
            previous
        }

        pub(super) fn new() -> Result<Self, String> {
            let page = page_size()?;
            let bounds = current_bounds(page)?;
            let alternate_stack = AlternateStack::install(page)?;
            install_handlers()?;
            let slot = register(bounds)?;
            Ok(Self {
                slot,
                _alternate_stack: alternate_stack,
            })
        }
    }

    impl Drop for Protection {
        fn drop(&mut self) {
            // Teardown occurs on this same thread; its handler cannot race a
            // concurrent unregister/reuse while reading matching bounds.
            // SAFETY: Published slot nodes have process lifetime. The registration protocol
            // synchronizes their per-thread state.
            unsafe { &*self.slot }.key.store(0, Ordering::Release);
        }
    }

    #[cfg(target_os = "linux")]
    fn current_bounds(page: usize) -> Result<Bounds, String> {
        // SAFETY: The pthread query uses the current thread and live output storage, inspected
        // only after successful initialization.
        unsafe {
            let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
            let result = libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr());
            if result != 0 {
                return Err(format!(
                    "pthread_getattr_np: {}",
                    io::Error::from_raw_os_error(result)
                ));
            }
            let mut attr = attr.assume_init();
            let mut base = ptr::null_mut();
            let mut size = 0;
            let mut guard = 0;
            let stack_result = libc::pthread_attr_getstack(&attr, &mut base, &mut size);
            let guard_result = libc::pthread_attr_getguardsize(&attr, &mut guard);
            libc::pthread_attr_destroy(&mut attr);
            if stack_result != 0 || guard_result != 0 {
                return Err("cannot read native thread stack bounds".into());
            }
            #[cfg(target_env = "musl")]
            if libc::syscall(libc::SYS_gettid) == libc::getpid() as libc::c_long {
                return musl_main_bounds(page);
            }
            let base = base as usize;
            let aligned = base.checked_add(page - 1).ok_or("stack address overflow")? / page * page;
            if guard == 0 {
                // The Linux main stack grows toward the kernel's rlimit guard.
                Bounds::around(aligned, page, 0)
            } else {
                // glibc before 2.27 counted guard bytes inside the allocation;
                // newer versions put them immediately below the usable stack.
                Bounds::around(aligned, guard.max(page), guard.max(page))
            }
        }
    }

    #[cfg(all(target_os = "linux", target_env = "musl"))]
    fn musl_main_bounds(page: usize) -> Result<Bounds, String> {
        // musl reports only currently mapped main-stack bytes. The mapping's
        // upper end and finite rlimit describe how far Linux may grow it.
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: limit is an exclusively borrowed, writable rlimit for the entire call.
        if unsafe { libc::getrlimit(libc::RLIMIT_STACK, &mut limit) } != 0 {
            return Err(system_error("reading the main stack limit"));
        }
        if limit.rlim_cur == libc::RLIM_INFINITY {
            // There is no fixed rlimit guard to recognize. Do not reject an
            // otherwise valid program, nor misclassify its unrelated faults.
            return Ok(Bounds { lower: 0, upper: 0 });
        }
        let marker = 0u8;
        let address = &marker as *const u8 as usize;
        let maps = std::fs::read_to_string("/proc/self/maps").map_err(|error| error.to_string())?;
        let top = maps
            .lines()
            .find_map(|line| {
                let range = line.split_whitespace().next()?;
                let (low, high) = range.split_once('-')?;
                let low = usize::from_str_radix(low, 16).ok()?;
                let high = usize::from_str_radix(high, 16).ok()?;
                (low <= address && address < high).then_some(high)
            })
            .ok_or("cannot locate the main stack mapping")?;
        let base = top
            .checked_sub(limit.rlim_cur as usize)
            .ok_or("invalid main stack limit")?;
        let aligned = base.checked_add(page - 1).ok_or("stack address overflow")? / page * page;
        Bounds::around(aligned, page, 0)
    }

    #[cfg(target_os = "macos")]
    fn current_bounds(page: usize) -> Result<Bounds, String> {
        // SAFETY: The pthread query uses the current thread and live output storage, inspected
        // only after successful initialization.
        unsafe {
            let thread = libc::pthread_self();
            let top = libc::pthread_get_stackaddr_np(thread) as usize;
            let size = libc::pthread_get_stacksize_np(thread);
            let base = top
                .checked_sub(size)
                .ok_or("invalid native thread stack bounds")?;
            // Rust-hosted main threads may have an installed guard within the
            // first stack page; pthread worker guards lie below the stack.
            Bounds::around(
                base,
                page,
                if libc::pthread_main_np() != 0 {
                    page
                } else {
                    0
                },
            )
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const CHILD: &str = "WILLOW_NATIVE_STACK_TEST_CHILD";

        fn subprocess(test: &str) -> std::process::Output {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("stack_overflow::platform::tests::{test}"),
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, test)
                .output()
                .unwrap()
        }

        fn is_child(test: &str) -> bool {
            std::env::var(CHILD).is_ok_and(|value| value == test)
        }

        static CUSTOM_CALLS: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "C" fn custom_handler(_signal: libc::c_int) {
            CUSTOM_CALLS.fetch_add(1, Ordering::Relaxed);
        }

        #[test]
        fn protected_worker_overflow_uses_the_alternate_stack() {
            const TEST: &str = "protected_worker_overflow_uses_the_alternate_stack";
            if is_child(TEST) {
                #[inline(never)]
                fn recurse(depth: usize) -> usize {
                    let padding = [1u8; 8192];
                    std::hint::black_box(&padding);
                    if std::hint::black_box(depth) == 0 {
                        return 0;
                    }
                    recurse(depth - 1).wrapping_add(std::hint::black_box(padding[0]) as usize)
                }
                std::thread::Builder::new()
                    .stack_size(1024 * 1024)
                    .spawn(crate::runtime::serving(|| {
                        super::super::protect_current_thread();
                        std::hint::black_box(recurse(1_000_000));
                    }))
                    .unwrap()
                    .join()
                    .unwrap();
                panic!("worker stack exhaustion was not fatal");
            }
            let output = subprocess(TEST);
            assert_eq!(output.status.code(), Some(101));
            assert!(
                output
                    .stderr
                    .windows(DIAGNOSTIC.len())
                    .any(|part| part == DIAGNOSTIC),
                "{:?}",
                output
            );
        }

        #[test]
        fn unrelated_synthetic_default_signal_remains_fatal() {
            const TEST: &str = "unrelated_synthetic_default_signal_remains_fatal";
            if is_child(TEST) {
                let no_core = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                // SAFETY: no_core is an initialized libc::rlimit and remains readable
                // throughout setrlimit's call for RLIMIT_CORE.
                assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &no_core) }, 0);
                // SAFETY: The isolated signal probe sets dispositions or raises the signal only
                // within its own process.
                unsafe { libc::signal(libc::SIGSEGV, libc::SIG_DFL) };
                super::super::protect_current_thread();
                // SAFETY: The isolated signal probe sets dispositions or raises the signal only
                // within its own process.
                unsafe { libc::raise(libc::SIGSEGV) };
                panic!("default SIGSEGV disposition was swallowed");
            }
            use std::os::unix::process::ExitStatusExt;
            let output = subprocess(TEST);
            assert_eq!(output.status.signal(), Some(libc::SIGSEGV), "{output:?}");
            assert!(
                !output
                    .stderr
                    .windows(DIAGNOSTIC.len())
                    .any(|part| part == DIAGNOSTIC)
            );
        }

        #[test]
        fn recoverable_custom_signal_keeps_overflow_handler_installed() {
            const TEST: &str = "recoverable_custom_signal_keeps_overflow_handler_installed";
            if is_child(TEST) {
                // SAFETY: The isolated signal probe sets dispositions or raises the signal only
                // within its own process.
                unsafe {
                    libc::signal(libc::SIGSEGV, custom_handler as *const () as usize);
                }
                super::super::protect_current_thread();
                // Even during a named task, synthetic/non-guard faults belong
                // to the host handler rather than the overflow diagnostic.
                super::super::replace_task_helper(Some(b"task_helper"));
                for _ in 0..2 {
                    // SAFETY: The isolated signal probe sets dispositions or raises the signal
                    // only within its own process.
                    assert_eq!(unsafe { libc::raise(libc::SIGSEGV) }, 0);
                }
                assert_eq!(CUSTOM_CALLS.load(Ordering::Relaxed), 2);
                // SAFETY: The native signal record or mask has a valid zero representation. The OS
                // call receives live initialized inputs or writable outputs.
                let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
                assert_eq!(
                    // SAFETY: The native signal record or mask has a valid zero representation.
                    // The OS call receives live initialized inputs or writable outputs.
                    unsafe { libc::sigaction(libc::SIGSEGV, ptr::null(), &mut action) },
                    0
                );
                assert_eq!(action.sa_sigaction, signal_handler as *const () as usize);
                return;
            }
            let output = subprocess(TEST);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        #[test]
        fn thread_protection_is_idempotent_and_reuses_retired_slots() {
            const TEST: &str = "thread_protection_is_idempotent_and_reuses_retired_slots";
            if is_child(TEST) {
                super::super::protect_current_thread();
                let mut first = None;
                for _ in 0..8 {
                    let slot = std::thread::spawn(crate::runtime::serving(|| {
                        super::super::protect_current_thread();
                        let first = super::super::PROTECTION
                            .with(|protection| protection.borrow().as_ref().unwrap().slot as usize);
                        super::super::protect_current_thread();
                        let second = super::super::PROTECTION
                            .with(|protection| protection.borrow().as_ref().unwrap().slot as usize);
                        assert_eq!(first, second);
                        first
                    }))
                    .join()
                    .unwrap();
                    assert_eq!(
                        // SAFETY: Published slot nodes have process lifetime. The registration
                        // protocol synchronizes their per-thread state.
                        unsafe { &*(slot as *const ThreadSlot) }
                            .key
                            .load(Ordering::Acquire),
                        0
                    );
                    assert_eq!(*first.get_or_insert(slot), slot);
                }
                return;
            }
            let output = subprocess(TEST);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        #[test]
        fn owned_alternate_stack_restores_disabled_state() {
            const TEST: &str = "owned_alternate_stack_restores_disabled_state";
            if is_child(TEST) {
                // SAFETY: The current thread owns the alternate-stack registration and its backing
                // mapping through restoration.
                unsafe {
                    let mut original: libc::stack_t = std::mem::zeroed();
                    assert_eq!(libc::sigaltstack(ptr::null(), &mut original), 0);
                    let disabled = libc::stack_t {
                        ss_sp: ptr::null_mut(),
                        ss_flags: libc::SS_DISABLE,
                        ss_size: libc::MINSIGSTKSZ as usize,
                    };
                    assert_eq!(libc::sigaltstack(&disabled, ptr::null_mut()), 0);
                    let owned = AlternateStack::install(page_size().unwrap())
                        .unwrap()
                        .unwrap();
                    let mut active: libc::stack_t = std::mem::zeroed();
                    assert_eq!(libc::sigaltstack(ptr::null(), &mut active), 0);
                    assert_eq!(active.ss_sp, owned.stack);
                    assert!(
                        AlternateStack::install(page_size().unwrap())
                            .unwrap()
                            .is_none()
                    );
                    drop(owned);
                    assert_eq!(libc::sigaltstack(ptr::null(), &mut active), 0);
                    assert_ne!(active.ss_flags & libc::SS_DISABLE, 0);
                    original.ss_size = original.ss_size.max(libc::MINSIGSTKSZ as usize);
                    assert_eq!(libc::sigaltstack(&original, ptr::null_mut()), 0);
                }
                return;
            }
            let output = subprocess(TEST);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        #[test]
        fn guard_classification_has_exclusive_upper_bound() {
            let bounds = Bounds::around(0x10000, 0x1000, 0x1000).unwrap();
            assert!(!bounds.contains(0));
            assert!(!bounds.contains(0xefff));
            assert!(bounds.contains(0xf000));
            assert!(bounds.contains(0x10000));
            assert!(bounds.contains(0x10fff));
            assert!(!bounds.contains(0x11000));
        }

        #[test]
        fn guard_classification_rejects_address_wraparound() {
            assert!(Bounds::around(1, 2, 0).is_err());
            assert!(Bounds::around(usize::MAX, 0, 1).is_err());
            assert!(Bounds::around(1, 0, 0).is_err());
        }

        #[test]
        fn current_thread_guard_is_below_a_live_stack_local() {
            let marker = 0u8;
            let bounds = current_bounds(page_size().unwrap()).unwrap();
            assert!(bounds.upper < &marker as *const u8 as usize);
        }

        #[test]
        fn vacant_registry_slot_can_be_reused_with_new_bounds() {
            let bounds = Bounds::around(0x10000, 0x1000, 0).unwrap();
            let slot = ThreadSlot {
                key: AtomicUsize::new(0),
                lower: AtomicUsize::new(0),
                upper: AtomicUsize::new(0),
                next: ptr::null_mut(),
                diagnostic: Default::default(),
            };
            assert!(slot.claim(2, bounds));
            assert!(!slot.claim(3, bounds));
            assert_eq!(slot.key.load(Ordering::Acquire), 2);
            slot.key.store(0, Ordering::Release);
            let replacement = Bounds::around(0x20000, 0x2000, 0).unwrap();
            assert!(slot.claim(3, replacement));
            assert_eq!(slot.key.load(Ordering::Acquire), 3);
            assert_eq!(slot.lower.load(Ordering::Relaxed), replacement.lower);
            assert_eq!(slot.upper.load(Ordering::Relaxed), replacement.upper);
        }
    }
}

// Windows exception lookup uses an immutable linked registry, as the Unix
// signal handler does. Test it on the host too, without Windows OS calls.
#[cfg(any(target_os = "windows", test))]
mod thread_diagnostics {
    use std::ptr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

    pub(super) struct Slot {
        key: AtomicU32,
        next: AtomicPtr<Slot>,
        pub(super) diagnostic: super::DiagnosticState,
    }

    #[derive(Default)]
    pub(super) struct Registry {
        slots: AtomicPtr<Slot>,
        free: Mutex<Vec<&'static Slot>>,
    }

    impl Registry {
        pub(super) const fn new() -> Self {
            Self {
                slots: AtomicPtr::new(ptr::null_mut()),
                free: Mutex::new(Vec::new()),
            }
        }

        pub(super) fn register(&self, key: u32) -> &'static Slot {
            // Setup alone locks/allocates. The free list makes registration
            // O(1) amortized even for large bursts and repeated thread churn.
            let mut free = self.free.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(slot) = free.pop() {
                slot.diagnostic
                    .context
                    .store(ptr::null_mut(), Ordering::Relaxed);
                slot.diagnostic.publish(None);
                slot.key.store(key, Ordering::Release);
                return slot;
            }
            let head = self.slots.load(Ordering::Acquire);
            let slot = Box::leak(Box::new(Slot {
                key: AtomicU32::new(key),
                next: AtomicPtr::new(head),
                diagnostic: Default::default(),
            }));
            self.slots.store(slot, Ordering::Release);
            slot
        }

        // Only the owning thread releases its slot, outside its handler.
        pub(super) fn release(&self, slot: &'static Slot) {
            let mut free = self.free.lock().unwrap_or_else(|error| error.into_inner());
            slot.key.store(0, Ordering::Release);
            free.push(slot);
        }

        // Called only by the current thread's handler with its own nonzero ID.
        pub(super) fn get(&self, key: u32) -> Option<&super::DiagnosticState> {
            let mut node = self.slots.load(Ordering::Acquire);
            while !node.is_null() {
                // SAFETY: Nodes have process lifetime; next is immutable after publication.
                let slot = unsafe { &*node };
                if slot.key.load(Ordering::Acquire) == key {
                    return Some(&slot.diagnostic);
                }
                node = slot.next.load(Ordering::Relaxed);
            }
            None
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn registry_storage_is_bounded_by_peak_threads_not_churn() {
            use crate::scheduler::scaling_measurements::counting_allocator as counter;
            let registry = Registry::new();
            for peak in [1, 16, 256] {
                let slots: Vec<_> = (1..=peak).map(|key| registry.register(key)).collect();
                let mut count = 0;
                let mut node = registry.slots.load(Ordering::Acquire);
                while !node.is_null() {
                    count += 1;
                    // SAFETY: The registry retains every published node for process lifetime.
                    node = unsafe { &*node }.next.load(Ordering::Relaxed);
                }
                assert_eq!(count, peak);
                for slot in slots {
                    registry.release(slot);
                }
                let before = counter::thread_allocations();
                for key in 1..=1024 {
                    let slot = registry.register(key);
                    assert!(registry.get(key).is_some());
                    registry.release(slot);
                }
                assert_eq!(counter::thread_allocations(), before);
            }
        }

        #[test]
        fn registry_keeps_simultaneous_threads_distinct() {
            let registry = Registry::new();
            let registered = std::sync::Barrier::new(16);
            let inspected = std::sync::Barrier::new(16);
            std::thread::scope(|scope| {
                for key in 1..=16 {
                    let (registry, registered, inspected) = (&registry, &registered, &inspected);
                    scope.spawn(move || {
                        let slot = registry.register(key);
                        registered.wait();
                        let own = registry
                            .get(key)
                            .is_some_and(|state| std::ptr::eq(state, &slot.diagnostic));
                        inspected.wait();
                        registry.release(slot);
                        assert!(own);
                    });
                }
            });
            for key in 1..=16 {
                assert!(registry.get(key).is_none());
            }
        }

        #[test]
        fn registry_reuses_slots_and_clears_names_without_handler_tls() {
            let registry = Registry::new();
            assert!(registry.get(1).is_none());
            let first = registry.register(1);
            first.diagnostic.publish(Some(b"first"));
            let second = registry.register(2);
            second.diagnostic.publish(Some(b"second"));
            assert_eq!(registry.get(1).unwrap().get(), Some(&b"first"[..]));
            assert_eq!(registry.get(2).unwrap().get(), Some(&b"second"[..]));
            registry.release(first);
            assert!(registry.get(1).is_none());
            for key in 3..259 {
                let reused = registry.register(key);
                assert!(std::ptr::eq(first, reused));
                assert_eq!(registry.get(key).unwrap().get(), None);
                reused.diagnostic.publish(Some(b"reused"));
                registry.release(reused);
            }
            assert_eq!(registry.get(2).unwrap().get(), Some(&b"second"[..]));
            registry.release(second);
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::OnceLock;

    const STATUS_STACK_OVERFLOW: u32 = 0xc00000fd;
    static DIAGNOSTICS: super::thread_diagnostics::Registry =
        super::thread_diagnostics::Registry::new();

    // Only the initial, ABI-stable exception code is inspected.
    #[repr(C)]
    struct ExceptionRecord {
        code: u32,
    }

    #[repr(C)]
    struct ExceptionPointers {
        record: *const ExceptionRecord,
        context: *mut c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn SetThreadStackGuarantee(bytes: *mut u32) -> i32;
        fn AddVectoredExceptionHandler(
            first: u32,
            handler: unsafe extern "system" fn(*mut ExceptionPointers) -> i32,
        ) -> *mut c_void;
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn WriteFile(
            file: *mut c_void,
            buffer: *const c_void,
            bytes: u32,
            written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn TerminateProcess(process: *mut c_void, code: u32) -> i32;
        fn ExitProcess(code: u32) -> !;
    }

    unsafe extern "system" fn exception_handler(info: *mut ExceptionPointers) -> i32 {
        // SAFETY: The OS invokes this handler with a valid signal or exception record for this
        // delivery.
        if unsafe { (*(*info).record).code } == STATUS_STACK_OVERFLOW {
            // SAFETY: Registry nodes have process lifetime and this ID is the current thread's.
            // The diagnostic slices outlive WriteFile and written is its writable output.
            unsafe {
                let mut written = 0;
                let helper = DIAGNOSTICS
                    .get(GetCurrentThreadId())
                    .and_then(|state| state.get());
                super::write_diagnostic(
                    helper,
                    crate::task_stack_config::diagnostic_bytes(),
                    |bytes| {
                        WriteFile(
                            GetStdHandle(-12i32 as u32),
                            bytes.as_ptr().cast(),
                            bytes.len() as u32,
                            &mut written,
                            ptr::null_mut(),
                        );
                    },
                );
                TerminateProcess(GetCurrentProcess(), 101);
                ExitProcess(101);
            }
        }
        0 // EXCEPTION_CONTINUE_SEARCH: preserve unrelated exception handling.
    }

    pub(super) struct Protection(&'static super::thread_diagnostics::Slot);

    impl Drop for Protection {
        fn drop(&mut self) {
            DIAGNOSTICS.release(self.0);
        }
    }

    impl Protection {
        pub(super) fn diagnostic(&self) -> &super::DiagnosticState {
            &self.0.diagnostic
        }

        pub(super) fn new() -> Result<Self, String> {
            // A guarantee is thread-lifetime OS state. Windows only increases
            // an existing guarantee, so no previous reservation is destroyed.
            let mut guarantee = 64 * 1024;
            // SAFETY: Windows can read and update the live u32 stack-size argument.
            if unsafe { SetThreadStackGuarantee(&mut guarantee) } == 0 {
                return Err(format!(
                    "SetThreadStackGuarantee: {}",
                    std::io::Error::last_os_error()
                ));
            }
            static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();
            INSTALLED
                .get_or_init(|| {
                    // SAFETY: The handler has the system ABI and remains executable for the process lifetime.
                    if unsafe { AddVectoredExceptionHandler(1, exception_handler) }.is_null() {
                        Err(format!(
                            "AddVectoredExceptionHandler: {}",
                            std::io::Error::last_os_error()
                        ))
                    } else {
                        Ok(())
                    }
                })
                .clone()?;
            // SAFETY: This scalar OS query takes no caller-managed buffer.
            let state = DIAGNOSTICS.register(unsafe { GetCurrentThreadId() });
            Ok(Self(state))
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod platform {
    pub(super) struct Protection(super::DiagnosticState);

    impl Protection {
        pub(super) fn diagnostic(&self) -> &super::DiagnosticState {
            &self.0
        }
        pub(super) fn new() -> Result<Self, String> {
            Err("native stack overflow diagnostics are unsupported on this target".into())
        }
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[test]
    fn diagnostic_writer_is_allocation_free_and_reports_exact_budgets() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;
        for size in [
            0,
            1,
            9,
            10,
            99,
            100,
            1048576,
            1048577,
            8388608,
            16777216,
            1073741824,
            usize::MAX,
        ] {
            for name in [
                "dive",
                "Dive::run",
                "dive<i64>",
                "$lambda.1",
                "<unknown>",
                "",
                "再帰",
            ] {
                let mut buffer = [0u8; 512];
                let mut len = 0;
                let mut writes = 0;
                let before = counter::thread_allocations();
                write_diagnostic(Some(name.as_bytes()), size, |part| {
                    buffer[len..len + part.len()].copy_from_slice(part);
                    len += part.len();
                    writes += 1;
                });
                assert_eq!(counter::thread_allocations(), before);
                assert_eq!(writes, 10, "constant segments independent of budget/name");
                let name = if name.is_empty() { "<unknown>" } else { name };
                assert_eq!(
                    std::str::from_utf8(&buffer[..len]).unwrap(),
                    format!(
                        "Willow runtime error: task stack overflow while executing function {name}; reduce recursion depth or use an iterative algorithm\nHint: increase WILLOW_TASK_STACK_BYTES (current: {size} bytes; valid range: 1048576..1073741824 bytes).\n"
                    )
                );
            }
        }
    }

    #[test]
    fn diagnostic_writer_streams_names_without_copying_or_growing_storage() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;
        for length in [1, 16, 256, 4096] {
            let name = vec![b'x'; length];
            let mut writes = 0;
            let mut bytes = 0;
            let before = counter::thread_allocations();
            write_diagnostic(Some(&name), 8388608, |part| {
                if writes == 1 {
                    assert_eq!(part.as_ptr(), name.as_ptr());
                }
                writes += 1;
                bytes += part.len();
            });
            assert_eq!(counter::thread_allocations(), before);
            assert_eq!(writes, 10);
            assert_eq!(bytes, length + 227);
        }
    }

    #[test]
    fn diagnostic_writer_preserves_the_os_stack_message() {
        let mut writes = 0;
        write_diagnostic(None, usize::MAX, |part| {
            writes += 1;
            assert_eq!(part, b"Willow runtime error: native stack overflow; reduce recursion depth or use an iterative algorithm\n");
        });
        assert_eq!(writes, 1);
    }

    #[test]
    fn protection_setup_failure_reports_runtime_error_without_unwinding() {
        const KEY: &str = "WILLOW_TEST_STACK_PROTECTION_FAILURE";
        if std::env::var_os(KEY).is_some() {
            install_thread_protection(|| Err("injected OS setup failure".into()));
            panic!("failed stack protection returned");
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stack_overflow::diagnostic_tests::protection_setup_failure_reports_runtime_error_without_unwinding",
                "--nocapture",
            ])
            .env(KEY, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("runtime resource exhausted: cannot initialize Willow native stack protection: injected OS setup failure"),
            "{stderr}"
        );
        assert!(!stderr.contains("panicked"), "{stderr}");
        assert!(!stderr.contains("runtime fatal"), "{stderr}");
    }

    #[test]
    fn protection_setup_runs_once_per_thread() {
        std::thread::spawn(|| {
            let calls = std::cell::Cell::new(0);
            for _ in 0..3 {
                install_thread_protection(|| {
                    calls.set(calls.get() + 1);
                    platform::Protection::new()
                });
            }
            assert_eq!(calls.get(), 1);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn task_names_are_static_and_native_stacks_remain_untagged() {
        let state = DiagnosticState::default();
        assert_eq!(state.get(), None);
        assert_eq!(state.replace(Some(b"first")), None);
        assert_eq!(state.replace(Some(b"second-longer")), Some(&b"first"[..]));
        assert_eq!(state.replace(None), Some(&b"second-longer"[..]));
        assert_eq!(state.get(), None);
        assert_eq!(state.replace(Some(b"")), None);
        assert_eq!(state.get(), Some(&b"<unknown>"[..]));
    }

    #[test]
    fn helper_publication_preserves_native_and_handles_empty_names() {
        protect_current_thread();
        let previous = replace_task_helper(None);
        // SAFETY: The nonempty diagnostic names are byte literals with process lifetime and
        // the supplied lengths fit those literals.
        unsafe { willow_stack_helper_set(b"not-a-task".as_ptr(), 10) };
        assert_eq!(replace_task_helper(Some(b"initial")), None);
        for (pointer, len) in [
            (std::ptr::null(), 12),
            (b"ignored".as_ptr(), 0),
            (b"ignored".as_ptr(), -1),
        ] {
            // SAFETY: The nonempty diagnostic names are byte literals with process lifetime
            // and the supplied lengths fit those literals.
            unsafe { willow_stack_helper_set(pointer, len) };
            assert_eq!(
                replace_task_helper(Some(b"initial")),
                Some(&b"<unknown>"[..])
            );
        }
        // SAFETY: The nonempty diagnostic names are byte literals with process lifetime and
        // the supplied lengths fit those literals.
        unsafe { willow_stack_helper_set("補助関数".as_ptr(), "補助関数".len() as i64) };
        assert_eq!(replace_task_helper(previous), Some("補助関数".as_bytes()));
    }

    #[test]
    fn repeated_publication_retains_only_one_static_name() {
        // Deterministic increasing counts: no history, copying, or growth with
        // recursion/call count or name length. Pointer identity proves reuse.
        let state = DiagnosticState::default();
        for count in [1, 16, 256, 4096] {
            for _ in 0..count {
                state.replace(Some(b"recursive_helper"));
            }
            let name = state.get().unwrap();
            assert_eq!(name.as_ptr(), b"recursive_helper".as_ptr());
            assert_eq!(name.len(), 16);
        }
    }
}
