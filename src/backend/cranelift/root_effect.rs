//! Conservative, intraprocedural proof for synchronous root-free bodies.
//!
//! The live emission-path root count is not a function maximum. Inspect the
//! complete LIR before binding parameters or emitting the entry snapshot instead.
use crate::driver::OverflowChecks;
use crate::ir::ir_variants;
use crate::ir::lowered::{LirFunction, LirInst, LirOperand, LirRvalue, Terminator};
use crate::parser::ast::BinOp;
use crate::semantic::ids::SemanticType as Type;

fn immediate(ty: &Type) -> bool {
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
            | Type::Void
            | Type::Never
    )
}

/// Whether a body can only call runtime helpers that preserve the helper marker.
/// Keep this proof deliberately narrow: generated calls (including implicit
/// conversions), callbacks and cleanup regions retain per-call publication.
/// One scan per function, O(instructions + blocks), with no transitive analysis.
pub(super) fn preserves_stack_helper(function: &LirFunction) -> bool {
    use crate::semantic::intrinsics::Intrinsic;
    if function.has_suspension() || function.params.iter().any(|p| p.by_reference) {
        return false;
    }
    function.blocks.iter().all(|block| {
        block.recovery.is_empty()
            && matches!(
                block.terminator,
                Terminator::Jump(_) | Terminator::Branch { .. } | Terminator::Return(_)
            )
            && block.instrs.iter().all(|instruction| match instruction {
                LirInst::Let { .. } | LirInst::Assign { .. } | LirInst::ClearScopeRoots { .. } => {
                    true
                }
                LirInst::Compute { value, .. } => match value {
                    LirRvalue::Use(_) | LirRvalue::StaticArray(_) | LirRvalue::StringLiteral(_) => true,
                    LirRvalue::Unary { ty, .. } => immediate(ty),
                    LirRvalue::Binary { operand_ty, .. } => immediate(operand_ty),
                    LirRvalue::Print { types, .. } => types.iter().all(|ty| immediate(ty) || *ty == Type::String),
                    LirRvalue::ArrayAlloc { element, .. }
                    | LirRvalue::ArrayStore { element, .. }
                    | LirRvalue::Index { element, .. } => immediate(element),
                    LirRvalue::IntrinsicCall {
                        intrinsic,
                        receiver_ty,
                        ..
                    } => {
                        // Source Array.push expands to scalar storage resize
                        // and a store. Its inline path and runtime growth/fault
                        // fallback cannot invoke Willow code or replace the
                        // enclosing helper marker, just like ArrayAlloc.
                        matches!(intrinsic, Intrinsic::ArrayLen | Intrinsic::ArrayResize)
                            && matches!(receiver_ty, Type::Array(element) if immediate(element))
                    }
                    ir_variants!(
                        LirRvalue;
                        BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce,
                        CaptureArrayOwner, ObjectAlloc, FieldLoad, FieldStore, StaticField,
                        StaticStore, StaticCall, EnumAlloc, EnumPayloadStore, ConstructorCall,
                        Range, EnumMethod, BuiltinCall, FormatScalar, Panic, Recover,
                        ReferenceDebug, RebindResultError, IntoError, PrepareMethod, MethodCall,
                        FunctionRef, Closure, DirectCall, IndirectCall, StringConcat
                    ) => false,
                },
                ir_variants!(
                    LirInst;
                    EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, SelectInit, SelectProbe,
                    SelectPick, SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind,
                    Unsupported
                ) => false,
            })
    })
}

/// Unknown operations/types fail closed. This deliberately excludes even
/// immediate-looking reference parameters, indirect calls and cleanup regions.
/// Callees own their roots and restore them before returning, including on
/// panic/cancellation; their effects need not flow into a scalar caller.
pub(super) fn may_push_gc_roots(function: &LirFunction) -> bool {
    if function.has_suspension()
        || !function.captures.is_empty()
        || !immediate(&function.return_type)
        || function
            .params
            .iter()
            .any(|p| p.by_reference || !immediate(&p.ty))
        || function
            .locals
            .iter()
            .any(|l| l.is_gc_owner() || !immediate(&l.ty))
    {
        return true;
    }
    let operand_is_immediate = |operand: &LirOperand| {
        operand.is_plain_value()
            && operand
                .ty(&function.locals)
                .is_some_and(|ty| immediate(&ty))
    };
    for block in &function.blocks {
        for instruction in &block.instrs {
            let safe = match instruction {
                LirInst::Compute { value, .. } => {
                    let operation_is_safe = match value {
                        LirRvalue::Use(_) => true,
                        LirRvalue::Unary { ty, .. } => immediate(ty),
                        LirRvalue::Print { types, .. } => types.iter().all(immediate),
                        LirRvalue::Binary { operand_ty, .. } => immediate(operand_ty),
                        LirRvalue::DirectCall { params, result, .. } => {
                            params.iter().all(immediate) && immediate(result)
                        }
                        // Spawning retains a task frame in the caller.
                        LirRvalue::StaticCall {
                            arg_types,
                            result,
                            spawn,
                            ..
                        } => !spawn && arg_types.iter().all(immediate) && immediate(result),
                        ir_variants!(
                            LirRvalue;
                            BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce,
                            ArrayAlloc, CaptureArrayOwner, ArrayStore, Index, ObjectAlloc,
                            FieldLoad, FieldStore, StaticField, StaticStore, EnumAlloc,
                            EnumPayloadStore, ConstructorCall, Range, EnumMethod, BuiltinCall,
                            FormatScalar, Panic, Recover, ReferenceDebug, RebindResultError,
                            IntoError, PrepareMethod, MethodCall, StaticArray, StringLiteral, FunctionRef,
                            Closure, IntrinsicCall, IndirectCall, StringConcat
                        ) => false,
                    };
                    operation_is_safe && value.operands().into_iter().all(&operand_is_immediate)
                }
                LirInst::Let { value, .. } | LirInst::Assign { value, .. } => {
                    operand_is_immediate(value)
                }
                LirInst::ClearScopeRoots { .. } => true,
                ir_variants!(
                    LirInst;
                    EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, SelectInit, SelectProbe,
                    SelectPick, SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind,
                    Unsupported
                ) => false,
            };
            if !safe {
                return true;
            }
        }
        let safe = match &block.terminator {
            Terminator::Jump(_) | Terminator::Return(None) => true,
            Terminator::Branch { cond, .. } => operand_is_immediate(cond),
            Terminator::Return(Some(value)) => operand_is_immediate(value),
            Terminator::Suspend { .. } | Terminator::CleanupReturn => false,
        };
        if !safe {
            return true;
        }
    }
    false
}

/// Whether a synchronous body can never reach a GC safepoint: every path is
/// bounded (acyclic, no calls) and every operation is an inline immediate
/// computation or a plain heap load. Such a body needs no entry poll — the
/// caller's own polls bound the work around it — and no GC value it reads can
/// move or die before it returns, so an instance method need not root its
/// receiver, nor a lambda its closure environment and the
/// captures read from it. The same instruction set also has
/// no panic path, so nothing jumps to the panic-return block either.
///
/// The resolved `overflow_checks` policy determines which integer arithmetic has
/// a panic path.
///
/// Unknown operations, terminators and parameter modes fail closed.
pub(super) fn is_safepoint_free_leaf(
    function: &LirFunction,
    overflow_checks: OverflowChecks,
) -> bool {
    if function.has_suspension() || function.params.iter().any(|p| p.by_reference) {
        return false;
    }
    // Stores and returns may implicitly allocate an interface box. Without
    // class metadata, accept only identity conversions.
    let identity = |value: &LirOperand, target: &Type| {
        value.is_plain_value() && value.ty(&function.locals).as_ref() == Some(target)
    };
    for block in &function.blocks {
        if !block.recovery.is_empty() {
            return false;
        }
        for instruction in &block.instrs {
            let safe = match instruction {
                LirInst::Compute { value, .. } => {
                    let operation_is_safe = match value {
                        LirRvalue::Use(_) | LirRvalue::FieldLoad { .. } => true,
                        LirRvalue::Unary { ty, .. } => immediate(ty),
                        // Exponentiation and integer division keep their
                        // runtime helpers and guards; a literal divisor other
                        // than 0 and -1 can trip neither guard.
                        LirRvalue::Binary {
                            op,
                            rhs,
                            operand_ty,
                            ..
                        } => {
                            immediate(operand_ty)
                                && match op {
                                    BinOp::Pow => false,
                                    BinOp::Div | BinOp::Rem => {
                                        *operand_ty == Type::F64
                                            || matches!(rhs, LirOperand::Int(divisor) if *divisor != 0 && *divisor != -1)
                                    }
                                    // Other immediate operators have no division or exponentiation guard here.
                                    _ => true,
                                }
                        }
                        ir_variants!(
                            LirRvalue;
                            BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce,
                            ArrayAlloc, CaptureArrayOwner, ArrayStore, Index, ObjectAlloc,
                            FieldStore, StaticField, StaticStore, StaticCall, EnumAlloc,
                            EnumPayloadStore, ConstructorCall, Range, EnumMethod, BuiltinCall,
                            FormatScalar, Panic, Recover, ReferenceDebug, RebindResultError,
                            IntoError, PrepareMethod, MethodCall, StaticArray, StringLiteral, FunctionRef,
                            Closure, Print, IntrinsicCall, DirectCall, IndirectCall, StringConcat
                        ) => false,
                    };
                    operation_is_safe
                        && !value.has_overflow_check_with(overflow_checks)
                        && value.operands().into_iter().all(LirOperand::is_plain_value)
                }
                LirInst::Let { value, ty, .. } => identity(value, ty),
                LirInst::Assign { local, value, .. } => {
                    identity(value, &function.locals[local.0 as usize].ty)
                }
                LirInst::ClearScopeRoots { .. } => true,
                ir_variants!(
                    LirInst;
                    EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, SelectInit, SelectProbe,
                    SelectPick, SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind,
                    Unsupported
                ) => false,
            };
            if !safe {
                return false;
            }
        }
        let safe = match &block.terminator {
            Terminator::Jump(_) | Terminator::Return(None) => true,
            Terminator::Branch { cond, .. } => cond.is_plain_value(),
            Terminator::Return(Some(value)) => identity(value, &function.return_type),
            Terminator::Suspend { .. } | Terminator::CleanupReturn => false,
        };
        if !safe {
            return false;
        }
    }
    is_acyclic(function)
}

/// Iterative three-color DFS over the block graph: O(blocks + edges). Only
/// called after every terminator is known to be `Jump`, `Branch` or `Return`.
fn is_acyclic(function: &LirFunction) -> bool {
    let successors = |block: usize| match &function.blocks[block].terminator {
        Terminator::Jump(target) => [Some(target.0), None],
        Terminator::Branch {
            then_block,
            else_block,
            ..
        } => [Some(then_block.0), Some(else_block.0)],
        Terminator::Suspend { .. } | Terminator::Return(_) | Terminator::CleanupReturn => {
            [None, None]
        }
    };
    // 0 = unvisited, 1 = on the DFS stack, 2 = finished.
    let mut color = vec![0u8; function.blocks.len()];
    if color.is_empty() {
        return true;
    }
    color[0] = 1;
    let mut pending = vec![(0usize, 0usize)];
    while let Some((block, next)) = pending.last_mut() {
        let Some(target) = successors(*block).get(*next).copied() else {
            color[*block] = 2;
            pending.pop();
            continue;
        };
        *next += 1;
        let Some(target) = target else {
            continue;
        };
        match color.get(target) {
            Some(0) => {
                color[target] = 1;
                pending.push((target, 0));
            }
            Some(1) | None => return false,
            // Finished successors already have a validated subtree.
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::lowered::{BlockId, LirBlock};

    #[test]
    fn stack_helper_proof_accepts_only_scalar_array_resize() {
        use crate::diagnostics::Span;
        use crate::ir::lowered::LirLocalId;
        use crate::semantic::intrinsics::Intrinsic;

        for (element, expected) in [
            (Type::I8, true),
            (Type::I16, true),
            (Type::I32, true),
            (Type::I64, true),
            (Type::U8, true),
            (Type::U16, true),
            (Type::U32, true),
            (Type::U64, true),
            (Type::Char, true),
            (Type::F64, true),
            (Type::Bool, true),
            (Type::String, false),
            (Type::Array(Box::new(Type::I64)), false),
        ] {
            let mut function = LirFunction::empty_artifact_region();
            function.blocks = vec![LirBlock {
                terminator_span: None,
                id: BlockId(0),
                instrs: vec![LirInst::Compute {
                    local: LirLocalId(1),
                    value: LirRvalue::IntrinsicCall {
                        intrinsic: Intrinsic::ArrayResize,
                        method: "__abi_resize".into(),
                        receiver: LirOperand::Local(LirLocalId(0)),
                        receiver_ty: Type::Array(Box::new(element.clone())),
                        args: vec![LirOperand::Int(32)],
                        arg_types: vec![Type::I64],
                        result: Type::Void,
                    },
                    span: Span::dummy(),
                }],
                recovery: Vec::new(),
                terminator: Terminator::Return(None),
            }];
            assert_eq!(preserves_stack_helper(&function), expected, "{element:?}");
            function.blocks[0].terminator = Terminator::Suspend {
                operation: crate::ir::lowered::SuspendOp::Yield,
                resume: BlockId(0),
            };
            assert!(!preserves_stack_helper(&function));
        }
    }

    #[test]
    fn stack_helper_proof_rejects_generated_calls_and_unknown_effects() {
        use crate::diagnostics::Span;
        use crate::semantic::ids::{FunctionId, TypeId};
        let mut function = LirFunction::empty_artifact_region();
        function.blocks = vec![LirBlock {
            terminator_span: None,
            id: BlockId(0),
            instrs: Vec::new(),
            recovery: Vec::new(),
            terminator: Terminator::Jump(BlockId(0)),
        }];
        assert!(preserves_stack_helper(&function));
        function.blocks[0].terminator = Terminator::Suspend {
            operation: crate::ir::lowered::SuspendOp::Yield,
            resume: BlockId(0),
        };
        assert!(!preserves_stack_helper(&function));
        function.blocks[0].terminator = Terminator::Jump(BlockId(0));
        for value in [
            LirRvalue::DirectCall {
                callee: FunctionId::free("callee"),
                args: Vec::new(),
                params: Vec::new(),
                result: Type::Void,
            },
            LirRvalue::BuiltinCall {
                callee: FunctionId::free("callback"),
                args: Vec::new(),
                params: Vec::new(),
                result: Type::Void,
            },
            LirRvalue::Recover,
            LirRvalue::Print {
                values: vec![LirOperand::Int(0)],
                types: vec![Type::Named(TypeId::local("Custom"))],
                newline: true,
                stderr: false,
            },
            LirRvalue::ArrayAlloc {
                length: 0,
                element: Type::String,
            },
        ] {
            function.blocks[0].instrs = vec![LirInst::Compute {
                local: crate::ir::lowered::LirLocalId(0),
                value,
                span: Span::dummy(),
            }];
            assert!(!preserves_stack_helper(&function));
        }
    }

    #[test]
    fn leaf_cfg_proof_handles_deep_chains_and_rejects_cycles() {
        for n in [1, 128, 8192] {
            let mut function = LirFunction::empty_artifact_region();
            function.blocks = (0..n)
                .map(|i| LirBlock {
                    terminator_span: None,
                    id: BlockId(i),
                    instrs: Vec::new(),
                    recovery: Vec::new(),
                    terminator: if i + 1 == n {
                        Terminator::Return(None)
                    } else {
                        Terminator::Jump(BlockId(i + 1))
                    },
                })
                .collect();
            assert!(is_safepoint_free_leaf(&function, true.into()), "blocks={n}");
            function.blocks[n - 1].terminator = Terminator::Jump(BlockId(0));
            assert!(
                !is_safepoint_free_leaf(&function, true.into()),
                "cycle blocks={n}"
            );
            function.blocks[n - 1].terminator = Terminator::Jump(BlockId(n));
            assert!(
                !is_safepoint_free_leaf(&function, true.into()),
                "invalid target blocks={n}"
            );
        }
    }

    #[test]
    fn leaf_proof_rejects_overflow_checked_arithmetic_in_debug_only() {
        use crate::diagnostics::Span;
        use crate::parser::ast::UnaryOp;
        let leaf = |value: LirRvalue| {
            let mut function = LirFunction::empty_artifact_region();
            function.blocks = vec![LirBlock {
                terminator_span: None,
                id: BlockId(0),
                instrs: vec![LirInst::Compute {
                    local: crate::ir::lowered::LirLocalId(0),
                    value,
                    span: Span::dummy(),
                }],
                recovery: Vec::new(),
                terminator: Terminator::Return(None),
            }];
            function
        };
        let binary = |op: BinOp, ty: Type| LirRvalue::Binary {
            op,
            lhs: LirOperand::Int(1),
            rhs: LirOperand::Int(2),
            operand_ty: ty,
        };
        let negate = |operand: LirOperand| LirRvalue::Unary {
            op: UnaryOp::Neg,
            operand,
            ty: Type::I64,
        };
        for op in [BinOp::Add, BinOp::Sub, BinOp::Mul] {
            let function = leaf(binary(op.clone(), Type::I64));
            assert!(!is_safepoint_free_leaf(&function, true.into()), "{op:?}");
            assert!(is_safepoint_free_leaf(&function, false.into()), "{op:?}");
        }
        let float = leaf(binary(BinOp::Add, Type::F64));
        assert!(is_safepoint_free_leaf(&float, true.into()));
        let compare = leaf(binary(BinOp::Lt, Type::I64));
        assert!(is_safepoint_free_leaf(&compare, true.into()));
        // Negating a constant other than i64::MIN cannot overflow.
        assert!(is_safepoint_free_leaf(
            &leaf(negate(LirOperand::Int(5))),
            true.into()
        ));
        assert!(!is_safepoint_free_leaf(
            &leaf(negate(LirOperand::Int(i64::MIN))),
            true.into()
        ));
    }

    #[test]
    fn leaf_proof_accepts_captures_and_rejects_suspension() {
        // Captures are read from the environment like any parameter; the
        // environment is the lambda's first parameter.
        let mut function = LirFunction::empty_artifact_region();
        function.blocks = vec![LirBlock {
            terminator_span: None,
            id: BlockId(0),
            instrs: Vec::new(),
            recovery: Vec::new(),
            terminator: Terminator::Return(None),
        }];
        function.captures = vec![crate::ir::lowered::LirCapture {
            name: "p".to_string(),
            ty: Type::String,
            local: crate::ir::lowered::LirLocalId(0),
        }];
        assert!(is_safepoint_free_leaf(&function, true.into()));
        function.blocks[0].terminator = Terminator::Suspend {
            operation: crate::ir::lowered::SuspendOp::Yield,
            resume: BlockId(0),
        };
        assert!(!is_safepoint_free_leaf(&function, true.into()));
    }

    #[test]
    fn leaf_cfg_proof_handles_shared_successors_and_many_exits() {
        for n in [2, 128, 8192] {
            let mut function = LirFunction::empty_artifact_region();
            function.blocks = (0..n)
                .map(|i| LirBlock {
                    terminator_span: None,
                    id: BlockId(i),
                    instrs: Vec::new(),
                    recovery: Vec::new(),
                    terminator: if i + 1 == n {
                        Terminator::Return(None)
                    } else {
                        Terminator::Branch {
                            cond: LirOperand::Bool(true),
                            then_block: BlockId(i + 1),
                            else_block: BlockId(n - 1),
                        }
                    },
                })
                .collect();
            assert!(
                is_safepoint_free_leaf(&function, true.into()),
                "shared exit blocks={n}"
            );
            for i in (1..n).step_by(2) {
                function.blocks[i].terminator = Terminator::Return(None);
            }
            assert!(
                is_safepoint_free_leaf(&function, true.into()),
                "many exits blocks={n}"
            );
        }
    }
}
