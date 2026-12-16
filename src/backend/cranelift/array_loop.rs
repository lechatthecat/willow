//! Keep confined array headers in SSA between actual safepoint calls.
//!
//! A two-block loop may inspect or store scalar elements but cannot resize,
//! publish, or replace its owner. Its entry and each returning slow poll load
//! the rooted owner and header again. Fast polls remain at every original
//! iteration. Whole-function confinement excludes concurrent aliases.
use super::*;
use crate::ir::lowered::{
    LirFunction, LirInst, LirLocalId, LirOperand as O, LirRvalue as V, Terminator,
};
use crate::semantic::intrinsics::Intrinsic;
use cranelift_codegen::ir::{Block, StackSlot, Value};

#[cfg(test)]
thread_local! { pub(super) static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[inline]
fn visit() {
    #[cfg(test)]
    VISITS.set(VISITS.get() + 1);
}

#[derive(Clone, Copy)]
pub(super) struct Plan {
    pub(super) owner: LirLocalId,
    pub(super) body: usize,
    pub(super) exit: usize,
    pub(super) index: Option<LirLocalId>,
    remainder: Option<(LirLocalId, i64)>,
    unit_step: bool,
    pub(super) direct_guard: bool,
    pub(super) span: crate::diagnostics::Span,
}

fn array(ty: &Type) -> bool {
    matches!(ty, Type::Array(_))
}
fn scalar(ty: &Type) -> bool {
    ty.scalar_layout().is_some() || matches!(ty, Type::F64 | Type::Bool)
}

/// O(locals + instructions + operands + edges). No per-loop whole-body walk.
pub(super) fn confined(f: &LirFunction) -> bool {
    confined_headers(f)
        && !f
            .locals
            .iter()
            .any(|l| matches!(&l.ty, Type::Array(t) if !scalar(t)))
}

/// Every array originates within this function and can only reach other arrays
/// in the same closed graph. Unknown producers, borrows, captures, fields and
/// calls exposing an array reject the proof, including nested array owners.
pub(super) fn confined_headers(f: &LirFunction) -> bool {
    if f.has_suspension()
        || !f.captures.is_empty()
        || array(&f.return_type)
        || f.params.iter().any(|p| p.by_reference || array(&p.ty))
    {
        return false;
    }
    let is_array = |o: &O| matches!(o, O::Local(id) if array(&f.locals[id.0 as usize].ty));
    for block in &f.blocks {
        if !block.recovery.is_empty() {
            return false;
        }
        for inst in &block.instrs {
            visit();
            let allowed = match inst {
                LirInst::Compute { local, value, .. } => {
                    let produces = array(&f.locals[local.0 as usize].ty);
                    let operands = value.operands();
                    if operands.iter().any(|o| !o.is_plain_value()) {
                        return false;
                    }
                    let uses = operands.iter().filter(|o| is_array(o)).count();
                    let source = !produces
                        || matches!(value, V::ArrayAlloc { .. } | V::StaticArray(_))
                        || matches!(value, V::Use(o) if is_array(o))
                        || matches!(value, V::Index { array, .. } if is_array(array));
                    let use_ok = uses == 0
                        || match value {
                            V::Use(_) => produces,
                            V::Index { array, .. } => uses == 1 && is_array(array),
                            V::ArrayStore { array, value, .. } => {
                                is_array(array) && uses == 1 + usize::from(is_array(value))
                            }
                            V::IntrinsicCall {
                                intrinsic: Intrinsic::ArrayLen | Intrinsic::ArrayResize,
                                receiver,
                                ..
                            } => uses == 1 && is_array(receiver),
                            _ => false,
                        };
                    source && use_ok && !matches!(value, V::ReferenceDebug { .. })
                }
                LirInst::Let { local, value, .. } | LirInst::Assign { local, value, .. } => {
                    value.is_plain_value()
                        && array(&f.locals[local.0 as usize].ty) == is_array(value)
                }
                LirInst::ClearScopeRoots { .. } => true,
                _ => false,
            };
            if !allowed {
                return false;
            }
        }
        match &block.terminator {
            Terminator::Jump(_) | Terminator::Return(None) => {}
            Terminator::Branch { cond, .. } | Terminator::Return(Some(cond))
                if cond.is_plain_value() && !is_array(cond) => {}
            _ => return false,
        }
    }
    true
}

/// A unit-step nonnegative induction may carry one literal remainder. All
/// reads precede its sole update; arbitrary steps/rewrites retain division.
fn unit_step(
    f: &LirFunction,
    body: usize,
    index: LirLocalId,
    header_locals: &HashSet<LirLocalId>,
) -> Option<Option<(LirLocalId, i64)>> {
    let mut aliases = HashMap::new();
    let mut increment = None;
    let mut candidate: Option<(LirLocalId, i64)> = None;
    let mut updated = false;
    for inst in &f.blocks[body].instrs {
        visit();
        let observes_header = if let LirInst::Compute { value, .. } = inst {
            value
                .operands()
                .iter()
                .any(|o| o.locals().iter().any(|id| header_locals.contains(id)))
        } else {
            super::transient_roots::inst_locals(inst)
                .iter()
                .any(|id| header_locals.contains(id))
        };
        if observes_header {
            return None;
        }
        if updated && !matches!(inst, LirInst::ClearScopeRoots { .. }) {
            return None;
        }
        match inst {
            LirInst::Compute {
                local,
                value: V::Use(O::Local(source)),
                ..
            } => {
                if *local == index {
                    return None;
                }
                aliases.insert(*local, aliases.get(source).copied().unwrap_or(*source));
            }
            LirInst::Compute {
                local,
                value:
                    V::Binary {
                        op,
                        lhs: O::Local(lhs),
                        rhs: O::Int(rhs),
                        operand_ty: Type::I64,
                    },
                ..
            } if !updated && aliases.get(lhs).copied().unwrap_or(*lhs) == index => {
                if *op == BinOp::Add && *rhs == 1 {
                    increment = Some(*local);
                }
                if *op == BinOp::Rem
                    && *rhs > 1
                    && (candidate.is_none()
                        || candidate.is_some_and(|(_, divisor)| {
                            (divisor as u64).is_power_of_two() && !(*rhs as u64).is_power_of_two()
                        }))
                {
                    // Powers of two already lower to one mask. Spend the one
                    // carried state on a remainder that would need multiply/
                    // shift/subtract, without adding another live loop value.
                    candidate = Some((*local, *rhs));
                }
            }
            LirInst::Assign {
                local,
                value: O::Local(value),
                ..
            } if *local == index => {
                if updated || increment != Some(aliases.get(value).copied().unwrap_or(*value)) {
                    return None;
                }
                updated = true;
            }
            LirInst::Compute { local, .. }
            | LirInst::Let { local, .. }
            | LirInst::Assign { local, .. }
                if *local == index =>
            {
                return None;
            }
            LirInst::Compute { .. }
            | LirInst::Let { .. }
            | LirInst::Assign { .. }
            | LirInst::ClearScopeRoots { .. } => {}
            _ => return None,
        }
    }
    updated.then_some(candidate)
}

#[cfg(test)]
pub(super) fn analyze(f: &LirFunction) -> Vec<Option<Plan>> {
    analyze_with_preds(f, &super::transient_roots::sole_predecessors(f))
}

#[allow(
    clippy::too_many_lines,
    reason = "the bounded loop proof keeps alias identities, owner stability, induction and exit checks together; each scan is linear and separately counted"
)]
pub(super) fn analyze_with_preds(
    f: &LirFunction,
    predecessors: &[Option<usize>],
) -> Vec<Option<Plan>> {
    let mut plans = vec![None; f.blocks.len()];
    if !confined(f) {
        return plans;
    }
    for header in &f.blocks {
        let Terminator::Branch {
            then_block,
            else_block,
            ..
        } = &header.terminator
        else {
            continue;
        };
        let body = &f.blocks[then_block.0];
        if header.id.0 == 0
            || *then_block == header.id
            || *else_block == header.id
            || then_block == else_block
            || predecessors[then_block.0] != Some(header.id.0)
            || predecessors[else_block.0] != Some(header.id.0)
            || !matches!(body.terminator, Terminator::Jump(h) if h == header.id)
            || header.instrs.len() + body.instrs.len() > 64
            || !header.instrs.iter().chain(&body.instrs).all(|i| {
                visit();
                super::transient_roots::gc_free(f, i)
                    && !matches!(
                        i,
                        LirInst::Compute {
                            value: V::Binary { op: BinOp::Pow, .. },
                            ..
                        }
                    )
            })
        {
            continue;
        }
        // Every alias peeled here has exactly one earlier same-block copy.
        let mut aliases = HashMap::new();
        let mut written = HashSet::new();
        let mut length = None;
        let mut length_local = None;
        let mut comparison = None;
        let mut valid = true;
        let mut direct_guard = true;
        for inst in &header.instrs {
            visit();
            if let LirInst::Compute { local, .. }
            | LirInst::Let { local, .. }
            | LirInst::Assign { local, .. } = inst
                && !written.insert(*local)
            {
                valid = false;
                break;
            }
            direct_guard &= match inst {
                LirInst::Compute { local, value, .. } => {
                    f.locals[local.0 as usize].synthetic
                        && matches!(
                            value,
                            V::Use(O::Local(_) | O::Int(_))
                                | V::IntrinsicCall {
                                    intrinsic: Intrinsic::ArrayLen,
                                    ..
                                }
                                | V::Binary {
                                    op: BinOp::Lt,
                                    operand_ty: Type::I64,
                                    ..
                                }
                        )
                }
                LirInst::ClearScopeRoots { locals } => locals.iter().all(|id| written.contains(id)),
                _ => false,
            };
            match inst {
                LirInst::Compute {
                    local,
                    value: V::Use(O::Local(source)),
                    ..
                } => {
                    aliases.insert(*local, aliases.get(source).copied().unwrap_or(*source));
                }
                LirInst::Compute {
                    local,
                    value:
                        V::IntrinsicCall {
                            intrinsic: Intrinsic::ArrayLen,
                            receiver: O::Local(id),
                            ..
                        },
                    span,
                    ..
                } => {
                    if length.is_some() {
                        valid = false;
                        break;
                    }
                    length = Some((aliases.get(id).copied().unwrap_or(*id), *span));
                    length_local = Some(*local);
                }
                LirInst::Compute {
                    local,
                    value:
                        V::Binary {
                            op: BinOp::Lt,
                            lhs: O::Local(index),
                            rhs: O::Local(len),
                            operand_ty: Type::I64,
                        },
                    ..
                } if length.is_some() => {
                    let index = aliases.get(index).copied().unwrap_or(*index);
                    let len = aliases.get(len).copied().unwrap_or(*len);
                    comparison = Some((*local, index, len));
                }
                LirInst::Compute {
                    value: V::Use(_), ..
                }
                | LirInst::ClearScopeRoots { .. } => {}
                _ if length.is_some() => {}
                _ => {
                    valid = false;
                    break;
                }
            }
        }
        let Some((owner, span)) = length else {
            continue;
        };
        if !valid || f.locals[owner.0 as usize].synthetic {
            continue;
        }
        // Source owner is never assigned or cleared during the loop. Copies
        // and scalar stores cannot change its header, including via aliases.
        if header.instrs.iter().chain(&body.instrs).any(|inst| {
            visit();
            match inst {
                LirInst::Compute { local, .. }
                | LirInst::Let { local, .. }
                | LirInst::Assign { local, .. } => *local == owner,
                LirInst::ClearScopeRoots { locals } => locals.contains(&owner),
                _ => true,
            }
        }) {
            continue;
        }
        let index = comparison.and_then(|(test, index, len)| {
            let Terminator::Branch { cond: O::Local(cond), .. } = header.terminator else { return None };
            let cond = aliases.get(&cond).copied().unwrap_or(cond);
            (cond == test && Some(len) == length_local && !f.locals[index.0 as usize].synthetic
                && !header.instrs.iter().any(|i| matches!(i, LirInst::Compute { local, .. } | LirInst::Let { local, .. } | LirInst::Assign { local, .. } if *local == index)))
                .then_some(index)
        });
        let step = index.and_then(|i| unit_step(f, then_block.0, i, &written));
        plans[header.id.0] = Some(Plan {
            owner,
            body: then_block.0,
            exit: else_block.0,
            index,
            remainder: step.flatten(),
            unit_step: step.is_some(),
            direct_guard,
            span,
        });
    }
    plans
}

/// A scalar remainder remains valid across allocating calls: only its source
/// induction may change it. SSA storage excludes address-taken/captured mutable
/// indices, and the final sole unit update is checked by the same proof above.
#[derive(Clone, Copy)]
pub(super) struct RemainderPlan {
    pub(super) body: usize,
    pub(super) index: LirLocalId,
    pub(super) local: LirLocalId,
    pub(super) divisor: i64,
}

pub(super) fn remainder_plans(
    f: &LirFunction,
    preds: &[Option<usize>],
) -> Vec<Option<RemainderPlan>> {
    let mut plans = vec![None; f.blocks.len()];
    for h in &f.blocks {
        let Terminator::Branch {
            cond: O::Local(cond),
            then_block,
            else_block,
        } = h.terminator
        else {
            continue;
        };
        let b = &f.blocks[then_block.0];
        if h.id.0 == 0
            || !h.recovery.is_empty()
            || !b.recovery.is_empty()
            || preds[b.id.0] != Some(h.id.0)
            || preds[else_block.0] != Some(h.id.0)
            || !matches!(b.terminator, Terminator::Jump(id) if id == h.id)
            || h.instrs.len() + b.instrs.len() > 64
        {
            continue;
        }
        let mut aliases = HashMap::new();
        let mut written = HashSet::new();
        let mut comparison = None;
        let valid = h.instrs.iter().all(|inst| {
            visit();
            match inst {
                LirInst::Compute { local, value, .. }
                    if f.locals[local.0 as usize].synthetic && written.insert(*local) =>
                {
                    match value {
                        V::Use(O::Local(source)) => {
                            aliases.insert(*local, aliases.get(source).copied().unwrap_or(*source));
                        }
                        V::Binary {
                            op: BinOp::Lt,
                            lhs: O::Local(index),
                            operand_ty: Type::I64,
                            ..
                        } => {
                            comparison =
                                Some((*local, aliases.get(index).copied().unwrap_or(*index)));
                        }
                        _ => return false,
                    }
                    true
                }
                LirInst::ClearScopeRoots { .. } => true,
                _ => false,
            }
        });
        let Some((test, index)) = comparison else {
            continue;
        };
        if !valid
            || aliases.get(&cond).copied().unwrap_or(cond) != test
            || f.locals[index.0 as usize].synthetic
            || written.contains(&index)
        {
            continue;
        }
        if let Some(Some((local, divisor))) = unit_step(f, b.id.0, index, &written) {
            plans[h.id.0] = Some(RemainderPlan {
                body: b.id.0,
                index,
                local,
                divisor,
            });
        }
    }
    plans
}

/// Cache only the poll counter around one guarded scalar leaf call. No array
/// or managed value is carried across a call by this proof. Every fallback
/// call publishes the counter and reloads it when returning.
pub(super) fn counter_plan(
    f: &LirFunction,
    leaf: LirLocalId,
    preds: &[Option<usize>],
) -> Option<(usize, usize, usize)> {
    for h in &f.blocks {
        let Terminator::Branch {
            then_block,
            else_block,
            ..
        } = h.terminator
        else {
            continue;
        };
        let b = &f.blocks[then_block.0];
        if h.id.0 == 0
            || preds[b.id.0] != Some(h.id.0)
            || preds[else_block.0] != Some(h.id.0)
            || !matches!(b.terminator, Terminator::Jump(id) if id == h.id)
            || h.instrs.len() + b.instrs.len() > 64
        {
            continue;
        }
        let mut found = false;
        if h.instrs.iter().chain(&b.instrs).all(|i| {
            if matches!(i, LirInst::Compute { local, value: V::IndirectCall { spawn: false, .. }, .. } if *local == leaf) {
                found = true; true
            } else {
                super::transient_roots::gc_free(f, i) && !matches!(i, LirInst::Compute { value: V::Binary { op: BinOp::Pow, .. }, .. })
            }
        }) && found { return Some((h.id.0, b.id.0, else_block.0)); }
    }
    None
}

/// Closed two-block allocation loops can keep scalar poll debt in SSA.
/// Each allocating slow path publishes and reloads it; no managed address is
/// cached. Reject cleanup/calls whose effects are not covered by that protocol.
pub(super) fn allocation_counter_plans(
    f: &LirFunction,
    preds: &[Option<usize>],
) -> Vec<(usize, usize, usize)> {
    let mut plans = Vec::new();
    for h in &f.blocks {
        let Terminator::Branch {
            then_block,
            else_block,
            ..
        } = h.terminator
        else {
            continue;
        };
        let b = &f.blocks[then_block.0];
        if h.id.0 == 0
            || !h.recovery.is_empty()
            || !b.recovery.is_empty()
            || preds[b.id.0] != Some(h.id.0)
            || preds[else_block.0] != Some(h.id.0)
            || !matches!(b.terminator, Terminator::Jump(id) if id == h.id)
            || h.instrs.len() + b.instrs.len() > 64
        {
            continue;
        }
        let valid = h.instrs.iter().chain(&b.instrs).all(|i| {
            visit();
            if let LirInst::Compute { value, .. } = i {
                match value {
                    V::ObjectAlloc { .. }
                    | V::EnumAlloc { .. }
                    | V::ArrayAlloc { .. }
                    | V::Index { .. }
                    | V::ArrayStore { .. }
                    | V::FieldLoad { .. }
                    | V::FieldStore { .. } => return true,
                    V::IntrinsicCall {
                        intrinsic: Intrinsic::ArrayLen | Intrinsic::ArrayResize,
                        ..
                    } => return true,
                    V::Binary { op: BinOp::Pow, .. } => return false,
                    _ => {}
                }
            }
            super::transient_roots::gc_free(f, i)
        });
        if valid {
            plans.push((h.id.0, b.id.0, else_block.0));
        }
    }
    plans
}

#[derive(Clone, Copy)]
pub(super) struct CachedHeader {
    slot: StackSlot,
    owner: Variable,
    len: Variable,
    buffer: Variable,
    pub(super) rotated: Option<Block>,
    pub(super) remainder: Option<RollingRemainder>,
    limit: Variable,
    pub(super) reload: Block,
    pub(super) unrolled: Option<[Block; 4]>,
    pub(super) slow: (Block, Variable),
}

#[derive(Clone, Copy)]
pub(super) struct RollingRemainder {
    pub(super) local: LirLocalId,
    pub(super) value: Variable,
    pub(super) divisor: i64,
}

impl FuncGen<'_, '_> {
    pub(super) fn emit_counter_loop_header(
        &mut self,
        hot: Block,
        poll: super::emit_stmt::SyncPoll,
        cache: super::emit_stmt::LoopPoll,
    ) {
        if let Some(state) = self.reuse.append_loop {
            self.emit_append_loop_header(state, hot, poll, cache);
            return;
        }
        let ready = self.builder.create_block();
        self.reuse.loop_poll = None;
        self.emit_sync_safepoint(poll, true);
        self.reload_loop_poll(cache);
        self.builder.ins().jump(ready, &[]);
        self.builder.switch_to_block(hot);
        self.reuse.loop_poll = Some(cache);
        self.emit_sync_safepoint(poll, true);
        self.builder.ins().jump(ready, &[]);
        self.builder.switch_to_block(ready);
    }

    pub(super) fn emit_remainder_loop_header(
        &mut self,
        f: &LirFunction,
        index: LirLocalId,
        hot: Block,
        remainder: RollingRemainder,
        counter: Option<(super::emit_stmt::SyncPoll, super::emit_stmt::LoopPoll)>,
    ) {
        let ready = self.builder.create_block();
        let index = self.load_lir_local(f, index);
        let divisor = self.builder.ins().iconst(types::I64, remainder.divisor);
        let value = self.builder.ins().urem(index, divisor);
        self.builder.def_var(remainder.value, value);
        if let Some((poll, cache)) = counter {
            self.emit_counter_loop_header(hot, poll, cache);
            self.builder.ins().jump(ready, &[]);
            self.builder.switch_to_block(ready);
            self.reuse.lir_reuse = None;
            return;
        }
        self.builder.ins().jump(ready, &[]);
        self.builder.switch_to_block(hot);
        self.builder.ins().jump(ready, &[]);
        self.builder.switch_to_block(ready);
        // The normal source header still emits its original poll and condition.
        self.reuse.lir_reuse = None;
    }

    pub(super) fn prepare_array_header(
        &mut self,
        f: &LirFunction,
        plan: Plan,
        induction: bool,
    ) -> CachedHeader {
        let VarStorage::Stack { slot, .. } =
            self.locals.vars[&f.locals[plan.owner.0 as usize].name]
        else {
            unreachable!()
        };
        let ptr = reference_type(self.module.target_config());
        CachedHeader {
            slot,
            owner: self.builder.declare_var(ptr),
            len: self.builder.declare_var(types::I64),
            buffer: self.builder.declare_var(ptr),
            limit: self.builder.declare_var(types::I64),
            reload: self.builder.create_block(),
            slow: (
                self.builder.create_block(),
                self.builder.declare_var(types::I8),
            ),
            // The plan admits only scalar accesses to the same confined
            // array. Stores cannot resize its header; carried remainders
            // advance at each copied body's original backedge. Both retain
            // the same per-iteration stop check and shared deadline bound.
            unrolled: (induction && plan.direct_guard && f.blocks[plan.body].instrs.len() <= 16)
                .then(|| std::array::from_fn(|_| self.builder.create_block())),
            remainder: plan
                .index
                .filter(|id| self.reuse.lir_nonnegative.contains(&O::Local(*id)))
                .and(plan.remainder)
                .map(|(local, divisor)| RollingRemainder {
                    local,
                    divisor,
                    value: self.builder.declare_var(types::I64),
                }),
            rotated: plan
                .index
                .filter(|id| self.reuse.lir_nonnegative.contains(&O::Local(*id)))
                .map(|_| self.builder.create_block()),
        }
    }

    /// A final, sole +1 update lets the index represent the consumed polls.
    /// Executed iterations are bounded by an array with elements at least two
    /// bytes wide, whose byte size fits i64;
    /// adding an i32 grant cannot overflow i64. Empty loops never compare the
    /// deadline, and wrapping subtraction still recovers their exact counter.
    pub(super) fn array_poll_induction(
        &mut self,
        f: &LirFunction,
        plan: Plan,
    ) -> Option<(Variable, Variable)> {
        if matches!(&f.locals[plan.owner.0 as usize].ty,
            Type::Array(element) if matches!(element.as_ref(), Type::I8 | Type::U8))
        {
            return None;
        }
        let id = plan
            .index
            .filter(|id| plan.unit_step && self.reuse.lir_nonnegative.contains(&O::Local(*id)))?;
        let VarStorage::Value { var } = self.locals.vars[&f.locals[id.0 as usize].name] else {
            return None;
        };
        Some((var, self.builder.declare_var(types::I64)))
    }

    pub(super) fn install_cached_header(&mut self, state: CachedHeader) {
        let owner = self.builder.use_var(state.owner);
        let len = self.builder.use_var(state.len);
        let buffer = self.builder.use_var(state.buffer);
        self.install_array_loop_facts(state.slot, owner, len, buffer);
    }

    pub(super) fn install_rotated_body(
        &mut self,
        f: &LirFunction,
        plan: Plan,
        state: CachedHeader,
    ) {
        self.install_cached_header(state);
        let id = plan.index.expect("rotated induction bound");
        let index = self.load_lir_local(f, id);
        let len = self.builder.use_var(state.len);
        let facts = self.reuse.lir_reuse.as_mut().expect("cached header");
        facts.scalars.insert(id, index);
        facts.bound = Some((index, len));
    }

    /// Split the first visit from backedges, then share one reload path with
    /// all slow polls. Cache only the nominated owner; other arrays retain
    /// ordinary checked accesses. A fault never returns to this loop.
    pub(super) fn emit_array_loop_header(
        &mut self,
        f: &LirFunction,
        plan: Plan,
        state: CachedHeader,
        edges: (Block, Block),
        poll: super::emit_stmt::SyncPoll,
        cache: super::emit_stmt::LoopPoll,
    ) {
        let (hot, body) = edges;
        let CachedHeader {
            slot,
            owner: owner_var,
            len: len_var,
            buffer: buffer_var,
            ..
        } = state;
        let ptr_ty = reference_type(self.module.target_config());
        let reload = state.reload;
        let ready = self.builder.create_block();
        // Initial source edge: preserve its poll-before-inspection order.
        self.reuse.loop_poll = None;
        self.emit_sync_safepoint(poll, true);
        self.builder.ins().jump(reload, &[]);
        self.builder.switch_to_block(hot);
        self.reuse.loop_poll = Some(cache);
        let fast = (plan.direct_guard && cache.induction.is_some())
            .then_some((state.limit, state.unrolled.map_or(body, |blocks| blocks[0])));
        self.emit_sync_safepoint_refresh_to(
            poll,
            true,
            super::emit_stmt::PollContinuation {
                refresh: Some(reload),
                fast_body: fast,
                shared_slow: cache.induction.map(|_| state.slow),
                ..Default::default()
            },
        );
        self.builder.ins().jump(state.rotated.unwrap_or(ready), &[]);
        self.builder.switch_to_block(reload);
        self.reload_loop_poll(cache);
        self.reuse.lir_reuse = Some(Default::default());
        self.diagnostics.fault_site_span = Some(plan.span);
        let owner = self.stack_load(ptr_ty, slot);
        let len = self.emit_array_access(owner, None, None);
        let buffer = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::new(),
            owner,
            willow_abi::array_layout::handle_offset(willow_abi::array_layout::H_BUF),
        );
        if let Some(remainder) = state.remainder {
            let index = self.load_lir_local(f, plan.index.expect("induction"));
            let divisor = self.builder.ins().iconst(types::I64, remainder.divisor);
            let value = self.builder.ins().urem(index, divisor);
            self.builder.def_var(remainder.value, value);
        }
        self.builder.def_var(owner_var, owner);
        self.builder.def_var(len_var, len);
        if let Some((_, deadline)) = cache.induction {
            let deadline = self.builder.use_var(deadline);
            let limit = self.builder.ins().smin(deadline, len);
            // Every unrolled iteration stays below the bound and deadline.
            // Near either end, the ordinary single body handles the remainder.
            let limit = if state.unrolled.is_some() {
                self.builder.ins().iadd_imm_s(limit, -3)
            } else {
                limit
            };
            self.builder.def_var(state.limit, limit);
        }
        self.builder.def_var(buffer_var, buffer);
        self.builder.ins().jump(ready, &[]);
        self.builder.switch_to_block(ready);
        self.install_cached_header(state);
    }

    pub(super) fn install_array_loop_facts(
        &mut self,
        slot: StackSlot,
        owner: Value,
        len: Value,
        buffer: Value,
    ) {
        let mut facts = super::transient_roots::LirReuse::default();
        facts.slots.insert(slot, owner);
        facts.arrays.insert(
            owner,
            super::transient_roots::ArrayFacts {
                len,
                buffer: Some(buffer),
            },
        );
        self.reuse.lir_reuse = Some(facts);
    }
}
