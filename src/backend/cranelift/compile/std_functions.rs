//! Shared native/task entries for standard module function values.
use super::*;
use crate::diagnostics::Span;
use crate::ir::typed_ast::{
    HirExpr, HirExprKind, HirFunction, HirParam, HirProgram, HirResolution, HirStmt,
};
use crate::parser::ast::Param;
use crate::semantic::intrinsics::{namespace_builtin, std_function_module};

impl UnitCodegenContext<'_> {
    /// Checker-resolved identities make aliases and shadowing irrelevant here.
    /// Each used target is emitted once per object, even across source units.
    pub(super) fn declare_std_function_values(&mut self) -> Result<()> {
        let Some(facts) = &self.checked else {
            return Ok(());
        };
        let targets: std::collections::BTreeSet<_> = facts
            .analysis_calls
            .iter()
            .filter_map(|(expr, target)| {
                let target = (*target)?;
                let module = std_function_module(target)?;
                let ty = facts.expr_types.get(expr)?;
                let callable = matches!(ty, crate::parser::ast::Type::Fn(..))
                    || crate::semantic::builtin_types::unary_arg(
                        ty,
                        crate::semantic::builtin_types::BuiltinTypeId::Task,
                    )
                    .is_some_and(|inner| {
                        namespace_builtin(module, &target.name())
                            .is_some_and(|entry| *inner == entry.ret.to_source())
                    });
                callable.then_some(target)
            })
            .collect();
        for target in targets {
            if self.func_ids.get_id(&target).is_some() {
                continue;
            }
            let module = std_function_module(target).expect("standard function identity");
            let entry =
                namespace_builtin(module, &target.name()).expect("standard function signature");
            let name = target.to_string();
            let span = Span::dummy();
            self.func_ids.scope().declare(&name, target);
            let params: Vec<_> = entry
                .params
                .iter()
                .enumerate()
                .map(|(i, ty)| Param {
                    name: format!("a{i}"),
                    ty: ty.to_source(),
                    mode: ParamMode::Value,
                    sending: false,
                    span,
                    type_span: span,
                })
                .collect();
            let f = FunctionDecl {
                requires: Vec::new(),
                ensures: Vec::new(),
                effect_contracts: Vec::new(),
                type_params: Vec::new(),
                bounds: Vec::new(),
                rust_bridge: None,
                name: name.clone(),
                modifiers: Default::default(),
                params,
                return_type: entry.ret.to_source(),
                return_type_span: None,
                body: Block {
                    id: BodyId::fresh(),
                    stmts: Vec::new(),
                    span,
                },
                span,
                constant: None,
            };
            self.declare_function_symbol(&name, &name, &f, target, false)?;
            self.declare_string_literal(&name)?;
            let mut locals = crate::ir::typed_ast::LocalArena::default();
            let params: Vec<_> = entry
                .params
                .iter()
                .enumerate()
                .map(|(i, ty)| HirParam {
                    name: locals.allocate(format!("a{i}")),
                    ty: ty.clone(),
                    by_reference: false,
                    span,
                })
                .collect();
            let class = TypeId::from_source_name(&format!("std::{module}"));
            let call = HirExpr {
                kind: HirExprKind::StaticCall {
                    class,
                    method: target.name().to_string(),
                    args: params
                        .iter()
                        .map(|p| HirExpr {
                            kind: HirExprKind::Var(p.name),
                            ty: p.ty.clone(),
                            span,
                        })
                        .collect(),
                },
                ty: entry.ret.clone(),
                span,
            };
            let mut resolution = HirResolution::default();
            resolution.namespaces.insert(class, module.to_owned());
            let program = HirProgram {
                functions: vec![HirFunction {
                    locals,
                    requires: Vec::new(),
                    ensures: Vec::new(),
                    name: target,
                    params,
                    return_type: entry.ret.clone(),
                    body: vec![HirStmt::Return {
                        value: Some(call),
                        span,
                    }],
                    span,
                }],
                classes: Vec::new(),
                resolution,
            };
            let mut lir = crate::ir::lowered::lower_program(&program)
                .functions
                .remove(0);
            if self.cooperative_leaves.contains(&target.executable()) {
                self.prepare_suspension_lir(&mut lir);
                self.compile_cooperative_leaf(&name, &f, lir)?;
            } else {
                let id = self.func_ids[&name];
                self.compile_sync_function_lir(id, &name, &f, lir, false, name.clone())?;
                self.compile_external_task_entries(&name, &f, id, &entry.ret)?;
            }
        }
        Ok(())
    }
}
