//! Managed values whose lifetimes need no shadow-stack root.
//!
//! Lowering copies a method receiver into a synthetic temporary, so
//! `while i < values.len()` evaluates `t = values; t.len()` on every trip,
//! and copies a called function value, so `f(x)` evaluates `t = f; t(x)`.
//! A GC-managed temporary normally gets a rooted stack slot that is stored,
//! reloaded and nulled again, and those stores also keep Cranelift from
//! forwarding the owner and length loads to the loop body.
//!
//! A root is only needed while a collection can move the referent, that is,
//! across a GC point. A temporary qualifies for a plain SSA value when:
//!
//! * it is written once in one block. Conservative callers restrict this to
//!   array/function temporaries; optimized synchronous code also admits class
//!   values and local bindings. Debug-visible bindings retain their storage;
//! * every read is a later instruction of the same block that only inspects
//!   the array (`len`, a scalar-element index, or a scalar-element store) or
//!   calls the function value (as the callee only, not also as an argument);
//! * every instruction after the write and before its last read is GC-free
//!   on all paths that continue: scalar arithmetic, copies, scalar array
//!   reads, scalar array stores and lengths, nonallocating field/payload
//!   stores, and root clears. A final resize roots its receiver on the slow
//!   path. Faults in these operations
//!   (bounds, null, overflow, zero divisor) raise and never rejoin, so a
//!   recovered panic resumes in another block, where the temporary is dead.
//!   An array inspection is itself GC-free. An indirect call reads its callee
//!   before transferring control, and the called body roots the function
//!   value it receives as its trailing environment argument (a named
//!   function never reads it), so the call needs no caller-side root.
//!
//! The block-entry safepoint precedes every instruction of the block. Only
//! synchronous bodies use this: a cooperative body may suspend at a task
//! boundary inside a block.
//!
//! The same GC-free runs let codegen reuse what an earlier instruction of
//! the run loaded ([`LirReuse`]): no collection can move an array or change
//! its header inside the run, so the owner read from a root slot, the length
//! and the buffer pointer stay valid until a slot store or the run ends. A
//! run continues into a block whose only predecessor was just emitted and
//! that has no entry poll, so a loop header's poll always starts a new one.
//!
//! Cost: one pass over instructions and operands plus one prefix count per
//! block, so O(instructions + operands) per function.

use crate::ir::ir_variants;
use crate::ir::lowered::{LirFunction, LirInst, LirLocalId, LirOperand, LirRvalue, Terminator};
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
use crate::semantic::ids::SemanticType as Type;
use crate::semantic::intrinsics::{AdtMethod, Intrinsic};
use cranelift_codegen::ir::{StackSlot, Value};
use std::collections::{HashMap, HashSet};

/// Facts established by the current GC-free run (see the module docs).
#[derive(Clone, Default)]
pub(super) struct LirReuse {
    /// Most recently allocated object in this GC-free run. This only selects
    /// the complete runtime barrier on a filter miss; it never elides a check.
    pub(super) fresh_object: Option<Value>,
    /// Array owner last loaded from a root slot; a store to the slot drops it.
    pub(super) slots: HashMap<StackSlot, Value>,
    /// Header of a non-null array handle.
    pub(super) arrays: HashMap<Value, ArrayFacts>,
    /// Preserve scalar SSA identity along the run's single-predecessor edges;
    /// an unsealed successor would otherwise create a distinct alias value.
    /// A local store invalidates its entry, and a poll drops the entire run.
    pub(super) scalars: HashMap<LirLocalId, Value>,
    /// A nonnegative signed comparison, awaiting its actual branch.
    pub(super) comparison: Option<(Value, Value, Value)>,
    /// Bound valid only on this true successor, never the false edge.
    pub(super) branch_bound: Option<(usize, Value, Value)>,
    /// Exact SSA index/length pair established on entry to this run.
    pub(super) bound: Option<(Value, Value)>,
}

impl LirReuse {
    /// Facts carried to a successor are copied once per edge, so only a
    /// bounded set travels: a long GC-free chain cannot make the copies
    /// quadratic.
    pub(super) fn carriable(&self) -> bool {
        const CARRY_LIMIT: usize = 16;
        self.slots.len() + self.arrays.len() + self.scalars.len() <= CARRY_LIMIT
    }
}

#[derive(Clone, Copy)]
pub(super) struct ArrayFacts {
    /// Validated as not negative.
    pub(super) len: Value,
    pub(super) buffer: Option<Value>,
}

#[derive(Clone, Copy)]
enum State {
    Unseen,
    Defined {
        block: usize,
        at: usize,
        last_read: usize,
    },
    Rejected,
}

#[cfg(test)]
pub(super) fn unrooted_transient_temps(f: &LirFunction) -> HashSet<LirLocalId> {
    unrooted_call_temps(f, false)
}

#[cfg(test)]
pub(super) fn unrooted_call_temps(f: &LirFunction, method_receivers: bool) -> HashSet<LirLocalId> {
    unrooted_with_appends(
        f,
        method_receivers,
        &Default::default(),
        &Default::default(),
    )
}

fn pointer_types(
    f: &LirFunction,
    method_receivers: bool,
    nullable_options: &HashSet<LirLocalId>,
) -> HashSet<Type> {
    let mut classes = HashSet::new();
    if method_receivers {
        for inst in f.blocks.iter().flat_map(|block| &block.instrs) {
            if let LirInst::Compute { value, .. } = inst {
                match value {
                    LirRvalue::ObjectAlloc { class } => {
                        classes.insert(Type::Named(*class));
                    }
                    LirRvalue::FieldLoad { object_ty, .. }
                    | LirRvalue::FieldStore { object_ty, .. } => {
                        classes.insert(object_ty.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    classes.extend(
        nullable_options
            .iter()
            .map(|id| f.locals[id.0 as usize].ty.clone()),
    );
    classes
}

fn inspected_nullable(
    inst: &LirInst,
    nullable_options: &HashSet<LirLocalId>,
) -> Option<LirLocalId> {
    match inst {
        LirInst::Compute {
            value:
                LirRvalue::EnumMethod {
                    receiver: LirOperand::Local(id),
                    method,
                    args,
                    ..
                },
            ..
        } if nullable_options.contains(id)
            && args.is_empty()
            && matches!(
                method,
                AdtMethod::IsSome | AdtMethod::IsNone | AdtMethod::Unwrap
            ) =>
        {
            Some(*id)
        }
        _ => None,
    }
}

pub(super) fn unrooted_with_appends(
    f: &LirFunction,
    method_receivers: bool,
    appends: &super::scalar_append::Prepared,
    nullable_options: &HashSet<LirLocalId>,
) -> HashSet<LirLocalId> {
    let pointers = pointer_types(f, method_receivers, nullable_options);
    let pointer = |ty: &Type| is_array(ty) || is_function(ty) || pointers.contains(ty);
    let mut states: Vec<State> = f
        .locals
        .iter()
        .map(|local| {
            if (local.synthetic || is_function(&local.ty) || method_receivers)
                && !local.parameter
                && !local.is_gc_owner()
                && (is_array(&local.ty)
                    || is_function(&local.ty)
                    || (method_receivers && matches!(local.ty, Type::Named(_) | Type::Generic(..))))
            {
                State::Unseen
            } else {
                State::Rejected
            }
        })
        .collect();
    let reject = |states: &mut Vec<State>, local: LirLocalId| {
        if let Some(state) = states.get_mut(local.0 as usize) {
            *state = State::Rejected;
        }
    };
    // A nullable Option constructor initially writes zero. Its payload store
    // starts the actual pointer lifetime; that null placeholder needs no root.
    let mut null_placeholder = vec![false; f.locals.len()];
    // Prefix counts of instructions that may reach a GC point, per block.
    let mut gc_points: Vec<Vec<u32>> = Vec::with_capacity(f.blocks.len());
    for (block_index, block) in f.blocks.iter().enumerate() {
        let mut prefix = Vec::with_capacity(block.instrs.len() + 1);
        let mut count = 0;
        prefix.push(count);
        for (at, inst) in block.instrs.iter().enumerate() {
            if appends.skipped.contains(&(block_index, at)) {
                if let LirInst::Compute { local, .. } = inst {
                    // A removed copy has no remaining read. Its clear need
                    // not reserve or write a shadow-stack slot either.
                    states[local.0 as usize] = State::Defined {
                        block: block_index,
                        at,
                        last_read: at,
                    };
                }
                prefix.push(count);
                continue;
            }
            let preparation = method_receivers
                && matches!(
                    inst,
                    LirInst::Compute {
                        value: LirRvalue::PrepareMethod { .. },
                        ..
                    }
                );
            let nullable_inspection = inspected_nullable(inst, nullable_options);
            count += u32::from(!gc_free(f, inst) && !preparation && nullable_inspection.is_none());
            prefix.push(count);
            if let LirInst::Compute { local, value, .. } = inst {
                let initializes_null = nullable_options.contains(local)
                    && matches!(value, LirRvalue::EnumAlloc { .. });
                let replaces_null = null_placeholder[local.0 as usize]
                    && matches!(value, LirRvalue::EnumPayloadStore { object: LirOperand::Local(id), .. } if id == local);
                let resizing = if method_receivers {
                    match value {
                        LirRvalue::IntrinsicCall {
                            intrinsic: Intrinsic::ArrayResize,
                            receiver: LirOperand::Local(id),
                            receiver_ty: Type::Array(element),
                            ..
                        } if scalar(element) => Some(*id),
                        _ => None,
                    }
                } else {
                    None
                };
                let inspected = inspected_array(value)
                    .or(nullable_inspection)
                    .or(resizing)
                    .or_else(|| called_value(value))
                    .or_else(|| method_receivers.then(|| called_receiver(value)).flatten())
                    .or_else(|| {
                        if let LirRvalue::Use(LirOperand::Local(id)) = value
                            && is_function(&f.locals[id.0 as usize].ty)
                        {
                            Some(*id)
                        } else {
                            None
                        }
                    });
                let aggregate = method_receivers
                    && match value {
                        LirRvalue::FieldLoad { .. }
                        | LirRvalue::StaticField { .. }
                        | LirRvalue::StaticArray(_) => true,
                        LirRvalue::FieldStore { .. } | LirRvalue::EnumPayloadStore { .. } => true,
                        LirRvalue::Use(value) => {
                            value.is_plain_value()
                                && value.ty(&f.locals).is_some_and(|ty| pointer(&ty))
                        }
                        // Aggregate reads of interface/inline-pair elements
                        // retain their ordinary roots. Only representations
                        // recognized by this pointer-lifetime analysis qualify.
                        LirRvalue::Index { element, .. } => scalar(element) || pointer(element),
                        LirRvalue::ArrayStore { element, value, .. } => {
                            pointer(element) && value.ty(&f.locals).as_ref() == Some(element)
                        }
                        _ => false,
                    };
                for operand in value.operands() {
                    for id in operand.locals() {
                        if replaces_null && id == *local {
                            continue;
                        }
                        let direct = matches!(operand, LirOperand::Local(_));
                        match states.get(id.0 as usize).copied() {
                            Some(State::Defined { block, at: def, .. })
                                if direct
                                    && block == block_index
                                    && (inspected == Some(id) || aggregate) =>
                            {
                                states[id.0 as usize] = State::Defined {
                                    block,
                                    at: def,
                                    last_read: at,
                                };
                            }
                            _ => reject(&mut states, id),
                        }
                    }
                }
                states[local.0 as usize] = match states[local.0 as usize] {
                    State::Unseen => State::Defined {
                        block: block_index,
                        at,
                        last_read: at,
                    },
                    State::Defined { block, .. } if replaces_null && block == block_index => {
                        State::Defined {
                            block: block_index,
                            at,
                            last_read: at,
                        }
                    }
                    _ => State::Rejected,
                };
                null_placeholder[local.0 as usize] =
                    initializes_null && matches!(states[local.0 as usize], State::Defined { .. });
                continue;
            }
            if let LirInst::Let { local, value, .. } | LirInst::Assign { local, value, .. } = inst
                && (is_function(&f.locals[local.0 as usize].ty)
                    || (method_receivers
                        && pointer(&f.locals[local.0 as usize].ty)
                        && value.ty(&f.locals).as_ref() == Some(&f.locals[local.0 as usize].ty)))
                && value.is_plain_value()
            {
                for id in value.locals() {
                    match states.get(id.0 as usize).copied() {
                        Some(State::Defined { block, at: def, .. }) if block == block_index => {
                            states[id.0 as usize] = State::Defined {
                                block,
                                at: def,
                                last_read: at,
                            };
                        }
                        _ => reject(&mut states, id),
                    }
                }
                states[local.0 as usize] = match states[local.0 as usize] {
                    State::Unseen => State::Defined {
                        block: block_index,
                        at,
                        last_read: at,
                    },
                    _ => State::Rejected,
                };
                continue;
            }
            for id in inst_locals(inst) {
                reject(&mut states, id);
            }
        }
        for id in terminator_locals(&block.terminator) {
            reject(&mut states, id);
        }
        gc_points.push(prefix);
    }
    states
        .iter()
        .enumerate()
        .filter_map(|(index, state)| match *state {
            State::Defined {
                block,
                at,
                last_read,
            } if null_placeholder[index]
                || gc_points[block][last_read.max(at + 1)] == gc_points[block][at + 1] =>
            {
                Some(f.locals[index].id)
            }
            _ => None,
        })
        .collect()
}

/// The predecessor a block can inherit a run from: its only incoming edge,
/// when that edge is a plain `Jump`/`Branch` edge. Recovery and resume edges,
/// and the cleanup continuations of a function with defers, enter blocks
/// outside the LIR terminators, so such functions inherit nothing. O(N + E).
pub(super) fn sole_predecessors(f: &LirFunction) -> Vec<Option<usize>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Pred {
        Zero,
        One(usize),
        Many,
    }
    let mut preds = vec![Pred::Zero; f.blocks.len()];
    let defers = f.blocks.iter().any(|block| {
        !block.recovery.is_empty()
            || block.instrs.iter().any(|inst| {
                matches!(
                    inst,
                    LirInst::EnterDeferScope { .. }
                        | LirInst::LeaveDeferScope { .. }
                        | LirInst::Defer { .. }
                        | LirInst::FlushDefers { .. }
                )
            })
    });
    if !defers {
        for (index, block) in f.blocks.iter().enumerate() {
            for target in super::lir_gen::lir_block_successors(block) {
                preds[target] = match preds[target] {
                    Pred::Zero => Pred::One(index),
                    _ => Pred::Many,
                };
            }
        }
    }
    preds
        .into_iter()
        .map(|pred| match pred {
            Pred::One(index) => Some(index),
            Pred::Zero | Pred::Many => None,
        })
        .collect()
}

pub(super) fn is_array(ty: &Type) -> bool {
    matches!(ty, Type::Array(_)) || builtin_types::unary_arg(ty, B::FrozenArray).is_some()
}

pub(super) fn is_function(ty: &Type) -> bool {
    matches!(ty, Type::Fn(..) | Type::Closure(..))
}

/// Preparation only checks nil in the non-tracing mode. The final dispatch
/// roots any receiver required across allocation before invoking its target.
fn called_receiver(value: &LirRvalue) -> Option<LirLocalId> {
    match value {
        LirRvalue::PrepareMethod {
            receiver: LirOperand::Local(id),
            ..
        } => Some(*id),
        LirRvalue::MethodCall {
            receiver: LirOperand::Local(id),
            args,
            ..
        } if !args.iter().any(|arg| arg.locals().contains(id)) => Some(*id),
        _ => None,
    }
}

/// The function value an indirect call reads only as its callee.
fn called_value(value: &LirRvalue) -> Option<LirLocalId> {
    match value {
        LirRvalue::IndirectCall {
            callee: LirOperand::Local(callee),
            args,
            ..
        } if !args.iter().any(|arg| arg.locals().contains(callee)) => Some(*callee),
        ir_variants!(
            LirRvalue;
            BeginReferenceCall, Use, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce, ArrayAlloc,
            CaptureArrayOwner, ArrayStore, Index, ObjectAlloc, FieldLoad, FieldStore, StaticField,
            StaticStore, StaticCall, EnumAlloc, EnumPayloadStore, ConstructorCall, Range,
            EnumMethod, BuiltinCall, FormatScalar, Panic, Recover, ReferenceDebug,
            RebindResultError, IntoError, PrepareMethod, MethodCall, StaticArray, StringLiteral, FunctionRef,
            Closure, Print, IntrinsicCall, DirectCall, IndirectCall, Unary, Binary, StringConcat
        ) => None,
    }
}

fn scalar(ty: &Type) -> bool {
    matches!(
        ty,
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
    )
}

/// The array an rvalue accesses only through the inline, nonallocating
/// access path of `emit_array_access`: a length, a scalar-element read, or a
/// scalar-element store.
fn inspected_array(value: &LirRvalue) -> Option<LirLocalId> {
    match value {
        LirRvalue::IntrinsicCall {
            intrinsic: Intrinsic::ArrayLen | Intrinsic::FrozenArrayLen,
            receiver: LirOperand::Local(array),
            ..
        } => Some(*array),
        LirRvalue::Index {
            array: LirOperand::Local(array),
            element,
            ..
        } if scalar(element) || is_function(element) => Some(*array),
        // A scalar element store writes one buffer word: no barrier, no
        // allocation, and the header (owner, length, buffer) is unchanged.
        LirRvalue::ArrayStore {
            array: LirOperand::Local(array),
            element,
            ..
        } if scalar(element) => Some(*array),
        ir_variants!(
            LirRvalue;
            BeginReferenceCall, Use, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce, ArrayAlloc,
            CaptureArrayOwner, ArrayStore, Index, ObjectAlloc, FieldLoad, FieldStore, StaticField,
            StaticStore, StaticCall, EnumAlloc, EnumPayloadStore, ConstructorCall, Range,
            EnumMethod, BuiltinCall, FormatScalar, Panic, Recover, ReferenceDebug,
            RebindResultError, IntoError, PrepareMethod, MethodCall, StaticArray, StringLiteral, FunctionRef,
            Closure, Print, IntrinsicCall, DirectCall, IndirectCall, Unary, Binary, StringConcat
        ) => None,
    }
}

/// Whether every continuing path of `inst` is free of GC points. A copy
/// into an interface-typed local boxes, so only scalar and array copies count.
pub(super) fn gc_free(f: &LirFunction, inst: &LirInst) -> bool {
    let copyable = |ty: &Type| scalar(ty) || is_array(ty) || is_function(ty);
    match inst {
        LirInst::Compute { value, .. } => match value {
            LirRvalue::Use(operand) => operand.is_plain_value(),
            LirRvalue::Binary { operand_ty, .. } => scalar(operand_ty),
            LirRvalue::FieldLoad { .. }
            | LirRvalue::StaticField { .. }
            | LirRvalue::StaticArray(_) => true,
            LirRvalue::EnumMethod { method, .. } => matches!(
                method,
                AdtMethod::IsSome
                    | AdtMethod::IsNone
                    | AdtMethod::IsOk
                    | AdtMethod::IsErr
                    | AdtMethod::Unwrap
                    | AdtMethod::UnwrapErr
                    | AdtMethod::Expect
                    | AdtMethod::UnwrapOr
            ),
            LirRvalue::FieldStore { .. } | LirRvalue::EnumPayloadStore { .. } => true,
            // All other rvalues delegate to the exhaustive inline array-access classification.
            value => inspected_array(value).is_some(),
        },
        LirInst::Let { ty, value, .. } => {
            value.is_plain_value() && (copyable(ty) || value.ty(&f.locals).as_ref() == Some(ty))
        }
        LirInst::Assign { local, value, .. } => {
            value.is_plain_value()
                && (copyable(&f.locals[local.0 as usize].ty)
                    || value.ty(&f.locals).as_ref() == Some(&f.locals[local.0 as usize].ty))
        }
        LirInst::ClearScopeRoots { .. } => true,
        ir_variants!(
            LirInst;
            EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, SelectInit, SelectProbe,
            SelectPick, SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind,
            Unsupported
        ) => false,
    }
}

/// Every local an instruction other than `Compute` names, except the
/// root clears, which only null a slot.
pub(super) fn inst_locals(inst: &LirInst) -> Vec<LirLocalId> {
    use crate::ir::lowered::LirSelectOp as Op;
    let select = |op: &Op, out: &mut Vec<LirLocalId>| match op {
        Op::Recv {
            channel, binding, ..
        } => out.extend(std::iter::once(*channel).chain(*binding)),
        Op::Send { channel, value, .. } => out.extend([*channel, *value]),
        Op::Join { task, binding, .. } => out.extend(std::iter::once(*task).chain(*binding)),
        Op::Timeout { millis, deadline } => out.extend([*millis, *deadline]),
        Op::Default => {}
    };
    let mut out = Vec::new();
    match inst {
        LirInst::Let { local, value, .. } | LirInst::Assign { local, value, .. } => {
            out.push(*local);
            out.extend(value.locals());
        }
        LirInst::EnterDeferScope { lock, .. } => {
            out.extend(lock.iter().flat_map(|slots| slots.all_locals()));
        }
        LirInst::ReleaseLock(slots) => out.extend(slots.all_locals()),
        LirInst::Defer { body, .. } => out.extend(body.captures.iter().copied()),
        LirInst::SelectInit { operations } | LirInst::SelectProbe { operations, .. } => {
            for op in operations {
                select(op, &mut out);
            }
            if let LirInst::SelectProbe { ready, .. } = inst {
                out.extend(ready.iter().flatten().copied());
            }
        }
        LirInst::SelectPick { ready, chosen } => {
            out.extend(ready.iter().flatten().copied());
            out.push(*chosen);
        }
        LirInst::SelectUnregister { operations, winner } => {
            for op in operations {
                select(op, &mut out);
            }
            out.push(*winner);
        }
        LirInst::SelectCommit { operation, success } => {
            select(operation, &mut out);
            out.push(*success);
        }
        LirInst::MatchTest {
            scrutinee, result, ..
        } => out.extend([*scrutinee, *result]),
        LirInst::MatchBind {
            scrutinee,
            bindings,
            ..
        } => {
            out.push(*scrutinee);
            out.extend(bindings.iter().copied());
        }
        LirInst::Compute { .. }
        | LirInst::ClearScopeRoots { .. }
        | LirInst::LeaveDeferScope { .. }
        | LirInst::RestoreCallPreparation { .. }
        | LirInst::FlushDefers { .. }
        | LirInst::Unsupported { .. } => {}
    }
    out
}

pub(super) fn terminator_locals(terminator: &Terminator) -> Vec<LirLocalId> {
    match terminator {
        Terminator::Branch { cond, .. } | Terminator::Return(Some(cond)) => cond.locals(),
        Terminator::Suspend { operation, .. } => {
            let mut out = HashSet::new();
            operation.for_each_local(|id| {
                out.insert(id);
            });
            out.into_iter().collect()
        }
        Terminator::Jump(_) | Terminator::Return(None) | Terminator::CleanupReturn => Vec::new(),
    }
}
