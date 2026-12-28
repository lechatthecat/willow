use super::*;
use crate::parser::ast::ExprKind;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::symbols::VarInfo;

#[willow_continuations::checker]
impl TypeChecker {
    pub(super) fn contract_error(&mut self, span: Span, message: &str) {
        self.push(
            Diagnostic::new(Severity::Error, ErrorCode::E2631, message)
                .with_label(Label::primary(span, "invalid contract expression")),
        );
    }

    pub(super) fn check_loop_contracts(&mut self, invariants: &[Expr], variant: Option<&Expr>) {
        // Lowering drops invariants and variants; they are verifier-only, so
        // their operations must not become runtime effect edges of the body.
        let caller = self.local.current_effect_callable.take();
        let previous = self
            .effect_queries
            .as_ref()
            .map(|(q, _)| q.fields.semantic_owner.replace(caller));
        let mut immutable = super::purity::Immutable::default();
        for (expr, expected) in invariants
            .iter()
            .map(|e| (e, Type::Bool))
            .chain(variant.into_iter().map(|e| (e, Type::I64)))
        {
            let ty = self.check_expr(expr);
            self.check_proof_expression(expr, None, false, &mut immutable);
            if ty != expected {
                self.contract_error(
                    expr.span(),
                    if expected == Type::Bool {
                        "loop invariant must have type bool"
                    } else {
                        "loop variant must have type i64"
                    },
                );
            }
        }
        if let Some((q, _)) = &self.effect_queries {
            q.fields.semantic_owner.set(previous.flatten());
        }
        self.local.current_effect_callable = caller;
    }

    fn check_proof_expression(
        &mut self,
        expression: &Expr,
        params: Option<&HashMap<&str, &Param>>,
        post: bool,
        immutable: &mut super::purity::Immutable,
    ) {
        let mut bindings =
            crate::semantic::scopes::Scopes::with_frame(std::iter::empty::<(String, bool)>());
        let mut owned_records = HashMap::new();
        let mut walk = AstWalk::new(AstEvent::Expr(expression));
        while let Some(event) = walk.next() {
            match event {
                AstEvent::EnterScope => bindings.push(),
                AstEvent::ExitScope => bindings.pop(),
                AstEvent::Bind(name) => bindings.insert(name.to_owned(), true),
                AstEvent::Expr(expr) => {
                    let allowed = match expr {
                        Expr {
                            kind: ExprKind::Integer { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Char { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::String { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Float { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Bool { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Binary { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Unary { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Ternary { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Index { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::FieldAccess { .. },
                            ..
                        } => true,
                        // Statement arms can mutate state or return from the enclosing
                        // function; runtime contracts permit expression arms only.
                        Expr {
                            kind: ExprKind::Match { data: m },
                            ..
                        } => m
                            .arms
                            .iter()
                            .all(|arm| matches!(arm.body, MatchBody::Expr(_))),
                        Expr {
                            kind: ExprKind::MethodCall { data: c },

                            id: _c_id,
                            ..
                        } => {
                            matches!(
                                self.builtin_calls.get(&_c_id.to_owned()),
                                Some(Intrinsic::FrozenArrayLen | Intrinsic::StringLen)
                            ) && self
                                .expr_types
                                .get(&c.object.id())
                                .is_some_and(|ty| self.verification_immutable_type(ty, immutable))
                        }
                        Expr {
                            kind: ExprKind::Call { data: c },
                            ..
                        } if matches!(c.callee.as_str(), "forall" | "exists")
                            || post && c.callee == "old" =>
                        {
                            true
                        }
                        Expr {
                            kind: ExprKind::Call { data: c },
                            ..
                        } => {
                            c.type_args.is_empty()
                                && self.symbols.lookup_var(&c.callee).is_none()
                                && self.symbols.lookup_func(&c.callee).is_some_and(|f| f.pure)
                                && c.args.iter().all(|a| a.mode == CallArgMode::Value)
                        }
                        Expr {
                            kind: ExprKind::StaticCall { data: c },
                            span: _c_span,
                            ..
                        } if !c.is_bare_member(_c_span.to_owned()) => {
                            c.type_args.is_empty()
                                && self
                                    .symbols
                                    .lookup_module_func(&c.class, &c.method)
                                    .is_some_and(|f| f.pure)
                                && c.args.iter().all(|a| a.mode == CallArgMode::Value)
                        }
                        Expr {
                            kind: ExprKind::Var { name },
                            ..
                        } => {
                            if bindings.get(name).copied().unwrap_or(false) {
                                true
                            } else if name == "result" && params.is_some() && !post {
                                false
                            } else {
                                let parameter = params.is_none_or(|params| {
                                    name == "result"
                                        || params
                                            .get(name.as_str())
                                            .is_some_and(|p| p.mode == ParamMode::Value)
                                });
                                (parameter
                                    && self.symbols.lookup_var(name).is_some_and(|v| {
                                        scalar(&v.ty)
                                            || self.verification_immutable_type(&v.ty, immutable)
                                            || (params.is_none()
                                                || (params.is_some_and(|p| {
                                                    p.get(name.as_str()).is_some_and(|p| p.sending)
                                                })))
                                                && *owned_records
                                                    .entry(v.ty.clone())
                                                    .or_insert_with(|| {
                                                        let Type::Named(class) = &v.ty else {
                                                            return false;
                                                        };
                                                        self.symbols
                                                            .lookup_class(class)
                                                            .is_some_and(|class| {
                                                                !class.is_open
                                                                    && class.base_class.is_none()
                                                                    && class
                                                                        .instance_field_order
                                                                        .iter()
                                                                        .all(|(name, _)| {
                                                                            let ty = &class.fields
                                                                                [name]
                                                                                .ty;
                                                                            scalar(ty)
                                                                                || *ty
                                                                                    == Type::String
                                                                        })
                                                            })
                                                    })
                                    }))
                                    || self.symbols.lookup_func(name).is_some_and(|f| {
                                        f.constant.is_some() && scalar(&f.return_type)
                                    })
                            }
                        }
                        Expr {
                            kind: ExprKind::StaticField { data: s },
                            ..
                        } => self
                            .symbols
                            .lookup_module_func(&s.class, &s.field)
                            .is_some_and(|f| f.constant.is_some() && scalar(&f.return_type)),
                        Expr {
                            kind: ExprKind::StaticCall { data: s },
                            ..
                        } if s.args.is_empty() && s.type_args.is_empty() => self
                            .symbols
                            .lookup_module_func(&s.class, &s.method)
                            .is_some_and(|f| f.constant.is_some() && scalar(&f.return_type)),
                        _ => false,
                    };
                    if !allowed {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E2631,
                                "unsupported or mutable contract expression",
                            )
                            .with_label(Label::primary(
                                expr.span(),
                                "immutable proof expression required",
                            )),
                        );
                        walk.skip_children();
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn check_contracts(&mut self, f: &FunctionDecl, return_type: &Type) {
        if f.requires.is_empty() && f.ensures.is_empty() {
            return;
        }
        self.local.old_entry_names = f.params.iter().map(|p| (p.name.clone(), p.span)).collect();
        let params: HashMap<_, _> = f.params.iter().map(|p| (p.name.as_str(), p)).collect();
        if params.contains_key("result") {
            self.contract_error(f.span, "result is reserved in functions with contracts");
        }
        // Keep the cache within this callable's dependency-observation epoch;
        // sharing it across checked bodies would hide their symbol reads.
        let mut immutable = super::purity::Immutable::default();
        for (post, clauses) in [(false, &f.requires), (true, &f.ensures)] {
            self.symbols.push_scope();
            if post {
                self.define_var(
                    "result".into(),
                    VarInfo {
                        ty: return_type.clone(),
                        mutable: false,
                        is_param: false,
                        declaration_span: f.span,
                    },
                );
            }
            self.local.contract_post = post;
            for clause in clauses {
                let ty = self.check_expr(clause);
                self.check_proof_expression(clause, Some(&params), post, &mut immutable);
                if ty != Type::Bool {
                    self.contract_error(
                        clause.span(),
                        "each requires/ensures clause must have type bool",
                    );
                }
            }
            self.local.contract_post = false;
            self.symbols.pop_scope();
        }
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
            | Type::Bool
            | Type::F64
    )
}
