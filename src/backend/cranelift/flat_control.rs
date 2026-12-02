//! Runtime leaf operations used by the explicit LIR control-flow graph.
use super::*;
use cranelift_codegen::ir::{InstBuilder, Value, types};
use willow_abi::runtime_symbols::names as rt;

impl<'a, 'b> FuncGen<'a, 'b> {
    /// The function a direct call of `callee` enters: an `async` function is
    /// entered through its synchronous body on the caller's own task stack.
    /// The function a same-task direct call enters, and whether it is a task
    /// constructor without a Willow body (an async Rust bridge import) whose
    /// returned task the caller must join.
    pub(super) fn direct_call_target(
        &self,
        callee: &crate::semantic::ids::FunctionId,
    ) -> (FuncId, bool) {
        let fid = *self
            .func_ids
            .get_id(callee)
            .expect("flat direct call is registered");
        if !self
            .task_entries
            .contains(&self.func_ids.scope().resolve(callee))
        {
            return (fid, false);
        }
        match self.task_body_of(fid) {
            Some(body) => (body, false),
            None => (fid, true),
        }
    }

    /// The synchronous body behind `func` when it is a task constructor.
    pub(super) fn task_body_of(&self, func: FuncId) -> Option<FuncId> {
        let symbol = self
            .module
            .declarations()
            .get_function_decl(func)
            .name
            .as_deref()?;
        self.func_ids
            .get(&super::symbols::task_body_symbol(symbol))
            .copied()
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

    /// Park until `task` (a task frame) ends, then read its result. The frame
    /// stays rooted across the wait; a cancelled waiter takes the call's
    /// cleanup edge.
    pub(super) fn emit_task_join(
        &mut self,
        task: Value,
        result_ty: &Type,
        cancel_aware: bool,
    ) -> Value {
        let id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            task,
            super::async_frame_slot_offset(
                super::FRAME_SLOT_TASK_ID,
                super::reference_type(self.module.target_config()).bytes(),
            ),
        );
        let before = self.roots.gc_root_count;
        let root = self.emit_push_relocatable_root(task);
        self.emit_runtime_call_with_cleanup(rt::willow_task_join, &[task, id], |this| {
            this.emit_pop_roots_n(this.roots.gc_root_count - before);
            this.roots.gc_root_count = before;
        });
        let task = self.emit_reload_root(root, task);
        let value = self
            .emit_task_terminal_value(task, id, result_ty, cancel_aware)
            .unwrap_or_else(|| self.builder.ins().iconst(types::I8, 0));
        self.emit_pop_roots_n(self.roots.gc_root_count - before);
        self.roots.gc_root_count = before;
        value
    }

    pub(super) fn emit_flat_await_future(&mut self, future: Value, result_ty: &Type) -> Value {
        // Future<void> is an allocation-free deadline word. Other output
        // types retain the native handle ABI; neither is a GC heap pointer.
        // The deadline wait parks the task and reports its cancellation
        // through the unwind check.
        let name = super::type_helpers::future_await_runtime_name(result_ty);
        let value = if *result_ty == Type::Void {
            self.emit_runtime_call_with_cleanup(name, &[future], |_| {})
                .expect("deadline await returns a status byte")
        } else {
            self.emit_value_runtime_call(name, &[future])
        };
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
        let deadline = minimum.unwrap_or_else(|| self.builder.ins().iconst(types::I64, i64::MAX));
        // On a task stack this parks until a case registration or the timeout
        // wakes the task; a cancelled waiter takes the cleanup edge.
        self.emit_runtime_call_with_cleanup(rt::willow_select_park, &[deadline, quiescent], |_| {})
            .expect("select park returns a quiescence flag")
    }
}
