//! Turn inferred waiting calls into explicit continuation edges before emission.
use super::*;
use crate::ir::lowered::{
    BlockId, LirBlock, LirFunction, LirInst, LirLocal, LirLocalId, LirOperand, LirRvalue,
    LirStorageKind, SuspendOp, Terminator,
};
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
use crate::semantic::intrinsics::FreeBuiltin;
use crate::semantic::intrinsics::Intrinsic;

/// Exercise the declaration/effect pipeline before testing the planned LIR.
/// No cooperative classification is inserted or overridden by the fixture.
#[cfg(test)]
pub(super) fn checked_planned_fixture(source: &str, name: &str) -> (LirFunction, LirFunction) {
    let source = format!("{source}\nfn main() {{}}");
    let options = CompilerOptions::debug();
    let map = crate::diagnostics::SourceMap::new("<suspension-plan>.wi", &source);
    let frontend = crate::run_frontend(&source, std::path::Path::new("."), &map, &options)
        .expect("checked suspension fixture");
    let db = &frontend.db;
    let artifacts = frontend
        .module_graph
        .artifacts
        .as_ref()
        .expect("source artifacts");
    let modules = &frontend.module_graph.files;
    let entry = crate::module::UnitId::ENTRY;
    let checked = db.checked_unit(entry, artifacts).expect("checked entry");
    let mut codegen = Codegen::new(&options, std::rc::Rc::clone(&db.layouts)).unwrap();
    codegen.configure_queries(
        std::rc::Rc::clone(&db.typed_bodies),
        std::rc::Rc::clone(&db.lir),
        db.effects.static_initializers.order(),
    );
    codegen.set_module_init_plan(crate::ir::module_init::ModuleInitPlan::from_graph(
        &frontend.module_graph,
    ));
    for info in checked.symbols.enums.values() {
        codegen.register_enum_info(info.to_semantic());
    }
    for info in checked.symbols.interfaces.values() {
        codegen
            .register_interface_info(TypeId::from_source_name(&info.name), || info.to_semantic())
            .expect("register interface");
    }
    for module in modules {
        let body = artifacts
            .hydrate(&module.program, module.id.file_id())
            .expect("module body");
        let checked = db
            .checked_unit(module.id, artifacts)
            .expect("checked module");
        let scope = db
            .unit_scope(module.id, &body, modules, &checked.symbols)
            .expect("module scope");
        codegen
            .declare_module(
                module.registration_name(),
                module.identity_path(),
                &body,
                &module.path.to_string_lossy(),
                CheckedUnitInput {
                    checked: &checked,
                    scope,
                    effects: std::rc::Rc::clone(&db.effects),
                    unit: module.id,
                },
            )
            .expect("declare checked module");
    }
    let body = artifacts
        .hydrate(&frontend.program, crate::diagnostics::FileId::ENTRY)
        .expect("entry body");
    let scope = db
        .unit_scope(entry, &body, modules, &checked.symbols)
        .expect("entry scope");
    let unit = codegen
        .declare_program(
            &body,
            "<suspension-plan>.wi",
            CheckedUnitInput {
                checked: &checked,
                scope,
                effects: std::rc::Rc::clone(&db.effects),
                unit: entry,
            },
        )
        .expect("declare checked entry");
    let mut facts = checked.tables();
    facts.expr_types = unit.normalized_expr_types();
    let (hir, diagnostics) =
        crate::ir::lower::lower_program_with(unit.normalized_program(), &facts);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let mut lir = crate::ir::lowered::lower_program(&hir);
    let before = lir.functions.remove(
        lir.functions
            .iter()
            .position(|function| function.name.is_free_named(name))
            .expect("fixture function"),
    );
    let mut planned = before.clone();
    codegen
        .declaration_context()
        .prepare_suspension_lir(&mut planned);
    (before, planned)
}

/// Select only values carried over a poll return, borrowed storage, and
/// cleanup captures. Within a block, epochs identify native boundaries:
/// each read/write is visited once, without rescanning the live set at every
/// callback. The shared CFG solver accounts for branches, loops and recovery.
pub(super) fn frame_locals(function: &LirFunction, classes: &ClassView<'_>) -> Vec<bool> {
    use crate::ir::lowered::liveness::{Liveness, visit_instruction_locals};
    let live = Liveness::compute_executable(&function.blocks, function.locals.len());
    let polls = super::lir_gen::lir_sync_poll_blocks(function);
    let mut selected = vec![false; function.locals.len()];
    let mut next_read = vec![None; function.locals.len()];
    let mut touched = Vec::new();
    let mut accesses = Vec::new();
    for block in &function.blocks {
        if !block.recovery.is_empty() {
            // A panic can bypass any later definition in this block. Do not
            // let the normal-path reverse scan kill the handler's old value.
            for id in live.live_in.iter(block.id.0) {
                selected[id.0 as usize] = true;
            }
        }
        let mut epoch = 0;
        let read = |id: LirLocalId,
                    epoch,
                    next_read: &mut Vec<Option<usize>>,
                    touched: &mut Vec<usize>| {
            let index = id.0 as usize;
            if next_read[index].is_none() {
                touched.push(index);
                next_read[index] = Some(epoch);
            }
        };
        for id in live.live_out.iter(block.id.0) {
            read(id, epoch, &mut next_read, &mut touched);
        }
        match &block.terminator {
            Terminator::Suspend { operation, .. } => {
                for id in live.live_out.iter(block.id.0) {
                    selected[id.0 as usize] = true;
                }
                operation.for_each_local(|id| {
                    selected[id.0 as usize] = true;
                    read(id, epoch, &mut next_read, &mut touched);
                });
            }
            Terminator::Branch { cond: value, .. } | Terminator::Return(Some(value)) => {
                for id in value.iter_locals() {
                    read(id, epoch, &mut next_read, &mut touched);
                }
            }
            Terminator::Jump(_) | Terminator::Return(None) | Terminator::CleanupReturn => {}
        }
        for instruction in block.instrs.iter().rev() {
            if matches!(
                instruction,
                LirInst::LeaveDeferScope { .. } | LirInst::FlushDefers { .. }
            ) {
                // Cleanup can enter a native boundary even though the call
                // lives in the separately lowered cleanup region.
                epoch += 1;
            }
            if let LirInst::Compute { local, value, .. } = instruction {
                if let Some((result, _)) =
                    super::native_dispatch::native_dispatch(block, *local, value, classes)
                {
                    epoch += 1;
                    for id in super::lir_gen::task_boundary_locals(function, result, value) {
                        selected[id.0 as usize] = true;
                    }
                }
                if super::lir_gen::task_stack_boundary(value) {
                    epoch += 1;
                    selected[local.0 as usize] = true;
                    for operand in value.iter_operands() {
                        for id in operand.iter_locals() {
                            selected[id.0 as usize] = true;
                        }
                    }
                }
                for operand in value.iter_operands() {
                    if let Some(id) = operand.borrowed_local() {
                        selected[id.0 as usize] = true;
                    }
                }
            }
            if let LirInst::Defer { body, .. } = instruction {
                for id in &body.captures {
                    selected[id.0 as usize] = true;
                }
            }
            accesses.clear();
            visit_instruction_locals(instruction, |id, write| accesses.push((id, write)));
            for &(id, write) in accesses.iter().rev() {
                let index = id.0 as usize;
                if write {
                    if next_read[index]
                        .take()
                        .is_some_and(|read_epoch| read_epoch < epoch)
                    {
                        selected[index] = true;
                    }
                } else {
                    read(id, epoch, &mut next_read, &mut touched);
                }
            }
        }
        for index in touched.drain(..) {
            if next_read[index]
                .take()
                .is_some_and(|read_epoch| read_epoch < epoch || polls[block.id.0])
            {
                selected[index] = true;
            }
        }
    }
    selected
}

fn continuation_slot(function: &mut LirFunction, result: Type) -> LirLocalId {
    let local = scratch(function, B::Task.apply(vec![result]));
    function.locals[local.0 as usize].storage_kind = LirStorageKind::Continuation;
    local
}

fn scratch(function: &mut LirFunction, ty: Type) -> LirLocalId {
    let id = LirLocalId(function.locals.len().try_into().expect("local count"));
    function.locals.push(LirLocal {
        capture_source: None,
        source_binding: None,
        source_scope: None,
        id,
        name: format!("$continuation.{}", id.0),
        ty,
        storage_kind: LirStorageKind::Value,
        source_span: None,
        synthetic: true,
        parameter: false,
    });
    id
}

fn operand_local(
    function: &mut LirFunction,
    block: &mut LirBlock,
    operand: LirOperand,
    ty: Type,
    span: crate::diagnostics::Span,
) -> LirLocalId {
    let source = operand
        .ty(&function.locals)
        .expect("typed suspension input");
    let value = if source == ty {
        LirRvalue::Use(operand)
    } else {
        LirRvalue::Coerce {
            value: operand,
            source,
            target: ty.clone(),
        }
    };
    let id = scratch(function, ty);
    block.instrs.push(LirInst::Compute {
        local: id,
        value,
        span,
    });
    id
}

impl UnitCodegenContext<'_> {
    fn dispatched_call_suspends(&self, value: &LirRvalue) -> bool {
        let symbol = match value {
            LirRvalue::IndirectCall { spawn: false, .. } => return true,
            LirRvalue::MethodCall {
                receiver_ty,
                method,
                super_class,
                spawn: false,
                ..
            } => {
                let class = super_class.or_else(|| class_name_for_object_type(receiver_ty));
                let Some(class) = class else {
                    return true;
                };
                if self.classes().is_interface(&class) {
                    return true;
                }
                // A virtual slot may hold a different implementation at runtime.
                if super_class.is_none()
                    && self
                        .classes()
                        .slots(&class.to_string())
                        .is_some_and(|slots| slots.slot_of(method).is_some())
                {
                    return true;
                }
                self.resolve_class_method_symbol(&class.to_string(), method)
            }
            LirRvalue::StaticCall {
                class,
                method,
                spawn: false,
                ..
            } => {
                if let Some(prefix) = self.known_modules.linker_prefix(&class.to_string()) {
                    Some(module_item_symbol(prefix, method))
                } else {
                    self.resolve_class_method_symbol(&class.to_string(), method)
                }
            }
            _ => return false,
        };
        symbol.is_some_and(|name| {
            self.cooperative_leaves
                .contains(&self.func_ids.scope().lookup_id(&name).executable())
        })
    }

    fn prepare_waiting_constructor(
        &self,
        function: &mut LirFunction,
        block: &mut LirBlock,
        value: LirRvalue,
        span: crate::diagnostics::Span,
    ) -> LirRvalue {
        match value {
            LirRvalue::ConstructorCall {
                object,
                class,
                args,
                arg_types,
            } if self
                .resolve_class_method_symbol(&class.to_string(), "init")
                .is_some_and(|symbol| {
                    self.cooperative_leaves
                        .contains(&self.func_ids.scope().lookup_id(&symbol).executable())
                }) =>
            {
                // Constructor operands are already evaluated, matching
                // the native constructor's diagnostic frame timing.
                // Method dispatch consumes the receiver preparation;
                // keep that protocol balanced before the new wait edge.
                let receiver_ty = Type::Named(class);
                let prepared = scratch(function, receiver_ty.clone());
                block.instrs.push(LirInst::Compute {
                    local: prepared,
                    span,
                    value: LirRvalue::PrepareMethod {
                        receiver: object,
                        receiver_ty: receiver_ty.clone(),
                        method: "init".into(),
                    },
                });
                LirRvalue::MethodCall {
                    receiver: LirOperand::Local(prepared),
                    receiver_ty,
                    method: "init".into(),
                    spawn: false,
                    args,
                    arg_types,
                    result: Type::Void,
                    super_class: Some(class),
                }
            }
            value => value,
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Keep suspension splitting, result transfers, and source positions in the same exhaustive lowering pass"
    )]
    pub(super) fn prepare_suspension_lir(&self, function: &mut LirFunction) {
        let old = std::mem::take(&mut function.blocks);
        let mut blocks: Vec<Option<LirBlock>> = (0..old.len()).map(|_| None).collect();
        for mut block in old {
            let instructions = std::mem::take(&mut block.instrs);
            for instruction in instructions {
                let LirInst::Compute { local, value, span } = instruction else {
                    block.instrs.push(instruction);
                    continue;
                };
                let value = self.prepare_waiting_constructor(function, &mut block, value, span);
                let operation = match value {
                    LirRvalue::DirectCall {
                        callee,
                        args,
                        params,
                        result,
                    } if self
                        .cooperative_leaves
                        .contains(&self.func_ids.scope().resolve(&callee).executable()) =>
                    {
                        let task = continuation_slot(function, result.clone());
                        let drive = scratch(function, Type::I64);
                        block.instrs.push(LirInst::Compute {
                            local: task,
                            span,
                            value: LirRvalue::StartTask {
                                callee,
                                args,
                                params,
                                output: result.clone(),
                            },
                        });
                        Some(SuspendOp::AwaitTask {
                            task,
                            result: (result != Type::Void).then_some(local),
                            result_ty: result,
                            cancel_aware: false,
                            drive: Some(drive),
                        })
                    }
                    mut value if self.dispatched_call_suspends(&value) => {
                        let result = match &mut value {
                            LirRvalue::MethodCall { spawn, result, .. }
                            | LirRvalue::StaticCall { spawn, result, .. }
                            | LirRvalue::IndirectCall { spawn, result, .. } => {
                                *spawn = true;
                                result.clone()
                            }
                            _ => unreachable!("classified dispatched call"),
                        };
                        let task = continuation_slot(function, result.clone());
                        let drive = scratch(function, Type::I64);
                        block.instrs.push(LirInst::Compute {
                            local: task,
                            value,
                            span,
                        });
                        Some(SuspendOp::AwaitTask {
                            task,
                            result: (result != Type::Void).then_some(local),
                            result_ty: result,
                            cancel_aware: false,
                            drive: Some(drive),
                        })
                    }
                    LirRvalue::BuiltinCall { callee, args, .. }
                        if callee.builtin() == Some(FreeBuiltin::Sleep) =>
                    {
                        let millis =
                            operand_local(function, &mut block, args[0].clone(), Type::I64, span);
                        Some(SuspendOp::Sleep { millis })
                    }
                    LirRvalue::BuiltinCall { callee, .. }
                        if callee.builtin() == Some(FreeBuiltin::Yield) =>
                    {
                        Some(SuspendOp::Yield)
                    }
                    LirRvalue::IntrinsicCall {
                        intrinsic: Intrinsic::ChannelSend,
                        receiver,
                        receiver_ty,
                        args,
                        ..
                    } => {
                        let elem_ty = builtin_types::unary_arg(&receiver_ty, B::Channel)
                            .expect("channel receiver")
                            .clone();
                        let channel =
                            operand_local(function, &mut block, receiver, receiver_ty, span);
                        let value = operand_local(
                            function,
                            &mut block,
                            args[0].clone(),
                            elem_ty.clone(),
                            span,
                        );
                        Some(SuspendOp::ChannelSend {
                            channel,
                            value,
                            elem_ty,
                        })
                    }
                    LirRvalue::IntrinsicCall {
                        intrinsic: intrinsic @ (Intrinsic::ChannelRecv | Intrinsic::ChannelRecvOpt),
                        receiver,
                        receiver_ty,
                        ..
                    } => {
                        let elem_ty = builtin_types::unary_arg(&receiver_ty, B::Channel)
                            .expect("channel receiver")
                            .clone();
                        let channel =
                            operand_local(function, &mut block, receiver, receiver_ty, span);
                        Some(SuspendOp::ChannelRecv {
                            channel,
                            result: Some(local),
                            elem_ty,
                            closed_aware: intrinsic == Intrinsic::ChannelRecvOpt,
                        })
                    }
                    LirRvalue::SelectIdleWait { deadlines, .. } => {
                        let operations = deadlines
                            .into_iter()
                            .map(|value| {
                                let deadline =
                                    operand_local(function, &mut block, value, Type::I64, span);
                                crate::ir::lowered::LirSelectWaitOp::Timeout { deadline }
                            })
                            .collect();
                        Some(SuspendOp::SelectWait { operations })
                    }
                    LirRvalue::JoinTask {
                        task,
                        result_ty,
                        cancel_aware,
                        ..
                    } => {
                        let task_ty = task.ty(&function.locals).expect("typed task");
                        let task = operand_local(function, &mut block, task, task_ty, span);
                        Some(SuspendOp::AwaitTask {
                            task,
                            result: (cancel_aware || result_ty != Type::Void).then_some(local),
                            result_ty,
                            cancel_aware,
                            drive: None,
                        })
                    }
                    LirRvalue::IntrinsicCall {
                        intrinsic: intrinsic @ (Intrinsic::TaskJoin | Intrinsic::TaskJoinResult),
                        receiver,
                        receiver_ty,
                        ..
                    } => {
                        let result_ty = builtin_types::unary_arg(&receiver_ty, B::Task)
                            .or_else(|| builtin_types::unary_arg(&receiver_ty, B::LocalTask))
                            .expect("task receiver")
                            .clone();
                        let task = operand_local(function, &mut block, receiver, receiver_ty, span);
                        Some(SuspendOp::AwaitTask {
                            task,
                            result: (intrinsic == Intrinsic::TaskJoinResult
                                || result_ty != Type::Void)
                                .then_some(local),
                            result_ty,
                            cancel_aware: intrinsic == Intrinsic::TaskJoinResult,
                            drive: None,
                        })
                    }
                    value => {
                        block.instrs.push(LirInst::Compute { local, value, span });
                        None
                    }
                };
                if let Some(operation) = operation {
                    let next = BlockId(blocks.len());
                    blocks.push(None);
                    let terminator = std::mem::replace(
                        &mut block.terminator,
                        Terminator::Suspend {
                            operation,
                            resume: next,
                        },
                    );
                    let continuation = LirBlock {
                        terminator_span: block.terminator_span,
                        id: next,
                        instrs: Vec::new(),
                        terminator,
                        recovery: block.recovery.clone(),
                    };
                    let id = block.id.0;
                    blocks[id] = Some(block);
                    block = continuation;
                }
            }
            let id = block.id.0;
            blocks[id] = Some(block);
        }
        function.blocks = blocks
            .into_iter()
            .map(|block| block.expect("planned block"))
            .collect();
    }
}

/// Splitting an actual waiting call appends its continuation after the lock's
/// blocks. Bindings must be installed for the whole frame before emission:
/// a numeric block index is not an execution-order or dominance guarantee.
#[test]
fn lock_body_is_emitted_before_the_let_it_reads() {
    let (_, f) = checked_planned_fixture(
        r#"
fn peek(m: Mutex<i64>) -> i64 {
    sleep(1);
    let mut got = 0;
    lock m as value { got = value; }
    return got;
}
"#,
        "peek",
    );
    let block_of = |pick: &dyn Fn(&LirInst) -> bool| {
        f.blocks
            .iter()
            .position(|block| block.instrs.iter().any(pick))
            .expect("no block holds the instruction")
    };
    let binds = block_of(&|inst| matches!(inst, LirInst::Let { name, .. } if name == "got"));
    let writes = block_of(&|inst| matches!(inst, LirInst::Assign { name, .. } if name == "got"));
    assert!(
        writes < binds,
        "the section writes got in bb{writes} and binds it in bb{binds}; the regression must retain its adverse block order"
    );
}

#[test]
fn cooperative_cycles_have_one_budget_check_per_header() {
    for loops in [1, 8, 32] {
        let mut source = String::from("fn work() { yield();");
        for i in 0..loops {
            source.push_str(&format!(
                "let mut cursor{i} = 0; while cursor{i} < 4 {{ cursor{i} = cursor{i} + 1; }}"
            ));
        }
        source.push('}');
        let (_, planned) = checked_planned_fixture(&source, "work");
        let polls = super::lir_gen::lir_sync_poll_blocks(&planned);
        assert_eq!(polls.iter().filter(|&&poll| poll).count(), loops + 1);
        // Preemption is an emission boundary, not an added source CFG block.
        assert_eq!(
            planned
                .blocks
                .iter()
                .filter(|block| matches!(
                    block.terminator,
                    Terminator::Suspend {
                        operation: SuspendOp::Yield,
                        ..
                    }
                ))
                .count(),
            1
        );
    }
}
