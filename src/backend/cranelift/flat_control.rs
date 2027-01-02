//! Runtime leaf operations used by the explicit LIR control-flow graph.
use super::*;
use cranelift_codegen::ir::{InstBuilder, Value, types};
use willow_abi::runtime_symbols::names as rt;

pub(super) fn callable_capability(
    module: &ObjectModule,
    functions: &FunctionMap<'_, FuncId>,
    cooperative: &HashSet<FunctionId>,
    native: FuncId,
) -> u64 {
    let name = module
        .declarations()
        .get_function_decl(native)
        .name
        .as_deref()
        .expect("callable symbol");
    let id = functions.scope().lookup_id(name);
    if cooperative.contains(&id.executable()) {
        willow_abi::dispatch_layout::RESUMABLE
    } else {
        willow_abi::dispatch_layout::NATIVE
    }
}

/// Only a private entry in this output may receive a parent frame. Descriptor
/// component IDs and embedded capacities are scoped to that same output.
pub(super) fn private_nested_initializer(
    module: &ObjectModule,
    functions: &FunctionMap<'_, FuncId>,
    native: FuncId,
) -> Option<FuncId> {
    let name = module
        .declarations()
        .get_function_decl(native)
        .name
        .as_deref()?;
    let nested = *functions.get(&format!("{name}$init_nested"))?;
    (module.declarations().get_function_decl(nested).linkage == Linkage::Local).then_some(nested)
}

impl<'a, 'b> FuncGen<'a, 'b> {
    pub(super) fn callable_capability(&self, native: FuncId) -> u64 {
        callable_capability(self.module, self.func_ids, self.cooperative_leaves, native)
    }

    pub(super) fn compiler_frame_owner(&mut self, frame: Value) -> Value {
        self.builder.ins().load(
            reference_type(self.module.target_config()),
            cranelift_codegen::ir::MemFlagsData::trusted(),
            frame,
            super::async_frame_slot_offset(willow_abi::continuation_frame::OWNER_SLOT, 8),
        )
    }

    /// Known targets can initialize in the caller's reserved tail. Erased
    /// calls retain the heap init entry and pass no parent.
    pub(super) fn nested_initializer(&self, native: FuncId) -> Option<FuncId> {
        if !self.suspension.initializing_callee {
            return None;
        }
        private_nested_initializer(self.module, self.func_ids, native)
    }

    pub(super) fn callable_entry(&self, frame: bool) -> u32 {
        use willow_abi::dispatch_layout as abi;
        if !frame {
            abi::NATIVE_ENTRY
        } else if self.suspension.initializing_callee || self.suspension.local_spawn {
            abi::INIT_ENTRY
        } else {
            abi::SPAWN_ENTRY
        }
    }

    pub(super) fn emit_callable_address(&mut self, native: FuncId, entry: u32) -> Value {
        let fid = self.callable_func(native, entry);
        let fref = self.module.declare_func_in_func(fid, self.builder.func);
        self.builder
            .ins()
            .func_addr(reference_type(self.module.target_config()), fref)
    }

    pub(super) fn callable_func(&self, native: FuncId, entry: u32) -> FuncId {
        use willow_abi::dispatch_layout as abi;
        if entry == abi::NATIVE_ENTRY {
            return native;
        }
        let name = self
            .module
            .declarations()
            .get_function_decl(native)
            .name
            .as_deref()
            .expect("registered native and task constructor functions have names");
        let role = if entry == abi::INIT_ENTRY {
            "init"
        } else {
            "spawn"
        };
        self.func_ids[format!("{name}${role}").as_str()]
    }

    /// Native entry of a same-task call. Foreign adapters also return their
    /// completed logical value; task initialization uses its separate entry.
    pub(super) fn direct_call_target(
        &self,
        callee: &crate::semantic::ids::FunctionId,
    ) -> (FuncId, bool) {
        let fid = *self
            .func_ids
            .get_id(callee)
            .expect("flat direct call is registered");
        (fid, false)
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
        let initializing = self.suspension.initializing_callee || self.suspension.local_spawn;
        let name = self
            .module
            .declarations()
            .get_function_decl(fid)
            .name
            .as_deref()
            .expect("registered native and task constructor functions have names");
        let role = if initializing { "init" } else { "spawn" };
        let nested = self.nested_initializer(fid);
        let fid = nested.unwrap_or_else(|| self.func_ids[format!("{name}${role}").as_str()]);
        let mut arguments = args.to_vec();
        if nested.is_some() {
            arguments.push(self.suspension.async_frame.expect("nested call frame"));
        }
        let fref = self.module.declare_func_in_func(fid, self.builder.func);
        let pushed = self.emit_callstack_push(&callee.to_string(), span);
        let depth = self.emit_pre_user_call_panic_depth(&callee.to_string());
        let call = self.builder.ins().call(fref, &arguments);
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
        if !initializing {
            self.emit_set_spawn_site(id, span.line);
        }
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
        self.emit_task_join_with(task, result_ty, cancel_aware, rt::willow_task_join)
    }

    pub(super) fn emit_task_join_with(
        &mut self,
        task: Value,
        result_ty: &Type,
        cancel_aware: bool,
        wait: &str,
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
        self.emit_runtime_call_with_cleanup(wait, &[task, id], |this| {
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
