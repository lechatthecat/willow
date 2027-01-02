//! Backend-independent, stack-bounded constant folding for lowered bodies.
//!
//! Only pure scalar subtrees are replaced. Faulting arithmetic stays in the IR
//! so runtime panic/recovery behavior and source locations remain intact. An
//! overflowing `+ - * **` or negation is such a fault with overflow checks on
//! (the default) and wraps with `--overflow-checks=false`; folding does not
//! depend on that setting, so it leaves both for the backend.
use crate::driver::OverflowChecks;
mod devirtualize;
mod recursive_inline;
mod recursive_reduce;
mod string_concat;
pub(crate) use devirtualize::devirtualize_function_values;
pub(crate) use recursive_inline::inline_scalar_recursion;
pub(crate) use recursive_reduce::reduce_enum_recursion;
pub(crate) use string_concat::fuse_program;

use std::collections::{HashMap, HashSet};

use super::lowered::{LirLocalId, SourceBlock, SourceInst, SourceTerminator};
use super::typed_ast::{HirExpr, HirExprKind};
use crate::parser::ast::{BinOp, UnaryOp};
use crate::semantic::ids::SemanticType as Type;

#[derive(Clone, Copy)]
enum Constant {
    Int(i128),
    Bool(bool),
}

impl Constant {
    fn kind(self) -> HirExprKind {
        match self {
            Self::Int(value) => HirExprKind::Int(value as i64),
            Self::Bool(value) => HirExprKind::Bool(value),
        }
    }
}

fn binary(op: &BinOp, lhs: Constant, rhs: Constant) -> Option<Constant> {
    use BinOp::*;
    use Constant::*;
    Some(match (lhs, rhs) {
        (Int(a), Int(b)) => match op {
            Add => Int(a.checked_add(b)?),
            Sub => Int(a.checked_sub(b)?),
            Mul => Int(a.checked_mul(b)?),
            Div => Int(a.checked_div(b)?),
            Rem => Int(a.checked_rem(b)?),
            BitAnd => Int(a & b),
            BitOr => Int(a | b),
            BitXor => Int(a ^ b),
            // An amount outside `0..64` is a debug fault and a masked shift in
            // release builds, so it stays for the backend.
            Shl if (0..64).contains(&b) => Int(a << b),
            Shr if (0..64).contains(&b) => Int(a >> b),
            Pow if b >= 0 => {
                // Bounded by the exponent's bit width, including i64::MAX. The
                // backend's schedule: square only while bits remain, so an
                // intermediate overflows exactly when the result does.
                let (mut base, mut exponent, mut result) = (a, b as u64, 1i128);
                while exponent != 0 {
                    if exponent & 1 != 0 {
                        result = result.checked_mul(base)?;
                    }
                    exponent >>= 1;
                    if exponent != 0 {
                        base = base.checked_mul(base)?;
                    }
                }
                Int(result)
            }
            Eq => Bool(a == b),
            Ne => Bool(a != b),
            Lt => Bool(a < b),
            Le => Bool(a <= b),
            Gt => Bool(a > b),
            Ge => Bool(a >= b),
            // Integer folding requires a supported operation and valid shift or exponent.
            _ => return None,
        },
        (Bool(a), Bool(b)) => match op {
            And => Bool(a && b),
            Or => Bool(a || b),
            Eq => Bool(a == b),
            Ne => Bool(a != b),
            // Boolean constants fold only logical operations and equality.
            _ => return None,
        },
        // Mixed constant kinds have no folding rule.
        _ => return None,
    })
}

/// Compute facts in postorder, then replace maximal constant subtrees in
/// preorder. Addresses are opaque keys only: no raw pointer is dereferenced,
/// and replacing a parent prunes every child whose address it invalidates.
/// Both traversals use explicit worklists, including match/defer/lambda bodies.
pub(crate) fn fold_expr(expr: &mut HirExpr) {
    let mut constants = HashMap::new();
    for node in expr.walk_postorder(true) {
        let get = |child: &HirExpr| constants.get(&std::ptr::from_ref(child)).copied();
        let value = match &node.kind {
            HirExprKind::Int(n) if node.ty.integer_layout().is_some() => Some(Constant::Int(
                node.ty
                    .integer_layout()
                    .expect("the match guard verified an integer layout")
                    .value(*n),
            )),
            HirExprKind::Bool(b) => Some(Constant::Bool(*b)),
            HirExprKind::Unary { op, operand } => match (op, get(operand)) {
                (UnaryOp::Neg, Some(Constant::Int(n))) => n.checked_neg().map(Constant::Int),
                (UnaryOp::Not, Some(Constant::Bool(b))) => Some(Constant::Bool(!b)),
                (UnaryOp::Not, Some(Constant::Int(n))) => Some(Constant::Int(
                    node.ty
                        .integer_layout()
                        .map_or(!n, |layout| layout.value(layout.wrap(!n))),
                )),
                // Other operand and operator pairs have no unary constant result.
                _ => None,
            },
            HirExprKind::Binary { op, lhs, rhs } => match (get(lhs), get(rhs)) {
                (Some(a), Some(b)) => {
                    let division_fault = matches!(op, BinOp::Div | BinOp::Rem)
                        && matches!((a,b), (Constant::Int(x),Constant::Int(-1)) if lhs.ty.integer_layout().is_some_and(|l| l.signed && x == l.min()));
                    let shift_fault = matches!(op, BinOp::Shl | BinOp::Shr)
                        && matches!(b, Constant::Int(n) if lhs.ty.integer_layout().is_some_and(|l| n < 0 || n >= i128::from(l.bits)));
                    if division_fault || shift_fault {
                        None
                    } else {
                        binary(op, a, b)
                    }
                }
                // Both children must contribute a constant.
                _ => None,
            },
            // Preserve conditional subtrees, calls, allocation, and reads.
            // No algebraic identities such as effectful_call() * 0 => 0.
            ir_variants!(
                HirExprKind;
                Int, Float, StaticArray, Str, Var, Storage, FnRef, Call, Invoke, Print, Array, Index, Ternary, New,
                FieldAccess, MethodCall, ObjectLiteral, StaticField, StaticCall, ReferenceArg,
                Range, Spawn, TryPropagate, Lambda, Match, Select
            ) => None,
        };
        let value = value.filter(|value| match value {
            Constant::Int(n) => node
                .ty
                .integer_layout()
                .is_none_or(|layout| layout.contains(*n)),
            Constant::Bool(_) => true,
        });
        if let Some(value) = value {
            constants.insert(std::ptr::from_ref(node), value);
        }
    }
    expr.visit_mut_preorder(true, |node| {
        if let Some(value) = constants.get(&std::ptr::from_ref(node)) {
            node.kind = value.kind();
            false
        } else {
            true
        }
    });
}

#[cfg(test)]
thread_local! {
    static FACT_RESET_CAPACITY: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn clear_constant_facts(facts: &mut HashMap<LirLocalId, Constant>) {
    #[cfg(test)]
    FACT_RESET_CAPACITY.set(FACT_RESET_CAPACITY.get() + facts.capacity());
    // Keep a dense table for the next group of bindings. Release it once
    // it becomes sparse so narrow invalidations cannot keep scanning it.
    if crate::ir::sparse_scratch_table(facts.capacity(), facts.len()) {
        *facts = HashMap::new();
    } else {
        facts.clear();
    }
}

/// Facts never cross block boundaries or an operation that may mutate locals.
/// Only complete scalar expression trees qualify: reference/address operands,
/// calls, closures, and scoped expressions are deliberately opaque.
fn propagate_scalar(
    expr: &mut HirExpr,
    facts: &mut HashMap<LirLocalId, Constant>,
    names: &crate::ir::typed_ast::LocalMap<LirLocalId>,
) {
    let scalar = expr.walk_postorder(false).all(|node| {
        matches!(
            node.ty,
            Type::I8
                | Type::I16
                | Type::I32
                | Type::U16
                | Type::U32
                | Type::U64
                | Type::Char
                | Type::U8
                | Type::I64
                | Type::Bool
        ) && matches!(
            node.kind,
            HirExprKind::Int(_)
                | HirExprKind::Bool(_)
                | HirExprKind::Var(_)
                | HirExprKind::Storage(_)
                | HirExprKind::Unary { .. }
                | HirExprKind::Binary { .. }
        )
    });
    if scalar {
        expr.visit_mut_preorder(false, |node| {
            if let Some(super::lowered::LirOperand::Local(local)) =
                super::lowered::LirOperand::from_flat_expr(node, |id| names.get(id).copied())
                && let Some(value) = facts.get(&local)
            {
                node.kind = value.kind();
            }
            true
        });
    } else {
        clear_constant_facts(facts);
    }
    fold_expr(expr);
}

pub(crate) fn fold_blocks(blocks: &mut [SourceBlock], locals: &[super::lowered::LirLocal]) {
    let mut regions = vec![(blocks, locals)];
    while let Some((blocks, locals)) = regions.pop() {
        let names = locals
            .iter()
            .filter_map(|local| local.source_binding.map(|binding| (binding, local.id)))
            .collect();
        for block in blocks {
            let mut facts = HashMap::new();
            for inst in &mut block.instrs {
                let assigns = matches!(inst, SourceInst::Assign { .. });
                match inst {
                    SourceInst::Let { local, value, .. }
                    | SourceInst::Assign { local, value, .. } => {
                        propagate_scalar(value, &mut facts, &names);
                        // Reference parameters can alias. An assignment may
                        // change another named local through the same address.
                        if assigns {
                            clear_constant_facts(&mut facts);
                        }
                        facts.remove(local);
                        let constant = match value.kind {
                            HirExprKind::Int(n) if value.ty.integer_layout().is_some() => {
                                Some(Constant::Int(
                                    value
                                        .ty
                                        .integer_layout()
                                        .expect("the match guard verified an integer layout")
                                        .value(n),
                                ))
                            }
                            HirExprKind::Bool(value) => Some(Constant::Bool(value)),
                            ir_variants!(
                                HirExprKind;
                                Int, Float, StaticArray, Str, Var, Storage, FnRef, Binary, Unary, Call, Invoke, Print,
                                Array, Index, Ternary, New, FieldAccess, MethodCall,
                                ObjectLiteral, StaticField, StaticCall, ReferenceArg, Range,
                                Spawn, TryPropagate, Lambda, Match, Select
                            ) => None,
                        };
                        if let Some(constant) = constant {
                            facts.insert(*local, constant);
                        }
                    }
                    SourceInst::Expr(value) => propagate_scalar(value, &mut facts, &names),
                    ir_variants!(
                        SourceInst;
                        Compute, EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, ClearScopeRoots,
                        Defer, FieldAssign, IndexAssign, StaticFieldAssign, SuperInit, SelectInit,
                        SelectProbe, SelectPick, SelectUnregister, SelectCommit, ReleaseLock,
                        MatchTest, MatchBind
                    ) => clear_constant_facts(&mut facts),
                }
                match inst {
                    SourceInst::StaticFieldAssign { value, .. } => fold_expr(value),
                    SourceInst::FieldAssign { object, value, .. } => {
                        fold_expr(object);
                        fold_expr(value);
                    }
                    SourceInst::IndexAssign {
                        array,
                        index,
                        value,
                    } => {
                        fold_expr(array);
                        fold_expr(index);
                        fold_expr(value);
                    }
                    SourceInst::SuperInit { args, .. } => {
                        for arg in args {
                            fold_expr(arg);
                        }
                    }
                    SourceInst::Defer { body, .. } => {
                        regions.push((body.function.blocks.as_mut_slice(), &body.function.locals))
                    }
                    SourceInst::Compute { .. }
                    | SourceInst::Let { .. }
                    | SourceInst::Assign { .. }
                    | SourceInst::Expr(_)
                    | SourceInst::EnterDeferScope { .. }
                    | SourceInst::LeaveDeferScope { .. }
                    | SourceInst::RestoreCallPreparation { .. }
                    | SourceInst::FlushDefers { .. }
                    | SourceInst::ClearScopeRoots { .. }
                    | SourceInst::ReleaseLock(_)
                    | SourceInst::MatchTest { .. }
                    | SourceInst::MatchBind { .. }
                    | SourceInst::SelectInit { .. }
                    | SourceInst::SelectProbe { .. }
                    | SourceInst::SelectPick { .. }
                    | SourceInst::SelectUnregister { .. }
                    | SourceInst::SelectCommit { .. } => {}
                }
            }
            match &mut block.terminator {
                SourceTerminator::Branch { cond, .. } => propagate_scalar(cond, &mut facts, &names),
                SourceTerminator::Return(Some(value)) => {
                    propagate_scalar(value, &mut facts, &names)
                }
                SourceTerminator::Jump(_)
                | SourceTerminator::Suspend { .. }
                | SourceTerminator::Return(None)
                | SourceTerminator::CleanupReturn => {}
            }
        }
    }
}

/// Remove unused, non-faulting flat definitions by tracing dependencies from
/// effectful instructions and terminators. Each candidate must define a fresh
/// compiler temporary exactly once; aliased source assignments are never DCE'd.
pub(crate) fn eliminate_dead_values(
    blocks: &mut [SourceBlock],
    locals: &[super::lowered::LirLocal],
) {
    // Effects live in Compute. Discarding its typed temporary is inert even
    // for Void/Never; keep unknown or retyped reads for validation to reject.
    for block in blocks.iter_mut() {
        block.instrs.retain(|inst| !matches!(inst, SourceInst::Expr(HirExpr { kind: HirExprKind::Storage(id), ty, .. }) if locals.get(id.0 as usize).is_some_and(|local| local.synthetic && local.ty == *ty)));
    }
    scalar_replace_objects(blocks, locals);
    use super::lowered::async_liveness::{
        clear_local_scratch, instruction_use_def, terminator_uses,
    };
    use super::lowered::{LirLocalId, LirOperand, LirRvalue};
    use std::collections::HashSet;
    let names = locals
        .iter()
        .filter_map(|local| local.source_binding.map(|binding| (binding, local.id)))
        .collect();
    // Checked builds test integer `+ - * **` and negation for overflow, so a dead one still
    // reports its fault. An unchecked build keeps a
    // dead wrapping op only until Cranelift's own dead-code elimination.
    let pure = |value: &LirRvalue| {
        !value.has_overflow_check()
            && match value {
                LirRvalue::Use(_) | LirRvalue::Unary { .. } | LirRvalue::FunctionRef { .. } => true,
                // Keep operations that can allocate, mutate state, call user code, or fault.
                LirRvalue::Binary {
                    operand_ty: Type::String,
                    ..
                }
                | ir_variants!(
                    LirRvalue;
                    BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce, ArrayAlloc,
                    CaptureArrayOwner, ArrayStore, Index, ObjectAlloc, FieldLoad, FieldStore, StaticField,
                    StaticStore, StaticCall, EnumAlloc, EnumPayloadStore, ConstructorCall, Range,
                    EnumMethod, BuiltinCall, FormatScalar, Panic, Recover, ReferenceDebug,
                    RebindResultError, IntoError, PrepareMethod, MethodCall, StaticArray, StringLiteral, Closure,
                    Print, IntrinsicCall, DirectCall, IndirectCall, StringConcat
                ) => false,
                LirRvalue::Binary {
                    op,
                    rhs,
                    operand_ty,
                    ..
                } => match op {
                    BinOp::Div | BinOp::Rem => *operand_ty == Type::F64,
                    BinOp::Pow => matches!(rhs, LirOperand::Int(exponent) if *exponent >= 0),
                    // All remaining binary operators passed the overflow and string checks above.
                    _ => true,
                },
            }
    };
    let mut definitions = HashMap::<LirLocalId, usize>::new();
    let mut dependencies = HashMap::new();
    let mut ignored = HashSet::new();
    let mut defs = HashSet::new();
    for block in blocks.iter() {
        for inst in &block.instrs {
            clear_local_scratch(&mut defs);
            clear_local_scratch(&mut ignored);
            instruction_use_def(inst, &names, &mut ignored, &mut defs);
            for &local in &defs {
                *definitions.entry(local).or_default() += 1;
            }
            if let SourceInst::Compute { local, value, .. } = inst
                && locals[local.0 as usize].synthetic
                && pure(value)
            {
                dependencies.insert(
                    *local,
                    value
                        .operands()
                        .into_iter()
                        .filter_map(|operand| match operand {
                            LirOperand::Local(id) => Some(*id),
                            LirOperand::Int(_)
                            | LirOperand::Integer { .. }
                            | LirOperand::Float(_)
                            | LirOperand::Bool(_)
                            | LirOperand::Reference { .. } => None,
                        })
                        .collect::<Vec<_>>(),
                );
            }
        }
    }
    dependencies.retain(|local, _| definitions.get(local) == Some(&1));
    let mut live = HashSet::new();
    for block in blocks.iter_mut() {
        // Reading a scalar value just to discard it has no runtime effect.
        // A faulting producer remains an effectful instruction below.
        block.instrs.retain(|inst| !matches!(inst, SourceInst::Expr(expr)
            if matches!(expr.ty, Type::I8 | Type::I16 | Type::I32 | Type::U16 | Type::U32 | Type::U64 | Type::Char | Type::U8 | Type::I64 | Type::F64 | Type::Bool)
                && matches!(expr.kind, HirExprKind::Int(_) | HirExprKind::Float(_) | HirExprKind::Bool(_) | HirExprKind::Var(_)
                | HirExprKind::Storage(_))));
        for inst in &block.instrs {
            if matches!(inst, SourceInst::Compute { local, .. } if dependencies.contains_key(local))
            {
                continue;
            }
            clear_local_scratch(&mut defs);
            instruction_use_def(inst, &names, &mut live, &mut defs);
        }
        terminator_uses(&block.terminator, &names, &mut live, &HashSet::new());
    }
    let mut pending: Vec<_> = live.iter().copied().collect();
    while let Some(local) = pending.pop() {
        if let Some(inputs) = dependencies.get(&local) {
            for &input in inputs {
                if live.insert(input) {
                    pending.push(input);
                }
            }
        }
    }
    for block in blocks {
        block.instrs.retain(|inst| !matches!(inst,
            SourceInst::Compute { local, .. } if dependencies.contains_key(local) && !live.contains(local)));
    }
}

/// Fold constant branch decisions. Unreachable blocks are pruned by the
/// lowerer's existing renumbering pass, including its panic-recovery edges.
pub(crate) fn simplify_cfg(blocks: &mut [SourceBlock]) {
    for block in blocks {
        if let SourceTerminator::Branch {
            cond,
            then_block,
            else_block,
        } = &block.terminator
            && let HirExprKind::Bool(value) = cond.kind
        {
            block.terminator =
                SourceTerminator::Jump(if value { *then_block } else { *else_block });
        }
    }
}

struct TailCallSite {
    block: super::lowered::BlockId,
    index: usize,
    args: Vec<super::lowered::LirOperand>,
    span: crate::diagnostics::Span,
}

/// Eliminate direct self tail calls in synchronous scalar bodies. Restrict the
/// whole body so reusing a frame cannot retain references, roots or cleanup.
pub(crate) fn eliminate_tail_recursion(function: &mut super::lowered::SourceFunction) {
    use super::lowered::{BlockId, LirLocal, LirLocalId, LirOperand, LirRvalue, LirStorageKind};
    let scalar = |ty: &Type| ty.scalar_layout().is_some() || matches!(ty, Type::F64 | Type::Bool);
    if !function.captures.is_empty()
        || !scalar(&function.return_type)
        || function
            .params
            .iter()
            .any(|p| p.by_reference || !scalar(&p.ty))
        || function
            .locals
            .iter()
            .any(|l| l.is_gc_owner() || !scalar(&l.ty))
        || function.blocks.is_empty()
    {
        return;
    }
    let leaf = scalar_value_expr;
    for block in &function.blocks {
        if !block.recovery.is_empty()
            || !match &block.terminator {
                SourceTerminator::Jump(_) => true,
                SourceTerminator::Branch { cond, .. } => leaf(cond),
                SourceTerminator::Return(Some(e)) => leaf(e),
                SourceTerminator::Suspend { .. }
                | SourceTerminator::Return(_)
                | SourceTerminator::CleanupReturn => false,
            }
        {
            return;
        }
        for inst in &block.instrs {
            let safe = match inst {
                SourceInst::Compute { value, .. } => {
                    matches!(
                        value,
                        LirRvalue::Use(_) | LirRvalue::Unary { .. } | LirRvalue::Binary { .. }
                    ) || matches!(value, LirRvalue::DirectCall { callee, .. } if *callee == function.name)
                }
                SourceInst::Let { value, .. } | SourceInst::Assign { value, .. } => leaf(value),
                SourceInst::ClearScopeRoots { .. } => true,
                ir_variants!(
                    SourceInst;
                    EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, FieldAssign,
                    IndexAssign, StaticFieldAssign, SuperInit, SelectInit, SelectProbe,
                    SelectPick, SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind,
                    Expr
                ) => false,
            };
            if !safe
                || matches!(inst, SourceInst::Compute { value, .. }
                if value.operands().iter().any(|op| !op.is_plain_value()))
            {
                return;
            }
        }
    }
    let names: crate::ir::typed_ast::LocalMap<_> = function
        .locals
        .iter()
        .filter_map(|l| l.source_binding.map(|binding| (binding, l.id)))
        .collect();
    let Some(params) = function
        .params
        .iter()
        .map(|p| names.get(&p.name).copied())
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let mut sites = Vec::new();
    for block in &function.blocks {
        let SourceTerminator::Return(Some(value)) = &block.terminator else {
            continue;
        };
        let Some(mut returned) = expression_local(value, &names) else {
            continue;
        };
        for (index, inst) in block.instrs.iter().enumerate().rev() {
            match inst {
                SourceInst::ClearScopeRoots { .. } => {}
                SourceInst::Compute {
                    local,
                    value: LirRvalue::Use(LirOperand::Local(input)),
                    ..
                } if *local == returned => returned = *input,
                SourceInst::Compute {
                    local,
                    value: LirRvalue::DirectCall { callee, args, .. },
                    span,
                } if *local == returned
                    && *callee == function.name
                    && args.len() == params.len() =>
                {
                    sites.push(TailCallSite {
                        block: block.id,
                        index,
                        args: args.clone(),
                        span: *span,
                    });
                    break;
                }
                ir_variants!(
                    SourceInst;
                    Compute, EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, Let, Assign,
                    FieldAssign, IndexAssign, StaticFieldAssign, SuperInit, SelectInit,
                    SelectProbe, SelectPick, SelectUnregister, SelectCommit, ReleaseLock,
                    MatchTest, MatchBind, Expr
                ) => break,
            }
        }
    }
    if sites.is_empty() {
        return;
    }
    // Keep block zero as a one-time entry. The old body becomes a loop header,
    // after the backend's ABI parameter initialization.
    let header = BlockId(function.blocks.len());
    for site in sites {
        let instrs = &mut function.blocks[site.block.0].instrs;
        instrs.truncate(site.index);
        // Snapshot ALL arguments before rebinding any parameter (parallel copy).
        let mut copies = Vec::new();
        for (arg, param) in site.args.into_iter().zip(&params) {
            let id = LirLocalId(function.locals.len() as u32);
            let name = format!("lir_tail_{}", id.0);
            function.locals.push(LirLocal {
                capture_source: None,
                source_binding: None,
                source_scope: None,
                storage_kind: LirStorageKind::Value,
                id,
                name,
                ty: function.locals[param.0 as usize].ty.clone(),
                source_span: Some(site.span),
                synthetic: true,
                parameter: false,
            });
            instrs.push(SourceInst::Compute {
                local: id,
                value: LirRvalue::Use(arg),
                span: site.span,
            });
            copies.push(id);
        }
        for (param, copy) in params.iter().zip(copies) {
            instrs.push(SourceInst::Compute {
                local: *param,
                value: LirRvalue::Use(LirOperand::Local(copy)),
                span: site.span,
            });
        }
        function.blocks[site.block.0].terminator = SourceTerminator::Jump(header);
    }
    for block in &mut function.blocks {
        let remap = |id: &mut BlockId| {
            if id.0 == 0 {
                *id = header;
            }
        };
        match &mut block.terminator {
            SourceTerminator::Jump(id) => remap(id),
            SourceTerminator::Branch {
                then_block,
                else_block,
                ..
            } => {
                remap(then_block);
                remap(else_block);
            }
            SourceTerminator::Suspend { .. }
            | SourceTerminator::Return(_)
            | SourceTerminator::CleanupReturn => {}
        }
    }
    let mut body = std::mem::replace(
        &mut function.blocks[0],
        SourceBlock {
            id: BlockId(0),
            instrs: vec![],
            terminator: SourceTerminator::Jump(header),
            recovery: vec![],
        },
    );
    body.id = header;
    function.blocks.push(body);
}

/// Unroll small, straight-line scalar loops without changing arithmetic order.
/// Every copy retains its condition, including the final partial group. The
/// resulting cycle spans at most four original iterations between polls.
/// Calls, faults, references and cleanup protocol operations are excluded.
pub(crate) fn unroll_scalar_loops(function: &mut super::lowered::SourceFunction) {
    use super::lowered::{BlockId, LirOperand, LirRvalue};
    const FACTOR: usize = 4;
    const MAX_LOOP_INSTRUCTIONS: usize = 24;
    const MAX_ADDED_INSTRUCTIONS: usize = 192;
    if function.params.iter().any(|param| param.by_reference) {
        return;
    }
    let scalar = |ty: &Type| ty.scalar_layout().is_some() || matches!(ty, Type::F64 | Type::Bool);
    let operand = |value: &LirOperand| match value {
        LirOperand::Local(id) => function
            .locals
            .get(id.0 as usize)
            .is_some_and(|local| !local.is_gc_owner() && scalar(&local.ty)),
        LirOperand::Integer { .. }
        | LirOperand::Int(_)
        | LirOperand::Float(_)
        | LirOperand::Bool(_) => true,
        LirOperand::Reference { .. } => false,
    };
    let leaf = scalar_value_expr;
    let instruction = |instruction: &SourceInst| match instruction {
        SourceInst::Compute { value, .. } => match value {
            LirRvalue::Use(value) => operand(value),
            LirRvalue::Unary {
                operand: value, ty, ..
            } => scalar(ty) && operand(value),
            LirRvalue::Binary {
                op,
                lhs,
                rhs,
                operand_ty,
            } => {
                scalar(operand_ty)
                    && operand(lhs)
                    && operand(rhs)
                    && !matches!(op, BinOp::Pow | BinOp::Rem | BinOp::And | BinOp::Or)
                    && (!matches!(op, BinOp::Div) || *operand_ty == Type::F64)
            }
            ir_variants!(
                LirRvalue;
                BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce, ArrayAlloc,
                CaptureArrayOwner, ArrayStore, Index, ObjectAlloc, FieldLoad, FieldStore,
                StaticField, StaticStore, StaticCall, EnumAlloc, EnumPayloadStore,
                ConstructorCall, Range, EnumMethod, BuiltinCall, FormatScalar, Panic, Recover,
                ReferenceDebug, RebindResultError, IntoError, PrepareMethod, MethodCall,
                StaticArray, StringLiteral, FunctionRef, Closure, Print, IntrinsicCall, DirectCall,
                IndirectCall, StringConcat
            ) => false,
        },
        SourceInst::Let { value, ty, .. } => scalar(ty) && leaf(value),
        SourceInst::Assign { value, .. } => leaf(value),
        ir_variants!(
            SourceInst;
            EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, ClearScopeRoots, Defer, FieldAssign,
            IndexAssign, StaticFieldAssign, SuperInit, SelectInit, SelectProbe, SelectPick,
            SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind, Expr
        ) => false,
    };
    let original_len = function.blocks.len();
    let mut predecessors = vec![0usize; original_len];
    for block in &function.blocks {
        let mut edge = |target: BlockId| {
            if let Some(count) = predecessors.get_mut(target.0) {
                *count += 1;
            }
        };
        match &block.terminator {
            SourceTerminator::Jump(target) => edge(*target),
            SourceTerminator::Branch {
                then_block,
                else_block,
                ..
            } => {
                edge(*then_block);
                edge(*else_block);
            }
            SourceTerminator::Suspend { resume, .. } => edge(*resume),
            SourceTerminator::Return(_) | SourceTerminator::CleanupReturn => {}
        }
        for target in &block.recovery {
            edge(*target);
        }
    }
    let mut candidates = Vec::new();
    let mut added = 0;
    for header in &function.blocks {
        let SourceTerminator::Branch {
            cond,
            then_block: body_id,
            else_block: exit,
        } = &header.terminator
        else {
            continue;
        };
        let Some(body) = function.blocks.get(body_id.0) else {
            continue;
        };
        let count = header.instrs.len() + body.instrs.len();
        if header.id.0 == 0
            || *body_id == header.id
            || *exit == header.id
            || *exit == *body_id
            || predecessors[body_id.0] != 1
            || !matches!(body.terminator, SourceTerminator::Jump(target) if target == header.id)
            || !header.recovery.is_empty()
            || !body.recovery.is_empty()
            || !leaf(cond)
            || cond.ty != Type::Bool
            || count == 0
            || count > MAX_LOOP_INSTRUCTIONS
            || !header.instrs.iter().chain(&body.instrs).all(&instruction)
            || added + (FACTOR - 1) * count > MAX_ADDED_INSTRUCTIONS
        {
            continue;
        }
        added += (FACTOR - 1) * count;
        candidates.push((header.id, *body_id, *exit));
    }
    for (header_id, body_id, exit) in candidates {
        let header = function.blocks[header_id.0].clone();
        let body = function.blocks[body_id.0].clone();
        let first_copy = BlockId(function.blocks.len());
        function.blocks[body_id.0].terminator = SourceTerminator::Jump(first_copy);
        for copy in 0..FACTOR - 1 {
            let mut copied_header = header.clone();
            let mut copied_body = body.clone();
            copied_header.id = BlockId(function.blocks.len());
            copied_body.id = BlockId(function.blocks.len() + 1);
            let SourceTerminator::Branch {
                then_block,
                else_block,
                ..
            } = &mut copied_header.terminator
            else {
                unreachable!()
            };
            *then_block = copied_body.id;
            *else_block = exit;
            copied_body.terminator = SourceTerminator::Jump(if copy == FACTOR - 2 {
                header_id
            } else {
                BlockId(function.blocks.len() + 2)
            });
            // LIR locals are mutable slots, not SSA definitions. Reusing the
            // original temporary IDs preserves intra-iteration dependencies;
            // Cranelift builds SSA for the expanded control-flow graph later.
            function.blocks.push(copied_header);
            function.blocks.push(copied_body);
        }
    }
}

fn scalar_value_expr(expr: &HirExpr) -> bool {
    inline_scalar_type(&expr.ty)
        && matches!(
            expr.kind,
            HirExprKind::Var(_)
                | HirExprKind::Storage(_)
                | HirExprKind::Int(_)
                | HirExprKind::Float(_)
                | HirExprKind::Bool(_)
        )
}

fn inline_scalar_type(ty: &Type) -> bool {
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

#[derive(Clone)]
struct LeafOperation {
    local: LirLocalId,
    value: super::lowered::LirRvalue,
    ty: Type,
    span: crate::diagnostics::Span,
}

/// Inline only bounded, single-block scalar leaves. No allocation, calls,
/// faults, loops, references, or cleanup can cross this transformation.
/// Keeping the expansion budget small also bounds work between safepoints.
/// With arithmetic checks enabled, checked integer arithmetic is such a
/// fault: its call stack must name the callee.
pub(crate) fn inline_scalar_leaves(
    functions: &mut [super::lowered::SourceFunction],
    overflow_checks: OverflowChecks,
) {
    // Whole-program resolution flattened aggregate constructors after the
    // per-function pass. Eliminate those before selecting scalar callees.
    for function in functions.iter_mut() {
        eliminate_dead_values(&mut function.blocks, &function.locals);
    }
    use super::lowered::{LirLocalId, LirOperand, LirRvalue};
    use crate::semantic::ids::FunctionId;
    #[derive(Clone)]
    struct Leaf {
        params: Vec<LirLocalId>,
        operations: Vec<LeafOperation>,
        result: LirOperand,
    }
    fn candidate(
        function: &super::lowered::SourceFunction,
        overflow_checks: OverflowChecks,
    ) -> Option<Leaf> {
        if function.blocks.len() != 1
            || !function.captures.is_empty()
            || function.params.iter().any(|param| param.by_reference)
            || !inline_scalar_type(&function.return_type)
            || function
                .locals
                .iter()
                .any(|local| !inline_scalar_type(&local.ty))
        {
            return None;
        }
        let block = &function.blocks[0];
        if !block.recovery.is_empty() || block.instrs.len() > 8 {
            return None;
        }
        let names = local_binding_index(&function.locals);
        let mut operations = Vec::new();
        for instruction in &block.instrs {
            match instruction {
                SourceInst::Compute { local, value, span } => {
                    if value.has_overflow_check_with(overflow_checks) {
                        return None;
                    }
                    match value {
                        LirRvalue::Use(_) | LirRvalue::Unary { .. } => {}
                        LirRvalue::Binary { op, .. }
                            if !matches!(op, BinOp::Div | BinOp::Rem | BinOp::Pow) => {}
                        ir_variants!(
                            LirRvalue;
                            BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce,
                            ArrayAlloc, CaptureArrayOwner, ArrayStore, Index, ObjectAlloc,
                            FieldLoad, FieldStore, StaticField, StaticStore, StaticCall,
                            EnumAlloc, EnumPayloadStore, ConstructorCall, Range, EnumMethod,
                            BuiltinCall, FormatScalar, Panic, Recover, ReferenceDebug,
                            RebindResultError, IntoError, PrepareMethod, MethodCall,
                            StaticArray, StringLiteral, FunctionRef, Closure, Print, IntrinsicCall, DirectCall,
                            IndirectCall, Binary, StringConcat
                        ) => return None,
                    }
                    operations.push(LeafOperation {
                        local: *local,
                        value: value.clone(),
                        ty: function.locals[local.0 as usize].ty.clone(),
                        span: *span,
                    });
                }
                SourceInst::ClearScopeRoots { .. } => {} // all locals proved scalar
                ir_variants!(
                    SourceInst;
                    EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, Let, Assign,
                    FieldAssign, IndexAssign, StaticFieldAssign, SuperInit, SelectInit,
                    SelectProbe, SelectPick, SelectUnregister, SelectCommit, ReleaseLock,
                    MatchTest, MatchBind, Expr
                ) => return None,
            }
        }
        let SourceTerminator::Return(Some(result)) = &block.terminator else {
            return None;
        };
        Some(Leaf {
            params: function
                .params
                .iter()
                .map(|param| names.get(&param.name).copied())
                .collect::<Option<_>>()?,
            operations,
            result: LirOperand::from_flat_expr(result, |name| names.get(name).copied())?,
        })
    }
    fn remap(operand: &LirOperand, locals: &HashMap<LirLocalId, LirOperand>) -> LirOperand {
        match operand {
            LirOperand::Local(id) => locals[id].clone(),
            LirOperand::Int(_)
            | LirOperand::Integer { .. }
            | LirOperand::Float(_)
            | LirOperand::Bool(_)
            | LirOperand::Reference { .. } => operand.clone(),
        }
    }
    let leaves: HashMap<FunctionId, Leaf> = functions
        .iter()
        .filter_map(|function| {
            candidate(function, overflow_checks).map(|leaf| (function.name, leaf))
        })
        .collect();
    for function in functions {
        let mut names: std::collections::HashSet<_> = function
            .locals
            .iter()
            .map(|local| local.name.clone())
            .collect();
        for block in &mut function.blocks {
            let mut instructions = Vec::new();
            for instruction in std::mem::take(&mut block.instrs) {
                if let SourceInst::Compute {
                    local,
                    value: LirRvalue::DirectCall { callee, args, .. },
                    span,
                } = &instruction
                    && let Some(leaf) = leaves.get(callee)
                    && leaf.params.len() == args.len()
                {
                    let mut mapping: HashMap<_, _> = leaf
                        .params
                        .iter()
                        .copied()
                        .zip(args.iter().cloned())
                        .collect();
                    for LeafOperation {
                        local: source,
                        value,
                        ty,
                        span: source_span,
                    } in &leaf.operations
                    {
                        let value = match value {
                            LirRvalue::Use(input) => LirRvalue::Use(remap(input, &mapping)),
                            LirRvalue::Unary { op, operand, ty } => LirRvalue::Unary {
                                op: op.clone(),
                                operand: remap(operand, &mapping),
                                ty: ty.clone(),
                            },
                            LirRvalue::Binary {
                                op,
                                lhs,
                                rhs,
                                operand_ty,
                            } => LirRvalue::Binary {
                                op: op.clone(),
                                lhs: remap(lhs, &mapping),
                                rhs: remap(rhs, &mapping),
                                operand_ty: operand_ty.clone(),
                            },
                            ir_variants!(
                                LirRvalue;
                                BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait,
                                Coerce, ArrayAlloc, CaptureArrayOwner, ArrayStore, Index,
                                ObjectAlloc, FieldLoad, FieldStore, StaticField, StaticStore,
                                StaticCall, EnumAlloc, EnumPayloadStore, ConstructorCall, Range,
                                EnumMethod, BuiltinCall, FormatScalar, Panic, Recover,
                                ReferenceDebug, RebindResultError, IntoError, PrepareMethod,
                                MethodCall, StaticArray, StringLiteral, FunctionRef, Closure, Print,
                                IntrinsicCall, DirectCall, IndirectCall, StringConcat
                            ) => unreachable!("leaf operations validated"),
                        };
                        let id = LirLocalId(function.locals.len() as u32);
                        let mut name = format!("__lir_inline_{}", id.0);
                        while !names.insert(name.clone()) {
                            name.push('_');
                        }
                        function.locals.push(super::lowered::LirLocal {
                            capture_source: None,
                            source_binding: None,
                            storage_kind: super::lowered::LirStorageKind::Value,
                            id,
                            name,
                            ty: ty.clone(),
                            source_span: None,
                            source_scope: None,
                            synthetic: true,
                            parameter: false,
                        });
                        instructions.push(SourceInst::Compute {
                            local: id,
                            value,
                            span: *source_span,
                        });
                        mapping.insert(*source, LirOperand::Local(id));
                    }
                    instructions.push(SourceInst::Compute {
                        local: *local,
                        value: LirRvalue::Use(remap(&leaf.result, &mapping)),
                        span: *span,
                    });
                } else {
                    instructions.push(instruction);
                }
            }
            block.instrs = instructions;
        }
        eliminate_dead_values(&mut function.blocks, &function.locals);
    }
}

fn local_binding_index(
    locals: &[super::lowered::LirLocal],
) -> crate::ir::typed_ast::LocalMap<LirLocalId> {
    locals
        .iter()
        .filter_map(|local| local.source_binding.map(|binding| (binding, local.id)))
        .collect()
}

fn expression_local(
    expr: &HirExpr,
    bindings: &crate::ir::typed_ast::LocalMap<LirLocalId>,
) -> Option<LirLocalId> {
    match &expr.kind {
        HirExprKind::Var(id) => bindings.get(id).copied(),
        HirExprKind::Storage(id) => Some(*id),
        _ => None,
    }
}

fn object_alias_target(
    inst: &SourceInst,
    aliases: &HashSet<LirLocalId>,
    names: &crate::ir::typed_ast::LocalMap<LirLocalId>,
) -> Option<LirLocalId> {
    use super::lowered::{LirOperand as O, LirRvalue as V};
    match inst {
        SourceInst::Compute {
            local,
            value: V::Use(O::Local(source)),
            ..
        } if aliases.contains(source) => Some(*local),
        SourceInst::Let { local, value, .. } => expression_local(value, names)
            .filter(|source| aliases.contains(source))
            .map(|_| *local),
        ir_variants!(
            SourceInst;
            Compute, EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, ClearScopeRoots, Defer,
            Assign, FieldAssign, IndexAssign, StaticFieldAssign, SuperInit, SelectInit,
            SelectProbe, SelectPick, SelectUnregister, SelectCommit, ReleaseLock, MatchTest,
            MatchBind, Expr
        ) => None,
    }
}

/// Eliminate one nonescaping scalar aggregate in a pure single-block body.
/// No call, allocation, fault, or GC observation may cross the replacement.
/// Stored operands must remain stable: replacing a store with a later read of
/// a mutable variable would otherwise observe the wrong version of its value.
pub(crate) fn scalar_replace_objects(
    blocks: &mut [SourceBlock],
    locals: &[super::lowered::LirLocal],
) {
    use super::lowered::async_liveness::{
        clear_local_scratch, instruction_use_def, terminator_uses,
    };
    use super::lowered::{LirLocalId, LirOperand as O, LirRvalue as V};
    use std::collections::HashSet;
    let [block] = blocks else {
        return;
    };
    if !block.recovery.is_empty() {
        return;
    }
    let scalar = |ty: &Type| ty.scalar_layout().is_some() || matches!(ty, Type::F64 | Type::Bool);
    let atom = |expr: &HirExpr| {
        scalar(&expr.ty)
            && matches!(
                expr.kind,
                HirExprKind::Int(_)
                    | HirExprKind::Float(_)
                    | HirExprKind::Bool(_)
                    | HirExprKind::Var(_)
                    | HirExprKind::Storage(_)
            )
    };
    if !matches!(&block.terminator, SourceTerminator::Return(None))
        && !matches!(&block.terminator, SourceTerminator::Return(Some(value)) if atom(value))
    {
        return;
    }
    let names: crate::ir::typed_ast::LocalMap<_> = locals
        .iter()
        .filter_map(|local| local.source_binding.map(|binding| (binding, local.id)))
        .collect();
    let mut last_def = HashMap::new();
    let mut counts = HashMap::<LirLocalId, usize>::new();
    let mut uses = HashSet::new();
    let mut defs = HashSet::new();
    let mut candidate = None;
    for (index, inst) in block.instrs.iter().enumerate() {
        clear_local_scratch(&mut uses);
        clear_local_scratch(&mut defs);
        instruction_use_def(inst, &names, &mut uses, &mut defs);
        for &id in &defs {
            last_def.insert(id, index);
            *counts.entry(id).or_default() += 1;
        }
        if let SourceInst::Compute {
            local,
            value: V::ObjectAlloc { class },
            ..
        } = inst
            && candidate.replace((*local, *class, index)).is_some()
        {
            return;
        }
    }
    let Some((object, class, allocated_at)) = candidate else {
        return;
    };
    if counts.get(&object) != Some(&1) {
        return;
    }
    let mut aliases = HashSet::from([object]);
    let mut fields = HashMap::<String, O>::new();
    let mut remove = HashSet::from([allocated_at]);
    let mut replacements = HashMap::new();
    let mut discard_defs = HashSet::new();
    for (index, inst) in block.instrs.iter().enumerate() {
        if index == allocated_at {
            continue;
        }
        if let Some(target) = object_alias_target(inst, &aliases, &names) {
            if index < allocated_at {
                return;
            }
            if counts.get(&target) != Some(&1) {
                return;
            }
            aliases.insert(target);
            remove.insert(index);
            continue;
        }
        match inst {
            SourceInst::Compute {
                local,
                value:
                    V::FieldStore {
                        object: O::Local(owner),
                        object_ty,
                        field,
                        value,
                    },
                ..
            } if aliases.contains(owner) => {
                if !matches!(object_ty, Type::Named(name) if *name == class)
                    || !value.ty(locals).is_some_and(|ty| scalar(&ty))
                {
                    return;
                }
                if let O::Local(source) = value
                    && (aliases.contains(source)
                        || last_def.get(source).is_some_and(|defined| *defined > index))
                {
                    return;
                }
                fields.insert(field.clone(), value.clone());
                discard_defs.insert(*local);
                remove.insert(index);
                continue;
            }
            SourceInst::Compute {
                value:
                    V::FieldLoad {
                        object: O::Local(owner),
                        object_ty,
                        field,
                        result,
                    },
                ..
            } if aliases.contains(owner) => {
                let Some(value) = fields.get(field) else {
                    return;
                };
                if !matches!(object_ty, Type::Named(name) if *name == class)
                    || !scalar(result)
                    || value.ty(locals).as_ref() != Some(result)
                {
                    return;
                }
                replacements.insert(index, value.clone());
                continue;
            }
            SourceInst::Compute { value, .. } => match value {
                V::Use(operand) if operand.ty(locals).is_some_and(|ty| scalar(&ty)) => {}
                V::Unary { ty, .. } if scalar(ty) => {}
                V::Binary { op, operand_ty, .. }
                    if scalar(operand_ty)
                        && !matches!(op, BinOp::Div | BinOp::Rem | BinOp::Pow) => {}
                ir_variants!(
                    V;
                    BeginReferenceCall, Use, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce,
                    ArrayAlloc, CaptureArrayOwner, ArrayStore, Index, ObjectAlloc, FieldLoad,
                    FieldStore, StaticField, StaticStore, StaticCall, EnumAlloc, EnumPayloadStore,
                    ConstructorCall, Range, EnumMethod, BuiltinCall, FormatScalar, Panic, Recover,
                    ReferenceDebug, RebindResultError, IntoError, PrepareMethod, MethodCall,
                    StaticArray, StringLiteral, FunctionRef, Closure, Print, IntrinsicCall, DirectCall,
                    IndirectCall, Unary, Binary, StringConcat
                ) => return,
            },
            SourceInst::Let { value, .. }
            | SourceInst::Assign { value, .. }
            | SourceInst::Expr(value)
                if atom(value) => {}
            SourceInst::ClearScopeRoots { .. } => continue,
            ir_variants!(
                SourceInst;
                EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, Let, Assign, FieldAssign,
                IndexAssign, StaticFieldAssign, SuperInit, SelectInit, SelectProbe, SelectPick,
                SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind, Expr
            ) => return,
        }
        clear_local_scratch(&mut uses);
        clear_local_scratch(&mut defs);
        instruction_use_def(inst, &names, &mut uses, &mut defs);
        if !uses.is_disjoint(&aliases) || !defs.is_disjoint(&aliases) {
            return;
        }
    }
    // Removed store instructions produce only unused void temporaries. Any
    // unusual consumer of that result makes this candidate ineligible.
    for (index, inst) in block.instrs.iter().enumerate() {
        if remove.contains(&index) || matches!(inst, SourceInst::ClearScopeRoots { .. }) {
            continue;
        }
        clear_local_scratch(&mut uses);
        clear_local_scratch(&mut defs);
        instruction_use_def(inst, &names, &mut uses, &mut defs);
        if !uses.is_disjoint(&discard_defs) {
            return;
        }
    }
    clear_local_scratch(&mut uses);
    terminator_uses(&block.terminator, &names, &mut uses, &HashSet::new());
    if !uses.is_disjoint(&aliases) || !uses.is_disjoint(&discard_defs) {
        return;
    }
    let mut index = 0;
    block.instrs.retain_mut(|inst| {
        let at = index;
        index += 1;
        if remove.contains(&at) {
            return false;
        }
        if let Some(operand) = replacements.remove(&at)
            && let SourceInst::Compute { value, .. } = inst
        {
            *value = V::Use(operand);
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Span;
    use crate::ir::typed_ast::HirCallBinding;

    fn lowered(source: &str) -> super::super::lowered::SourceProgram {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (ast, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let (hir, errors) = crate::ir::lower::lower_program(&ast);
        assert!(errors.is_empty(), "{errors:?}");
        super::super::lowered::lower_source_program(&hir)
    }

    fn lowered_with(source: &str, overflow_checks: bool) -> super::super::lowered::SourceProgram {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (ast, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let (hir, errors) = crate::ir::lower::lower_program(&ast);
        assert!(errors.is_empty(), "{errors:?}");
        super::super::lowered::lower_source_program_with(&hir, overflow_checks.into())
    }

    fn count_computes(
        program: &super::super::lowered::SourceProgram,
        name: &str,
        matches: impl Fn(&super::super::lowered::LirRvalue) -> bool,
    ) -> usize {
        let f = program
            .functions
            .iter()
            .find(|f| f.name.is_free_named(name))
            .unwrap();
        f.blocks
            .iter()
            .flat_map(|b| &b.instrs)
            .filter(|i| matches!(i, SourceInst::Compute { value, .. } if matches(value)))
            .count()
    }

    #[test]
    fn folding_leaves_overflowing_integer_arithmetic_to_the_backend() {
        use super::super::lowered::LirRvalue;
        let program = lowered(
            r#"
fn add() -> i64 { return 9223372036854775807 + 1; }
fn sub() -> i64 { return 0 - 9223372036854775807 - 2; }
fn mul() -> i64 { return 4294967296 * 4294967296; }
fn neg() -> i64 { return -(0 - 9223372036854775807 - 1); }
fn pow() -> i64 { return 2 ** 63; }
fn fits() -> i64 { return (9223372036854775806 + 1) * 1 - 0 + (0 - 2) ** 63 - (0 - 9223372036854775807 - 1); }
"#,
        );
        let arithmetic =
            |value: &LirRvalue| matches!(value, LirRvalue::Binary { .. } | LirRvalue::Unary { .. });
        for name in ["add", "sub", "mul", "neg", "pow"] {
            assert_eq!(count_computes(&program, name, arithmetic), 1, "{name}");
        }
        assert_eq!(count_computes(&program, "fits", arithmetic), 0);
    }

    #[test]
    fn overflow_override_inlining_keeps_only_enabled_faults() {
        use super::super::lowered::LirRvalue;
        let source = "fn add(a: i64) -> i64 { return a + 1; } fn shift(a: i64) -> i64 { return a << a; } fn main() { println(add(1)); println(shift(2)); }";
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (ast, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let (hir, errors) = crate::ir::lower::lower_program(&ast);
        assert!(errors.is_empty(), "{errors:?}");
        for i64_arithmetic in [false, true] {
            for other in [false, true] {
                let policy = crate::driver::OverflowChecks {
                    i64_arithmetic,
                    other,
                };
                let program = super::super::lowered::lower_source_program_with(&hir, policy);
                for (callee, enabled) in [("add", i64_arithmetic), ("shift", other)] {
                    assert_eq!(
                        count_computes(
                            &program,
                            "main",
                            |value| matches!(value, LirRvalue::DirectCall { callee: c, .. } if c.is_free_named(callee))
                        ),
                        usize::from(enabled)
                    );
                }
            }
        }
    }

    #[test]
    fn debug_overflow_checks_keep_faulting_leaves_out_of_line() {
        use super::super::lowered::LirRvalue;
        let source = r#"
fn d(a: i64, b: i64) -> i64 { return a * b; }
fn f(a: f64, b: f64) -> f64 { return a * b; }
fn mid(a: i64, x: f64) -> f64 { println(d(a, a)); return f(x, x); }
"#;
        let call = |callee: &'static str| move |value: &LirRvalue| matches!(value, LirRvalue::DirectCall { callee: c, .. } if c.is_free_named(callee));
        let debug = lowered_with(source, true);
        assert_eq!(count_computes(&debug, "mid", call("d")), 1);
        assert_eq!(count_computes(&debug, "mid", call("f")), 0);
        let release = lowered_with(source, false);
        assert_eq!(count_computes(&release, "mid", call("d")), 0);
        assert_eq!(count_computes(&release, "mid", call("f")), 0);
    }

    #[test]
    fn checked_recursion_expansion_preserves_guards_spans_and_budgets() {
        use super::super::lowered::LirRvalue;
        for functions in [1, 8, 32] {
            let source: String = (0..functions)
                .map(|i| format!("fn tree{i}(n: i64) -> i64 {{ if n < 2 {{ return n; }} return tree{i}(n-1) + tree{i}(n-2); }}\n"))
                .collect();
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (ast, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (hir, errors) = crate::ir::lower::lower_program(&ast);
            assert!(errors.is_empty(), "{errors:?}");
            for trace in [true, false] {
                let program = super::super::lowered::lower_source_program_with_diagnostics(
                    &hir,
                    true.into(),
                    trace,
                    false,
                );
                let mut total_calls = 0;
                let mut total_checks = 0;
                for (index, f) in program.functions.iter().enumerate() {
                    assert!(f.blocks.len() <= 64);
                    let mut instructions = 0;
                    for inst in f.blocks.iter().flat_map(|b| &b.instrs) {
                        if let SourceInst::Compute { value, span, .. } = inst {
                            instructions += 1;
                            if matches!(value, LirRvalue::DirectCall { callee, .. } if *callee == f.name)
                            {
                                total_calls += 1;
                            }
                            if value.has_overflow_check_with(true.into()) {
                                total_checks += 1;
                                assert_eq!(span.line, index + 1, "copied guard location");
                            }
                        }
                    }
                    assert!(instructions <= 256);
                }
                assert_eq!(total_calls, functions * if trace { 2 } else { 8 });
                assert_eq!(total_checks, functions * if trace { 3 } else { 21 });
            }
        }
    }

    #[test]
    fn checked_recursion_expansion_keeps_effects_and_unbounded_shapes_out() {
        use super::super::lowered::LirRvalue;
        let source = r#"
fn fault(n: i64) -> i64 { if n < 2 { return n; } return fault(n-1) / n; }
fn effect(n: i64) -> i64 { println(n); if n < 2 { return n; } return effect(n-1) + 1; }
fn wide(n: i64) -> i64 { if n < 3 { return n; } return wide(n-1) + wide(n-2) + wide(n-3); }
fn cycle(n: i64) -> i64 { let mut x = n; while x > 2 { x = x-1; } if n < 2 { return n; } return cycle(n-1) + x; }
fn cleanup(n: i64) -> i64 { defer println(n); if n < 2 { return n; } return cleanup(n-1) + 1; }
fn reference(n: i64, x: & i64) -> i64 { if n < 2 { return x; } return reference(n-1, &x) + 1; }
fn managed(n: i64, s: String) -> i64 { if n < 2 { return 1; } return managed(n-1, s) + 1; }
"#;
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (ast, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let (hir, errors) = crate::ir::lower::lower_program(&ast);
        assert!(errors.is_empty(), "{errors:?}");
        let program = super::super::lowered::lower_source_program_with_diagnostics(
            &hir,
            true.into(),
            false,
            false,
        );
        for f in &program.functions {
            let calls = f
                .blocks
                .iter()
                .flat_map(|b| &b.instrs)
                .filter(|inst| {
                    matches!(inst, SourceInst::Compute {
                    value: LirRvalue::DirectCall { callee, .. }, ..
                } if *callee == f.name)
                })
                .count();
            assert_eq!(
                calls,
                if f.name.is_free_named("wide") { 3 } else { 1 },
                "{:?}",
                f.name
            );
        }
    }

    #[test]
    fn tail_recursion_removes_only_safe_tail_calls() {
        use super::super::lowered::LirRvalue;
        // Overflow checks off: checked arithmetic would keep `fib` out of line.
        let program = lowered_with(
            r#"
fn sum(n: i64, acc: i64) -> i64 { if n == 0 { return acc; } return sum(n - 1, acc + n); }
fn fib(n: i64) -> i64 { if n < 2 { return n; } return fib(n - 1) + fib(n - 2); }
fn cleanup(n: i64) -> i64 { defer { println(n); } if n == 0 { return n; } return cleanup(n - 1); }
fn reference(n: i64, acc: & i64) -> i64 { if n == 0 { return acc; } return reference(n - 1, &acc); }
fn managed(n: i64, s: String) -> String { if n == 0 { return s; } return managed(n - 1, s); }
"#,
            false,
        );
        for (name, expected) in [
            ("sum", 0),
            ("fib", 16),
            ("cleanup", 1),
            ("reference", 1),
            ("managed", 1),
        ] {
            let f = program
                .functions
                .iter()
                .find(|f| f.name.is_free_named(name))
                .unwrap();
            let calls = f.blocks.iter().flat_map(|b| &b.instrs).filter(|i| matches!(i,
                SourceInst::Compute { value: LirRvalue::DirectCall { callee, .. }, .. } if *callee == f.name)).count();
            assert_eq!(calls, expected, "{name}: {:#?}", f.blocks);
        }
    }

    #[test]
    fn recursive_inlining_is_bounded_and_excludes_effects_faults_and_large_bodies() {
        use super::super::lowered::LirRvalue;
        // Overflow checks off: checked arithmetic makes `small` a faulting body, covered by
        // `debug_overflow_checks_keep_faulting_leaves_out_of_line`.
        let program = lowered_with(
            r#"
fn small(n: i64) -> i64 { if n < 2 { return n; } return small(n-1) + small(n-2); }
fn fault(n: i64) -> i64 { if n < 2 { return n; } return fault(n-1) / n; }
fn effect(n: i64) -> i64 { println(n); if n < 2 { return n; } return effect(n-1) + 1; }
fn wide(n: i64) -> i64 { if n < 2 { return n; } return wide(n-1) + wide(n-2) + wide(n-3); }
fn cycle(n: i64) -> i64 { let mut x = n; while x > 2 { x = x-1; } if n < 2 { return n; } return cycle(n-1) + x; }
"#,
            false,
        );
        for (name, expected) in [
            ("small", 16),
            ("fault", 1),
            ("effect", 1),
            ("wide", 3),
            ("cycle", 1),
        ] {
            let f = program
                .functions
                .iter()
                .find(|f| f.name.is_free_named(name))
                .unwrap();
            let calls = f.blocks.iter().flat_map(|b| &b.instrs).filter(|inst| matches!(inst,
                SourceInst::Compute { value: LirRvalue::DirectCall { callee, .. }, .. } if *callee == f.name)).count();
            assert_eq!(calls, expected, "{name}");
            assert!(f.blocks.len() <= 64);
            assert!(f.blocks.iter().map(|b| b.instrs.len()).sum::<usize>() <= 256);
        }
    }

    #[test]
    fn scalar_unrolling_excludes_calls_and_faulting_arithmetic() {
        use super::super::lowered::LirRvalue;
        let program = lowered(
            r#"
fn effect(n: i64) -> i64 { print(n); return n + 1; }
fn pure(n: i64) -> i64 { let mut i = 0; while i < n { i = i + 1; } return i; }
fn faulting(n: i64) -> i64 { let mut i = 0; while i < n { i = i + 100 / n; } return i; }
fn calling(n: i64) -> i64 { let mut i = 0; while i < n { i = effect(i); } return i; }
"#,
        );
        let comparisons = |name: &str| {
            program
                .functions
                .iter()
                .find(|function| function.name.is_free_named(name))
                .unwrap()
                .blocks
                .iter()
                .flat_map(|block| &block.instrs)
                .filter(|instruction| {
                    matches!(
                        instruction,
                        SourceInst::Compute {
                            value: LirRvalue::Binary { op: BinOp::Lt, .. },
                            ..
                        }
                    )
                })
                .count()
        };
        assert_eq!(comparisons("pure"), 4, "pure scalar loop is expanded");
        assert_eq!(
            comparisons("faulting"),
            1,
            "integer division remains behind every poll"
        );
        assert_eq!(
            comparisons("calling"),
            1,
            "observable calls remain behind every poll"
        );
    }

    fn scalar_object_fixture() -> (Vec<SourceBlock>, Vec<super::super::lowered::LirLocal>) {
        use super::super::lowered::{
            BlockId, LirLocal, LirLocalId as Id, LirOperand as O, LirRvalue as V,
        };
        let class = crate::semantic::ids::TypeId::local("ScalarPair");
        let object_ty = Type::Named(class);
        let locals = [
            object_ty.clone(),
            object_ty.clone(),
            Type::Void,
            Type::I64,
            Type::I64,
        ]
        .into_iter()
        .enumerate()
        .map(|(id, ty)| LirLocal {
            capture_source: None,
            source_binding: None,
            storage_kind: super::super::lowered::LirStorageKind::Value,
            id: Id(id as u32),
            name: format!("v{id}"),
            ty,
            source_span: None,
            source_scope: None,
            synthetic: true,
            parameter: false,
        })
        .collect();
        let compute = |id, value| SourceInst::Compute {
            local: Id(id),
            value,
            span: Span::dummy(),
        };
        let mut program = lowered("fn f() -> i64 { return 0; }");
        let mut block = program.functions.remove(0).blocks.remove(0);
        block.id = BlockId(0);
        block.instrs = vec![
            compute(0, V::ObjectAlloc { class }),
            compute(1, V::Use(O::Local(Id(0)))),
            compute(
                2,
                V::FieldStore {
                    object: O::Local(Id(1)),
                    object_ty: object_ty.clone(),
                    field: "x".into(),
                    value: O::Int(17),
                },
            ),
            compute(
                3,
                V::FieldLoad {
                    object: O::Local(Id(1)),
                    object_ty,
                    field: "x".into(),
                    result: Type::I64,
                },
            ),
            compute(
                4,
                V::Binary {
                    op: BinOp::Add,
                    lhs: O::Local(Id(3)),
                    rhs: O::Int(25),
                    operand_ty: Type::I64,
                },
            ),
        ];
        block.terminator = SourceTerminator::Return(Some(var(4)));
        (vec![block], locals)
    }

    #[test]
    fn scalar_replacement_eliminates_aliases_and_preserves_computed_value() {
        use super::super::lowered::LirRvalue as V;
        let (mut blocks, locals) = scalar_object_fixture();
        scalar_replace_objects(&mut blocks, &locals);
        assert_eq!(blocks[0].instrs.len(), 2);
        assert!(matches!(
            &blocks[0].instrs[0],
            SourceInst::Compute {
                value: V::Use(super::super::lowered::LirOperand::Int(17)),
                ..
            }
        ));
        // Execute the surviving scalar dataflow, independently of the field
        // replacement algorithm: the observable returned value remains 42.
        let mut values = HashMap::new();
        for inst in &blocks[0].instrs {
            let SourceInst::Compute { local, value, .. } = inst else {
                panic!("expected scalar computation")
            };
            let read = |operand: &super::super::lowered::LirOperand| match operand {
                super::super::lowered::LirOperand::Int(value) => *value,
                super::super::lowered::LirOperand::Local(local) => values[local],
                _ => panic!("expected integer"),
            };
            let result = match value {
                V::Use(value) => read(value),
                V::Binary {
                    op: BinOp::Add,
                    lhs,
                    rhs,
                    ..
                } => read(lhs) + read(rhs),
                _ => panic!("unexpected operation"),
            };
            values.insert(*local, result);
        }
        assert_eq!(values[&super::super::lowered::LirLocalId(4)], 42);
    }

    #[test]
    fn scalar_replacement_runs_after_resolved_constructor_lowering() {
        use super::super::lowered::LirRvalue as V;
        let program = lowered(
            "class Pair { pub x: i64; pub y: i64; } fn sum(x: i64) -> i64 { let p = new Pair(x, 25); return p.x + p.y; }",
        );
        let function = program
            .functions
            .iter()
            .find(|function| function.name == "sum".into())
            .unwrap();
        assert!(
            !function
                .blocks
                .iter()
                .flat_map(|block| &block.instrs)
                .any(|inst| matches!(
                    inst,
                    SourceInst::Compute {
                        value: V::ObjectAlloc { .. } | V::FieldStore { .. } | V::FieldLoad { .. },
                        ..
                    }
                ))
        );
    }

    #[test]
    fn scalar_replacement_tracks_named_aliases() {
        let (mut blocks, locals) = scalar_object_fixture();
        blocks[0].instrs[1] = SourceInst::Let {
            local: locals[1].id,
            name: "v1".into(),
            mutable: false,
            span: Span::dummy(),
            ty: locals[1].ty.clone(),
            value: HirExpr {
                kind: HirExprKind::Storage(LirLocalId(0)),
                ty: locals[0].ty.clone(),
                span: Span::dummy(),
            },
        };
        scalar_replace_objects(&mut blocks, &locals);
        assert_eq!(blocks[0].instrs.len(), 2);
    }

    #[test]
    fn scalar_replacement_keeps_escaping_uninitialized_and_observed_objects() {
        use super::super::lowered::{LirLocalId as Id, LirRvalue as V};
        for scenario in 0..3 {
            let (mut blocks, locals) = scalar_object_fixture();
            match scenario {
                0 => {
                    blocks[0].terminator = SourceTerminator::Return(Some(HirExpr {
                        kind: HirExprKind::Storage(LirLocalId(1)),
                        ty: locals[1].ty.clone(),
                        span: Span::dummy(),
                    }))
                }
                1 => {
                    blocks[0].instrs.remove(2);
                }
                _ => blocks[0].instrs.insert(
                    3,
                    SourceInst::Compute {
                        local: Id(2),
                        value: V::BuiltinCall {
                            callee: crate::semantic::ids::FunctionId::free("gc_allocated_bytes"),
                            args: vec![],
                            params: vec![],
                            result: Type::I64,
                        },
                        span: Span::dummy(),
                    },
                ),
            }
            let before = blocks.clone();
            scalar_replace_objects(&mut blocks, &locals);
            assert_eq!(blocks, before, "scenario {scenario}");
        }
    }

    #[test]
    fn scalar_replacement_does_not_re_read_a_mutated_stored_operand() {
        use super::super::lowered::{LirLocalId as Id, LirOperand as O, LirRvalue as V};
        let (mut blocks, locals) = scalar_object_fixture();
        if let SourceInst::Compute {
            value: V::FieldStore { value, .. },
            ..
        } = &mut blocks[0].instrs[2]
        {
            *value = O::Local(Id(4));
        }
        blocks[0].instrs.insert(
            2,
            SourceInst::Compute {
                local: Id(4),
                value: V::Use(O::Int(17)),
                span: Span::dummy(),
            },
        );
        let before = blocks.clone();
        scalar_replace_objects(&mut blocks, &locals);
        assert_eq!(blocks, before);
    }

    #[test]
    fn inlines_small_scalar_leaves_but_preserves_faulting_calls() {
        use super::super::lowered::LirRvalue;
        let source = "fn twice(x: i64) -> i64 { return x * 2; } fn divide(x: i64, y: i64) -> i64 { return x / y; } fn f(x: i64, y: i64) -> i64 { return twice(x) + divide(x, y); }";
        // Overflow checks make `twice` faulting too.
        for (overflow_checks, expected) in [(false, &["divide"][..]), (true, &["twice", "divide"])]
        {
            let program = lowered_with(source, overflow_checks);
            let function = program
                .functions
                .iter()
                .find(|f| f.name == "f".into())
                .unwrap();
            let callees: Vec<_> = function
                .blocks
                .iter()
                .flat_map(|block| &block.instrs)
                .filter_map(|inst| {
                    if let SourceInst::Compute {
                        value: LirRvalue::DirectCall { callee, .. },
                        ..
                    } = inst
                    {
                        Some(callee.to_string())
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(callees, expected, "overflow_checks={overflow_checks}");
        }
    }

    #[test]
    fn dce_removes_dead_scalar_dependency_chains() {
        // DCE runs per function before the overflow policy is known, so a
        // checked `i64` chain stays either way: checked builds must still
        // report its overflow and unchecked builds leave the dead wrapping op to
        // Cranelift's own dead-code elimination.
        for (source, kept) in [
            (
                "fn f(x: f64, y: i64) { (x * 2.0) + 1.0; (y < 2) == true; }",
                false,
            ),
            ("fn f(x: i64) { (x * 2) + 1; }", true),
        ] {
            for overflow_checks in [false, true] {
                let program = lowered_with(source, overflow_checks);
                assert_eq!(
                    program.functions[0]
                        .blocks
                        .iter()
                        .flat_map(|block| &block.instrs)
                        .any(|inst| matches!(inst, SourceInst::Compute { .. })),
                    kept,
                    "{source} overflow_checks={overflow_checks}"
                );
            }
        }
    }

    #[test]
    fn dce_preserves_faults_and_their_live_inputs() {
        let program = lowered("fn f(x: i64, y: i64) { (x + 1) / y; }");
        let operations: Vec<_> = program.functions[0]
            .blocks
            .iter()
            .flat_map(|block| &block.instrs)
            .filter_map(|inst| {
                if let SourceInst::Compute { value, .. } = inst {
                    Some(value)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(operations.len(), 2, "{operations:?}");
    }

    #[test]
    fn cfg_removes_only_the_unchosen_constant_arm() {
        let program = lowered(
            "fn effect() {} fn f() { if 1 + 2 == 3 { effect(); } else { effect(); effect(); } }",
        );
        let function = program
            .functions
            .iter()
            .find(|f| f.name == "f".into())
            .unwrap();
        let calls = function
            .blocks
            .iter()
            .flat_map(|block| &block.instrs)
            .filter(|inst| {
                matches!(
                    inst,
                    SourceInst::Expr(HirExpr {
                        kind: HirExprKind::Call { .. },
                        ..
                    }) | SourceInst::Compute {
                        value: super::super::lowered::LirRvalue::DirectCall { .. },
                        ..
                    }
                )
            })
            .count();
        assert_eq!(calls, 1);
    }

    fn int(n: i64) -> HirExpr {
        HirExpr {
            kind: HirExprKind::Int(n),
            ty: Type::I64,
            span: Span::dummy(),
        }
    }
    fn bin(op: BinOp, lhs: HirExpr, rhs: HirExpr) -> HirExpr {
        HirExpr {
            kind: HirExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            ty: Type::I64,
            span: Span::dummy(),
        }
    }

    #[test]
    fn folds_integer_bitwise_not() {
        let mut expr = HirExpr {
            kind: HirExprKind::Unary {
                op: UnaryOp::Not,
                operand: Box::new(bin(BinOp::BitOr, int(4), int(1))),
            },
            ty: Type::I64,
            span: Span::dummy(),
        };
        fold_expr(&mut expr);
        assert_eq!(expr, int(-6));
    }

    #[test]
    fn folds_constant_exponent_but_preserves_dynamic_base() {
        let base = HirExpr {
            kind: HirExprKind::Call {
                binding: HirCallBinding::Function,
                callee: "effect".into(),
                args: vec![],
            },
            ty: Type::I64,
            span: Span::dummy(),
        };
        let mut expr = bin(BinOp::Pow, base.clone(), bin(BinOp::Add, int(1), int(2)));
        fold_expr(&mut expr);
        let HirExprKind::Binary { lhs, rhs, .. } = &expr.kind else {
            panic!("lost call")
        };
        assert_eq!(**lhs, base);
        assert_eq!(**rhs, int(3));
        let mut zero = bin(BinOp::Mul, base.clone(), int(0));
        fold_expr(&mut zero);
        assert!(matches!(zero.kind, HirExprKind::Binary { .. }));
        let mut pow_zero = bin(BinOp::Pow, base, int(0));
        fold_expr(&mut pow_zero);
        assert!(matches!(pow_zero.kind, HirExprKind::Binary { .. }));
    }

    #[test]
    fn preserves_arithmetic_faults_and_overflow_and_folds_successful_operations() {
        use crate::ir::lowered::{LirOperand, LirRvalue};

        // Overflow is left to the backend, which checks or wraps per build
        // mode.
        for (op, a, b) in [
            (BinOp::Add, i64::MAX, 1),
            (BinOp::Sub, i64::MIN, 1),
            (BinOp::Mul, i64::MAX, 2),
            (BinOp::Pow, 2, 63),
            (BinOp::Div, 1, 0),
            (BinOp::Rem, 1, 0),
            (BinOp::Div, i64::MIN, -1),
            (BinOp::Rem, i64::MIN, -1),
            (BinOp::Pow, 2, -1),
            // Out-of-range shift amounts fault or mask per build mode.
            (BinOp::Shl, 1, 64),
            (BinOp::Shl, 1, -1),
            (BinOp::Shr, -1, 64),
            (BinOp::Shr, 1, i64::MIN),
            // The exact intermediate 2^63 is outside i64. The emitted shift sets the sign bit.
            (BinOp::Shl, 1, 63),
        ] {
            let mut expr = bin(op, int(a), int(b));
            let original = expr.clone();
            fold_expr(&mut expr);
            assert_eq!(expr, original);
        }
        for (op, a, b, expected) in [
            (BinOp::Add, i64::MAX - 1, 1, i64::MAX),
            (BinOp::Sub, i64::MIN + 1, 1, i64::MIN),
            (BinOp::Mul, i64::MIN / 2, 2, i64::MIN),
            (BinOp::Pow, -2, 63, i64::MIN),
            (BinOp::Pow, -1, i64::MAX, -1),
            (BinOp::Div, -7, 3, -2),
            (BinOp::Rem, -7, 3, -1),
            (BinOp::BitAnd, -6, 255, 250),
            (BinOp::BitOr, 12, 10, 14),
            (BinOp::BitXor, 12, 10, 6),
            (BinOp::Shl, 3, 0, 3),
            (BinOp::Shr, -16, 2, -4),
            (BinOp::Shr, i64::MIN, 63, -1),
        ] {
            let mut expr = bin(op, int(a), int(b));
            fold_expr(&mut expr);
            assert_eq!(expr, int(expected));
        }

        let program = lowered("fn sign_bit() -> i64 { return 1 << 63; }");
        assert_eq!(
            count_computes(&program, "sign_bit", |value| matches!(
                value,
                LirRvalue::Binary {
                    op: BinOp::Shl,
                    lhs: LirOperand::Int(1),
                    rhs: LirOperand::Int(63),
                    operand_ty: Type::I64,
                }
            )),
            1
        );
    }

    #[test]
    fn lowered_program_exposes_folded_exponent() {
        let tokens = crate::lexer::Lexer::new(
            "fn f(x: i64) -> i64 { let exponent = 1 + 2; return x ** exponent; }",
        )
        .tokenize()
        .unwrap();
        let (ast, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let (hir, errors) = crate::ir::lower::lower_program(&ast);
        assert!(errors.is_empty(), "{errors:?}");
        let lir = crate::ir::lowered::lower_source_program(&hir);
        assert!(
            lir.functions[0]
                .blocks
                .iter()
                .flat_map(|block| &block.instrs)
                .any(|inst| matches!(
                    inst,
                    SourceInst::Compute {
                        value: super::super::lowered::LirRvalue::Binary {
                            op: BinOp::Pow,
                            rhs: super::super::lowered::LirOperand::Int(3),
                            ..
                        },
                        ..
                    }
                ))
        );
    }

    fn var(id: u32) -> HirExpr {
        HirExpr {
            kind: HirExprKind::Storage(LirLocalId(id)),
            ty: Type::I64,
            span: Span::dummy(),
        }
    }

    fn assign(id: u32, value: HirExpr) -> SourceInst {
        SourceInst::Assign {
            local: LirLocalId(id),
            name: format!("v{id}"),
            value,
        }
    }

    fn optimize_return(instrs: Vec<SourceInst>, value: HirExpr) -> HirExpr {
        let mut blocks = vec![SourceBlock {
            id: super::super::lowered::BlockId(0),
            instrs,
            terminator: SourceTerminator::Return(Some(value)),
            recovery: vec![],
        }];
        fold_blocks(&mut blocks, &[]);
        let SourceTerminator::Return(Some(value)) = &blocks[0].terminator else {
            panic!()
        };
        value.clone()
    }

    #[test]
    fn wide_constant_facts_have_linear_invalidation_cost() {
        let binding = |id: u32, value| SourceInst::Let {
            local: LirLocalId(id),
            name: format!("v{id}"),
            mutable: true,
            ty: Type::I64,
            value: int(value),
            span: Span::dummy(),
        };
        let call = HirExpr {
            kind: HirExprKind::Call {
                binding: HirCallBinding::Function,
                callee: "effect".into(),
                args: vec![],
            },
            ty: Type::I64,
            span: Span::dummy(),
        };
        for (width, narrow) in [(32, 128), (256, 128), (256, 1024), (1024, 2048)] {
            for barrier in [
                None,
                Some(SourceInst::Expr(call.clone())),
                Some(SourceInst::ClearScopeRoots { locals: vec![] }),
            ] {
                let mut instrs: Vec<_> = (0..width).map(|id| binding(id, 42)).collect();
                let mut last = 0;
                for i in 0..narrow {
                    if let Some(inst) = &barrier {
                        instrs.push(inst.clone());
                        instrs.push(binding(width + i, i64::from(i)));
                        last = width + i;
                    } else {
                        instrs.push(assign(0, int(i64::from(i))));
                    }
                }
                FACT_RESET_CAPACITY.set(0);
                let result = optimize_return(instrs, bin(BinOp::Add, var(1), var(last)));
                assert_eq!(result, bin(BinOp::Add, var(1), int(i64::from(narrow - 1))));
                let capacity = FACT_RESET_CAPACITY.get();
                assert!(capacity >= width as usize);
                assert!(
                    capacity <= 8 * (width + narrow) as usize,
                    "capacity={capacity}"
                );
                println!("fact resets width={width} narrow={narrow} capacity={capacity}");
            }
        }
    }

    #[test]
    fn shuffled_callable_bindings_are_marked_and_removed_in_linear_work() {
        use super::super::lowered::{BlockId, LirLocal, LirOperand, LirRvalue, LirStorageKind};
        use crate::semantic::ids::FunctionId;
        let target = FunctionId::free("identity");
        let callable = Type::Fn(vec![Type::I64], Box::new(Type::I64), None);
        let mut function = lowered("fn main() {}").functions.remove(0);
        for width in [8u32, 64, 512, 2048] {
            for spawn in [false, true] {
                let result = LirLocalId(width + 1);
                function.locals = (0..=result.0)
                    .map(|i| LirLocal {
                        capture_source: None,
                        source_binding: None,
                        source_scope: None,
                        id: LirLocalId(i),
                        name: format!("f{i}"),
                        ty: if i == result.0 {
                            if spawn {
                                crate::semantic::builtin_types::BuiltinTypeId::Task
                                    .apply(vec![Type::I64])
                            } else {
                                Type::I64
                            }
                        } else {
                            callable.clone()
                        },
                        storage_kind: LirStorageKind::Value,
                        synthetic: i == 0 || i == result.0,
                        parameter: false,
                        source_span: None,
                    })
                    .collect();
                let mut definitions = vec![SourceInst::Compute {
                    local: LirLocalId(0),
                    value: LirRvalue::FunctionRef {
                        function: target,
                        ty: callable.clone(),
                    },
                    span: Span::dummy(),
                }];
                for i in 1..=width {
                    definitions.push(SourceInst::Let {
                        local: LirLocalId(i),
                        name: format!("f{i}"),
                        mutable: false,
                        ty: callable.clone(),
                        span: Span::dummy(),
                        value: HirExpr {
                            kind: if i % 2 == 0 {
                                HirExprKind::Storage(LirLocalId(0))
                            } else {
                                HirExprKind::FnRef(target)
                            },
                            ty: callable.clone(),
                            span: Span::dummy(),
                        },
                    });
                }
                let mut order: Vec<_> = (1..=width).collect();
                let mut seed = 37u32;
                for i in (1..order.len()).rev() {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    order.swap(i, seed as usize % (i + 1));
                }
                let calls = order
                    .iter()
                    .map(|&i| SourceInst::Compute {
                        local: result,
                        span: Span::dummy(),
                        value: LirRvalue::IndirectCall {
                            callee: LirOperand::Local(LirLocalId(i)),
                            name: FunctionId::free(format!("f{i}")),
                            spawn,
                            args: vec![LirOperand::Int(i64::from(i))],
                            params: vec![Type::I64],
                            result: Type::I64,
                        },
                    })
                    .collect();
                function.return_type = callable.clone();
                function.blocks = vec![
                    SourceBlock {
                        id: BlockId(0),
                        instrs: definitions,
                        terminator: SourceTerminator::Jump(BlockId(1)),
                        recovery: vec![],
                    },
                    SourceBlock {
                        id: BlockId(1),
                        instrs: calls,
                        terminator: SourceTerminator::Return(Some(HirExpr {
                            kind: HirExprKind::Storage(LirLocalId(1)),
                            ty: callable.clone(),
                            span: Span::dummy(),
                        })),
                        recovery: vec![],
                    },
                ];
                devirtualize::REMOVAL_VISITS.set((0, 0));
                devirtualize_function_values(&mut function, &HashMap::from([(target, 0)]));
                // f1 is returned. Every other binding, including the shared f0,
                // dies. The block of calls never enters the removal pass.
                assert_eq!(
                    devirtualize::REMOVAL_VISITS.get(),
                    (width as usize, width as usize + 1)
                );
                assert!(matches!(
                    &function.blocks[0].instrs[..],
                    [SourceInst::Let {
                        local: LirLocalId(1),
                        ..
                    }]
                ));
                assert_eq!(function.blocks[1].instrs.len(), order.len());
                for (inst, i) in function.blocks[1].instrs.iter().zip(order) {
                    let SourceInst::Compute { local, value, .. } = inst else {
                        panic!("call must remain a compute")
                    };
                    assert_eq!(*local, result);
                    match value {
                        LirRvalue::DirectCall {
                            callee,
                            args,
                            params,
                            result,
                        } if !spawn => {
                            assert_eq!(*callee, target);
                            assert_eq!(args, &[LirOperand::Int(i64::from(i))]);
                            assert_eq!(params, &[Type::I64]);
                            assert_eq!(*result, Type::I64);
                        }
                        LirRvalue::StartTask {
                            callee,
                            args,
                            params,
                            output,
                        } if spawn => {
                            assert_eq!(*callee, target);
                            assert_eq!(args, &[LirOperand::Int(i64::from(i))]);
                            assert_eq!(params, &[Type::I64]);
                            assert_eq!(*output, Type::I64);
                        }
                        other => panic!(
                            "devirtualization changed task-creation semantics: spawn={spawn}, {other:?}"
                        ),
                    }
                    assert!(value.is_well_typed(&function.locals, *local));
                }
            }
        }
    }

    #[test]
    fn propagates_local_exponents_and_reassignments() {
        let value = optimize_return(
            vec![assign(0, int(2))],
            bin(BinOp::Pow, var(1), bin(BinOp::Add, var(0), int(1))),
        );
        let HirExprKind::Binary { lhs, rhs, .. } = &value.kind else {
            panic!()
        };
        assert_eq!(**lhs, var(1));
        assert_eq!(**rhs, int(3));
        assert_eq!(
            optimize_return(
                vec![
                    assign(0, int(2)),
                    assign(0, bin(BinOp::Add, var(0), int(4)))
                ],
                var(0)
            ),
            int(6)
        );
        assert_eq!(
            optimize_return(vec![assign(0, int(2)), assign(0, var(1))], var(0)),
            var(0)
        );
    }

    #[test]
    fn calls_and_reference_arguments_invalidate_facts() {
        for args in [
            vec![],
            vec![HirExpr {
                kind: HirExprKind::ReferenceArg {
                    place: Box::new(var(0)),
                },
                ty: Type::I64,
                span: Span::dummy(),
            }],
        ] {
            let call = HirExpr {
                kind: HirExprKind::Call {
                    binding: HirCallBinding::Function,
                    callee: "mutate".into(),
                    args,
                },
                ty: Type::I64,
                span: Span::dummy(),
            };
            let mut blocks = vec![SourceBlock {
                id: super::super::lowered::BlockId(0),
                instrs: vec![assign(0, int(2)), SourceInst::Expr(call.clone())],
                terminator: SourceTerminator::Return(Some(var(0))),
                recovery: vec![],
            }];
            fold_blocks(&mut blocks, &[]);
            assert_eq!(blocks[0].instrs[1], SourceInst::Expr(call));
            assert_eq!(blocks[0].terminator, SourceTerminator::Return(Some(var(0))));
        }
    }

    #[test]
    fn assignment_invalidates_potentially_aliased_local() {
        assert_eq!(
            optimize_return(vec![assign(0, int(2)), assign(1, int(9))], var(0)),
            var(0)
        );
    }

    #[test]
    fn propagation_preserves_faulting_arithmetic() {
        let result = optimize_return(vec![assign(0, int(0))], bin(BinOp::Div, int(1), var(0)));
        assert_eq!(result, bin(BinOp::Div, int(1), int(0)));
    }

    #[test]
    fn fifty_thousand_levels_fold_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut expr = int(0);
                for _ in 0..50_000 {
                    expr = bin(BinOp::Add, expr, int(1));
                }
                fold_expr(&mut expr);
                assert_eq!(expr, int(50_000));
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
