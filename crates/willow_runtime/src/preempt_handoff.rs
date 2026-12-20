//! A channel handoff borrows the remainder of a cooperative poll's quantum.
use super::*;

#[derive(Clone, Copy)]
pub(crate) struct HandoffQuantum {
    budget: u64,
    deadline: Instant,
    check_interval: Duration,
    inline_remaining: i32,
    poll_stride: u64,
    checked_at: Option<Instant>,
}

impl HandoffQuantum {
    /// Capture before unbinding. Partial generated inline grants are debt, not
    /// extra budget. Native suspended polls cannot lend their stack's grant.
    pub(crate) fn capture() -> Option<Self> {
        // A nested cooperative drive can still be running on its caller's
        // native stack. Its inline debt belongs to that stack, not this Cell.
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
        if crate::native_stack::is_active() {
            return None;
        }
        QUANTUM.with(|q| {
            let debt = (i64::from(q.direct_granted.get()) - i64::from(q.direct_countdown.get()))
                .max(0) as u64;
            let budget = q.budget.get().saturating_sub(debt);
            (budget > 0).then_some(Self {
                budget,
                deadline: q.deadline.get()?,
                check_interval: q.check_interval.get(),
                inline_remaining: q.direct_countdown.get().max(0),
                poll_stride: q.poll_stride.get(),
                checked_at: q.checked_at.get(),
            })
        })
    }

    pub(crate) fn is_live(self) -> bool {
        QuantumClock::now() < self.deadline
    }

    /// Safety: same flag lifetime requirement as `begin_quantum`.
    #[inline(never)]
    pub(crate) unsafe fn begin(self, flag: *const c_void) {
        QUANTUM.with(|q| {
            q.flag.set(flag.cast());
            q.budget.set(self.budget);
            q.deadline.set(Some(self.deadline));
            q.checked_at.set(self.checked_at);
            q.check_interval.set(self.check_interval);
            q.poll_stride.set(self.poll_stride);
            q.no_preempt_depth.set(0);
            // Capture already settled the previous poll's used grant. Lend
            // only its unconsumed part: repeated channel handoffs cannot
            // manufacture budget or a new deadline. The dispatcher checks
            // that deadline before consuming runnext, as before.
            q.direct_countdown.set(self.inline_remaining);
            q.direct_granted.set(self.inline_remaining);
        });
        // SAFETY: The caller retains this flag until unbinding the quantum.
        if let Some(flag) = unsafe { flag_ref(flag) } {
            flag.store(false, Ordering::Release);
        }
    }
}

thread_local! {
    static HANDOFF: Cell<Option<HandoffQuantum>> = const { Cell::new(None) };
}

/// Keep the snapshot out of the ordinary poll loop's live register set. Save
/// once per drive, so a nested drive cannot consume its enclosing handoff.
pub(crate) struct HandoffScope {
    saved: Option<HandoffQuantum>,
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}

// Operations borrow a live scope token; the saved enclosing quantum is used only on drop.
impl HandoffScope {
    pub(crate) fn enter() -> Self {
        Self {
            saved: HANDOFF.replace(None),
            _thread_bound: std::marker::PhantomData,
        }
    }

    pub(crate) fn capture(_scope: &Self) -> bool {
        let next = HandoffQuantum::capture();
        HANDOFF.set(next);
        next.is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_live(scope: &Self) -> bool {
        Self::status(scope) == Some(true)
    }

    /// None means no inherited quantum; false identifies its expiry using the
    /// same clock sample already required for handoff selection.
    pub(crate) fn status(_scope: &Self) -> Option<bool> {
        HANDOFF.get().map(HandoffQuantum::is_live)
    }

    /// Safety: The selected task retains its flag until end of poll.
    #[inline(never)]
    pub(crate) unsafe fn begin(_scope: &Self, flag: *const c_void) {
        // Keep both dispatch targets as tail calls. An empty snapshot must not
        // reserve a stack frame or copy the quantum merely to begin normally.
        if HANDOFF.get().is_some() {
            // SAFETY: The selected task retains the bound flag.
            unsafe { Self::begin_inherited(flag) };
        } else {
            // SAFETY: The selected task retains the bound flag.
            unsafe { willow_preempt_begin(flag) };
        }
    }

    #[inline(never)]
    unsafe fn begin_inherited(flag: *const c_void) {
        let next = HANDOFF.take().expect("live handoff on the owning thread");
        // SAFETY: The caller retains the bound flag.
        unsafe { next.begin(flag) };
    }

    pub(crate) fn clear(_scope: &Self) {
        HANDOFF.set(None);
    }
}

impl Drop for HandoffScope {
    fn drop(&mut self) {
        HANDOFF.set(self.saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runnext_inherits_deadline_and_cannot_refresh_it() {
        let _clock = test_clock::TestClock::new();
        let config = PreemptConfig::from_env_values(Some("1000"), Some("10"));
        // SAFETY: Null flags have no allocation lifetime requirement.
        unsafe {
            begin_quantum(config, std::ptr::null());
        }
        let original = HandoffQuantum::capture().unwrap();
        for _ in 0..9 {
            test_clock::TestClock::advance(Duration::from_millis(1));
            assert!(original.is_live());
            willow_preempt_end();
            // SAFETY: No task flag is bound in this deterministic fixture.
            unsafe {
                original.begin(std::ptr::null());
            }
            assert_eq!(
                HandoffQuantum::capture().unwrap().deadline,
                original.deadline
            );
        }
        test_clock::TestClock::advance(Duration::from_millis(1));
        assert!(!original.is_live());
        assert_eq!(willow_preempt_check(), 1);
        willow_preempt_end();
    }

    #[test]
    fn runnext_inherits_budget_including_partial_inline_debt() {
        let _clock = test_clock::TestClock::new();
        // SAFETY: Null flags require no retained allocation.
        unsafe {
            begin_quantum(
                PreemptConfig::from_env_values(Some("10"), Some("1000")),
                std::ptr::null(),
            );
        }
        QUANTUM.with(|q| {
            q.direct_granted.set(8);
            q.direct_countdown.set(2);
        });
        let handoff = HandoffQuantum::capture().unwrap();
        assert_eq!(handoff.budget, 4);
        willow_preempt_end();
        // SAFETY: Null flag and a live copied quantum.
        unsafe {
            handoff.begin(std::ptr::null());
        }
        assert_eq!(charge_safepoints(3), 0);
        assert_eq!(charge_safepoints(1), 1);
        assert!(HandoffQuantum::capture().is_none());
        willow_preempt_end();
        assert!(HandoffQuantum::capture().is_none());
        assert_eq!(willow_preempt_check(), 0);
    }

    #[test]
    fn runnext_inline_grant_is_consumed_once_across_increasing_handoff_counts() {
        let _clock = test_clock::TestClock::new();
        for transfers in [1, 16, 256, 4096] {
            let budget = transfers as u64 + 2;
            // SAFETY: This deterministic quantum binds no task flag.
            unsafe {
                begin_quantum(
                    PreemptConfig {
                        task_budget: budget,
                        time_quantum_ms: 1000,
                    },
                    std::ptr::null(),
                );
            }
            QUANTUM.with(|q| {
                q.direct_granted.set(transfers + 1);
                q.direct_countdown.set(transfers + 1);
            });
            for consumed in 1..=transfers {
                QUANTUM.with(|q| q.direct_countdown.set(q.direct_countdown.get() - 1));
                let handoff = HandoffQuantum::capture().unwrap();
                assert_eq!(handoff.budget, budget - consumed as u64);
                assert_eq!(handoff.inline_remaining, transfers + 1 - consumed);
                willow_preempt_end();
                // SAFETY: No allocated flag; each transfer owns the remaining quantum.
                unsafe {
                    handoff.begin(std::ptr::null());
                }
            }
            // All earlier inline work is settled; the two remaining points
            // exhaust exactly the original budget, regardless of transfers.
            assert_eq!(charge_safepoints(1), 0);
            assert_eq!(charge_safepoints(1), 1);
            willow_preempt_end();
            println!("handoffs={transfers} consumed={transfers} remaining_budget=2");
        }
    }

    #[test]
    fn runnext_binds_new_flag_and_honors_explicit_preemption() {
        let _clock = test_clock::TestClock::new();
        let first = AtomicBool::new(false);
        let next = AtomicBool::new(true);
        let pointer = |flag: &AtomicBool| std::ptr::from_ref(flag).cast::<c_void>();
        // SAFETY: Both flags live until the quantum is unbound below.
        unsafe {
            begin_quantum(PreemptConfig::from_env_values(None, None), pointer(&first));
        }
        let handoff = HandoffQuantum::capture().unwrap();
        willow_preempt_end();
        // SAFETY: The next flag remains alive through end.
        unsafe {
            handoff.begin(pointer(&next));
        }
        assert!(!next.load(Ordering::Acquire));
        first.store(true, Ordering::Release);
        assert_eq!(willow_preempt_check(), 0);
        next.store(true, Ordering::Release);
        assert_eq!(willow_preempt_check(), 1);
        willow_preempt_end();
    }
    #[test]
    fn runnext_nested_drives_restore_only_their_own_snapshot() {
        let _clock = test_clock::TestClock::new();
        let outer = HandoffScope::enter();
        // SAFETY: No allocated flag is bound by this test.
        unsafe {
            begin_quantum(
                PreemptConfig::from_env_values(Some("10"), Some("10")),
                std::ptr::null(),
            );
        }
        assert!(HandoffScope::capture(&outer));
        let deadline = HANDOFF.get().unwrap().deadline;
        willow_preempt_end();
        {
            let inner = HandoffScope::enter();
            assert!(!HandoffScope::is_live(&inner));
            // SAFETY: Null flag, unbound before leaving the nested drive.
            unsafe {
                begin_quantum(
                    PreemptConfig::from_env_values(Some("20"), Some("20")),
                    std::ptr::null(),
                );
            }
            assert!(HandoffScope::capture(&inner));
            assert_ne!(HANDOFF.get().unwrap().deadline, deadline);
            willow_preempt_end();
        }
        assert!(HandoffScope::is_live(&outer));
        assert_eq!(HANDOFF.get().unwrap().deadline, deadline);
        assert_eq!(HANDOFF.get().unwrap().budget, 10);
        std::thread::spawn(|| {
            let independent = HandoffScope::enter();
            assert!(!HandoffScope::is_live(&independent));
        })
        .join()
        .unwrap();
        // SAFETY: The restored snapshot binds no allocation.
        unsafe {
            HandoffScope::begin(&outer, std::ptr::null());
        }
        assert_eq!(charge_safepoints(10), 1);
        willow_preempt_end();
        assert!(!HandoffScope::is_live(&outer));
        drop(outer);
        assert!(HANDOFF.get().is_none());
    }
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
    #[test]
    fn runnext_nested_native_drive_keeps_stack_debt_out_of_handoff() {
        unsafe extern "C" fn probe(frame: *mut c_void) -> i32 {
            let scope = HandoffScope::enter();
            crate::native_stack::poll_refill(8);
            // SAFETY: Resume owns the active stack, and the test retains its
            // result word until this callback returns on that same thread.
            unsafe {
                *crate::native_stack::poll_counter() -= 3;
                *frame.cast::<bool>() = !HandoffScope::capture(&scope)
                    && !HandoffScope::is_live(&scope)
                    && crate::native_stack::poll_pending() == 3;
            }
            crate::task::RUNTIME_POLL_READY
        }
        let _runtime = crate::gc::isolated_runtime();
        let mut observed = false;
        let mut stack = crate::native_stack::NativeStack::acquire(
            probe,
            std::ptr::from_mut(&mut observed).cast(),
        );
        // SAFETY: Null flag; the stack and result word remain exclusively
        // owned by this thread until resume returns.
        unsafe {
            begin_quantum(
                PreemptConfig::from_env_values(Some("100"), Some("1000")),
                std::ptr::null(),
            );
            assert_eq!(
                crate::native_stack::NativeStack::resume(&mut *stack),
                crate::task::RUNTIME_POLL_READY
            );
        }
        assert!(observed);
        assert_eq!(QUANTUM.with(|q| q.budget.get()), 97);
        willow_preempt_end();
        crate::native_stack::NativeStack::recycle(stack);
    }
}
