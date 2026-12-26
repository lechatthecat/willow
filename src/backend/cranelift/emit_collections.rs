use super::emit_interface::collection_elem_kind;
use super::*;
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;
use cranelift_codegen::ir::{InstBuilder, types};
use willow_abi::runtime_symbols::names as rt;

impl<'a, 'b> FuncGen<'a, 'b> {
    pub(super) fn emit_map_get_value(
        &mut self,
        receiver: cranelift_codegen::ir::Value,
        key: cranelift_codegen::ir::Value,
        key_ref: cranelift_codegen::ir::Value,
        value_ty: &Type,
        remove: bool,
    ) -> cranelift_codegen::ir::Value {
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            8,
            0,
        ));
        let ptr_ty = reference_type(self.module.target_config());
        let address = self.builder.ins().stack_addr(ptr_ty, slot, 0);
        let tag = self.emit_value_runtime_call(
            if remove {
                rt::willow_map_remove_into
            } else {
                rt::willow_map_get_into
            },
            &[receiver, key, key_ref, address],
        );
        let payload = self.stack_load(types::I64, slot);
        self.emit_option_from_tag_payload(tag, payload, value_ty)
    }

    pub(super) fn emit_map_get_or_value(
        &mut self,
        receiver: cranelift_codegen::ir::Value,
        key: cranelift_codegen::ir::Value,
        key_ref: cranelift_codegen::ir::Value,
        value_ty: &Type,
        (default, default_ty, default_root): (
            cranelift_codegen::ir::Value,
            &Type,
            Option<cranelift_codegen::ir::StackSlot>,
        ),
    ) -> cranelift_codegen::ir::Value {
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            8,
            3,
        ));
        let ptr_ty = reference_type(self.module.target_config());
        let address = self.builder.ins().stack_addr(ptr_ty, slot, 0);
        let tag = self
            .emit_value_runtime_call(rt::willow_map_get_into, &[receiver, key, key_ref, address]);
        let result = self.builder.declare_var(clif_type(ptr_ty, value_ty));
        let present = self.builder.create_block();
        let missing = self.builder.create_block();
        let done = self.builder.create_block();
        self.builder.ins().brif(tag, missing, &[], present, &[]);
        self.builder.switch_to_block(present);
        self.builder.seal_block(present);
        let payload = self.stack_load(types::I64, slot);
        let value = self.emit_from_storage_word(payload, value_ty);
        self.builder.def_var(result, value);
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(missing);
        self.builder.seal_block(missing);
        // The lookup ABI may reach a GC point on its fault path. Reload the
        // eager default before coercion so reference and pair payloads stay current.
        let default = match default_root {
            Some(root) => self.emit_reload_root(root, default),
            None => default,
        };
        let default = self.coerce_to_target(default, default_ty, value_ty);
        self.builder.def_var(result, default);
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(done);
        self.builder.seal_block(done);
        self.builder.use_var(result)
    }

    /// Receive from a channel. `closed_aware` (`recv_opt`, close-aware receive)
    /// yields `Option<elem_ty>`, `None` once the channel is closed and
    /// drained; otherwise a closed-empty receive raises in the runtime.
    pub(super) fn emit_channel_recv(
        &mut self,
        channel: cranelift_codegen::ir::Value,
        elem_ty: &Type,
        closed_aware: bool,
    ) -> cranelift_codegen::ir::Value {
        if closed_aware {
            let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                8,
                0,
            ));
            let ptr_ty = reference_type(self.module.target_config());
            let address = self.builder.ins().stack_addr(ptr_ty, slot, 0);
            let tag =
                self.emit_value_runtime_call(rt::willow_channel_recv_opt_into, &[channel, address]);
            let payload = self.stack_load(types::I64, slot);
            return self.emit_option_from_tag_payload(tag, payload, elem_ty);
        }
        let runtime = channel_runtime_symbol(
            elem_ty,
            [
                rt::willow_channel_recv_i64,
                rt::willow_channel_recv_bool,
                rt::willow_channel_recv_f64,
                rt::willow_channel_recv_ptr,
            ],
        );
        let value = self.emit_value_runtime_call(runtime, &[channel]);
        if self.is_inline_pair(elem_ty) || elem_ty.scalar_layout().is_some_and(|l| l.bits < 64) {
            self.emit_from_storage_word(value, elem_ty)
        } else {
            value
        }
    }

    /// Fused receive of a `recv` suspension: `willow_channel_recv_take`
    /// answers 1 (taken), 2 (closed and drained) or 0 (parked), and on 1 the
    /// taken storage word is in the returned slot.
    pub(super) fn emit_channel_recv_take(
        &mut self,
        channel: cranelift_codegen::ir::Value,
    ) -> (
        cranelift_codegen::ir::Value,
        cranelift_codegen::ir::StackSlot,
    ) {
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            8,
            0,
        ));
        let ptr_ty = reference_type(self.module.target_config());
        let address = self.builder.ins().stack_addr(ptr_ty, slot, 0);
        let status =
            self.emit_value_runtime_call(rt::willow_channel_recv_take, &[channel, address]);
        (status, slot)
    }

    /// The value of a receive from the storage word the fused take wrote:
    /// the element, or `Some(element)` for a close-aware receive.
    pub(super) fn emit_channel_taken_value(
        &mut self,
        slot: cranelift_codegen::ir::StackSlot,
        elem_ty: &Type,
        closed_aware: bool,
    ) -> cranelift_codegen::ir::Value {
        let payload = self.stack_load(types::I64, slot);
        if !closed_aware {
            return self.emit_from_storage_word(payload, elem_ty);
        }
        let option = Builtin::Option.apply(vec![elem_ty.clone()]);
        if super::option_repr::is_scalar_pair(&option) {
            let some = self.builder.ins().iconst(types::I64, 0);
            return self.emit_pair(some, payload);
        }
        let payload = self.emit_from_storage_word(payload, elem_ty);
        self.emit_alloc_option_some(elem_ty, payload)
    }

    /// Build an `Option<value_ty>` from a runtime tag (0 `Some`, nonzero
    /// `None`) and the `Some` payload's storage word.
    fn emit_option_from_tag_payload(
        &mut self,
        tag: cranelift_codegen::ir::Value,
        payload: cranelift_codegen::ir::Value,
        value_ty: &Type,
    ) -> cranelift_codegen::ir::Value {
        let ptr_ty = reference_type(self.module.target_config());
        let option = Builtin::Option.apply(vec![value_ty.clone()]);
        if super::option_repr::is_scalar_pair(&option) {
            return self.emit_pair(tag, payload);
        }
        let result = self.builder.declare_var(clif_type(ptr_ty, &option));
        let some = self.builder.create_block();
        let none = self.builder.create_block();
        let done = self.builder.create_block();
        self.builder.ins().brif(tag, none, &[], some, &[]);
        self.builder.switch_to_block(some);
        self.builder.seal_block(some);
        let payload = self.emit_from_storage_word(payload, value_ty);
        let value = self.emit_alloc_option_some(value_ty, payload);
        self.builder.def_var(result, value);
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(none);
        self.builder.seal_block(none);
        let value = self.emit_alloc_option_none(value_ty);
        self.builder.def_var(result, value);
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(done);
        self.builder.seal_block(done);
        self.builder.use_var(result)
    }

    /// Allocate a map with immutable layout and GC metadata from its checked type.
    pub(super) fn emit_map_new(
        &mut self,
        key: &Type,
        value: &Type,
    ) -> cranelift_codegen::ir::Value {
        let key_kind = self
            .builder
            .ins()
            .iconst(types::I64, collection_elem_kind(key).unwrap_or(4));
        let value_kind = self
            .builder
            .ins()
            .iconst(types::I64, collection_elem_kind(value).unwrap_or(4));
        let value_is_ref = self.builder.ins().iconst(
            types::I64,
            i64::from(super::type_helpers::storage_is_gc_managed(
                value,
                self.enum_infos,
            )),
        );
        let constructor = if self.suspension.lir_confined_maps {
            rt::willow_map_new_local
        } else {
            rt::willow_map_new
        };
        self.emit_value_runtime_call(constructor, &[key_kind, value_kind, value_is_ref])
    }
}
