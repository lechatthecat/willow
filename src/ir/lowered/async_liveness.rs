//! Local use/def visitors over the final LIR control-flow graph, shared by
//! liveness and lifetime analysis.
//!
//! This deliberately knows nothing about parser AST nodes or source spans.
//! Bindings are identified by [`LirLocalId`], including locals synthesized by
//! LIR lowering, and spans remain optional diagnostic metadata on `LirLocal`.

use crate::ir::typed_ast::{LocalId, LocalMap};
use std::collections::HashSet;

use crate::ir::typed_ast::{HirExpr, HirExprKind};

use super::{LirLocalId, LirSelectOp, SourceInst, SourceTerminator};

#[cfg(test)]
thread_local! {
    pub(crate) static SCRATCH_CAPACITY: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Reuse a scratch table while its capacity tracks the last populated set.
/// Iteration and clearing can both scan buckets. After a wide-to-narrow
/// transition, charge one sparse scan to the wide set and release the table.
pub(crate) fn clear_local_scratch(set: &mut HashSet<LirLocalId>) {
    #[cfg(test)]
    SCRATCH_CAPACITY.with(|total| total.set(total.get() + set.capacity()));
    if crate::ir::sparse_scratch_table(set.capacity(), set.len()) {
        *set = HashSet::new();
    } else {
        set.clear();
    }
}

/// Full liveness requires every binding; capture discovery selects only inputs.
pub(super) trait LocalLookup {
    fn lookup(&self, name: &LocalId) -> Option<LirLocalId>;
}

impl LocalLookup for LocalMap<LirLocalId> {
    fn lookup(&self, name: &LocalId) -> Option<LirLocalId> {
        Some(*self.get(name).expect("materialized HIR local"))
    }
}

pub(super) struct SelectedLocals(pub std::collections::HashMap<LocalId, LirLocalId>);

impl LocalLookup for SelectedLocals {
    fn lookup(&self, name: &LocalId) -> Option<LirLocalId> {
        self.0.get(name).copied()
    }
}

pub(super) enum LocalAccess {
    Read,
    Write,
}

pub(crate) fn instruction_use_def(
    inst: &SourceInst,
    names: &LocalMap<LirLocalId>,
    uses: &mut HashSet<LirLocalId>,
    defs: &mut HashSet<LirLocalId>,
) {
    visit_instruction_locals(inst, names, |access, id| match access {
        LocalAccess::Read => {
            if !defs.contains(&id) {
                uses.insert(id);
            }
        }
        LocalAccess::Write => {
            defs.insert(id);
        }
    });
}

/// Report reads and writes in execution order, including reads preceding a write
/// within one instruction. Each consumer chooses which IDs it needs to retain.
pub(super) fn visit_instruction_locals(
    inst: &SourceInst,
    names: &impl LocalLookup,
    mut visit: impl FnMut(LocalAccess, LirLocalId),
) {
    use LocalAccess::{Read, Write};
    let mut read_expr = |expr: &HirExpr| visit_expr_uses(expr, names, |id| visit(Read, id));
    match inst {
        SourceInst::Compute { local, value, .. } => {
            for operand in value.iter_operands() {
                for id in operand.iter_locals() {
                    visit(Read, id);
                }
            }
            visit(Write, *local);
        }
        SourceInst::Let { local, value, .. } | SourceInst::Assign { local, value, .. } => {
            read_expr(value);
            visit(Write, *local);
        }
        SourceInst::FieldAssign { object, value, .. } => {
            read_expr(object);
            read_expr(value);
        }
        SourceInst::IndexAssign {
            array,
            index,
            value,
        } => {
            read_expr(array);
            read_expr(index);
            read_expr(value);
        }
        SourceInst::StaticFieldAssign { value, .. } | SourceInst::Expr(value) => read_expr(value),
        SourceInst::SuperInit { args, .. } => {
            for arg in args {
                read_expr(arg);
            }
        }
        SourceInst::Defer { body, .. } => {
            for capture in &body.captures {
                visit(Read, *capture);
            }
        }
        SourceInst::SelectInit { operations } => {
            for operation in operations {
                match operation {
                    LirSelectOp::Timeout { millis, deadline } => {
                        visit(Read, *millis);
                        visit(Write, *deadline);
                    }
                    LirSelectOp::Recv { .. }
                    | LirSelectOp::Send { .. }
                    | LirSelectOp::Join { .. }
                    | LirSelectOp::Default => visit_select_uses(operation, |id| visit(Read, id)),
                }
            }
        }
        SourceInst::SelectProbe {
            operations, ready, ..
        } => {
            for operation in operations {
                visit_select_uses(operation, |id| visit(Read, id));
            }
            for local in ready.iter().flatten() {
                visit(Write, *local);
            }
        }
        SourceInst::SelectPick { ready, chosen } => {
            for local in ready.iter().flatten() {
                visit(Read, *local);
            }
            visit(Write, *chosen);
        }
        SourceInst::SelectUnregister { operations, winner } => {
            visit(Read, *winner);
            for operation in operations {
                visit_select_uses(operation, |id| visit(Read, id));
            }
        }
        SourceInst::SelectCommit { operation, success } => {
            visit_select_uses(operation, |id| visit(Read, id));
            match operation {
                LirSelectOp::Recv {
                    binding: Some(id), ..
                }
                | LirSelectOp::Join {
                    binding: Some(id), ..
                } => visit(Write, *id),
                LirSelectOp::Recv { binding: None, .. }
                | LirSelectOp::Join { binding: None, .. }
                | LirSelectOp::Send { .. }
                | LirSelectOp::Timeout { .. }
                | LirSelectOp::Default => {}
            }
            visit(Write, *success);
        }
        // Releasing reads all four of the acquisition's frame slots, so
        // each one stays live from the `lock` down to every exit that
        // leaves the section. A `lock` body's scope
        // reads them too: its panic cleanup is where an unwind releases.
        SourceInst::ReleaseLock(slots)
        | SourceInst::EnterDeferScope {
            lock: Some(slots), ..
        } => {
            for local in slots.all_locals() {
                visit(Read, local);
            }
        }
        // The scrutinee is READ by every dispatch block and by the bind at
        // the top of each arm; the bindings are DEFINED there. That is what
        // puts a binding an arm reads after suspending into the frame, and
        // keeps a scrutinee nothing reads again out of it.
        //
        SourceInst::MatchTest {
            scrutinee, result, ..
        } => {
            visit(Read, *scrutinee);
            visit(Write, *result);
        }
        SourceInst::MatchBind {
            scrutinee,
            bindings,
            ..
        } => {
            visit(Read, *scrutinee);
            for local in bindings {
                visit(Write, *local);
            }
        }
        // Naming a local does not read it: the instruction drops the GC
        // root of a scope that ended, so nothing it names is live past it
        // and nothing it names is redefined either.
        SourceInst::EnterDeferScope { .. }
        | SourceInst::LeaveDeferScope { .. }
        | SourceInst::RestoreCallPreparation { .. }
        | SourceInst::FlushDefers { .. }
        | SourceInst::ClearScopeRoots { .. } => {}
    }
}

pub(crate) fn terminator_uses(
    terminator: &SourceTerminator,
    names: &LocalMap<LirLocalId>,
    uses: &mut HashSet<LirLocalId>,
    defs: &HashSet<LirLocalId>,
) {
    visit_terminator_uses(terminator, names, |id| {
        if !defs.contains(&id) {
            uses.insert(id);
        }
    });
}

pub(super) fn visit_terminator_uses(
    terminator: &SourceTerminator,
    names: &impl LocalLookup,
    read: impl FnMut(LirLocalId),
) {
    match terminator {
        SourceTerminator::Branch { cond: expr, .. } | SourceTerminator::Return(Some(expr)) => {
            visit_expr_uses(expr, names, read);
        }
        SourceTerminator::Suspend { operation, .. } => operation.for_each_local(read),
        SourceTerminator::Jump(_)
        | SourceTerminator::Return(None)
        | SourceTerminator::CleanupReturn => {}
    }
}

fn visit_select_uses(operation: &LirSelectOp, mut read: impl FnMut(LirLocalId)) {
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

fn visit_expr_uses(
    mut expr: &HirExpr,
    names: &impl LocalLookup,
    mut visit: impl FnMut(LirLocalId),
) {
    let mut pending = Vec::new();
    loop {
        match &expr.kind {
            HirExprKind::Var(name) => {
                if let Some(id) = names.lookup(name) {
                    visit(id);
                }
            }
            HirExprKind::Storage(id) => visit(*id),
            HirExprKind::Call { binding, args, .. } => {
                if let crate::ir::typed_ast::HirCallBinding::Local { local, .. } = binding
                    && let Some(id) = names.lookup(local)
                {
                    visit(id);
                }
                pending.extend(args);
            }
            HirExprKind::Lambda { captures, .. } => {
                for capture in captures {
                    if let Some(id) = names.lookup(&capture.source) {
                        visit(id);
                    }
                }
                // Constructing the closure reads its environment. Its body runs later.
            }
            ir_variants!(
                HirExprKind;
                Int, Float, Bool, StaticArray, Str, FnRef, Binary, Unary, Invoke, Print, Array,
                Index, Ternary, New, FieldAccess, MethodCall, ObjectLiteral, StaticField,
                StaticCall, ReferenceArg, Range, Spawn, TryPropagate, Match, Select
            ) => pending.extend(expr.children()),
        }
        let Some(next) = pending.pop() else {
            break;
        };
        expr = next;
    }
}

#[cfg(test)]
mod use_def_tests {
    use super::super::liveness::Liveness;
    use super::super::{LirLocal, SourceBlock};
    use super::*;
    use crate::semantic::ids::SemanticType as Type;

    fn collect_expr_uses(
        expr: &HirExpr,
        names: &LocalMap<LirLocalId>,
        uses: &mut HashSet<LirLocalId>,
        defined: &HashSet<LirLocalId>,
    ) {
        visit_expr_uses(expr, names, |id| {
            if !defined.contains(&id) {
                uses.insert(id);
            }
        });
    }

    #[test]
    fn local_call_reads_its_callee_and_arguments_before_definition() {
        use crate::diagnostics::Span;
        use crate::ir::typed_ast::HirCallBinding;
        use crate::semantic::ids::FunctionId;
        let names = [(LocalId(0), LirLocalId(0)), (LocalId(1), LirLocalId(1))]
            .into_iter()
            .collect::<LocalMap<_>>();
        let call = |name, binding, args| HirExpr {
            kind: HirExprKind::Call {
                callee: FunctionId::free_from_source_name(name),
                binding,
                args,
            },
            ty: Type::I64,
            span: Span::dummy(),
        };
        let mut uses = HashSet::new();
        let f = call(
            "f",
            HirCallBinding::Local {
                local: LocalId(0),
                may_change: false,
            },
            vec![],
        );
        collect_expr_uses(&f, &names, &mut uses, &HashSet::new());
        assert_eq!(uses, HashSet::from([LirLocalId(0)]));
        uses.clear();
        let arg = HirExpr {
            kind: HirExprKind::Var(LocalId(1)),
            ty: Type::I64,
            span: Span::dummy(),
        };
        collect_expr_uses(
            &call(
                "f",
                HirCallBinding::Local {
                    local: LocalId(0),
                    may_change: false,
                },
                vec![arg],
            ),
            &names,
            &mut uses,
            &HashSet::from([LirLocalId(0)]),
        );
        assert_eq!(uses, HashSet::from([LirLocalId(1)]));
        uses.clear();
        collect_expr_uses(
            &call("module::f", HirCallBinding::Function, vec![]),
            &names,
            &mut uses,
            &HashSet::new(),
        );
        assert!(uses.is_empty());
        collect_expr_uses(
            &call("f", HirCallBinding::Function, vec![]),
            &names,
            &mut uses,
            &HashSet::new(),
        );
        assert!(uses.is_empty());
    }

    #[test]
    fn lambda_reads_capture_sources_without_entering_its_body() {
        use crate::diagnostics::Span;
        use crate::ir::typed_ast::{HirCapture, HirStmt};
        use crate::parser::ast::ExprId;
        let names = [(LocalId(0), LirLocalId(0)), (LocalId(1), LirLocalId(1))]
            .into_iter()
            .collect::<LocalMap<_>>();
        let lambda = HirExpr {
            kind: HirExprKind::Lambda {
                locals: crate::ir::typed_ast::LocalArena {
                    names: vec!["unused".into(), "inner".into()],
                    ..Default::default()
                },
                id: ExprId::fresh(),
                params: vec![],
                captures: vec![HirCapture {
                    source: LocalId(0),
                    name: LocalId(1),
                    ty: Type::I64,
                }],
                body: vec![HirStmt::Expr(HirExpr {
                    kind: HirExprKind::Var(LocalId(1)),
                    ty: Type::I64,
                    span: Span::dummy(),
                })],
            },
            ty: Type::Fn(vec![], Box::new(Type::Void), None),
            span: Span::dummy(),
        };
        let mut uses = HashSet::new();
        collect_expr_uses(&lambda, &names, &mut uses, &HashSet::new());
        assert_eq!(uses, HashSet::from([LirLocalId(0)]));
        uses.clear();
        collect_expr_uses(&lambda, &names, &mut uses, &HashSet::from([LirLocalId(0)]));
        assert!(uses.is_empty());
    }

    #[test]
    fn deep_local_use_collection_uses_a_one_megabyte_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let span = crate::diagnostics::Span::new(0, 0, 1, 1);
                let mut expr = HirExpr {
                    kind: HirExprKind::Var(LocalId(0)),
                    ty: Type::I64,
                    span,
                };
                for _ in 0..50_000 {
                    expr = HirExpr {
                        kind: HirExprKind::TryPropagate {
                            inner: Box::new(expr),
                        },
                        ty: Type::I64,
                        span,
                    };
                }
                let id = LirLocalId(0);
                let names = [(LocalId(0), id)].into_iter().collect::<LocalMap<_>>();
                let mut uses = HashSet::new();
                collect_expr_uses(&expr, &names, &mut uses, &HashSet::new());
                assert_eq!(uses, HashSet::from([id]));
                uses.clear();
                collect_expr_uses(&expr, &names, &mut uses, &HashSet::from([id]));
                assert!(uses.is_empty());
                drop(expr);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn select_reads_respect_earlier_writes_in_the_same_instruction() {
        let [source, first, second] = [0, 1, 2].map(LirLocalId);
        let inst = SourceInst::SelectInit {
            operations: vec![
                LirSelectOp::Timeout {
                    millis: source,
                    deadline: first,
                },
                LirSelectOp::Timeout {
                    millis: first,
                    deadline: second,
                },
            ],
        };
        let mut uses = HashSet::new();
        let mut defs = HashSet::new();
        instruction_use_def(&inst, &LocalMap::default(), &mut uses, &mut defs);
        assert_eq!(uses, HashSet::from([source]));
        assert_eq!(defs, HashSet::from([first, second]));
    }

    #[test]
    fn suspension_reads_only_upward_exposed_values_on_block_entry() {
        use super::super::{BlockId, LirOperand, LirRvalue, SuspendOp};
        use crate::diagnostics::Span;
        let id = LirLocalId(0);
        let locals = [LirLocal {
            capture_source: None,
            source_binding: None,
            source_scope: None,
            id,
            name: "millis".into(),
            ty: Type::I64,
            storage_kind: Default::default(),
            synthetic: false,
            parameter: false,
            source_span: None,
        }];
        let mut blocks = [
            SourceBlock {
                id: BlockId(0),
                instrs: vec![SourceInst::Compute {
                    local: id,
                    value: LirRvalue::Use(LirOperand::Int(1)),
                    span: Span::dummy(),
                }],
                terminator: SourceTerminator::Suspend {
                    operation: SuspendOp::Sleep { millis: id },
                    resume: BlockId(1),
                },
                recovery: vec![],
            },
            SourceBlock {
                id: BlockId(1),
                instrs: vec![],
                terminator: SourceTerminator::Return(None),
                recovery: vec![],
            },
        ];
        assert!(
            Liveness::compute(&blocks, &locals)
                .live_in
                .iter(0)
                .next()
                .is_none()
        );
        blocks[0].instrs.insert(
            0,
            SourceInst::Expr(HirExpr {
                kind: HirExprKind::Storage(id),
                ty: Type::I64,
                span: Span::dummy(),
            }),
        );
        assert_eq!(
            Liveness::compute(&blocks, &locals)
                .live_in
                .iter(0)
                .collect::<Vec<_>>(),
            [id]
        );
    }
}
