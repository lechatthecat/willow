//! Declaration and emission of lifted callable bodies.
use super::*;
use crate::id_collections::IdMap;

impl UnitCodegenContext<'_> {
    /// Declare the signature for a lambda private function.
    pub(in super::super) fn declare_lambda(
        &mut self,
        name: &str,
        l: Expr<&LambdaExpr>,
        expr_types: &IdMap<ExprId, Type>,
        effect_body: Option<BodyId>,
    ) -> Result<()> {
        // LIR normalizes imported type spellings to their declaration identities.
        // Keep the lifted signature in that same form while this unit's aliases
        // are installed; later units may reuse those aliases for other classes.
        // Imported generic calls can leave specialization-private nominal
        // aliases in contextual lambda signatures. Only the owning checker
        // knows those aliases; resolve them as HIR lowering does before using
        // the backend's declaration scope.
        let checked_type = self.checked.as_ref().and_then(|checked| {
            checked
                .expr_types
                .get(&l.id)
                .map(|ty| Type::from(checked.normalize(ty)))
        });
        let lambda_type = checked_type
            .as_ref()
            .or_else(|| Self::lambda_value_type(l.id, l.kind, expr_types))
            .map(|ty| self.canonical_declared_type(ty));
        self.declare_typed_lambda(name, l, lambda_type, effect_body)
    }

    pub(super) fn declare_typed_lambda(
        &mut self,
        name: &str,
        l: Expr<&LambdaExpr>,
        lambda_type: Option<Type>,
        effect_body: Option<BodyId>,
    ) -> Result<()> {
        let (param_types, ast_ret) = match &lambda_type {
            Some(Type::Fn(params, ret, _) | Type::Closure(params, ret, _)) => {
                (params, ret.as_ref())
            }
            _ => anyhow::bail!(
                "lambda `{name}` at {:?} has no checked callable type",
                l.span
            ),
        };
        // A lambda's lifted body takes the function value it was called
        // through as a hidden TRAILING argument. It is declared here, in the
        // signature and in every per-parameter table, so the index a caller
        // counts from and the index the body binds from stay the same one.
        let mut sig = self.output.module.make_signature();
        for ty in param_types {
            sig.params.push(AbiParam::new(self.clif_type(ty)));
        }
        sig.params.push(AbiParam::new(reference_type(
            self.output.module.target_config(),
        )));
        if ast_ret != &Type::Void {
            sig.returns.push(AbiParam::new(self.clif_type(ast_ret)));
        }
        let id = self
            .output
            .module
            .declare_function(name, Linkage::Local, &sig)?;
        self.func_ids.insert(name, id);
        let identity = self.func_ids.scope().lookup_id(name);
        // Lambda effect identities are lifted independently of their spelling.
        // Missing summaries remain conservatively resumable.
        let capabilities = effect_body.and_then(|body| {
            let (effects, unit) = self.effect_queries.as_ref()?;
            let facts = effects.executable_capabilities(*unit, FunctionId::lambda(body));
            if facts.is_some() {
                return facts;
            }
            let index = self.body_queries.as_ref()?.index();
            let source = index.source_body(body);
            let (source_unit, _) = index.owner(source)?;
            effects.executable_capabilities(source_unit, FunctionId::lambda(source))
        });
        let cooperative = capabilities.is_none_or(|facts| {
            facts
                .runtime
                .intersects(willow_abi::RuntimeEffects::MAY_SUSPEND)
        });
        if cooperative {
            self.cooperative_leaves.insert(identity.executable());
        }
        let mut frame_sig = sig.clone();
        frame_sig.returns = vec![AbiParam::new(reference_type(
            self.output.module.target_config(),
        ))];
        for role in ["init", "spawn"] {
            let symbol = format!("{name}${role}");
            let entry = if cooperative && role == "init" {
                self.output
                    .module
                    .declare_function(&symbol, Linkage::Local, &frame_sig)?
            } else {
                self.output
                    .module
                    .declare_optional_function(&symbol, &frame_sig)?
            };
            self.func_ids.insert(symbol, entry);
        }
        if cooperative {
            frame_sig.params.push(AbiParam::new(reference_type(
                self.output.module.target_config(),
            )));
            let symbol = format!("{name}$init_nested");
            let entry = self
                .output
                .module
                .declare_function(&symbol, Linkage::Local, &frame_sig)?;
            self.func_ids.insert(symbol, entry);
        }

        self.func_return_types.insert(name, ast_ret.clone());
        self.func_param_modes.insert(
            name,
            param_types
                .iter()
                .map(Type::parameter_mode)
                .chain(std::iter::once(ParamMode::Value))
                .collect(),
        );
        let env_ty = lambda_type.clone().expect("lambda type checked above");
        self.func_param_debug.insert(
            name,
            l.params
                .iter()
                .zip(param_types.iter())
                .map(|p| ParamDebug {
                    name: p.0.name.clone(),
                    ty: p.1.parameter_value_type().clone(),
                    mode: p.1.parameter_mode(),
                })
                .chain(std::iter::once(ParamDebug {
                    name: CLOSURE_ENV_PARAM.to_string(),
                    ty: env_ty,
                    mode: ParamMode::Value,
                }))
                .collect(),
        );
        // The VALUE type, without the hidden environment parameter: this is
        // what an expression of this lambda's type is, and eligibility compares
        // the two directly.
        self.fn_types
            .insert(name, lambda_type.expect("lambda type checked above"));
        Ok(())
    }

    /// The checker's callable type for a lambda expression, if it recorded one.
    fn lambda_value_type<'a>(
        _l_id: crate::parser::ast::ExprId,
        _l: &LambdaExpr,
        expr_types: &'a IdMap<ExprId, Type>,
    ) -> Option<&'a Type> {
        match expr_types.get(&_l_id.to_owned()) {
            Some(ty @ (Type::Fn(..) | Type::Closure(..))) => Some(ty),
            _ => None,
        }
    }

    /// Compile a lambda as a private function.
    pub(in super::super) fn compile_lambda(
        &mut self,
        name: &str,
        l: Expr<&LambdaExpr>,
        semantic_body: Option<crate::parser::ast::BodyId>,
    ) -> Result<()> {
        let lambda_type = self.fn_types.get(name).cloned();
        let (param_types, return_type) = match &lambda_type {
            Some(Type::Fn(params, ret, _) | Type::Closure(params, ret, _)) => {
                (params.clone(), *ret.clone())
            }
            _ => anyhow::bail!(
                "lambda `{name}` at {:?} has no checked callable type",
                l.span
            ),
        };
        // Same trailing environment parameter `declare_lambda` put in the
        // signature; the two are built from the same
        // checker type, so they cannot disagree.
        let env_param = closure_env_param(
            lambda_type.as_ref().expect("lambda type checked above"),
            l.span,
        );
        let params: Vec<Param> = l
            .params
            .iter()
            .zip(param_types.iter())
            .map(|(p, ty)| Param {
                name: p.name.clone(),
                ty: ty.parameter_value_type().to_source(),
                mode: ty.parameter_mode(),
                sending: false,
                span: p.span,
                type_span: p.span,
            })
            .chain(std::iter::once(env_param))
            .collect();
        // Emission reads the independently lowered LIR body. Only the callable
        // signature and source coordinates are needed here; copying syntax would
        // revisit every descendant for every enclosing lambda.
        let body = match &l.body {
            LambdaBody::Block(b) => Block {
                id: b.id,
                stmts: Vec::new(),
                span: b.span,
            },
            LambdaBody::Expr(_) => Block {
                id: BodyId::fresh(),
                stmts: Vec::new(),
                span: l.span,
            },
        };
        let f = FunctionDecl {
            requires: Vec::new(),
            ensures: Vec::new(),
            effect_contracts: Vec::new(),
            return_type_span: None,
            type_params: Vec::new(),
            bounds: Vec::new(),
            name: name.to_string(),
            modifiers: Default::default(),
            params,
            return_type: return_type.to_source(),
            body,
            span: l.span,
            rust_bridge: None,
            constant: None,
        };
        self.compile_function_named(name, &f, semantic_body)
    }
}

/// The hidden environment parameter every lambda's lifted body takes LAST.
///
/// Every function value is called with itself as one extra trailing argument.
/// A named function simply ignores it: the default calling conventions of all
/// supported targets are caller-cleanup and pass the leading arguments in the
/// same places either way, so a named function needs no forwarding thunk to
/// be a function value. A lambda with captures reads them through this
/// parameter; one without leaves it unbound.
///
/// Its declared type is the lambda's callable type itself: that is what the
/// value IS, so the parameter is rooted and traced like any other GC reference.
fn closure_env_param(lambda_type: &Type, span: Span) -> Param {
    Param {
        name: CLOSURE_ENV_PARAM.to_string(),
        ty: lambda_type.clone().to_source(),
        mode: ParamMode::Value,
        sending: false,
        span,
        type_span: span,
    }
}
