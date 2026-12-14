//! Stable generated-code state. Native task contexts move between workers by
//! ownership transfer; their addresses never change. No TLS address is cached
//! in generated code. Runtime-to-generated calls establish the pinned register.
use std::cell::{Cell, RefCell, RefMut};
use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

/// Generated-code-visible root window. The slot storage it publishes belongs
/// to the execution context, never to a worker TLS address. Only the running
/// owner mutates it. Collectors consume parked snapshots, or read it through
/// `visit_quiescent_roots` while the owner is in a safe region.
#[repr(C)]
pub(crate) struct RootWindow {
    base: Cell<*mut *mut *mut u8>,
    top: Cell<usize>,
    limit: Cell<usize>,
}

impl RootWindow {
    const fn new() -> Self {
        Self {
            base: Cell::new(std::ptr::null_mut()),
            top: Cell::new(0),
            limit: Cell::new(0),
        }
    }
}

/// The running context's root window and its runtime-owned slot storage.
pub(crate) struct ShadowRoots<'a> {
    window: &'a RootWindow,
    storage: &'a RefCell<Vec<*mut *mut u8>>,
}

impl std::ops::Deref for ShadowRoots<'_> {
    type Target = RootWindow;
    fn deref(&self) -> &RootWindow {
        self.window
    }
}

impl<'a> ShadowRoots<'a> {
    #[cfg(test)]
    pub(crate) fn set_depth_for_test(&self, depth: usize) {
        self.top.set(depth);
    }

    pub(crate) fn borrow(&self) -> RootBorrow<'a> {
        self.borrow_mut()
    }
    pub(crate) fn borrow_mut(&self) -> RootBorrow<'a> {
        let mut storage = self.storage.borrow_mut();
        // Generated pushes initialize each slot before publishing top.
        assert!(self.top.get() <= storage.capacity());
        // SAFETY: Generated pushes initialize all slots below top, within the reserved Vec
        // capacity.
        unsafe {
            storage.set_len(self.top.get());
        }
        RootBorrow {
            roots: self.window,
            storage,
        }
    }
}

pub(crate) struct RootBorrow<'a> {
    roots: &'a RootWindow,
    storage: RefMut<'a, Vec<*mut *mut u8>>,
}
impl std::ops::Deref for RootBorrow<'_> {
    type Target = Vec<*mut *mut u8>;
    fn deref(&self) -> &Self::Target {
        &self.storage
    }
}
impl std::ops::DerefMut for RootBorrow<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.storage
    }
}
impl Drop for RootBorrow<'_> {
    fn drop(&mut self) {
        self.roots.base.set(self.storage.as_mut_ptr());
        self.roots.top.set(self.storage.len());
        self.roots
            .limit
            .set(if crate::gc::generated_roots_admitted() {
                self.storage.capacity()
            } else {
                0
            });
    }
}

pub(crate) fn with_roots<R>(f: impl FnOnce(&ShadowRoots<'_>) -> R) -> R {
    // SAFETY: This activation keeps the installed context and its parent chain live.
    f(&unsafe { &*active() }.shadow_roots())
}
pub(crate) fn depth() -> usize {
    // SAFETY: This activation keeps the installed context and its parent chain live.
    let context = unsafe { &*active() };
    context.parent_depth.get() + context.roots.top.get()
}
pub(crate) fn parent_depth() -> usize {
    // SAFETY: This activation keeps the installed context and its parent chain live.
    unsafe { &*active() }.parent_depth.get()
}
pub(crate) fn has_active_bridge() -> bool {
    // SAFETY: This activation keeps the installed context and its parent chain live.
    let context = unsafe { &*active() };
    context.bridge_depth.get() != 0 || context.parent_bridge_active.get()
}

pub(crate) fn visit_roots(mut visit: impl FnMut(&[*mut *mut u8])) {
    let mut context = active();
    while !context.is_null() {
        // SAFETY: This activation keeps the installed context and its parent chain live.
        let current = unsafe { &*context };
        visit(&current.shadow_roots().borrow());
        context = current.parent.get();
    }
}

/// Visit the root slots of `context` and its parents from another thread,
/// without the owner's cooperation. Reads only: the owner's `RefCell` and
/// published length stay untouched.
///
/// # Safety
/// `context` must be the active context of a thread that stays inside a GC safe
/// region for the whole visit, and the region's entry must happen before this
/// call. A context outlives its owner's safe region.
pub(crate) unsafe fn visit_quiescent_roots(
    mut context: *const Context,
    mut visit: impl FnMut(&[*mut *mut u8]),
) {
    while !context.is_null() {
        // SAFETY: This activation keeps the installed context and its parent chain live.
        let current = unsafe { &*context };
        let top = current.roots.top.get();
        if top != 0 {
            // Every length change republishes `base`, and generated pushes stay
            // below the capacity that `base` covers.
            // SAFETY: The root stack owns its backing allocation. Top counts initialized slots and
            // the push protocol reserves capacity first.
            visit(unsafe { std::slice::from_raw_parts(current.roots.base.get(), top) });
        }
        context = current.parent.get();
    }
}

#[repr(C)]
pub(crate) struct Helper {
    bytes: *const u8,
    len: usize,
}

static NO_PANIC: AtomicUsize = AtomicUsize::new(0);
// The default matches (1); sticky cancellation uses the same immutable source
// with cache 0, so even epoch wraparound cannot bypass the runtime query.
static FIXED_CANCEL_EPOCH: crate::task_state::CancelEpoch = crate::task_state::CancelEpoch::new();

#[repr(C)]
pub(crate) struct Context {
    helper: AtomicPtr<Helper>,
    tlab: AtomicPtr<crate::gc::GcTlabState>,
    panic_depth: AtomicPtr<AtomicUsize>,
    sync_counter: Cell<*mut i32>,
    gc_stop: Cell<*const u8>,
    barrier_buffer: Cell<usize>,
    card_owner: Cell<usize>,
    card_index: Cell<usize>,
    card_epoch: Cell<u64>,
    roots: RootWindow,
    mark_phase: Cell<*const std::sync::atomic::AtomicU8>,
    card_epoch_cell: Cell<*const std::sync::atomic::AtomicU64>,
    /// The native stack's existing cancel cache, shared with generated returns.
    /// Its source lives in the owning runtime (or immutable static storage).
    pub(crate) cancel_epoch_source: Cell<*const crate::task_state::CancelEpoch>,
    pub(crate) cancel_epoch: Cell<u64>,
    sync_result: Cell<i32>,
    alloc_scratch: [Cell<u64>; 5],
    root_storage: RefCell<Vec<*mut *mut u8>>,
    parent: Cell<*const Context>,
    parent_depth: Cell<usize>,
    parent_bridge_active: Cell<bool>,
    bridge_depth: Cell<usize>,
}

impl Context {
    pub(crate) const fn new() -> Self {
        Self {
            helper: AtomicPtr::new(std::ptr::null_mut()),
            tlab: AtomicPtr::new(std::ptr::null_mut()),
            panic_depth: AtomicPtr::new((&raw const NO_PANIC).cast_mut()),
            sync_counter: Cell::new(std::ptr::null_mut()),
            gc_stop: Cell::new(std::ptr::null()),
            barrier_buffer: Cell::new(0),
            card_owner: Cell::new(0),
            card_index: Cell::new(0),
            card_epoch: Cell::new(0),
            roots: RootWindow::new(),
            mark_phase: Cell::new(crate::gc::default_mark_phase()),
            card_epoch_cell: Cell::new(crate::gc::default_card_epoch()),
            cancel_epoch_source: Cell::new(&raw const FIXED_CANCEL_EPOCH),
            cancel_epoch: Cell::new(1),
            sync_result: Cell::new(0),
            alloc_scratch: [const { Cell::new(0) }; 5],
            root_storage: RefCell::new(Vec::new()),
            parent: Cell::new(std::ptr::null()),
            parent_depth: Cell::new(0),
            parent_bridge_active: Cell::new(false),
            bridge_depth: Cell::new(0),
        }
    }

    /// A context whose generated barriers read `owner`'s phase and epoch.
    /// Gates are fixed per owning runtime, so entry refresh never rereads them.
    pub(crate) fn for_runtime(owner: &crate::runtime::Runtime) -> Self {
        let context = Self::new();
        context.publish_gates(owner);
        context
    }

    /// Point generated stop polls and barriers at the owning runtime's stop
    /// flag, phase and epoch. These cells live as long as the runtime, so they
    /// are published once per owner instead of at every entry refresh.
    pub(crate) fn publish_gates(&self, runtime: &crate::runtime::Runtime) {
        self.gc_stop.set(crate::gc::stop_flag_in(&runtime.gc));
        self.mark_phase.set(runtime.mark_phase());
        self.card_epoch_cell.set(runtime.card_epoch());
    }

    /// Keep the return gate cold once cancellation is sticky. Suppression is
    /// still decided by the runtime; no second cancellation flag is cached.
    pub(crate) fn force_cancel_check(&self) {
        self.cancel_epoch_source.set(&raw const FIXED_CANCEL_EPOCH);
        self.cancel_epoch.set(0);
    }

    fn shadow_roots(&self) -> ShadowRoots<'_> {
        ShadowRoots {
            window: &self.roots,
            storage: &self.root_storage,
        }
    }

    fn refresh_panic_depth(&self) {
        self.panic_depth.store(
            crate::panic_context::current_depth_ptr().unwrap_or((&raw const NO_PANIC).cast_mut()),
            Ordering::Relaxed,
        );
    }

    pub(crate) fn refresh(&self) {
        self.barrier_buffer.set(0);
        self.refresh_panic_depth();
        // Refresh at native entry/resume, after the task context is installed.
        // The pointees are task-owned (or null) and process-owned respectively.
        self.sync_counter
            .set(crate::preempt::willow_sync_poll_counter());
        // Stop flag and barrier gates are fixed by the owning runtime: task
        // contexts get them at creation or stack reuse, the thread context at
        // runtime selection. A thread context that never selected (it serves
        // the process default) publishes them on its first entry; the const
        // initializer cannot name the lazily built collector's flag.
        if self.gc_stop.get().is_null() {
            self.publish_gates(crate::runtime::current());
        }
        if !crate::gc::generated_roots_admitted() {
            self.roots.limit.set(0);
        }
        self.tlab
            .store(crate::gc::willow_gc_current_tlab(), Ordering::Relaxed);
    }

    pub(crate) fn clear_helper(&self) {
        self.helper.store(std::ptr::null_mut(), Ordering::Relaxed);
    }

    pub(crate) fn helper(&self) -> Option<&'static [u8]> {
        let descriptor = self.helper.load(Ordering::Relaxed);
        if descriptor.is_null() {
            return None;
        }
        // SAFETY: generated code publishes only aligned, process-lifetime
        // immutable descriptors, in a single pointer-sized store.
        unsafe {
            Some(std::slice::from_raw_parts(
                (*descriptor).bytes,
                (*descriptor).len,
            ))
        }
    }
}

pub(crate) fn set_barrier_buffer(address: usize) {
    // Context refresh on resume prevents caching a previous worker's buffer.
    // SAFETY: This activation keeps the installed context and its parent chain live.
    unsafe { &*active() }.barrier_buffer.set(address);
}

/// Install a proven remembered card in the running context. Unlike a worker
/// buffer pointer this value proof can migrate: the global epoch invalidates
/// it before remembered membership can disappear or the owner be reused.
pub(crate) fn set_remembered_card(owner: usize, card: usize, epoch: u64) {
    // SAFETY: This activation keeps the installed context and its parent chain live.
    let context = unsafe { &*active() };
    context.card_owner.set(owner);
    context.card_index.set(card);
    context.card_epoch.set(epoch);
}

pub(crate) fn revoke_barrier_buffers() {
    // Registration retirement can occur in a nested native callback. Revoke
    // ancestors before releasing the Arc that keeps their pointers alive.
    let mut context = active();
    while !context.is_null() {
        // SAFETY: This activation keeps the installed context and its parent chain live.
        let state = unsafe { &*context };
        state.barrier_buffer.set(0);
        context = state.parent.get();
    }
}

const _: () = {
    assert!(
        std::mem::offset_of!(Context, alloc_scratch)
            == willow_abi::generated_context::ALLOC_SCRATCH_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, sync_result)
            == willow_abi::generated_context::SYNC_RESULT_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, mark_phase)
            == willow_abi::generated_context::MARK_PHASE_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, card_owner)
            == willow_abi::generated_context::CARD_OWNER_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, card_index)
            == willow_abi::generated_context::CARD_INDEX_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, card_epoch)
            == willow_abi::generated_context::CARD_EPOCH_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, barrier_buffer)
            == willow_abi::generated_context::BARRIER_BUFFER_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, sync_counter)
            == willow_abi::generated_context::SYNC_COUNTER_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, gc_stop)
            == willow_abi::generated_context::GC_STOP_OFFSET as usize
    );
    assert!(std::mem::size_of::<Helper>() == willow_abi::generated_context::HELPER_DESCRIPTOR_SIZE);
    assert!(
        std::mem::offset_of!(Helper, len) == willow_abi::generated_context::HELPER_LENGTH_OFFSET
    );
    assert!(
        std::mem::offset_of!(Context, helper)
            == willow_abi::generated_context::HELPER_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, tlab) == willow_abi::generated_context::TLAB_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, panic_depth)
            == willow_abi::generated_context::PANIC_DEPTH_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, roots)
            == willow_abi::generated_context::ROOT_BASE_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, roots) + std::mem::offset_of!(RootWindow, top)
            == willow_abi::generated_context::ROOT_TOP_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, roots) + std::mem::offset_of!(RootWindow, limit)
            == willow_abi::generated_context::ROOT_LIMIT_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, card_epoch_cell)
            == willow_abi::generated_context::CARD_EPOCH_CELL_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, cancel_epoch_source)
            == willow_abi::generated_context::CANCEL_EPOCH_SOURCE_OFFSET as usize
    );
    assert!(
        std::mem::offset_of!(Context, cancel_epoch)
            == willow_abi::generated_context::CANCEL_EPOCH_OFFSET as usize
    );
    assert!(std::mem::size_of::<crate::task_state::CancelEpoch>() == 8);
    assert!(std::mem::align_of::<crate::task_state::CancelEpoch>() == 8);
    assert!(std::mem::offset_of!(Context, root_storage) == willow_abi::generated_context::SIZE);
};

thread_local! {
    static ACTIVE: Cell<*const Context> = const { Cell::new(std::ptr::null()) };
    static THREAD: Context = const { Context::new() };
}

/// Publish the newly selected runtime's barrier gates in this thread's
/// contexts. Entry refresh does not reread gates, so the thread context (and
/// any context already active) must carry the serving runtime's cells from
/// selection on; task stacks get theirs from [`Context::for_runtime`].
pub(crate) fn publish_selected_gates() {
    let runtime = crate::runtime::current();
    THREAD.with(|context| context.publish_gates(runtime));
    let active = ACTIVE.get();
    if !active.is_null() {
        // SAFETY: This activation keeps the installed context and its parent chain live.
        unsafe { &*active }.publish_gates(runtime);
    }
}

// Only the running owner reads this pointer. CURRENT_CONTEXT retains its Arc
// until replacement; refresh before dropping that Arc or entering/resuming code.
// Inactive contexts can contain stale pointers, but are refreshed before use.
pub(crate) fn refresh_panic_depth() {
    let active = ACTIVE.get();
    if active.is_null() {
        THREAD.with(Context::refresh_panic_depth);
    } else {
        // SAFETY: This activation keeps the installed context and its parent chain live.
        unsafe { &*active }.refresh_panic_depth();
    }
}

pub(crate) fn replace(context: *const Context) -> *const Context {
    let previous = active();
    if !context.is_null() && context != previous {
        // SAFETY: This activation keeps the installed context and its parent chain live.
        let target = unsafe { &*context };
        // Returning to an ancestor must not introduce a cycle.
        // SAFETY: This activation keeps the installed context and its parent chain live.
        if unsafe { &*previous }.parent.get() != context {
            target.parent.set(previous);
            target.parent_depth.set(depth());
            target.parent_bridge_active.set(has_active_bridge());
        }
    }
    ACTIVE.replace(context)
}

pub(crate) fn active() -> *const Context {
    let context = ACTIVE.get();
    if !context.is_null() {
        return context;
    }
    THREAD.with(|context| context as *const Context)
}

/// Read exactly the pointers that generated gate loads consume.
#[cfg(test)]
pub(crate) fn published_sync_gates() -> (*mut i32, *const u8) {
    // SAFETY: This activation keeps the installed context and its parent chain live.
    let context = unsafe { &*active() };
    (context.sync_counter.get(), context.gc_stop.get())
}

/// Read the exact gate words used by generated return checks.
#[cfg(test)]
pub(crate) fn published_cancel_check_required() -> bool {
    // SAFETY: The current activation owns its context and the epoch source is
    // either immutable static storage or its owning runtime's live task table.
    unsafe {
        let bytes = active().cast::<u8>();
        let source = *bytes
            .add(willow_abi::generated_context::CANCEL_EPOCH_SOURCE_OFFSET as usize)
            .cast::<*const crate::task_state::CancelEpoch>();
        let observed = *bytes
            .add(willow_abi::generated_context::CANCEL_EPOCH_OFFSET as usize)
            .cast::<u64>();
        (*source).load() != observed
    }
}

/// Test the exact published pointer, without borrowing panic TLS.
#[cfg(test)]
pub(crate) fn published_depth() -> usize {
    let read = |context: &Context| {
        let pointer = context.panic_depth.load(Ordering::Relaxed);
        // SAFETY: The installed panic context owns the depth atomic for the duration of this read.
        unsafe { &*pointer }.load(Ordering::Acquire)
    };
    let active = ACTIVE.get();
    if active.is_null() {
        THREAD.with(read)
    } else {
        // SAFETY: This activation keeps the installed context and its parent chain live.
        read(unsafe { &*active })
    }
}

/// Enter a pointer/void or pointer/i32 C-ABI callback.
///
/// # Safety
/// `entry` and `frame` must satisfy the callback's contract; it must not unwind.
#[inline]
pub(crate) unsafe extern "C" fn invoke(entry: *const (), frame: *mut c_void) -> i32 {
    // SAFETY: The entry has the indicated generated calling convention. The bridge supplies its
    // frame or word arguments and the live context register.
    unsafe { invoke_word(entry, frame as usize) as i32 }
}

/// Enter a generated scalar mapper without truncating either ABI word.
///
/// # Safety
/// The callback must satisfy its own contract and must not unwind.
#[inline]
#[cfg(test)]
pub(crate) unsafe fn invoke_i64(entry: unsafe extern "C" fn(i64) -> i64, value: i64) -> i64 {
    // SAFETY: The entry has the indicated generated calling convention. The bridge supplies its
    // frame or word arguments and the live context register.
    unsafe { invoke_word(entry as *const (), value as usize) as i64 }
}

/// Shared one-word C-ABI bridge for the supported 64-bit targets. Unused
/// argument/return registers are harmless for the void entry variants.
/// The compiler saves/restores the native caller's pinned register around asm.
/// Keep this out of line: native callers may freely repurpose that register.
///
/// # Safety
/// `entry` must accept the supplied ABI word (or no arguments), return at most
/// one ABI word, and never unwind. Float/aggregate callbacks are not supported.
#[inline(never)]
unsafe extern "C" fn invoke_word(entry: *const (), argument: usize) -> usize {
    let bridge = ScalarBridge::enter();
    // SAFETY: The entry has the indicated generated calling convention. The bridge supplies its
    // frame or word arguments and the live context register.
    unsafe { call_word(entry, argument, bridge.context) }
}

/// One native poll may call many scalar mappers. Keep bridge ownership for
/// that poll instead of registering/leaving generated execution per element.
/// This must not outlive its running execution context or cross a poll return.
pub(crate) struct ScalarBridge {
    context: *const Context,
    helper: *mut Helper,
}

impl ScalarBridge {
    pub(crate) fn enter() -> Self {
        let context = active();
        // SAFETY: This activation keeps the installed context and its parent chain live.
        let state = unsafe { &*context };
        state.refresh();
        state.bridge_depth.set(state.bridge_depth.get() + 1);
        Self {
            context,
            helper: state.helper.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    /// The mapper must obey the scalar generated C ABI and never unwind.
    #[inline]
    pub(crate) unsafe fn call(&self, entry: unsafe extern "C" fn(i64) -> i64, value: i64) -> i64 {
        // SAFETY: The entry has the indicated generated calling convention. The bridge supplies
        // its frame or word arguments and the live context register.
        unsafe { call_word(entry as *const (), value as usize, self.context) as i64 }
    }

    /// Call a Willow function value's code word with one scalar argument and
    /// the value itself as the trailing environment argument. The code must
    /// obey the scalar generated C ABI and never unwind.
    #[inline]
    pub(crate) unsafe fn call_function_value(
        &self,
        code: *const (),
        value: i64,
        environment: *mut u8,
    ) -> i64 {
        // SAFETY: The entry has the indicated generated calling convention. The bridge supplies
        // its frame or word arguments and the live context register.
        unsafe { call_word2(code, value as usize, environment as usize, self.context) as i64 }
    }

    #[inline]
    pub(crate) fn panicked(&self) -> bool {
        // SAFETY: The installed panic context owns the depth atomic for the duration of this read.
        let depth = unsafe { &*self.context }
            .panic_depth
            .load(Ordering::Relaxed);
        // SAFETY: The installed panic context owns the depth atomic for the duration of this read.
        unsafe { &*depth }.load(Ordering::Relaxed) != 0
    }
}

impl Drop for ScalarBridge {
    #[inline]
    fn drop(&mut self) {
        // A nested generated callee must not leak its name into the caller.
        // SAFETY: This activation keeps the installed context and its parent chain live.
        let state = unsafe { &*self.context };
        state.helper.store(self.helper, Ordering::Relaxed);
        state.bridge_depth.set(state.bridge_depth.get() - 1);
        crate::gc::leave_generated_roots();
    }
}

#[inline]
unsafe fn call_word(entry: *const (), argument: usize, context: *const Context) -> usize {
    let result: usize;
    #[cfg(all(target_arch = "x86_64", not(target_os = "windows")))]
    // SAFETY: The entry takes its arguments in the SysV and generated-context registers below;
    // clobber_abi covers volatile registers.
    unsafe {
        std::arch::asm!("call rax",
            inlateout("rax") entry => result,
            in("rdi") argument, in("r15") context,
            clobber_abi("C"));
    }
    #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
    // SAFETY: The Win64 entry uses the declared registers and 32-byte shadow space. clobber_abi
    // covers the call's volatile registers.
    unsafe {
        std::arch::asm!("sub rsp, 32", "call rax", "add rsp, 32",
            inlateout("rax") entry => result,
            in("rcx") argument, in("r15") context,
            clobber_abi("C"));
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: The entry matches the AArch64 argument and context registers below; clobber_abi
    // covers volatile registers.
    unsafe {
        std::arch::asm!("blr x9",
            in("x9") entry, inlateout("x0") argument => result,
            in("x21") context, clobber_abi("C"));
    }
    result
}

/// [`call_word`] with a second ABI word in the second integer argument
/// register.
#[inline]
unsafe fn call_word2(
    entry: *const (),
    first: usize,
    second: usize,
    context: *const Context,
) -> usize {
    let result: usize;
    #[cfg(all(target_arch = "x86_64", not(target_os = "windows")))]
    // SAFETY: The entry takes its arguments in the SysV and generated-context registers below;
    // clobber_abi covers volatile registers.
    unsafe {
        std::arch::asm!("call rax",
            inlateout("rax") entry => result,
            in("rdi") first, in("rsi") second, in("r15") context,
            clobber_abi("C"));
    }
    #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
    // SAFETY: The Win64 entry uses the declared registers and 32-byte shadow space. clobber_abi
    // covers the call's volatile registers.
    unsafe {
        std::arch::asm!("sub rsp, 32", "call rax", "add rsp, 32",
            inlateout("rax") entry => result,
            in("rcx") first, in("rdx") second, in("r15") context,
            clobber_abi("C"));
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: The entry matches the AArch64 argument and context registers below; clobber_abi
    // covers volatile registers.
    unsafe {
        std::arch::asm!("blr x9",
            in("x9") entry, inlateout("x0") first => result, in("x1") second,
            in("x21") context, clobber_abi("C"));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_card_proofs_are_context_owned_across_nesting_and_transfer() {
        let _guard = crate::gc::isolated_runtime();
        let values = |context: &Context| {
            (
                context.card_owner.get(),
                context.card_index.get(),
                context.card_epoch.get(),
            )
        };
        let outer = active();
        // SAFETY: This activation keeps the installed context and its parent chain live.
        let saved = values(unsafe { &*outer });
        set_remembered_card(123, 4, 5);
        let nested = Context::new();
        let old = replace(&nested);
        assert_eq!(values(&nested), (0, 0, 0));
        set_remembered_card(456, 7, 8);
        // SAFETY: This activation keeps the installed context and its parent chain live.
        assert_eq!(values(unsafe { &*outer }), (123, 4, 5));
        replace(old);
        // SAFETY: This activation keeps the installed context and its parent chain live.
        assert_eq!(values(unsafe { &*active() }), (123, 4, 5));
        set_remembered_card(saved.0, saved.1, saved.2);
        let address = Box::into_raw(Box::new(nested)) as usize;
        std::thread::spawn(crate::runtime::serving(move || {
            // SAFETY: The test transfers this uniquely owned Context through Box::into_raw and
            // reconstructs it once.
            let context = unsafe { Box::from_raw(address as *mut Context) };
            context.refresh();
            // This is a value proof, not a pointer into the departed worker.
            assert_eq!(
                (
                    context.card_owner.get(),
                    context.card_index.get(),
                    context.card_epoch.get()
                ),
                (456, 7, 8)
            );
        }))
        .join()
        .unwrap();
    }

    #[test]
    fn inline_satb_admission_is_revoked_across_nested_retirement_and_worker_transfer() {
        let _guard = crate::gc::isolated_runtime();
        let outer = active();
        set_barrier_buffer(123);
        let nested = Context::new();
        let old = replace(&nested);
        set_barrier_buffer(456);
        revoke_barrier_buffers();
        assert_eq!(nested.barrier_buffer.get(), 0);
        // SAFETY: This activation keeps the installed context and its parent chain live.
        assert_eq!(unsafe { &*outer }.barrier_buffer.get(), 0);
        replace(old);
        let context = Box::new(Context::new());
        context.barrier_buffer.set(789);
        // Transfer exclusive ownership as native scheduler contexts do. No
        // thread retains a reference while the receiving worker refreshes it.
        let address = Box::into_raw(context) as usize;
        std::thread::spawn(crate::runtime::serving(move || {
            // SAFETY: The test transfers this uniquely owned Context through Box::into_raw and
            // reconstructs it once.
            let context = unsafe { Box::from_raw(address as *mut Context) };
            context.refresh();
            assert_eq!(context.barrier_buffer.get(), 0);
        }))
        .join()
        .unwrap();
    }

    #[test]
    fn sync_gates_thread_nested_and_restored_contexts() {
        let _guard = crate::gc::isolated_runtime();
        let outer = active();
        // SAFETY: This activation keeps the installed context and its parent chain live.
        unsafe { &*outer }.refresh();
        let expected = (
            crate::preempt::willow_sync_poll_counter(),
            crate::gc::willow_gc_stop_flag(),
        );
        assert!(expected.0.is_null());
        assert!(!expected.1.is_null());
        assert_eq!(published_sync_gates(), expected);
        let inner = Context::new();
        let previous = replace(&inner);
        inner.refresh();
        assert_eq!(published_sync_gates(), expected);
        replace(previous);
        assert_eq!(active(), outer);
        assert_eq!(published_sync_gates(), expected);
    }

    type Gates = (
        *const u8,
        *const std::sync::atomic::AtomicU8,
        *const std::sync::atomic::AtomicU64,
    );

    fn gates(context: &Context) -> Gates {
        (
            context.gc_stop.get(),
            context.mark_phase.get(),
            context.card_epoch_cell.get(),
        )
    }

    fn gates_of(runtime: &crate::runtime::Runtime) -> Gates {
        (
            crate::gc::stop_flag_in(&runtime.gc),
            runtime.mark_phase(),
            runtime.card_epoch(),
        )
    }

    /// Stop flag and barrier gates are fixed by the owning runtime, never by
    /// entry refresh: thread selection publishes the thread context,
    /// `for_runtime` and stack reuse publish task contexts, and refresh only
    /// fills a context that has none yet.
    #[test]
    fn gates_follow_owning_runtime_not_refresh() {
        let default = crate::runtime::process_default();
        std::thread::spawn(move || {
            let unselected = Context::new();
            assert!(gates(&unselected).0.is_null());
            unselected.refresh();
            assert_eq!(gates(&unselected), gates_of(default));
            // SAFETY: This activation keeps the installed context and its parent chain live.
            unsafe { &*active() }.refresh();
            // SAFETY: This activation keeps the installed context and its parent chain live.
            assert_eq!(gates(unsafe { &*active() }), gates_of(default));
            let fresh = Context::for_runtime(default);
            assert_eq!(gates(&fresh), gates_of(default));
            let guard = crate::gc::isolated_runtime();
            let isolated = guard.runtime;
            assert_ne!(gates_of(isolated).0, gates_of(default).0);
            assert_ne!(gates_of(isolated).1, gates_of(default).1);
            assert_ne!(gates_of(isolated).2, gates_of(default).2);
            // Selection published the thread context before any refresh.
            // SAFETY: This activation keeps the installed context and its parent chain live.
            assert_eq!(gates(unsafe { &*active() }), gates_of(isolated));
            let task = Context::for_runtime(isolated);
            assert_eq!(gates(&task), gates_of(isolated));
            // Refresh keeps whatever gates the owner published.
            fresh.refresh();
            assert_eq!(gates(&fresh), gates_of(default));
            task.refresh();
            assert_eq!(gates(&task), gates_of(isolated));
            // Reuse for another owner republishes explicitly.
            fresh.publish_gates(isolated);
            assert_eq!(gates(&fresh), gates_of(isolated));
        })
        .join()
        .unwrap();
    }

    // Exact store/bump protocol emitted by the compiler, without a Rust Vec borrow.
    unsafe fn inline_push(roots: &RootWindow, slot: *mut *mut u8) {
        let top = roots.top.get();
        assert!(top < roots.limit.get());
        // SAFETY: The root stack owns its backing allocation. Top counts initialized slots and the
        // push protocol reserves capacity first.
        unsafe {
            roots.base.get().add(top).write(slot);
        }
        roots.top.set(top + 1);
    }

    #[test]
    fn shadow_roots_inline_and_runtime_mutations_share_storage() {
        let _guard = crate::gc::isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::reset_internal_for_test() };
        for count in [1, 16, 256, 4096] {
            let mut slots = vec![std::ptr::null_mut(); count + 1];
            crate::gc::willow_reserve_roots(count);
            with_roots(|roots| {
                for slot in &mut slots[..count] {
                    // SAFETY: The root stack owns its backing allocation. Top counts initialized
                    // slots and the push protocol reserves capacity first.
                    unsafe {
                        inline_push(roots, slot);
                    }
                }
            });
            // SAFETY: The initialized slot stays at this address until its registration is
            // popped; collection may rewrite it there.
            unsafe { crate::gc::willow_push_root(&raw mut slots[count]) };
            assert_eq!(depth(), count + 1);
            with_roots(|roots| {
                assert_eq!(roots.borrow()[count], &raw mut slots[count]);
                roots.top.set(1);
            });
            // SAFETY: The removed shadow-stack entries belong to this operation and their
            // slot storage is still live.
            unsafe { crate::gc::willow_pop_root() };
            assert_eq!(depth(), 0);
        }
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::reset_internal_for_test() };
    }

    #[test]
    fn shadow_roots_nested_contexts_preserve_parent_slots() {
        let _guard = crate::gc::isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::reset_internal_for_test() };
        let mut outer_slot = std::ptr::null_mut();
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { crate::gc::willow_push_root(&raw mut outer_slot) };
        let context = Context::new();
        let outer = replace(&context);
        assert_eq!(depth(), 1);
        let mut child_slot = std::ptr::null_mut();
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { crate::gc::willow_push_root(&raw mut child_slot) };
        assert_eq!(depth(), 2);
        let mut slots = Vec::new();
        visit_roots(|roots| slots.extend_from_slice(roots));
        assert_eq!(slots, [&raw mut child_slot, &raw mut outer_slot]);
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { crate::gc::willow_pop_root() };
        replace(outer);
        assert_eq!(depth(), 1);
        // SAFETY: The removed shadow-stack entries belong to this operation and their slot
        // storage is still live.
        unsafe { crate::gc::willow_pop_root() };
        assert_eq!(depth(), 0);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::reset_internal_for_test() };
    }

    unsafe extern "C" fn unregister_then_push(_: *mut c_void) -> i32 {
        crate::gc::willow_reserve_roots(8);
        crate::gc::willow_gc_unregister_mutator();
        assert!(crate::gc::generated_roots_admitted());
        let mut slot = std::ptr::null_mut();
        // SAFETY: The root stack owns its backing allocation. Top counts initialized slots and the
        // push protocol reserves capacity first.
        with_roots(|roots| unsafe {
            inline_push(roots, &mut slot);
        });
        assert_eq!(depth(), 1);
        with_roots(|roots| roots.top.set(0));
        1
    }

    #[test]
    fn shadow_roots_unregister_empty_bridge_keeps_admission() {
        let _guard = crate::gc::isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::reset_internal_for_test() };
        crate::gc::willow_gc_register_mutator();
        assert_eq!(
            // SAFETY: The entry has the indicated generated calling convention. The bridge
            // supplies its frame or word arguments and the live context register.
            unsafe { invoke(unregister_then_push as *const (), std::ptr::null_mut()) },
            1
        );
        assert!(!crate::gc::generated_roots_admitted());
        assert_eq!(depth(), 0);
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::reset_internal_for_test() };
    }

    #[test]
    fn shadow_roots_refresh_requires_new_legacy_admission() {
        let _guard = crate::gc::isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::reset_internal_for_test() };
        crate::gc::willow_reserve_roots(8);
        crate::gc::leave_generated_roots();
        // SAFETY: This activation keeps the installed context and its parent chain live.
        unsafe { &*active() }.refresh();
        with_roots(|roots| assert_eq!(roots.limit.get(), 0));
        // An empty collector snapshot must not accidentally grant admission.
        visit_roots(|_| {});
        with_roots(|roots| assert_eq!(roots.limit.get(), 0));
        crate::gc::willow_reserve_roots(8);
        assert!(crate::gc::generated_roots_admitted());
        crate::gc::leave_generated_roots();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { crate::gc::reset_internal_for_test() };
    }

    #[unsafe(naked)]
    unsafe extern "C" fn check_register(_: *mut c_void) -> i32 {
        #[cfg(all(target_arch = "x86_64", not(target_os = "windows")))]
        std::arch::naked_asm!("xor eax, eax", "cmp rdi, r15", "sete al", "ret");
        #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
        std::arch::naked_asm!("xor eax, eax", "cmp rcx, r15", "sete al", "ret");
        #[cfg(target_arch = "aarch64")]
        std::arch::naked_asm!("cmp x0, x21", "cset w0, eq", "ret");
    }

    #[unsafe(naked)]
    unsafe extern "C" fn check_preserved_register(entry: *const (), frame: *mut c_void) -> i32 {
        #[cfg(all(target_arch = "x86_64", not(target_os = "windows")))]
        std::arch::naked_asm!(
            "push r15", "mov r15, 12345", "call {bridge}",
            "xor eax, eax", "cmp r15, 12345", "sete al", "pop r15", "ret",
            bridge = sym invoke);
        #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
        std::arch::naked_asm!(
            "push r15", "sub rsp, 32", "mov r15, 12345", "call {bridge}",
            "xor eax, eax", "cmp r15, 12345", "sete al", "add rsp, 32", "pop r15", "ret",
            bridge = sym invoke);
        #[cfg(target_arch = "aarch64")]
        std::arch::naked_asm!(
            "stp x21, x30, [sp, #-16]!", "mov x21, #12345", "bl {bridge}",
            "mov x9, #12345", "cmp x21, x9", "cset w0, eq", "ldp x21, x30, [sp], #16", "ret",
            bridge = sym invoke);
    }

    #[test]
    fn bridge_preserves_native_callers_register() {
        assert_eq!(
            // SAFETY: The entry has the indicated generated calling convention. The bridge
            // supplies its frame or word arguments and the live context register.
            unsafe {
                check_preserved_register(check_register as *const (), active().cast_mut().cast())
            },
            1
        );
    }

    #[test]
    fn bridge_installs_thread_and_nested_stable_contexts() {
        let thread = active();
        assert_eq!(
            // SAFETY: The entry has the indicated generated calling convention. The bridge
            // supplies its frame or word arguments and the live context register.
            unsafe { invoke(check_register as *const (), thread.cast_mut().cast()) },
            1
        );
        let context = Context::new();
        context.refresh();
        let old = replace(&context);
        assert!(old.is_null());
        assert_eq!(
            // SAFETY: The entry has the indicated generated calling convention. The bridge
            // supplies its frame or word arguments and the live context register.
            unsafe {
                invoke(
                    check_register as *const (),
                    (&raw const context).cast_mut().cast(),
                )
            },
            1
        );
        let nested = Context::new();
        nested.refresh();
        let outer = replace(&nested);
        assert_eq!(outer, &raw const context);
        assert_eq!(
            // SAFETY: The entry has the indicated generated calling convention. The bridge
            // supplies its frame or word arguments and the live context register.
            unsafe {
                invoke(
                    check_register as *const (),
                    (&raw const nested).cast_mut().cast(),
                )
            },
            1
        );
        assert_eq!(replace(outer), &raw const nested);
        assert_eq!(replace(old), &raw const context);
        assert_eq!(active(), thread);
    }

    #[unsafe(naked)]
    unsafe extern "C" fn clear_helper(_: *mut c_void) -> i32 {
        #[cfg(target_arch = "x86_64")]
        std::arch::naked_asm!("mov qword ptr [r15], 0", "mov eax, 7", "ret");
        #[cfg(target_arch = "aarch64")]
        std::arch::naked_asm!("str xzr, [x21]", "mov w0, #7", "ret");
    }

    #[test]
    fn runtime_callback_restores_callers_helper_descriptor() {
        let context = Context::new();
        let descriptor = Box::leak(Box::new(Helper {
            bytes: b"caller".as_ptr(),
            len: 6,
        }));
        context.helper.store(descriptor, Ordering::Relaxed);
        context.refresh();
        let old = replace(&context);
        assert_eq!(
            // SAFETY: The entry has the indicated generated calling convention. The bridge
            // supplies its frame or word arguments and the live context register.
            unsafe { invoke(clear_helper as *const (), std::ptr::null_mut()) },
            7
        );
        assert_eq!(context.helper(), Some(&b"caller"[..]));
        replace(old);
    }

    #[unsafe(naked)]
    unsafe extern "C" fn scalar_echo_and_clear_helper(_: i64) -> i64 {
        #[cfg(all(target_arch = "x86_64", not(target_os = "windows")))]
        std::arch::naked_asm!("mov qword ptr [r15], 0", "mov rax, rdi", "ret");
        #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
        std::arch::naked_asm!("mov qword ptr [r15], 0", "mov rax, rcx", "ret");
        #[cfg(target_arch = "aarch64")]
        std::arch::naked_asm!("str xzr, [x21]", "ret");
    }

    #[test]
    fn scalar_bridge_preserves_all_bits_and_restores_helper() {
        let context = Context::new();
        let descriptor = Box::leak(Box::new(Helper {
            bytes: b"scalar caller".as_ptr(),
            len: 13,
        }));
        context.helper.store(descriptor, Ordering::Relaxed);
        context.refresh();
        let old = replace(&context);
        for value in [i64::MIN, i64::MAX, -4294967297, 4294967297, -1, 0, 1] {
            assert_eq!(
                // SAFETY: The entry has the indicated generated calling convention. The bridge
                // supplies its frame or word arguments and the live context register.
                unsafe { invoke_i64(scalar_echo_and_clear_helper, value) },
                value
            );
            assert_eq!(context.helper(), Some(&b"scalar caller"[..]));
        }
        let initial_depth = context.bridge_depth.get();
        {
            let bridge = ScalarBridge::enter();
            assert_eq!(context.bridge_depth.get(), initial_depth + 1);
            for value in [i64::MIN, i64::MAX, -4294967297, 4294967297, -1, 0, 1] {
                assert_eq!(
                    // SAFETY: The entry has the indicated generated calling convention. The bridge
                    // supplies its frame or word arguments and the live context register.
                    unsafe { bridge.call(scalar_echo_and_clear_helper, value) },
                    value
                );
                assert!(!bridge.panicked());
                assert_eq!(context.bridge_depth.get(), initial_depth + 1);
            }
            // Read the current context depth pointer, including replacements
            // by nested panic contexts; do not cache its old pointee.
            let depth = AtomicUsize::new(1);
            let previous = context
                .panic_depth
                .swap((&raw const depth).cast_mut(), Ordering::Relaxed);
            assert!(bridge.panicked());
            depth.store(0, Ordering::Relaxed);
            assert!(!bridge.panicked());
            context.panic_depth.store(previous, Ordering::Relaxed);
        }
        assert_eq!(context.bridge_depth.get(), initial_depth);
        assert_eq!(context.helper(), Some(&b"scalar caller"[..]));
        replace(old);
    }

    #[test]
    fn helper_descriptor_and_tlab_refresh_are_independent() {
        let context = Context::new();
        let descriptor = Box::leak(Box::new(Helper {
            bytes: b"helper".as_ptr(),
            len: 6,
        }));
        context.helper.store(descriptor, Ordering::Relaxed);
        context.refresh();
        assert_eq!(context.helper(), Some(&b"helper"[..]));
        assert_eq!(
            context.tlab.load(Ordering::Relaxed),
            crate::gc::willow_gc_current_tlab()
        );
        context.clear_helper();
        assert_eq!(context.helper(), None);
    }
}
