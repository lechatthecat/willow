//! Native task adapters and explicit frame ABI wrappers.
use super::*;

/// What [`UnitCodegenContext::compile_task_entry`] needs to emit one task's constructor
/// and native-stack entry.
pub(in super::super) struct TaskEntry<'a> {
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
pub(in super::super) fn task_entry_stub(lir: &LirFunction) -> LirFunction {
    LirFunction {
        abi_environment: None,
        name: lir.name,
        params: lir.params.clone(),
        return_type: lir.return_type.clone(),
        blocks: Vec::new(),
        locals: lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .skip(lir.captures.len())
            .cloned()
            .enumerate()
            .map(|(index, mut local)| {
                local.id = LirLocalId(index as u32);
                local
            })
            .collect(),
        captures: Vec::new(),
    }
}

impl UnitCodegenContext<'_> {
    /// Define task constructor `ctor` and its scheduler entry for body `body`.
    ///
    /// The constructor allocates a frame holding the result, task id and the
    /// call's arguments, spawns `{symbol}$run` as a new task and returns the
    /// frame (the `Task`). `$run` calls the native body on a lent execution
    /// stack and publishes its result. Only preemption or a foreign boundary
    /// that actually parks retains that stack; ordinary language waits use
    /// compiler continuations instead.
    #[allow(
        clippy::too_many_lines,
        reason = "constructor and entry share one frame plan; keeping both in one place keeps their offsets in agreement"
    )]
    pub(in super::super) fn compile_task_entry(&mut self, entry: TaskEntry<'_>) -> Result<DataId> {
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
        let mut slots = task_frame_slots(params, returns, receiver_class, span);
        let padding = willow_abi::continuation_frame::PARAMETER_SLOT
            - 2
            - usize::from(self.is_inline_pair(&self.canonical_enum_type(returns)));
        slots.splice(2..2, (0..padding).map(|_| AsyncFrameSlot::scalar_padding()));
        let LirAsyncLayoutPlan {
            layout, offsets, ..
        } = self.lir_async_layout(stub, slots, 2 + padding)?;
        let parameter_offsets: Vec<i32> = stub
            .locals
            .iter()
            .filter(|local| local.parameter)
            .map(|local| offsets[&local.id])
            .collect();
        self.record_async_frame_size_warning(display_name, span, &layout);
        self.declare_string_literal(display_name)?;
        let display_name_data = self.output.string_literals[display_name].bytes;
        let descriptor = self.register_frame_plan(body, stub, &layout)?;
        let result_offset = async_frame_slot_offset(FRAME_SLOT_RESULT, ptr.bytes());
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
        let run = self
            .output
            .module
            .declare_optional_function(&task_run_symbol(&symbol), &run_sig)?;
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
        let mut arguments = self.root_constructor_arguments(&mut builder, entry, params, method);
        let frame = self.emit_compiler_frame_prepare(&mut builder, descriptor, None);
        arguments.reload(
            &mut builder,
            reference_type(self.output.module.target_config()),
        );
        // The arguments are stored before the spawn roots the frame; nothing
        // between the allocation and the spawn can collect.
        if let Some(offset) = self_offset {
            let self_arg = arguments.values[0];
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
            let arg = arguments.values[abi_param_base + i];
            let off = parameter_offsets[param_base + i];
            if matches!(p.mode, ParamMode::Reference { .. }) {
                let base = arg;
                let offset = arguments.references[&(abi_param_base + i)];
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
        builder.ins().store(
            MemFlagsData::trusted(),
            run_addr,
            frame,
            async_frame_slot_offset(willow_abi::continuation_frame::POLL_SLOT, ptr.bytes()),
        );
        let flags = builder
            .ins()
            .iconst(types::I64, willow_abi::continuation_frame::NATIVE_POLL);
        builder.ins().store(
            MemFlagsData::trusted(),
            flags,
            frame,
            async_frame_slot_offset(willow_abi::continuation_frame::FLAGS_SLOT, ptr.bytes()),
        );
        self.pop_constructor_roots(&mut builder, &arguments);
        builder.ins().return_(&[frame]);
        builder.finalize(self.output.module.target_config());
        self.output.module.defer_function(ctor, &mut ctx);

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
        // Name the task after its entry function once, on its own stack.
        let name_gv = self
            .output
            .module
            .declare_data_in_func(display_name_data, builder.func);
        let name_ptr = builder.ins().symbol_value(ptr, name_gv);
        let name_len = builder.ins().iconst(types::I64, display_name.len() as i64);
        let tag = self.func_id(rt::willow_sched_tag_current_task);
        let tag = self.output.module.declare_func_in_func(tag, builder.func);
        let tag_done = begin_task_entry_tag(&mut builder, frame);
        builder.ins().call(tag, &[name_ptr, name_len]);
        finish_task_entry_tag(&mut builder, tag_done);
        let depth_before = super::emit::emit_panic_depth(&mut builder, ptr);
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
        let depth_after = super::emit::emit_panic_depth(&mut builder, ptr);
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
        self.output.module.defer_function(run, &mut ctx);
        Ok(descriptor)
    }
}

impl UnitCodegenContext<'_> {
    pub(super) fn compile_native_frame_adapter(
        &mut self,
        public: FuncId,
        init: FuncId,
        result: &Type,
    ) -> Result<()> {
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = self
            .output
            .module
            .declarations()
            .get_function_decl(public)
            .signature
            .clone();
        ctx.func.name = UserFuncName::user(0, public.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        b.seal_block(entry);
        let arguments = b.block_params(entry).to_vec();
        let init = self.output.module.declare_func_in_func(init, b.func);
        let call = b.ins().call(init, &arguments);
        let frame = b.inst_results(call)[0];
        let ptr = reference_type(self.output.module.target_config());
        let slot = b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            ptr.bytes(),
            3,
        ));
        b.ins().stack_store(ptr, frame, slot, 0);
        let address = b.ins().stack_addr(ptr, slot, 0);
        let push = self.func_id(rt::willow_push_root);
        let push = self.output.module.declare_func_in_func(push, b.func);
        b.ins().call(push, &[address]);
        let drive = self.func_id(rt::willow_frame_call);
        let drive = self.output.module.declare_func_in_func(drive, b.func);
        let call = b.ins().call(drive, &[frame]);
        let status = b.inst_results(call)[0];
        let one = b.ins().iconst(types::I32, 1);
        let retire = self.func_id(rt::willow_compiler_frame_retire);
        let retire = self.output.module.declare_func_in_func(retire, b.func);
        if *result == Type::Void {
            b.ins().call(retire, &[frame]);
            super::emit::emit_root_pop(&mut b, ptr, one);
            b.ins().return_(&[]);
        } else {
            let ready = b.ins().icmp_imm_s(IntCC::Equal, status, 1);
            let done = b.create_block();
            let failed = b.create_block();
            b.ins().brif(ready, done, &[], failed, &[]);
            b.switch_to_block(done);
            b.seal_block(done);
            let ty = self.clif_type(result);
            let value = if self.is_inline_pair(result) {
                let low = b.ins().load(
                    types::I64,
                    MemFlagsData::trusted(),
                    frame,
                    async_frame_slot_offset(0, ptr.bytes()),
                );
                let high = b.ins().load(
                    types::I64,
                    MemFlagsData::trusted(),
                    frame,
                    async_frame_slot_offset(2, ptr.bytes()),
                );
                b.ins().iconcat(low, high)
            } else {
                b.ins().load(
                    ty,
                    MemFlagsData::trusted(),
                    frame,
                    async_frame_slot_offset(0, ptr.bytes()),
                )
            };
            b.ins().call(retire, &[frame]);
            super::emit::emit_root_pop(&mut b, ptr, one);
            b.ins().return_(&[value]);
            b.switch_to_block(failed);
            b.seal_block(failed);
            let zero = if ty == types::F64 {
                b.ins().f64const(0.0)
            } else if ty == types::I128 {
                let word = b.ins().iconst(types::I64, 0);
                b.ins().iconcat(word, word)
            } else {
                b.ins().iconst(ty, 0)
            };
            b.ins().call(retire, &[frame]);
            super::emit::emit_root_pop(&mut b, ptr, one);
            b.ins().return_(&[zero]);
        }
        b.finalize(self.output.module.target_config());
        self.define_with_diagnostics(public, &mut ctx)
    }

    pub(super) fn compile_heap_frame_initializer(
        &mut self,
        init: FuncId,
        nested: FuncId,
    ) -> Result<()> {
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = self
            .output
            .module
            .declarations()
            .get_function_decl(init)
            .signature
            .clone();
        ctx.func.name = UserFuncName::user(0, init.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        let mut args = builder.block_params(entry).to_vec();
        args.push(
            builder
                .ins()
                .iconst(reference_type(self.output.module.target_config()), 0),
        );
        let target = self
            .output
            .module
            .declare_func_in_func(nested, builder.func);
        let call = builder.ins().call(target, &args);
        let frame = builder.inst_results(call)[0];
        builder.ins().return_(&[frame]);
        builder.finalize(self.output.module.target_config());
        self.define_with_diagnostics(init, &mut ctx)
    }

    pub(in super::super) fn compile_frame_spawn_wrapper(&mut self, name: &str, init: FuncId) {
        let symbol = self
            .output
            .module
            .declarations()
            .get_function_decl(init)
            .name
            .as_deref()
            .expect("task initializer functions are declared with names");
        let spawn = self.func_ids[format!(
            "{}$spawn",
            symbol
                .strip_suffix("$init")
                .expect("initializer symbols end in $init")
        )
        .as_str()];
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = self
            .output
            .module
            .declarations()
            .get_function_decl(init)
            .signature
            .clone();
        ctx.func.name = UserFuncName::user(0, spawn.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        let arguments = builder.block_params(entry).to_vec();
        let init = self.output.module.declare_func_in_func(init, builder.func);
        let call = builder.ins().call(init, &arguments);
        let frame = builder.inst_results(call)[0];
        let publish = self.func_id(rt::willow_frame_spawn);
        let publish = self
            .output
            .module
            .declare_func_in_func(publish, builder.func);
        builder.ins().call(publish, &[frame]);
        builder.ins().return_(&[frame]);
        builder.finalize(self.output.module.target_config());
        let _ = name;
        self.output.module.defer_function(spawn, &mut ctx);
    }
}
