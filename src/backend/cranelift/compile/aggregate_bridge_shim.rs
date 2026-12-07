//! Pointer-transport adapters for aggregate Rust bridge declarations.

use super::*;

impl UnitCodegenContext<'_> {
    /// One pointer-transport adapter per declaration, shared by direct and
    /// indirect calls. Explicit packing keeps I128/internal bool ABI private.
    pub(super) fn declare_aggregate_bridge_shim(
        &mut self,
        f: &FunctionDecl,
        symbol: &str,
        target: cranelift_module::FuncId,
    ) -> Result<cranelift_module::FuncId> {
        self.declare_handle_debug_output(f)?;
        let bridge = f
            .rust_bridge
            .as_ref()
            .expect("Rust bridge compilation requires a resolved bridge descriptor");
        // Record declarations are source-local. Signature qualification supplies
        // their module prefix; an extern function namespace does not own types.
        let mut namespace = "";
        let mut pending: Vec<_> = bridge
            .input_types
            .iter()
            .zip(f.params.iter().map(|p| &p.ty))
            .chain([(&bridge.output_type, &f.return_type)])
            .collect();
        while let Some((boundary, ty)) = pending.pop() {
            use crate::rust_bridge_ir::Scalar;
            match (boundary, ty) {
                (
                    Scalar::Record(name) | Scalar::Enum(name, _),
                    crate::parser::ast::Type::Named(actual),
                ) => {
                    namespace = actual
                        .strip_suffix(bridge.willow_record_name(name))
                        .context("record signature identity mismatch")?;
                    break;
                }
                (Scalar::Option(child), crate::parser::ast::Type::Generic(_, args)) => {
                    pending.push((child, &args[0]))
                }
                (Scalar::Result(a, b), crate::parser::ast::Type::Generic(_, args)) => {
                    pending.push((a, &args[0]));
                    pending.push((b, &args[1]));
                }
                _ => {}
            }
        }
        let table_name = format!(
            "__willow_rust_descriptors_{}",
            bridge.native.as_ref().map_or(symbol, |n| n.module.as_str())
        );
        let descriptor_table = if bridge.descriptor_records().is_empty() {
            None
        } else if let Some(cranelift_module::FuncOrDataId::Data(id)) =
            self.output.module.get_name(&table_name)
        {
            Some(id)
        } else {
            let mut descriptors = Vec::new();
            for record in bridge.descriptor_records() {
                let name = format!("{namespace}{}", bridge.willow_record_name(&record.name));
                self.declare_one_class_descriptor(&name, f.span)?;
                descriptors.push(
                    *self
                        .class_descriptor_ids
                        .get(&name)
                        .context("missing Rust bridge record descriptor")?,
                );
            }
            let id = self
                .output
                .module
                .declare_data(&table_name, Linkage::Local, false, false)?;
            let mut data = DataDescription::new();
            // Relocated pointers require a data section, not zero-fill/BSS.
            data.define(vec![0; descriptors.len() * 8].into_boxed_slice());
            data.set_align(8);
            for (i, descriptor) in descriptors.into_iter().enumerate() {
                let reference = self
                    .output
                    .module
                    .declare_data_in_data(descriptor, &mut data);
                data.write_data_addr(u32::try_from(i * 8)?, reference, 0);
            }
            self.output.module.define_data(id, &data)?;
            Some(id)
        };
        let ptr = reference_type(self.output.module.target_config());
        let mut signature = self.output.module.make_signature();
        for parameter in &f.params {
            signature.params.push(AbiParam::new(param_abi_type(
                parameter,
                ptr,
                self.classes(),
            )));
        }
        let return_type = self.canonical_enum_type(&function_call_return_type(f));
        if return_type != Type::Void {
            signature
                .returns
                .push(AbiParam::new(self.clif_type(&return_type)));
        }
        let name = format!("{symbol}_willow");
        self.claim_bridge_symbol(
            &name,
            format!("Rust aggregate ABI shim `{}`", f.name),
            f.span,
        )?;
        let shim = self
            .output
            .module
            .declare_function(&name, Linkage::Local, &signature)?;
        let mut context = self.output.module.make_context();
        context.func.signature = signature;
        context.func.name = UserFuncName::user(0, shim.as_u32());
        let mut builder_context = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut context.func, &mut builder_context);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            b.seal_block(entry);
            let size = u32::try_from(
                f.params
                    .len()
                    .max(1)
                    .checked_mul(16)
                    .context("bridge argument size")?,
            )?;
            let inputs =
                b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, size, 3));
            let output =
                b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 3));
            let arguments = b.block_params(entry).to_vec();
            for (i, value) in arguments.into_iter().enumerate() {
                let offset = i32::try_from(i * 16)?;
                let ty = b.func.dfg.value_type(value);
                let (low, high) = if ty == types::I128 {
                    b.ins().isplit(value)
                } else {
                    let low = if ty == types::F64 {
                        b.ins().bitcast(types::I64, MemFlagsData::new(), value)
                    } else if ty.is_int() && ty.bits() < 64 {
                        if f.params[i]
                            .ty
                            .scalar_layout()
                            .is_some_and(|layout| layout.signed)
                        {
                            b.ins().sextend(types::I64, value)
                        } else {
                            b.ins().uextend(types::I64, value)
                        }
                    } else {
                        value
                    };
                    (low, b.ins().iconst(types::I64, 0))
                };
                b.ins().stack_store(ptr, low, inputs, offset);
                b.ins().stack_store(ptr, high, inputs, offset + 8);
            }
            let input_address = b.ins().stack_addr(ptr, inputs, 0);
            let output_address = b.ins().stack_addr(ptr, output, 0);
            let callee = self.output.module.declare_func_in_func(target, b.func);
            let mut call_args = vec![input_address, output_address];
            if let Some(table) = descriptor_table {
                let global = self.output.module.declare_data_in_func(table, b.func);
                call_args.push(b.ins().symbol_value(ptr, global));
            }
            b.ins().call(callee, &call_args);
            if bridge.is_async {
                // The foreign ABI publishes a task handle. Willow's callable ABI
                // returns the completed value, including through function values
                // and explicit spawn adapters. Only this foreign boundary borrows
                // a native stack while the executor owns and polls the Rust future.
                let task = b.ins().stack_load(ptr, ptr, output, 0);
                let panic_return = b.create_block();
                let mut fg = FuncGen::new(&mut b, self);
                fg.cleanup.panic_return_block = Some(panic_return);
                let value = fg.emit_task_join_with(
                    task,
                    &return_type,
                    false,
                    rt::willow_rust_bridge_async_join,
                );
                if return_type == Type::Void {
                    fg.builder.ins().return_(&[]);
                } else {
                    fg.builder.ins().return_(&[value]);
                }
                fg.emit_panic_return(&return_type, false);
                fg.builder.seal_all_blocks();
            } else if return_type == Type::Void {
                b.ins().return_(&[]);
            } else {
                let ty = b.func.signature.returns[0].value_type;
                let low = b.ins().stack_load(ptr, types::I64, output, 0);
                let result = if ty == types::I128 {
                    let high = b.ins().stack_load(ptr, types::I64, output, 8);
                    b.ins().iconcat(low, high)
                } else if ty == types::F64 {
                    b.ins().bitcast(types::F64, MemFlagsData::new(), low)
                } else if ty.is_int() && ty.bits() < 64 {
                    b.ins().ireduce(ty, low)
                } else {
                    low
                };
                b.ins().return_(&[result]);
            }
            b.finalize(self.output.module.target_config());
        }
        self.output.module.define_function(shim, &mut context)?;
        Ok(shim)
    }
}
