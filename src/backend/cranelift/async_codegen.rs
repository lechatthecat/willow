//! Inferred-suspension codegen for the Cranelift backend (extracted
//! from `mod.rs`): cooperative `main`/leaf compilation and waiting-call
//! statement / select / range-for lowering. `pub(super)` so the main codegen
//! driver can call them; child-module access reaches private FuncGen/Codegen
//! state.

mod task_entry;
pub(super) use task_entry::{TaskEntry, task_entry_stub};
#[cfg(test)]
mod tests;

use super::symbols::task_run_symbol;
use crate::ir::ir_variants;
use crate::ir::lowered::{LirDeferId, LirFunction, LirInst, LirLocalId, SuspendOp, Terminator};
use crate::qualified_name::QualifiedName;
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;
use anyhow::{Context, Result};
use cranelift_codegen::ir::{InstBuilder, MemFlagsData, condcodes::IntCC, types};
use cranelift_frontend::Switch;
use cranelift_module::Module;
use willow_abi::runtime_symbols::names as rt;

use super::*;

/// Same-task child polls keep the scheduler task's original entry name.
/// Their individual names remain in the explicit continuation call trace.
fn begin_task_entry_tag(
    builder: &mut FunctionBuilder<'_>,
    frame: cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Block {
    let status = builder.ins().load(
        types::I64,
        MemFlagsData::trusted(),
        frame,
        willow_abi::async_frame::header_word_offset(willow_abi::async_frame::STATUS_WORD, 8) as i32,
    );
    let nested = builder
        .ins()
        .band_imm_s(status, willow_abi::frame_status::NESTED);
    let root = builder.ins().icmp_imm_s(IntCC::Equal, nested, 0);
    let tag = builder.create_block();
    let done = builder.create_block();
    builder.ins().brif(root, tag, &[], done, &[]);
    builder.switch_to_block(tag);
    builder.seal_block(tag);
    done
}

fn finish_task_entry_tag(builder: &mut FunctionBuilder<'_>, done: cranelift_codegen::ir::Block) {
    builder.ins().jump(done, &[]);
    builder.switch_to_block(done);
    builder.seal_block(done);
}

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
    /// Locals holding explicit same-task callee frames, computed once per body.
    direct_await_calls: std::rc::Rc<HashSet<LirLocalId>>,
    boundary: Option<(
        Option<LirLocalId>,
        &'a crate::ir::lowered::LirRvalue,
        crate::diagnostics::Span,
    )>,
}

/// Locals that receive an ordinary suspending call's callee frame:
/// destination locals plus the `Compute` temporaries copied into them. One pass over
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
    descriptor: DataId,
    first_param_slot: usize,
    main_result: Option<(i32, Type)>,
}

struct LirAsyncLayoutPlan {
    layout: AsyncFrameLayout,
    offsets: HashMap<LirLocalId, i32>,
    defer_offsets: HashMap<LirDeferId, i32>,
    send_offsets: HashMap<LirLocalId, i32>,
    cleanup_selector: Option<i32>,
}

struct ConstructorArguments {
    values: Vec<cranelift_codegen::ir::Value>,
    references: HashMap<usize, cranelift_codegen::ir::Value>,
    roots: Vec<(
        usize,
        cranelift_codegen::ir::StackSlot,
        Option<cranelift_codegen::ir::Value>,
    )>,
}

impl ConstructorArguments {
    fn reload(&mut self, builder: &mut FunctionBuilder<'_>, ptr: cranelift_codegen::ir::Type) {
        for &(index, slot, payload) in &self.roots {
            let value = builder.ins().stack_load(ptr, ptr, slot, 0);
            self.values[index] =
                payload.map_or(value, |payload| builder.ins().iconcat(value, payload));
        }
    }
}

impl UnitCodegenContext<'_> {
    fn root_constructor_arguments(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        entry: cranelift_codegen::ir::Block,
        params: &[Param],
        method: Option<(&str, bool)>,
    ) -> ConstructorArguments {
        let ptr = reference_type(self.output.module.target_config());
        let push = self.func_id(rt::willow_push_root);
        let push = self.output.module.declare_func_in_func(push, builder.func);
        let mut args = ConstructorArguments {
            values: builder.block_params(entry)[..params.len() + usize::from(method.is_some())]
                .to_vec(),
            references: HashMap::new(),
            roots: Vec::new(),
        };
        for index in 0..args.values.len() {
            let parameter = index
                .checked_sub(usize::from(method.is_some()))
                .and_then(|i| params.get(i));
            let reference =
                parameter.is_some_and(|p| matches!(p.mode, ParamMode::Reference { .. }));
            let managed = parameter.map_or(method.is_some_and(|(_, is_static)| !is_static), |p| {
                is_gc_managed(&p.ty.clone().into(), &self.enum_infos)
            });
            if !reference && !managed {
                continue;
            }
            let mut value = args.values[index];
            if reference {
                let offset = builder.ins().load(ptr, MemFlagsData::new(), value, 8);
                value = builder.ins().load(ptr, MemFlagsData::new(), value, 0);
                args.references.insert(index, offset);
            }
            let payload = if builder.func.dfg.value_type(value) == types::I128 {
                let (base, payload) = builder.ins().isplit(value);
                value = base;
                Some(payload)
            } else {
                None
            };
            let slot = builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                ptr.bytes(),
                3,
            ));
            builder.ins().stack_store(ptr, value, slot, 0);
            let address = builder.ins().stack_addr(ptr, slot, 0);
            builder.ins().call(push, &[address]);
            args.roots.push((index, slot, payload));
        }
        args
    }

    fn pop_constructor_roots(
        &self,
        builder: &mut FunctionBuilder<'_>,
        args: &ConstructorArguments,
    ) {
        if args.roots.is_empty() {
            return;
        }
        let count = builder.ins().iconst(types::I32, args.roots.len() as i64);
        super::emit::emit_root_pop(
            builder,
            reference_type(self.output.module.target_config()),
            count,
        );
    }
}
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

#[cfg(test)]
thread_local! {
    static COOP_ROOT_GROUP_IDENTITIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Binding slots are allocated and tracked once. Restoring a snapshot or
/// truncating it preserves its prefix, so its final slot identifies the whole
/// root list. Hashing this identity avoids rescanning R roots at every one of S
/// suspension points. Persistent snapshots also avoid copying those R roots.
fn coop_root_groups<'a>(
    snapshots: impl IntoIterator<Item = &'a im::Vector<cranelift_codegen::ir::StackSlot>>,
) -> Vec<(&'a im::Vector<cranelift_codegen::ir::StackSlot>, Vec<usize>)> {
    let mut indices = HashMap::new();
    let mut groups = Vec::<(_, Vec<usize>)>::new();
    for (state, roots) in snapshots.into_iter().enumerate() {
        #[cfg(test)]
        COOP_ROOT_GROUP_IDENTITIES.with(|count| count.set(count.get() + 1));
        let group = *indices.entry(roots.back().copied()).or_insert_with(|| {
            groups.push((roots, Vec::new()));
            groups.len() - 1
        });
        groups[group].1.push(state);
    }
    groups
}

impl UnitCodegenContext<'_> {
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
        let retained = super::suspension_plan::frame_locals(lir, &self.classes());
        let selected: Vec<_> = lir
            .locals
            .iter()
            .filter(|local| {
                (retained[local.id.0 as usize]
                    || (self.output.module.debug.is_some() && local.is_debug_binding()))
                    && !local.parameter
                    && (local.is_gc_owner() || !matches!(local.ty, Type::Void | Type::Never))
            })
            .map(|local| local.id)
            .collect();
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
            if local.storage_kind == crate::ir::lowered::LirStorageKind::ReferenceCell
                || (!local.is_gc_owner() && self.is_inline_pair(&local.ty))
            {
                reserved.push(AsyncFrameSlot::scalar_padding());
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
        Ok(LirAsyncLayoutPlan {
            layout,
            offsets,
            defer_offsets,
            send_offsets,
            cleanup_selector,
        })
    }

    /// A proven nonwaiting main keeps native locals and loop optimizations.
    /// The shared driver still gives it a task identity. Its native stack is
    /// lent only while this native body runs or is preempted, never per wait.
    pub(super) fn compile_native_main(
        &mut self,
        name: &str,
        function: &FunctionDecl,
        lir: LirFunction,
        diagnostic: String,
    ) -> Result<()> {
        let body_symbol = format!("{USER_MAIN_SYMBOL}$native");
        let body_signature = self.output.module.make_signature();
        let body =
            self.output
                .module
                .declare_function(&body_symbol, Linkage::Local, &body_signature)?;
        self.func_ids.insert(body_symbol, body);
        #[cfg(test)]
        super::block_layout::mark_entry_function_id(name, body.as_u32());
        self.compile_sync_function_lir(body, name, function, lir, true, diagnostic)?;
        // Nothing joins main: its result is handled inside the native body.
        // Keep its scheduler identity without allocating a managed Task frame.
        let ptr = reference_type(self.output.module.target_config());
        let mut signature = self.output.module.make_signature();
        signature.params.push(AbiParam::new(ptr));
        signature.returns.push(AbiParam::new(types::I32));
        let poll = self.output.module.declare_function(
            &format!("{USER_MAIN_SYMBOL}$native_poll"),
            Linkage::Local,
            &signature,
        )?;
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = signature;
        ctx.func.name = UserFuncName::user(0, poll.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        self.declare_string_literal("main")?;
        let data = self.output.string_literals["main"].bytes;
        let data = self.output.module.declare_data_in_func(data, builder.func);
        let text = builder.ins().symbol_value(ptr, data);
        let length = builder.ins().iconst(types::I64, 4);
        let tag = self.func_id(rt::willow_sched_tag_current_task);
        let tag = self.output.module.declare_func_in_func(tag, builder.func);
        builder.ins().call(tag, &[text, length]);
        let before = super::emit::emit_panic_depth(&mut builder, ptr);
        let body = self.output.module.declare_func_in_func(body, builder.func);
        builder.ins().call(body, &[]);
        let after = super::emit::emit_panic_depth(&mut builder, ptr);
        let panicked = builder.ins().icmp(IntCC::SignedGreaterThan, after, before);
        let failure = builder
            .ins()
            .iconst(types::I32, willow_abi::RuntimePollResult::Panicked as i64);
        let ready = builder
            .ins()
            .iconst(types::I32, willow_abi::RuntimePollResult::Ready as i64);
        let result = builder.ins().select(panicked, failure, ready);
        builder.ins().return_(&[result]);
        builder.finalize(self.output.module.target_config());
        self.define_with_diagnostics(poll, &mut ctx)?;

        let driver = self.func_ids[name];
        let mut ctx = self.output.module.make_context();
        ctx.func.signature = self.output.module.make_signature();
        ctx.func.name = UserFuncName::user(0, driver.as_u32());
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
        let entry = builder.create_block();
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        let poll = self.output.module.declare_func_in_func(poll, builder.func);
        let poll = builder.ins().func_addr(ptr, poll);
        let frame = builder.ins().iconst(ptr, 0);
        let spawn = self.func_id(rt::willow_sched_spawn);
        let spawn = self.output.module.declare_func_in_func(spawn, builder.func);
        let task = builder.ins().call(spawn, &[poll, frame]);
        let task = builder.inst_results(task)[0];
        let run = self.func_id(rt::willow_sched_run_main);
        let run = self.output.module.declare_func_in_func(run, builder.func);
        builder.ins().call(run, &[task]);
        builder.ins().return_(&[]);
        builder.finalize(self.output.module.target_config());
        self.define_with_diagnostics(driver, &mut ctx)
    }

    /// Inferred-suspension lowering:
    /// compile a suspending `main` as a poll function driven
    /// by the cooperative scheduler. `willow_user_main` becomes a driver that
    /// allocates the frame, spawns the poll fn as a task, and runs the scheduler;
    /// the poll fn is a state machine whose `sleep(n)` points store the
    /// next state in the frame's state word (offset 0), call `willow_sched_sleep`,
    /// and return Pending — the timer-aware run loop resumes it.
    pub(super) fn compile_cooperative_main(
        &mut self,
        name: &str,
        f: &FunctionDecl,
        lir: LirFunction,
    ) -> Result<()> {
        if *crate::diagnostic_settings::LIR_LOG {
            eprintln!("[lir] compiling `{name}` from lowered IR");
        }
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
        if slots.is_empty() {
            slots.push(AsyncFrameSlot {
                storage_kind: crate::ir::lowered::LirStorageKind::Value,
                source_span: None,
                name: "__result".into(),
                ty: Type::Void,
            });
        }
        slots.push(AsyncFrameSlot {
            storage_kind: crate::ir::lowered::LirStorageKind::Value,
            source_span: None,
            name: "__task_id".into(),
            ty: Type::I64,
        });
        if !self.is_inline_pair(&self.canonical_enum_type(&f.return_type)) {
            slots.push(AsyncFrameSlot::scalar_padding());
        }
        for _ in willow_abi::continuation_frame::POLL_SLOT
            ..willow_abi::continuation_frame::PARAMETER_SLOT
        {
            slots.push(AsyncFrameSlot::scalar_padding());
        }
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
        let LirAsyncLayoutPlan {
            layout,
            offsets: lir_offsets,
            defer_offsets: lir_defer_offsets,
            send_offsets: lir_send_offsets,
            cleanup_selector,
        } = self.lir_async_layout(&lir, slots, first_param_slot)?;
        let parameter_offsets: Vec<_> = lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .map(|local| lir_offsets[&local.id])
            .collect();
        self.record_async_frame_size_warning(&f.name, f.span, &layout);
        let descriptor = self.register_frame_plan(self.func_ids[name], &lir, &layout)?;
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
                descriptor,
                first_param_slot: willow_abi::continuation_frame::PARAMETER_SLOT,
                main_result: result_offset.zip(main_result_err_ty),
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
        if *crate::diagnostic_settings::LIR_LOG {
            eprintln!("[lir] compiling `{name}` from lowered IR");
        }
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
            bounds: Vec::new(),
            name: QualifiedName::join(
                QualifiedName::new(class_name)
                    .strip_qualifier(crate::semantic::ids::LOCAL_NAMESPACE)
                    .unwrap_or(class_name),
                &m.name,
            ),
            modifiers: m.modifiers & Modifiers::PUBLIC,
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
        if !self.is_inline_pair(&self.canonical_enum_type(&f.return_type)) {
            slots.push(AsyncFrameSlot::scalar_padding());
        }
        for _ in willow_abi::continuation_frame::POLL_SLOT
            ..willow_abi::continuation_frame::PARAMETER_SLOT
        {
            slots.push(AsyncFrameSlot::scalar_padding());
        }
        let first_parameter_slot = slots.len();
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
        for capture in &lir.captures {
            slots.push(AsyncFrameSlot {
                storage_kind: crate::ir::lowered::LirStorageKind::Value,
                source_span: None,
                name: capture.name.clone(),
                ty: capture.ty.clone(),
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
        let LirAsyncLayoutPlan {
            layout,
            offsets: lir_offsets,
            defer_offsets: lir_defer_offsets,
            send_offsets: lir_send_offsets,
            cleanup_selector,
        } = self.lir_async_layout(&lir, slots, first_parameter_slot)?;
        let parameter_offsets: Vec<_> = lir
            .locals
            .iter()
            .filter(|local| local.parameter)
            .map(|local| lir_offsets[&local.id])
            .collect();
        self.record_async_frame_size_warning(warning_name, f.span, &layout);
        let descriptor = self.register_frame_plan(self.func_ids[name], &lir, &layout)?;
        let result_offset = async_frame_slot_offset(
            FRAME_SLOT_RESULT,
            reference_type(self.output.module.target_config()).bytes(),
        );
        let self_offset = receiver_class.map(|_| parameter_offsets[0]);
        let param_base = usize::from(receiver_class.is_some()) + lir.captures.len();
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
        let public = self.func_ids[name];
        let symbol = self
            .output
            .module
            .declarations()
            .get_function_decl(public)
            .name
            .as_deref()
            .expect("public continuation functions are declared with names")
            .to_owned();
        let ctor_fid = self.func_ids[format!("{symbol}$init_nested").as_str()];
        let init_fid = self.func_ids[format!("{symbol}$init").as_str()];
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
        sig.params.push(AbiParam::new(reference_type(
            self.output.module.target_config(),
        )));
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
        let mut arguments = self.root_constructor_arguments(&mut builder, entry, &f.params, method);
        let parent = *builder
            .block_params(entry)
            .last()
            .expect("nested initializer parent");
        let frame = self.emit_compiler_frame_prepare(&mut builder, descriptor, Some(parent));
        arguments.reload(
            &mut builder,
            reference_type(self.output.module.target_config()),
        );
        // Store args into their param slots (slots 2..) before spawning (no
        // allocation happens between alloc and spawn, so the unrooted frame is
        // safe).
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
        if !lir.captures.is_empty() {
            let env = *arguments
                .values
                .last()
                .expect("lambda environment parameter");
            let pointer = reference_type(self.output.module.target_config());
            let mut word = willow_abi::dispatch_layout::CALLABLE_WORDS as i32;
            for (index, capture) in lir.captures.iter().enumerate() {
                let value = builder.ins().load(
                    self.clif_type(&capture.ty),
                    MemFlagsData::trusted(),
                    env,
                    word * 8,
                );
                emit_gc_heap_store_raw(
                    &mut builder,
                    is_gc_managed(&capture.ty, &self.enum_infos).then_some(barrier_ref),
                    frame,
                    parameter_offsets[index],
                    value,
                    GcStoreDestination::AsyncFrameSlot,
                    MemFlagsData::trusted(),
                );
                word += 1 + i32::from(self.is_inline_pair(&capture.ty));
            }
            let _ = pointer;
        }
        for (i, p) in f.params.iter().enumerate() {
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
        // Init does not publish work. The explicit spawn entry below consumes
        // these immutable continuation entries after arguments are initialized.
        for (slot, value) in [
            (willow_abi::continuation_frame::POLL_SLOT, poll_addr),
            (willow_abi::continuation_frame::CANCEL_SLOT, cancel_addr),
        ] {
            builder.ins().store(
                MemFlagsData::trusted(),
                value,
                frame,
                async_frame_slot_offset(slot, ptr.bytes()),
            );
        }
        let flags = builder.ins().uextend(types::I64, needs_stack);
        builder.ins().store(
            MemFlagsData::trusted(),
            flags,
            frame,
            async_frame_slot_offset(willow_abi::continuation_frame::FLAGS_SLOT, ptr.bytes()),
        );
        self.pop_constructor_roots(&mut builder, &arguments);
        builder.ins().return_(&[frame]);
        builder.finalize(self.output.module.target_config());
        self.define_with_diagnostics(ctor_fid, &mut ctx)?;

        self.compile_heap_frame_initializer(init_fid, ctor_fid)?;
        self.compile_frame_spawn_wrapper(name, init_fid);
        self.compile_native_frame_adapter(public, init_fid, &f.return_type.clone().into())?;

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
        let frame = self.emit_compiler_frame_prepare(&mut builder, frame_layout.descriptor, None);
        if let Some(slot) = args_array {
            let arr = builder.ins().stack_load(ptr_ty, ptr_ty, slot, 0);
            let one = builder.ins().iconst(types::I32, 1);
            super::emit::emit_root_pop(&mut builder, ptr_ty, one);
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

        let main_task_id = {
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
            builder.inst_results(spawn_call)[0]
        };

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
            let one = builder.ins().iconst(types::I32, 1);
            super::emit::emit_root_pop(&mut builder, ptr_ty, one);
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

    /// The poll-fn state machine: split the body at `sleep(n)` points into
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
        if self.call_trace && body.boundary.is_none() && body.cleanup.is_none() {
            use std::fmt::Write;
            let name = self.runtime_name(&f.name);
            writeln!(
                self.output.continuation_metadata,
                "  continuation_frame name={name} file={} line={} col={}\n  suspends=true",
                self.source_file, f.span.line, f.span.col
            )
            .expect("formatting into a String cannot fail");
            for block in &body.lir.blocks {
                if matches!(
                    block.terminator,
                    crate::ir::lowered::Terminator::Suspend { .. }
                ) {
                    let span = block
                        .instrs
                        .iter()
                        .rev()
                        .find_map(super::lir_gen::lir_inst_span)
                        .unwrap_or(f.span);
                    writeln!(
                        self.output.continuation_metadata,
                        "  suspension block={} line={} col={}",
                        block.id.0, span.line, span.col
                    )
                    .expect("formatting into a String cannot fail");
                }
            }
        }
        if body.boundary.is_none() && body.cleanup.is_none() {
            for block in &body.lir.blocks {
                for (index, instruction) in block.instrs.iter().enumerate() {
                    #[cfg(test)]
                    CALLBACK_WORK.with(|work| {
                        let (visits, callbacks, copies, bindings) = work.get();
                        work.set((visits + 1, callbacks, copies, bindings));
                    });
                    if let LirInst::Compute { local, value, span } = instruction {
                        let native = super::native_dispatch::native_dispatch(
                            block,
                            *local,
                            value,
                            &self.classes(),
                        );
                        if native.is_none()
                            && !super::lir_gen::resolved_task_stack_boundary(
                                value,
                                &self.known_modules,
                                &self.builtin_module_aliases,
                            )
                        {
                            continue;
                        }
                        let ordinary = native.map(|_| super::native_dispatch::ordinary_call(value));
                        let local = native.map_or(Some(*local), |(result, _)| result);
                        let value = ordinary.as_ref().unwrap_or(value);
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
                            super::lir_gen::task_boundary_locals(body.lir, local, value)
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
                                boundary: Some((local, value, *span)),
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
        // Only the outer scheduler frame owns the task name. Nested frames
        // publish their own function/site through the continuation trace.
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
            let tag_done = begin_task_entry_tag(&mut builder, frame);
            builder.ins().call(tag_ref, &[name_ptr, name_len]);
            finish_task_entry_tag(&mut builder, tag_done);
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

        // body_start is state 0; each suspension appends a resume block
        // (state k = suspends[k-1]). Values carried across a poll return have
        // frame slots; poll-local values are reconstructed on the fresh native
        // stack. Resume blocks therefore need no SSA block parameters.
        let body_start = builder.create_block();
        let suspends = CoopSuspendPoints::default();
        let defer_sites: Vec<AsyncDeferSite>;
        let lock_sites: Vec<AsyncLockSite>;
        let coop_root_slots: Vec<cranelift_codegen::ir::StackSlot>;
        let poll_root_peak: usize;
        {
            let mut fg = FuncGen::new(&mut builder, self);
            // Every poll, including resume, admits the generated root window
            // and reserves the maximum live lexical depth before dispatch.
            // The cold path preserves the runtime's ownership checks.
            fg.begin_root_reservation();
            fg.builder.ins().jump(dispatch, &[]);
            fg.cleanup.panic_function_root_depth = Some(poll_root_depth);
            fg.suspension.async_frame = Some(frame);
            fg.suspension.async_frame_offsets = offsets;
            fg.suspension.lir_frame_offsets = lir_offsets;
            fg.suspension.cleanup_selector_offset = body.cleanup_selector;
            fg.suspension.lir_defer_offsets = body.lir_defer_offsets;
            fg.suspension.lir_send_offsets = body.lir_send_offsets;
            fg.suspension.direct_await_tasks = body.direct_await_calls;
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
                fg.emit_coop_lir_function(body.lir, &suspends, frame);
            }
            poll_root_peak = fg.roots.root_peak_count;
            fg.finish_root_reservation();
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
        let suspends = suspends.0.borrow();
        let groups = coop_root_groups(suspends.iter().map(|suspend| &suspend.roots));
        let posts: Vec<_> = suspends.iter().map(|_| builder.create_block()).collect();
        let group_blocks: Vec<_> = groups.iter().map(|_| builder.create_block()).collect();
        let mut top = Switch::new();
        for (group, (_, members)) in groups.iter().enumerate() {
            for &member in members {
                top.set_entry((member + 1) as u128, group_blocks[group]);
            }
        }
        top.emit(&mut builder, state, body_start);
        for (group, (roots, members)) in groups.iter().enumerate() {
            builder.switch_to_block(group_blocks[group]);
            assert!(
                roots.len() <= poll_root_peak,
                "resume roots exceed poll reservation"
            );
            for slot in *roots {
                let addr = builder.ins().stack_addr(ptr_ty, *slot, 0);
                super::emit::emit_reserved_root_push(&mut builder, ptr_ty, addr);
            }
            if let [member] = members.as_slice() {
                builder.ins().jump(posts[*member], &[]);
            } else {
                // `state` selected this group, so it is one of its members.
                let unreachable = builder.create_block();
                let mut inner = Switch::new();
                for &member in members {
                    inner.set_entry((member + 1) as u128, posts[member]);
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
    /// `extern "C" fn(frame)` for a suspending function. Deferred actions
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
            // Cancellation can precede the first poll. The outer cleanup may
            // publish the entry name; nested cleanups must preserve it.
            if let Some((name_ptr, name_len)) = fg.emit_static_str_bytes(diagnostic_function) {
                let tag_done = begin_task_entry_tag(fg.builder, frame);
                fg.emit_void_runtime_call(rt::willow_sched_tag_current_task, &[name_ptr, name_len]);
                finish_task_entry_tag(fg.builder, tag_done);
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
        roots.push_binding(slot);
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
        suspends: &CoopSuspendPoints,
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
        suspends: &CoopSuspendPoints,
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
            .expect("cooperative safepoints initialize shadow roots and their poll counter")
            .poll_counter
            .expect("cooperative safepoints initialize shadow roots and their poll counter");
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
        suspends: &CoopSuspendPoints,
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
        suspends: &CoopSuspendPoints,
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
        suspends: &CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        let deadline = self.emit_value_runtime_call(rt::willow_sched_sleep_start, &[millis]);
        self.builder
            .ins()
            .store(MemFlagsData::new(), deadline, frame, deadline_slot);
        let suspended = self.builder.create_block();
        self.builder.ins().jump(suspended, &[]);

        let park = self.builder.create_block();
        self.builder.append_block_param(park, types::I64);
        self.builder.switch_to_block(park);
        let remaining = self.builder.block_params(park)[0];
        let chunk = self.builder.ins().iconst(types::I64, 86_400_000);
        let remaining = self.builder.ins().smin(remaining, chunk);
        self.emit_void_runtime_call(rt::willow_sched_sleep, &[remaining]);
        self.builder.ins().jump(suspended, &[]);
        self.builder.switch_to_block(suspended);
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
        suspends: &CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        let yield_fid = self.func_id(rt::willow_sched_yield);
        let yield_ref = self
            .module
            .declare_func_in_func(yield_fid, self.builder.func);
        self.builder.ins().call(yield_ref, &[]);
        self.finish_coop_builtin_suspend(suspends, frame);
    }

    /// Emit a call-await (an ordinary suspending call) as a suspend point: call the callee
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
        suspends: &CoopSuspendPoints,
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

    /// An ordinary suspending call: run the callee frame inside this task.
    ///
    /// `willow_frame_enter` answers 1 when the callee finished, 4 when it
    /// panicked (the panic continues here), and otherwise the
    /// poll code to return with the resume state set to a block that
    /// continues through `willow_frame_resume`. Both runtime
    /// entries keep the nested frame stack in the `drive_slot` word.
    pub(super) fn emit_coop_direct_await(
        &mut self,
        awaited_slot: i32,
        drive_slot: i32,
        suspends: &CoopSuspendPoints,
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
        let not_done_b = self.builder.create_block();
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
        self.emit_direct_await_panic_branch(entered, panic_b, suspend_b);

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
        // `true` only for `t.join_result()`, whose static type asks for a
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
        // located panic, not a value. `t.join_result()` opts out of that.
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
        suspends: &CoopSuspendPoints,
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
    /// * `cancel_aware == false` (`task.join()`) — a cancelled task is a located
    ///   runtime panic (`willow_frame_await_check`), and the result slot is read
    ///   only on the surviving path. `None` for a `void` task.
    /// * `cancel_aware == true` (`task.join_result()`) — the terminal status is
    ///   mapped to `Ok(result slot)` or `Err(Cancelled)`. A child panic
    ///   propagates before reading the result slot in either form.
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
        // Cancellation-aware joins still propagate language panics. Keep
        // the already-loaded status test cold; successful joins need no call.
        let panicked_b = self.builder.create_block();
        let value_b = self.builder.create_block();
        let panicked = self.builder.ins().icmp_imm_s(
            IntCC::Equal,
            terminal,
            willow_abi::FrameTerminalStatus::Panicked as i64,
        );
        self.builder
            .ins()
            .brif(panicked, panicked_b, &[], value_b, &[]);
        self.builder.switch_to_block(panicked_b);
        self.builder.seal_block(panicked_b);
        let task_id = self.builder.ins().iconst(types::I64, 0);
        self.emit_void_runtime_call(rt::willow_frame_await_check, &[task_frame, task_id]);
        self.builder.ins().jump(value_b, &[]);
        self.builder.switch_to_block(value_b);
        self.builder.seal_block(value_b);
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
        // normally reached from cooperative `task.join_result()` lowering.
        self.builder.seal_block(merge_b);
        self.builder.block_params(merge_b)[0]
    }
}
