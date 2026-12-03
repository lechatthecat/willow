//! Liveness for the executable graph after inferred suspension edges are added.
use super::*;
use crate::ir::lowered::{LirBlock, LirInst, LirSelectOp, Terminator};

/// Reads precede writes. `write == false` identifies an input use.
pub(crate) fn visit_instruction_locals(inst: &LirInst, mut visit: impl FnMut(LirLocalId, bool)) {
    match inst {
        LirInst::Compute { local, value, .. } => {
            for operand in value.iter_operands() {
                for local in operand.iter_locals() {
                    visit(local, false);
                }
            }
            visit(*local, true);
        }
        LirInst::Let { local, value, .. } | LirInst::Assign { local, value, .. } => {
            for local in value.iter_locals() {
                visit(local, false);
            }
            visit(*local, true);
        }
        LirInst::Defer { body, .. } => {
            for local in &body.captures {
                visit(*local, false);
            }
        }
        LirInst::SelectInit { operations } => {
            for operation in operations {
                if let LirSelectOp::Timeout { millis, deadline } = operation {
                    visit(*millis, false);
                    visit(*deadline, true);
                } else {
                    select_inputs(operation, |id| visit(id, false));
                }
            }
        }
        LirInst::SelectProbe {
            operations, ready, ..
        } => {
            for operation in operations {
                select_inputs(operation, |id| visit(id, false));
            }
            for local in ready.iter().flatten() {
                visit(*local, true);
            }
        }
        LirInst::SelectPick { ready, chosen } => {
            for local in ready.iter().flatten() {
                visit(*local, false);
            }
            visit(*chosen, true);
        }
        LirInst::SelectUnregister { operations, winner } => {
            visit(*winner, false);
            for operation in operations {
                select_inputs(operation, |id| visit(id, false));
            }
        }
        LirInst::SelectCommit { operation, success } => {
            select_inputs(operation, |id| visit(id, false));
            if let LirSelectOp::Recv {
                binding: Some(id), ..
            }
            | LirSelectOp::Join {
                binding: Some(id), ..
            } = operation
            {
                visit(*id, true);
            }
            visit(*success, true);
        }
        LirInst::ReleaseLock(slots)
        | LirInst::EnterDeferScope {
            lock: Some(slots), ..
        } => {
            for local in slots.all_locals() {
                visit(local, false);
            }
        }
        LirInst::MatchTest {
            scrutinee, result, ..
        } => {
            visit(*scrutinee, false);
            visit(*result, true);
        }
        LirInst::MatchBind {
            scrutinee,
            bindings,
            ..
        } => {
            visit(*scrutinee, false);
            for local in bindings {
                visit(*local, true);
            }
        }
        LirInst::EnterDeferScope { .. }
        | LirInst::LeaveDeferScope { .. }
        | LirInst::RestoreCallPreparation { .. }
        | LirInst::FlushDefers { .. }
        | LirInst::ClearScopeRoots { .. }
        | LirInst::Unsupported { .. } => {}
    }
}

fn select_inputs(operation: &LirSelectOp, mut read: impl FnMut(LirLocalId)) {
    match operation {
        LirSelectOp::Recv { channel, .. } => read(*channel),
        LirSelectOp::Send { channel, value, .. } => {
            read(*channel);
            read(*value);
        }
        LirSelectOp::Join { task, .. } => read(*task),
        LirSelectOp::Timeout { deadline, .. } => read(*deadline),
        LirSelectOp::Default => {}
    }
}

impl Liveness {
    pub(crate) fn compute_executable(blocks: &[LirBlock], local_count: usize) -> Self {
        let words = local_count.div_ceil(64);
        let mut uses = BlockSets::new(blocks.len(), words);
        let mut defs = BlockSets::new(blocks.len(), words);
        let mut preds = vec![Vec::new(); blocks.len()];
        for (index, block) in blocks.iter().enumerate() {
            debug_assert_eq!(index, block.id.0);
            let mut visit = |id: LirLocalId, written: bool| {
                if written {
                    insert(defs.row_mut(index), id);
                } else if !contains(defs.row(index), id) {
                    insert(uses.row_mut(index), id);
                }
            };
            for instruction in &block.instrs {
                visit_instruction_locals(instruction, &mut visit);
            }
            match &block.terminator {
                Terminator::Branch {
                    cond,
                    then_block,
                    else_block,
                } => {
                    for id in cond.iter_locals() {
                        visit(id, false);
                    }
                    preds[then_block.0].push((index, false));
                    preds[else_block.0].push((index, false));
                }
                Terminator::Suspend { operation, resume } => {
                    // Results/driver scratch are defined by the suspension
                    // emitter, but keeping them live is conservative and also
                    // ensures they have stable storage at the resume entry.
                    operation.for_each_local(|id| visit(id, false));
                    preds[resume.0].push((index, false));
                }
                Terminator::Jump(target) => preds[target.0].push((index, false)),
                Terminator::Return(Some(value)) => {
                    for id in value.iter_locals() {
                        visit(id, false);
                    }
                }
                Terminator::Return(None) | Terminator::CleanupReturn => {}
            }
            for target in &block.recovery {
                preds[target.0].push((index, true));
            }
        }
        solve(uses, defs, &preds)
    }
}
