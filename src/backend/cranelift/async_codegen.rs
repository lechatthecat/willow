//! Task codegen for the Cranelift backend: task constructors and their
//! native-stack entries, frame layout, and the scheduler-aware `lock`
//! acquisition. `pub(super)` so the main codegen driver can call them.

use crate::ir::lowered::{LirFunction, LirLocalId};
use crate::parser::ast::Modifiers;
use anyhow::{Context, Result};
use cranelift_codegen::ir::{InstBuilder, MemFlagsData, condcodes::IntCC, types};
use cranelift_module::Module;
use willow_abi::runtime_symbols::names as rt;

use super::symbols::{task_body_symbol, task_run_symbol};
use super::*;

/// C-ABI status codes returned by the scheduler-aware lock entry points. Both
/// compiler and runtime derive them from `willow_abi`.
const MUTEX_STATUS_ACQUIRED: i64 = willow_abi::LockAcquireStatus::Acquired as i64;

const MUTEX_STATUS_PENDING: i64 = willow_abi::LockAcquireStatus::Pending as i64;

type LirAsyncLayoutPlan = (AsyncFrameLayout, HashMap<LirLocalId, i32>);
const MUTEX_STATUS_RECURSIVE: i64 = willow_abi::LockAcquireStatus::Recursive as i64;
/// This acquisition's generation is dead; the caller must acquire again.
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "Retain analysis metadata inspected by focused tests"
    )
)]
const MUTEX_STATUS_LOST: i64 = willow_abi::LockAcquireStatus::Lost as i64;
/// The task may not park, so nothing was registered. Only the scheduler can
/// clear this, by running the task's cancellation entry.
const MUTEX_STATUS_CANCELLED: i64 = willow_abi::LockAcquireStatus::Cancelled as i64;
const MUTEX_STATUS_PHASE_ACQUIRE: i64 = willow_abi::LockStatusPhase::Acquire as i64;
const MUTEX_STATUS_PHASE_POLL: i64 = willow_abi::LockStatusPhase::Poll as i64;

impl UnitCodegenContext<'_> {
    fn emit_async_frame_alloc(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        slot_count: i64,
        mask: i64,
        bitmap: &[u64],
    ) -> cranelift_codegen::ir::Value {
        if bitmap.iter().skip(1).any(|word| *word != 0) {
            let alloc = self.func_id(rt::willow_gc_alloc_bitmap);
            let payload_size = willow_abi::async_frame::data_slot_offset(
                slot_count as u32,
                reference_type(self.output.module.target_config()).bytes(),
            ) as i64;
            return super::gc_codegen::emit_bitmap_alloc(
                &mut self.output.module,
                &mut self.output.gc_bitmap_descriptors,
                builder,
                alloc,
                0,
                payload_size,
                bitmap,
            );
        }
        let alloc = self.func_id(rt::willow_async_frame_alloc);
        let alloc = self.output.module.declare_func_in_func(alloc, builder.func);
        let count = builder.ins().iconst(types::I64, slot_count);
        let mask = builder.ins().iconst(types::I64, mask);
        let call = builder.ins().call(alloc, &[count, mask]);
        builder.inst_results(call)[0]
    }

    /// Lay out a task frame: the reserved ABI words (result, task id) and the
    /// call's arguments, expanded to the runtime's physical data slots. The
    /// body runs on the task's native stack, so no other local has a slot.
    /// Returns the layout and each parameter's byte offset.
    fn lir_async_layout(
        &self,
        lir: &LirFunction,
        mut reserved: Vec<AsyncFrameSlot>,
        first_parameter_slot: usize,
    ) -> Result<LirAsyncLayoutPlan> {
        // Metadata records physical words. Expand once, retaining an index for
        // each logical reserved slot so parameter placement stays linear.
        for (index, local) in lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .enumerate()
        {
            if local.storage_kind == crate::ir::lowered::LirStorageKind::ReferenceCell {
                reserved[first_parameter_slot + index].storage_kind = local.storage_kind;
            }
        }
        let mut reserved_indices = Vec::with_capacity(reserved.len());
        let logical_reserved = std::mem::take(&mut reserved);
        let split_result = logical_reserved
            .first()
            .is_some_and(|slot| slot.name == "__result" && self.is_inline_pair(&slot.ty));
        let has_task_id = logical_reserved
            .get(1)
            .is_some_and(|slot| slot.name == "__task_id");
        for (index, slot) in logical_reserved.into_iter().enumerate() {
            if split_result && !has_task_id && index == 1 {
                reserved.push(AsyncFrameSlot::scalar_padding());
                reserved.push(AsyncFrameSlot::scalar_padding());
            }
            reserved_indices.push(reserved.len());
            let pair = slot.storage_kind == crate::ir::lowered::LirStorageKind::ReferenceCell
                || (slot.storage_kind != crate::ir::lowered::LirStorageKind::GcOwner
                    && self.is_inline_pair(&slot.ty));
            reserved.push(slot);
            if split_result && index == 0 {
                // Slot one is fixed by the task ABI. Main has no task-id slot,
                // so reserve it explicitly when its pair result needs slot two.
                continue;
            }
            if split_result && has_task_id && index == 1 {
                reserved.push(AsyncFrameSlot::scalar_padding());
            }
            if pair {
                reserved.push(AsyncFrameSlot::scalar_padding());
            }
        }
        if split_result && reserved.len() == 1 {
            reserved.push(AsyncFrameSlot::scalar_padding());
            reserved.push(AsyncFrameSlot::scalar_padding());
        }
        let mut offsets = HashMap::new();
        for (index, local) in lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .enumerate()
        {
            offsets.insert(
                local.id,
                async_frame_slot_offset(
                    reserved_indices[first_parameter_slot + index],
                    reference_type(self.output.module.target_config()).bytes(),
                ),
            );
        }
        let layout = AsyncFrameLayout::try_new(reserved, &self.enum_infos)?;
        Ok((layout, offsets))
    }
}

impl<'a, 'b> FuncGen<'a, 'b> {
    /// Record the call-site of a task spawn for panic/debug traces:
    /// willow_sched_set_spawn_site(id, file, line).
    pub(super) fn emit_set_spawn_site(
        &mut self,
        task_id: cranelift_codegen::ir::Value,
        line: usize,
    ) {
        if !self.diagnostics.call_trace {
            return;
        }
        let source_file = self.diagnostics.source_file.to_string();
        let file_ptr = self.emit_string_literal(&source_file);
        let line_val = self.builder.ins().iconst(types::I64, line as i64);
        let fid = self.func_id(rt::willow_sched_set_spawn_site);
        let fref = self.module.declare_func_in_func(fid, self.builder.func);
        self.builder
            .ins()
            .call(fref, &[task_id, file_ptr, line_val]);
    }

    /// Emit the acquire/park/poll/owned state machine using the acquisition's
    /// LIR frame offsets.
    ///
    /// Lowering prepares three parts of the acquisition before emission.
    /// The handle was evaluated and stored by the `LirInst::Let` the lowerer
    /// hoisted the target into. The binding is a LIR local whose frame slot is
    /// bound in `vars` for the whole function, so no name is shadowed and none
    /// has to be restored. And the critical section is a separate LIR block,
    /// entered by the `jump` every suspension emits after this returns — which
    /// is why this leaves the builder in `owned_b` with the path still open.
    ///
    /// What it keeps is everything that is not a body: the status chain, the
    /// reentrancy fault, and the park/re-poll edges. The body registers its two
    /// cleanup actions at `EnterDeferScope`, because a suspension split
    /// can put this acquisition in a LATER block than the section it opens, and
    /// both registrations are ordered by emission.
    ///
    /// `offsets` are the section's frame slots in the order
    /// [`crate::ir::lowered::LirLockSlots::locals`] gives them: handle, token,
    /// phase, protected value.
    #[allow(
        clippy::too_many_lines,
        reason = "the acquire/park/re-poll/owned state machine shares frame offsets and join blocks across lock modes; keeping every runtime status edge together makes token ownership and suspension transitions auditable"
    )]
    pub(super) fn emit_lir_lock_acquire(
        &mut self,
        slots: &crate::ir::lowered::LirLockSlots,
        offsets: [i32; 4],
        members: &[super::LockGroupMember],
        header: crate::diagnostics::Span,
        frame: cranelift_codegen::ir::Value,
    ) {
        let mode = slots.mode;
        let value_ty = &slots.value_ty;
        let [handle_offset, token_offset, phase_offset, value_offset] = offsets;
        // I64/F64 output can go straight to the existing 64-bit frame slot:
        // it needs no GC barrier and remains inactive until phase=Held. Narrow
        // scalars keep byte-width conversion (also correct on big-endian targets).
        // Reuse avoids O(number of lock sites) additional native stack slots.
        let fused_scalar = mode == LockMode::Mutex && matches!(value_ty, Type::I64 | Type::F64);
        let (acquire_fn, poll_fn, load_fn, recursive_fn, invalid_fn) = match mode {
            LockMode::Group => (
                rt::willow_lock_group_acquire,
                rt::willow_lock_group_poll,
                rt::willow_lock_group_load,
                rt::willow_async_mutex_recursive_panic,
                rt::willow_async_mutex_invalid_status,
            ),
            LockMode::Mutex => (
                if fused_scalar {
                    rt::willow_async_mutex_acquire_load
                } else {
                    rt::willow_async_mutex_acquire
                },
                if fused_scalar {
                    rt::willow_async_mutex_poll_load
                } else {
                    rt::willow_async_mutex_poll
                },
                rt::willow_async_mutex_load,
                rt::willow_async_mutex_recursive_panic,
                rt::willow_async_mutex_invalid_status,
            ),
            LockMode::Read | LockMode::Write => (
                rt::willow_async_rwlock_acquire,
                rt::willow_async_rwlock_poll,
                rt::willow_async_rwlock_load,
                rt::willow_async_rwlock_recursive_panic,
                rt::willow_async_rwlock_invalid_status,
            ),
        };
        if mode == LockMode::Group {
            let group = self.emit_value_runtime_call(rt::willow_lock_group_new, &[]);
            self.builder
                .ins()
                .store(MemFlagsData::new(), group, frame, handle_offset);
            for member in members {
                let handle = self.builder.ins().load(
                    reference_type(self.module.target_config()),
                    MemFlagsData::new(),
                    frame,
                    member.handle_offset,
                );
                let access = self.builder.ins().iconst(
                    types::I32,
                    match member.mode {
                        LockMode::Mutex => 0,
                        LockMode::Read => 1,
                        LockMode::Write => 2,
                        LockMode::Group => unreachable!(),
                    },
                );
                self.emit_void_runtime_call(rt::willow_lock_group_add, &[group, handle, access]);
            }
        }
        let phase_idle = self.builder.ins().iconst(types::I64, 0);
        self.builder
            .ins()
            .store(MemFlagsData::new(), phase_idle, frame, phase_offset);

        let acquire_b = self.builder.create_block();
        let park_b = self.builder.create_block();
        let owned_b = self.builder.create_block();
        let poll_b = self.builder.create_block();
        self.builder.ins().jump(acquire_b, &[]);

        // --- acquire ---------------------------------------------------
        self.builder.switch_to_block(acquire_b);
        let handle = self.builder.ins().load(
            reference_type(self.module.target_config()),
            MemFlagsData::new(),
            frame,
            handle_offset,
        );
        let token_ptr = self.builder.ins().iadd_imm_s(frame, token_offset as i64);
        let status = if matches!(mode, LockMode::Mutex | LockMode::Group) {
            if fused_scalar {
                let value_ptr = self.builder.ins().iadd_imm_s(frame, value_offset as i64);
                self.emit_value_runtime_call(acquire_fn, &[handle, token_ptr, value_ptr])
            } else {
                self.emit_value_runtime_call(acquire_fn, &[handle, token_ptr])
            }
        } else {
            let mode_value = self.builder.ins().iconst(
                types::I32,
                match mode {
                    LockMode::Read => 1,
                    LockMode::Write => 2,
                    LockMode::Mutex | LockMode::Group => unreachable!(),
                },
            );
            self.emit_value_runtime_call(acquire_fn, &[handle, mode_value, token_ptr])
        };
        let recursive_b = self.builder.create_block();
        let acquire_pending_b = self.builder.create_block();
        let acquire_not_recursive_b = self.builder.create_block();
        let acquire_not_cancelled_b = self.builder.create_block();
        let acquire_not_lost_b = self.builder.create_block();
        let acquire_invalid_b = self.builder.create_block();
        let acquired = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_ACQUIRED);
        self.builder
            .ins()
            .brif(acquired, owned_b, &[], acquire_pending_b, &[]);
        self.builder.switch_to_block(acquire_pending_b);
        self.builder.seal_block(acquire_pending_b);
        let pending = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_PENDING);
        self.builder
            .ins()
            .brif(pending, park_b, &[], acquire_not_recursive_b, &[]);
        self.builder.switch_to_block(acquire_not_recursive_b);
        self.builder.seal_block(acquire_not_recursive_b);
        let recursive = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_RECURSIVE);
        self.builder
            .ins()
            .brif(recursive, recursive_b, &[], acquire_not_cancelled_b, &[]);
        self.builder.switch_to_block(acquire_not_cancelled_b);
        self.builder.seal_block(acquire_not_cancelled_b);
        let cancelled = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_CANCELLED);
        self.builder
            .ins()
            .brif(cancelled, park_b, &[], acquire_not_lost_b, &[]);
        self.builder.switch_to_block(acquire_not_lost_b);
        self.builder.seal_block(acquire_not_lost_b);
        let lost = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_LOST);
        self.builder
            .ins()
            .brif(lost, acquire_b, &[], acquire_invalid_b, &[]);

        self.builder.switch_to_block(acquire_invalid_b);
        self.builder.seal_block(acquire_invalid_b);
        let phase = self
            .builder
            .ins()
            .iconst(types::I32, MUTEX_STATUS_PHASE_ACQUIRE);
        self.emit_void_runtime_call(invalid_fn, &[status, phase]);
        self.builder.ins().trap(TrapCode::unwrap_user(1));

        // --- reentrancy fault ------------------------------------------
        self.builder.switch_to_block(recursive_b);
        if mode == LockMode::Group {
            let group = self.builder.ins().load(
                reference_type(self.module.target_config()),
                MemFlagsData::new(),
                frame,
                handle_offset,
            );
            self.emit_void_runtime_call(rt::willow_lock_group_cancel, &[group]);
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.builder
                .ins()
                .store(MemFlagsData::new(), zero, frame, handle_offset);
        }
        let source_file = self.diagnostics.source_file.to_string();
        let file_ptr = self.emit_string_literal(&source_file);
        let line = self.builder.ins().iconst(types::I32, header.line as i64);
        let col = self.builder.ins().iconst(types::I32, header.col as i64);
        self.emit_void_runtime_call(recursive_fn, &[file_ptr, line, col]);
        self.builder.ins().trap(TrapCode::unwrap_user(1));

        // --- park -------------------------------------------------------
        self.builder.switch_to_block(park_b);
        // Park this native stack until the owner hands the lock over, then
        // poll again. A cancelled wait is reconciled by the runtime and
        // unwinds through the call's cancellation edge.
        let kind = self.builder.ins().iconst(
            types::I32,
            match mode {
                LockMode::Mutex => 0,
                LockMode::Read | LockMode::Write => 1,
                LockMode::Group => 2,
            },
        );
        let group = if mode == LockMode::Group {
            self.builder.ins().load(
                reference_type(self.module.target_config()),
                MemFlagsData::new(),
                frame,
                handle_offset,
            )
        } else {
            self.builder
                .ins()
                .iconst(reference_type(self.module.target_config()), 0)
        };
        self.emit_runtime_call_with_cleanup(rt::willow_task_lock_park, &[kind, group], |_| {});
        self.builder.ins().jump(poll_b, &[]);

        // --- resumed poll ------------------------------------------------
        self.builder.switch_to_block(poll_b);
        let handle = self.builder.ins().load(
            reference_type(self.module.target_config()),
            MemFlagsData::new(),
            frame,
            handle_offset,
        );
        let token = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), frame, token_offset);
        let status = if fused_scalar {
            let value_ptr = self.builder.ins().iadd_imm_s(frame, value_offset as i64);
            self.emit_value_runtime_call(poll_fn, &[handle, token, value_ptr])
        } else {
            self.emit_value_runtime_call(poll_fn, &[handle, token])
        };
        let poll_pending_b = self.builder.create_block();
        let poll_not_pending_b = self.builder.create_block();
        let poll_not_recursive_b = self.builder.create_block();
        let poll_not_cancelled_b = self.builder.create_block();
        let poll_invalid_b = self.builder.create_block();
        let acquired = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_ACQUIRED);
        self.builder
            .ins()
            .brif(acquired, owned_b, &[], poll_pending_b, &[]);
        self.builder.switch_to_block(poll_pending_b);
        self.builder.seal_block(poll_pending_b);
        let pending = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_PENDING);
        self.builder
            .ins()
            .brif(pending, park_b, &[], poll_not_pending_b, &[]);
        self.builder.switch_to_block(poll_not_pending_b);
        self.builder.seal_block(poll_not_pending_b);
        let recursive = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_RECURSIVE);
        self.builder
            .ins()
            .brif(recursive, recursive_b, &[], poll_not_recursive_b, &[]);
        self.builder.switch_to_block(poll_not_recursive_b);
        self.builder.seal_block(poll_not_recursive_b);
        let cancelled = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_CANCELLED);
        self.builder
            .ins()
            .brif(cancelled, park_b, &[], poll_not_cancelled_b, &[]);
        self.builder.switch_to_block(poll_not_cancelled_b);
        self.builder.seal_block(poll_not_cancelled_b);
        let lost = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, status, MUTEX_STATUS_LOST);
        self.builder
            .ins()
            .brif(lost, acquire_b, &[], poll_invalid_b, &[]);

        self.builder.switch_to_block(poll_invalid_b);
        self.builder.seal_block(poll_invalid_b);
        let phase = self
            .builder
            .ins()
            .iconst(types::I32, MUTEX_STATUS_PHASE_POLL);
        self.emit_void_runtime_call(invalid_fn, &[status, phase]);
        self.builder.ins().trap(TrapCode::unwrap_user(1));
        self.builder.seal_block(recursive_b);

        // --- owned --------------------------------------------------------
        self.builder.switch_to_block(owned_b);
        self.locals.terminated = false;
        if !fused_scalar && mode != LockMode::Group {
            let handle = self.builder.ins().load(
                reference_type(self.module.target_config()),
                MemFlagsData::new(),
                frame,
                handle_offset,
            );
            let token =
                self.builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), frame, token_offset);
            let word = self.emit_value_runtime_call(load_fn, &[handle, token]);
            let value = self.emit_from_storage_word(word, value_ty);
            self.emit_gc_heap_store(
                frame,
                value_offset,
                value,
                value_ty,
                GcStoreDestination::AsyncFrameSlot,
            );
        }
        for (index, member) in members.iter().enumerate() {
            let group = self.builder.ins().load(
                reference_type(self.module.target_config()),
                MemFlagsData::new(),
                frame,
                handle_offset,
            );
            let index = self.builder.ins().iconst(types::I64, index as i64);
            let word = self.emit_value_runtime_call(rt::willow_lock_group_load, &[group, index]);
            let value = self.emit_from_storage_word(word, &member.value_ty);
            self.emit_gc_heap_store(
                frame,
                member.value_offset,
                value,
                &member.value_ty,
                GcStoreDestination::AsyncFrameSlot,
            );
        }
        let phase_held = self.builder.ins().iconst(types::I64, 1);
        self.builder
            .ins()
            .store(MemFlagsData::new(), phase_held, frame, phase_offset);
    }

    /// The value of a task that has REACHED a terminal state, given its frame.
    ///
    /// This is the one place the two await forms differ:
    ///
    /// * `cancel_aware == false` (`await task`) — a cancelled task is a located
    ///   runtime panic (`willow_frame_await_check`), and the result slot is read
    ///   only on the surviving path. `None` for a `void` task.
    /// * `cancel_aware == true` (`await task.result()`) — the terminal status is
    ///   mapped to a value: `Ok(result slot)` or `Err(Cancelled)`, never a
    ///   panic, and no result-slot read happens on the cancelled path.
    ///
    /// A panicked task is handled by the runtime's own panic policy in both
    /// cases, so it needs no branch here.
    fn load_task_result(
        &mut self,
        task_frame: cranelift_codegen::ir::Value,
        result_ty: &Type,
    ) -> cranelift_codegen::ir::Value {
        let pointer_bytes = reference_type(self.module.target_config()).bytes();
        if self.is_inline_pair(result_ty) {
            let tag = self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                task_frame,
                async_frame_slot_offset(0, pointer_bytes),
            );
            let payload = self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                task_frame,
                async_frame_slot_offset(2, pointer_bytes),
            );
            self.emit_pair(tag, payload)
        } else {
            let clif_ty = self.clif_type(result_ty);
            self.builder.ins().load(
                clif_ty,
                MemFlagsData::new(),
                task_frame,
                async_frame_slot_offset(FRAME_SLOT_RESULT, pointer_bytes),
            )
        }
    }

    pub(super) fn emit_task_terminal_value(
        &mut self,
        task_frame: cranelift_codegen::ir::Value,
        task_id: cranelift_codegen::ir::Value,
        result_ty: &Type,
        cancel_aware: bool,
    ) -> Option<cranelift_codegen::ir::Value> {
        if !cancel_aware {
            self.emit_void_runtime_call(rt::willow_frame_await_check, &[task_frame, task_id]);
            if *result_ty == Type::Void {
                return None;
            }
            return Some(self.load_task_result(task_frame, result_ty));
        }
        Some(self.emit_task_result_value(task_frame, result_ty))
    }

    /// `Result<T, Cancelled>` for a task frame that is already terminal: an
    /// Acquire load of the frame-backed status decides the variant, and the
    /// result slot is touched only after `Completed` was observed.
    pub(super) fn emit_task_result_value(
        &mut self,
        task_frame: cranelift_codegen::ir::Value,
        result_ty: &Type,
    ) -> cranelift_codegen::ir::Value {
        let status_id = self.func_id(rt::willow_frame_status);
        let status_ref = self
            .module
            .declare_func_in_func(status_id, self.builder.func);
        let status_call = self.builder.ins().call(status_ref, &[task_frame]);
        let status = self.builder.inst_results(status_call)[0];
        let terminal = self
            .builder
            .ins()
            .band_imm_s(status, WILLOW_FRAME_STATUS_TERMINAL_MASK);
        let is_cancelled =
            self.builder
                .ins()
                .icmp_imm_s(IntCC::Equal, terminal, WILLOW_FRAME_STATUS_CANCELLED);

        let cancelled_b = self.builder.create_block();
        let ok_b = self.builder.create_block();
        let merge_b = self.builder.create_block();
        self.builder
            .append_block_param(merge_b, reference_type(self.module.target_config()));
        self.builder
            .ins()
            .brif(is_cancelled, cancelled_b, &[], ok_b, &[]);

        self.builder.switch_to_block(cancelled_b);
        self.builder.seal_block(cancelled_b);
        // `Err(Cancelled)`: an all-fieldless enum value is an IMMEDIATE i64 tag
        // (not a heap object) — variant `Cancelled` = tag 0.
        let cancelled_val = self.builder.ins().iconst(types::I64, 0);
        let err = self.emit_alloc_enum_variant(
            1,
            &Type::Named("Cancelled".to_string().into()),
            cancelled_val,
        );
        self.builder.ins().jump(merge_b, &[err.into()]);

        self.builder.switch_to_block(ok_b);
        self.builder.seal_block(ok_b);
        let payload_ty = if *result_ty == Type::Void {
            Type::I64
        } else {
            result_ty.clone()
        };
        let raw = if *result_ty == Type::Void {
            self.builder.ins().iconst(types::I64, 0)
        } else {
            self.load_task_result(task_frame, result_ty)
        };
        let ok = self.emit_alloc_enum_variant(0, &payload_ty, raw);
        self.builder.ins().jump(merge_b, &[ok.into()]);

        self.builder.switch_to_block(merge_b);
        // Sync functions do not `seal_all_blocks`, so seal here. The helper is
        // normally reached from cooperative `await task.result()` lowering.
        self.builder.seal_block(merge_b);
        self.builder.block_params(merge_b)[0]
    }
}

#[cfg(test)]
mod async_mutex_abi_tests {
    use super::*;

    /// Perspective 1: the values codegen compares against are the WIRE values
    /// the runtime returns. Asserting the literals rather than re-deriving them
    /// from `LockAcquireStatus` is the whole point: the constants are defined
    /// as those enum casts, so comparing them to the same casts would hold for
    /// any renumbering. Change a discriminant and this fails here and in
    /// `willow_abi`'s own test, which is what forces the runtime to be updated
    /// with it.
    #[test]
    fn status_constants_are_the_documented_wire_values() {
        assert_eq!(MUTEX_STATUS_ACQUIRED, 1);
        assert_eq!(MUTEX_STATUS_PENDING, 0);
        assert_eq!(MUTEX_STATUS_RECURSIVE, -1);
        assert_eq!(MUTEX_STATUS_LOST, -2);
        assert_eq!(MUTEX_STATUS_CANCELLED, -3);
    }

    /// Perspective 2: the five statuses must stay mutually distinct, or the
    /// `brif` chain in the acquisition lowering folds two outcomes into one.
    #[test]
    fn status_constants_are_distinct() {
        let all = [
            MUTEX_STATUS_ACQUIRED,
            MUTEX_STATUS_PENDING,
            MUTEX_STATUS_RECURSIVE,
            MUTEX_STATUS_LOST,
            MUTEX_STATUS_CANCELLED,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b, "async-mutex statuses must be distinct: {all:?}");
            }
        }
    }

    /// Perspective 5: the fail-closed phase tags a bad status is reported with.
    /// Pinned as literals for the reason perspective 1 gives — the runtime
    /// prints these, so renumbering them silently changes a diagnostic.
    #[test]
    fn invalid_status_phase_constants_are_the_documented_wire_values() {
        assert_eq!(MUTEX_STATUS_PHASE_ACQUIRE, 0);
        assert_eq!(MUTEX_STATUS_PHASE_POLL, 1);
    }

    /// Perspective 6: acquire and poll diagnostics must remain distinguishable.
    #[test]
    fn invalid_status_phase_constants_are_distinct() {
        assert_ne!(MUTEX_STATUS_PHASE_ACQUIRE, MUTEX_STATUS_PHASE_POLL);
    }
}

#[cfg(test)]
mod task_frame_layout_tests {
    use super::*;

    /// Lower the first function of `source` and lay out its task frame the
    /// way [`UnitCodegenContext::compile_task_entry`] does.
    fn task_frame(source: &str) -> (LirFunction, AsyncFrameLayout, HashMap<LirLocalId, i32>) {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = crate::semantic::TypeChecker::new();
        crate::register_prelude(&mut checker).unwrap();
        checker.check_program(&program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let tables = crate::ir::lower::SemanticFacts::from_checker(&checker);
        let (hir, errors) = crate::ir::lower::lower_program_with(&program, &tables);
        assert!(errors.is_empty(), "{errors:?}");
        let crate::parser::ast::Item::Function(decl) = &program.items[0] else {
            panic!("first item is a function");
        };
        let lir = crate::ir::lowered::lower_program(&hir).functions.remove(0);
        let stub = task_entry_stub(&lir);
        let mut backend = Codegen::for_tests(&crate::CompilerOptions::debug()).unwrap();
        let codegen = backend.declaration_context();
        let slots = task_frame_slots(
            &decl.params,
            &decl.return_type.clone().into(),
            None,
            decl.span,
        );
        let (layout, offsets) = codegen.lir_async_layout(&stub, slots, 2).unwrap();
        (stub, layout, offsets)
    }

    /// Each `&`/`&mut` argument takes two words — a traced base and an
    /// untraced offset — after the two reserved words, whatever the count.
    #[test]
    fn reference_arguments_take_a_traced_base_and_an_offset_word() {
        for mode in ["&", "&mut"] {
            for count in [1, 8, 64, 128] {
                let params = (0..count)
                    .map(|i| format!("p{i}: {mode} i64"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let (stub, layout, offsets) =
                    task_frame(&format!("fn read({params}) -> i64 {{ return p0; }}"));
                let parameters: Vec<_> = stub.locals.iter().filter(|l| l.parameter).collect();
                assert_eq!(parameters.len(), count);
                assert_eq!(layout.slot_count(), 2 + 2 * count);
                for (i, local) in parameters.iter().enumerate() {
                    assert_eq!(offsets[&local.id], async_frame_slot_offset(2 + 2 * i, 8));
                    assert!(layout.slot_is_gc_ref(2 + 2 * i));
                    assert!(!layout.slot_is_gc_ref(3 + 2 * i));
                }
            }
        }
    }

    /// The body runs on the task's native stack: its locals and defers add
    /// no frame words. The frame is O(parameters), independent of
    /// the body's size.
    #[test]
    fn body_locals_and_defers_add_no_frame_words() {
        for locals in [0, 16, 256] {
            let mut source =
                String::from("fn subject(a: i64, s: String) -> i64 { let mut t: i64 = a;");
            for i in 0..locals {
                source.push_str(&format!(
                    " let v{i}: i64 = {i}; defer {{ println(v{i}); }} t += v{i};"
                ));
            }
            source.push_str(" return t; }");
            let (_, layout, _) = task_frame(&source);
            assert_eq!(layout.slot_count(), 4, "locals={locals}");
            for word in 0..4 {
                assert_eq!(layout.slot_is_gc_ref(word), word == 3, "word={word}");
            }
        }
    }

    /// A pair-valued result keeps the task id at word 1 and puts its payload
    /// at word 2; pair arguments are padded, and only reference words are
    /// traced.
    #[test]
    fn pair_result_keeps_the_task_id_word_and_reference_masks() {
        for count in [1, 16, 128] {
            let params = (0..count)
                .map(|i| format!("p{i}: Option<i64>, r{i}: String"))
                .collect::<Vec<_>>()
                .join(", ");
            let (_, layout, _) =
                task_frame(&format!("fn f({params}) -> Option<i64> {{ return p0; }}"));
            assert_eq!(layout.slot_count(), 3 + count * 3);
            assert_eq!(layout.slots[1].name, "__task_id");
            for word in 0..layout.slot_count() {
                assert_eq!(
                    layout.slot_is_gc_ref(word),
                    word >= 5 && (word - 5) % 3 == 0
                );
            }
        }
    }
}

/// The declaration with its `async` modifier cleared: the task body of an
/// `async` function is an ordinary synchronous function running on the task's
/// own native stack.
pub(super) fn sync_function_decl(f: &FunctionDecl) -> FunctionDecl {
    let mut sync = f.clone();
    sync.modifiers.remove(Modifiers::ASYNC);
    sync
}

/// Method counterpart of [`sync_function_decl`].
pub(super) fn sync_method_decl(m: &MethodDecl) -> MethodDecl {
    let mut sync = m.clone();
    sync.modifiers.remove(Modifiers::ASYNC);
    sync
}

/// What [`UnitCodegenContext::compile_task_entry`] needs to emit one task's constructor
/// and native-stack entry.
pub(super) struct TaskEntry<'a> {
    /// The task constructor (`{symbol}`), declared by the caller.
    pub ctor: FuncId,
    /// The synchronous body (`{symbol}$body`), already compiled.
    pub body: FuncId,
    pub params: &'a [Param],
    pub returns: &'a Type,
    pub stub: &'a LirFunction,
    /// `(class, is_static)` for a method task.
    pub method: Option<(&'a str, bool)>,
    pub span: crate::diagnostics::Span,
    /// The source-level name: the large-frame warning and the task's
    /// diagnostic name both use it.
    pub display_name: &'a str,
}

/// The logical slots of a task frame: result, task id, then the receiver (for
/// an instance method) and the call's arguments. A reference argument stores
/// its cell's `{base, offset}` pair.
fn task_frame_slots(
    params: &[Param],
    returns: &Type,
    receiver_class: Option<&str>,
    span: crate::diagnostics::Span,
) -> Vec<AsyncFrameSlot> {
    let mut slots = vec![
        AsyncFrameSlot {
            storage_kind: crate::ir::lowered::LirStorageKind::Value,
            source_span: Some(span),
            name: "__result".to_string(),
            ty: returns.clone(),
        },
        AsyncFrameSlot {
            storage_kind: crate::ir::lowered::LirStorageKind::Value,
            source_span: None,
            name: "__task_id".to_string(),
            ty: Type::I64,
        },
    ];
    if let Some(class_name) = receiver_class {
        slots.push(AsyncFrameSlot {
            storage_kind: crate::ir::lowered::LirStorageKind::Value,
            source_span: None,
            name: "self".to_string(),
            ty: Type::Named(class_name.to_string().into()),
        });
    }
    for p in params {
        let storage_kind = if matches!(p.mode, ParamMode::Reference { .. }) {
            crate::ir::lowered::LirStorageKind::ReferenceCell
        } else {
            crate::ir::lowered::LirStorageKind::Value
        };
        slots.push(AsyncFrameSlot {
            storage_kind,
            source_span: Some(p.span),
            name: p.name.clone(),
            ty: p.ty.clone().into(),
        });
    }
    slots
}

/// The parameter-only shape of `lir`, used to lay out a task frame that holds
/// just the call's result, task id and arguments. Its body runs on the task's
/// native stack, so no local needs a frame slot.
pub(super) fn task_entry_stub(lir: &LirFunction) -> LirFunction {
    LirFunction {
        name: lir.name,
        is_async: false,
        params: lir.params.clone(),
        return_type: lir.return_type.clone(),
        blocks: Vec::new(),
        locals: lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .cloned()
            .collect(),
        captures: Vec::new(),
    }
}

impl UnitCodegenContext<'_> {
    /// Declare the synchronous body `{symbol}$body` behind task constructor
    /// `ctor`. Declared with every other function so call sites in any unit can
    /// call it directly.
    pub(super) fn declare_task_body(&mut self, ctor: FuncId, returns: &Type) -> Result<FuncId> {
        let symbol = self
            .output
            .module
            .declarations()
            .get_function_decl(ctor)
            .name
            .clone()
            .context("task constructor has a symbol")?;
        let mut sig = self
            .output
            .module
            .declarations()
            .get_function_decl(ctor)
            .signature
            .clone();
        sig.returns.clear();
        let returns = self.canonical_enum_type(returns);
        if returns != Type::Void {
            sig.returns.push(AbiParam::new(self.clif_type(&returns)));
        }
        let body_symbol = task_body_symbol(&symbol);
        let id = self
            .output
            .module
            .declare_function(&body_symbol, Linkage::Local, &sig)?;
        self.func_ids.insert(body_symbol, id);
        Ok(id)
    }

    /// The synchronous body behind task constructor `ctor`.
    pub(super) fn task_body_id(&self, ctor: FuncId) -> FuncId {
        self.task_body_of(ctor)
            .expect("task body is declared with its constructor")
    }

    /// The synchronous body behind `func` when it is a task constructor.
    pub(super) fn task_body_of(&self, func: FuncId) -> Option<FuncId> {
        let symbol = self
            .output
            .module
            .declarations()
            .get_function_decl(func)
            .name
            .as_deref()?;
        self.func_ids.get(&task_body_symbol(symbol)).copied()
    }

    /// Define task constructor `ctor` and its scheduler entry for body `body`.
    ///
    /// The constructor allocates a frame holding the result, task id and the
    /// call's arguments, spawns `{symbol}$run` as a new task and returns the
    /// frame (the `Task`). `$run` runs on the task's own native stack: it calls
    /// the synchronous body with the stored arguments and publishes the result
    /// to the frame. Every wait inside the body parks this whole native stack.
    #[allow(
        clippy::too_many_lines,
        reason = "constructor and entry share one frame plan; keeping both in one place keeps their offsets in agreement"
    )]
    pub(super) fn compile_task_entry(&mut self, entry: TaskEntry<'_>) -> Result<()> {
        let TaskEntry {
            ctor,
            body,
            params,
            returns,
            stub,
            method,
            span,
            display_name,
        } = entry;
        let ptr = reference_type(self.output.module.target_config());
        let receiver_class = method
            .filter(|(_, is_static)| !is_static)
            .map(|(class, _)| class);
        let slots = task_frame_slots(params, returns, receiver_class, span);
        let (layout, offsets) = self.lir_async_layout(stub, slots, 2)?;
        let parameter_offsets: Vec<i32> = stub
            .locals
            .iter()
            .filter(|local| local.parameter)
            .map(|local| offsets[&local.id])
            .collect();
        self.record_async_frame_size_warning(display_name, span, &layout);
        self.declare_string_literal(display_name)?;
        let display_name_data = self.output.string_literals[display_name].bytes;
        let slot_count = layout.slot_count() as i64;
        let mask = layout.gc_slot_mask as i64;
        let result_offset = async_frame_slot_offset(FRAME_SLOT_RESULT, ptr.bytes());
        let task_id_offset = async_frame_slot_offset(FRAME_SLOT_TASK_ID, ptr.bytes());
        let self_offset = receiver_class.map(|_| parameter_offsets[0]);
        let param_base = usize::from(receiver_class.is_some());
        let abi_param_base = usize::from(method.is_some());

        let symbol = self
            .output
            .module
            .declarations()
            .get_function_decl(ctor)
            .name
            .clone()
            .context("task constructor has a symbol")?;
        let mut run_sig = self.output.module.make_signature();
        run_sig.params.push(AbiParam::new(ptr));
        run_sig.returns.push(AbiParam::new(types::I32));
        let run = self.output.module.declare_function(
            &task_run_symbol(&symbol),
            Linkage::Local,
            &run_sig,
        )?;
        let ctor_sig = self
            .output
            .module
            .declarations()
            .get_function_decl(ctor)
            .signature
            .clone();
        let body_sig = self
            .output
            .module
            .declarations()
            .get_function_decl(body)
            .signature
            .clone();

        // Constructor: the function's public symbol.
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = ctor_sig;
        ctx.func.name = UserFuncName::user(0, ctor.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        let barrier_fid = self.func_id(rt::willow_gc_write_barrier);
        let barrier_ref = self
            .output
            .module
            .declare_func_in_func(barrier_fid, builder.func);
        let frame =
            self.emit_async_frame_alloc(&mut builder, slot_count, mask, &layout.gc_payload_bitmap);
        // The arguments are stored before the spawn roots the frame; nothing
        // between the allocation and the spawn can collect.
        if let Some(offset) = self_offset {
            let self_arg = builder.block_params(entry)[0];
            emit_gc_heap_store_raw(
                &mut builder,
                Some(barrier_ref),
                frame,
                offset,
                self_arg,
                GcStoreDestination::AsyncFrameSlot,
                MemFlagsData::trusted(),
            );
        }
        for (i, p) in params.iter().enumerate() {
            let arg = builder.block_params(entry)[abi_param_base + i];
            let off = parameter_offsets[param_base + i];
            if matches!(p.mode, ParamMode::Reference { .. }) {
                let base = builder.ins().load(ptr, MemFlagsData::new(), arg, 0);
                let offset = builder.ins().load(ptr, MemFlagsData::new(), arg, 8);
                emit_gc_heap_store_raw(
                    &mut builder,
                    Some(barrier_ref),
                    frame,
                    off,
                    base,
                    GcStoreDestination::AsyncFrameSlot,
                    MemFlagsData::trusted(),
                );
                builder
                    .ins()
                    .store(MemFlagsData::trusted(), offset, frame, off + 8);
                continue;
            }
            emit_gc_heap_store_raw(
                &mut builder,
                (!super::option_repr::is_scalar_pair(&p.ty)
                    && is_gc_managed(
                        &crate::semantic::ids::SemanticType::from(&p.ty),
                        &self.enum_infos,
                    ))
                .then_some(barrier_ref),
                frame,
                off,
                arg,
                GcStoreDestination::AsyncFrameSlot,
                MemFlagsData::trusted(),
            );
        }
        let run_ref = self.output.module.declare_func_in_func(run, builder.func);
        let run_addr = builder.ins().func_addr(ptr, run_ref);
        let spawn = self.func_id(rt::willow_sched_spawn);
        let spawn = self.output.module.declare_func_in_func(spawn, builder.func);
        let call = builder.ins().call(spawn, &[run_addr, frame]);
        let task_id = builder.inst_results(call)[0];
        builder
            .ins()
            .store(MemFlagsData::trusted(), task_id, frame, task_id_offset);
        builder.ins().return_(&[frame]);
        builder.finalize(self.output.module.target_config());
        self.define_with_diagnostics(ctor, &mut ctx)?;

        // Scheduler entry `$run(frame) -> poll result`.
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = run_sig;
        ctx.func.name = UserFuncName::user(0, run.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        let frame = builder.block_params(entry)[0];
        let depth_fid = self.func_id(rt::willow_panic_depth);
        let depth_ref = self
            .output
            .module
            .declare_func_in_func(depth_fid, builder.func);
        // Name the task after its entry function once, on its own stack.
        let name_gv = self
            .output
            .module
            .declare_data_in_func(display_name_data, builder.func);
        let name_ptr = builder.ins().symbol_value(ptr, name_gv);
        let name_len = builder.ins().iconst(types::I64, display_name.len() as i64);
        let tag = self.func_id(rt::willow_sched_tag_current_task);
        let tag = self.output.module.declare_func_in_func(tag, builder.func);
        builder.ins().call(tag, &[name_ptr, name_len]);
        let call = builder.ins().call(depth_ref, &[]);
        let depth_before = builder.inst_results(call)[0];
        let mut args = Vec::with_capacity(body_sig.params.len());
        if let Some(offset) = self_offset {
            args.push(
                builder
                    .ins()
                    .load(ptr, MemFlagsData::trusted(), frame, offset),
            );
        } else if method.is_some() {
            // Static methods keep the unused receiver word of the method ABI.
            args.push(builder.ins().iconst(ptr, 0));
        }
        for (i, p) in params.iter().enumerate() {
            let off = parameter_offsets[param_base + i];
            if matches!(p.mode, ParamMode::Reference { .. }) {
                // The frame slot holds the (base, offset) cell itself, and the
                // frame neither moves nor dies before the task ends.
                args.push(builder.ins().iadd_imm_s(frame, i64::from(off)));
                continue;
            }
            let ty = body_sig.params[abi_param_base + i].value_type;
            args.push(builder.ins().load(ty, MemFlagsData::trusted(), frame, off));
        }
        let body_ref = self.output.module.declare_func_in_func(body, builder.func);
        let call = builder.ins().call(body_ref, &args);
        let result = builder.inst_results(call).first().copied();
        let call = builder.ins().call(depth_ref, &[]);
        let depth_after = builder.inst_results(call)[0];
        let panicked = builder
            .ins()
            .icmp(IntCC::SignedGreaterThan, depth_after, depth_before);
        let panic_block = builder.create_block();
        let done_block = builder.create_block();
        builder
            .ins()
            .brif(panicked, panic_block, &[], done_block, &[]);
        builder.switch_to_block(panic_block);
        builder.seal_block(panic_block);
        let code = builder
            .ins()
            .iconst(types::I32, willow_abi::RuntimePollResult::Panicked as i64);
        builder.ins().return_(&[code]);
        builder.switch_to_block(done_block);
        builder.seal_block(done_block);
        if let Some(result) = result {
            // A cancelled body returns a neutral value: the scheduler finalizes
            // the cancellation and never reads the result slot, so a plain
            // store of that neutral value is harmless.
            let returns = self.canonical_enum_type(returns);
            if self.is_inline_pair(&returns) {
                let (first, payload) = builder.ins().isplit(result);
                let barrier = self.is_interface_pair(&returns).then(|| {
                    self.output
                        .module
                        .declare_func_in_func(barrier_fid, builder.func)
                });
                emit_gc_heap_store_raw(
                    &mut builder,
                    barrier,
                    frame,
                    result_offset,
                    first,
                    GcStoreDestination::AsyncFrameSlot,
                    MemFlagsData::trusted(),
                );
                let payload_offset = async_frame_slot_offset(2, ptr.bytes());
                builder
                    .ins()
                    .store(MemFlagsData::new(), payload, frame, payload_offset);
            } else {
                let barrier = is_gc_managed(&returns, &self.enum_infos).then(|| {
                    self.output
                        .module
                        .declare_func_in_func(barrier_fid, builder.func)
                });
                emit_gc_heap_store_raw(
                    &mut builder,
                    barrier,
                    frame,
                    result_offset,
                    result,
                    GcStoreDestination::AsyncFrameSlot,
                    MemFlagsData::trusted(),
                );
            }
        }
        let ready = builder
            .ins()
            .iconst(types::I32, willow_abi::RuntimePollResult::Ready as i64);
        builder.ins().return_(&[ready]);
        builder.finalize(self.output.module.target_config());
        self.define_with_diagnostics(run, &mut ctx)?;
        Ok(())
    }
}
