//! Direct dispatch over pre-evaluated, ABI-ready operands. Reference arguments
//! carry place addresses; their owners remain rooted by the call preparation.
use super::*;
use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, Value, types};
use cranelift_module::Module;
use willow_abi::runtime_symbols::names as rt;

/// Resolved class dispatch metadata for one already-evaluated call.
pub(super) struct FlatClassCall<'a> {
    pub super_class: Option<crate::semantic::ids::TypeId>,
    pub method: &'a str,
    pub args: &'a [Value],
    pub ret_ty: &'a Type,
    pub span: crate::diagnostics::Span,
    /// A frame-producing call enters initialization in the continuation plan,
    /// or publication for an explicit spawn.
    pub frame_entry: bool,
}

impl<'a, 'b> FuncGen<'a, 'b> {
    /// Runs before argument evaluation. Its returned receiver is snapshotted in
    /// a rooted LIR local; the matching dispatch consumes the prepared frame.
    pub(super) fn emit_flat_prepare_method(
        &mut self,
        receiver: Value,
        receiver_ty: &Type,
        method: &str,
        span: crate::diagnostics::Span,
        push_frame: bool,
    ) -> Value {
        let interface = matches!(receiver_ty, Type::Named(name) | Type::Generic(name, _) if self.classes.is_interface(name));
        let interface_parts = interface.then(|| self.builder.ins().isplit(receiver));
        if let Some((_, vtable)) = interface_parts {
            self.emit_interface_dispatch_nil_check(vtable, span, method);
        }
        if push_frame {
            self.emit_callstack_reserve(span);
        }
        if let Some((object, _)) = interface_parts {
            self.emit_interface_dispatch_nil_check(object, span, method);
        }
        receiver
    }

    pub(super) fn flat_method_frame_enabled(&self, method: &str) -> bool {
        self.diagnostics.call_trace
            && self.string_literals.contains_key(method)
            && self
                .string_literals
                .contains_key(self.diagnostics.source_file)
    }

    fn root_flat_call_args(
        &mut self,
        args: &[Value],
        types: &[Type],
        modes: &[ParamMode],
    ) -> usize {
        let mut roots = 0;
        for (index, (&value, ty)) in args.iter().zip(types).enumerate() {
            if !matches!(modes.get(index), Some(ParamMode::Reference { .. }))
                && is_gc_managed(ty, self.enum_infos)
            {
                self.emit_push_call_root(value);
                roots += 1;
            }
        }
        roots
    }
    pub(super) fn emit_flat_class_method(
        &mut self,
        receiver: Value,
        receiver_ty: &Type,
        call: FlatClassCall<'_>,
        receiver_rooted: bool,
        frame_prepared: bool,
    ) -> cranelift_codegen::ir::Value {
        let FlatClassCall {
            super_class,
            method,
            args,
            ret_ty,
            span,
            frame_entry,
        } = call;
        let self_ptr = receiver;
        // `super.method()` names its implementation statically: a direct call
        // to what the base class resolves `method` to, never the vtable slot.
        let plan = match super_class {
            Some(base) => self.plan_super_call(&base.to_string(), method),
            None => {
                let class = class_name_for_object_type(receiver_ty)
                    .expect("class receiver type vetted by LIR eligibility");
                self.plan_virtual_call(&class.to_string(), method)
            }
        };
        let mangled = plan.mangled.as_str();
        let virtual_slot = plan.virtual_slot;

        let pushed = if frame_prepared {
            if self.flat_method_frame_enabled(method) {
                self.emit_void_runtime_call(rt::willow_callstack_activate, &[]);
            }
            self.flat_method_frame_enabled(method)
        } else {
            self.emit_callstack_push(method, span)
        };
        // A direct native leaf cannot collect. Reuse the once-per-body proof;
        // frame initialization and unresolved dispatch still require a root.
        let direct_leaf = !frame_entry
            && virtual_slot.is_none()
            && self
                .interface_leaf_methods
                .contains(&self.func_ids.scope().lookup_id(mangled).executable());
        let receiver_roots = usize::from(!receiver_rooted && !direct_leaf);
        if receiver_roots != 0 {
            self.emit_push_call_root(self_ptr);
        }
        // An indirect call cannot be cleared by one implementation's summary:
        // any reachable target's panic is this call site's panic.
        let panic_depth = if plan.may_panic {
            Some(self.emit_pre_willow_call_panic_depth())
        } else {
            None
        };
        // Descriptor and vtable slots are immutable. Resolve them without an
        // intervening allocation after the prepared arguments are available.
        let entry = self.callable_entry(frame_entry);
        let fnptr = virtual_slot.map(|slot| {
            let pointer = reference_type(self.module.target_config());
            let descriptor = self
                .builder
                .ins()
                .load(pointer, MemFlagsData::new(), self_ptr, 0);
            let offset =
                willow_abi::dispatch_layout::class_slot_offset(slot as u32, pointer.bytes())
                    + entry * pointer.bytes();
            self.builder
                .ins()
                .load(pointer, MemFlagsData::new(), descriptor, offset as i32)
        });
        let params = self.method_param_types(mangled);
        let modes = self.func_param_modes.get(mangled).cloned();
        let has_reference_args = modes.as_ref().is_some_and(|modes| {
            modes
                .iter()
                .any(|mode| matches!(mode, ParamMode::Reference { .. }))
        });
        let arg_roots = self.root_flat_call_args(
            args,
            params.as_deref().unwrap_or(&[]),
            modes.as_deref().unwrap_or(&[]),
        );
        let arg_vals = args.to_vec();
        let mut call_args = vec![self_ptr];
        call_args.extend(arg_vals);
        let call = match fnptr {
            None => {
                let native = self.func_ids[mangled];
                let may_embed = super_class.is_some()
                    || class_name_for_object_type(receiver_ty).is_some_and(|class| {
                        self.classes
                            .slots(&class.to_string())
                            .is_none_or(|slots| slots.slot_of(method).is_none())
                    });
                let nested = may_embed.then(|| self.nested_initializer(native)).flatten();
                let fid = nested.unwrap_or_else(|| self.callable_func(native, entry));
                if nested.is_some() {
                    call_args.push(self.suspension.async_frame.expect("nested method frame"));
                }
                let fref = self.module.declare_func_in_func(fid, self.builder.func);
                self.builder.ins().call(fref, &call_args)
            }
            Some(fnptr) => {
                let mut sig = self.module.make_signature();
                let pointer = reference_type(self.module.target_config());
                sig.params.push(AbiParam::new(pointer));
                for (idx, pt) in params.iter().flat_map(|p| p.iter()).enumerate() {
                    let abi = match modes.as_ref().and_then(|all| all.get(idx)) {
                        Some(ParamMode::Reference { .. }) => pointer,
                        _ => self.clif_type(pt),
                    };
                    sig.params.push(AbiParam::new(abi));
                }
                if frame_entry {
                    sig.returns.push(AbiParam::new(pointer));
                } else if *ret_ty != Type::Void {
                    sig.returns.push(AbiParam::new(self.clif_type(ret_ty)));
                }
                let sig = self.builder.import_signature(sig);
                self.builder.ins().call_indirect(sig, fnptr, &call_args)
            }
        };
        let result = self
            .builder
            .inst_results(call)
            .first()
            .copied()
            .unwrap_or_else(|| self.builder.ins().iconst(types::I8, 0));
        if has_reference_args {
            self.emit_flat_reference_call_end();
        }
        if pushed {
            self.emit_callstack_pop();
        }
        self.emit_pop_roots_n(arg_roots + receiver_roots);
        self.roots.gc_root_count -= arg_roots + receiver_roots;
        self.emit_post_willow_call_panic_check(panic_depth);
        result
    }

    /// `iface.method(args)` on an interface-typed receiver: an indirect call
    /// through the receiver pair's vtable.
    ///
    /// The pair is `[object | vtable]`, so the concrete class is not known
    /// statically: extract the object and vtable, load the slot's function
    /// pointer, and call it with the object as
    /// the hidden receiver. Eligibility proved the interface declares the method
    /// and so fixed its slot; the argument types come from the interface's
    /// declaration, which determines each class argument’s interface pair.
    ///
    /// Root the concrete object directly across dispatch so a moving minor
    /// collection cannot invalidate the hidden receiver SSA value.
    // Explicit receiver, ABI operands, and call-frame state are independent.
    pub(super) fn emit_flat_interface_call(
        &mut self,
        (receiver, receiver_ty): (Value, &Type),
        method: &str,
        args: &[Value],
        span: crate::diagnostics::Span,
        (receiver_prepared, frame_prepared): (bool, bool),
        frame_entry: bool,
    ) -> cranelift_codegen::ir::Value {
        let iface_name = match receiver_ty {
            Type::Named(name) | Type::Generic(name, _) => *name,
            _ => unreachable!("interface receiver type vetted by LIR eligibility"),
        };
        let info = self
            .classes
            .interface(&iface_name)
            .expect("interface info vetted by LIR eligibility");
        // The composed layout the vtables are emitted from, so the slot indexed
        // here is the slot the data object holds.
        let slot = super::vtable_layout::slot_of(&self.classes, &info.name, method)
            .expect("interface method slot vetted by LIR eligibility");
        let sig_info = info.methods[method].clone();
        let type_args = match receiver_ty {
            Type::Generic(_, args) => args.as_slice(),
            _ => &[],
        };
        let substitutions: HashMap<TypeId, Type> = info
            .type_params
            .iter()
            .cloned()
            .zip(type_args.iter().cloned())
            .collect();
        let param_types: Vec<Type> = sig_info
            .params
            .iter()
            .map(|ty| crate::semantic::symbols::substitute_type(ty, &substitutions))
            .collect();
        let param_modes: Vec<ParamMode> = sig_info
            .param_infos
            .iter()
            .map(|p| p.mode.clone())
            .collect();
        let ret_type = if frame_entry {
            Type::I64
        } else {
            crate::semantic::symbols::substitute_type(&sig_info.return_type, &substitutions)
        };

        let (obj, vtable) = self.builder.ins().isplit(receiver);
        if !receiver_prepared {
            self.emit_interface_dispatch_nil_check(vtable, span, method);
        }
        // Install the method frame before validating the concrete object so a
        // invalid receiver retains the method context in its diagnostic.
        let pushed = if frame_prepared {
            if self.flat_method_frame_enabled(method) {
                self.emit_void_runtime_call(rt::willow_callstack_activate, &[]);
            }
            self.flat_method_frame_enabled(method)
        } else {
            self.emit_callstack_push(method, span)
        };
        if !receiver_prepared {
            self.emit_interface_dispatch_nil_check(obj, span, method);
        }
        let slots = self.interface_slot_summary(info.name, method);
        // Pin the hidden receiver even when the interface pair is held only by
        // an async frame's interior slot. Nothing between this load and the
        // callee's entry is a safepoint, so a call whose every target roots
        // `self` itself before its first safepoint needs no second root.
        //
        let receiver_roots = usize::from(slots.needs_receiver_root);
        if slots.needs_receiver_root {
            self.emit_push_call_root(obj);
        }
        // The callee is named by its bare method name, and no parameter debug
        // is recorded for it.
        let has_reference_args = param_modes
            .iter()
            .any(|mode| matches!(mode, ParamMode::Reference { .. }));
        let arg_roots = self.root_flat_call_args(args, &param_types, &param_modes);
        let arg_vals = args.to_vec();

        let mut sig = self.module.make_signature();
        sig.params
            .push(AbiParam::new(reference_type(self.module.target_config())));
        let ptr_ty = reference_type(self.module.target_config());
        for (idx, pt) in param_types.iter().enumerate() {
            let abi = match param_modes.get(idx) {
                Some(ParamMode::Reference { .. }) => ptr_ty,
                _ => self.clif_type(pt),
            };
            sig.params.push(AbiParam::new(abi));
        }
        if ret_type != Type::Void {
            sig.returns.push(AbiParam::new(self.clif_type(&ret_type)));
        }
        let sig_ref = self.builder.import_signature(sig);

        let mut call_args = vec![obj];
        call_args.extend(arg_vals);
        // Interface dispatch is indirect, so only a proof covering every
        // function any vtable slot for this method holds may skip the panic
        // bracket.
        let panic_depth = if frame_entry || slots.may_panic {
            Some(self.emit_pre_willow_call_panic_depth())
        } else {
            None
        };
        let result_ty = (ret_type != Type::Void).then(|| self.clif_type(&ret_type));
        let merge = self.builder.create_block();
        if let Some(ty) = result_ty {
            self.builder.append_block_param(merge, ty);
        }
        // Promote a small polymorphic set without multiplying argument evaluation,
        // roots, panic handling or cleanup. Each guard compares the actual slot
        // address; unknown slots and ABI mismatches always retain the fallback.
        let mut direct_targets =
            if !frame_entry && self.diagnostics.build_mode == BuildMode::Release {
                slots.direct_targets
            } else {
                [None; 4]
            };
        // Repeated guard diamonds let the machine backend rematerialize a
        // dependent argument chain quadratically. Bound guarded promotion per
        // body; exact singleton calls introduce no diamond and remain direct.
        if direct_targets[1].is_some() && self.reuse.interface_call_promoted {
            direct_targets = [None; 4];
        }
        // A complete singleton needs neither a slot load nor an address guard.
        // ABI disagreement deliberately falls back to the original indirect path.
        let exact = if direct_targets[1].is_none() {
            direct_targets[0].and_then(|fid| {
                let fref = self.module.declare_func_in_func(fid, self.builder.func);
                let target_sig = self.builder.func.dfg.ext_funcs[fref].signature;
                (self.builder.func.dfg.signatures[target_sig]
                    == self.builder.func.dfg.signatures[sig_ref])
                    .then_some(fref)
            })
        } else {
            None
        };
        if let Some(fref) = exact {
            let call = self.builder.ins().call(fref, &call_args);
            let values = self
                .builder
                .inst_results(call)
                .iter()
                .copied()
                .map(Into::into)
                .collect::<Vec<_>>();
            self.builder.ins().jump(merge, &values);
        } else {
            let entry = self.callable_entry(frame_entry);
            let fnptr = self.builder.ins().load(
                reference_type(self.module.target_config()),
                MemFlagsData::new(),
                vtable,
                willow_abi::dispatch_layout::method_entry_offset(
                    slot as u32,
                    entry,
                    reference_type(self.module.target_config()).bytes(),
                ) as i32,
            );

            let has_guards = direct_targets.iter().any(Option::is_some);
            for fid in direct_targets.into_iter().flatten() {
                let fref = self.module.declare_func_in_func(fid, self.builder.func);
                // Only promote calls with exactly the same lowered ABI.
                let target_sig = self.builder.func.dfg.ext_funcs[fref].signature;
                if self.builder.func.dfg.signatures[target_sig]
                    != self.builder.func.dfg.signatures[sig_ref]
                {
                    continue;
                }
                self.reuse.interface_call_promoted = true;
                let addr = self.builder.ins().func_addr(ptr_ty, fref);
                let matches = self.builder.ins().icmp(
                    cranelift_codegen::ir::condcodes::IntCC::Equal,
                    fnptr,
                    addr,
                );
                let direct = self.builder.create_block();
                let next = self.builder.create_block();
                self.builder.ins().brif(matches, direct, &[], next, &[]);
                self.builder.switch_to_block(direct);
                self.builder.seal_block(direct);
                let values = if let Some(value) = self.emit_method_leaf(fid, &call_args) {
                    vec![value.into()]
                } else {
                    let call = self.builder.ins().call(fref, &call_args);
                    self.builder
                        .inst_results(call)
                        .iter()
                        .copied()
                        .map(Into::into)
                        .collect::<Vec<_>>()
                };
                self.builder.ins().jump(merge, &values);
                self.builder.switch_to_block(next);
                self.builder.seal_block(next);
            }
            if has_guards {
                self.builder
                    .set_cold_block(self.builder.current_block().expect("dispatch fallback"));
            }
            let call = self.builder.ins().call_indirect(sig_ref, fnptr, &call_args);
            let values = self.builder.inst_results(call).to_vec();
            let values = values.iter().copied().map(Into::into).collect::<Vec<_>>();
            self.builder.ins().jump(merge, &values);
        }
        self.builder.switch_to_block(merge);
        self.builder.seal_block(merge);
        let mut result = if result_ty.is_some() {
            self.builder.block_params(merge)[0]
        } else {
            self.builder.ins().iconst(types::I64, 0)
        };

        if pushed {
            self.emit_callstack_pop();
        }
        // The record naming this call's `&place` must not outlive the call.
        //
        if has_reference_args {
            self.emit_flat_reference_call_end();
        }
        self.emit_pop_roots_n(arg_roots + receiver_roots);
        self.roots.gc_root_count -= arg_roots + receiver_roots;
        // A positive proof for every native slot also excludes cancellation,
        // helper-marker changes and neutral unwind results. Frame initializers
        // are different callees and always retain the return protocol.
        if frame_entry || !slots.all_leaf {
            self.emit_post_willow_call_panic_check(panic_depth);
        }
        // `-> Self` yields a bare object of the receiver's own class. Pair it
        // only after the panic edge has rejected the neutral placeholder.
        if matches!(&ret_type, Type::Named(n) if n.is_self_type()) {
            result = self.emit_box_with_vtable(result, vtable);
        }
        result
    }
}
