use crate::semantic::builtin_types::BuiltinTypeId as Builtin;
use cranelift_codegen::ir::{
    InstBuilder, MemFlagsData, StackSlot, StackSlotData, StackSlotKind, Value, condcodes::IntCC,
    types,
};
use willow_abi::runtime_symbols::names as rt;

use super::*;

/// The gates a synchronous safepoint reads (see `emit_sync_safepoint`).
#[derive(Clone, Copy)]
pub(super) struct SyncPoll {
    /// The task stack's countdown, or null outside task stacks.
    pub(super) active: Value,
    stop: Value,
    /// `active`, or the frame's spare countdown when `active` is null, for
    /// functions with loop polls.
    countdown: Option<(Value, StackSlot)>,
}

/// A call-free loop owns its poll debt between runtime entries. The counter
/// is thread-owned; publish it before every runtime call and on loop exit.
#[derive(Clone, Copy)]
pub(super) struct LoopPoll {
    pub(super) pointer: Value,
    pub(super) remaining: Variable,
    /// Unit-step index and absolute poll deadline, when proven by array analysis.
    pub(super) induction: Option<(Variable, Variable)>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct PollContinuation {
    pub(super) refresh: Option<cranelift_codegen::ir::Block>,
    pub(super) fast_body: Option<(Variable, cranelift_codegen::ir::Block)>,
    pub(super) proven_budget: bool,
    pub(super) shared_slow: Option<(cranelift_codegen::ir::Block, Variable)>,
}

impl SyncPoll {
    pub(super) fn countdown(self) -> Option<(Value, StackSlot)> {
        self.countdown
    }

    pub(super) fn loop_counter(self) -> Option<Value> {
        self.countdown.map(|(pointer, _)| pointer)
    }
}

#[willow_continuations::methods(
    emit_deferred_action,
    emit_flush_defers_from,
    emit_sync_try_defer_flush
)]
impl<'a, 'b> FuncGen<'a, 'b> {
    /// Allocate one position in the cancellation cleanup stream shared by
    /// deferred actions and lexical lock releases.  A lock takes its position
    /// before its body is emitted, so reversing this sequence produces
    /// `body defers -> lock cleanup -> enclosing defers`.
    pub(super) fn next_cleanup_order(&mut self) -> usize {
        let order = self.cleanup.collected_cleanup_order;
        self.cleanup.collected_cleanup_order = self
            .cleanup
            .collected_cleanup_order
            .checked_add(1)
            .expect("async cleanup order overflow");
        order
    }

    /// Move the compile-time view to the enclosing lexical cleanup scope.
    pub(super) fn pop_cleanup_scope(&mut self) {
        self.cleanup.defer_stack.pop();
        let depth = self.cleanup.defer_stack.len();
        if self
            .cleanup
            .panic_scopes
            .last()
            .is_some_and(|scope| scope.defer_depth >= depth)
        {
            self.cleanup.panic_scopes.pop();
        }
        while self
            .cleanup
            .lock_scopes
            .last()
            .is_some_and(|scope| scope.defer_depth >= depth)
        {
            self.cleanup.lock_scopes.pop();
        }
    }

    /// Run every registered defer from frame `depth` outward, innermost frame
    /// first, newest registration first (LIFO). Frames are left in place —
    /// scope bookkeeping pops them.
    pub(super) fn emit_flush_defers_from(&mut self, depth: usize) {
        let frames = self.cleanup.defer_stack.frames.clone();
        let frame_count = self.cleanup.defer_stack.len();
        let locks = self.cleanup.lock_scopes.clone();
        let mut locks = locks.iter_rev().peekable();
        let unavailable_before = self.cleanup.unavailable_defer_ids.clone();
        let cancel_context_before = self.cleanup.sync_cancel_defer_context;
        // Each registration is emitted under the bindings it captured, so the
        // flush rewrites `vars`. Whatever comes after it — the `return` whose
        // value was bound AFTER the registration, the rest of an enclosing
        // scope — still expects its own bindings.
        let mut vars_before = None;
        'frames: for (index, (frame, guarded)) in
            frames.iter_rev().take(frame_count - depth).enumerate()
        {
            // A `lock` critical section is released as its own defer frame
            // finishes unwinding, which is what orders the section's defers
            // (still holding the lock) before the enclosing scopes' defers
            // (after the release) on EVERY exit path — fallthrough, `return`,
            // `?`, `break` and `continue` all reach here.
            let lock_depth = frame_count - index - 1;
            for entry in frame.iter_rev() {
                if self.cleanup.unavailable_defer_ids.contains(&entry.id) {
                    continue;
                }
                let flag = if let (Some(off), Some(frame_ptr)) =
                    (entry.flag_offset, self.suspension.coop_frame)
                {
                    Some(
                        self.builder
                            .ins()
                            .load(types::I64, MemFlagsData::new(), frame_ptr, off),
                    )
                } else if *guarded {
                    entry
                        .sync_flag_slot
                        .map(|slot| self.stack_load(types::I64, slot))
                } else {
                    None
                };
                let inactive = flag.map(|flag| {
                    let active = self.builder.create_block();
                    let inactive = self.builder.create_block();
                    self.builder.ins().brif(flag, active, &[], inactive, &[]);
                    self.builder.switch_to_block(active);
                    self.builder.seal_block(active);
                    inactive
                });
                // Consume before entering user code. If this action panics, its
                // nested unwind sees the registration as unavailable and cannot
                // execute it a second time.
                self.cleanup.unavailable_defer_ids.insert(entry.id);
                self.cleanup.sync_cancel_defer_context = self.cleanup.defer_stack.fresh_identity();
                let previous =
                    std::mem::replace(&mut self.locals.vars, (*entry.vars_at_registration).clone());
                vars_before.get_or_insert(previous);
                // The captured map already includes hidden frame operands.
                // Async: leave REGISTERED before entering user cleanup code.
                // A future recoverable panic may unwind out of that code; if
                // the flag stayed set until afterwards, cancellation/recovery
                // could run this same registration twice.
                if let (Some(off), Some(frame_ptr)) =
                    (entry.flag_offset, self.suspension.coop_frame)
                {
                    let zero = self.builder.ins().iconst(types::I64, 0);
                    self.builder
                        .ins()
                        .store(MemFlagsData::new(), zero, frame_ptr, off);
                }
                if let Some(slot) = entry.sync_flag_slot {
                    let zero = self.builder.ins().iconst(types::I64, 0);
                    self.stack_store(zero, slot);
                }
                // Normal-exit cleanup is NOT a recovery capability. The runtime
                // panic-defer depth is per execution context, so a defer that
                // runs while an OUTER frame is unwinding would otherwise be able
                // to consume that frame's panic — a helper called from panic
                // cleanup could steal its caller's panic. Only
                // the cleanup emitted for the unwinding scope itself may
                // recover; here `recover()` lowers to a constant `None`.
                let eligible_before = self.cleanup.recover_eligible_depth;
                self.cleanup.recover_eligible_depth = 0;
                self.emit_deferred_action(&entry.action, entry.flag_offset);
                self.cleanup.recover_eligible_depth = eligible_before;
                if let Some(inactive) = inactive {
                    if !self.locals.terminated {
                        self.builder.ins().jump(inactive, &[]);
                    }
                    self.builder.switch_to_block(inactive);
                    self.builder.seal_block(inactive);
                    self.locals.terminated = false;
                } else if self.locals.terminated {
                    break 'frames;
                }
            }
            // A terminated path left through panic unwinding, whose cleanup
            // releases the lock itself; releasing here too would be dead code
            // after a block terminator.
            while let Some(lock) = locks.peek().filter(|lock| lock.defer_depth >= lock_depth) {
                if lock.defer_depth == lock_depth && !self.locals.terminated {
                    self.emit_lock_scope_release(lock);
                }
                locks.next();
            }
        }
        self.cleanup.unavailable_defer_ids = unavailable_before;
        self.cleanup.sync_cancel_defer_context = cancel_context_before;
        if let Some(vars) = vars_before {
            self.locals.vars = vars;
        }
    }

    /// Commit and release every `lock` whose critical section owns the defer
    /// frame at `depth`, innermost first.
    ///
    /// The handle slot is cleared after the runtime relationship is gone, so a
    /// path that reaches this hook twice — a recovered panic that then falls
    /// out of the section, nested flushes that overlap — still commits and
    /// releases exactly once at run time. Ownership is proven by the token, so
    /// a stale release can never steal a lock a later task now owns.
    pub(super) fn emit_lock_release_at_depth(&mut self, depth: usize) {
        if self.locals.terminated || self.cleanup.lock_scopes.is_empty() {
            return;
        }
        let scopes: Vec<super::CoopLockScope> = self
            .cleanup
            .lock_scopes
            .iter_rev()
            .take_while(|scope| scope.defer_depth >= depth)
            .filter(|scope| scope.defer_depth == depth)
            .cloned()
            .collect();
        for scope in &scopes {
            self.emit_lock_scope_release(scope);
        }
    }

    fn emit_lock_scope_release(&mut self, scope: &super::CoopLockScope) {
        self.emit_lock_frame_cleanup(
            scope.mode,
            [
                scope.handle_offset,
                scope.token_offset,
                scope.phase_offset,
                scope.value_offset,
            ],
            &scope.value_ty,
            &scope.members,
            false,
        );
    }

    /// Finish one frame-backed Mutex acquisition.
    ///
    /// `cancel_wait` first reconciles a possible `Waiting`/`HandoffOwned`
    /// reverse link.  A non-zero phase means the protected value was loaded, so
    /// cancellation has the same commit-before-release contract as every other
    /// scope exit.  The handle and value slots are cleared only after all native
    /// relationship work is complete; this is both the lifetime ordering needed
    /// by future lock reclamation and the point at which a GC value ceases to be
    /// retained by the task frame.
    pub(super) fn emit_lock_frame_cleanup(
        &mut self,
        mode: LockMode,
        frame_offsets: [i32; 4],
        value_ty: &Type,
        members: &[super::LockGroupMember],
        cancel_wait: bool,
    ) {
        if mode == LockMode::Group {
            self.emit_lock_group_frame_cleanup(frame_offsets, members, cancel_wait);
            return;
        }
        let [handle_offset, token_offset, phase_offset, value_offset] = frame_offsets;
        let frame = self
            .suspension
            .async_frame
            .expect("lock cleanup requires its compiler-generated async frame");
        let handle = self.builder.ins().load(
            reference_type(self.module.target_config()),
            MemFlagsData::new(),
            frame,
            handle_offset,
        );
        let held_b = self.builder.create_block();
        let done_b = self.builder.create_block();
        self.builder.ins().brif(handle, held_b, &[], done_b, &[]);

        self.builder.switch_to_block(held_b);
        self.builder.seal_block(held_b);
        let token = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), frame, token_offset);
        if cancel_wait {
            // Task-directed and O(1): Waiting is removed; HandoffOwned is
            // released/re-handed.  A held owner has no reverse link, so this is
            // a no-op before the phase-sensitive commit below.
            let cancel = match mode {
                LockMode::Mutex => rt::willow_async_mutex_cancel,
                LockMode::Read | LockMode::Write => rt::willow_async_rwlock_cancel,
                LockMode::Group => unreachable!("group cleanup dispatched separately"),
            };
            self.emit_value_runtime_call(cancel, &[]);
        }

        let phase = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), frame, phase_offset);
        let commit_b = self.builder.create_block();
        let release_b = self.builder.create_block();
        let cleared_b = self.builder.create_block();
        if mode == LockMode::Read {
            self.builder.ins().jump(release_b, &[]);
        } else {
            self.builder
                .ins()
                .brif(phase, commit_b, &[], release_b, &[]);
        }

        self.builder.switch_to_block(commit_b);
        self.builder.seal_block(commit_b);
        let value = self.builder.ins().load(
            self.classes
                .clif_type(reference_type(self.module.target_config()), value_ty),
            MemFlagsData::new(),
            frame,
            value_offset,
        );
        let word = self.emit_to_storage_word(value, value_ty);
        // Pair boxing can move the handle reachable through the frame.
        let handle = self.builder.ins().load(
            reference_type(self.module.target_config()),
            MemFlagsData::new(),
            frame,
            handle_offset,
        );

        // Runtime commit captures the protected old value under its ownership
        // check and performs the fused SATB/generational barrier.
        let commit = match mode {
            LockMode::Mutex => rt::willow_async_mutex_commit_release,
            // The read-mode commit block has no predecessor, but Cranelift
            // still emits it structurally. Point it at the ownership-checking
            // RwLock ABI; it is unreachable at run time and cannot publish.
            LockMode::Read | LockMode::Write => rt::willow_async_rwlock_commit,
            LockMode::Group => unreachable!("group cleanup dispatched separately"),
        };
        self.emit_value_runtime_call(commit, &[handle, token, word]);
        self.builder.ins().jump(
            if mode == LockMode::Mutex {
                cleared_b
            } else {
                release_b
            },
            &[],
        );

        self.builder.switch_to_block(release_b);
        self.builder.seal_block(release_b);
        let release = match mode {
            LockMode::Mutex => rt::willow_async_mutex_release,
            LockMode::Read | LockMode::Write => rt::willow_async_rwlock_release,
            LockMode::Group => unreachable!("group cleanup dispatched separately"),
        };
        let handle = self.builder.ins().load(
            reference_type(self.module.target_config()),
            MemFlagsData::new(),
            frame,
            handle_offset,
        );
        self.emit_value_runtime_call(release, &[handle, token]);

        self.builder.ins().jump(cleared_b, &[]);
        self.builder.switch_to_block(cleared_b);
        self.builder.seal_block(cleared_b);

        // Native pointer use is over. Mark the acquisition inactive before
        // dropping the frame references so any later cleanup is an idempotent
        // no-op and dead GC values do not survive for the rest of the Task.
        let zero64 = self.builder.ins().iconst(types::I64, 0);
        self.builder
            .ins()
            .store(MemFlagsData::new(), zero64, frame, phase_offset);
        let handle_ty = Type::Generic(
            match mode {
                LockMode::Mutex => Builtin::Mutex.source_name(),
                LockMode::Read | LockMode::Write => "RwLock",
                LockMode::Group => unreachable!("group cleanup dispatched separately"),
            }
            .to_string()
            .into(),
            vec![value_ty.clone()],
        );
        let null_handle = self
            .builder
            .ins()
            .iconst(reference_type(self.module.target_config()), 0);
        self.emit_gc_heap_store(
            frame,
            handle_offset,
            null_handle,
            &handle_ty,
            GcStoreDestination::AsyncFrameSlot,
        );
        let zero_value = match self.clif_type(value_ty) {
            types::F64 => self.builder.ins().f64const(0.0),
            ty => self.emit_zero(ty),
        };
        self.emit_gc_heap_store(
            frame,
            value_offset,
            zero_value,
            value_ty,
            GcStoreDestination::AsyncFrameSlot,
        );
        self.builder.ins().jump(done_b, &[]);

        self.builder.switch_to_block(done_b);
        self.builder.seal_block(done_b);
    }

    /// A group owns a native descriptor and GC-rooted member handles. Only
    /// phase 1 has initialized protected bindings; a partial acquisition must
    /// cancel even on an ordinary unwind so its descriptor and waiters retire.
    fn emit_lock_group_frame_cleanup(
        &mut self,
        frame_offsets: [i32; 4],
        members: &[super::LockGroupMember],
        cancel_wait: bool,
    ) {
        let [handle_offset, token_offset, phase_offset, _] = frame_offsets;
        let frame = self
            .suspension
            .async_frame
            .expect("lock group cleanup requires its async frame");
        let group = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), frame, handle_offset);
        let active_b = self.builder.create_block();
        let done_b = self.builder.create_block();
        self.builder.ins().brif(group, active_b, &[], done_b, &[]);
        self.builder.switch_to_block(active_b);
        self.builder.seal_block(active_b);

        let phase = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), frame, phase_offset);
        let initialized = self.builder.ins().icmp_imm_s(IntCC::Equal, phase, 1);
        let commit_b = self.builder.create_block();
        let cancel_b = self.builder.create_block();
        let cleared_b = self.builder.create_block();
        self.builder
            .ins()
            .brif(initialized, commit_b, &[], cancel_b, &[]);

        self.builder.switch_to_block(commit_b);
        self.builder.seal_block(commit_b);
        for (index, member) in members.iter().enumerate() {
            if member.mode == LockMode::Read {
                continue;
            }
            assert_ne!(member.mode, LockMode::Group, "nested group member");
            let value_type = self.clif_type(&member.value_ty);
            let value = self.builder.ins().load(
                value_type,
                MemFlagsData::new(),
                frame,
                member.value_offset,
            );
            let word = self.emit_to_storage_word(value, &member.value_ty);
            // Boxing can collect. The descriptor is native and its members
            // remain rooted by both the runtime descriptor and the frame.
            let group =
                self.builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), frame, handle_offset);
            let index = self.builder.ins().iconst(types::I64, index as i64);
            self.emit_value_runtime_call(rt::willow_lock_group_commit, &[group, index, word]);
        }
        if cancel_wait {
            self.builder.ins().jump(cancel_b, &[]);
        } else {
            let group =
                self.builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), frame, handle_offset);
            let token =
                self.builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), frame, token_offset);
            self.emit_value_runtime_call(rt::willow_lock_group_release, &[group, token]);
            self.builder.ins().jump(cleared_b, &[]);
        }

        self.builder.switch_to_block(cancel_b);
        self.builder.seal_block(cancel_b);
        let group = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), frame, handle_offset);
        self.emit_void_runtime_call(rt::willow_lock_group_cancel, &[group]);
        self.builder.ins().jump(cleared_b, &[]);

        self.builder.switch_to_block(cleared_b);
        self.builder.seal_block(cleared_b);
        let zero = self.builder.ins().iconst(types::I64, 0);
        // Retire the native pointer before any GC barriers. It is never a GC
        // object and must not be passed to emit_gc_heap_store as a reference.
        for offset in [handle_offset, token_offset, phase_offset] {
            self.builder
                .ins()
                .store(MemFlagsData::new(), zero, frame, offset);
        }
        for member in members {
            let handle_ty = Type::Generic(
                match member.mode {
                    LockMode::Mutex => Builtin::Mutex.source_name(),
                    LockMode::Read | LockMode::Write => "RwLock",
                    LockMode::Group => unreachable!("nested group member"),
                }
                .to_string()
                .into(),
                vec![member.value_ty.clone()],
            );
            let null_handle = self
                .builder
                .ins()
                .iconst(reference_type(self.module.target_config()), 0);
            self.emit_gc_heap_store(
                frame,
                member.handle_offset,
                null_handle,
                &handle_ty,
                GcStoreDestination::AsyncFrameSlot,
            );
            let zero_value = match self.clif_type(&member.value_ty) {
                types::F64 => self.builder.ins().f64const(0.0),
                ty => self.emit_zero(ty),
            };
            self.emit_gc_heap_store(
                frame,
                member.value_offset,
                zero_value,
                &member.value_ty,
                GcStoreDestination::AsyncFrameSlot,
            );
        }
        self.builder.ins().jump(done_b, &[]);
        self.builder.switch_to_block(done_b);
        self.builder.seal_block(done_b);
    }

    pub(super) fn emit_deferred_action(
        &mut self,
        action: &super::DeferredAction,
        flag_offset: Option<i32>,
    ) {
        if let (Some(frame), Some(suspends), Some(flag)) = (
            self.suspension.coop_frame,
            self.suspension.coop_suspend_points.clone(),
            flag_offset,
        ) && super::lir_gen::cleanup_needs_task_stack(&action.function)
        {
            let cranelift_codegen::ir::UserFuncName::User(name) = &self.builder.func.name else {
                unreachable!("generated poll has a user id")
            };
            let symbol = super::lir_gen::task_cleanup_symbol(
                name.index,
                flag,
                self.cleanup.recover_eligible_depth > 0,
            );
            self.emit_task_boundary(None, &symbol, &suspends, frame);
        } else {
            self.emit_lir_cleanup_region(&action.function);
        }
    }

    /// The frame's spare countdown, armed at function entry. Outside task
    /// stacks the poll counter is null, and loop polls decrement this slot
    /// instead, so they never branch on the counter's presence.
    pub(super) fn emit_sync_poll_spare(&mut self) -> StackSlot {
        let spare = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            4,
            2,
        ));
        let full = self.builder.ins().iconst(types::I32, i64::from(i32::MAX));
        self.stack_store(full, spare);
        spare
    }

    /// Look up the gates of `emit_sync_safepoint` for the current invocation.
    pub(super) fn emit_sync_poll_gates(&mut self, spare: Option<StackSlot>) -> SyncPoll {
        let ptr_ty = reference_type(self.module.target_config());
        let context = self.builder.ins().get_pinned_reg(ptr_ty);
        let active = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            context,
            willow_abi::generated_context::SYNC_COUNTER_OFFSET,
        );
        let stop = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            context,
            willow_abi::generated_context::GC_STOP_OFFSET,
        );
        let countdown = spare.map(|spare| {
            let ptr_ty = reference_type(self.module.target_config());
            let spare_addr = self.builder.ins().stack_addr(ptr_ty, spare, 0);
            (self.builder.ins().select(active, active, spare_addr), spare)
        });
        SyncPoll {
            active,
            stop,
            countdown,
        }
    }

    /// Preserve the native call chain when a synchronous helper exhausts its
    /// task budget. Ordinary synchronous loops only load the live GC gate;
    /// they enter the runtime when a collector actually requests a stop.
    /// Inside a task native stack, `poll.active` is the stack's inline
    /// countdown: each safepoint decrements it and the runtime is entered only
    /// when the batch the runtime granted is used up.
    ///
    /// A loop poll (`in_loop`) decrements the countdown unconditionally:
    /// outside task stacks that is the frame's spare, which only rearms after
    /// `i32::MAX` polls. Its fast path then has one gate branch and one
    /// countdown branch, neither taken, instead of a taken branch around the
    /// countdown whose cost depends on code alignment. The
    /// entry poll keeps the presence test, so calls pay no spare setup.
    pub(super) fn emit_sync_safepoint(&mut self, poll: SyncPoll, in_loop: bool) {
        self.emit_sync_safepoint_refresh(poll, in_loop, None);
    }

    pub(super) fn emit_sync_safepoint_refresh(
        &mut self,
        poll: SyncPoll,
        in_loop: bool,
        refresh: Option<cranelift_codegen::ir::Block>,
    ) {
        self.emit_sync_safepoint_refresh_to(
            poll,
            in_loop,
            PollContinuation {
                refresh,
                ..Default::default()
            },
        );
    }

    pub(super) fn emit_sync_safepoint_refresh_to(
        &mut self,
        poll: SyncPoll,
        in_loop: bool,
        continuation: PollContinuation,
    ) {
        let PollContinuation {
            refresh,
            fast_body,
            proven_budget,
            shared_slow,
        } = continuation;
        // Atomic loads cannot be hoisted out of the source loop. The GC flag
        // may change concurrently even though the counter address is
        // invocation-constant (nested scheduler drives restore the enclosing
        // context).
        let stop = self
            .builder
            .ins()
            .atomic_load(types::I8, MemFlagsData::trusted(), poll.stop);
        let slow = if let Some((slow, stopped)) = shared_slow {
            self.builder.def_var(stopped, stop);
            slow
        } else {
            self.builder.create_block()
        };
        self.builder.set_cold_block(slow);
        let counted = self.builder.create_block();
        let resume = self.builder.create_block();
        let spare = poll.countdown.filter(|_| in_loop);
        self.builder.ins().brif(stop, slow, &[], counted, &[]);
        self.builder.switch_to_block(counted);
        self.builder.seal_block(counted);
        let countdown = match spare {
            Some((countdown, _)) => countdown,
            None => {
                // Null outside task stacks: synchronous main/thread code
                // never counts.
                let countdown = self.builder.create_block();
                self.builder
                    .ins()
                    .brif(poll.active, countdown, &[], resume, &[]);
                self.builder.switch_to_block(countdown);
                self.builder.seal_block(countdown);
                poll.active
            }
        };
        // Only this thread's generated code and runtime touch the countdown.
        let flags = MemFlagsData::trusted();
        let cache = self.reuse.loop_poll.filter(|_| in_loop);
        if proven_budget {
            assert!(cache.is_some_and(|cache| cache.induction.is_some()));
            // The unrolled-entry bound proved this logical poll cannot expire.
            // Index-derived debt still charges it, and its atomic stop load
            // above remains observable on every original iteration.
            self.builder.ins().jump(resume, &[]);
        } else if let Some((index, deadline)) = cache.and_then(|c| c.induction) {
            let index = self.builder.use_var(index);
            let deadline = self.builder.use_var(deadline);
            if let Some((limit, body)) = fast_body {
                let limit = self.builder.use_var(limit);
                let within = self.builder.ins().icmp(IntCC::SignedLessThan, index, limit);
                // Keep the ordinary loop exit beside its backedge. Only the
                // runtime-poll arm is cold; sinking this join would add an
                // unconditional jump and register moves on every iteration.
                let reached = self.builder.create_block();
                self.builder.ins().brif(within, body, &[], reached, &[]);
                self.builder.switch_to_block(reached);
                self.builder.seal_block(reached);
            }
            let expired = self
                .builder
                .ins()
                .icmp(IntCC::SignedGreaterThanOrEqual, index, deadline);
            self.builder.ins().brif(expired, slow, &[], resume, &[]);
        } else if let Some(cache) = cache {
            let before = self.builder.use_var(cache.remaining);
            let expired = self
                .builder
                .ins()
                .icmp_imm_s(IntCC::SignedLessThanOrEqual, before, 1);
            let charge_slow = self.builder.create_block();
            let charge_fast = self.builder.create_block();
            self.builder.set_cold_block(charge_slow);
            self.builder
                .ins()
                .brif(expired, charge_slow, &[], charge_fast, &[]);
            self.builder.switch_to_block(charge_slow);
            let left = self.builder.ins().iadd_imm_s(before, -1);
            self.builder.def_var(cache.remaining, left);
            self.builder.ins().jump(slow, &[]);
            self.builder.switch_to_block(charge_fast);
            let left = self.builder.ins().iadd_imm_s(before, -1);
            self.builder.def_var(cache.remaining, left);
            self.builder.ins().jump(resume, &[]);
            self.builder.seal_block(charge_slow);
            self.builder.seal_block(charge_fast);
        } else {
            let left = self.builder.ins().load(types::I32, flags, countdown, 0);
            let left = self.builder.ins().iadd_imm_s(left, -1);
            self.builder.ins().store(flags, left, countdown, 0);
            let expired = self
                .builder
                .ins()
                .icmp_imm_s(IntCC::SignedLessThanOrEqual, left, 0);
            self.builder.ins().brif(expired, slow, &[], resume, &[]);
        }
        if shared_slow.is_none() {
            self.builder.switch_to_block(slow);
            self.builder.seal_block(slow);
            self.emit_sync_poll_call(spare, cache, stop);
            self.builder
                .set_cold_block(self.builder.current_block().expect("poll continuation"));
            self.builder.ins().jump(refresh.unwrap_or(resume), &[]);
        }
        self.builder.switch_to_block(resume);
        self.builder.seal_block(resume);
    }

    pub(super) fn emit_sync_poll_call(
        &mut self,
        spare: Option<(Value, StackSlot)>,
        cache: Option<LoopPoll>,
        stop: Value,
    ) {
        let flags = MemFlagsData::trusted();
        let outer_cache = self.reuse.loop_poll;
        if let Some(cache) = cache.filter(|c| c.induction.is_some()) {
            // The backedge advanced the index once. A GC stop occurs before
            // charging this poll, whereas expiry occurs after charging it.
            let left = self.loop_poll_remaining(cache);
            let stopped = self.builder.ins().icmp_imm_s(IntCC::NotEqual, stop, 0);
            let stopped = self.builder.ins().uextend(types::I64, stopped);
            let left = self.builder.ins().iadd(left, stopped);
            self.builder.ins().istore32(flags, left, cache.pointer, 0);
            self.reuse.loop_poll = None;
        }
        let outer_preserving =
            std::mem::replace(&mut self.reuse.preserving_loop_poll, spare.is_some());
        let cancelled = self.emit_value_runtime_call(rt::willow_sync_safepoint, &[]);
        self.reuse.preserving_loop_poll = outer_preserving;
        self.emit_sync_cancel_branch(cancelled);
        self.reuse.loop_poll = outer_cache;
        if let Some((_, spare)) = spare {
            // The runtime refills a task stack's counter; the spare is
            // unused there, so rearming it unconditionally is harmless.
            let full = self.builder.ins().iconst(types::I32, i64::from(i32::MAX));
            self.stack_store(full, spare);
        }
        if let Some(cache) = cache {
            self.reload_loop_poll(cache);
        }
    }

    pub(super) fn reload_loop_poll(&mut self, cache: LoopPoll) {
        let left = self
            .builder
            .ins()
            .load(types::I32, MemFlagsData::trusted(), cache.pointer, 0);
        self.builder.def_var(cache.remaining, left);
        if let Some((index, deadline)) = cache.induction {
            let index = self.builder.use_var(index);
            let left = self.builder.ins().sextend(types::I64, left);
            let end = self.builder.ins().iadd(index, left);
            self.builder.def_var(deadline, end);
        }
    }

    fn loop_poll_remaining(&mut self, cache: LoopPoll) -> Value {
        if let Some((index, deadline)) = cache.induction {
            let index = self.builder.use_var(index);
            let deadline = self.builder.use_var(deadline);
            self.builder.ins().isub(deadline, index)
        } else {
            self.builder.use_var(cache.remaining)
        }
    }

    pub(super) fn publish_loop_poll(&mut self, cache: LoopPoll) {
        let left = self.loop_poll_remaining(cache);
        if cache.induction.is_some() {
            // Narrow at the memory operation, keeping the shared i64 deadline
            // live instead of reconstructing it from its original operands.
            self.builder
                .ins()
                .istore32(MemFlagsData::trusted(), left, cache.pointer, 0);
        } else {
            self.builder
                .ins()
                .store(MemFlagsData::trusted(), left, cache.pointer, 0);
        }
    }

    pub(super) fn emit_sync_cancel_check(&mut self) {
        if self.cleanup.emitting_sync_cancel_cleanup {
            return;
        }
        // The same epoch cache used by the runtime proves no request has
        // arrived since its last state lookup. Read it after the callee: that
        // call may suspend, cancel, or drive a nested scheduler. The context
        // address is task-owned and remains valid across worker migration.
        let ptr_ty = reference_type(self.module.target_config());
        let context = self.builder.ins().get_pinned_reg(ptr_ty);
        let source = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            context,
            willow_abi::generated_context::CANCEL_EPOCH_SOURCE_OFFSET,
        );
        let observed = self.builder.ins().load(
            types::I64,
            MemFlagsData::trusted(),
            context,
            willow_abi::generated_context::CANCEL_EPOCH_OFFSET,
        );
        let current = self
            .builder
            .ins()
            .atomic_load(types::I64, MemFlagsData::trusted(), source);
        let changed = self.builder.ins().icmp(IntCC::NotEqual, current, observed);
        let check = self.builder.create_block();
        self.builder.set_cold_block(check);
        let resume = self.builder.create_block();
        self.builder.ins().brif(changed, check, &[], resume, &[]);
        self.builder.switch_to_block(check);
        self.builder.seal_block(check);
        let reason = self.emit_value_runtime_call(rt::willow_unwind_reason, &[]);
        // Cancellation remains sticky even if a cleanup panic was recovered.
        // Panic propagation still compares depth, so an outer panic does not
        // abort a harmless helper called from a defer.
        let cancelled = self
            .builder
            .ins()
            .band_imm_s(reason, i64::from(willow_abi::unwind_reason::CANCEL));
        self.emit_sync_cancel_branch(cancelled);
        self.builder.ins().jump(resume, &[]);
        self.builder.switch_to_block(resume);
        self.builder.seal_block(resume);
    }

    fn emit_sync_cancel_branch(&mut self, cancelled: cranelift_codegen::ir::Value) {
        if self.cleanup.emitting_sync_cancel_cleanup {
            return;
        }
        // Poll-shaped entries can resume in the middle of a cleanup, so only
        // ordinary synchronous functions share this terminal path.
        let guarded = !self.cleanup.defer_stack.unguarded;
        let key = (self.suspension.async_frame.is_none()
            && self.suspension.coop_frame.is_none()
            && self.cleanup.panic_return_block.is_some())
        .then(|| SyncCancelCleanupKey {
            return_target: self.cleanup.panic_return_block,
            defers: self.cleanup.defer_stack.identity,
            consumed: if guarded {
                0
            } else {
                self.cleanup.sync_cancel_defer_context
            },
            // A lexical cleanup block identifies its entire enclosing chain.
            panic_target: self.cleanup.panic_scopes.last().map(|scope| scope.cleanup),
            roots: self.roots.gc_root_count,
            panic_depth: self.cleanup.panic_defer_codegen_depth,
            recover_depth: self.cleanup.recover_eligible_depth,
            call_depth: self.diagnostics.callstack_frame_depth,
            reference_depth: self.diagnostics.lir_reference_scopes.len(),
            native_active: self.cleanup.sync_native_active.is_some(),
        });
        let resume = self.builder.create_block();
        let active_arg = self.cleanup.sync_native_active.map(Into::into);
        let args = active_arg.as_slice();
        if let Some(unwind) = key
            .as_ref()
            .and_then(|key| self.cleanup.sync_cancel_cleanups.get(key))
        {
            self.builder
                .ins()
                .brif(cancelled, *unwind, args, resume, &[]);
            self.builder.switch_to_block(resume);
            self.builder.seal_block(resume);
            return;
        }
        let unwind = self.builder.create_block();
        self.builder.set_cold_block(unwind);
        let active_before = self.cleanup.sync_native_active;
        if key.is_some() {
            if let Some(active) = active_before {
                self.builder
                    .append_block_param(unwind, self.builder.func.dfg.value_type(active));
            }
            self.builder
                .ins()
                .brif(cancelled, unwind, args, resume, &[]);
        } else {
            self.builder.ins().brif(cancelled, unwind, &[], resume, &[]);
        }
        self.builder.switch_to_block(unwind);
        if let Some(key) = key {
            // Seal with the function, after every equivalent edge is emitted.
            self.cleanup.sync_cancel_cleanups.insert(key, unwind);
            if active_before.is_some() {
                self.cleanup.sync_native_active = Some(self.builder.block_params(unwind)[0]);
            }
        } else {
            self.builder.seal_block(unwind);
        }
        let roots_before = self.roots.gc_root_count;
        let defer_depth_before = self.cleanup.panic_defer_codegen_depth;
        let eligible_depth_before = self.cleanup.recover_eligible_depth;
        let callstack_depth_before = self.diagnostics.callstack_frame_depth;
        let prepared_frames_before = std::mem::take(&mut self.diagnostics.lir_call_frames);
        let reference_scopes_before = std::mem::take(&mut self.diagnostics.lir_reference_scopes);
        for _ in 0..defer_depth_before {
            self.emit_void_runtime_call(rt::willow_panic_leave_defer, &[]);
        }
        for _ in 0..callstack_depth_before {
            self.emit_callstack_pop();
        }
        for _ in 0..reference_scopes_before.len() {
            self.emit_debug_reference_call_clear();
        }
        self.cleanup.panic_defer_codegen_depth = 0;
        self.cleanup.recover_eligible_depth = 0;
        self.cleanup.emitting_sync_cancel_cleanup = true;
        self.emit_void_runtime_call(rt::willow_sync_cleanup_enter, &[]);
        if self.suspension.coop_frame.is_some() {
            // The runtime invokes this poll's collected cleanup entry, whose
            // frame flags cover every registration on the actual runtime path.
            self.emit_void_runtime_call(rt::willow_sync_poll_cancel_cleanup, &[]);
            self.emit_void_runtime_call(rt::willow_sync_cleanup_leave, &[]);
            // Cancellation abandons this poll rather than resuming at a LIR
            // suspension point. Constructor/call temporaries can still be
            // rooted here; pop them together with lexical binding roots.
            self.emit_pop_roots_n(self.roots.gc_root_count);
            // Cleanup can raise a panic even while cancellation is sticky.
            // Publish that outcome before the scheduler wakes any awaiter.
            let active = self.emit_value_runtime_call(rt::willow_panic_active, &[]);
            let ready = self.builder.ins().iconst(types::I32, 1);
            let panicked = self.builder.ins().iconst(types::I32, COOP_POLL_PANICKED);
            let outcome = self.builder.ins().select(active, panicked, ready);
            self.builder.ins().return_(&[outcome]);
        } else if let Some(return_block) = self.cleanup.panic_return_block {
            // Guarded lexical sites clear their flag before calling user code.
            // A shared cancellation body must include every site: its first
            // caller may already have consumed a different prefix than later
            // callers. Runtime flags select precisely the remaining actions.
            let unavailable =
                guarded.then(|| std::mem::take(&mut self.cleanup.unavailable_defer_ids));
            if guarded {
                self.emit_shared_cancel_suffix(return_block);
            } else {
                self.emit_flush_defers_from(0);
            }
            if let Some(unavailable) = unavailable {
                self.cleanup.unavailable_defer_ids = unavailable;
            }
            if !self.locals.terminated {
                self.emit_void_runtime_call(rt::willow_sync_cleanup_leave, &[]);
                self.builder.ins().jump(return_block, &[]);
            }
        } else {
            // Compiler-owned init/cleanup entries cannot originate a native
            // task safepoint. They only execute under their caller's cleanup.
            self.emit_void_runtime_call(rt::willow_sync_cleanup_leave, &[]);
            self.builder.ins().jump(resume, &[]);
        }
        self.cleanup.emitting_sync_cancel_cleanup = false;
        self.roots.gc_root_count = roots_before;
        self.cleanup.panic_defer_codegen_depth = defer_depth_before;
        self.cleanup.recover_eligible_depth = eligible_depth_before;
        self.diagnostics.callstack_frame_depth = callstack_depth_before;
        self.diagnostics.lir_call_frames = prepared_frames_before;
        self.diagnostics.lir_reference_scopes = reference_scopes_before;
        self.cleanup.sync_native_active = active_before;
        self.builder.switch_to_block(resume);
        self.builder.seal_block(resume);
        self.locals.terminated = false;
    }

    /// Cancellation shares lexical suffixes across both source exits and
    /// cleanup calls. Registration flags select the still-live actions.
    fn emit_shared_cancel_suffix(&mut self, return_block: cranelift_codegen::ir::Block) {
        let stack = self.cleanup.defer_stack.clone();
        let panic = self.cleanup.panic_scopes.clone();
        let locks = self.cleanup.lock_scopes.clone();
        let active = self.cleanup.sync_native_active.take();
        loop {
            let key = (
                self.cleanup.defer_stack.identity,
                self.roots.gc_root_count,
                self.cleanup.panic_scopes.last().map(|scope| scope.cleanup),
                return_block,
            );
            if let Some(&entry) = self.cleanup.sync_cancel_suffixes.get(&key) {
                self.builder.ins().jump(entry, &[]);
                break;
            }
            let entry = self.builder.create_block();
            self.cleanup.sync_cancel_suffixes.insert(key, entry);
            self.builder.ins().jump(entry, &[]);
            self.builder.switch_to_block(entry);
            if self.cleanup.defer_stack.len() == 0 {
                self.emit_void_runtime_call(rt::willow_sync_cleanup_leave, &[]);
                self.builder.ins().jump(return_block, &[]);
                break;
            }
            let depth = self.cleanup.defer_stack.len() - 1;
            self.emit_flush_defers_from(depth);
            if self.locals.terminated {
                break;
            }
            self.pop_cleanup_scope();
        }
        self.cleanup.defer_stack = stack;
        self.cleanup.panic_scopes = panic;
        self.cleanup.lock_scopes = locks;
        self.cleanup.sync_native_active = active;
        self.locals.terminated = true;
    }

    /// Branch an already-raised synchronous language panic to the nearest
    /// shared lexical cleanup. The cleanup flags, rather than duplicated AST,
    /// decide which registrations were active at this exact panic site.
    pub(super) fn emit_sync_panic_unwind(&mut self) {
        if self.cleanup.emitting_sync_cancel_cleanup {
            // A panic exits the cancellation cleanup path before its normal
            // epilogue. Balance suppression even if a defer later recovers it.
            self.emit_void_runtime_call(rt::willow_sync_cleanup_leave, &[]);
        }
        let codegen_depth_before = self.cleanup.panic_defer_codegen_depth;
        let eligible_depth_before = self.cleanup.recover_eligible_depth;
        let callstack_depth_before = self.diagnostics.callstack_frame_depth;
        for _ in 0..codegen_depth_before {
            self.emit_void_runtime_call(rt::willow_panic_leave_defer, &[]);
        }
        // The raise-time diagnostic already owns a snapshot. Balance every
        // caller-owned debug frame before recovery can resume normal code.
        for _ in 0..callstack_depth_before {
            self.emit_callstack_pop();
        }
        for _ in 0..self.diagnostics.lir_reference_scopes.len() {
            self.emit_debug_reference_call_clear();
        }
        self.cleanup.panic_defer_codegen_depth = 0;
        self.cleanup.recover_eligible_depth = 0;
        if let Some(scope) = self.cleanup.panic_scopes.last() {
            self.builder.ins().jump(scope.cleanup, &[]);
        } else if let Some(panic_return) = self.cleanup.panic_return_block {
            self.builder.ins().jump(panic_return, &[]);
        } else {
            if self.suspension.coop_frame.is_some() {
                self.emit_unhandled_panic_exit();
            } else {
                if self.roots.gc_root_count > 0 {
                    self.emit_pop_roots_n(self.roots.gc_root_count);
                }
                self.emit_unhandled_panic_exit();
            }
        }
        self.cleanup.panic_defer_codegen_depth = codegen_depth_before;
        self.cleanup.recover_eligible_depth = eligible_depth_before;
        self.diagnostics.callstack_frame_depth = callstack_depth_before;
        self.locals.terminated = true;
    }

    /// Emit one shared panic cleanup block for a defer-owning lexical scope.
    /// Synchronous scopes use stack flags; cooperative async scopes use frame
    /// flags. Both consume a registration before user cleanup, so a nested
    /// panic cannot run the same action twice.
    pub(super) fn emit_shared_panic_cleanup(&mut self, scope: &super::PanicScope) {
        let vars_before = self.locals.vars.clone();
        // Every incoming panic edge already removed the function-owned frames.
        // Cleanup calls therefore start with an empty native debug stack suffix.
        let prepared_frames_before = std::mem::take(&mut self.diagnostics.lir_call_frames);
        let reference_scopes_before = std::mem::take(&mut self.diagnostics.lir_reference_scopes);
        let callstack_depth_before =
            std::mem::replace(&mut self.diagnostics.callstack_frame_depth, 0);
        let roots_before = self.roots.gc_root_count;
        let coop_active_before = self
            .roots
            .coop_shadow_roots
            .as_ref()
            .map(|roots| roots.active.clone());
        let unavailable_before = self.cleanup.unavailable_defer_ids.clone();
        let codegen_depth_before = self.cleanup.panic_defer_codegen_depth;
        let eligible_depth_before = self.cleanup.recover_eligible_depth;

        self.builder.switch_to_block(scope.cleanup);
        self.locals.terminated = false;
        // Every incoming unwind removed this function's active panic-defer
        // suffix. Enclosing deferred actions are suspended, not installed,
        // until a recovered edge resumes them.
        self.cleanup.panic_defer_codegen_depth = 0;
        if let Some(depth) = scope.coop_root_depth_at_entry {
            // A panic can leave expression or deferred-region roots above the
            // enclosing poll's lexical roots. Cleanup may itself suspend; its
            // resume trampoline only restores the lexical prefix. Remove the
            // abandoned suffix before invoking cleanup so a poll return cannot
            // leave pointers into its dead native frame on the worker stack.
            let RootDepth::Value(base) = scope.root_depth_at_entry else {
                unreachable!("cooperative scope uses the poll-entry root depth")
            };
            let current = self.emit_value_runtime_call(rt::willow_root_depth, &[]);
            let offset = self.builder.ins().iconst(types::I32, depth as i64);
            let target = self.builder.ins().iadd(base, offset);
            let count = self.builder.ins().isub(current, target);
            self.emit_void_runtime_call(rt::willow_pop_roots, &[count]);
            self.roots.gc_root_count = depth;
            self.roots
                .coop_shadow_roots
                .as_mut()
                .expect("cooperative panic scope requires a root tracker")
                .active
                .truncate(depth);
        }
        let cleanup_reservation = self.begin_cleanup_root_reservation();
        use crate::ir::lowered::cleanup::{PanicInstruction as I, PanicTerminator as T};
        let program = &scope.program;
        let mut blocks = vec![scope.cleanup];
        blocks.extend((1..program.blocks.len()).map(|_| self.builder.create_block()));
        let scope_can_recover = program.blocks.iter().flat_map(|block| &block.instructions)
            .any(|instruction| matches!(instruction, I::Invoke(id) if scope.entries[id].recovery_capable));
        for (index, block) in program.blocks.iter().enumerate() {
            if index > 0 {
                self.builder.switch_to_block(blocks[index]);
            }
            self.locals.terminated = false;
            self.cleanup.panic_defer_codegen_depth = 0;
            self.cleanup.recover_eligible_depth = eligible_depth_before;
            for instruction in &block.instructions {
                match instruction {
                    I::Consume(id) => {
                        let entry = &scope.entries[id];
                        let zero = self.builder.ins().iconst(types::I64, 0);
                        if let Some(slot) = entry.sync_flag_slot {
                            self.stack_store(zero, slot);
                        } else {
                            let frame = self.suspension.coop_frame.expect("poll cleanup frame");
                            self.builder.ins().store(
                                MemFlagsData::new(),
                                zero,
                                frame,
                                entry.flag_offset.expect("poll cleanup flag"),
                            );
                        }
                    }
                    I::Invoke(id) => {
                        let entry = &scope.entries[id];
                        self.locals.vars = (*entry.vars_at_registration).clone();
                        self.emit_void_runtime_call(rt::willow_panic_enter_defer, &[]);
                        self.cleanup.panic_defer_codegen_depth = 1;
                        self.cleanup.recover_eligible_depth =
                            eligible_depth_before + usize::from(entry.recovery_capable);
                        self.emit_deferred_action(&entry.action, entry.flag_offset);
                        if !self.locals.terminated {
                            self.emit_void_runtime_call(rt::willow_panic_leave_defer, &[]);
                        }
                        self.cleanup.panic_defer_codegen_depth = 0;
                        self.cleanup.recover_eligible_depth = eligible_depth_before;
                        self.locals.vars = vars_before.clone();
                    }
                    I::ReleaseLock(_) => self.emit_lock_release_at_depth(scope.defer_depth),
                    I::RestoreRoots(_) => {
                        let current = self.emit_value_runtime_call(rt::willow_root_depth, &[]);
                        let base = match scope.root_depth_at_entry {
                            RootDepth::Value(value) => value,
                            RootDepth::Variable(var) => self.builder.use_var(var),
                        };
                        let target = if let Some(depth) = scope.coop_root_depth_at_entry {
                            let depth = self.builder.ins().iconst(types::I32, depth as i64);
                            self.builder.ins().iadd(base, depth)
                        } else {
                            base
                        };
                        let count = self.builder.ins().isub(current, target);
                        self.emit_void_runtime_call(rt::willow_pop_roots, &[count]);
                        self.locals.vars = (*scope.vars_before).clone();
                        if let Some(depth) = scope.coop_root_depth_at_entry {
                            self.roots.gc_root_count = depth;
                            self.roots
                                .coop_shadow_roots
                                .as_mut()
                                .expect("poll root tracker")
                                .active
                                .truncate(depth);
                        }
                    }
                }
                if self.locals.terminated {
                    break;
                }
            }
            if self.locals.terminated {
                continue;
            }
            match block.terminator {
                T::IfRegistered { site, run, next } => {
                    let entry = &scope.entries[&site];
                    let flag = if let Some(slot) = entry.sync_flag_slot {
                        self.stack_load(types::I64, slot)
                    } else {
                        let frame = self.suspension.coop_frame.expect("poll cleanup frame");
                        self.builder.ins().load(
                            types::I64,
                            MemFlagsData::new(),
                            frame,
                            entry.flag_offset.expect("poll cleanup flag"),
                        )
                    };
                    let registered = self.builder.ins().icmp_imm_u(IntCC::NotEqual, flag, 0);
                    self.builder
                        .ins()
                        .brif(registered, blocks[run], &[], blocks[next], &[]);
                }
                T::Jump(next) => {
                    self.builder.ins().jump(blocks[next], &[]);
                }
                T::Dispatch { recovery, .. } => {
                    if recovery.is_some() && scope_can_recover {
                        let active = self.emit_value_runtime_call(rt::willow_panic_active, &[]);
                        let propagate = self.builder.create_block();
                        let recovered = self.builder.create_block();
                        self.builder
                            .ins()
                            .brif(active, propagate, &[], recovered, &[]);
                        self.builder.switch_to_block(recovered);
                        self.builder.seal_block(recovered);
                        for (_, span) in &scope.call_frames_at_entry {
                            self.emit_callstack_reserve(*span);
                        }
                        self.diagnostics.lir_reference_scopes =
                            scope.reference_scopes_at_entry.clone();
                        self.emit_replay_reference_scopes();
                        for _ in 0..codegen_depth_before {
                            self.emit_void_runtime_call(rt::willow_panic_enter_defer, &[]);
                        }
                        self.builder.ins().jump(scope.resume, &[]);
                        self.diagnostics.callstack_frame_depth = 0;
                        self.diagnostics.lir_reference_scopes.clear();
                        self.cleanup.panic_recovery_targets.insert(scope.resume);
                        self.builder.switch_to_block(propagate);
                        self.builder.seal_block(propagate);
                    }
                    if let Some(parent) = scope.parent_cleanup {
                        self.builder.ins().jump(parent, &[]);
                    } else if let Some(panic_return) = self.cleanup.panic_return_block {
                        self.builder.ins().jump(panic_return, &[]);
                    } else {
                        self.emit_unhandled_panic_exit();
                    }
                }
            }
        }
        for block in blocks.into_iter().skip(1) {
            self.builder.seal_block(block);
        }

        self.finish_cleanup_root_reservation(cleanup_reservation);
        self.diagnostics.lir_call_frames = prepared_frames_before;
        self.diagnostics.lir_reference_scopes = reference_scopes_before;
        self.diagnostics.callstack_frame_depth = callstack_depth_before;
        self.locals.vars = vars_before;
        self.roots.gc_root_count = roots_before;
        self.cleanup.unavailable_defer_ids = unavailable_before;
        self.cleanup.panic_defer_codegen_depth = codegen_depth_before;
        self.cleanup.recover_eligible_depth = eligible_depth_before;
        if let (Some(active), Some(roots)) =
            (coop_active_before, self.roots.coop_shadow_roots.as_mut())
        {
            roots.active = active;
        }
        self.locals.terminated = true;
    }

    /// Leave the generated Willow boundary while preserving the active panic.
    /// Cooperative polls publish the Panicked outcome to the scheduler first;
    /// synchronous native boundaries report and abort here.
    fn emit_unhandled_panic_exit(&mut self) {
        if self.suspension.coop_frame.is_some() {
            // Unlike an ordinary suspension boundary, an unhandled panic can
            // be observed immediately after a call while expression
            // temporaries are still rooted.  The native poll frame is being
            // abandoned, so remove every root registered on this CFG path;
            // requiring all of them to be tracked lexical bindings would
            // reject otherwise-valid allocating expressions.
            if self.roots.gc_root_count > 0 {
                self.emit_pop_roots_n(self.roots.gc_root_count);
            }
            let panicked = self.builder.ins().iconst(types::I32, COOP_POLL_PANICKED);
            self.builder.ins().return_(&[panicked]);
        } else {
            self.emit_void_runtime_call(rt::willow_panic_finish_unhandled, &[]);
            self.builder.ins().trap(TrapCode::unwrap_user(1));
        }
    }

    pub(super) fn emit_void_runtime_call(
        &mut self,
        name: &str,
        args: &[cranelift_codegen::ir::Value],
    ) {
        if name == rt::willow_pop_roots && self.roots.root_reservation.is_some() {
            if *crate::diagnostic_settings::PANIC_DEPTH_LOAD_LOG {
                eprintln!("[inline-root-pop]");
            }
            let ty = reference_type(self.module.target_config());
            super::emit::emit_root_pop(self.builder, ty, args[0]);
            return;
        }
        assert!(
            self.emit_runtime_call_with_cleanup(name, args, |_| {})
                .is_none(),
            "runtime call `{name}` unexpectedly returned a value"
        );
    }

    pub(super) fn emit_value_runtime_call(
        &mut self,
        name: &str,
        args: &[cranelift_codegen::ir::Value],
    ) -> cranelift_codegen::ir::Value {
        if name == rt::willow_root_depth && self.roots.root_reservation.is_some() {
            if *crate::diagnostic_settings::PANIC_DEPTH_LOAD_LOG {
                eprintln!("[inline-root-depth]");
            }
            let ty = reference_type(self.module.target_config());
            let context = self.builder.ins().get_pinned_reg(ty);
            let top = self.builder.ins().load(
                ty,
                MemFlagsData::trusted(),
                context,
                willow_abi::generated_context::ROOT_TOP_OFFSET,
            );
            return self.builder.ins().ireduce(types::I32, top);
        }
        // These ABI queries are compiler intrinsics: the stable execution
        // context points at the Arc-owned atomic, never at worker TLS. Keep
        // the load atomic (also on AArch64) and preserve i32 saturation.
        if name == rt::willow_panic_depth || name == rt::willow_panic_active {
            let ptr_ty = reference_type(self.module.target_config());
            let depth = super::emit::emit_panic_depth(self.builder, ptr_ty);
            if name == rt::willow_panic_active {
                let active = self.builder.ins().icmp_imm_u(IntCC::NotEqual, depth, 0);
                return self.builder.ins().uextend(types::I32, active);
            }
            return depth;
        }
        self.emit_runtime_call_with_cleanup(name, args, |_| {})
            .unwrap_or_else(|| panic!("runtime call `{name}` unexpectedly returned void"))
    }

    /// Emit one runtime ABI call. Recoverable-panic propagation is selected
    /// automatically from the symbol's ABI metadata; callers cannot obtain a
    /// neutral return value from a `MAY_PANIC` helper without first branching
    /// on the runtime panic depth.
    ///
    /// `after_call` runs after the raw call and result capture but before the
    /// panic branch. It exists for transient GC roots whose compile-time and
    /// runtime depths must be balanced on both the normal and unwind paths.
    pub(super) fn emit_runtime_call_with_cleanup<F>(
        &mut self,
        name: &str,
        args: &[cranelift_codegen::ir::Value],
        after_call: F,
    ) -> Option<cranelift_codegen::ir::Value>
    where
        F: FnOnce(&mut Self),
    {
        self.emit_runtime_call_late_args(name, |_| args.to_vec(), after_call)
    }

    /// [`Self::emit_runtime_call_with_cleanup`] with arguments produced right
    /// before the call itself, after any panic-depth snapshot. A cold caller
    /// reloads spilled operands here so they are not live across that
    /// snapshot call.
    pub(super) fn emit_runtime_call_late_args<A, F>(
        &mut self,
        name: &str,
        args: A,
        after_call: F,
    ) -> Option<cranelift_codegen::ir::Value>
    where
        A: FnOnce(&mut Self) -> Vec<cranelift_codegen::ir::Value>,
        F: FnOnce(&mut Self),
    {
        if let Some(cache) = self.reuse.loop_poll {
            self.publish_loop_poll(cache);
        }
        let symbol = crate::backend::abi::runtime_symbol(name)
            .unwrap_or_else(|| panic!("runtime call `{name}` is missing from the ABI schema"));
        let effects = symbol.effects();
        let may_panic = effects.contains(crate::backend::abi::RuntimeEffects::MAY_PANIC);
        let no_preempt = effects.contains(crate::backend::abi::RuntimeEffects::NO_PREEMPT_REGION);
        let panic_depth = if may_panic {
            Some(self.emit_pre_call_panic_depth(false))
        } else {
            None
        };

        // Runtime ABI metadata is the source of truth for transitions that
        // require a generated-code guard. Helpers that already own a
        // runtime-side NoPreemptGuard intentionally omit this effect, avoiding
        // a second enter/leave pair on their hot paths.
        if no_preempt {
            self.emit_void_runtime_call(rt::willow_preempt_enter_no_preempt, &[]);
        }

        // Deliberately bypass `func_id`: that ordinary lookup rejects
        // `MAY_PANIC` symbols so the raw id is available only inside this
        // metadata-driven call path.
        let fid = *self
            .func_ids
            .get(name)
            .unwrap_or_else(|| panic!("backend: undeclared runtime symbol `{name}`"));
        let fref = self.module.declare_func_in_func(fid, self.builder.func);
        let args = args(self);
        // NONE does not mean stack-free: safepoints and cleanup still enter
        // Rust. Restore the executing caller after any preceding user call,
        // including late argument evaluation. A proven runtime-only body keeps
        // its entry marker throughout, so it needs no duplicate publication.
        // MAY_PANIC already publishes via
        // its pre-call bracket. Never recursively instrument the marker itself.
        if !may_panic
            && name != rt::willow_stack_helper_set
            && !self.diagnostics.stack_helper_established
        {
            self.emit_stack_helper();
        }
        let result = if name == rt::willow_sync_safepoint
            && self.reuse.preserving_loop_poll
            && self.diagnostics.build_mode == BuildMode::Release
        {
            let adapter = self
                .module
                .preserving_poll(fid)
                .expect("poll adapter declaration");
            let adapter = self.module.declare_func_in_func(adapter, self.builder.func);
            self.builder.ins().call(adapter, &[]);
            let ptr = reference_type(self.module.target_config());
            let context = self.builder.ins().get_pinned_reg(ptr);
            Some(self.builder.ins().load(
                types::I32,
                MemFlagsData::trusted(),
                context,
                willow_abi::generated_context::SYNC_RESULT_OFFSET,
            ))
        } else if matches!(name, rt::willow_array_new_literal | rt::willow_array_push) {
            self.emit_preserving_runtime_call(fid, &args)
        } else {
            let call = self.builder.ins().call(fref, &args);
            assert!(
                self.builder.inst_results(call).len() <= 1,
                "runtime call `{name}` returned more than one ABI value"
            );
            self.builder.inst_results(call).first().copied()
        };

        // Restore the quantum state before both normal continuation and the
        // generated recoverable-panic branch.
        if no_preempt {
            self.emit_void_runtime_call(rt::willow_preempt_leave_no_preempt, &[]);
        }

        if let Some(cache) = self.reuse.loop_poll {
            self.reload_loop_poll(cache);
        }
        after_call(self);
        if may_panic {
            self.emit_post_willow_call_panic_check(panic_depth);
        }
        result
    }

    /// Snapshot active panic depth before a participating Willow call. During
    /// panic-defer execution the depth may already be non-zero.
    pub(super) fn emit_pre_willow_call_panic_depth(&mut self) -> cranelift_codegen::ir::Value {
        self.emit_pre_call_panic_depth(true)
    }

    /// [`Self::emit_pre_willow_call_panic_depth`] for either a Willow call
    /// (`enters_willow`) or a raising runtime call.
    fn emit_pre_call_panic_depth(&mut self, enters_willow: bool) -> cranelift_codegen::ir::Value {
        let reusable = self
            .cleanup
            .panic_depth_snapshot
            .and_then(|(block, depth)| {
                (self.builder.current_block() == Some(block)
                    && willow_abi::settings::panic_snapshot_reuse()
                    && self
                        .builder
                        .func
                        .layout
                        .block_insts(block)
                        .all(|inst| !self.builder.func.dfg.insts[inst].opcode().is_call()))
                .then_some(depth)
            });
        // Publishing diagnostic location cannot mutate panic depth. Query the
        // proof before emitting this marker so debug metadata is not itself
        // an artificial invalidation at this call's snapshot point.
        self.emit_fault_site_for(enters_willow);
        reusable.unwrap_or_else(|| self.emit_value_runtime_call(rt::willow_panic_depth, &[]))
    }

    /// Publish a synchronous helper in every build mode, independently of
    /// recoverable-panic effects and debug source-location policy.
    pub(super) fn emit_stack_helper(&mut self) {
        // Overflow names are independent of debug/panic source locations.
        // Publish before a potentially stack-consuming call, including release
        // synchronous code. The handler consumes only static bytes.
        if !self.diagnostics.diagnostic_async && !self.diagnostics.diagnostic_function.is_empty() {
            // Publish one immutable {bytes, length} descriptor atomically. The
            // context follows the native task across worker migration.
            let global = if let Some(global) = self.diagnostics.overflow_helper_literal {
                global
            } else {
                let bytes = self.string_literals[&self.diagnostics.diagnostic_function].bytes;
                let data = self
                    .module
                    .declare_anonymous_data(false, false)
                    .expect("anonymous data declarations have unique local identities");
                let mut desc = DataDescription::new();
                let mut contents = vec![0; willow_abi::generated_context::HELPER_DESCRIPTOR_SIZE];
                contents[willow_abi::generated_context::HELPER_LENGTH_OFFSET..].copy_from_slice(
                    &(self.diagnostics.diagnostic_function.len() as u64).to_ne_bytes(),
                );
                desc.define(contents.into_boxed_slice());
                desc.set_align(8);
                let reference = self.module.declare_data_in_data(bytes, &mut desc);
                desc.write_data_addr(0, reference, 0);
                self.module
                    .define_data(data, &desc)
                    .expect("the fresh helper descriptor is valid and defined only once");
                let global = self.module.declare_data_in_func(data, self.builder.func);
                self.diagnostics.overflow_helper_literal = Some(global);
                global
            };
            let ptr_ty = reference_type(self.module.target_config());
            let pointer = self.builder.ins().symbol_value(ptr_ty, global);
            let context = self.builder.ins().get_pinned_reg(ptr_ty);
            self.builder.ins().store(
                MemFlagsData::trusted(),
                pointer,
                context,
                willow_abi::generated_context::HELPER_OFFSET,
            );
        }
    }

    /// Publish the executing function and location before a call that can raise.
    /// Debug builds and `--debug-info` retain synchronous and async locations.
    /// Ordinary release builds publish only the separate overflow name;
    /// the cold panic edge supplies a missing fault location after failure.
    pub(super) fn emit_fault_site(&mut self) {
        self.emit_fault_site_for(false);
    }

    /// [`Self::emit_fault_site`]; `enters_willow` marks a call into generated
    /// code, which publishes its own fault location if it has one.
    fn emit_fault_site_for(&mut self, enters_willow: bool) {
        // Entry and post-call restoration already name this caller. Runtime
        // entry bridges restore names after nested generated callbacks.
        if !enters_willow && !self.diagnostics.stack_helper_established {
            self.emit_stack_helper();
        }
        if self.diagnostics.diagnostic_function.is_empty() || !self.diagnostics.call_trace {
            return;
        }
        let Some(span) = self.diagnostics.fault_site_span else {
            return;
        };
        let file = self.diagnostics.source_file.to_string();
        let Some((file_ptr, file_len)) = self.emit_static_str_bytes(&file) else {
            return;
        };
        let name = self.diagnostics.diagnostic_function.clone();
        let (name_ptr, name_len) = self
            .emit_static_str_bytes(&name)
            .expect("diagnostic function literal declared");
        let line = self.builder.ins().iconst(types::I64, span.line as i64);
        let column = self.builder.ins().iconst(types::I64, span.col as i64);
        let asynchronous = self.builder.ins().iconst(
            types::I32,
            i64::from(self.diagnostics.diagnostic_async)
                | (i64::from(self.diagnostics.call_trace) << 1)
                | (i64::from(enters_willow) << 2),
        );
        self.emit_void_runtime_call(
            rt::willow_trace_site_set,
            &[
                name_ptr,
                name_len,
                file_ptr,
                file_len,
                line,
                column,
                asynchronous,
            ],
        );
    }

    /// Branch away before observing a neutral result only when the callee
    /// added a new panic record.
    pub(super) fn emit_post_willow_call_panic_check(
        &mut self,
        depth_before: Option<cranelift_codegen::ir::Value>,
    ) {
        // The callee's marker must not survive its return, even if there is
        // no panic/cancellation branch on the continuation. Runtime-only bodies
        // also use this panic bracket, but their callees preserve the marker.
        if !self.diagnostics.stack_helper_established {
            self.emit_stack_helper();
        }
        // Cancellation is sticky even through functions whose panic summary
        // is empty, and is intentionally independent of recoverable panics.
        // A task constructor executes no user body and cannot suspend. Leave
        // cancellation pending until its handle/cleanup is registered; the next
        // call, loop poll or scope cleanup observes it. Argument evaluation has
        // already finished outside this publication bracket.
        if !self.suspension.publishing_task {
            self.emit_sync_cancel_check();
        }
        if let Some(depth_before) = depth_before {
            self.emit_panic_depth_check(depth_before);
        }
    }

    /// The panic half of [`Self::emit_post_willow_call_panic_check`]: branch
    /// to the unwind when the depth grew past `depth_before`, and continue in
    /// a fresh block otherwise.
    pub(super) fn emit_panic_depth_check(&mut self, depth_before: cranelift_codegen::ir::Value) {
        let depth_after = self.emit_value_runtime_call(rt::willow_panic_depth, &[]);
        let raised = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedGreaterThan, depth_after, depth_before);
        let panicked = self.builder.create_block();
        // Only a callee that raised takes this edge; the unwind it starts is
        // sunk with it (see `block_layout`).
        self.builder.set_cold_block(panicked);
        let normal = self.builder.create_block();
        self.builder.ins().brif(raised, panicked, &[], normal, &[]);

        self.builder.switch_to_block(panicked);
        self.builder.seal_block(panicked);
        // All normal calls keep the existing depth check. Only the failure
        // edge materializes source metadata, and an inner callee's location
        // takes precedence over this propagation site.
        if !self.diagnostics.call_trace
            && let Some(span) = self.diagnostics.fault_site_span
        {
            let file = self.diagnostics.source_file;
            let literal = *self.diagnostics.fault_file_literal.get_or_insert_with(|| {
                self.string_literals.get(file).map(|literal| {
                    self.module
                        .declare_data_in_func(literal.bytes, self.builder.func)
                })
            });
            if let Some(literal) = literal {
                let ptr_ty = reference_type(self.module.target_config());
                let file_ptr = self.builder.ins().symbol_value(ptr_ty, literal);
                let file_len = self.builder.ins().iconst(types::I64, file.len() as i64);
                let line = self.builder.ins().iconst(types::I64, span.line as i64);
                let column = self.builder.ins().iconst(types::I64, span.col as i64);
                self.emit_void_runtime_call(
                    rt::willow_panic_locate,
                    &[file_ptr, file_len, line, column],
                );
            }
        }
        if self.suspension.coop_frame.is_some() {
            self.emit_sync_panic_unwind();
        } else if self.locals.is_async {
            self.emit_void_runtime_call(rt::willow_panic_finish_unhandled, &[]);
            self.builder.ins().trap(TrapCode::unwrap_user(1));
            self.locals.terminated = true;
        } else {
            self.emit_sync_panic_unwind();
        }

        self.builder.switch_to_block(normal);
        self.builder.seal_block(normal);
        self.locals.terminated = false;
        // Cache the OBSERVED depth, never the entry/expected depth: a callee
        // may recover an existing panic and lower the depth. The observation
        // dominates this new, empty continuation block. Any intervening call
        // (including recover, indirect calls, or context switches) invalidates
        // reuse, as does moving to another control-flow block.
        self.cleanup.panic_depth_snapshot = Some((normal, depth_after));
    }

    /// Raise a user-visible language fault whose message is already a Willow
    /// String, then leave the current expression through the same lexical
    /// panic path as an explicit `panic(...)`.  The message is kept rooted
    /// while source metadata is materialized.
    pub(super) fn emit_language_panic(
        &mut self,
        message: cranelift_codegen::ir::Value,
        span: Option<crate::diagnostics::Span>,
    ) {
        let message_root = self.emit_push_relocatable_root(message);
        let source_file = self.diagnostics.source_file.to_string();
        let file = self.emit_string_literal(&source_file);
        let message = self.emit_reload_root(message_root, message);
        let line = self
            .builder
            .ins()
            .iconst(types::I64, span.map_or(0, |value| value.line) as i64);
        let column = self
            .builder
            .ins()
            .iconst(types::I64, span.map_or(0, |value| value.col) as i64);
        self.emit_runtime_call_with_cleanup(
            rt::willow_panic_raise,
            &[message, file, line, column],
            |this| {
                this.emit_pop_roots_n(1);
                this.roots.gc_root_count -= 1;
            },
        );
        // `willow_panic_raise` must always increase panic depth. Reaching the
        // metadata-generated normal branch is an ABI violation.
        self.builder.ins().trap(TrapCode::unwrap_user(1));
        self.locals.terminated = true;
    }

    /// Materialize the shared abnormal ABI return of a synchronous callee.
    /// Restore the caller's exact root depth, then return a typed neutral value
    /// without consuming or clearing the active panic.
    pub(super) fn emit_panic_return(&mut self, return_ty: &Type, force_void: bool) {
        let Some(block) = self.cleanup.panic_return_block else {
            return;
        };
        self.builder.switch_to_block(block);
        self.builder.seal_block(block);
        if let Some(entry_depth) = self.cleanup.panic_function_root_depth {
            let current_depth = self.emit_value_runtime_call(rt::willow_root_depth, &[]);
            let roots_to_pop = self.builder.ins().isub(current_depth, entry_depth);
            self.emit_void_runtime_call(rt::willow_pop_roots, &[roots_to_pop]);
        }
        if *return_ty == Type::Void || force_void {
            self.builder.ins().return_(&[]);
        } else {
            let zero = match self.clif_type(return_ty) {
                types::F64 => self.builder.ins().f64const(0.0),
                ty => self.emit_zero(ty),
            };
            self.builder.ins().return_(&[zero]);
        }
        self.locals.terminated = true;
    }
}
