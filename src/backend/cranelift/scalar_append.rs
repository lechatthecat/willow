//! Fuse a proven scalar resize/store sequence without changing source evaluation.
use super::*;
use crate::ir::lowered::{
    LirBlock, LirFunction, LirInst, LirLocalId, LirOperand as O, LirRvalue as V,
};
use crate::semantic::intrinsics::Intrinsic;
use cranelift_codegen::ir::{Block, MemFlagsData, StackSlot, Value};
use willow_abi::runtime_symbols::names as rt;

#[cfg(test)]
thread_local! { pub(super) static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[inline]
fn visit() {
    #[cfg(test)]
    VISITS.set(VISITS.get() + 1);
}

#[derive(Clone)]
pub(super) struct Plan {
    pub(super) store: usize,
    pub(super) array: O,
    pub(super) index: O,
    pub(super) length: O,
    pub(super) value: O,
    pub(super) element: Type,
}

#[derive(Default)]
pub(super) struct Prepared {
    pub(super) plans: HashMap<(usize, usize), Plan>,
    pub(super) skipped: HashSet<(usize, usize)>,
}

/// Count uses once, then discard only the synthetic copies consumed solely by
/// a fused store. Dead copy removal is bounded by each append's look-around.
pub(super) fn prepare(f: &LirFunction) -> Prepared {
    let mut uses = vec![0usize; f.locals.len()];
    for block in &f.blocks {
        for inst in &block.instrs {
            visit();
            let operands = if let LirInst::Compute { value, .. } = inst {
                value
                    .operands()
                    .into_iter()
                    .flat_map(|o| o.locals())
                    .collect()
            } else {
                super::transient_roots::inst_locals(inst)
            };
            for local in operands {
                uses[local.0 as usize] += 1;
            }
        }
        for local in super::transient_roots::terminator_locals(&block.terminator) {
            uses[local.0 as usize] += 1;
        }
    }
    let mut result = Prepared::default();
    for block in &f.blocks {
        for at in 0..block.instrs.len() {
            let Some(plan) = plan(f, block, at) else {
                continue;
            };
            let LirInst::Compute { value, .. } = &block.instrs[plan.store] else {
                unreachable!()
            };
            for operand in value.operands() {
                for id in operand.locals() {
                    uses[id.0 as usize] -= 1;
                }
            }
            // The fused operation reads these values at the resize point.
            for operand in [&plan.array, &plan.index, &plan.length, &plan.value] {
                for id in operand.locals() {
                    uses[id.0 as usize] += 1;
                }
            }
            result.skipped.insert((block.id.0, plan.store));
            for i in (at + 1..plan.store).rev() {
                if let LirInst::Compute {
                    local,
                    value: V::Use(value),
                    ..
                } = &block.instrs[i]
                    && f.locals[local.0 as usize].synthetic
                    && !f.locals[local.0 as usize].is_gc_owner()
                    && uses[local.0 as usize] == 0
                {
                    result.skipped.insert((block.id.0, i));
                    for id in value.locals() {
                        uses[id.0 as usize] -= 1;
                    }
                }
            }
            result.plans.insert((block.id.0, at), plan);
        }
    }
    result
}

// Bounded look-around makes all candidate analysis O(instructions + operands),
// even in a block containing many resizes which cannot be combined.
const WINDOW: usize = 16;

pub(super) fn plan(f: &LirFunction, block: &LirBlock, at: usize) -> Option<Plan> {
    let LirInst::Compute {
        value:
            V::IntrinsicCall {
                intrinsic: Intrinsic::ArrayResize,
                receiver,
                args,
                receiver_ty,
                ..
            },
        ..
    } = &block.instrs[at]
    else {
        return None;
    };
    let Type::Array(element) = receiver_ty else {
        return None;
    };
    if !(element.scalar_layout().is_some() || matches!(**element, Type::F64 | Type::Bool)) {
        return None;
    }
    let before = &block.instrs[at.saturating_sub(WINDOW)..at];
    let mut aliases: HashMap<LirLocalId, O> = HashMap::new();
    let resolve = |operand: &O, aliases: &HashMap<LirLocalId, O>| {
        if let O::Local(id) = operand {
            aliases.get(id).cloned().unwrap_or_else(|| operand.clone())
        } else {
            operand.clone()
        }
    };
    let mut before_defs = HashSet::new();
    let mut post_values = HashMap::new();
    let mut lengths = HashMap::new();
    let mut increments = HashMap::new();
    for inst in before {
        visit();
        if let LirInst::Compute { local, .. } | LirInst::Let { local, .. } = inst {
            before_defs.insert(*local);
        }
        match inst {
            LirInst::Compute {
                local,
                value: V::Use(value),
                ..
            }
            | LirInst::Let { local, value, .. }
                if value.is_plain_value()
                    && value.ty(&f.locals).as_ref() == Some(&f.locals[local.0 as usize].ty) =>
            {
                aliases.insert(*local, resolve(value, &aliases));
            }
            LirInst::Compute {
                local,
                value:
                    V::IntrinsicCall {
                        intrinsic: Intrinsic::ArrayLen,
                        receiver,
                        ..
                    },
                ..
            } => {
                lengths.insert(*local, resolve(receiver, &aliases));
            }
            LirInst::Compute {
                local,
                value:
                    V::Binary {
                        op: crate::parser::ast::BinOp::Add,
                        lhs,
                        rhs: O::Int(1),
                        operand_ty: Type::I64,
                    },
                ..
            } => {
                increments.insert(*local, resolve(lhs, &aliases));
            }
            LirInst::ClearScopeRoots { .. } => {}
            // Earlier unrelated work is fine, but invalidates proofs which
            // could have observed a different length or owner.
            _ => {
                aliases.clear();
                lengths.clear();
                increments.clear();
                before_defs.clear();
            }
        }
    }
    let length = args.first()?;
    let O::Local(length_id) = resolve(length, &aliases) else {
        return None;
    };
    let index = increments.get(&length_id)?.clone();
    let O::Local(index_id) = &index else {
        return None;
    };
    if lengths.get(index_id)? != &resolve(receiver, &aliases) {
        return None;
    }
    for (distance, inst) in block.instrs.iter().skip(at + 1).take(WINDOW).enumerate() {
        visit();
        match inst {
            LirInst::Compute {
                local,
                value: V::Use(value),
                ..
            } if value.is_plain_value() => {
                aliases.insert(*local, resolve(value, &aliases));
                post_values.insert(*local, resolve(value, &post_values));
            }
            LirInst::ClearScopeRoots { .. } => {}
            LirInst::Compute {
                value:
                    V::ArrayStore {
                        array,
                        index: stored_index,
                        value,
                        element: stored_element,
                    },
                ..
            } if stored_element == &**element
                && value.is_plain_value()
                && resolve(array, &aliases) == resolve(receiver, &aliases)
                && resolve(stored_index, &aliases) == index =>
            {
                // Preserve the value captured before resize. Reading a
                // parameter/reference only after a potentially yielding growth
                // is not equivalent to moving that read before the call.
                let value = resolve(value, &post_values);
                if matches!(&value, O::Local(id) if !before_defs.contains(id)) {
                    return None;
                }
                if value.ty(&f.locals).as_ref() != Some(&**element) {
                    return None;
                }
                return Some(Plan {
                    store: at + 1 + distance,
                    array: receiver.clone(),
                    index,
                    length: length.clone(),
                    value,
                    element: (**element).clone(),
                });
            }
            _ => return None,
        }
    }
    None
}

#[derive(Clone, Copy)]
pub(super) struct Cached {
    pub(super) slot: StackSlot,
    pub(super) owner: Variable,
    len: Variable,
    cap: Variable,
    buffer: Variable,
    fixed: bool,
    bound: Option<Value>,
}

/// One nominated append in a confined two-block loop. No other instruction
/// may allocate or change the receiver's identity/length. Foreign aliases,
/// captures, borrowed arrays, calls, cleanup and suspension reject the proof.
pub(super) fn loop_owner(f: &LirFunction, body: usize, prepared: &Prepared) -> Option<LirLocalId> {
    let block = &f.blocks[body];
    let mut aliases = HashMap::new();
    let mut written = HashSet::new();
    let mut owner = None;
    for (at, inst) in block.instrs.iter().enumerate() {
        visit();
        if let LirInst::Compute { local, .. }
        | LirInst::Let { local, .. }
        | LirInst::Assign { local, .. } = inst
        {
            written.insert(*local);
            if !matches!(
                inst,
                LirInst::Compute {
                    value: V::Use(O::Local(_)),
                    ..
                } | LirInst::Let {
                    value: O::Local(_),
                    ..
                } | LirInst::Assign {
                    value: O::Local(_),
                    ..
                }
            ) {
                aliases.remove(local);
            }
        }
        if let Some(plan) = prepared.plans.get(&(body, at)) {
            if owner.is_some() {
                return None;
            }
            let O::Local(id) = plan.array else {
                return None;
            };
            owner = Some(aliases.get(&id).copied().unwrap_or(id));
            continue;
        }
        if prepared.skipped.contains(&(body, at)) {
            continue;
        }
        if !super::transient_roots::gc_free(f, inst) {
            return None;
        }
        match inst {
            LirInst::Compute {
                local,
                value: V::Use(O::Local(source)),
                ..
            }
            | LirInst::Let {
                local,
                value: O::Local(source),
                ..
            }
            | LirInst::Assign {
                local,
                value: O::Local(source),
                ..
            } => {
                aliases.insert(*local, aliases.get(source).copied().unwrap_or(*source));
            }
            _ => {}
        }
    }
    owner.filter(|id| !written.contains(id))
}

/// Cache one stable private owner in an allocating loop. Every allocating
/// operation accepted here refreshes metadata on its cold path. No resize or
/// unknown call is allowed; mutation of elements leaves the header unchanged.
pub(super) fn fixed_loop_owner(f: &LirFunction, body: usize) -> Option<LirLocalId> {
    let mut aliases = HashMap::new();
    let mut written = HashSet::new();
    let mut candidates = Vec::new();
    for inst in &f.blocks[body].instrs {
        visit();
        if let LirInst::Compute { local, .. }
        | LirInst::Let { local, .. }
        | LirInst::Assign { local, .. } = inst
        {
            written.insert(*local);
            if !matches!(
                inst,
                LirInst::Compute {
                    value: V::Use(O::Local(_)),
                    ..
                } | LirInst::Let {
                    value: O::Local(_),
                    ..
                } | LirInst::Assign {
                    value: O::Local(_),
                    ..
                }
            ) {
                aliases.remove(local);
            }
        }
        match inst {
            LirInst::Compute {
                local,
                value: V::Use(O::Local(source)),
                ..
            }
            | LirInst::Let {
                local,
                value: O::Local(source),
                ..
            }
            | LirInst::Assign {
                local,
                value: O::Local(source),
                ..
            } => {
                aliases.insert(*local, aliases.get(source).copied().unwrap_or(*source));
            }
            LirInst::Compute {
                value:
                    V::Index {
                        array: O::Local(id),
                        ..
                    }
                    | V::ArrayStore {
                        array: O::Local(id),
                        ..
                    },
                ..
            } => {
                candidates.push(aliases.get(id).copied().unwrap_or(*id));
            }
            LirInst::Compute {
                value: V::ObjectAlloc { .. } | V::ArrayAlloc { .. } | V::EnumAlloc { .. },
                ..
            } => {}
            _ if super::transient_roots::gc_free(f, inst) => {}
            _ => return None,
        }
    }
    candidates.into_iter().find(|id| !written.contains(id))
}

impl FuncGen<'_, '_> {
    pub(super) fn prepare_append_loop(
        &mut self,
        f: &LirFunction,
        owner: LirLocalId,
        fixed: bool,
    ) -> Option<Cached> {
        let VarStorage::Stack { slot, .. } = self.locals.vars[&f.locals[owner.0 as usize].name]
        else {
            return None;
        };
        let ptr = reference_type(self.module.target_config());
        Some(Cached {
            slot,
            owner: self.builder.declare_var(ptr),
            len: self.builder.declare_var(types::I64),
            cap: self.builder.declare_var(types::I64),
            buffer: self.builder.declare_var(ptr),
            fixed,
            bound: None,
        })
    }

    /// Bounds on a fixed private array remain valid across relocation. The
    /// cache is reset on every emitted LIR block and only accepts the exact
    /// scalar SSA index; neither a changed index nor another owner matches.
    pub(super) fn fixed_array_bound(&mut self, array: Value, index: Value, remember: bool) -> bool {
        let Some(mut state) = self.reuse.append_loop.filter(|state| state.fixed) else {
            return false;
        };
        let owner = self.builder.use_var(state.owner);
        let dfg = &self.builder.func.dfg;
        if dfg.resolve_aliases(array) != dfg.resolve_aliases(owner) {
            return false;
        }
        let index = dfg.resolve_aliases(index);
        let bounded = state
            .bound
            .is_some_and(|value| dfg.resolve_aliases(value) == index);
        if remember {
            state.bound = Some(index);
            self.reuse.append_loop = Some(state);
        }
        bounded
    }

    pub(super) fn private_loop_buffer(&mut self, buffer: Value) -> bool {
        let Some(state) = self.reuse.append_loop.filter(|state| state.fixed) else {
            return false;
        };
        let cached = self.builder.use_var(state.buffer);
        self.builder.func.dfg.resolve_aliases(buffer)
            == self.builder.func.dfg.resolve_aliases(cached)
    }

    pub(super) fn reload_append_loop(&mut self, state: Cached) {
        use willow_abi::array_layout as a;
        let ptr = reference_type(self.module.target_config());
        let owner = self.stack_load(ptr, state.slot);
        self.builder.def_var(state.owner, owner);
        for (var, offset) in [
            (state.len, a::H_LEN),
            (state.cap, a::H_CAP),
            (state.buffer, a::H_BUF),
        ] {
            let value = self.builder.ins().load(
                ptr,
                MemFlagsData::trusted(),
                owner,
                a::handle_offset(offset),
            );
            self.builder.def_var(var, value);
        }
    }

    pub(super) fn install_append_loop(&mut self, state: Cached) {
        let owner = self.builder.use_var(state.owner);
        let len = self.builder.use_var(state.len);
        let buffer = self.builder.use_var(state.buffer);
        let facts = self.reuse.lir_reuse.get_or_insert_with(Default::default);
        facts.slots.insert(state.slot, owner);
        facts.arrays.insert(
            owner,
            super::transient_roots::ArrayFacts {
                len,
                buffer: Some(buffer),
            },
        );
    }

    pub(super) fn emit_append_loop_header(
        &mut self,
        state: Cached,
        hot: Block,
        poll: super::emit_stmt::SyncPoll,
        cache: super::emit_stmt::LoopPoll,
    ) {
        let reload = self.builder.create_block();
        let ready = self.builder.create_block();
        self.reuse.loop_poll = None;
        self.emit_sync_safepoint(poll, true);
        self.builder.ins().jump(reload, &[]);
        self.builder.switch_to_block(hot);
        self.reuse.loop_poll = Some(cache);
        self.emit_sync_safepoint_refresh_to(
            poll,
            true,
            super::emit_stmt::PollContinuation {
                refresh: Some(reload),
                ..Default::default()
            },
        );
        self.builder.ins().jump(ready, &[]);
        self.builder.switch_to_block(reload);
        self.reload_loop_poll(cache);
        self.reload_append_loop(state);
        self.builder.ins().jump(ready, &[]);
        self.builder.switch_to_block(ready);
        self.install_append_loop(state);
    }

    pub(super) fn emit_scalar_append(&mut self, f: &LirFunction, plan: &Plan) -> Value {
        use willow_abi::array_layout as layout;
        let array = self.emit_lir_operand(f, &plan.array);
        let index = self.emit_lir_operand(f, &plan.index);
        let length = self.emit_lir_operand(f, &plan.length);
        let value = self.emit_lir_operand(f, &plan.value);
        let word = self.emit_to_storage_word(value, &plan.element);
        let cap = if let Some(state) = self.reuse.append_loop {
            self.builder.use_var(state.cap)
        } else {
            self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                array,
                layout::handle_offset(layout::H_CAP),
            )
        };
        let available = self.builder.ins().icmp(IntCC::UnsignedLessThan, index, cap);
        let fast = self.builder.create_block();
        let slow = self.builder.create_block();
        let done = self.builder.create_block();
        self.builder.set_cold_block(slow);
        self.builder.ins().brif(available, fast, &[], slow, &[]);
        self.builder.switch_to_block(fast);
        self.builder.seal_block(fast);
        let ptr_ty = reference_type(self.module.target_config());
        let buffer = if let Some(state) = self.reuse.append_loop {
            self.builder.use_var(state.buffer)
        } else {
            self.builder.ins().load(
                ptr_ty,
                MemFlagsData::new(),
                array,
                layout::handle_offset(layout::H_BUF),
            )
        };
        let width = plan.element.scalar_width();
        let offset = self.builder.ins().imul_imm_s(index, i64::from(width));
        let slot = self.builder.ins().iadd(buffer, offset);
        let word = match width {
            1 => self.builder.ins().ireduce(types::I8, word),
            2 => self.builder.ins().ireduce(types::I16, word),
            4 => self.builder.ins().ireduce(types::I32, word),
            8 => word,
            _ => unreachable!("scalar array width"),
        };
        self.builder
            .ins()
            .store(MemFlagsData::new(), word, slot, layout::WORD_BYTES);
        self.builder
            .ins()
            .store(MemFlagsData::new(), length, buffer, 0);
        self.builder.ins().store(
            MemFlagsData::new(),
            length,
            array,
            layout::handle_offset(layout::H_LEN),
        );
        if let Some(state) = self.reuse.append_loop {
            self.builder.def_var(state.len, length);
        }
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(slow);
        self.builder.seal_block(slow);
        // The length/null and checked addition ran at their original source
        // positions. The scalar argument was evaluated before that length.
        // Growth may move the array; no raw buffer survives this call.
        self.emit_push_call_root(array);
        let value = self.emit_lir_operand(f, &plan.value);
        let word = self.emit_to_storage_word(value, &plan.element);
        self.emit_void_runtime_call(rt::willow_array_push, &[array, word]);
        self.emit_pop_roots_n(1);
        self.roots.gc_root_count -= 1;
        if let Some(state) = self.reuse.append_loop {
            self.reload_append_loop(state);
        }
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(done);
        self.builder.seal_block(done);
        if let Some(state) = self.reuse.append_loop {
            self.install_append_loop(state);
        }
        self.builder.ins().iconst(types::I8, 0)
    }
}
