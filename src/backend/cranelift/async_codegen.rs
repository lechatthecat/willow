//! Async / cooperative-scheduler codegen for the Cranelift backend (extracted
//! from `mod.rs`): cooperative `main`/leaf compilation and the await / coop
//! statement / select / range-for lowering. `pub(super)` so the main codegen
//! driver can call them; child-module access reaches private FuncGen/Codegen
//! state.

use crate::ir::ir_variants;
use crate::ir::lowered::{LirDeferId, LirFunction, LirInst, LirLocalId, SuspendOp, Terminator};
use crate::parser::ast::Modifiers;
use crate::qualified_name::QualifiedName;
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;
use anyhow::Result;
use cranelift_codegen::ir::{InstBuilder, MemFlagsData, condcodes::IntCC, types};
use cranelift_frontend::Switch;
use cranelift_module::Module;
use willow_abi::runtime_symbols::names as rt;

use super::*;

#[cfg(test)]
std::thread_local! {
    static CALLBACK_WORK: std::cell::Cell<(usize, usize, usize, usize)> = const {
        std::cell::Cell::new((0, 0, 0, 0))
    };
    // Capture lookups, cancellation-map entries indexed, snapshot restores.
    static DEFER_BINDING_WORK: std::cell::Cell<(usize, usize, usize)> = const {
        std::cell::Cell::new((0, 0, 0))
    };
}

#[cfg(test)]
pub(super) fn count_callback_binding() {
    CALLBACK_WORK.with(|work| {
        let (visits, callbacks, copies, bindings) = work.get();
        work.set((visits, callbacks, copies, bindings + 1));
    });
}

/// C-ABI status codes returned by the scheduler-aware lock entry points. Both
/// compiler and runtime derive them from `willow_abi`.
const MUTEX_STATUS_ACQUIRED: i64 = willow_abi::LockAcquireStatus::Acquired as i64;

const MUTEX_STATUS_PENDING: i64 = willow_abi::LockAcquireStatus::Pending as i64;

/// Body-specific inputs to the shared cooperative poll-function builder.
struct CoopPollBody<'a> {
    current_class: Option<&'a str>,
    lir: &'a LirFunction,
    result_offset: Option<i32>,
    cleanup_selector: Option<i32>,
    lir_defer_offsets: HashMap<LirDeferId, i32>,
    lir_send_offsets: HashMap<LirLocalId, i32>,
    cleanup: Option<(&'a LirFunction, bool)>,
    /// Locals whose call starts a direct-await callee, computed once per body.
    direct_await_calls: std::rc::Rc<HashSet<LirLocalId>>,
    boundary: Option<(
        LirLocalId,
        &'a crate::ir::lowered::LirRvalue,
        crate::diagnostics::Span,
    )>,
}

/// Locals that receive the callee frame of a direct `await f(..)`: the awaited
/// task locals plus the `Compute` temporaries copied into them. One pass over
/// the body, shared by the poll function and its boundary callbacks.
fn direct_await_call_locals(lir: &LirFunction) -> HashSet<LirLocalId> {
    use crate::ir::lowered::LirOperand;
    let mut calls: HashSet<LirLocalId> = lir
        .blocks
        .iter()
        .filter_map(|block| match &block.terminator {
            Terminator::Suspend {
                operation:
                    SuspendOp::AwaitTask {
                        task,
                        drive: Some(_),
                        ..
                    },
                ..
            } => Some(*task),
            _ => None,
        })
        .collect();
    if calls.is_empty() {
        return calls;
    }
    let sources: Vec<LirLocalId> = lir
        .blocks
        .iter()
        .flat_map(|block| &block.instrs)
        .filter_map(|inst| match inst {
            LirInst::Let {
                local,
                value: LirOperand::Local(source),
                ..
            }
            | LirInst::Assign {
                local,
                value: LirOperand::Local(source),
                ..
            } if calls.contains(local) => Some(*source),
            _ => None,
        })
        .collect();
    calls.extend(sources);
    calls
}

/// Physical frame details the generated async-main driver shares with its poll
/// function. Result main reserves slot 0; void main does not.
pub(super) struct CoopMainDriverFrame {
    slot_count: i64,
    mask: i64,
    bitmap: Vec<u64>,
    first_param_slot: usize,
    main_result: Option<(i32, Type)>,
}

type LirAsyncLayoutPlan = (
    AsyncFrameLayout,
    HashMap<LirLocalId, i32>,
    HashMap<LirDeferId, i32>,
    HashMap<LirLocalId, i32>,
    Option<i32>,
);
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

/// Poll-function return codes (`fn(frame) -> i32`).
const RUNTIME_POLL_PENDING: i64 = willow_abi::RuntimePollResult::Pending as i64;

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

    /// Turn the LIR-owned logical frame into the runtime's physical data-slot
    /// layout. The returned identity map is keyed only by `LirLocalId`; the
    /// optional spans on physical slots are diagnostic metadata only.
    #[allow(
        clippy::too_many_lines,
        reason = "one physical-frame plan assigns reserved ABI words, shared local slots and send/defer scratch offsets against the same slot vector, keeping offset and GC-mask consistency visible"
    )]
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
        let frame_all = willow_abi::settings::async_frame_all()
            || lir
                .blocks
                .iter()
                .flat_map(|block| &block.instrs)
                .any(|inst| match inst {
                    LirInst::Defer { .. } => true,
                    LirInst::Compute { value, .. } => {
                        super::lir_gen::task_stack_boundary(value)
                            && !matches!(value, crate::ir::lowered::LirRvalue::Print { .. })
                    }
                    ir_variants!(
                        LirInst;
                        Let, Assign, EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation,
                        ClearScopeRoots, SelectInit, SelectProbe, SelectPick, SelectUnregister,
                        SelectCommit, ReleaseLock, MatchTest, MatchBind, Unsupported
                    ) => false,
                });
        let selected: Vec<_> = if frame_all {
            lir.locals
                .iter()
                .filter(|local| {
                    !local.parameter
                        && (local.is_gc_owner() || !matches!(local.ty, Type::Void | Type::Never))
                })
                .map(|local| local.id)
                .collect()
        } else {
            lir.async_frame.slots.clone()
        };
        let mut pair_representatives = std::collections::HashSet::new();
        for (local, slot) in &lir.async_frame.locals {
            let local = &lir.locals[local.0 as usize];
            if !local.is_gc_owner() && self.is_inline_pair(&local.ty) {
                pair_representatives.insert(lir.async_frame.slots[slot.index]);
            }
        }
        for local_id in &selected {
            let local = &lir.locals[local_id.0 as usize];
            if local.parameter {
                continue;
            }
            let index = reserved.len();
            offsets.insert(
                local.id,
                async_frame_slot_offset(
                    index,
                    reference_type(self.output.module.target_config()).bytes(),
                ),
            );
            reserved.push(AsyncFrameSlot {
                storage_kind: local.storage_kind,
                source_span: local.source_span,
                name: local.name.clone(),
                ty: local.ty.clone(),
            });
            if (!local.is_gc_owner() && self.is_inline_pair(&local.ty))
                || pair_representatives.contains(local_id)
            {
                reserved.push(AsyncFrameSlot::scalar_padding());
            }
        }
        if !frame_all {
            // Every logical occupant uses its representative's physical slot.
            for (local, slot) in &lir.async_frame.locals {
                let representative = lir.async_frame.slots[slot.index];
                offsets.insert(*local, offsets[&representative]);
            }
            // Printing runs on a resumable task stack, but its preceding LIR
            // preemption edge already frames source locals needed afterwards.
            // Only its operand can be newly produced after that edge. Keep
            // such temporaries in exclusive slots: the logical layout has no
            // interference proof for them. Do not frame unrelated dead locals.
            for instruction in lir.blocks.iter().flat_map(|block| &block.instrs) {
                if let LirInst::Compute {
                    value:
                        crate::ir::lowered::LirRvalue::Print {
                            value: crate::ir::lowered::LirOperand::Local(id),
                            ..
                        },
                    ..
                } = instruction
                {
                    offsets.entry(*id).or_insert_with(|| {
                        let local = &lir.locals[id.0 as usize];
                        let offset = async_frame_slot_offset(
                            reserved.len(),
                            reference_type(self.output.module.target_config()).bytes(),
                        );
                        reserved.push(AsyncFrameSlot {
                            storage_kind: local.storage_kind,
                            source_span: local.source_span,
                            name: local.name.clone(),
                            ty: local.ty.clone(),
                        });
                        if !local.is_gc_owner() && self.is_inline_pair(&local.ty) {
                            reserved.push(AsyncFrameSlot::scalar_padding());
                        }
                        offset
                    });
                }
            }
        }
        let mut send_offsets = HashMap::new();
        for block in &lir.blocks {
            if let crate::ir::lowered::Terminator::Suspend {
                operation: crate::ir::lowered::SuspendOp::ChannelSend { value, elem_ty, .. },
                ..
            } = &block.terminator
                && self.is_inline_pair(elem_ty)
            {
                send_offsets.entry(*value).or_insert_with(|| {
                    let offset = async_frame_slot_offset(
                        reserved.len(),
                        reference_type(self.output.module.target_config()).bytes(),
                    );
                    reserved.push(AsyncFrameSlot {
                        storage_kind: crate::ir::lowered::LirStorageKind::GcOwner,
                        source_span: None,
                        name: format!("__send_box_{}", value.0),
                        ty: Type::I64,
                    });
                    offset
                });
            }
        }
        let mut defer_sites: Vec<_> = lir
            .blocks
            .iter()
            .flat_map(|block| &block.instrs)
            .filter_map(|inst| match inst {
                LirInst::Defer { id, span, .. } => Some((*id, *span)),
                ir_variants!(
                    LirInst;
                    Compute, Let, Assign, EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation,
                    ClearScopeRoots, SelectInit, SelectProbe, SelectPick, SelectUnregister,
                    SelectCommit, ReleaseLock, MatchTest, MatchBind, Unsupported
                ) => None,
            })
            .collect();
        defer_sites.sort_unstable_by_key(|(id, _)| *id);
        defer_sites.dedup_by_key(|(id, _)| *id);
        let mut defer_offsets = HashMap::new();
        for (id, span) in defer_sites {
            let index = reserved.len();
            defer_offsets.insert(
                id,
                async_frame_slot_offset(
                    index,
                    reference_type(self.output.module.target_config()).bytes(),
                ),
            );
            reserved.push(AsyncFrameSlot {
                storage_kind: crate::ir::lowered::LirStorageKind::Value,
                source_span: Some(span),
                name: format!("__lir_defer_flag_{}", id.0),
                ty: Type::I64,
            });
        }
        let cleanup_selector = (!defer_offsets.is_empty()).then(|| {
            let offset = async_frame_slot_offset(
                reserved.len(),
                reference_type(self.output.module.target_config()).bytes(),
            );
            reserved.push(AsyncFrameSlot {
                storage_kind: crate::ir::lowered::LirStorageKind::Value,
                source_span: None,
                name: "__cleanup_selector".into(),
                ty: Type::I64,
            });
            offset
        });
        let layout = AsyncFrameLayout::try_new(reserved, &self.enum_infos)?;
        Ok((
            layout,
            offsets,
            defer_offsets,
            send_offsets,
            cleanup_selector,
        ))
    }

    /// Cooperative-async lowering:
    /// compile `async fn main` as a SUSPENDING poll function driven
    /// by the cooperative scheduler. `willow_user_main` becomes a driver that
    /// allocates the frame, spawns the poll fn as a task, and runs the scheduler;
    /// the poll fn is a state machine whose `await sleep(n)` points store the
    /// next state in the frame's state word (offset 0), call `willow_sched_sleep`,
    /// and return Pending — the timer-aware run loop resumes it.
    pub(super) fn compile_cooperative_main(
        &mut self,
        name: &str,
        f: &FunctionDecl,
        lir: LirFunction,
    ) -> Result<()> {
        // Declare the poll fn `fn(frame: i64) -> i32`.
        let poll_symbol = poll_symbol(USER_MAIN_SYMBOL);
        let mut poll_sig = self.output.module.make_signature();
        poll_sig.params.push(AbiParam::new(reference_type(
            self.output.module.target_config(),
        )));
        poll_sig.returns.push(AbiParam::new(types::I32));
        let poll_fid =
            self.output
                .module
                .declare_function(&poll_symbol, Linkage::Local, &poll_sig)?;
        self.func_ids.insert(poll_symbol.clone(), poll_fid);

        // A Result-returning main publishes its value in slot 0 for the driver
        // to inspect after the poll task completes. Void main keeps the
        // historical layout with params beginning at slot 0.
        let main_result_err_ty = main_result_err_type(f);
        let mut slots = Vec::new();
        let result_offset = main_result_err_ty.as_ref().map(|_| {
            slots.push(AsyncFrameSlot {
                storage_kind: crate::ir::lowered::LirStorageKind::Value,
                source_span: Some(f.span),
                name: "__result".to_string(),
                ty: f.return_type.clone().into(),
            });
            async_frame_slot_offset(
                FRAME_SLOT_RESULT,
                reference_type(self.output.module.target_config()).bytes(),
            )
        });
        let first_param_slot = slots.len();

        // Frame-back params and EVERY local (GC and non-GC) so they survive
        // suspension; only GC-managed slots are in `gc_slot_mask` (traced), so
        // non-GC slots hold plain scalars (cooperative suspension slice 3b).
        slots.extend(f.params.iter().map(|p| AsyncFrameSlot {
            storage_kind: crate::ir::lowered::LirStorageKind::Value,
            source_span: Some(p.span),
            name: p.name.clone(),
            ty: p.ty.clone().into(),
        }));
        let (layout, lir_offsets, lir_defer_offsets, lir_send_offsets, cleanup_selector) =
            self.lir_async_layout(&lir, slots, first_param_slot)?;
        let parameter_offsets: Vec<_> = lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .map(|local| lir_offsets[&local.id])
            .collect();
        self.record_async_frame_size_warning(&f.name, f.span, &layout);
        let slot_count = layout.slot_count() as i64;
        let mask = layout.gc_slot_mask as i64;
        let param_bindings: Vec<_> = lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .enumerate()
            .map(|(i, local)| {
                (
                    local.name.clone(),
                    VarStorage::async_local(local, parameter_offsets[i]),
                )
            })
            .collect();

        self.compile_coop_main_driver(
            name,
            &poll_symbol,
            &f.params,
            CoopMainDriverFrame {
                slot_count,
                mask,
                bitmap: layout.gc_payload_bitmap.clone(),
                first_param_slot: if main_result_err_ty.as_ref().is_some_and(|err| {
                    self.is_inline_pair(&Builtin::Result.apply(vec![Type::Void, err.clone()]))
                }) {
                    3
                } else {
                    first_param_slot
                },
                main_result: result_offset.zip(main_result_err_ty.clone()),
            },
        )?;
        self.compile_coop_main_poll(
            &poll_symbol,
            f,
            HashMap::new(),
            lir_offsets,
            &param_bindings,
            CoopPollBody {
                direct_await_calls: std::rc::Rc::new(direct_await_call_locals(&lir)),
                boundary: None,
                cleanup: None,
                current_class: None,
                lir: &lir,
                result_offset,
                cleanup_selector,
                lir_defer_offsets,
                lir_send_offsets,
            },
        )?;
        Ok(())
    }

    /// Cooperative task lowering: compile `name`
    /// as a CONSTRUCTOR (its public symbol: alloc a frame whose slot 0 is the
    /// RESULT and slot 1 is TASK_ID, spawn the poll fn as a task, return the
    /// frame ptr) plus a suspending poll fn whose `return v` stores `v` at the
    /// RESULT slot. The returned frame is the language-level `Task<T>`.
    pub(super) fn compile_cooperative_leaf(
        &mut self,
        name: &str,
        f: &FunctionDecl,
        lir: LirFunction,
    ) -> Result<()> {
        self.compile_cooperative_task(name, f, lir, None, &f.name)
    }

    /// Cooperative async method lowering: compile the method symbol itself as a
    /// task constructor with normal method ABI (`self`, params...) -> `Task<T>`,
    /// then compile a poll fn that binds `self`/params from the async frame.
    pub(super) fn compile_cooperative_method(
        &mut self,
        class_name: &str,
        mangled: &str,
        m: &MethodDecl,
        lir: LirFunction,
    ) -> Result<()> {
        let poll_decl = FunctionDecl {
            requires: Vec::new(),
            ensures: Vec::new(),
            effect_contracts: Vec::new(),
            return_type_span: None,
            type_params: Vec::new(),
            name: QualifiedName::join(
                QualifiedName::new(class_name)
                    .strip_qualifier(crate::semantic::ids::LOCAL_NAMESPACE)
                    .unwrap_or(class_name),
                &m.name,
            ),
            modifiers: Modifiers::ASYNC | (m.modifiers & Modifiers::PUBLIC),
            params: m.params.clone(),
            return_type: m.return_type.clone(),
            body: Block {
                id: crate::parser::ast::BodyId::fresh(),
                stmts: Vec::new(),
                span: m.span,
            },
            span: m.span,
            rust_bridge: None,
            constant: None,
        };
        self.compile_cooperative_task(
            mangled,
            &poll_decl,
            lir,
            Some((class_name, m.is_static())),
            &QualifiedName::join(class_name, &m.name),
        )
    }

    /// Shared constructor, poll and cancellation lowering. `method` supplies
    /// the class context and static flag; methods always reserve an ABI receiver
    /// argument, but only instance methods store a receiver in the frame.
    #[allow(
        clippy::too_many_lines,
        reason = "constructor, poll and cancellation entry points share one computed frame layout and parameter bindings; their declaration and emission order keeps the task ABI consistent"
    )]
    fn compile_cooperative_task(
        &mut self,
        name: &str,
        f: &FunctionDecl,
        lir: LirFunction,
        method: Option<(&str, bool)>,
        warning_name: &str,
    ) -> Result<()> {
        let poll_symbol = coop_poll_symbol(name);
        let mut poll_sig = self.output.module.make_signature();
        poll_sig.params.push(AbiParam::new(reference_type(
            self.output.module.target_config(),
        )));
        poll_sig.returns.push(AbiParam::new(types::I32));
        let poll_fid =
            self.output
                .module
                .declare_function(&poll_symbol, Linkage::Local, &poll_sig)?;
        self.func_ids.insert(poll_symbol.clone(), poll_fid);
        // Cancellation cleanup entry, defined after the poll
        // fn (it needs the defer sites collected while emitting the body).
        let cancel_symbol = coop_cancel_symbol(name);
        let mut cancel_sig = self.output.module.make_signature();
        cancel_sig.params.push(AbiParam::new(reference_type(
            self.output.module.target_config(),
        )));
        let cancel_fid =
            self.output
                .module
                .declare_function(&cancel_symbol, Linkage::Local, &cancel_sig)?;

        // Frame layout: slot 0 = RESULT (return type), slot 1 = TASK_ID (the
        // scheduler task id, i64 non-GC, so an AWAITER can willow_sched_await it),
        // slots 2.. = params, then locals and call-await scratch slots. GC mask
        // marks GC-ref slots only.
        let mut slots = vec![
            AsyncFrameSlot {
                storage_kind: crate::ir::lowered::LirStorageKind::Value,
                source_span: Some(f.span),
                name: "__result".to_string(),
                ty: f.return_type.clone().into(),
            },
            AsyncFrameSlot {
                storage_kind: crate::ir::lowered::LirStorageKind::Value,
                source_span: None,
                name: "__task_id".to_string(),
                ty: Type::I64,
            },
        ];
        let receiver_class = method
            .filter(|(_, is_static)| !is_static)
            .map(|(class, _)| class);
        if let Some(class_name) = receiver_class {
            slots.push(AsyncFrameSlot {
                storage_kind: crate::ir::lowered::LirStorageKind::Value,
                source_span: None,
                name: "self".to_string(),
                ty: Type::Named(class_name.to_string().into()),
            });
        }
        for p in &f.params {
            slots.push(AsyncFrameSlot {
                storage_kind: crate::ir::lowered::LirStorageKind::Value,
                source_span: Some(p.span),
                name: p.name.clone(),
                ty: p.ty.clone().into(),
            });
        }
        // Lowered parameters always start at slot 2: instance methods include
        // the receiver as their first lowered parameter. Locals follow the
        // parameters, frame-backed across suspensions and keyed by LirLocalId.
        let (layout, lir_offsets, lir_defer_offsets, lir_send_offsets, cleanup_selector) =
            self.lir_async_layout(&lir, slots, 2)?;
        let parameter_offsets: Vec<_> = lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .map(|local| lir_offsets[&local.id])
            .collect();
        self.record_async_frame_size_warning(warning_name, f.span, &layout);
        let slot_count = layout.slot_count() as i64;
        let mask = layout.gc_slot_mask as i64;
        let result_offset = async_frame_slot_offset(
            FRAME_SLOT_RESULT,
            reference_type(self.output.module.target_config()).bytes(),
        );
        let task_id_offset = async_frame_slot_offset(
            FRAME_SLOT_TASK_ID,
            reference_type(self.output.module.target_config()).bytes(),
        );
        let self_offset = receiver_class.map(|_| parameter_offsets[0]);
        let param_base = usize::from(receiver_class.is_some());
        let abi_param_base = usize::from(method.is_some());
        let param_bindings: Vec<_> = lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .enumerate()
            .map(|(i, local)| {
                (
                    local.name.clone(),
                    VarStorage::async_local(local, parameter_offsets[i]),
                )
            })
            .collect();

        // Constructor = the fn's public symbol: alloc frame, store args into the
        // param slots, spawn the poll task, return the frame ptr (the Task).
        let ctor_fid = self.func_ids[name];
        let mut ctx = self.output.module.make_context();
        let mut sig = self.output.module.make_signature();
        if method.is_some() {
            // Static methods retain the dummy receiver in their public ABI.
            sig.params.push(AbiParam::new(reference_type(
                self.output.module.target_config(),
            )));
        }
        for p in &f.params {
            sig.params.push(AbiParam::new(param_abi_type(
                p,
                reference_type(self.output.module.target_config()),
                self.classes(),
            )));
        }
        sig.returns.push(AbiParam::new(reference_type(
            self.output.module.target_config(),
        )));
        ctx.func.signature = sig;
        ctx.func.name = UserFuncName::user(0, ctor_fid.as_u32());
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
        // Store args into their param slots (slots 2..) before spawning (no
        // allocation happens between alloc and spawn, so the unrooted frame is
        // safe).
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
        for (i, p) in f.params.iter().enumerate() {
            let arg = builder.block_params(entry)[abi_param_base + i];
            let off = parameter_offsets[param_base + i];
            if matches!(p.mode, ParamMode::Reference { .. }) {
                let ptr_ty = reference_type(self.output.module.target_config());
                let base = builder.ins().load(ptr_ty, MemFlagsData::new(), arg, 0);
                let offset = builder.ins().load(ptr_ty, MemFlagsData::new(), arg, 8);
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
        let poll_ref = self
            .output
            .module
            .declare_func_in_func(poll_fid, builder.func);
        let poll_addr = builder
            .ins()
            .func_addr(reference_type(self.output.module.target_config()), poll_ref);
        // Frame words of this function's direct-await sites. While one of
        // them holds a nested frame stack, cancelling this frame must unwind
        // that stack first, so such a function always gets a cleanup entry.
        let direct_stacks: Vec<i32> = lir
            .blocks
            .iter()
            .filter_map(|block| match &block.terminator {
                Terminator::Suspend {
                    operation:
                        SuspendOp::AwaitTask {
                            drive: Some(drive), ..
                        },
                    ..
                } => Some(lir_offsets[drive]),
                _ => None,
            })
            .collect();
        // No cleanup callback is needed for a task without deferred actions,
        // lexical locks or direct-await sites; cancellation must not allocate
        // a native stack just to invoke an empty callback.
        let has_cleanup = !direct_stacks.is_empty()
            || lir
                .blocks
                .iter()
                .flat_map(|block| &block.instrs)
                .any(|inst| {
                    matches!(
                        inst,
                        LirInst::Defer { .. } | LirInst::EnterDeferScope { lock: Some(_), .. }
                    )
                });
        let ptr = reference_type(self.output.module.target_config());
        let cancel_addr = if has_cleanup {
            let cancel_ref = self
                .output
                .module
                .declare_func_in_func(cancel_fid, builder.func);
            builder.ins().func_addr(ptr, cancel_ref)
        } else {
            builder.ins().iconst(ptr, 0)
        };
        // Only this frame's own cleanups decide here. Frames parked inside it
        // through a direct await are counted by the runtime while they are on
        // its nested stack, so a frame whose callee is not parked never pays
        // for a native cleanup stack.
        let native_cleanup = lir.blocks.iter().flat_map(|block| &block.instrs).any(|inst|
                matches!(inst, LirInst::Defer { body, .. } if super::lir_gen::cleanup_needs_task_stack(&body.function)));
        let needs_stack = builder.ins().iconst(types::I32, i64::from(native_cleanup));
        // The constructor's own address: a direct-await call site arms exactly
        // this address, so only that call starts the frame inside the caller.
        let this_ref = self
            .output
            .module
            .declare_func_in_func(ctor_fid, builder.func);
        let this_addr = builder.ins().func_addr(ptr, this_ref);
        let start_fid = self.func_id(rt::willow_frame_start);
        let start_ref = self
            .output
            .module
            .declare_func_in_func(start_fid, builder.func);
        // Record the scheduler task id in slot 1 (TASK_ID) so an awaiter can
        // wait on it; a frame started nested has no task and records 0.
        let start_call = builder.ins().call(
            start_ref,
            &[this_addr, poll_addr, frame, cancel_addr, needs_stack],
        );
        let task_id = builder.inst_results(start_call)[0];
        builder
            .ins()
            .store(MemFlagsData::trusted(), task_id, frame, task_id_offset);
        builder.ins().return_(&[frame]);
        builder.finalize(self.output.module.target_config());
        self.define_with_diagnostics(ctor_fid, &mut ctx)?;

        // Poll fn = the state machine; params are bound from their frame slots
        // and locals are frame-backed via `offsets`.
        let (sites, lock_sites) = self.compile_coop_main_poll(
            &poll_symbol,
            f,
            HashMap::new(),
            lir_offsets,
            &param_bindings,
            CoopPollBody {
                direct_await_calls: std::rc::Rc::new(direct_await_call_locals(&lir)),
                boundary: None,
                cleanup: None,
                current_class: method.map(|(class, _)| class),
                lir: &lir,
                result_offset: Some(result_offset),
                cleanup_selector,
                lir_defer_offsets,
                lir_send_offsets,
            },
        )?;
        let diagnostic_function = self.runtime_name(&f.name);
        self.compile_async_cancel_fn(
            cancel_fid,
            &diagnostic_function,
            &sites,
            &lock_sites,
            &direct_stacks,
        )?;
        Ok(())
    }

    /// `willow_user_main` driver: alloc frame, bind any main args, spawn the
    /// poll task, run the scheduler to completion.
    pub(super) fn compile_coop_main_driver(
        &mut self,
        name: &str,
        poll_symbol: &str,
        params: &[Param],
        frame_layout: CoopMainDriverFrame,
    ) -> Result<()> {
        let func_id = self.func_ids[name];
        let sig = self.output.module.make_signature(); // void, no params
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = sig;
        ctx.func.name = UserFuncName::user(0, func_id.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = builder.create_block();
        builder.switch_to_block(entry);
        builder.seal_block(entry);

        let barrier_fid = self.func_id(rt::willow_gc_write_barrier);
        let barrier_ref = self
            .output
            .module
            .declare_func_in_func(barrier_fid, builder.func);
        // Build `args` before the frame: each allocation may collect, and a
        // frame held only in a register would be unrooted across the second
        // one. The array is rooted across the frame allocation and reloaded.
        let ptr_ty = reference_type(self.output.module.target_config());
        let args_array = if let Some(param) = params.first() {
            debug_assert_eq!(param.name, "args");
            let arr_id = self.func_id(rt::willow_runtime_args_array);
            let arr_ref = self
                .output
                .module
                .declare_func_in_func(arr_id, builder.func);
            let arr_call = builder.ins().call(arr_ref, &[]);
            let arr = builder.inst_results(arr_call)[0];
            let slot = builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                ptr_ty.bytes(),
                0,
            ));
            builder.ins().stack_store(ptr_ty, arr, slot, 0);
            let addr = builder.ins().stack_addr(ptr_ty, slot, 0);
            let push_fid = self.func_id(rt::willow_push_root);
            let push_ref = self
                .output
                .module
                .declare_func_in_func(push_fid, builder.func);
            builder.ins().call(push_ref, &[addr]);
            Some(slot)
        } else {
            None
        };
        let frame = self.emit_async_frame_alloc(
            &mut builder,
            frame_layout.slot_count,
            frame_layout.mask,
            &frame_layout.bitmap,
        );
        if let Some(slot) = args_array {
            let arr = builder.ins().stack_load(ptr_ty, ptr_ty, slot, 0);
            let pop_fid = self.func_id(rt::willow_pop_roots);
            let pop_ref = self
                .output
                .module
                .declare_func_in_func(pop_fid, builder.func);
            let one = builder.ins().iconst(types::I32, 1);
            builder.ins().call(pop_ref, &[one]);
            emit_gc_heap_store_raw(
                &mut builder,
                Some(barrier_ref),
                frame,
                async_frame_slot_offset(frame_layout.first_param_slot, ptr_ty.bytes()),
                arr,
                GcStoreDestination::AsyncFrameSlot,
                MemFlagsData::trusted(),
            );
        }

        // The scheduler owns a frame root only until the poll task reaches a
        // terminal state. A Result main reads the frame after run_until
        // returns, so retain one native root across that handoff.
        if frame_layout.main_result.is_some() {
            let slot = builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                8,
                0,
            ));
            builder.ins().stack_store(
                reference_type(self.output.module.target_config()),
                frame,
                slot,
                0,
            );
            let ptr_ty = reference_type(self.output.module.target_config());
            let addr = builder.ins().stack_addr(ptr_ty, slot, 0);
            let push_fid = self.func_id(rt::willow_push_root);
            let push_ref = self
                .output
                .module
                .declare_func_in_func(push_fid, builder.func);
            builder.ins().call(push_ref, &[addr]);
        }

        // willow_sched_spawn(poll_addr, frame) -> main's task id.
        let poll_fid = self.func_ids[poll_symbol];
        let poll_ref = self
            .output
            .module
            .declare_func_in_func(poll_fid, builder.func);
        let poll_addr = builder
            .ins()
            .func_addr(reference_type(self.output.module.target_config()), poll_ref);
        let spawn_fid = self.func_id(rt::willow_sched_spawn_cooperative);
        let spawn_ref = self
            .output
            .module
            .declare_func_in_func(spawn_fid, builder.func);
        let spawn_call = builder.ins().call(spawn_ref, &[poll_addr, frame]);
        let main_task_id = builder.inst_results(spawn_call)[0];

        // Drive the scheduler only until `main` itself completes:
        // the program exits when main returns, rather than draining every
        // unawaited task to quiescence (which could hang on a non-terminating
        // background task). Programs that need a result await their tasks before main
        // returns, so nothing is left to run anyway.
        // Global quiescence is not successful completion of main. The entry
        // drive diagnoses an unfinished main instead of reading its result.
        let run_fid = self.func_id(rt::willow_sched_run_main);
        let run_ref = self
            .output
            .module
            .declare_func_in_func(run_fid, builder.func);
        builder.ins().call(run_ref, &[main_task_id]);

        if let Some((result_offset, err_ty)) = frame_layout.main_result {
            let result_ty = Builtin::Result.apply(vec![Type::Void, err_ty.clone()]);
            let result = if self.is_inline_pair(&result_ty) {
                let tag =
                    builder
                        .ins()
                        .load(types::I64, MemFlagsData::trusted(), frame, result_offset);
                let payload = builder.ins().load(
                    types::I64,
                    MemFlagsData::trusted(),
                    frame,
                    async_frame_slot_offset(
                        2,
                        reference_type(self.output.module.target_config()).bytes(),
                    ),
                );
                builder.ins().iconcat(tag, payload)
            } else {
                builder.ins().load(
                    reference_type(self.output.module.target_config()),
                    MemFlagsData::trusted(),
                    frame,
                    result_offset,
                )
            };
            let pop_fid = self.func_id(rt::willow_pop_roots);
            let pop_ref = self
                .output
                .module
                .declare_func_in_func(pop_fid, builder.func);
            let one = builder.ins().iconst(types::I32, 1);
            builder.ins().call(pop_ref, &[one]);
            let fail_id = self.func_id(rt::willow_main_fail);
            super::emit_match::emit_main_result_exit_raw(
                &mut builder,
                &mut self.output.module,
                fail_id,
                result,
                err_ty == Type::String,
            );
        } else {
            builder.ins().return_(&[]);
        }
        builder.finalize(self.output.module.target_config());
        super::block_layout::sink_cold_regions(&mut ctx.func);
        self.define_with_diagnostics(func_id, &mut ctx)?;
        Ok(())
    }

    /// The poll-fn state machine: split the body at `await sleep(n)` points into
    /// per-state segments; the entry dispatches on the frame state word.
    #[allow(
        clippy::too_many_lines,
        reason = "poll entry, body and resume dispatch share one FunctionBuilder and collected suspension roots; keeping setup and final dispatch together makes SSA dominance and root restoration auditable"
    )]
    fn compile_coop_main_poll(
        &mut self,
        poll_symbol: &str,
        f: &FunctionDecl,
        offsets: HashMap<crate::diagnostics::Span, i32>,
        lir_offsets: HashMap<crate::ir::lowered::LirLocalId, i32>,
        param_bindings: &[(String, VarStorage)],
        body: CoopPollBody<'_>,
    ) -> Result<(Vec<AsyncDeferSite>, Vec<AsyncLockSite>)> {
        if body.boundary.is_none() && body.cleanup.is_none() {
            for block in &body.lir.blocks {
                for (index, instruction) in block.instrs.iter().enumerate() {
                    #[cfg(test)]
                    CALLBACK_WORK.with(|work| {
                        let (visits, callbacks, copies, bindings) = work.get();
                        work.set((visits + 1, callbacks, copies, bindings));
                    });
                    if let LirInst::Compute { local, value, span } = instruction
                        && super::lir_gen::task_stack_boundary(value)
                    {
                        let symbol =
                            super::lir_gen::task_boundary_symbol(body.lir, block.id.0, index);
                        let mut signature = self.output.module.make_signature();
                        signature.params.push(AbiParam::new(reference_type(
                            self.output.module.target_config(),
                        )));
                        signature.returns.push(AbiParam::new(types::I32));
                        let id = self.output.module.declare_function(
                            &symbol,
                            cranelift_module::Linkage::Local,
                            &signature,
                        )?;
                        self.func_ids.insert(symbol.clone(), id);
                        // Keep the parent's frame layout as the source of truth;
                        // a callback only needs its operands and result slots.
                        let callback_offsets: HashMap<_, _> =
                            super::lir_gen::task_boundary_locals(body.lir, *local, value)
                                .into_iter()
                                .map(|local| (local, lir_offsets[&local]))
                                .collect();
                        #[cfg(test)]
                        CALLBACK_WORK.with(|work| {
                            let (visits, callbacks, copies, bindings) = work.get();
                            work.set((
                                visits,
                                callbacks + 1,
                                copies + callback_offsets.len(),
                                bindings,
                            ));
                        });
                        self.compile_coop_main_poll(
                            &symbol,
                            f,
                            HashMap::new(),
                            callback_offsets,
                            &[],
                            CoopPollBody {
                                current_class: body.current_class,
                                lir: body.lir,
                                result_offset: None,
                                cleanup_selector: None,
                                lir_defer_offsets: HashMap::new(),
                                lir_send_offsets: HashMap::new(),
                                boundary: Some((*local, value, *span)),
                                cleanup: None,
                                direct_await_calls: body.direct_await_calls.clone(),
                            },
                        )?;
                    }
                }
            }
        }
        let func_id = self.func_ids[poll_symbol];
        if body.boundary.is_none() && body.cleanup.is_none() {
            for instruction in body.lir.blocks.iter().flat_map(|block| &block.instrs) {
                if let LirInst::Defer {
                    id, body: action, ..
                } = instruction
                    && super::lir_gen::cleanup_needs_task_stack(&action.function)
                {
                    let flag_offset = body.lir_defer_offsets[id];
                    // A cleanup region names its enclosing captures explicitly;
                    // unrelated parent locals never need callback bindings.
                    let bindings: Vec<_> = action
                        .captures
                        .iter()
                        .filter_map(|id| {
                            #[cfg(test)]
                            DEFER_BINDING_WORK.with(|work| {
                                let (captures, indexed, restores) = work.get();
                                work.set((captures + 1, indexed, restores));
                            });
                            let local = &body.lir.locals[id.0 as usize];
                            lir_offsets.get(id).map(|offset| {
                                (local.name.clone(), VarStorage::async_local(local, *offset))
                            })
                        })
                        .collect();
                    for recovery in [false, true] {
                        let symbol = super::lir_gen::task_cleanup_symbol(
                            func_id.as_u32(),
                            flag_offset,
                            recovery,
                        );
                        let mut signature = self.output.module.make_signature();
                        signature.params.push(AbiParam::new(reference_type(
                            self.output.module.target_config(),
                        )));
                        signature.returns.push(AbiParam::new(types::I32));
                        let id = self.output.module.declare_function(
                            &symbol,
                            cranelift_module::Linkage::Local,
                            &signature,
                        )?;
                        self.func_ids.insert(symbol.clone(), id);
                        self.compile_coop_main_poll(
                            &symbol,
                            f,
                            // Captures already carry their concrete frame slots.
                            HashMap::new(),
                            HashMap::new(),
                            &bindings,
                            CoopPollBody {
                                current_class: body.current_class,
                                lir: body.lir,
                                result_offset: None,
                                cleanup_selector: None,
                                lir_defer_offsets: HashMap::new(),
                                lir_send_offsets: HashMap::new(),
                                boundary: None,
                                cleanup: Some((&action.function, recovery)),
                                direct_await_calls: Default::default(),
                            },
                        )?;
                    }
                }
            }
        }
        let result_offset = body.result_offset;
        // Task identity remains available in release panic diagnostics.
        let diagnostic_function = self.runtime_name(&f.name);
        self.declare_string_literal(&diagnostic_function)?;
        let tag_name = Some(diagnostic_function.clone());
        let mut sig = self.output.module.make_signature();
        sig.params.push(AbiParam::new(reference_type(
            self.output.module.target_config(),
        )));
        sig.returns.push(AbiParam::new(types::I32));
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = sig;
        ctx.func.name = UserFuncName::user(0, func_id.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let frame = builder.block_params(entry)[0];
        let ptr_ty = reference_type(self.output.module.target_config());
        // Tag the running task with this async fn's name on every poll entry (so
        // resumes re-tag too), before dispatch.
        if let Some(name) = &tag_name
            && let Some(&data_id) = self.output.string_literals.get(name)
        {
            let gv = self
                .output
                .module
                .declare_data_in_func(data_id.bytes, builder.func);
            let name_ptr = builder.ins().symbol_value(ptr_ty, gv);
            let name_len = builder.ins().iconst(types::I64, name.len() as i64);
            let tag_id = self.func_id(rt::willow_sched_tag_current_task);
            let tag_ref = self
                .output
                .module
                .declare_func_in_func(tag_id, builder.func);
            builder.ins().call(tag_ref, &[name_ptr, name_len]);
        }
        // This value is defined in the poll entry and therefore dominates both
        // first-entry and resume dispatch. Cooperative panic scopes express
        // their lexical root depth relative to it; a value captured inside the
        // body would not dominate resume edges that jump past that capture.
        let root_depth_id = self.func_id(rt::willow_root_depth);
        let root_depth_ref = self
            .output
            .module
            .declare_func_in_func(root_depth_id, builder.func);
        let root_depth_call = builder.ins().call(root_depth_ref, &[]);
        let poll_root_depth = builder.inst_results(root_depth_call)[0];
        let counter_id = self.func_id(rt::willow_async_poll_counter);
        let counter_ref = self
            .output
            .module
            .declare_func_in_func(counter_id, builder.func);
        let counter_call = builder.ins().call(counter_ref, &[]);
        let poll_counter = builder.inst_results(counter_call)[0];
        let dispatch = builder.create_block();
        builder.ins().jump(dispatch, &[]);

        // body_start is state 0; each `await` suspend appends a resume block
        // (state k = suspends[k-1]). Because all locals/params are frame-backed,
        // resume blocks need no SSA block params — we emit structured control
        // flow (if/while) directly and seal everything at the end (slice 5).
        let body_start = builder.create_block();
        let mut suspends = CoopSuspendPoints::default();
        let defer_sites: Vec<AsyncDeferSite>;
        let lock_sites: Vec<AsyncLockSite>;
        let coop_root_slots: Vec<cranelift_codegen::ir::StackSlot>;
        {
            let mut fg = FuncGen::new(&mut builder, self);
            fg.cleanup.panic_function_root_depth = Some(poll_root_depth);
            fg.suspension.async_frame = Some(frame);
            fg.suspension.async_frame_offsets = offsets;
            fg.suspension.lir_frame_offsets = lir_offsets;
            fg.suspension.cleanup_selector_offset = body.cleanup_selector;
            fg.suspension.lir_defer_offsets = body.lir_defer_offsets.clone();
            fg.suspension.lir_send_offsets = body.lir_send_offsets.clone();
            fg.suspension.direct_await_tasks = body.direct_await_calls.clone();
            fg.locals.current_class = body.current_class;
            fg.roots.coop_shadow_roots = Some(CoopShadowRoots {
                poll_counter: Some(poll_counter),
                ..CoopShadowRoots::default()
            });
            fg.diagnostics.diagnostic_function = diagnostic_function;
            fg.diagnostics.diagnostic_async = true;
            // Boundary operands already occupy address-stable parent frame
            // slots; emitting one call needs no parent-wide address analysis.
            fg.locals.address_taken = if body.boundary.is_some() {
                HashSet::new()
            } else {
                super::lir_address_taken_locals(body.lir)
            };
            // Bind params from their frame slots (cooperative leaf, slice 4b):
            // the constructor stored the args there before spawning.
            for (name, storage) in param_bindings {
                fg.locals.vars.insert(name.clone(), storage.clone());
            }
            fg.builder.switch_to_block(body_start);
            fg.diagnostics.fault_site_span = Some(f.span);
            fg.emit_fault_site();
            fg.suspension.coop_frame =
                (body.boundary.is_none() && body.cleanup.is_none()).then_some(frame);
            fg.suspension.coop_suspend_points =
                (body.boundary.is_none() && body.cleanup.is_none()).then(|| suspends.clone());
            fg.suspension.coop_result_offset = result_offset;
            // Lexical scopes, recovery edges and every return are explicit in
            // LIR; no source-body wrapper is needed around the poll graph.
            if let Some((region, recovery)) = body.cleanup {
                fg.emit_task_cleanup_callback(region, recovery);
            } else if let Some((local, value, span)) = body.boundary {
                fg.emit_task_boundary_callback(body.lir, local, value, span);
            } else {
                fg.emit_coop_lir_function(body.lir, &mut suspends, frame);
            }
            defer_sites = std::mem::take(&mut fg.cleanup.collected_defer_sites);
            lock_sites = std::mem::take(&mut fg.cleanup.collected_lock_sites);
            coop_root_slots = std::mem::take(
                &mut fg
                    .roots
                    .coop_shadow_roots
                    .as_mut()
                    .expect("poll function root tracker")
                    .all,
            );
        }

        // Dispatch on the state word (offset 0): state 0 → body_start,
        // state k → a trampoline that restores suspends[k-1]'s roots → resume.
        builder.switch_to_block(dispatch);
        // A resumed poll has a fresh native stack. Clear every local root slot
        // before registering any of them so a collection cannot interpret stale
        // stack bytes as object pointers. A later assignment updates the rooted
        // slot normally.
        let null = builder.ins().iconst(ptr_ty, 0);
        for slot in &coop_root_slots {
            builder.ins().stack_store(ptr_ty, null, *slot, 0);
        }
        let state = builder
            .ins()
            .load(types::I64, MemFlagsData::new(), frame, 0i32);
        // Suspension points that share a root list share one restore block, so
        // re-registration code is O(roots + suspensions), not their product:
        // a poll function roots its GC temporaries at entry, so most points
        // see the same list. `Switch` lowers the dense state range to jump
        // tables: one indexed branch per resume instead of a compare chain.
        let push_id = self.func_id(rt::willow_push_root);
        let push_ref = self
            .output
            .module
            .declare_func_in_func(push_id, builder.func);
        let suspends = suspends.0.borrow();
        let mut group_of = HashMap::<&[cranelift_codegen::ir::StackSlot], usize>::new();
        type ResumeCases = Vec<(u128, cranelift_codegen::ir::Block)>;
        let mut groups: Vec<(&[cranelift_codegen::ir::StackSlot], ResumeCases)> = Vec::new();
        let mut posts = Vec::with_capacity(suspends.len());
        for (k, suspend) in suspends.iter().enumerate() {
            let post = builder.create_block();
            posts.push(post);
            let group = *group_of.entry(suspend.roots.as_slice()).or_insert_with(|| {
                groups.push((suspend.roots.as_slice(), Vec::new()));
                groups.len() - 1
            });
            groups[group].1.push(((k + 1) as u128, post));
        }
        let group_blocks: Vec<_> = groups.iter().map(|_| builder.create_block()).collect();
        let mut top = Switch::new();
        for (group, (_, members)) in groups.iter().enumerate() {
            for &(member, _) in members {
                top.set_entry(member, group_blocks[group]);
            }
        }
        top.emit(&mut builder, state, body_start);
        for (group, (roots, members)) in groups.iter().enumerate() {
            builder.switch_to_block(group_blocks[group]);
            for slot in *roots {
                let addr = builder.ins().stack_addr(ptr_ty, *slot, 0);
                builder.ins().call(push_ref, &[addr]);
            }
            if let [(_, post)] = members.as_slice() {
                builder.ins().jump(*post, &[]);
            } else {
                // `state` selected this group, so it is one of its members.
                let unreachable = builder.create_block();
                let mut inner = Switch::new();
                for &(member, post) in members {
                    inner.set_entry(member, post);
                }
                inner.emit(&mut builder, state, unreachable);
                builder.switch_to_block(unreachable);
                builder.ins().trap(TrapCode::unwrap_user(1));
            }
        }
        for (suspend, &post) in suspends.iter().zip(&posts) {
            builder.switch_to_block(post);
            for (_, span) in &suspend.call_frames {
                let name_data = *self
                    .output
                    .string_literals
                    .get(&f.name)
                    .expect("diagnostic function name registered");
                let file_data = *self
                    .output
                    .string_literals
                    .get(self.source_file.as_str())
                    .expect("prepared source file registered");
                let name_global = self
                    .output
                    .module
                    .declare_data_in_func(name_data.bytes, builder.func);
                let file_global = self
                    .output
                    .module
                    .declare_data_in_func(file_data.bytes, builder.func);
                let name = builder.ins().symbol_value(ptr_ty, name_global);
                let file = builder.ins().symbol_value(ptr_ty, file_global);
                let name_len = builder.ins().iconst(types::I64, f.name.len() as i64);
                let file_len = builder
                    .ins()
                    .iconst(types::I64, self.source_file.len() as i64);
                let line = builder.ins().iconst(types::I32, span.line as i64);
                let col = builder.ins().iconst(types::I32, span.col as i64);
                let push = self.func_id(rt::willow_callstack_push_pending);
                let push = self.output.module.declare_func_in_func(push, builder.func);
                builder
                    .ins()
                    .call(push, &[name, name_len, file, file_len, line, col]);
            }
            builder
                .ins()
                .jump(suspend.reference_restore.unwrap_or(suspend.resume), &[]);
        }
        builder.seal_all_blocks();

        builder.finalize(self.output.module.target_config());
        super::block_layout::sink_cold_regions(&mut ctx.func);
        self.define_with_diagnostics(func_id, &mut ctx)?;
        Ok((defer_sites, lock_sites))
    }

    /// Emit the compiler-generated cancellation cleanup entry
    /// `extern "C" fn(frame)` for an async fn. Deferred actions
    /// and lexical locks share one registration order; walking it backwards
    /// gives the same unwind order as an ordinary exit:
    ///
    /// `inner defers -> commit/release inner lock -> enclosing defers`.
    pub(super) fn compile_async_cancel_fn(
        &mut self,
        cancel_fid: cranelift_module::FuncId,
        diagnostic_function: &str,
        sites: &[AsyncDeferSite],
        lock_sites: &[AsyncLockSite],
        direct_stacks: &[i32],
    ) -> Result<()> {
        let mut sig = self.output.module.make_signature();
        sig.params.push(AbiParam::new(reference_type(
            self.output.module.target_config(),
        )));
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = sig;
        ctx.func.name = UserFuncName::user(0, cancel_fid.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let frame = builder.block_params(entry)[0];
        {
            let mut fg = FuncGen::new(&mut builder, self);
            fg.suspension.async_frame = Some(frame);
            // Cancellation replays this function's user defers. LIR publishes
            // each deferred instruction's own source span.
            fg.diagnostics.diagnostic_function = diagnostic_function.to_owned();
            fg.diagnostics.diagnostic_async = true;
            // A single order is essential here. Running all defers before all
            // locks would execute an enclosing defer while an inner lock was
            // still held, unlike every normal exit path.

            // Frames running inside this one through a direct await are
            // innermost: unwind them before this frame's own defers and locks.
            // At most one site holds a stack; the others are null words.
            for &offset in direct_stacks {
                let stack = fg.builder.ins().iadd_imm_s(frame, i64::from(offset));
                fg.emit_void_runtime_call(rt::willow_frame_unwind, &[stack]);
            }
            // Cleanup runs without a poll entry, which is where the task's name
            // is otherwise published; tag it so a cleanup panic names the task.
            // Tagged after the nested unwind: each nested cleanup tags its own
            // function, and this frame's defers must report under this name.
            if let Some((name_ptr, name_len)) = fg.emit_static_str_bytes(diagnostic_function) {
                fg.emit_void_runtime_call(rt::willow_sched_tag_current_task, &[name_ptr, name_len]);
            }
            let mut cleanup_events = Vec::with_capacity(sites.len() + lock_sites.len());
            cleanup_events.extend(
                sites
                    .iter()
                    .enumerate()
                    .map(|(index, site)| (site.order, false, index)),
            );
            cleanup_events.extend(
                lock_sites
                    .iter()
                    .enumerate()
                    .map(|(index, site)| (site.order, true, index)),
            );
            cleanup_events.sort_unstable_by_key(|(order, ..)| std::cmp::Reverse(*order));

            // Sites in one LIR region share one binding vector. Index it once
            // and restore a persistent map head for each action, so unrelated
            // frame locals do not multiply cancellation codegen work.
            let mut binding_snapshots: HashMap<_, im::HashMap<String, VarStorage>> = HashMap::new();
            for (_, is_lock, index) in cleanup_events {
                if is_lock {
                    let site = &lock_sites[index];
                    fg.emit_lock_frame_cleanup(
                        site.mode,
                        [
                            site.handle_offset,
                            site.token_offset,
                            site.phase_offset,
                            site.value_offset,
                        ],
                        &site.value_ty,
                        &site.members,
                        true,
                    );
                    continue;
                }

                let site = &sites[index];
                let snapshot = binding_snapshots
                    .entry(std::rc::Rc::as_ptr(&site.bindings))
                    .or_insert_with(|| {
                        #[cfg(test)]
                        DEFER_BINDING_WORK.with(|work| {
                            let (captures, indexed, restores) = work.get();
                            work.set((captures, indexed + site.bindings.len(), restores));
                        });
                        site.bindings.iter().cloned().collect()
                    });
                fg.locals.vars = snapshot.clone();
                #[cfg(test)]
                DEFER_BINDING_WORK.with(|work| {
                    let (captures, indexed, restores) = work.get();
                    work.set((captures, indexed, restores + 1));
                });
                let flag =
                    fg.builder
                        .ins()
                        .load(types::I64, MemFlagsData::new(), frame, site.flag_offset);
                let run_b = fg.builder.create_block();
                let skip_b = fg.builder.create_block();
                fg.builder.ins().brif(flag, run_b, &[], skip_b, &[]);
                fg.builder.switch_to_block(run_b);
                fg.builder.seal_block(run_b);
                // Consume the registration before user cleanup runs. This is
                // the exactly-once handoff required by recoverable unwinding:
                // a panic inside the cleanup must not leave it REGISTERED.
                let zero = fg.builder.ins().iconst(types::I64, 0);
                fg.builder
                    .ins()
                    .store(MemFlagsData::new(), zero, frame, site.flag_offset);
                let roots_before = fg.roots.gc_root_count;
                let root_depth = fg.emit_value_runtime_call(rt::willow_root_depth, &[]);
                let panic_next = fg.builder.create_block();
                fg.cleanup.panic_return_block = Some(panic_next);
                fg.emit_void_runtime_call(rt::willow_panic_enter_defer, &[]);
                fg.cleanup.panic_defer_codegen_depth = 1;
                fg.cleanup.recover_eligible_depth = usize::from(site.recovery_capable);
                fg.emit_deferred_action(&site.action, Some(site.flag_offset));
                if !fg.locals.terminated {
                    fg.emit_void_runtime_call(rt::willow_panic_leave_defer, &[]);
                    fg.builder.ins().jump(panic_next, &[]);
                }
                fg.builder.switch_to_block(panic_next);
                fg.builder.seal_block(panic_next);
                fg.locals.terminated = false;
                // A panic can bypass the action's normal local/temporary root
                // pops. Restore its entry depth before another action runs or
                // this native cleanup frame returns, on both exit paths.
                let current_depth = fg.emit_value_runtime_call(rt::willow_root_depth, &[]);
                let roots_to_pop = fg.builder.ins().isub(current_depth, root_depth);
                fg.emit_void_runtime_call(rt::willow_pop_roots, &[roots_to_pop]);
                fg.roots.gc_root_count = roots_before;
                fg.cleanup.panic_return_block = None;
                fg.cleanup.panic_defer_codegen_depth = 0;
                fg.cleanup.recover_eligible_depth = 0;
                fg.builder.ins().jump(skip_b, &[]);
                fg.builder.switch_to_block(skip_b);
                fg.builder.seal_block(skip_b);
            }
            fg.builder.ins().return_(&[]);
        }
        builder.seal_all_blocks();
        builder.finalize(self.output.module.target_config());
        self.define_with_diagnostics(cancel_fid, &mut ctx)?;
        Ok(())
    }
}

impl<'a, 'b> FuncGen<'a, 'b> {
    /// Record a GC binding whose storage is a native poll-function stack slot.
    /// Such bindings are the only shadow roots allowed to survive until a
    /// cooperative suspension boundary; expression temporaries must have been
    /// popped before the boundary is emitted.
    pub(super) fn track_coop_binding_root(&mut self, slot: cranelift_codegen::ir::StackSlot) {
        let Some(roots) = self.roots.coop_shadow_roots.as_mut() else {
            return;
        };
        roots.active.push(slot);
        roots.all.push(slot);
    }

    pub(super) fn coop_root_depth(&self) -> usize {
        self.roots
            .coop_shadow_roots
            .as_ref()
            .map_or(0, |roots| roots.active.len())
    }

    /// A poll return destroys the native stack frame. Pop every active binding
    /// root before returning so the runtime never retains an address into that
    /// dead frame. Compile-time root state is intentionally left unchanged: the
    /// non-suspending CFG edge still reaches the common continuation with those
    /// roots registered, while the dispatch trampoline restores them on re-poll.
    pub(super) fn emit_coop_unwind_poll_roots(&mut self) {
        for _ in 0..self.diagnostics.lir_reference_scopes.len() {
            self.emit_debug_reference_call_clear();
        }
        // This is only the returning edge; the ready edge and the compiler's
        // frame state retain their preparations. Dispatch replays them later.
        let depth = self.diagnostics.callstack_frame_depth;
        for _ in 0..self.diagnostics.lir_call_frames.len() {
            self.emit_callstack_pop();
        }
        self.diagnostics.callstack_frame_depth = depth;
        let active = self.coop_root_depth();
        assert_eq!(
            self.roots.gc_root_count, active,
            "cooperative suspension reached with an untracked temporary GC root"
        );
        self.emit_pop_roots_n(active);
    }

    pub(super) fn record_coop_suspend(
        &mut self,
        suspends: &mut CoopSuspendPoints,
        resume: cranelift_codegen::ir::Block,
    ) {
        let roots = self
            .roots
            .coop_shadow_roots
            .as_ref()
            .expect("cooperative suspend outside a poll function")
            .active
            .clone();
        let reference_restore = if self.diagnostics.build_mode == BuildMode::Debug
            && !self.diagnostics.lir_reference_scopes.is_empty()
        {
            let restore = self.builder.create_block();
            self.builder.switch_to_block(restore);
            self.emit_replay_reference_scopes();
            self.builder.ins().jump(resume, &[]);
            // Every caller records after a jump/return and then selects its
            // continuation. Returning to that already-filled block is illegal.
            Some(restore)
        } else {
            None
        };
        suspends.push(CoopSuspendPoint {
            resume,
            roots,
            call_frames: self.diagnostics.lir_call_frames.clone(),
            reference_restore,
        });
    }

    /// Emit a preemption check whose resumed poll continues at `resume`. A
    /// tripped check records that block as the frame state and returns
    /// `RUNTIME_POLL_PREEMPTED`; otherwise execution branches there directly.
    /// Cooperative locals are frame-backed, so no SSA values cross the boundary.
    fn emit_coop_safepoint_to(
        &mut self,
        suspends: &mut CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
        resume: cranelift_codegen::ir::Block,
    ) {
        // Leave the final safepoint uncounted: willow_preempt_check charges
        // pending inline work PLUS the current safepoint and refills the shared
        // grant. Sync callees use the same counter, so neither path can hide
        // debt from the other. Direct polls receive a non-null quantum counter.
        let counter = self
            .roots
            .coop_shadow_roots
            .as_ref()
            .unwrap()
            .poll_counter
            .unwrap();
        let fast = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.set_cold_block(slow);
        let remaining = self
            .builder
            .ins()
            .load(types::I32, MemFlagsData::trusted(), counter, 0);
        let available = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThan, remaining, 1);
        self.builder.ins().brif(available, fast, &[], slow, &[]);
        self.builder.switch_to_block(fast);
        let next = self.builder.ins().iadd_imm_s(remaining, -1);
        self.builder
            .ins()
            .store(MemFlagsData::trusted(), next, counter, 0);
        self.builder.ins().jump(resume, &[]);
        self.builder.switch_to_block(slow);
        // Only the runtime call can report a fault. Publishing the trace on
        // the fast edge would retain an out-of-line call on every iteration.
        self.emit_fault_site();
        let check_id = self.func_id(rt::willow_preempt_check);
        let check_ref = self
            .module
            .declare_func_in_func(check_id, self.builder.func);
        let call = self.builder.ins().call(check_ref, &[]);
        let requested = self.builder.inst_results(call)[0];
        let zero = self.builder.ins().iconst(types::I32, 0);
        let should_preempt = self.builder.ins().icmp(IntCC::NotEqual, requested, zero);
        let preempt_b = self.builder.create_block();
        self.builder
            .ins()
            .brif(should_preempt, preempt_b, &[], resume, &[]);

        self.builder.switch_to_block(preempt_b);
        let state = (suspends.len() + 1) as i64;
        let state_value = self.builder.ins().iconst(types::I64, state);
        self.builder
            .ins()
            .store(MemFlagsData::new(), state_value, frame, 0i32);
        self.emit_coop_unwind_poll_roots();
        let preempted = self.builder.ins().iconst(types::I32, COOP_POLL_PREEMPTED);
        self.builder.ins().return_(&[preempted]);
        self.record_coop_suspend(suspends, resume);
    }

    /// Safepoint at a source statement boundary. Resumption targets the fresh
    /// continuation after the check, so a budget of one cannot repeatedly
    /// preempt at the same statement without executing it.
    pub(super) fn emit_coop_statement_safepoint(
        &mut self,
        suspends: &mut CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        let continuation = self.builder.create_block();
        self.emit_coop_safepoint_to(suspends, frame, continuation);
        self.builder.switch_to_block(continuation);
    }

    /// Suspend the current poll after a scheduler operation has registered its
    /// wakeup. Shared by AST and LIR lowering so their state numbering, root
    /// unwind, and resume registration cannot drift apart.
    fn finish_coop_builtin_suspend(
        &mut self,
        suspends: &mut CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        let state = (suspends.len() + 1) as i64;
        let st = self.builder.ins().iconst(types::I64, state);
        self.builder
            .ins()
            .store(MemFlagsData::new(), st, frame, 0i32);
        self.emit_coop_unwind_poll_roots();
        let pending = self.builder.ins().iconst(types::I32, 0);
        self.builder.ins().return_(&[pending]);
        let resume = self.builder.create_block();
        self.record_coop_suspend(suspends, resume);
        self.builder.switch_to_block(resume);
    }

    /// The dedicated sleep operand slot becomes an absolute deadline. A wake
    /// may belong to an earlier operation, so recheck without restarting sleep
    /// or reevaluating its operand. Zero/negative sleeps still yield once.
    pub(super) fn emit_coop_sleep_value(
        &mut self,
        millis: cranelift_codegen::ir::Value,
        deadline_slot: i32,
        suspends: &mut CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        let now = self.emit_value_runtime_call(rt::willow_monotonic_millis, &[]);
        let zero = self.builder.ins().iconst(types::I64, 0);
        let positive = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThan, millis, 0);
        // Round a positive duration up to the next clock tick, and saturate
        // before addition so very large durations cannot wrap into the past.
        let maximum = self.builder.ins().iconst(types::I64, i64::MAX - 1);
        let room = self.builder.ins().isub(maximum, now);
        let bounded = self.builder.ins().smin(millis, room);
        let rounded = self.builder.ins().iadd_imm_s(bounded, 1);
        let duration = self.builder.ins().select(positive, rounded, zero);
        let deadline = self.builder.ins().iadd(now, duration);
        self.builder
            .ins()
            .store(MemFlagsData::new(), deadline, frame, deadline_slot);

        let park = self.builder.create_block();
        self.builder.append_block_param(park, types::I64);
        self.builder.ins().jump(park, &[duration.into()]);
        self.builder.switch_to_block(park);
        let remaining = self.builder.block_params(park)[0];
        self.emit_void_runtime_call(rt::willow_sched_sleep, &[remaining]);
        let state = self
            .builder
            .ins()
            .iconst(types::I64, (suspends.len() + 1) as i64);
        self.builder
            .ins()
            .store(MemFlagsData::new(), state, frame, 0);
        self.emit_coop_unwind_poll_roots();
        let pending = self.builder.ins().iconst(types::I32, 0);
        self.builder.ins().return_(&[pending]);

        let check = self.builder.create_block();
        self.record_coop_suspend(suspends, check);
        self.builder.switch_to_block(check);
        let deadline =
            self.builder
                .ins()
                .load(types::I64, MemFlagsData::new(), frame, deadline_slot);
        let now = self.emit_value_runtime_call(rt::willow_monotonic_millis, &[]);
        let remaining = self.builder.ins().isub(deadline, now);
        let waiting = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThan, remaining, 0);
        let done = self.builder.create_block();
        self.builder
            .ins()
            .brif(waiting, park, &[remaining.into()], done, &[]);
        self.builder.switch_to_block(done);
    }

    pub(super) fn emit_coop_yield(
        &mut self,
        suspends: &mut CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        let yield_fid = self.func_id(rt::willow_sched_yield);
        let yield_ref = self
            .module
            .declare_func_in_func(yield_fid, self.builder.func);
        self.builder.ins().call(yield_ref, &[]);
        self.finish_coop_builtin_suspend(suspends, frame);
    }

    /// Emit a call-await (`await <coop-leaf-call>`) as a suspend point: call the callee
    /// constructor (which schedules the
    /// callee task and returns its frame), stash the frame in the awaiter's
    /// callee-frame slot, then `willow_sched_await(callee task id)`. If the
    /// callee already completed (returns 1) resume inline; otherwise store the
    /// resume state, return Pending, and resume when the scheduler wakes us. On
    /// resume, optionally read the callee's RESULT slot for let/assign/return.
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

    /// Poll a task's terminal status on every wake. Notifications can belong
    /// to an earlier operation (for example an offloaded stdout write), so a
    /// wake alone never permits reading the result. Reload the already-evaluated
    /// task from its frame slot on every poll, including after moving GC.
    pub(super) fn emit_coop_frame_await(
        &mut self,
        awaited_slot: i32,
        suspends: &mut CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        let check = self.builder.create_block();
        self.builder.ins().jump(check, &[]);
        self.builder.switch_to_block(check);
        let awaited = self.builder.ins().load(
            reference_type(self.module.target_config()),
            MemFlagsData::new(),
            frame,
            awaited_slot,
        );
        // id = awaited[TASK_ID] (slot 1).
        let id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            awaited,
            async_frame_slot_offset(
                FRAME_SLOT_TASK_ID,
                reference_type(self.module.target_config()).bytes(),
            ),
        );
        // done = willow_frame_await(awaited, id): 1 = already terminal,
        // 0 = registered as a waiter. The frame's own header answers "already
        // terminal?" without a scheduler lookup; the id is
        // still needed to register this task when it is not.
        let await_fid = self.func_id(rt::willow_frame_await);
        let await_ref = self
            .module
            .declare_func_in_func(await_fid, self.builder.func);
        let dcall = self.builder.ins().call(await_ref, &[awaited, id]);
        let done = self.builder.inst_results(dcall)[0];
        let resume_b = self.builder.create_block();
        let suspend_b = self.builder.create_block();
        let zero = self.builder.ins().iconst(types::I32, 0);
        let is_done = self.builder.ins().icmp(IntCC::NotEqual, done, zero);
        self.builder
            .ins()
            .brif(is_done, resume_b, &[], suspend_b, &[]);
        // Suspend back to the status check, not the result-reading continuation.
        self.builder.switch_to_block(suspend_b);
        let state = (suspends.len() + 1) as i64;
        let st = self.builder.ins().iconst(types::I64, state);
        self.builder
            .ins()
            .store(MemFlagsData::new(), st, frame, 0i32);
        self.emit_coop_unwind_poll_roots();
        let pending = self.builder.ins().iconst(types::I32, 0);
        self.builder.ins().return_(&[pending]);
        self.record_coop_suspend(suspends, check);
        self.builder.switch_to_block(resume_b);
    }

    /// `await f(args)` without `spawn`: run the callee frame inside this task.
    ///
    /// `willow_frame_enter` answers 1 when the callee finished, -1 when the
    /// callee was not started nested (it is a scheduler task: await it like
    /// one), 4 when it panicked (the panic continues here), and otherwise the
    /// poll code to return with the resume state set to a block that
    /// continues through `willow_frame_resume`. Both runtime
    /// entries keep the nested frame stack in the `drive_slot` word.
    pub(super) fn emit_coop_direct_await(
        &mut self,
        awaited_slot: i32,
        drive_slot: i32,
        suspends: &mut CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        let ptr = reference_type(self.module.target_config());
        let awaited = self
            .builder
            .ins()
            .load(ptr, MemFlagsData::new(), frame, awaited_slot);
        let stack = self.builder.ins().iadd_imm_s(frame, i64::from(drive_slot));
        let entered =
            self.emit_value_runtime_call(rt::willow_frame_enter, &[frame, stack, awaited]);
        let done_b = self.builder.create_block();
        let fallback_b = self.builder.create_block();
        let not_done_b = self.builder.create_block();
        let not_task_b = self.builder.create_block();
        let panic_b = self.builder.create_block();
        let suspend_b = self.builder.create_block();
        self.builder.append_block_param(suspend_b, types::I32);
        let ready = self.builder.ins().icmp_imm_s(
            IntCC::Equal,
            entered,
            willow_abi::RuntimePollResult::Ready as i64,
        );
        self.builder.ins().brif(ready, done_b, &[], not_done_b, &[]);
        self.builder.switch_to_block(not_done_b);
        let task = self.builder.ins().icmp_imm_s(IntCC::Equal, entered, -1);
        self.builder
            .ins()
            .brif(task, fallback_b, &[], not_task_b, &[]);
        self.builder.switch_to_block(not_task_b);
        self.emit_direct_await_panic_branch(entered, panic_b, suspend_b);

        // The callee was started as a scheduler task: await it as one.
        self.builder.switch_to_block(fallback_b);
        self.emit_coop_frame_await(awaited_slot, suspends, frame);
        self.builder.ins().jump(done_b, &[]);

        // Suspended inside the nested stack: return its poll code and resume
        // by driving the stack again.
        self.builder.switch_to_block(suspend_b);
        let code = self.builder.block_params(suspend_b)[0];
        let state = (suspends.len() + 1) as i64;
        let st = self.builder.ins().iconst(types::I64, state);
        self.builder
            .ins()
            .store(MemFlagsData::new(), st, frame, 0i32);
        self.emit_coop_unwind_poll_roots();
        self.builder.ins().return_(&[code]);
        let resume_b = self.builder.create_block();
        self.record_coop_suspend(suspends, resume_b);
        self.builder.switch_to_block(resume_b);
        let stack = self.builder.ins().iadd_imm_s(frame, i64::from(drive_slot));
        // The callee frame carries its own terminal status: a popped callee's
        // panic is read back from it, wherever this resume runs.
        let callee = self
            .builder
            .ins()
            .load(ptr, MemFlagsData::new(), frame, awaited_slot);
        let resumed = self.emit_value_runtime_call(rt::willow_frame_resume, &[stack, callee]);
        let ready = self.builder.ins().icmp_imm_s(
            IntCC::Equal,
            resumed,
            willow_abi::RuntimePollResult::Ready as i64,
        );
        let not_ready_b = self.builder.create_block();
        self.builder
            .ins()
            .brif(ready, done_b, &[], not_ready_b, &[]);
        self.builder.switch_to_block(not_ready_b);
        self.emit_direct_await_panic_branch(resumed, panic_b, suspend_b);

        // The callee panicked and left its panic active: continue unwinding
        // here, exactly as after a panicking synchronous call.
        self.builder.switch_to_block(panic_b);
        self.emit_sync_panic_unwind();
        self.builder.switch_to_block(done_b);
    }

    fn emit_direct_await_panic_branch(
        &mut self,
        code: cranelift_codegen::ir::Value,
        panic_b: cranelift_codegen::ir::Block,
        suspend_b: cranelift_codegen::ir::Block,
    ) {
        let panicked = self.builder.ins().icmp_imm_s(
            IntCC::Equal,
            code,
            willow_abi::RuntimePollResult::Panicked as i64,
        );
        self.builder
            .ins()
            .brif(panicked, panic_b, &[], suspend_b, &[code.into()]);
    }

    /// Read a completed callee frame's RESULT slot. A CANCELLED callee has no
    /// result to read, so the terminal state is resolved first — the same
    /// located panic as `await`, instead of reading garbage.
    pub(super) fn emit_coop_awaited_result(
        &mut self,
        awaited: cranelift_codegen::ir::Value,
        result_ty: Option<&Type>,
        // `true` only for `await t.result()`, whose static type asks for a
        // `Result<T, Cancelled>` value instead of a located panic.
        cancel_aware: bool,
    ) -> Option<cranelift_codegen::ir::Value> {
        let cid = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            awaited,
            async_frame_slot_offset(
                FRAME_SLOT_TASK_ID,
                reference_type(self.module.target_config()).bytes(),
            ),
        );
        // A plain `await` is not cancellation-aware: a cancelled callee is a
        // located panic, not a value. `await t.result()` opts out of that.
        self.emit_task_terminal_value(awaited, cid, result_ty.unwrap_or(&Type::Void), cancel_aware)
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
        suspends: &mut CoopSuspendPoints,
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
        let park_state = (suspends.len() + 1) as i64;
        self.record_coop_suspend(suspends, poll_b);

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
        let st = self.builder.ins().iconst(types::I64, park_state);
        self.builder
            .ins()
            .store(MemFlagsData::new(), st, frame, 0i32);
        self.emit_coop_unwind_poll_roots();
        let status_pending = self.builder.ins().iconst(types::I32, RUNTIME_POLL_PENDING);
        self.builder.ins().return_(&[status_pending]);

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

    /// Perspective 3: `park_b` returns the scheduler's Pending code, whose wire
    /// value is 0. Pinned as a literal for the reason perspective 1 gives.
    #[test]
    fn poll_pending_is_the_documented_wire_value() {
        assert_eq!(RUNTIME_POLL_PENDING, 0);
    }

    /// Perspective 4: PENDING is shared by both protocols — the acquisition
    /// status and the poll status. The lowering reuses one comparison for both,
    /// so if they ever diverge that shortcut becomes a bug.
    #[test]
    fn pending_status_and_poll_pending_agree() {
        assert_eq!(MUTEX_STATUS_PENDING, RUNTIME_POLL_PENDING);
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
mod task_boundary_callback_tests {
    use super::*;

    fn print_frame_layout(
        source: &str,
    ) -> (LirFunction, AsyncFrameLayout, HashMap<LirLocalId, i32>) {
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
        let lir = crate::ir::lowered::lower_program(&hir).functions.remove(0);
        let mut backend = Codegen::for_tests(&crate::CompilerOptions::debug()).unwrap();
        let codegen = backend.declaration_context();
        let reserved = lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .map(|local| AsyncFrameSlot {
                storage_kind: local.storage_kind,
                source_span: local.source_span,
                name: local.name.clone(),
                ty: local.ty.clone(),
            })
            .collect();
        let (layout, offsets, _, _, _) = codegen.lir_async_layout(&lir, reserved, 0).unwrap();
        (lir, layout, offsets)
    }

    #[test]
    fn async_scalar_reference_frame_scaling() {
        for mode in ["&", "&mut"] {
            for count in [1, 8, 64, 128] {
                let params = (0..count)
                    .map(|i| format!("p{i}: {mode} i64"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let source =
                    format!("async fn read({params}) -> i64 {{ await sleep(1); return p0; }}");
                let (lir, layout, offsets) = print_frame_layout(&source);
                let parameters: Vec<_> =
                    lir.locals.iter().filter(|local| local.parameter).collect();
                assert_eq!(parameters.len(), count);
                for (i, local) in parameters.iter().enumerate() {
                    assert_eq!(
                        local.storage_kind,
                        crate::ir::lowered::LirStorageKind::ReferenceCell
                    );
                    assert_eq!(offsets[&local.id], async_frame_slot_offset(2 * i, 8));
                    assert!(layout.slot_is_gc_ref(2 * i));
                    assert!(!layout.slot_is_gc_ref(2 * i + 1));
                }
                assert_eq!(
                    layout
                        .slots
                        .iter()
                        .filter(|slot| slot.storage_kind
                            == crate::ir::lowered::LirStorageKind::ReferenceCell)
                        .count(),
                    count
                );
                println!(
                    "mode={mode} references={count} parameter_words={} traced_owners={count}",
                    2 * count
                );
                let encoded = serde_json::to_vec(&lir).unwrap();
                assert_eq!(
                    serde_json::from_slice::<LirFunction>(&encoded).unwrap(),
                    lir
                );
            }
        }
    }

    #[test]
    fn async_gc_reference_frame_scaling() {
        for ty in ["String", "Array<String>", "Box"] {
            let import = if ty.starts_with("Array") {
                "import std::collections::Array;"
            } else {
                ""
            };
            for mode in ["&", "&mut"] {
                for count in [1, 8, 64, 128] {
                    let params = (0..count)
                        .map(|i| format!("p{i}: {mode} {ty}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let source = format!(
                        "{import} class Box {{ pub value: String; }} async fn read({params}) {{ await sleep(1); }}"
                    );
                    let (lir, layout, offsets) = print_frame_layout(&source);
                    let parameters: Vec<_> =
                        lir.locals.iter().filter(|local| local.parameter).collect();
                    assert_eq!(parameters.len(), count);
                    for (i, local) in parameters.iter().enumerate() {
                        assert_eq!(
                            local.storage_kind,
                            crate::ir::lowered::LirStorageKind::ReferenceCell
                        );
                        assert_eq!(offsets[&local.id], async_frame_slot_offset(2 * i, 8));
                        assert!(layout.slot_is_gc_ref(2 * i));
                        assert!(!layout.slot_is_gc_ref(2 * i + 1));
                    }
                    assert_eq!(
                        layout
                            .slots
                            .iter()
                            .filter(|slot| slot.storage_kind
                                == crate::ir::lowered::LirStorageKind::ReferenceCell)
                            .count(),
                        count
                    );
                    println!(
                        "type={ty} mode={mode} references={count} parameter_words={} traced_owners={count}",
                        2 * count
                    );
                    let encoded = serde_json::to_vec(&lir).unwrap();
                    assert_eq!(
                        serde_json::from_slice::<LirFunction>(&encoded).unwrap(),
                        lir
                    );
                }
            }
        }
    }

    #[test]
    fn scalar_pair_send_scratch_grows_once_per_send_site() {
        for count in [1, 16, 128] {
            let mut source =
                String::from("async fn main() { let ch = Channel<Option<i64>>::new();");
            for _ in 0..count {
                source.push_str(" ch.send(Option::Some(7));");
            }
            source.push('}');
            let (lir, _, _) = print_frame_layout(&source);
            let mut backend = Codegen::for_tests(&crate::CompilerOptions::debug()).unwrap();
            let codegen = backend.declaration_context();
            let (layout, _, _, scratch, _) = codegen.lir_async_layout(&lir, Vec::new(), 0).unwrap();
            assert_eq!(scratch.len(), count);
            assert_eq!(
                layout
                    .slots
                    .iter()
                    .filter(|slot| slot.name.starts_with("__send_box_"))
                    .count(),
                count
            );
            for offset in scratch.values() {
                let word = (*offset as usize / 8) - ASYNC_FRAME_HEADER_WORDS;
                assert!(layout.slot_is_gc_ref(word));
            }
        }
    }

    #[test]
    fn scalar_pair_frame_words_preserve_task_id_and_reference_masks() {
        let (lir, _, _) = print_frame_layout("async fn main() {}");
        let mut backend = Codegen::for_tests(&crate::CompilerOptions::debug()).unwrap();
        let codegen = backend.declaration_context();
        let slot = |name: &str, ty: Type| AsyncFrameSlot {
            storage_kind: crate::ir::lowered::LirStorageKind::Value,
            source_span: None,
            name: name.to_string(),
            ty,
        };
        let pair = Type::Generic("Option".into(), vec![Type::I64]);
        for count in [1, 16, 128] {
            let mut reserved = vec![slot("__result", pair.clone()), slot("__task_id", Type::I64)];
            for _ in 0..count {
                reserved.push(slot("pair", pair.clone()));
                reserved.push(slot("reference", Type::String));
            }
            let (layout, _, _, _, _) = codegen.lir_async_layout(&lir, reserved, 2).unwrap();
            assert_eq!(layout.slot_count(), 3 + count * 3);
            assert_eq!(layout.slots[1].name, "__task_id");
            for word in 0..layout.slot_count() {
                assert_eq!(
                    layout.slot_is_gc_ref(word),
                    word >= 5 && (word - 5) % 3 == 0
                );
            }
        }
        let (layout, _, _, _, _) = codegen
            .lir_async_layout(&lir, vec![slot("__result", pair)], 1)
            .unwrap();
        assert_eq!(layout.slot_count(), 3);
        assert_eq!(layout.gc_slot_mask, 0);
    }

    #[test]
    fn print_frame_stays_constant_with_dead_locals_and_repeated_operands() {
        for locals in [16, 64, 256, 1024] {
            for prints in [1, 8, 32] {
                let mut source = String::from("async fn main() { let mut total: i64 = 0;");
                for index in 0..locals {
                    source.push_str(&format!(
                        "let value_{index}: i64 = {index}; total = total + value_{index};"
                    ));
                }
                for _ in 0..prints {
                    source.push_str("println(total);");
                }
                source.push('}');
                let (_, layout, _) = print_frame_layout(&source);
                assert_eq!(layout.slots.len(), 1, "locals={locals} prints={prints}");
                println!("locals={locals} prints={prints} frame_slots=1");
            }
        }
    }

    #[test]
    fn print_temporaries_have_callback_slots_and_gc_metadata() {
        use crate::ir::lowered::{LirOperand, LirRvalue};
        let (lir, layout, offsets) = print_frame_layout(
            r#"async fn main() {
                let value = 7;
                println(value + 3);
                println("managed" + " temporary");
                println(value);
            }"#,
        );
        let mut prints = 0;
        for instruction in lir.blocks.iter().flat_map(|block| &block.instrs) {
            if let LirInst::Compute {
                value:
                    LirRvalue::Print {
                        value: LirOperand::Local(id),
                        ..
                    },
                ..
            } = instruction
            {
                assert!(offsets.contains_key(id), "missing callback operand {id:?}");
                prints += 1;
            }
        }
        assert_eq!(prints, 3);
        assert_ne!(
            layout.gc_slot_mask, 0,
            "managed print operand must be traced"
        );
    }

    /// `fn work` must not be an inlinable scalar leaf, or the optimizer folds
    /// the call away and no task-stack boundary exists to compile.
    const WORK: &str = "fn work(x: i64) -> i64 { println(x); return x + 1; }";

    /// Compile `source` and return the callback preparation work the emitter
    /// recorded: parent instructions visited while discovering boundaries,
    /// callbacks emitted, parent frame-offset entries copied into a callback,
    /// and locals bound inside callback bodies.
    fn callback_work(source: &str) -> (usize, usize, usize, usize) {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = crate::semantic::TypeChecker::new();
        crate::register_prelude(&mut checker).unwrap();
        checker.check_program(&program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let tables = crate::ir::lower::SemanticFacts::from_checker(&checker);
        let (hir, diagnostics) = crate::ir::lower::lower_program_with(&program, &tables);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let mut codegen = Codegen::for_tests(&crate::CompilerOptions::debug()).unwrap();
        let input = StandaloneUnitInput {
            expr_types: Default::default(),
            lir: Some(crate::ir::lowered::lower_program(&hir)),
        };
        CALLBACK_WORK.with(|work| work.set((0, 0, 0, 0)));
        codegen
            .compile_program(&program, "callback-scaling.wi", input)
            .unwrap();
        CALLBACK_WORK.with(|work| work.get())
    }

    fn async_main(locals: usize, calls: &str) -> String {
        let mut source = String::from(WORK);
        source.push_str(" async fn main() { let input = 1;");
        for index in 0..locals {
            source.push_str(&format!("let live{index} = {index};"));
        }
        source.push_str(calls);
        for index in 0..locals {
            source.push_str(&format!("println(live{index});"));
        }
        source.push('}');
        source
    }

    #[test]
    fn deferred_callback_bindings_scale_with_captures_and_shared_frame() {
        for (locals, defers) in [(4, 4), (64, 4), (64, 16), (64, 64)] {
            let mut source = format!("{WORK} async fn subject() {{ let input = work(1);");
            for index in 0..locals {
                source.push_str(&format!("let live{index} = work({index});"));
            }
            source.push_str(&"defer work(input);".repeat(defers));
            for index in 0..locals {
                source.push_str(&format!("println(live{index});"));
            }
            source.push_str("} async fn main() { await subject(); }");
            DEFER_BINDING_WORK.with(|work| work.set((0, 0, 0)));
            callback_work(&source);
            let (captures, indexed, restores) = DEFER_BINDING_WORK.with(|work| work.get());
            println!(
                "locals={locals} defers={defers} captures={captures} indexed={indexed} restores={restores}"
            );
            assert_eq!(captures, defers);
            assert_eq!(restores, defers);
            assert!(indexed <= 2 * (locals + defers + 1), "{indexed}");
        }
    }

    /// Perspective 1: one callback per task-stack boundary. The count is the
    /// emitted-callback baseline every other perspective is measured against.
    #[test]
    fn one_callback_per_boundary_call() {
        for callbacks in [1, 4, 16] {
            let calls = "println(work(input));".repeat(callbacks);
            let (_, count, _, _) = callback_work(&async_main(0, &calls));
            assert_eq!(count, 2 * callbacks);
        }
    }

    /// Perspective 2: THE defect. A callback copied the parent's whole offset
    /// map and rebound every parent local, so preparation grew with the
    /// parent's local count. Copies and bindings now depend only on the
    /// boundary's own operands, with the parent's live locals held constant
    /// only in count, not in how much work each callback does.
    #[test]
    fn preparation_is_independent_of_parent_locals() {
        for locals in [8, 64, 256] {
            for callbacks in [4, 16] {
                let calls = "println(work(input));".repeat(callbacks);
                let (_, count, copies, bindings) = callback_work(&async_main(locals, &calls));
                assert_eq!(count, 2 * callbacks + locals);
                assert_eq!(copies, 3 * callbacks + locals, "locals={locals}");
                assert_eq!(bindings, copies, "locals={locals}");
                println!(
                    "locals={locals} callbacks={callbacks} copies={copies} bindings={bindings}"
                );
            }
        }
    }

    /// Perspective 3: the parent LIR is walked once per compiled body, not once
    /// per callback: visits stay proportional to the parent's instruction count
    /// rather than to (instructions * callbacks).
    #[test]
    fn parent_lir_is_walked_once_not_once_per_callback() {
        let mut previous = 0;
        for callbacks in [4, 16, 64] {
            let calls = "println(work(input));".repeat(callbacks);
            let (visits, count, _, _) = callback_work(&async_main(8, &calls));
            assert_eq!(count, 2 * callbacks + 8);
            assert!(visits <= 8 * (8 + callbacks + 1), "{visits}");
            assert!(visits > previous, "{visits} <= {previous}");
            previous = visits;
            println!("callbacks={callbacks} parent_visits={visits}");
        }
    }

    /// Perspective 4: copies track the boundary's arity. Three arguments plus
    /// the result slot bind four locals, independent of everything else.
    #[test]
    fn copies_track_boundary_operand_count() {
        let source = "fn three(a: i64, b: i64, c: i64) -> i64 { println(a); return a + b + c; } \
             async fn main() { let x = 1; let y = 2; let z = 3; println(three(x, y, z)); }";
        let (_, count, copies, bindings) = callback_work(source);
        assert_eq!(count, 2);
        assert_eq!(copies, 5);
        assert_eq!(bindings, 5);
    }

    /// Perspective 5: a void result is not a frame slot, so a no-argument void
    /// boundary still compiles a callback while binding nothing. The callback
    /// body must not need parent bindings to be emittable.
    #[test]
    fn void_boundary_binds_no_locals() {
        let source = "fn side() { println(7); } async fn main() { side(); }";
        let (_, count, copies, bindings) = callback_work(source);
        assert_eq!(count, 1);
        assert_eq!(copies, 0);
        assert_eq!(bindings, 0);
    }

    /// Perspective 6: GC-owning operands keep their parent frame slots — the
    /// callback binds the owner slots themselves, so the collector still sees
    /// exactly one owner per value.
    #[test]
    fn gc_owner_operands_keep_parent_slots() {
        let source = "fn tag(s: String) -> String { println(s); return s; } \
             async fn main() { let name = \"a\"; println(tag(name)); }";
        let (_, count, copies, bindings) = callback_work(source);
        assert_eq!(count, 2);
        assert_eq!(copies, 3);
        assert_eq!(bindings, 3);
    }

    /// Perspective 7: a user method call is a boundary too, and its receiver is
    /// one of the operands the callback binds.
    #[test]
    fn method_call_boundaries_bind_receiver_and_result() {
        let source = "class C { pub v: i64; pub fn get(self) -> i64 { println(self.v); return self.v; } } \
             async fn main() { let c = new C(1); println(c.get()); }";
        let (_, count, copies, bindings) = callback_work(source);
        assert_eq!(count, 2);
        assert_eq!(copies, 3);
        assert_eq!(bindings, 3);
    }

    /// Printing may block even without a user call. A literal needs no frame
    /// operand binding, but still needs one suspendable callback.
    #[test]
    fn printing_emits_a_boundary_even_without_user_calls() {
        let (_, count, copies, bindings) = callback_work("async fn main() { println(1); }");
        assert_eq!((count, copies, bindings), (1, 0, 0));
    }
}

#[cfg(test)]
mod resume_dispatch_tests {
    use super::super::emit_interface::tests::{
        compile_fixture_with, runtime_relocations_in_symbol,
    };
    use willow_abi::runtime_symbols::names as rt;

    /// Root re-registration calls in `main`'s poll function for `sites`
    /// sequential awaits written as `form(i)`.
    fn push_root_calls(form: &str, sites: usize) -> usize {
        let mut source = String::from(
            "async fn leaf(x: i64) -> i64 { await yield(); return x + 1; }\nasync fn main() {\n    let mut s = 0;\n",
        );
        for i in 0..sites {
            source.push_str(&format!("    s += {form}({i});\n"));
        }
        source.push_str("    println(s);\n}\n");
        let bytes = compile_fixture_with(&source, &crate::CompilerOptions::release());
        runtime_relocations_in_symbol(&bytes, "willow_user_main$poll", rt::willow_push_root)
    }

    /// Every GC temporary of a poll function is rooted at entry, so suspension
    /// points share one root list. Their restore code is shared too: push
    /// calls grow linearly in the await count, never with its square.
    #[test]
    fn resume_root_restores_are_shared_across_suspension_points() {
        for form in ["await leaf", "await spawn leaf"] {
            let counts: Vec<_> = [8, 16, 32, 64]
                .into_iter()
                .map(|sites| push_root_calls(form, sites))
                .collect();
            let steps: Vec<_> = counts.windows(2).map(|w| w[1] - w[0]).collect();
            // Doubling the sites doubles the step: an exactly linear count.
            assert_eq!(steps[1], 2 * steps[0], "{form}: {counts:?}");
            assert_eq!(steps[2], 2 * steps[1], "{form}: {counts:?}");
            // One entry registration and one shared restore per temporary.
            assert!(counts[3] <= 2 * 64 + 8, "{form}: {counts:?}");
        }
    }
}
