//! Value-only lowering for aggregate allocation, access, and initialization.
//! Allocation and stores are separate LIR operations so child evaluation retains
//! source order and every intermediate allocation has a rooted LIR local.
use super::*;
use crate::diagnostics::Span;
use crate::ir::lowered::{LirFunction, LirOperand};
use cranelift_codegen::ir::{InstBuilder, MemFlagsData, Value, types};
use cranelift_module::Module;
use willow_abi::runtime_symbols::names as rt;

fn array_storage_type(width: u32) -> cranelift_codegen::ir::Type {
    match width {
        1 => types::I8,
        2 => types::I16,
        4 => types::I32,
        8 => types::I64,
        _ => unreachable!("validated scalar array storage width"),
    }
}

impl<'a, 'b> FuncGen<'a, 'b> {
    fn flat_operand_type(function: &LirFunction, operand: &LirOperand) -> Type {
        operand
            .ty(&function.locals)
            .expect("typed language operand")
    }

    pub(super) fn emit_flat_capture_array_owner(
        &mut self,
        function: &LirFunction,
        array: &LirOperand,
        index: &LirOperand,
    ) -> Value {
        let array = self.emit_lir_operand(function, array);
        let index = self.emit_lir_operand(function, index);
        self.emit_value_runtime_call(rt::willow_array_reference_owner, &[array, index])
    }

    pub(super) fn emit_flat_array_alloc(&mut self, len: usize, element_ty: &Type) -> Value {
        let is_ref = super::type_helpers::storage_is_gc_managed(element_ty, self.enum_infos);
        self.emit_array_literal_alloc(len, is_ref, element_ty.scalar_width())
    }

    pub(super) fn emit_flat_array_store(
        &mut self,
        function: &LirFunction,
        array: &LirOperand,
        index: &LirOperand,
        value: &LirOperand,
        element_ty: &Type,
    ) -> Value {
        // Primitive coercions and operand loads cannot allocate or suspend.
        // Load the owner from its current storage and never retain a raw buffer
        // across a call, safepoint, or suspension on the successful path.
        if matches!(
            element_ty,
            Type::I8
                | Type::I16
                | Type::I32
                | Type::U16
                | Type::U32
                | Type::U64
                | Type::Char
                | Type::U8
                | Type::I64
                | Type::F64
                | Type::Bool
        ) {
            let array = self.emit_lir_operand(function, array);
            let index = self.emit_lir_operand(function, index);
            let value = self.emit_lir_operand(function, value);
            let word = self.emit_to_storage_word(value, element_ty);
            return self.emit_sized_array_access(
                array,
                Some(index),
                Some(word),
                element_ty.scalar_width(),
            );
        }
        if self.is_inline_pair(element_ty) {
            let array = self.emit_lir_operand(function, array);
            let index = self.emit_lir_operand(function, index);
            let source_ty = Self::flat_operand_type(function, value);
            let value = self.emit_lir_operand(function, value);
            let value = self.coerce_to_target(value, &source_ty, element_ty);
            let array_root = self.emit_push_relocatable_root(array);
            let existing = self.emit_value_runtime_call(rt::willow_array_get, &[array, index]);
            let update = self.builder.create_block();
            let initialize = self.builder.create_block();
            let done = self.builder.create_block();
            self.builder
                .ins()
                .brif(existing, update, &[], initialize, &[]);
            self.builder.switch_to_block(update);
            self.builder.seal_block(update);
            // Preserve the element storage identity for outstanding references.
            self.emit_gc_heap_store(
                existing,
                0,
                value,
                element_ty,
                GcStoreDestination::InterfaceObject,
            );
            self.builder.ins().jump(done, &[]);
            self.builder.switch_to_block(initialize);
            self.builder.seal_block(initialize);
            let boxed = self.emit_to_storage_word(value, element_ty);
            let array = self.stack_load(reference_type(self.module.target_config()), array_root);
            self.emit_word_array_store(array, index, boxed, true);
            self.builder.ins().jump(done, &[]);
            self.builder.switch_to_block(done);
            self.builder.seal_block(done);
            self.emit_pop_roots_n(1);
            self.roots.gc_root_count -= 1;
            return self.builder.ins().iconst(types::I64, 0);
        }
        let array = self.emit_lir_operand(function, array);
        let source_ty = Self::flat_operand_type(function, value);
        // A frame-backed local is only an interior edge of the rooted frame.
        // Inline pairs, whose storage word allocates a box, returned above.
        // Neither coercion into an inline interface pair nor
        // a non-pair storage word reaches a GC point, so `array` stays valid.
        let index = self.emit_lir_operand(function, index);
        let value = self.emit_lir_operand(function, value);
        let value = self.coerce_to_target(value, &source_ty, element_ty);
        let value = self.emit_to_storage_word(value, element_ty);
        self.emit_word_array_store(
            array,
            index,
            value,
            super::type_helpers::storage_is_gc_managed(element_ty, self.enum_infos),
        );
        self.builder.ins().iconst(types::I64, 0)
    }

    /// Inline bounds-checked store of a non-scalar element word. The checked
    /// element layout selects the barrier, which the shared header-flag filter of
    /// `emit_filtered_reference_store` skips when it is a no-op. Invalid
    /// accesses take the panicking runtime store.
    fn emit_word_array_store(&mut self, array: Value, index: Value, word: Value, is_ref: bool) {
        if !is_ref {
            self.emit_array_access(array, Some(index), Some(word));
            return;
        }
        use willow_abi::array_layout as layout;
        let ptr_ty = reference_type(self.module.target_config());
        let inspect = self.builder.create_block();
        let access = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.set_cold_block(slow);
        for operand in [array, index, word] {
            self.builder
                .append_block_param(slow, self.builder.func.dfg.value_type(operand));
        }
        let fault_args = [array.into(), index.into(), word.into()];
        let done = self.builder.create_block();

        let known = self
            .reuse
            .lir_reuse
            .as_ref()
            .and_then(|reuse| reuse.arrays.get(&array).copied());
        let len = if let Some(facts) = known {
            self.builder.ins().jump(inspect, &[]);
            self.builder.switch_to_block(inspect);
            self.builder.seal_block(inspect);
            facts.len
        } else {
            let null = self.builder.ins().icmp_imm_s(IntCC::Equal, array, 0);
            self.builder
                .ins()
                .brif(null, slow, &fault_args, inspect, &[]);
            self.builder.switch_to_block(inspect);
            self.builder.seal_block(inspect);
            self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                array,
                layout::handle_offset(layout::H_LEN),
            )
        };
        if self.fixed_array_bound(array, index, false) {
            self.builder.ins().jump(access, &[]);
        } else {
            let in_bounds = self.builder.ins().icmp(IntCC::UnsignedLessThan, index, len);
            let valid = if known.is_some() {
                in_bounds
            } else {
                let nonnegative =
                    self.builder
                        .ins()
                        .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, len, 0);
                self.builder.ins().band(in_bounds, nonnegative)
            };
            self.builder
                .ins()
                .brif(valid, access, &[], slow, &fault_args);
        }
        self.builder.switch_to_block(access);
        self.builder.seal_block(access);
        self.fixed_array_bound(array, index, true);
        let buffer = known.and_then(|facts| facts.buffer).unwrap_or_else(|| {
            self.builder.ins().load(
                ptr_ty,
                MemFlagsData::new(),
                array,
                layout::handle_offset(layout::H_BUF),
            )
        });
        let offset = self
            .builder
            .ins()
            .imul_imm_s(index, i64::from(layout::WORD_BYTES));
        let offset = if ptr_ty == types::I64 {
            offset
        } else {
            self.builder.ins().ireduce(ptr_ty, offset)
        };
        let slot = self.builder.ins().iadd(buffer, offset);
        let slot = self.builder.ins().iadd_imm_s(
            slot,
            i64::from(layout::BUFFER_HEADER_WORDS as i32 * layout::WORD_BYTES),
        );
        self.emit_filtered_reference_store(
            buffer,
            slot,
            word,
            GcStoreDestination::ArrayElement,
            super::gc_codegen::BarrierRefinement::ArrayIndex(index),
            MemFlagsData::trusted(),
        );
        self.builder.ins().jump(done, &[]);

        self.emit_array_fault_path(slow, done);
    }

    pub(super) fn emit_flat_index(
        &mut self,
        function: &LirFunction,
        array: &LirOperand,
        index: &LirOperand,
        element_ty: &Type,
    ) -> Value {
        let nonnegative = self.reuse.lir_nonnegative.contains(index);
        let array = self.emit_lir_operand(function, array);
        let index = self.emit_lir_operand(function, index);
        let value = self.emit_array_access_with_index_proof(
            array,
            Some(index),
            None,
            element_ty.scalar_width(),
            nonnegative,
        );
        self.emit_from_storage_word(value, element_ty)
    }

    /// Inline nonallocating access; retain ABI panic propagation on cold failures.
    /// A missing index requests len; a supplied word requests a scalar store.
    ///
    /// The slow path is entered only for a null array, a negative (malformed)
    /// length or an out-of-bounds index, and the runtime raises for each of
    /// them, so it never rejoins the fast path. The fast path therefore
    /// dominates the code after the access, and a read or scalar store
    /// records the header it validated for the rest of the current GC-free
    /// run. The slow path takes its operands as
    /// block parameters and spills them to a frame slot the function's fault
    /// paths share; it reloads them only after the panic-depth snapshot call.
    /// Operands live across that call would otherwise make the register
    /// allocator split the loop's values and leave moves on the fast path.
    pub(super) fn emit_array_access(
        &mut self,
        array: Value,
        index: Option<Value>,
        word: Option<Value>,
    ) -> Value {
        self.emit_sized_array_access(array, index, word, 8)
    }

    /// The checked element type fixes the width at compile time. Generic
    /// instantiations share this emitter; no width dispatch enters generated code.
    pub(super) fn emit_sized_array_access(
        &mut self,
        array: Value,
        index: Option<Value>,
        word: Option<Value>,
        width: u32,
    ) -> Value {
        self.emit_array_access_with_index_proof(array, index, word, width, false)
    }

    fn emit_array_access_with_index_proof(
        &mut self,
        array: Value,
        index: Option<Value>,
        word: Option<Value>,
        width: u32,
        nonnegative: bool,
    ) -> Value {
        use willow_abi::array_layout as layout;
        // A scalar store leaves the header alone, so reads and stores share
        // the facts of the current GC-free run.
        // A proven nonnegative index rejects both negative lengths and
        // out-of-range indices with one signed comparison. The LIR proof
        // includes checked/unchecked induction bounds, not just constants.
        let nonnegative_index = nonnegative
            || index.is_some_and(|index| {
                use cranelift_codegen::ir::{InstructionData, Opcode, ValueDef};
                let index = self.builder.func.dfg.resolve_aliases(index);
                let ValueDef::Result(inst, _) = self.builder.func.dfg.value_def(index) else {
                    return false;
                };
                matches!(self.builder.func.dfg.insts[inst],
                InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } if i64::from(imm) >= 0)
            });
        let known = self
            .reuse
            .lir_reuse
            .as_ref()
            .and_then(|reuse| reuse.arrays.get(&array).copied());
        if let (Some(facts), None) = (known, index) {
            return facts.len;
        }
        let operands: Vec<Value> = std::iter::once(array).chain(index).chain(word).collect();
        let slow = self.builder.create_block();
        self.builder.set_cold_block(slow);
        for &operand in &operands {
            let ty = self.builder.func.dfg.value_type(operand);
            self.builder.append_block_param(slow, ty);
        }
        let slow_args: Vec<_> = operands.iter().map(|&operand| operand.into()).collect();
        let mut facts = match known {
            Some(facts) => facts,
            None => {
                let null = self.builder.ins().icmp_imm_s(IntCC::Equal, array, 0);
                self.emit_array_guard(null, slow, &slow_args);
                let len = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    array,
                    layout::handle_offset(layout::H_LEN),
                );
                if !nonnegative_index {
                    let negative = self.builder.ins().icmp_imm_s(IntCC::SignedLessThan, len, 0);
                    self.emit_array_guard(negative, slow, &slow_args);
                }
                super::transient_roots::ArrayFacts { len, buffer: None }
            }
        };
        let result = if let Some(index) = index {
            // The length is not negative, so an unsigned comparison also
            // rejects negative indexes.
            let bounded = self
                .reuse
                .lir_reuse
                .as_ref()
                .is_some_and(|reuse| reuse.bound == Some((index, facts.len)));
            if !bounded && !self.fixed_array_bound(array, index, false) {
                let condition = if nonnegative_index {
                    IntCC::SignedGreaterThanOrEqual
                } else {
                    IntCC::UnsignedGreaterThanOrEqual
                };
                let out_of_bounds = self.builder.ins().icmp(condition, index, facts.len);
                self.emit_array_guard(out_of_bounds, slow, &slow_args);
            }
            self.fixed_array_bound(array, index, true);
            let ptr_ty = reference_type(self.module.target_config());
            let buffer = match facts.buffer {
                Some(buffer) => buffer,
                None => self.builder.ins().load(
                    ptr_ty,
                    MemFlagsData::new(),
                    array,
                    layout::handle_offset(layout::H_BUF),
                ),
            };
            facts.buffer = Some(buffer);
            let offset = self.builder.ins().imul_imm_s(index, i64::from(width));
            let offset = if ptr_ty == types::I64 {
                offset
            } else {
                self.builder.ins().ireduce(ptr_ty, offset)
            };
            let slot = self.builder.ins().iadd(buffer, offset);
            let header = layout::BUFFER_HEADER_WORDS as i32 * layout::WORD_BYTES;
            if let Some(word) = word {
                let word = if width == 8 {
                    word
                } else {
                    self.builder.ins().ireduce(array_storage_type(width), word)
                };
                self.builder
                    .ins()
                    .store(MemFlagsData::new(), word, slot, header);
                self.builder.ins().iconst(types::I64, 0)
            } else {
                let value = self.builder.ins().load(
                    array_storage_type(width),
                    MemFlagsData::new(),
                    slot,
                    header,
                );
                if width == 8 {
                    value
                } else {
                    self.builder.ins().uextend(types::I64, value)
                }
            }
        } else {
            facts.len
        };
        if let Some(reuse) = &mut self.reuse.lir_reuse {
            reuse.arrays.insert(array, facts);
        }
        // The fast path is `done`'s only predecessor, so `result` dominates it.
        let done = self.builder.create_block();
        self.builder.ins().jump(done, &[]);

        self.emit_array_fault_path(slow, done);
        result
    }

    /// Invalid array accesses always raise. Spill only the cold operands and
    /// never join a successful access after the panicking runtime call.
    fn emit_array_fault_path(
        &mut self,
        slow: cranelift_codegen::ir::Block,
        done: cranelift_codegen::ir::Block,
    ) {
        self.builder.switch_to_block(slow);
        self.builder.seal_block(slow);
        let params = self.builder.block_params(slow).to_vec();
        let spill = *self.reuse.array_fault_spill.get_or_insert_with(|| {
            self.builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                3 * 8,
                3,
            ))
        });
        let ptr_ty = reference_type(self.module.target_config());
        for (k, &param) in params.iter().enumerate() {
            self.builder
                .ins()
                .stack_store(ptr_ty, param, spill, 8 * k as i32);
        }
        let name = match params.len() {
            3 => rt::willow_array_set,
            2 => rt::willow_array_get,
            1 => rt::willow_array_len,
            _ => unreachable!("array access takes one to three operands"),
        };
        let reload = move |this: &mut Self| {
            params
                .iter()
                .enumerate()
                .map(|(k, &param)| {
                    let ty = this.builder.func.dfg.value_type(param);
                    this.builder
                        .ins()
                        .stack_load(ptr_ty, ty, spill, 8 * k as i32)
                })
                .collect()
        };
        self.emit_runtime_call_late_args(name, reload, |_| {});
        // The runtime raised, so the panic check above has already diverged.
        if !self.locals.terminated {
            self.builder.ins().trap(TrapCode::unwrap_user(1));
        }
        self.locals.terminated = false;
        self.builder.switch_to_block(done);
        self.builder.seal_block(done);
    }

    /// Leave for `slow` when `failed`, continuing in a fresh fast-path block.
    fn emit_array_guard(
        &mut self,
        failed: Value,
        slow: cranelift_codegen::ir::Block,
        slow_args: &[cranelift_codegen::ir::BlockArg],
    ) {
        let next = self.builder.create_block();
        self.builder.ins().brif(failed, slow, slow_args, next, &[]);
        self.builder.switch_to_block(next);
        self.builder.seal_block(next);
    }

    /// Scalar buffers have no concurrent GC tracer. Update their live length
    /// with ordinary stores; reference buffers retain runtime atomic publication
    /// and barriers. No raw buffer survives the allocating slow path.
    pub(super) fn emit_scalar_array_resize(
        &mut self,
        array: Value,
        length: Value,
        width: u32,
    ) -> Value {
        use willow_abi::array_layout as layout;
        let inspect = self.builder.create_block();
        let fast = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.set_cold_block(slow);
        let done = self.builder.create_block();
        let null = self.builder.ins().icmp_imm_s(IntCC::Equal, array, 0);
        self.builder.ins().brif(null, slow, &[], inspect, &[]);
        self.builder.switch_to_block(inspect);
        self.builder.seal_block(inspect);
        let len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            array,
            layout::handle_offset(layout::H_LEN),
        );
        let cap = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            array,
            layout::handle_offset(layout::H_CAP),
        );
        let available = self.builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
        let next = self.builder.ins().iadd_imm_s(len, 1);
        let appending = self.builder.ins().icmp(IntCC::Equal, length, next);
        let available = self.builder.ins().band(available, appending);
        self.builder.ins().brif(available, fast, &[], slow, &[]);
        self.builder.switch_to_block(fast);
        self.builder.seal_block(fast);
        let ptr_ty = reference_type(self.module.target_config());
        let buffer = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::new(),
            array,
            layout::handle_offset(layout::H_BUF),
        );
        let offset = self.builder.ins().imul_imm_s(len, i64::from(width));
        let offset = if ptr_ty == types::I64 {
            offset
        } else {
            self.builder.ins().ireduce(ptr_ty, offset)
        };
        let slot = self.builder.ins().iadd(buffer, offset);
        let zero = self.builder.ins().iconst(array_storage_type(width), 0);
        self.builder.ins().store(
            MemFlagsData::new(),
            zero,
            slot,
            layout::BUFFER_HEADER_WORDS as i32 * layout::WORD_BYTES,
        );
        let next_len = self.builder.ins().iadd_imm_s(len, 1);
        self.builder
            .ins()
            .store(MemFlagsData::new(), next_len, buffer, 0);
        self.builder.ins().store(
            MemFlagsData::new(),
            next_len,
            array,
            layout::handle_offset(layout::H_LEN),
        );
        self.builder.ins().jump(done, &[]);

        self.builder.switch_to_block(slow);
        self.builder.seal_block(slow);
        // Also root frame-backed SSA receivers while runtime growth allocates;
        // nothing uses `array` after the call.
        self.emit_push_call_root(array);
        let mask = self.builder.ins().iconst(types::I64, -1);
        self.emit_void_runtime_call(rt::willow_array_resize, &[array, length, mask]);
        self.emit_pop_roots_n(1);
        self.roots.gc_root_count -= 1;
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(done);
        self.builder.seal_block(done);
        self.builder.ins().iconst(types::I8, 0)
    }

    pub(super) fn emit_flat_object_alloc(&mut self, class: &TypeId) -> Value {
        let layout = self
            .classes
            .object_layout(class, reference_type(self.module.target_config()).bytes())
            .expect("checked class layout");
        let type_id = self
            .classes
            .type_id(class)
            .expect("checked class runtime type id");
        let name = class.to_string();
        let ptr = self.emit_gc_alloc(GcLayoutMetadata::class(type_id, &layout, self.enum_infos));
        self.emit_store_class_descriptor(ptr, &name);
        self.reuse
            .lir_reuse
            .get_or_insert_with(Default::default)
            .fresh_object = Some(ptr);
        ptr
    }

    pub(super) fn emit_flat_field(
        &mut self,
        function: &LirFunction,
        object: &LirOperand,
        field: &str,
        object_ty: &Type,
    ) -> Value {
        let object = self.emit_lir_operand(function, object);
        if matches!(object_ty, Type::Generic(name, args) if crate::semantic::builtin_types::resolve_name(name) == Some(crate::semantic::builtin_types::BuiltinTypeId::Range) && args == &[Type::I64])
        {
            return self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                object,
                if field == "end" { 8 } else { 0 },
            );
        }
        let layout = self.lir_class_layout(object_ty);
        let (offset, field_ty) = layout.field(field).expect("checked field");
        self.builder.ins().load(
            self.classes
                .clif_type(reference_type(self.module.target_config()), field_ty),
            MemFlagsData::new(),
            object,
            offset as i32,
        )
    }

    pub(super) fn emit_flat_field_store(
        &mut self,
        function: &LirFunction,
        object: &LirOperand,
        field: &str,
        value: &LirOperand,
        object_ty: &Type,
    ) -> Value {
        let layout = self.lir_class_layout(object_ty);
        let (offset, target_ty) = layout.field(field).expect("checked field");
        let object = self.emit_lir_operand(function, object);
        let source_ty = Self::flat_operand_type(function, value);
        // Neither coercion into an inline interface pair nor
        // the store and its barrier reach a safepoint, so `object` stays
        // valid without a root.
        let value = self.emit_lir_operand(function, value);
        let value = self.coerce_to_target(value, &source_ty, target_ty);
        self.emit_gc_heap_store(
            object,
            offset as i32,
            value,
            target_ty,
            GcStoreDestination::ObjectField,
        );
        self.builder.ins().iconst(types::I64, 0)
    }

    pub(super) fn emit_flat_static_field(&mut self, class: &str, field: &str) -> Value {
        let class = self.static_call_class_name(class);
        let info = self
            .lookup_static_storage(&class, field)
            .expect("checked static property");
        let ptr_ty = reference_type(self.module.target_config());
        let global = self
            .module
            .declare_data_in_func(info.data_id, self.builder.func);
        let address = self.builder.ins().symbol_value(ptr_ty, global);
        let value = self.builder.ins().load(
            self.classes
                .clif_type(reference_type(self.module.target_config()), &info.ty),
            MemFlagsData::new(),
            address,
            0,
        );
        if let Some(length) = info.array_length {
            let len = self.builder.ins().iconst(types::I64, length as i64);
            self.reuse
                .lir_reuse
                .get_or_insert_with(Default::default)
                .arrays
                .insert(
                    value,
                    super::transient_roots::ArrayFacts { len, buffer: None },
                );
        }
        value
    }

    pub(super) fn emit_flat_static_store(
        &mut self,
        function: &LirFunction,
        class: &str,
        field: &str,
        value: &LirOperand,
    ) -> Value {
        let class = self.static_call_class_name(class);
        let info = self
            .lookup_static_storage(&class, field)
            .expect("checked static property");
        let source_ty = Self::flat_operand_type(function, value);
        let value = self.emit_lir_operand(function, value);
        let value = self.coerce_to_target(value, &source_ty, &info.ty);
        let ptr_ty = reference_type(self.module.target_config());
        let global = self
            .module
            .declare_data_in_func(info.data_id, self.builder.func);
        let address = self.builder.ins().symbol_value(ptr_ty, global);
        self.emit_gc_heap_store(
            address,
            0,
            value,
            &info.ty,
            GcStoreDestination::GlobalStatic,
        );
        self.builder.ins().iconst(types::I64, 0)
    }

    pub(super) fn emit_flat_constructor_call(
        &mut self,
        function: &LirFunction,
        object: &LirOperand,
        class: &TypeId,
        args: &[LirOperand],
        arg_types: &[Type],
        span: Span,
    ) -> Value {
        let ptr = self.emit_lir_operand(function, object);
        // Only the `init` call below consumes `ptr`. Operand evaluation and
        // coercions in between reach no GC point: `coerce_to_target` builds
        // inline interface pairs without allocating.
        self.emit_push_call_root(ptr);
        let mangled = class_method_symbol_name(self.known_modules, &class.to_string(), "init");
        let init_fid = self
            .func_ids
            .get(&mangled)
            .copied()
            .expect("explicit constructor call has an init method");
        let params = self.method_param_types(&mangled);
        let mut call_args = vec![ptr];
        let (values, argument_roots) = self.emit_flat_call_operands(function, args);
        let mut roots = 1 + argument_roots;
        for (index, (operand, value)) in args.iter().zip(values).enumerate() {
            let source_ty = &arg_types[index];
            let target_ty = params
                .as_ref()
                .and_then(|params| params.get(index))
                .unwrap_or(source_ty);
            let reference = matches!(operand, LirOperand::Reference { .. });
            let value = if reference {
                value
            } else {
                self.coerce_to_target(value, source_ty, target_ty)
            };
            // Coerced values are new SSA values not held by the source locals;
            // root them for the constructor, which re-roots its parameters.
            if !reference && is_gc_managed(target_ty, self.enum_infos) {
                self.emit_push_call_root(value);
                roots += 1;
            }
            call_args.push(value);
        }
        let init_ref = self
            .module
            .declare_func_in_func(init_fid, self.builder.func);
        let pushed = self.emit_callstack_push("init", span);
        let panic_depth = self.emit_pre_user_call_panic_depth(&mangled);
        self.builder.ins().call(init_ref, &call_args);
        if pushed {
            self.emit_callstack_pop();
        }
        if args
            .iter()
            .any(|arg| matches!(arg, LirOperand::Reference { .. }))
        {
            self.emit_flat_reference_call_end();
        }
        if roots > 0 {
            self.emit_pop_roots_n(roots);
            self.roots.gc_root_count -= roots;
        }
        self.emit_post_willow_call_panic_check(panic_depth);
        self.builder.ins().iconst(types::I64, 0)
    }
}
