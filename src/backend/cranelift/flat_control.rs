//! Runtime leaf operations used by the explicit LIR control-flow graph.
use super::*;
use cranelift_codegen::ir::{InstBuilder, Value, types};
use willow_abi::runtime_symbols::names as rt;

impl<'a, 'b> FuncGen<'a, 'b> {
    /// Immediately before the call instruction of a direct `await f(args)`,
    /// arm `target`, the exact address that instruction calls. Only an async
    /// constructor at that address starts its frame inside the current task.
    pub(super) fn emit_direct_await_arm(&mut self, target: Value) {
        if std::mem::take(&mut self.suspension.direct_await_arm) {
            self.emit_void_runtime_call(rt::willow_frame_arm, &[target]);
        }
    }

    /// [`Self::emit_direct_await_arm`] for a direct call of `fref`.
    pub(super) fn emit_direct_await_arm_func(&mut self, fref: cranelift_codegen::ir::FuncRef) {
        if self.suspension.direct_await_arm {
            let target = self
                .builder
                .ins()
                .func_addr(reference_type(self.module.target_config()), fref);
            self.emit_direct_await_arm(target);
        }
    }

    pub(super) fn emit_flat_start_task(
        &mut self,
        callee: crate::semantic::ids::FunctionId,
        args: &[Value],
        span: crate::diagnostics::Span,
    ) -> Value {
        let fid = *self
            .func_ids
            .get_id(&callee)
            .expect("task constructor registered");
        let fref = self.module.declare_func_in_func(fid, self.builder.func);
        let pushed = self.emit_callstack_push(&callee.to_string(), span);
        let depth = self.emit_pre_user_call_panic_depth(&callee.to_string());
        self.emit_direct_await_arm_func(fref);
        let call = self.builder.ins().call(fref, args);
        let frame = self.builder.inst_results(call)[0];
        if pushed {
            self.emit_callstack_pop();
        }
        self.emit_post_willow_call_panic_check(depth);
        let id = self.builder.ins().load(
            types::I64,
            cranelift_codegen::ir::MemFlagsData::new(),
            frame,
            super::async_frame_slot_offset(
                super::FRAME_SLOT_TASK_ID,
                reference_type(self.module.target_config()).bytes(),
            ),
        );
        self.emit_set_spawn_site(id, span.line);
        frame
    }

    pub(super) fn emit_flat_await_future(&mut self, future: Value, result_ty: &Type) -> Value {
        // Future<void> is an allocation-free deadline word. Other output
        // types retain the native handle ABI; neither is a GC heap pointer.
        let value = self.emit_value_runtime_call(
            super::type_helpers::future_await_runtime_name(result_ty),
            &[future],
        );
        if result_ty.scalar_layout().is_some_and(|l| l.bits < 64) {
            self.emit_from_storage_word(value, result_ty)
        } else {
            value
        }
    }

    /// One idle iteration. Selection, retries and case bodies live in LIR.
    pub(super) fn emit_flat_select_idle_wait(
        &mut self,
        deadlines: &[Value],
        quiescent: Value,
    ) -> Value {
        let minimum = deadlines.iter().copied().reduce(|current, deadline| {
            let before = self
                .builder
                .ins()
                .icmp(IntCC::SignedLessThan, deadline, current);
            self.builder.ins().select(before, deadline, current)
        });
        let drive = self.builder.create_block();
        let wait = self.builder.create_block();
        let done = self.builder.create_block();
        self.builder.append_block_param(done, types::I8);
        self.builder.ins().brif(quiescent, wait, &[], drive, &[]);
        self.builder.switch_to_block(drive);
        self.builder.seal_block(drive);
        match minimum {
            Some(deadline) => {
                self.emit_value_runtime_call(rt::willow_sched_run_until_deadline, &[deadline]);
            }
            None => {
                self.emit_value_runtime_call(rt::willow_sched_run, &[]);
            }
        }
        // Observe producers before re-entering the one shared case-probe block.
        // The local completion count cannot establish whether a peer published data.
        let quiescent = self.emit_value_runtime_call(rt::willow_select_drive_is_quiescent, &[]);
        self.builder.ins().jump(done, &[quiescent.into()]);
        self.builder.switch_to_block(wait);
        self.builder.seal_block(wait);
        match minimum {
            Some(deadline) => {
                self.emit_void_runtime_call(rt::willow_select_wait_until, &[deadline])
            }
            None => self.emit_void_runtime_call(rt::willow_select_idle_wait, &[]),
        }
        let retry = self.builder.ins().iconst(types::I8, 0);
        self.builder.ins().jump(done, &[retry.into()]);
        self.builder.switch_to_block(done);
        self.builder.seal_block(done);
        self.builder.block_params(done)[0]
    }
}
