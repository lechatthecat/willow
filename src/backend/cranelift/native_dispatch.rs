//! Runtime-selected native calls bypass callee-frame construction. The guard
//! reads the same immutable dispatch slot as the call; virtual interface slots
//! resolve capability through the concrete object's class descriptor.
use super::*;
use crate::ir::lowered::{BlockId, LirBlock, LirLocalId, LirRvalue, SuspendOp, Terminator};
use willow_abi::dispatch_layout as abi;

pub(super) fn native_dispatch(
    block: &LirBlock,
    local: LirLocalId,
    value: &LirRvalue,
    classes: &ClassView<'_>,
) -> Option<(Option<LirLocalId>, BlockId)> {
    let Terminator::Suspend {
        operation:
            SuspendOp::AwaitTask {
                task,
                result,
                drive: Some(_),
                ..
            },
        resume,
    } = &block.terminator
    else {
        return None;
    };
    if *task != local {
        return None;
    }
    let dynamic = match value {
        LirRvalue::IndirectCall { .. } => true,
        LirRvalue::MethodCall {
            receiver_ty,
            method,
            super_class: None,
            ..
        } => class_name_for_object_type(receiver_ty).is_some_and(|class| {
            classes.is_interface(&class)
                || classes
                    .slots(&class.to_string())
                    .is_some_and(|slots| slots.slot_of(method).is_some())
        }),
        _ => false,
    };
    dynamic.then_some((*result, *resume))
}

pub(super) fn ordinary_call(value: &LirRvalue) -> LirRvalue {
    let mut call = value.clone();
    match &mut call {
        LirRvalue::IndirectCall { spawn, .. } | LirRvalue::MethodCall { spawn, .. } => {
            *spawn = false
        }
        _ => unreachable!("native dispatch requires an erased call"),
    }
    call
}

impl FuncGen<'_, '_> {
    pub(super) fn emit_native_dispatch_guard(
        &mut self,
        function: &crate::ir::lowered::LirFunction,
        value: &LirRvalue,
    ) -> cranelift_codegen::ir::Value {
        let pointer = reference_type(self.module.target_config());
        let capability = match value {
            LirRvalue::IndirectCall { callee, .. } => {
                let target = self.emit_lir_operand(function, callee);
                self.builder.ins().load(
                    pointer,
                    MemFlagsData::trusted(),
                    target,
                    (abi::CAPABILITY_WORD * pointer.bytes()) as i32,
                )
            }
            LirRvalue::MethodCall {
                receiver,
                receiver_ty,
                method,
                ..
            } => {
                let receiver = self.emit_lir_operand(function, receiver);
                let class = class_name_for_object_type(receiver_ty).expect("dynamic class");
                if self.classes.is_interface(&class) {
                    let info = self
                        .classes
                        .interface(&class)
                        .expect("interface declaration");
                    let slot = super::vtable_layout::slot_of(&self.classes, &info.name, method)
                        .expect("interface method");
                    let (object, table) = self.builder.ins().isplit(receiver);
                    let capability = self.builder.ins().load(
                        pointer,
                        MemFlagsData::trusted(),
                        table,
                        abi::method_entry_offset(slot as u32, abi::CAPABILITY_WORD, pointer.bytes())
                            as i32,
                    );
                    let virtual_slot = self.builder.ins().icmp_imm_u(
                        IntCC::UnsignedGreaterThanOrEqual,
                        capability,
                        abi::VIRTUAL_SLOT_BASE as i64,
                    );
                    let resolve = self.builder.create_block();
                    let direct = self.builder.create_block();
                    let merge = self.builder.create_block();
                    let merged = self.builder.append_block_param(merge, pointer);
                    self.builder
                        .ins()
                        .brif(virtual_slot, resolve, &[], direct, &[]);
                    self.builder.switch_to_block(direct);
                    self.builder.ins().jump(merge, &[capability.into()]);
                    self.builder.switch_to_block(resolve);
                    let descriptor =
                        self.builder
                            .ins()
                            .load(pointer, MemFlagsData::trusted(), object, 0);
                    let base = self
                        .builder
                        .ins()
                        .iconst(pointer, abi::VIRTUAL_SLOT_BASE as i64);
                    let slot = self.builder.ins().isub(capability, base);
                    let stride = self
                        .builder
                        .ins()
                        .iconst(pointer, (abi::CLASS_SLOT_WORDS * pointer.bytes()) as i64);
                    let offset = self.builder.ins().imul(slot, stride);
                    let address = self.builder.ins().iadd(descriptor, offset);
                    let capability = self.builder.ins().load(
                        pointer,
                        MemFlagsData::trusted(),
                        address,
                        (abi::CLASS_ID_BYTES + abi::CAPABILITY_WORD * pointer.bytes()) as i32,
                    );
                    self.builder.ins().jump(merge, &[capability.into()]);
                    self.builder.switch_to_block(merge);
                    self.builder.seal_block(direct);
                    self.builder.seal_block(resolve);
                    self.builder.seal_block(merge);
                    merged
                } else {
                    let slot = self
                        .classes
                        .slots(&class.to_string())
                        .and_then(|slots| slots.slot_of(method))
                        .expect("virtual method");
                    let descriptor =
                        self.builder
                            .ins()
                            .load(pointer, MemFlagsData::trusted(), receiver, 0);
                    self.builder.ins().load(
                        pointer,
                        MemFlagsData::trusted(),
                        descriptor,
                        (abi::class_slot_offset(slot as u32, pointer.bytes())
                            + abi::CAPABILITY_WORD * pointer.bytes())
                            as i32,
                    )
                }
            }
            _ => unreachable!("classified dynamic call"),
        };
        self.builder
            .ins()
            .icmp_imm_u(IntCC::Equal, capability, abi::NATIVE as i64)
    }
}
