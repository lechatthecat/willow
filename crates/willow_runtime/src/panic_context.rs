//! Explicit Willow language-panic state.
//!
//! This module is deliberately independent of Rust unwinding. A context owns a
//! stack of GC-rooted [`PanicInfo`] objects; generated code in later stages will
//! raise, query, recover, and finish those records through the stable C ABI.
//! The scheduler installs the context belonging to the task it is polling, and
//! synchronous `main` installs a standalone context in `runtime_start`.

pub(crate) mod joined;
mod location;

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::gc::{willow_alloc_typed, willow_gc_add_runtime_root, willow_gc_remove_runtime_root};
#[cfg(test)]
use crate::gc::{willow_pop_roots, willow_push_root};
use crate::string::{willow_string_alloc, willow_string_as_str};

/// `PanicInfo` has the ordinary Willow class-object prefix followed by its four
/// public read-only fields:
///
/// ```text
/// offset  0: runtime type id (reserved; no user construction/dispatch)
/// offset  8: message: String
/// offset 16: file: String
/// offset 24: line: i64
/// offset 32: column: i64
/// ```
#[repr(C)]
struct PanicInfoPayload {
    type_id: i64,
    message: *mut u8,
    file: *mut u8,
    line: i64,
    column: i64,
}

pub const PANIC_INFO_PAYLOAD_SIZE: i64 = size_of::<PanicInfoPayload>() as i64;
const _: () = {
    assert!(PANIC_INFO_PAYLOAD_SIZE == 40);
    assert!(align_of::<PanicInfoPayload>() <= align_of::<crate::gc::GcHeader>());
    assert!(std::mem::offset_of!(PanicInfoPayload, message) == 8);
    assert!(std::mem::offset_of!(PanicInfoPayload, file) == 16);
    assert!(std::mem::offset_of!(PanicInfoPayload, line) == 24);
    assert!(std::mem::offset_of!(PanicInfoPayload, column) == 32);
};
const PANIC_INFO_REF_MASK: u64 = (1 << 1) | (1 << 2);

#[derive(Debug, Clone)]
struct PanicRecord {
    info: usize,
    /// Diagnostic metadata is captured at raise time. Generated propagation
    /// balances and removes caller shadow frames before an outer boundary
    /// eventually reports the panic.
    call_stack: Arc<str>,
    /// Appended only while unwinding stackless activations. Rendering once at
    /// the final boundary keeps deep panic propagation linear in frame count.
    continuation_callers: Option<Arc<ContinuationCaller>>,
    async_stack: Arc<str>,
    reference_call: Option<Arc<str>>,
}

// Persistent diagnostic tails keep propagation through N task joins O(N),
// including when each failed handle remains reachable for another join.
#[derive(Debug)]
struct ContinuationCaller {
    site: crate::stack_trace::TraceSite,
    previous: Option<Arc<ContinuationCaller>>,
}
impl Drop for ContinuationCaller {
    fn drop(&mut self) {
        let mut previous = self.previous.take();
        while let Some(node) = previous {
            match Arc::try_unwrap(node) {
                Ok(mut node) => previous = node.previous.take(),
                Err(_) => break,
            }
        }
    }
}

#[derive(Debug, Default)]
struct PanicState {
    active: Vec<PanicRecord>,
    /// A recovered value remains a runtime root until generated code has put it
    /// in a GC-visible Option/local and acknowledges the ownership transfer.
    returned_roots: Vec<usize>,
    panic_defer_depth: u32,
    execution_site: Option<crate::stack_trace::ExecutionSite>,
}

#[derive(Debug, Default)]
struct ContextData {
    panic: Option<Box<PanicState>>,
    channel: crate::task::ChannelOwnership,
}

const CHANNEL_MULTIPLE: u8 = 1;
const CHANNEL_LEASED: u8 = 2;

struct PanicGuard<'a>(std::sync::MutexGuard<'a, ContextData>);
impl std::ops::Deref for PanicGuard<'_> {
    type Target = Option<Box<PanicState>>;
    fn deref(&self) -> &Self::Target {
        &self.0.panic
    }
}
impl std::ops::DerefMut for PanicGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0.panic
    }
}

pub(crate) struct ChannelGuard<'a>(std::sync::MutexGuard<'a, ContextData>);
impl std::ops::Deref for ChannelGuard<'_> {
    type Target = crate::task::ChannelOwnership;
    fn deref(&self) -> &Self::Target {
        &self.0.channel
    }
}
impl std::ops::DerefMut for ChannelGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0.channel
    }
}

/// Panic state owned by one Willow execution context (task or synchronous
/// entry). It is `Arc`-backed so its address and ownership survive task
/// migration; TLS only caches the context currently installed on a worker.
#[derive(Debug)]
pub struct PanicContext {
    owner: u64,
    pub(crate) task_state: crate::task_state::AtomicTaskState,
    pub(crate) channel_fast_wake: AtomicBool,
    channel_flags: AtomicU8,
    // Most tasks never unwind. Keep the stable preemption/depth addresses in
    // this allocation, and allocate record/root vectors only on first unwind.
    state: Mutex<ContextData>,
    // Contexts can be shared across workers. Publish depth under the state lock;
    // readers need neither that lock nor a worker-local mirror.
    active_depth: AtomicUsize,
    /// Preemption request flag of the owning task. It shares this immovable
    /// `Arc` allocation instead of a separate box per task: task records move
    /// on task-table rehash, and the flag's address must stay valid while a
    /// worker polls the task. Unused by synchronous contexts.
    preempt_flag: AtomicBool,
    /// The owning task has published its terminal frame status. Drive watchers
    /// retain this stable allocation, without keeping the task record or its
    /// GC frame alive. Synchronous contexts leave this unused.
    task_completed: AtomicBool,
}

impl PanicContext {
    /// Channel-state guards are held in canonical order by a bounded select.
    /// One eligibility snapshot and ownership section cover its fair choice
    /// and registration, so cancellation cannot turn an uncommitted choice
    /// into an extra fairness-counter increment between those operations.
    pub(crate) fn select_channel_ownership<R>(
        &self,
        site: Option<crate::stack_trace::ExecutionSite>,
        select: impl FnOnce(&mut crate::task::ChannelOwnership, bool) -> (R, bool),
    ) -> R {
        let state = self.task_state.load();
        let cleanup = (state.cancel_requested()
            || state.lifecycle() == crate::task_state::TaskLifecycle::Cancelling)
            && self.cancellation_cleanup_active();
        let mut links = self.channel_ownership();
        let state = self.task_state.load();
        let eligible = !state.lifecycle().is_terminal()
            && (!(state.cancel_requested()
                || state.lifecycle() == crate::task_state::TaskLifecycle::Cancelling)
                || cleanup);
        let (result, published) = select(&mut links, eligible);
        if published && let Some(site) = site {
            links
                .0
                .panic
                .get_or_insert_with(Box::default)
                .execution_site = Some(site);
        }
        self.channel_flags
            .store(u8::from(links.wait_channels().len() > 1), Ordering::Relaxed);
        result
    }

    /// A select probe may own the reverse links while its poll remains active.
    /// Foreign wakes use the stable state word; foreign removals log exact
    /// revocations in the vacated cell. Restoration replays that log before
    /// returning ownership. Never retain this lease across a poll boundary or
    /// a nested task drive.
    pub(crate) fn lease_select_channels(&self) -> crate::task::ChannelOwnership {
        let mut links = self.channel_ownership();
        assert_eq!(
            self.channel_flags
                .fetch_or(CHANNEL_LEASED, Ordering::Relaxed)
                & CHANNEL_LEASED,
            0,
            "select leases cannot nest"
        );
        std::mem::take(&mut *links)
    }

    pub(crate) fn restore_select_channels(
        &self,
        mut channels: crate::task::ChannelOwnership,
        site: Option<crate::stack_trace::ExecutionSite>,
    ) {
        let mut links = self.channel_ownership();
        // Foreign close/wake compensation records exact revocations in the
        // vacated cell. Apply them before publishing ownership back to the task,
        // so a closed-aware winning arm cannot leave a dangling native token.
        for token in links.take_wait_channels() {
            channels.clear_channel_ownership(token);
        }
        *links = channels;
        self.channel_flags
            .store(u8::from(links.wait_channels().len() > 1), Ordering::Relaxed);
        if let Some(site) = site {
            links
                .0
                .panic
                .get_or_insert_with(Box::default)
                .execution_site = Some(site);
        }
    }

    pub(crate) fn try_install_channel_token(
        &self,
        token: crate::task::ChannelOwnershipToken,
        site: Option<crate::stack_trace::ExecutionSite>,
    ) -> bool {
        let state = self.task_state.load();
        let cleanup = (state.cancel_requested()
            || state.lifecycle() == crate::task_state::TaskLifecycle::Cancelling)
            && self.cancellation_cleanup_active();
        let mut links = self.channel_ownership();
        let state = self.task_state.load();
        if state.lifecycle().is_terminal()
            || ((state.cancel_requested()
                || state.lifecycle() == crate::task_state::TaskLifecycle::Cancelling)
                && !cleanup)
        {
            return false;
        }
        if let Some(site) = site {
            links
                .0
                .panic
                .get_or_insert_with(Box::default)
                .execution_site = Some(site);
        }
        let installed = links.install_channel_ownership(token);
        self.channel_flags
            .store(u8::from(links.wait_channels().len() > 1), Ordering::Relaxed);
        installed
    }
    pub(crate) fn install_channel_token(
        &self,
        token: crate::task::ChannelOwnershipToken,
        site: Option<crate::stack_trace::ExecutionSite>,
    ) -> bool {
        let mut links = self.channel_ownership();
        if let Some(site) = site {
            links
                .0
                .panic
                .get_or_insert_with(Box::default)
                .execution_site = Some(site);
        }
        let installed = links.install_channel_ownership(token);
        self.channel_flags
            .store(u8::from(links.wait_channels().len() > 1), Ordering::Relaxed);
        installed
    }
    pub(crate) fn clear_channel_token(&self, token: crate::task::ChannelOwnershipToken) -> bool {
        let mut links = self.channel_ownership();
        if self.channel_flags.load(Ordering::Relaxed) & CHANNEL_LEASED != 0 {
            links.record_select_revocation(token);
            return false;
        }
        let removed = links.clear_channel_ownership(token);
        self.channel_flags
            .store(u8::from(links.wait_channels().len() > 1), Ordering::Relaxed);
        removed
    }
    pub(crate) fn take_select_channels(&self, channels: &mut [crate::channel::SelectCleanup]) {
        let mut links = self.channel_ownership();
        links.take_select_channels(channels);
        self.channel_flags
            .store(u8::from(links.wait_channels().len() > 1), Ordering::Relaxed);
    }

    pub(crate) fn take_channel_tokens(&self) -> Vec<crate::task::ChannelOwnershipToken> {
        let mut links = self.channel_ownership();
        let tokens = links.take_wait_channels();
        self.channel_flags.store(0, Ordering::Relaxed);
        tokens
    }
    pub(crate) fn has_multiple_channels(&self) -> bool {
        self.channel_flags.load(Ordering::Relaxed) & CHANNEL_MULTIPLE != 0
    }

    pub(crate) fn channel_ownership(&self) -> ChannelGuard<'_> {
        crate::observation::record(crate::observation::Event::ChannelOwnershipLocks, 1);
        ChannelGuard(willow_abi::sync::recover_lock(self.state.lock()))
    }

    pub(crate) fn execution_site(&self) -> Option<crate::stack_trace::ExecutionSite> {
        self.lock()
            .as_ref()
            .and_then(|state| state.execution_site.clone())
    }

    pub(crate) fn set_execution_site(&self, site: crate::stack_trace::ExecutionSite) {
        self.lock().get_or_insert_with(Box::default).execution_site = Some(site);
    }

    pub(crate) fn cancellation_cleanup_active(&self) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|state| state.panic_defer_depth > 0 && state.active.is_empty())
    }

    pub fn new(owner: u64) -> Self {
        Self {
            owner,
            task_state: crate::task_state::AtomicTaskState::new(),
            channel_fast_wake: AtomicBool::new(false),
            channel_flags: AtomicU8::new(0),
            state: Mutex::new(ContextData::default()),
            active_depth: AtomicUsize::new(0),
            preempt_flag: AtomicBool::new(false),
            task_completed: AtomicBool::new(false),
        }
    }

    pub(crate) fn preempt_flag(&self) -> &AtomicBool {
        &self.preempt_flag
    }

    pub(crate) fn task_completed(&self) -> bool {
        self.task_completed.load(Ordering::Acquire)
    }

    pub(crate) fn publish_task_completion(&self) {
        self.task_completed.store(true, Ordering::Release);
    }

    pub fn owner(&self) -> u64 {
        self.owner
    }

    fn lock(&self) -> PanicGuard<'_> {
        PanicGuard(willow_abi::sync::recover_lock(self.state.lock()))
    }

    fn active(&self) -> bool {
        self.depth() != 0
    }

    pub(crate) fn depth_ptr(&self) -> *mut AtomicUsize {
        (&raw const self.active_depth).cast_mut()
    }

    fn depth(&self) -> usize {
        self.active_depth.load(Ordering::Acquire)
    }

    fn push(&self, info: *mut u8) {
        let record = PanicRecord {
            info: info as usize,
            call_stack: crate::stack_trace::panic_call_stack_text(
                // SAFETY: The retained PanicInfo keeps its initialized fields live through this
                // read.
                unsafe { panic_info_file(info) },
                // SAFETY: The retained PanicInfo keeps its initialized fields live through this
                // read.
                unsafe { panic_info_line(info) } as usize,
                // SAFETY: The retained PanicInfo keeps its initialized fields live through this
                // read.
                unsafe { panic_info_column(info) } as usize,
            )
            .into(),
            continuation_callers: None,
            async_stack: crate::scheduler::async_chain_text().into(),
            reference_call: crate::reference_debug::current_reference_call()
                .as_ref()
                .map(|context| crate::reference_debug::reference_call_context_text(context).into()),
        };
        let mut state = self.lock();
        let state = state.get_or_insert_with(Box::default);
        state.active.push(record);
        self.active_depth
            .store(state.active.len(), Ordering::Release);
    }

    fn enter_defer(&self) {
        let mut state = self.lock();
        let state = state.get_or_insert_with(Box::default);
        state.panic_defer_depth = state
            .panic_defer_depth
            .checked_add(1)
            .unwrap_or_else(|| fatal_invariant("panic-defer depth overflow"));
    }

    fn leave_defer(&self) {
        let mut state = self.lock();
        let state = state
            .as_mut()
            .unwrap_or_else(|| fatal_invariant("panic-defer depth underflow"));
        state.panic_defer_depth = state
            .panic_defer_depth
            .checked_sub(1)
            .unwrap_or_else(|| fatal_invariant("panic-defer depth underflow"));
    }

    fn recover(&self) -> *mut u8 {
        let mut state = self.lock();
        let Some(state) = state.as_mut() else {
            return std::ptr::null_mut();
        };
        if state.panic_defer_depth == 0 {
            return std::ptr::null_mut();
        }
        let Some(record) = state.active.pop() else {
            return std::ptr::null_mut();
        };
        self.active_depth
            .store(state.active.len(), Ordering::Release);
        state.returned_roots.push(record.info);
        record.info as *mut u8
    }

    fn release_recovered(&self, info: *mut u8) -> bool {
        if info.is_null() {
            return false;
        }
        let removed = {
            let mut state = self.lock();
            let Some(state) = state.as_mut() else {
                return false;
            };
            let Some(index) = state
                .returned_roots
                .iter()
                .rposition(|candidate| *candidate == info as usize)
            else {
                return false;
            };
            state.returned_roots.swap_remove(index);
            true
        };
        if removed {
            // SAFETY: The runtime keeps this nonmoving payload at its registered address
            // through removal.
            unsafe { willow_gc_remove_runtime_root(info) };
        }
        removed
    }

    fn snapshot(&self) -> PanicContextSnapshot {
        let state = self.lock();
        PanicContextSnapshot {
            owner: self.owner,
            active: state.as_ref().map_or(0, |state| state.active.len()),
            returned_roots: state.as_ref().map_or(0, |state| state.returned_roots.len()),
            panic_defer_depth: state.as_ref().map_or(0, |state| state.panic_defer_depth),
        }
    }

    fn diagnostic_records(&self) -> Vec<PanicRecord> {
        self.lock()
            .as_ref()
            .map_or_else(Vec::new, |state| state.active.clone())
    }
}

impl Drop for PanicContext {
    fn drop(&mut self) {
        let state = willow_abi::sync::recover_lock(self.state.get_mut());
        let Some(state) = state.panic.as_mut() else {
            return;
        };
        for info in state
            .active
            .drain(..)
            .map(|record| record.info)
            .chain(state.returned_roots.drain(..))
        {
            // SAFETY: The runtime keeps this nonmoving payload at its registered address
            // through removal.
            unsafe { willow_gc_remove_runtime_root(info as *mut u8) };
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanicContextSnapshot {
    pub owner: u64,
    pub active: usize,
    pub returned_roots: usize,
    pub panic_defer_depth: u32,
}

thread_local! {
    static CURRENT_CONTEXT: RefCell<Option<Arc<PanicContext>>> = const { RefCell::new(None) };
}

/// Replace the worker-local cache and return the previously installed context.
/// Ownership remains in `Arc`; TLS never owns panic state by itself.
pub fn replace_current_context(context: Option<Arc<PanicContext>>) -> Option<Arc<PanicContext>> {
    let old = CURRENT_CONTEXT.with(|slot| slot.replace(context));
    crate::generated_context::refresh_panic_depth();
    old
}

/// Borrow only long enough to publish the address; CURRENT_CONTEXT retains ownership.
pub(crate) fn current_depth_ptr() -> Option<*mut AtomicUsize> {
    CURRENT_CONTEXT.with(|slot| slot.borrow().as_ref().map(|context| context.depth_ptr()))
}

pub(crate) fn with_current_context<R>(f: impl FnOnce(Option<&PanicContext>) -> R) -> R {
    CURRENT_CONTEXT.with(|slot| f(slot.borrow().as_deref()))
}

pub(crate) fn with_current_context_arc<R>(f: impl FnOnce(Option<&Arc<PanicContext>>) -> R) -> R {
    CURRENT_CONTEXT.with(|slot| f(slot.borrow().as_ref()))
}

pub fn current_context() -> Option<Arc<PanicContext>> {
    CURRENT_CONTEXT.with(|slot| slot.borrow().clone())
}

/// A stackless caller has no native call frame left at the raise site.
/// Record its static location before resuming that caller's cleanup.
pub(crate) fn append_continuation_caller(trace: Option<crate::stack_trace::AsyncTaskTrace>) {
    let Some(site) = trace.and_then(|trace| trace.site()) else {
        return;
    };
    if let Some(context) = current_context()
        && let Some(state) = context.lock().as_mut()
        && let Some(record) = state.active.last_mut()
    {
        record.continuation_callers = Some(Arc::new(ContinuationCaller {
            site,
            previous: record.continuation_callers.take(),
        }));
    }
}

pub fn current_snapshot() -> Option<PanicContextSnapshot> {
    current_context().map(|context| context.snapshot())
}

fn require_current_context() -> Arc<PanicContext> {
    current_context().unwrap_or_else(|| {
        fatal_invariant("language panic ABI called without an installed execution context")
    })
}

pub(crate) fn fatal_invariant(message: &str) -> ! {
    crate::failure::fatal_invariant(message)
}

fn alloc_string_or_empty(input: *const u8, fallback: &str) -> *mut u8 {
    if !input.is_null() {
        return input as *mut u8;
    }
    // SAFETY: The native input remains readable for its full byte length through the copy.
    unsafe { willow_string_alloc(fallback.as_ptr(), fallback.len() as i64) }
}

fn alloc_panic_info(message: *const u8, file: *const u8, line: i64, column: i64) -> *mut u8 {
    let message = crate::gc::GcRootHandle::new(message.cast_mut());
    let file = crate::gc::GcRootHandle::new(file.cast_mut());
    // Either fallback can allocate; protect both supplied inputs first.
    if message.load().is_null() {
        message.store(alloc_string_or_empty(std::ptr::null(), "explicit panic"));
    }
    if file.load().is_null() {
        file.store(alloc_string_or_empty(std::ptr::null(), ""));
    }

    let info = willow_alloc_typed(PANIC_INFO_PAYLOAD_SIZE, PANIC_INFO_REF_MASK);
    if info.is_null() {
        fatal_invariant("PanicInfo allocation failed");
    }
    // SAFETY: this fresh GC allocation has the size and alignment of PanicInfoPayload.
    // Initialize its scalar words directly and publish both traced fields via the barrier.
    unsafe {
        let fields = info.cast::<PanicInfoPayload>();
        (*fields).type_id = 0;
        for (slot, value) in [
            (&raw mut (*fields).message, message.load()),
            (&raw mut (*fields).file, file.load()),
        ] {
            crate::gc::willow_gc_write_barrier(
                info,
                std::ptr::null_mut(),
                value,
                crate::gc::GcStoreDestination::ObjectField as i64,
            );
            crate::gc::store_gc_reference(slot, value);
        }
        (*fields).line = line.max(0);
        (*fields).column = column.max(0);
    }
    // SAFETY: The runtime keeps this nonmoving payload at its registered address through
    // removal.
    unsafe { willow_gc_add_runtime_root(info) };
    info
}

/// Raise a recoverable user-visible language fault from a Rust runtime helper.
/// The helper must return an ABI-neutral value immediately afterwards; it must
/// never continue the failed operation. `file` is an optional Willow String.
///
/// # Safety
/// Each non-null string argument must point to a live, aligned Willow String with its
/// initialized length and UTF-8 payload. Keep the bytes stable and immutable through the
/// borrow.
pub(crate) unsafe fn raise_language_message_at(
    message: &str,
    file: *const u8,
    line: i64,
    column: i64,
) {
    let rooted_file = crate::gc::GcRootHandle::new(file as *mut u8);
    let message = crate::string::willow_string_from_str(message);
    // SAFETY: The optional source file is null or a current Willow string and the panic path
    // roots its string inputs before allocation.
    unsafe { willow_panic_raise(message, rooted_file.load(), line, column) };
}

/// Raise a runtime fault that has no location of its own (array bounds, a
/// blocked channel operation, awaiting a cancelled task). Generated code publishes
/// the enclosing statement before calls that can raise, so the fault records
/// `file:line:column` in either build mode.
pub(crate) fn raise_language_message(message: &str) {
    let (file, line, column) = current_fault_site();
    if file.is_empty() {
        // SAFETY: The optional source file is null or a current Willow string and the panic
        // path roots its string inputs before allocation.
        unsafe { raise_language_message_at(message, std::ptr::null(), line, column) };
        return;
    }
    let file_string =
        // SAFETY: The native input remains readable for its full byte length through the copy.
        crate::gc::GcRootHandle::new(unsafe { willow_string_alloc(file.as_ptr(), file.len() as i64) });
    // SAFETY: The optional source file is null or a current Willow string and the panic path
    // roots its string inputs before allocation.
    unsafe { raise_language_message_at(message, file_string.load(), line, column) };
}

/// File of the published fault site. Generated code publishes its static
/// string data, which is borrowed rather than copied on every raising call.
enum FaultFile {
    Static(&'static [u8]),
    Owned(String),
}

impl FaultFile {
    const NONE: Self = Self::Static(&[]);

    fn to_text(&self) -> String {
        match self {
            Self::Static(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            Self::Owned(file) => file.clone(),
        }
    }
}

thread_local! {
    /// Statement being executed by generated code on this thread.
    /// Set immediately before each runtime call that can raise, so it is never
    /// read as a stale value by the fault it describes.
    static FAULT_SITE: RefCell<(FaultFile, i64, i64)> = const { RefCell::new((FaultFile::NONE, 0, 0)) };
}

pub(crate) fn current_fault_site() -> (String, i64, i64) {
    FAULT_SITE.with(|site| {
        let site = site.borrow();
        (site.0.to_text(), site.1, site.2)
    })
}

/// Publish a site whose file is generated static data, without copying it.
pub(crate) fn set_static_fault_site(site: crate::stack_trace::TraceSite) {
    FAULT_SITE.with(|slot| {
        *slot.borrow_mut() = (
            FaultFile::Static(site.file()),
            site.line() as i64,
            site.col() as i64,
        )
    });
}

/// Publish the source location generated code is about to execute. `file` is a
/// pointer to raw UTF-8 bytes (NOT a Willow String) with an explicit length,
/// copied onto the Rust heap so the fault site never allocates on the GC heap.
/// Generated code publishes through `willow_trace_site_set` instead.
///
/// # Safety
/// For each non-null pointer with a positive length, its allocation must contain that many
/// initialized, readable bytes, immutable through the synchronous copy.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_fault_site_set(
    file: *const u8,
    file_len: i64,
    line: i64,
    column: i64,
) {
    let file = if file.is_null() || file_len <= 0 {
        String::new()
    } else {
        // SAFETY: The generated fault-site ABI supplies file_len readable filename bytes for this
        // call.
        String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(file, file_len as usize) })
            .into_owned()
    };
    FAULT_SITE
        .with(|site| *site.borrow_mut() = (FaultFile::Owned(file), line.max(0), column.max(0)));
}

/// Drop the published fault site (used by tests and by contexts that leave
/// generated code, so a later fault cannot inherit an unrelated location).
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_fault_site_clear() {
    FAULT_SITE.with(|site| *site.borrow_mut() = (FaultFile::NONE, 0, 0));
}

/// True while generated code is running a defer as compiler-driven cleanup —
/// panic unwinding or cancellation cleanup. Scheduler-driving compatibility
/// APIs use this to reject nested drives before another task can run.
///
/// The depth alone is the signal: `willow_panic_enter_defer` is emitted only by
/// the panic-cleanup and cancel-cleanup entries, never by ordinary defer
/// execution. Requiring an active panic record on top of it would drop the
/// guard exactly where it is still needed — after `recover()` consumed the
/// panic but the deferred body is still running, and throughout cancellation
/// cleanup, which has no panic record at all.
pub(crate) fn panic_unwind_cleanup_active() -> bool {
    current_context().is_some_and(|context| context.snapshot().panic_defer_depth > 0)
}

/// Parking the current task differs from recursively driving another task.
/// An active panic cannot suspend cleanup. After recovery (or during ordinary
/// cancellation cleanup), a lent native stack may park without scheduler reentry.
pub(crate) fn panic_cleanup_suspension_forbidden() -> bool {
    current_context().is_some_and(|context| {
        // Ordinary waits and recovered cleanup use the existing published
        // depth word; they need neither the cold-state lock nor new task data.
        context.active()
            && context
                .lock()
                .as_ref()
                .is_some_and(|state| state.panic_defer_depth > 0 && !state.active.is_empty())
    })
}

/// Push a recoverable language panic onto the current execution context.
/// Unlike the legacy `willow_panic` entry, this returns to compiler-generated
/// propagation code and never invokes host unwinding.
///
/// # Safety
/// Each non-null string argument must point to a live, aligned Willow String with its
/// initialized length and UTF-8 payload. Keep the bytes stable and immutable through the
/// borrow.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_panic_raise(
    message: *const u8,
    file: *const u8,
    line: i64,
    column: i64,
) {
    let context = require_current_context();
    let info = alloc_panic_info(message, file, line, column);
    context.push(info);
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_panic_active() -> i32 {
    active_reason()
}

fn active_reason() -> i32 {
    CURRENT_CONTEXT.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|context| context.active()) as i32
    })
}

/// Combined compiler unwind state. The panic bit is exactly panic_active;
/// cancellation uses the existing task-stack state and cleanup suppression.
/// No second cancellation flag or panic record is introduced. Neither query
/// allocates, suspends, or changes the panic depth. Both bits can coexist.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_unwind_reason() -> i32 {
    use willow_abi::unwind_reason::{CANCEL, PANIC};
    (active_reason() * PANIC) | (crate::preempt::sync_cancelled() * CANCEL)
}

/// Number of active language-panic records in the current execution context.
/// Generated calls compare before/after depth so an already-active outer panic
/// does not make a harmless helper look like it raised a nested panic.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_panic_depth() -> i32 {
    CURRENT_CONTEXT.with(|slot| {
        slot.borrow()
            .as_ref()
            .map_or(0, |context| context.depth().try_into().unwrap_or(i32::MAX))
    })
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_panic_enter_defer() {
    require_current_context().enter_defer();
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_panic_leave_defer() {
    require_current_context().leave_defer();
}

/// Consume the top panic only while compiler-generated panic-defer code is
/// active. The returned object remains runtime-rooted until
/// [`willow_panic_release_recovered`] acknowledges transfer to GC-visible
/// generated storage.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_panic_recover() -> *mut u8 {
    require_current_context().recover()
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_panic_release_recovered(info: *mut u8) {
    if !require_current_context().release_recovered(info) {
        fatal_invariant("released PanicInfo without a matching recover transfer");
    }
}

/// Finish an unhandled language panic. Compiler/runtime corruption must call a
/// separate fatal ABI and therefore never reaches this recoverable path.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_panic_finish_unhandled() -> ! {
    let async_chain = crate::scheduler::async_chain_text();
    finish_unhandled_with_async_chain(&async_chain)
}

// Lets tests observe the report point; an empty inline function otherwise.
#[cfg(test)]
use tests::observe_unhandled_report;
#[cfg(not(test))]
#[inline(always)]
fn observe_unhandled_report() {}

/// Report an active task-owned language panic after the scheduler has already
/// published/reaped the task as Panicked. The chain is captured before task
/// removal, while the TLS-held PanicContext keeps every PanicInfo rooted.
pub(crate) fn finish_unhandled_with_async_chain(async_chain: &str) -> ! {
    let context = require_current_context();
    let records = context.diagnostic_records();
    if records.is_empty() {
        fatal_invariant("finish-unhandled called without an active panic");
    }
    observe_unhandled_report();
    let async_chain = records
        .last()
        .map(|record| record.async_stack.as_ref())
        .filter(|chain| !chain.is_empty())
        .unwrap_or(async_chain);
    for (index, record) in records.iter().rev().enumerate() {
        let info = record.info as *mut u8;
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        let message = unsafe { panic_info_message(info) };
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        let file = unsafe { panic_info_file(info) };
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        let line = unsafe { panic_info_line(info) };
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        let column = unsafe { panic_info_column(info) };
        if index == 0 {
            if file.is_empty() {
                eprintln!("runtime panic: {message}");
            } else {
                eprintln!("runtime panic: {message} at {file}:{line}:{column}");
            }
        } else {
            eprintln!("while unwinding panic: {message}");
        }
        if index == 0 {
            if let Some(reference) = &record.reference_call {
                eprintln!("{reference}");
            }
            if !record.call_stack.is_empty() {
                eprintln!("{}", record.call_stack);
                let base = record.call_stack.lines().count().saturating_sub(1);
                let mut callers = Vec::new();
                let mut next = record.continuation_callers.as_deref();
                while let Some(caller) = next {
                    callers.push(&caller.site);
                    next = caller.previous.as_deref();
                }
                for (index, site) in callers.into_iter().rev().enumerate() {
                    eprintln!(
                        "  {}: {} at {}:{}:{}",
                        base + index,
                        site.function_name(),
                        site.file_name(),
                        site.line(),
                        site.col(),
                    );
                }
            } else if file.is_empty() {
                // Only a release build without debug info reports a fault
                // with neither a location nor a call stack.
                eprintln!("{MISSING_LOCATION_NOTE}");
            }
        }
    }
    if !async_chain.is_empty() {
        eprintln!("{async_chain}");
    }
    crate::gc_telemetry::flush_observations();
    crate::exit::terminate_without_teardown(crate::exit::PANIC_EXIT_CODE);
}

/// Printed under a panic that has neither a source location nor a call stack.
pub(crate) const MISSING_LOCATION_NOTE: &str = "note: this release build records no location for runtime faults; rebuild with `--release --debug-info` to see where the panic happened and its call stack";

/// # Safety
/// `info` must be a live `PanicInfo` allocated by this module. Its message
/// string must stay alive and at the same address throughout the borrow.
pub unsafe fn panic_info_message<'a>(info: *mut u8) -> &'a str {
    // SAFETY: The caller retains this PanicInfo. Its GC allocation meets PanicInfoPayload's
    // checked size and alignment.
    unsafe { willow_string_as_str((*info.cast::<PanicInfoPayload>()).message) }
}

/// # Safety
/// `info` must be a live `PanicInfo` allocated by this module. Its file
/// string must stay alive and at the same address throughout the borrow.
pub unsafe fn panic_info_file<'a>(info: *mut u8) -> &'a str {
    // SAFETY: The caller retains this PanicInfo. Its GC allocation meets PanicInfoPayload's
    // checked size and alignment.
    unsafe { willow_string_as_str((*info.cast::<PanicInfoPayload>()).file) }
}

/// # Safety
/// `info` must be a live `PanicInfo` payload allocated by this module.
pub unsafe fn panic_info_line(info: *mut u8) -> i64 {
    // SAFETY: The caller retains this PanicInfo. Its GC allocation meets PanicInfoPayload's
    // checked size and alignment.
    unsafe { (*info.cast::<PanicInfoPayload>()).line }
}

/// # Safety
/// `info` must be a live `PanicInfo` payload allocated by this module.
pub unsafe fn panic_info_column(info: *mut u8) -> i64 {
    // SAFETY: The caller retains this PanicInfo. Its GC allocation meets PanicInfoPayload's
    // checked size and alignment.
    unsafe { (*info.cast::<PanicInfoPayload>()).column }
}

/// A structured task-loan or local-executor exit must drain its children even during unwind.
/// Keep the original panic rooted, temporarily expose cancellation-cleanup
/// semantics to the scheduler, then restore it before returning to generated code.
pub(crate) struct StructuredTaskCleanup {
    context: Arc<PanicContext>,
    active: Vec<PanicRecord>,
    defer_depth: u32,
}
impl StructuredTaskCleanup {
    pub(crate) fn enter() -> Self {
        let context = current_context().expect("structured cleanup has an execution context");
        let (active, defer_depth) = {
            let mut state = context.lock();
            let state = state.get_or_insert_with(Box::default);
            let active = std::mem::take(&mut state.active);
            let depth = state.panic_defer_depth;
            state.panic_defer_depth = depth.checked_add(1).expect("cleanup depth overflow");
            context.active_depth.store(0, Ordering::Release);
            (active, depth)
        };
        Self {
            context,
            active,
            defer_depth,
        }
    }
}
impl Drop for StructuredTaskCleanup {
    fn drop(&mut self) {
        let mut state = self.context.lock();
        let state = state.as_mut().expect("cleanup state remains installed");
        if !state.active.is_empty() {
            fatal_invariant("panic during structured task cleanup");
        }
        state.active = std::mem::take(&mut self.active);
        state.panic_defer_depth = self.defer_depth;
        self.context
            .active_depth
            .store(state.active.len(), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::{
        isolated_runtime, runtime_root_count, willow_gc_allocated_bytes, willow_gc_collect,
        willow_gc_init,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn joined_panic_diagnostic_copies_share_storage_linearly() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;
        for count in [8, 64, 512] {
            let original = PanicRecord {
                info: 0,
                call_stack: "trace".repeat(4096).into(),
                continuation_callers: None,
                async_stack: "async".repeat(4096).into(),
                reference_call: None,
            };
            let mut copies = Vec::with_capacity(count);
            let before = counter::thread_allocations();
            for _ in 0..count {
                copies.push(original.clone());
            }
            assert_eq!(counter::thread_allocations() - before, 0);
            for copy in &copies {
                assert!(Arc::ptr_eq(&copy.call_stack, &original.call_stack));
                assert!(Arc::ptr_eq(&copy.async_stack, &original.async_stack));
            }
            println!("joined panic copies={count} metadata allocations=0");
        }
    }

    #[test]
    fn idle_contexts_keep_only_stable_flags_without_allocating_panic_records() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;
        for count in [1, 64, 1024, 4096] {
            let mut contexts = Vec::with_capacity(count);
            let allocations = counter::thread_allocations();
            let bytes = counter::thread_bytes();
            for owner in 0..count {
                contexts.push(Arc::new(PanicContext::new(owner as u64)));
            }
            let bytes = counter::thread_bytes() - bytes;
            assert_eq!(counter::thread_allocations() - allocations, count);
            // Arc counts plus the context. macOS std `Mutex` holds a pointer
            // to its lazily boxed pthread mutex where Linux and Windows hold
            // an inline futex word, so its poison flag pads one more word.
            let budget = if cfg!(target_os = "macos") { 72 } else { 64 };
            assert!(bytes <= budget * count, "bytes={bytes} count={count}");
            // macOS initializes its native mutex lazily. This is lock storage,
            // independent of the lazy PanicState and its record/root vectors.
            let before_locks = counter::thread_allocations();
            for context in &contexts {
                assert!(context.lock().is_none());
            }
            let native_locks = counter::thread_allocations() - before_locks;
            if cfg!(target_os = "macos") {
                assert!(native_locks <= count);
            } else {
                assert_eq!(native_locks, 0);
            }
            let allocations = counter::thread_allocations();
            for context in &contexts {
                assert_eq!(context.snapshot().active, 0);
                assert_eq!(context.snapshot().returned_roots, 0);
                assert!(context.diagnostic_records().is_empty());
                assert!(context.recover().is_null());
                assert!(context.lock().is_none());
                context.preempt_flag().store(true, Ordering::Relaxed);
                assert!(context.preempt_flag().load(Ordering::Relaxed));
                assert_eq!(context.depth(), 0);
            }
            assert_eq!(counter::thread_allocations(), allocations);
            println!("idle contexts={count} allocated_bytes={bytes} observation_allocations=0");
        }
    }

    thread_local! {
        static REPORT_OBSERVER: std::cell::RefCell<Option<Box<dyn Fn()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn observe_unhandled_report() {
        REPORT_OBSERVER.with(|observer| {
            if let Some(observer) = observer.borrow().as_ref() {
                observer();
            }
        });
    }

    #[test]
    fn panicked_poll_is_terminalized_before_reporting() {
        use crate::async_frame::{
            WILLOW_FRAME_STATUS_PANICKED, frame_terminal_status, willow_async_frame_alloc,
        };
        use crate::scheduler::*;
        const CHILD: &str = "WILLOW_TEST_PANIC_REPORT_CHILD";
        const MARKER: &str = "panic-report-observed-terminal-and-clean";
        if std::env::var_os(CHILD).is_none() {
            for workers in ["1", "4"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "panic_context::tests::panicked_poll_is_terminalized_before_reporting",
                        "--nocapture",
                    ])
                    .env(CHILD, "1")
                    .env("WILLOW_WORKERS", workers)
                    .output()
                    .unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    output.status.code(),
                    Some(crate::exit::PANIC_EXIT_CODE),
                    "unhandled panic must exit, not abort: {stderr}"
                );
                assert!(stderr.contains(MARKER), "workers={workers}: {stderr}");
                assert!(stderr.contains("runtime panic: report-order"), "{stderr}");
            }
            return;
        }
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        reset_global_scheduler_for_test();
        unsafe extern "C" fn poll(frame: *mut std::ffi::c_void) -> i32 {
            let id = willow_sched_current_task();
            // Keep a real I/O registration alive until the report observer;
            // an empty cleanup queue alone would also pass if enqueue broke.
            #[cfg(unix)]
            let sockets = {
                use std::os::fd::AsRawFd;
                let sockets = std::os::unix::net::UnixStream::pair().unwrap();
                assert_eq!(crate::netpoll::willow_netpoll_init(), 0);
                assert_eq!(
                    crate::netpoll::willow_netpoll_register(i64::from(sockets.0.as_raw_fd()), 1),
                    0
                );
                assert!(crate::netpoll::has_waiters());
                sockets
            };
            REPORT_OBSERVER.with(|observer| {
                *observer.borrow_mut() = Some(Box::new(move || {
                    assert_eq!(
                        // SAFETY: The frame owner retains the initialized ABI status word through
                        // this atomic access.
                        unsafe { frame_terminal_status(frame) },
                        WILLOW_FRAME_STATUS_PANICKED
                    );
                    assert_eq!(willow_sched_task_state(id), -1);
                    assert_eq!(willow_sched_heavy_task_count(), 0);
                    assert_eq!(willow_sched_queue_entry_count(), 0);
                    assert_eq!(willow_sched_pending_cleanup_count(), 0);
                    #[cfg(unix)]
                    {
                        let _keep_registration_alive = &sockets;
                        assert!(!crate::netpoll::has_waiters());
                    }
                    eprintln!("{MARKER}");
                }));
            });
            raise("report-order", "", 0, 0);
            crate::task::RUNTIME_POLL_PANICKED
        }
        let frame = willow_async_frame_alloc(0, 0);
        // SAFETY: The supplied callback matches this frame layout; the frame storage remains
        // live across scheduling and callback execution.
        let id = (unsafe { willow_sched_spawn_cooperative(poll, frame) }) as u64;
        willow_sched_run_until(id);
        panic!("unhandled task panic returned");
    }

    #[test]
    fn m2_panicked_frame_reclaims_before_fatal_report() {
        use crate::async_frame::{
            WILLOW_FRAME_STATUS_PANICKED, frame_terminal_status, willow_async_frame_alloc,
        };
        use crate::scheduler::*;
        const CHILD: &str = "WILLOW_TEST_FRAME_PANIC_SLOTS";
        const MARKER: &str = "panic-frame-reclaimed";
        if std::env::var_os(CHILD).is_none() {
            for workers in ["1", "4", "8"] {
                for slots in ["1", "64", "4096"] {
                    let output = std::process::Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "panic_context::tests::m2_panicked_frame_reclaims_before_fatal_report",
                            "--nocapture",
                        ])
                        .env(CHILD, slots)
                        .env("WILLOW_WORKERS", workers)
                        .output()
                        .unwrap();
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    assert_eq!(
                        output.status.code(),
                        Some(crate::exit::PANIC_EXIT_CODE),
                        "workers={workers} slots={slots}: {stderr}"
                    );
                    assert!(
                        stderr.contains(MARKER),
                        "workers={workers} slots={slots}: {stderr}"
                    );
                    assert!(
                        stderr.contains("runtime panic: frame-lifetime-panic"),
                        "{stderr}"
                    );
                    println!("panic workers={workers} slots={slots}: {stderr}");
                }
            }
            return;
        }
        let _watchdog = crate::test_sync::Watchdog::new("panic frame reclamation");
        let _guard = isolated_runtime();
        // SAFETY: This child owns a fresh isolated runtime with no active tasks.
        unsafe { crate::gc::reset_internal_for_test() };
        reset_global_scheduler_for_test();
        crate::frame_lifetime::capture_events(true);
        unsafe extern "C" fn poll(frame: *mut std::ffi::c_void) -> i32 {
            // Install on the worker that executes the actual final poll. The existing
            // report observer runs after terminalization and the execution-unit exit.
            REPORT_OBSERVER.with(|observer| {
                *observer.borrow_mut() = Some(Box::new(move || {
                    assert_eq!(
                        // SAFETY: No collection has occurred since terminal publication;
                        // the retirement root remains held until the first collection.
                        unsafe { frame_terminal_status(frame) },
                        WILLOW_FRAME_STATUS_PANICKED
                    );
                    // Force an awaiter into the fatal gate before collecting.
                    // It must publish GC-safe idleness while ordinary code stays stopped.
                    let parked = crate::test_sync::count("fatal_worker_gc_parked");
                    std::thread::spawn(crate::runtime::serving(|| {
                        let _mutator = crate::gc::MutatorRegistration::new();
                        // SAFETY: Null selects the id-only await check; no frame is accessed.
                        unsafe { willow_frame_await_check(std::ptr::null_mut(), 0) };
                        panic!("fatal await gate returned");
                    }));
                    crate::test_sync::until(
                        "fatal awaiter did not publish GC-safe idleness",
                        || crate::test_sync::count("fatal_worker_gc_parked") > parked,
                    );
                    for cycle in 1..=8 {
                        crate::gc::willow_gc_collect();
                        let s = crate::frame_lifetime::snapshot();
                        if s.task_frames_reclaimed == 1 {
                            assert_eq!(s.allocated_frame_bytes, s.reclaimed_frame_bytes, "{s:?}");
                            assert_eq!(s.task_frames_running, 0, "{s:?}");
                            assert_eq!(s.task_frames_rooted, 0, "{s:?}");
                            assert_eq!(s.task_frames_retired, 0, "{s:?}");
                            assert_eq!(s.task_frames_terminal, 0, "{s:?}");
                            assert_eq!(s.pending_drops, 0, "{s:?}");
                            assert_eq!(s.quarantined_frames, 0, "{s:?}");
                            eprintln!("{MARKER} cycles={cycle} {s:?}");
                            return;
                        }
                        assert!(
                            cycle < 8,
                            "panic reclaim bound: {s:?} events={:?}",
                            crate::frame_lifetime::events()
                        );
                    }
                }));
            });
            raise("frame-lifetime-panic", "", 0, 0);
            crate::gc::willow_gc_collect();
            let s = crate::frame_lifetime::snapshot();
            assert_eq!(s.task_frames_running, 1, "{s:?}");
            assert_eq!(s.task_frames_reclaimed, 0, "active panic poll: {s:?}");
            // SAFETY: This active poll still owns its frame after collection.
            assert_eq!(unsafe { frame_terminal_status(frame) }, 0);
            crate::task::RUNTIME_POLL_PANICKED
        }
        let slots = std::env::var(CHILD).unwrap().parse().unwrap();
        let frame = willow_async_frame_alloc(slots, 0);
        // SAFETY: The callback accepts this allocated frame and never unwinds.
        unsafe { willow_sched_spawn_cooperative(poll, frame) };
        willow_sched_run();
        panic!("fatal panic returned");
    }

    struct ContextTestGuard {
        previous: Option<Arc<PanicContext>>,
    }

    impl ContextTestGuard {
        fn install(owner: u64) -> Self {
            Self {
                previous: replace_current_context(Some(Arc::new(PanicContext::new(owner)))),
            }
        }
    }

    impl Drop for ContextTestGuard {
        fn drop(&mut self) {
            replace_current_context(self.previous.take());
        }
    }

    fn ws(value: &str) -> *mut u8 {
        // SAFETY: The native input remains readable for its full byte length through the copy.
        unsafe { willow_string_alloc(value.as_ptr(), value.len() as i64) }
    }

    fn raise(message: &str, file: &str, line: i64, column: i64) {
        // The second string allocation can collect under
        // WILLOW_GC_STRESS=alloc; model generated call-argument rooting rather
        // than leaving the first raw pointer unprotected in the fixture.
        let mut message = ws(message);
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut message) };
        let file = ws(file);
        // SAFETY: The optional source file is null or a current Willow string and the panic
        // path roots its string inputs before allocation.
        unsafe { willow_panic_raise(message, file, line, column) };
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(1) };
    }

    fn recover_one() -> *mut u8 {
        willow_panic_enter_defer();
        let info = willow_panic_recover();
        willow_panic_leave_defer();
        info
    }

    #[test]
    fn cold_location_preserves_inner_sites_nested_panics_and_gc_roots() {
        let _heap = isolated_runtime();
        // SAFETY: this isolated fixture has no active mutators or live heap state.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(73);
        let baseline = runtime_root_count();
        for stress in ["", "alloc", "minor", "relocate", "all"] {
            crate::gc::set_gc_stress_for_test(Some(stress));
            raise("outer", "outer.wi", 7, 3);
            raise("inner", "", 0, 0);
            for (file, line, column) in [("inner.wi", 11, 9), ("caller.wi", 90, 4)] {
                // SAFETY: the source bytes are immutable and live through the call.
                unsafe {
                    super::location::willow_panic_locate(
                        file.as_ptr(),
                        file.len() as i64,
                        line,
                        column,
                    )
                };
            }
            crate::gc::willow_gc_collect();
            let inner = recover_one();
            // SAFETY: recover retains this initialized PanicInfo until release below.
            unsafe {
                assert_eq!(panic_info_file(inner), "inner.wi");
                assert_eq!(panic_info_line(inner), 11);
                assert_eq!(panic_info_column(inner), 9);
                assert_eq!(panic_info_message(inner), "inner");
            }
            willow_panic_release_recovered(inner);
            let outer = recover_one();
            // SAFETY: recover retains this initialized PanicInfo until release below.
            unsafe {
                assert_eq!(panic_info_file(outer), "outer.wi");
                assert_eq!(panic_info_line(outer), 7);
            }
            willow_panic_release_recovered(outer);
            assert_eq!(runtime_root_count(), baseline);
        }
        crate::gc::set_gc_stress_for_test(None);
    }

    #[test]
    fn panic_info_roots_supplied_file_before_message_fallback() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        struct RestoreStress;
        impl Drop for RestoreStress {
            fn drop(&mut self) {
                crate::gc::set_gc_stress_for_test(None);
            }
        }
        let _restore = RestoreStress;
        crate::gc::set_gc_stress_for_test(Some("alloc"));
        let file = ws("fallback.wi");
        let depth = crate::gc::willow_root_depth();
        let info = alloc_panic_info(std::ptr::null(), file, 7, 9);
        assert_eq!(crate::gc::willow_root_depth(), depth);
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(info) }, "explicit panic");
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_file(info) }, "fallback.wi");
        // SAFETY: The runtime keeps this nonmoving payload at its registered address through
        // removal.
        unsafe { willow_gc_remove_runtime_root(info) };
    }

    #[test]
    fn depth_matches_nested_recovery_and_context_swaps() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _restore = ContextTestGuard::install(240);
        let first = current_context().unwrap();
        let second = Arc::new(PanicContext::new(241));
        let check = |expected| {
            assert_eq!(willow_panic_depth(), expected);
            assert_eq!(
                crate::generated_context::published_depth(),
                expected as usize
            );
            assert_eq!(willow_panic_active(), i32::from(expected != 0));
            assert_eq!(willow_unwind_reason(), i32::from(expected != 0));
            assert_eq!(current_snapshot().unwrap().active, expected as usize);
        };
        check(0);
        raise("outer", "", 0, 0);
        check(1);
        raise("inner", "", 0, 0);
        check(2);
        replace_current_context(Some(Arc::clone(&second)));
        check(0);
        raise("other", "", 0, 0);
        check(1);
        replace_current_context(Some(Arc::clone(&first)));
        check(2);
        willow_panic_release_recovered(recover_one());
        check(1);
        willow_panic_release_recovered(recover_one());
        check(0);
        replace_current_context(Some(second));
        check(1);
        willow_panic_release_recovered(recover_one());
        check(0);
        replace_current_context(None);
        assert_eq!(willow_panic_depth(), 0);
        assert_eq!(willow_panic_active(), 0);
    }

    #[test]
    fn generated_depth_tracks_active_context_lifetime_and_nested_recovery() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let generated = crate::generated_context::Context::new();
        generated.refresh();
        struct Restore(*const crate::generated_context::Context);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::generated_context::replace(self.0);
            }
        }
        let _generated_restore = Restore(crate::generated_context::replace(&generated));
        let _restore = ContextTestGuard::install(244);
        let first = current_context().unwrap();
        for depth in 1..=32 {
            raise("nested", "", 0, 0);
            assert_eq!(crate::generated_context::published_depth(), depth);
        }
        let second = Arc::new(PanicContext::new(245));
        replace_current_context(Some(second));
        assert_eq!(crate::generated_context::published_depth(), 0);
        raise("second", "", 0, 0);
        assert_eq!(crate::generated_context::published_depth(), 1);
        willow_panic_release_recovered(recover_one());
        // The second Arc is destroyed by replacement; no stale pointer survives.
        replace_current_context(Some(first));
        for depth in (0..32).rev() {
            willow_panic_release_recovered(recover_one());
            assert_eq!(crate::generated_context::published_depth(), depth);
        }
        replace_current_context(None);
        assert_eq!(crate::generated_context::published_depth(), 0);
    }

    #[test]
    fn shared_context_depth_tracks_another_threads_mutations() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _restore = ContextTestGuard::install(242);
        let context = current_context().unwrap();
        raise("shared", "", 0, 0);
        let worker_context = Arc::clone(&context);
        std::thread::spawn(crate::runtime::serving(move || {
            assert_eq!(willow_panic_depth(), 0, "fresh worker has no context");
            replace_current_context(Some(Arc::clone(&worker_context)));
            assert_eq!(willow_panic_depth(), 1);
            willow_panic_release_recovered(recover_one());
            assert_eq!(willow_panic_depth(), 0);
            replace_current_context(None);
        }))
        .join()
        .unwrap();
        assert_eq!(willow_panic_depth(), 0);
        assert_eq!(context.depth(), context.snapshot().active);
        assert_eq!(crate::generated_context::published_depth(), 0);
    }

    #[test]
    fn depth_abi_saturates_at_i32_max() {
        let _restore = ContextTestGuard::install(243);
        let context = current_context().unwrap();
        // Exercise saturation without allocating billions of panic records.
        context.active_depth.store(usize::MAX, Ordering::Release);
        assert_eq!(willow_panic_depth(), i32::MAX);
        assert_eq!(willow_panic_active(), 1);
        context.active_depth.store(0, Ordering::Release);
    }

    #[test]
    fn array_dynamic_lengths_preserve_recoverable_panics() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(30);
        for len in [-1, i64::MIN, i64::MAX] {
            // SAFETY: Flag 0 selects untraced word storage.
            let array = unsafe { crate::array::willow_array_new(std::hint::black_box(len), 0) };
            assert!(array.is_null());
            assert_eq!(willow_panic_depth(), 1);
            let info = recover_one();
            // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
            let message = unsafe { panic_info_message(info) };
            assert!(
                message.contains(if len < 0 {
                    "negative length"
                } else {
                    "capacity too large"
                }),
                "{message}"
            );
            willow_panic_release_recovered(info);
            assert_eq!(willow_panic_depth(), 0);
        }
        for len in [0, 1, 64, 1000] {
            // SAFETY: The constructor selects scalar word storage. This fixture uses the
            // resulting handle before any collection.
            unsafe {
                let array = crate::array::willow_array_new(std::hint::black_box(len), 0);
                assert_eq!(crate::array::willow_array_len(array), len);
            }
            assert_eq!(willow_panic_depth(), 0);
        }
    }

    #[test]
    fn panic_context_01_normal_path_is_inactive_and_recover_is_null() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(1);
        let before = willow_gc_allocated_bytes();
        assert_eq!(willow_panic_active(), 0);
        assert!(recover_one().is_null());
        assert_eq!(willow_gc_allocated_bytes(), before);
    }

    #[test]
    fn panic_context_02_raise_records_all_fields() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(2);
        raise("boom", "main.wi", 7, 9);
        assert_eq!(willow_panic_active(), 1);
        let info = recover_one();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(info) }, "boom");
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_file(info) }, "main.wi");
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_line(info) }, 7);
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_column(info) }, 9);
        willow_panic_release_recovered(info);
    }

    #[test]
    fn panic_context_03_recover_requires_panic_defer_depth() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(3);
        raise("boom", "", 0, 0);
        assert!(willow_panic_recover().is_null());
        assert_eq!(willow_panic_active(), 1);
        let info = recover_one();
        assert!(!info.is_null());
        willow_panic_release_recovered(info);
    }

    #[test]
    fn panic_context_04_one_record_can_only_be_recovered_once() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(4);
        raise("once", "", 0, 0);
        let info = recover_one();
        assert_eq!(willow_panic_active(), 0);
        assert!(recover_one().is_null());
        willow_panic_release_recovered(info);
    }

    #[test]
    fn panic_context_05_nested_recover_pops_only_the_top_record() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(5);
        raise("outer", "", 0, 0);
        raise("inner", "", 0, 0);
        let inner = recover_one();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(inner) }, "inner");
        assert_eq!(willow_panic_active(), 1);
        let outer = recover_one();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(outer) }, "outer");
        assert_eq!(willow_panic_active(), 0);
        willow_panic_release_recovered(inner);
        willow_panic_release_recovered(outer);
    }

    #[test]
    fn panic_context_06_defer_depth_is_checked_and_nested() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(6);
        willow_panic_enter_defer();
        willow_panic_enter_defer();
        assert_eq!(current_snapshot().unwrap().panic_defer_depth, 2);
        willow_panic_leave_defer();
        willow_panic_leave_defer();
        assert_eq!(current_snapshot().unwrap().panic_defer_depth, 0);
    }

    #[test]
    fn panic_context_07_active_info_survives_minor_and_major_gc() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(7);
        raise("rooted message", "rooted.wi", 11, 12);
        crate::gc::minor_collect_internal();
        willow_gc_collect();
        let info = recover_one();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(info) }, "rooted message");
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_file(info) }, "rooted.wi");
        willow_panic_release_recovered(info);
    }

    #[test]
    fn panic_context_08_recovered_transfer_root_survives_collection() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(8);
        raise("transferred", "", 0, 0);
        let mut info = recover_one();
        willow_gc_collect();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(info) }, "transferred");
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut info) };
        willow_panic_release_recovered(info);
        willow_gc_collect();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(info) }, "transferred");
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(1) };
    }

    #[test]
    fn panic_context_09_contexts_are_isolated_on_one_thread() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let first = Arc::new(PanicContext::new(91));
        let second = Arc::new(PanicContext::new(92));
        let previous = replace_current_context(Some(Arc::clone(&first)));
        raise("first", "", 0, 0);
        replace_current_context(Some(Arc::clone(&second)));
        assert_eq!(willow_panic_active(), 0);
        raise("second", "", 0, 0);
        let second_info = recover_one();
        replace_current_context(Some(Arc::clone(&first)));
        assert_eq!(willow_panic_active(), 1);
        let first_info = recover_one();
        willow_panic_release_recovered(first_info);
        replace_current_context(Some(second));
        willow_panic_release_recovered(second_info);
        replace_current_context(previous);
    }

    #[test]
    fn panic_context_10_owner_and_root_counts_are_observable() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(10);
        raise("a", "", 0, 0);
        raise("b", "", 0, 0);
        let snapshot = current_snapshot().unwrap();
        assert_eq!(snapshot.owner, 10);
        assert_eq!(snapshot.active, 2);
        let b = recover_one();
        assert_eq!(current_snapshot().unwrap().returned_roots, 1);
        willow_panic_release_recovered(b);
        let a = recover_one();
        willow_panic_release_recovered(a);
        assert_eq!(current_snapshot().unwrap().active, 0);
        assert_eq!(current_snapshot().unwrap().returned_roots, 0);
    }

    #[test]
    fn panic_context_11_null_inputs_receive_required_defaults() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(11);
        // SAFETY: The optional source file is null or a current Willow string and the panic
        // path roots its string inputs before allocation.
        unsafe { willow_panic_raise(std::ptr::null(), std::ptr::null(), -1, -1) };
        let info = recover_one();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(info) }, "explicit panic");
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_file(info) }, "");
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_line(info) }, 0);
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_column(info) }, 0);
        willow_panic_release_recovered(info);
    }

    static TASK_CONTEXT_OBSERVATION: crate::runtime::PerRuntime<AtomicUsize> =
        crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));

    unsafe extern "C" fn context_observer_poll(_frame: *mut std::ffi::c_void) -> i32 {
        let before = willow_panic_active() as usize;
        // SAFETY: The optional source file is null or a current Willow string and the panic
        // path roots its string inputs before allocation.
        unsafe { willow_panic_raise(std::ptr::null(), std::ptr::null(), 0, 0) };
        let after = willow_panic_active() as usize;
        TASK_CONTEXT_OBSERVATION.store(before | (after << 1), Ordering::Release);
        crate::task::RUNTIME_POLL_READY
    }

    #[test]
    fn panic_context_12_scheduler_installs_task_context_and_restores_sync_context() {
        let _heap = isolated_runtime();
        let _single = crate::scheduler::single_worker_for_test();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        crate::scheduler::reset_global_scheduler_for_test();
        let _sync = ContextTestGuard::install(120);
        TASK_CONTEXT_OBSERVATION.store(usize::MAX, Ordering::Release);
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        unsafe {
            crate::scheduler::willow_sched_spawn(context_observer_poll, std::ptr::null_mut())
        };
        crate::scheduler::willow_sched_run();
        assert_eq!(TASK_CONTEXT_OBSERVATION.load(Ordering::Acquire), 2);
        assert_eq!(willow_panic_active(), 0, "sync context must be restored");
        willow_gc_collect();
        assert_eq!(willow_gc_allocated_bytes(), 0, "task panic roots leaked");
    }

    static NESTED_CONTEXT_OBSERVATION: crate::runtime::PerRuntime<AtomicUsize> =
        crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));

    unsafe extern "C" fn nested_inner_poll(_frame: *mut std::ffi::c_void) -> i32 {
        if willow_panic_active() == 0 {
            NESTED_CONTEXT_OBSERVATION.fetch_or(1, Ordering::AcqRel);
        }
        crate::task::RUNTIME_POLL_READY
    }

    unsafe extern "C" fn nested_outer_poll(_frame: *mut std::ffi::c_void) -> i32 {
        // SAFETY: The optional source file is null or a current Willow string and the panic
        // path roots its string inputs before allocation.
        unsafe { willow_panic_raise(std::ptr::null(), std::ptr::null(), 0, 0) };
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        let inner = unsafe {
            crate::scheduler::willow_sched_spawn(nested_inner_poll, std::ptr::null_mut())
        };
        crate::scheduler::willow_sched_run_until(inner);
        if willow_panic_active() != 0 {
            NESTED_CONTEXT_OBSERVATION.fetch_or(2, Ordering::AcqRel);
        }
        crate::task::RUNTIME_POLL_READY
    }

    #[test]
    fn panic_context_13_nested_scheduler_drive_isolates_and_restores_outer_task() {
        let _heap = isolated_runtime();
        let _single = crate::scheduler::single_worker_for_test();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        crate::scheduler::reset_global_scheduler_for_test();
        let _sync = ContextTestGuard::install(130);
        NESTED_CONTEXT_OBSERVATION.store(0, Ordering::Release);
        // SAFETY: The callback accepts a null frame and uses no frame storage.
        let outer = unsafe {
            crate::scheduler::willow_sched_spawn(nested_outer_poll, std::ptr::null_mut())
        };
        crate::scheduler::willow_sched_run_until(outer);
        assert_eq!(NESTED_CONTEXT_OBSERVATION.load(Ordering::Acquire), 3);
        assert_eq!(willow_panic_active(), 0);
        willow_gc_collect();
        assert_eq!(willow_gc_allocated_bytes(), 0, "nested task roots leaked");
    }

    #[test]
    fn panic_context_14_missing_execution_context_is_process_fatal() {
        const CHILD: &str = "WILLOW_TEST_FATAL_PANIC_CONTEXT";
        if std::env::var_os(CHILD).is_some() {
            // This is an ABI/integration violation, not a recoverable language
            // fault. It must abort before allocating a PanicInfo.
            replace_current_context(None);
            // SAFETY: The optional source file is null or a current Willow string and the
            // panic path roots its string inputs before allocation.
            unsafe { willow_panic_raise(std::ptr::null(), std::ptr::null(), 0, 0) };
            unreachable!("fatal panic ABI returned");
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "panic_context::tests::panic_context_14_missing_execution_context_is_process_fatal",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run fatal panic-context subprocess");
        assert!(
            !output.status.success(),
            "fatal invariant unexpectedly returned"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(
                "runtime fatal: language panic ABI called without an installed execution context"
            ),
            "missing fatal diagnostic: {stderr}"
        );
    }

    #[test]
    fn panic_context_15_scheduler_reentry_during_unwind_is_process_fatal() {
        const CHILD: &str = "WILLOW_TEST_FATAL_PANIC_REENTRY";
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: The test controls its isolated runtime at this reset boundary; no other
            // mutator or subsequent access relies on the discarded heap.
            unsafe { willow_gc_init() };
            let _context = ContextTestGuard::install(15);
            raise("active", "", 0, 0);
            willow_panic_enter_defer();
            // The guard in sched_run_with_mutator must fire before a run loop
            // can claim or poll another task.
            crate::scheduler::willow_sched_run();
            unreachable!("scheduler re-entry returned");
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "panic_context::tests::panic_context_15_scheduler_reentry_during_unwind_is_process_fatal",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run scheduler-reentry subprocess");
        assert!(
            !output.status.success(),
            "fatal re-entry unexpectedly returned"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr
                .contains("runtime fatal: scheduler re-entry attempted from panic-unwinding defer"),
            "missing fatal diagnostic: {stderr}"
        );
    }

    // ── Stage 6 acceptance: counters, stress, and worker isolation ──────────
    //
    // These prove cleanup with numbers instead of program output. Every one of them measures
    // runtime roots, context
    // counters, or per-task ownership rather than only asserting that a panic
    // message came back.

    fn baseline_snapshot_is_clean(label: &str) {
        let snapshot = current_snapshot().expect("an execution context must be installed");
        assert_eq!(snapshot.active, 0, "{label}: active panic records leaked");
        assert_eq!(
            snapshot.returned_roots, 0,
            "{label}: recovered roots leaked"
        );
        assert_eq!(
            snapshot.panic_defer_depth, 0,
            "{label}: panic-defer depth leaked"
        );
    }

    /// Perspective: a completed raise/recover/release cycle returns every
    /// runtime root it took, so repeated recoveries cannot grow the root table.
    #[test]
    fn panic_context_16_full_cycle_returns_every_runtime_root() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(16);
        let baseline = runtime_root_count();
        for _ in 0..64 {
            raise("cycle", "cycle.wi", 1, 2);
            assert_eq!(
                runtime_root_count(),
                baseline + 1,
                "an active PanicInfo must be runtime-rooted"
            );
            let info = recover_one();
            willow_panic_release_recovered(info);
            assert_eq!(runtime_root_count(), baseline, "recover leaked a root");
        }
        baseline_snapshot_is_clean("full cycle");
    }

    /// Perspective: a context that dies with unrecovered panics (task reaped
    /// after an unhandled panic was reported) still releases its roots.
    #[test]
    fn panic_context_17_dropped_context_releases_unrecovered_roots() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let baseline = runtime_root_count();
        {
            let _context = ContextTestGuard::install(17);
            raise("outer", "", 0, 0);
            raise("inner", "", 0, 0);
            let recovered = recover_one();
            assert_eq!(runtime_root_count(), baseline + 2);
            // One active record plus one recovered-but-unreleased transfer root:
            // dropping the context must clear both.
            assert_eq!(current_snapshot().unwrap().returned_roots, 1);
            assert!(!recovered.is_null());
        }
        assert_eq!(
            runtime_root_count(),
            baseline,
            "dropped context leaked panic roots"
        );
        willow_gc_collect();
    }

    /// Perspective: a nested panic stack keeps every payload alive across minor
    /// and major collections, and unwinds in LIFO order afterwards.
    #[test]
    fn panic_context_18_nested_stack_survives_minor_and_major_collections() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(18);
        let baseline = runtime_root_count();
        for depth in 0..8 {
            raise(&format!("level-{depth}"), "nested.wi", depth + 1, 3);
            crate::gc::minor_collect_internal();
        }
        willow_gc_collect();
        assert_eq!(runtime_root_count(), baseline + 8);
        for depth in (0..8).rev() {
            let info = recover_one();
            assert_eq!(
                // SAFETY: The retained PanicInfo keeps its initialized fields live through this
                // read.
                unsafe { panic_info_message(info) },
                format!("level-{depth}")
            );
            // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
            assert_eq!(unsafe { panic_info_line(info) }, depth + 1);
            willow_gc_collect();
            willow_panic_release_recovered(info);
        }
        assert_eq!(runtime_root_count(), baseline);
        baseline_snapshot_is_clean("nested stack");
    }

    /// Perspective: release only accepts a pointer this context actually handed
    /// out, so a stray release cannot silently drop someone else's root.
    #[test]
    fn panic_context_19_release_rejects_untransferred_pointers() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let context = Arc::new(PanicContext::new(19));
        let previous = replace_current_context(Some(Arc::clone(&context)));
        assert!(!context.release_recovered(std::ptr::null_mut()));
        raise("live", "", 0, 0);
        let info = recover_one();
        assert!(context.release_recovered(info));
        assert!(
            !context.release_recovered(info),
            "the same transfer must not be released twice"
        );
        replace_current_context(previous);
    }

    /// Perspective: leaving panic-defer scope closes the recover window again,
    /// so ordinary code after cleanup cannot consume a later panic.
    #[test]
    fn panic_context_20_recover_window_closes_with_defer_scope() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(20);
        willow_panic_enter_defer();
        willow_panic_leave_defer();
        raise("outside", "", 0, 0);
        assert!(
            willow_panic_recover().is_null(),
            "recover outside panic-defer scope must yield nothing"
        );
        assert_eq!(willow_panic_depth(), 1);
        let info = recover_one();
        willow_panic_release_recovered(info);
        baseline_snapshot_is_clean("recover window");
    }

    static POOL_CLEAN_POLLS: crate::runtime::PerRuntime<AtomicUsize> =
        crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));
    static POOL_DIRTY_POLLS: crate::runtime::PerRuntime<AtomicUsize> =
        crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));

    unsafe extern "C" fn pool_recover_poll(_frame: *mut std::ffi::c_void) -> i32 {
        let entry_clean = willow_panic_active() == 0
            && current_snapshot().is_some_and(|snapshot| {
                snapshot.returned_roots == 0 && snapshot.panic_defer_depth == 0
            });
        let owner_ok = current_snapshot().is_some_and(|snapshot| {
            snapshot.owner == crate::scheduler::willow_sched_current_task()
        });
        // SAFETY: The optional source file is null or a current Willow string and the panic
        // path roots its string inputs before allocation.
        unsafe { willow_panic_raise(std::ptr::null(), std::ptr::null(), 0, 0) };
        crate::gc::minor_collect_internal();
        let info = recover_one();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        let recovered = !info.is_null() && unsafe { panic_info_message(info) } == "explicit panic";
        if !info.is_null() {
            willow_panic_release_recovered(info);
        }
        let exit_clean = current_snapshot().is_some_and(|snapshot| {
            snapshot.active == 0 && snapshot.returned_roots == 0 && snapshot.panic_defer_depth == 0
        });
        if entry_clean && owner_ok && recovered && exit_clean {
            POOL_CLEAN_POLLS.fetch_add(1, Ordering::AcqRel);
        } else {
            POOL_DIRTY_POLLS.fetch_add(1, Ordering::AcqRel);
        }
        crate::task::RUNTIME_POLL_READY
    }

    /// Perspective: many tasks recovering on a real worker pool each see only
    /// their own panic state, and the panic context belongs to the task rather
    /// than to the worker thread that polled it.
    #[test]
    fn panic_context_21_pool_tasks_recover_independently_without_bleed() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        crate::scheduler::reset_global_scheduler_for_test();
        let _sync = ContextTestGuard::install(210);
        POOL_CLEAN_POLLS.store(0, Ordering::Release);
        POOL_DIRTY_POLLS.store(0, Ordering::Release);
        let baseline = runtime_root_count();

        // The synchronous entry context holds a live panic across the whole
        // drive: no worker task may observe, consume, or disturb it.
        raise("sync-owned", "sync.wi", 5, 6);

        const TASKS: usize = 48;
        for _ in 0..TASKS {
            // SAFETY: The callback accepts a null frame and uses no frame storage.
            unsafe {
                crate::scheduler::willow_sched_spawn(pool_recover_poll, std::ptr::null_mut())
            };
        }
        crate::scheduler::willow_sched_run();

        assert_eq!(POOL_CLEAN_POLLS.load(Ordering::Acquire), TASKS);
        assert_eq!(POOL_DIRTY_POLLS.load(Ordering::Acquire), 0);
        assert_eq!(willow_panic_active(), 1, "sync context lost its panic");
        assert_eq!(
            runtime_root_count(),
            baseline + 1,
            "task panic roots outlived their tasks"
        );
        let info = recover_one();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(info) }, "sync-owned");
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_line(info) }, 5);
        willow_panic_release_recovered(info);
        assert_eq!(runtime_root_count(), baseline);
        baseline_snapshot_is_clean("pool drive");
    }

    static REUSE_OBSERVATIONS: crate::runtime::PerRuntime<AtomicUsize> =
        crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));

    unsafe extern "C" fn reuse_probe_poll(_frame: *mut std::ffi::c_void) -> i32 {
        if willow_panic_active() == 0
            && current_snapshot().is_some_and(|snapshot| {
                snapshot.returned_roots == 0 && snapshot.panic_defer_depth == 0
            })
        {
            REUSE_OBSERVATIONS.fetch_add(1, Ordering::AcqRel);
        }
        // SAFETY: The optional source file is null or a current Willow string and the panic
        // path roots its string inputs before allocation.
        unsafe { willow_panic_raise(std::ptr::null(), std::ptr::null(), 0, 0) };
        let info = recover_one();
        willow_panic_release_recovered(info);
        crate::task::RUNTIME_POLL_READY
    }

    /// Perspective: reusing one worker for a sequence of recovering tasks never
    /// carries panic state, transfer roots, or defer depth into the next task.
    #[test]
    fn panic_context_22_single_worker_reuse_starts_every_task_clean() {
        let _heap = isolated_runtime();
        let _single = crate::scheduler::single_worker_for_test();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        crate::scheduler::reset_global_scheduler_for_test();
        let _sync = ContextTestGuard::install(220);
        REUSE_OBSERVATIONS.store(0, Ordering::Release);
        let baseline = runtime_root_count();

        for _ in 0..16 {
            // SAFETY: The callback accepts a null frame and uses no frame storage.
            let id = unsafe {
                crate::scheduler::willow_sched_spawn(reuse_probe_poll, std::ptr::null_mut())
            };
            crate::scheduler::willow_sched_run_until(id);
        }

        assert_eq!(REUSE_OBSERVATIONS.load(Ordering::Acquire), 16);
        assert_eq!(willow_panic_active(), 0, "sync context must stay clean");
        assert_eq!(runtime_root_count(), baseline, "worker reuse leaked roots");
        baseline_snapshot_is_clean("worker reuse");
        willow_gc_collect();
        assert_eq!(willow_gc_allocated_bytes(), 0, "recovered payloads leaked");
    }

    static STRESS_FAILURES: crate::runtime::PerRuntime<AtomicUsize> =
        crate::runtime::PerRuntime::new(|| AtomicUsize::new(0));

    unsafe extern "C" fn gc_stress_recover_poll(_frame: *mut std::ffi::c_void) -> i32 {
        let mut message = ws("stressed");
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut message) };
        let file = ws("stress.wi");
        // SAFETY: The optional source file is null or a current Willow string and the panic
        // path roots its string inputs before allocation.
        unsafe { willow_panic_raise(message, file, 41, 42) };
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { willow_pop_roots(1) };
        crate::gc::minor_collect_internal();
        willow_gc_collect();
        let info = recover_one();
        willow_gc_collect();
        let intact = !info.is_null()
            // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
            && unsafe { panic_info_message(info) } == "stressed"
            // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
            && unsafe { panic_info_file(info) } == "stress.wi"
            // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
            && unsafe { panic_info_line(info) } == 41
            // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
            && unsafe { panic_info_column(info) } == 42;
        if !intact {
            STRESS_FAILURES.fetch_add(1, Ordering::AcqRel);
        }
        if !info.is_null() {
            willow_panic_release_recovered(info);
        }
        crate::task::RUNTIME_POLL_READY
    }

    /// Perspective: a task-owned payload keeps every field readable when full
    /// collections run between the raise and the recover.
    #[test]
    fn panic_context_23_task_payload_survives_collections_between_raise_and_recover() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        crate::scheduler::reset_global_scheduler_for_test();
        let _sync = ContextTestGuard::install(230);
        STRESS_FAILURES.store(0, Ordering::Release);
        let baseline = runtime_root_count();

        for _ in 0..24 {
            // SAFETY: The callback accepts a null frame and uses no frame storage.
            unsafe {
                crate::scheduler::willow_sched_spawn(gc_stress_recover_poll, std::ptr::null_mut())
            };
        }
        crate::scheduler::willow_sched_run();

        assert_eq!(STRESS_FAILURES.load(Ordering::Acquire), 0);
        assert_eq!(runtime_root_count(), baseline);
        baseline_snapshot_is_clean("gc stress drive");
    }

    /// Perspective: the guard that keeps compiler-driven cleanup from
    /// re-entering the scheduler follows the cleanup entry, not the panic
    /// record. It must stay set for the whole deferred body — including after
    /// `recover()` consumed the panic — and for cancellation cleanup, which
    /// runs `enter_defer` with no panic record at all.
    #[test]
    fn panic_context_24_unwind_cleanup_flag_tracks_the_cleanup_entry() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(24);
        assert!(!panic_unwind_cleanup_active());

        // Cancellation cleanup: an entry with no panic record still forbids a
        // nested scheduler drive.
        willow_panic_enter_defer();
        assert!(
            panic_unwind_cleanup_active(),
            "cancellation cleanup is compiler-driven cleanup"
        );
        assert!(!panic_cleanup_suspension_forbidden());
        raise("panic inside cancellation", "", 0, 0);
        willow_panic_enter_defer();
        assert!(panic_cleanup_suspension_forbidden());
        let nested = willow_panic_recover();
        assert!(!panic_cleanup_suspension_forbidden());
        assert!(current_context().unwrap().cancellation_cleanup_active());
        willow_panic_leave_defer();
        assert!(!panic_cleanup_suspension_forbidden());
        assert!(panic_unwind_cleanup_active());
        willow_panic_release_recovered(nested);
        willow_panic_leave_defer();
        assert!(!panic_unwind_cleanup_active());

        raise("unwinding", "", 0, 0);
        assert!(
            !panic_unwind_cleanup_active(),
            "an active panic outside cleanup code is not cleanup"
        );
        willow_panic_enter_defer();
        assert!(panic_unwind_cleanup_active());
        assert!(panic_cleanup_suspension_forbidden());
        let info = willow_panic_recover();
        assert!(
            panic_unwind_cleanup_active(),
            "the deferred body still runs after recover() consumed the panic"
        );
        assert!(!panic_cleanup_suspension_forbidden());
        willow_panic_leave_defer();
        assert!(
            !panic_unwind_cleanup_active(),
            "leaving the cleanup entry ends the guard"
        );
        willow_panic_release_recovered(info);
        baseline_snapshot_is_clean("unwind flag");
    }

    /// Perspective: contexts are addressed by owner, so a migrated task that is
    /// re-installed on another worker resumes with its own records and depth.
    #[test]
    fn panic_context_25_migrated_context_resumes_with_its_own_records() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let baseline = runtime_root_count();
        let migrating = Arc::new(PanicContext::new(25));
        let other = Arc::new(PanicContext::new(26));
        let previous = replace_current_context(Some(Arc::clone(&migrating)));
        raise("migrated", "migrate.wi", 3, 4);
        willow_panic_enter_defer();

        // Another worker installs an unrelated context in between.
        replace_current_context(Some(Arc::clone(&other)));
        assert_eq!(willow_panic_active(), 0);
        assert_eq!(current_snapshot().unwrap().panic_defer_depth, 0);
        raise("other", "", 0, 0);
        let other_info = recover_one();

        let handle = std::thread::spawn(crate::runtime::serving({
            let migrating = Arc::clone(&migrating);
            move || {
                // A different OS thread can adopt the same context; TLS only
                // caches it.
                replace_current_context(Some(migrating));
                let snapshot = current_snapshot().unwrap();
                let info = willow_panic_recover();
                // SAFETY: The retained PanicInfo keeps its initialized fields live through this
                // read.
                let message = unsafe { panic_info_message(info) }.to_string();
                willow_panic_leave_defer();
                willow_panic_release_recovered(info);
                replace_current_context(None);
                (snapshot, message)
            }
        }));
        let (snapshot, message) = handle.join().expect("migrated worker thread panicked");
        assert_eq!(snapshot.owner, 25);
        assert_eq!(snapshot.active, 1);
        assert_eq!(snapshot.panic_defer_depth, 1);
        assert_eq!(message, "migrated");

        replace_current_context(Some(Arc::clone(&other)));
        willow_panic_release_recovered(other_info);
        replace_current_context(previous);
        drop(other);
        drop(migrating);
        assert_eq!(runtime_root_count(), baseline, "migration leaked roots");
    }

    // ── Review follow-up: runtime faults carry a source location ────────────
    //
    // Array bounds, blocked channel operations and cancelled awaits are raised
    // from Rust, which has no Willow span. Debug builds publish the enclosing
    // statement first, so the recovered `PanicInfo` is not `:0:0`
    // (panic recovery review finding 6).

    /// Publish a fault site the way generated debug code does.
    fn set_fault_site(file: &str, line: i64, column: i64) {
        // SAFETY: The source strings cover their byte counts through the synchronous copy.
        unsafe { willow_fault_site_set(file.as_ptr(), file.len() as i64, line, column) };
    }

    /// Perspective: a published fault site becomes the location of the next
    /// runtime-raised fault, and the file lands on the GC heap as a Willow
    /// `String` the recovered `PanicInfo` can read.
    #[test]
    fn panic_context_26_runtime_fault_adopts_the_published_site() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(26);
        willow_fault_site_clear();

        set_fault_site("bounds.wi", 12, 5);
        raise_language_message("index out of bounds");
        let info = recover_one();
        assert!(!info.is_null());
        // SAFETY: The recovered or active PanicInfo is retained while its initialized fields are
        // read.
        unsafe {
            assert_eq!(panic_info_message(info), "index out of bounds");
            assert_eq!(panic_info_file(info), "bounds.wi");
            assert_eq!(panic_info_line(info), 12);
            assert_eq!(panic_info_column(info), 5);
        }
        willow_panic_release_recovered(info);
        willow_fault_site_clear();
        baseline_snapshot_is_clean("fault site adopted");
    }

    /// Perspective: with no site published — a release build, which never emits
    /// the marker — the fault still raises and still carries its message; only
    /// the location degrades to empty.
    #[test]
    fn panic_context_27_runtime_fault_without_a_site_still_raises() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(27);
        willow_fault_site_clear();

        raise_language_message("channel closed");
        let info = recover_one();
        // SAFETY: The recovered or active PanicInfo is retained while its initialized fields are
        // read.
        unsafe {
            assert_eq!(panic_info_message(info), "channel closed");
            assert_eq!(panic_info_file(info), "");
            assert_eq!(panic_info_line(info), 0);
            assert_eq!(panic_info_column(info), 0);
        }
        willow_panic_release_recovered(info);
        baseline_snapshot_is_clean("no fault site");
    }

    /// Perspective: the site is last-write-wins, so a fault reports the
    /// statement that raised it, never an earlier one that already returned.
    #[test]
    fn panic_context_28_latest_fault_site_wins() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(28);
        willow_fault_site_clear();

        set_fault_site("first.wi", 1, 1);
        set_fault_site("second.wi", 40, 9);
        raise_language_message("boom");
        let info = recover_one();
        // SAFETY: The recovered or active PanicInfo is retained while its initialized fields are
        // read.
        unsafe {
            assert_eq!(panic_info_file(info), "second.wi");
            assert_eq!(panic_info_line(info), 40);
            assert_eq!(panic_info_column(info), 9);
        }
        willow_panic_release_recovered(info);
        willow_fault_site_clear();
        baseline_snapshot_is_clean("latest site");
    }

    /// Perspective: `willow_fault_site_clear` really drops the site, so a
    /// context that leaves generated code cannot bequeath its location to an
    /// unrelated later fault.
    #[test]
    fn panic_context_29_cleared_fault_site_is_not_inherited() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(29);

        set_fault_site("stale.wi", 7, 3);
        willow_fault_site_clear();
        raise_language_message("later fault");
        let info = recover_one();
        // SAFETY: The recovered or active PanicInfo is retained while its initialized fields are
        // read.
        unsafe {
            assert_eq!(panic_info_file(info), "", "stale location inherited");
            assert_eq!(panic_info_line(info), 0);
        }
        willow_panic_release_recovered(info);
        baseline_snapshot_is_clean("cleared site");
    }

    /// Perspective: the site is thread-local. Workers run different statements
    /// at the same time, so one worker's location must never describe another
    /// worker's fault.
    #[test]
    fn panic_context_30_fault_site_is_per_thread() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(30);
        willow_fault_site_clear();
        set_fault_site("main-thread.wi", 11, 2);

        let worker = std::thread::spawn(crate::runtime::serving(|| {
            let context = Arc::new(PanicContext::new(31));
            replace_current_context(Some(context));
            // This thread never published a site of its own.
            raise_language_message("worker fault");
            let info = recover_one();
            // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
            let file = unsafe { panic_info_file(info) }.to_string();
            // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
            let line = unsafe { panic_info_line(info) };
            willow_panic_release_recovered(info);
            replace_current_context(None);
            (file, line)
        }));
        let (file, line) = worker.join().expect("fault-site worker panicked");
        assert_eq!(file, "", "fault site bled across threads");
        assert_eq!(line, 0);

        // The publishing thread still has its own site.
        raise_language_message("main fault");
        let info = recover_one();
        // SAFETY: The recovered or active PanicInfo is retained while its initialized fields are
        // read.
        unsafe {
            assert_eq!(panic_info_file(info), "main-thread.wi");
            assert_eq!(panic_info_line(info), 11);
        }
        willow_panic_release_recovered(info);
        willow_fault_site_clear();
        baseline_snapshot_is_clean("per-thread site");
    }

    /// Perspective: malformed marker arguments cannot corrupt the site. A null
    /// or empty file, and negative line/column, degrade to "no location"
    /// instead of reading unmapped memory or storing nonsense.
    #[test]
    fn panic_context_31_fault_site_rejects_malformed_arguments() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(32);

        // SAFETY: The absent name is accepted and any nonempty byte range remains readable
        // through the copy.
        unsafe { willow_fault_site_set(std::ptr::null(), 12, 3, 4) };
        assert_eq!(current_fault_site(), (String::new(), 3, 4));

        set_fault_site("", 5, 6);
        assert_eq!(current_fault_site(), (String::new(), 5, 6));

        set_fault_site("neg.wi", -9, -1);
        assert_eq!(current_fault_site(), ("neg.wi".to_string(), 0, 0));

        // An empty file with a line still raises without allocating a file
        // String, and the panic remains recoverable.
        // SAFETY: The absent name is accepted and any nonempty byte range remains readable
        // through the copy.
        unsafe { willow_fault_site_set(std::ptr::null(), 0, 8, 2) };
        raise_language_message("degraded");
        let info = recover_one();
        // SAFETY: The recovered or active PanicInfo is retained while its initialized fields are
        // read.
        unsafe {
            assert_eq!(panic_info_message(info), "degraded");
            assert_eq!(panic_info_file(info), "");
            assert_eq!(panic_info_line(info), 8);
            assert_eq!(panic_info_column(info), 2);
        }
        willow_panic_release_recovered(info);
        willow_fault_site_clear();
        baseline_snapshot_is_clean("malformed site");
    }

    /// Perspective: repeated runtime faults with a site return every root they
    /// take, including the file `String` the site allocates on the GC heap.
    #[test]
    fn panic_context_32_repeated_runtime_faults_do_not_leak_roots() {
        let _heap = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let _context = ContextTestGuard::install(33);
        let baseline = runtime_root_count();
        set_fault_site("loop.wi", 3, 1);

        for _ in 0..64 {
            raise_language_message("repeat");
            let info = recover_one();
            // SAFETY: The recovered or active PanicInfo is retained while its initialized fields
            // are read.
            unsafe {
                assert_eq!(panic_info_file(info), "loop.wi");
            }
            willow_panic_release_recovered(info);
        }
        willow_fault_site_clear();
        assert_eq!(
            runtime_root_count(),
            baseline,
            "runtime fault sites leaked roots"
        );
        baseline_snapshot_is_clean("repeated runtime faults");
        willow_gc_collect();
        assert_eq!(willow_gc_allocated_bytes(), 0, "fault-site strings leaked");
    }
}
