//! Body-local inference for unannotated empty arrays. Equality edges connect
//! declaration identities and value expressions. Each node is resolved once.
use super::check_lambda_match::{array_placeholder_matches, has_array_placeholder};
use super::*;
use crate::parser::ast::ExprKind;

pub(super) struct PendingArray {
    pub(super) uses: Vec<ExprId>,
    name: String,
    depth: usize,
    declaration_index: Option<usize>,
    owns_literal: bool,
    pub(super) reported: bool,
}

/// Equality edges between unresolved value-producing expressions and bindings.
/// Only immediate children are linked; resolution consumes each node once.
pub(super) struct PendingArrayValue {
    values: Vec<ExprId>,
    bindings: Vec<Span>,
    depends_on_binding: bool,
    methods: Vec<Expr<MethodCallExpr>>,
    owns_literal: bool,
}

#[cfg(test)]
thread_local! {
    pub(super) static DELAYED_ARRAY_METHODS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static REGISTERED_ARRAY_VALUES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static REFRESHED_GENERIC_ARGUMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STORAGE_TYPE_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static CONTEXTUAL_ARRAY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static RECONCILED_VALUES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static REFINED_USES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[willow_continuations::checker]
impl TypeChecker {
    /// Index value-producing paths once, stopping at calls and statement/lambda
    /// boundaries. Nested matches reuse the index rather than rescanning subtrees.
    pub(super) fn mark_contextual_array_values(&mut self, arms: &[MatchArm]) {
        let mut pending: Vec<&Expr> = arms
            .iter()
            .filter_map(|arm| match &arm.body {
                MatchBody::Expr(expr) => Some(expr.as_ref()),
                _ => None,
            })
            .collect();
        while let Some(expr) = pending.pop() {
            if !matches!(
                expr,
                Expr {
                    kind: ExprKind::ArrayLiteral { .. },
                    ..
                } | Expr {
                    kind: ExprKind::Match { .. },
                    ..
                } | Expr {
                    kind: ExprKind::Ternary { .. },
                    ..
                }
            ) {
                continue;
            }
            if !self.local.contextual_array_values.insert(expr.id()) {
                continue;
            }
            #[cfg(test)]
            super::empty_arrays::CONTEXTUAL_ARRAY_VISITS.with(|count| count.set(count.get() + 1));
            match expr {
                Expr {
                    kind: ExprKind::ArrayLiteral { elements },
                    ..
                } => pending.extend(elements),
                Expr {
                    kind: ExprKind::Match { data: m },
                    ..
                } => pending.extend(m.arms.iter().filter_map(|arm| match &arm.body {
                    MatchBody::Expr(expr) => Some(expr.as_ref()),
                    _ => None,
                })),
                Expr {
                    kind: ExprKind::Ternary { data: t },
                    ..
                } => pending.extend([&t.then_expr, &t.else_expr]),
                _ => {}
            }
        }
    }

    /// Repair placeholder array expression types without rechecking scopes or
    /// duplicating diagnostics. Only value-producing branches are visited, and
    /// only once a concrete sibling has supplied an element type.
    pub(super) fn resolve_empty_array_values(&mut self, arms: &[MatchArm], expected: &Type) {
        let values: Vec<_> = arms
            .iter()
            .filter_map(|arm| match &arm.body {
                MatchBody::Expr(expr) => Some(expr.as_ref()),
                _ => None,
            })
            .collect();
        self.resolve_empty_array_expressions(&values, expected);
    }

    pub(super) fn resolve_empty_array_expressions(&mut self, values: &[&Expr], expected: &Type) {
        if !matches!(expected, Type::Array(_)) || has_array_placeholder(expected) {
            return;
        }
        let mut pending: Vec<_> = values.iter().map(|expr| (*expr, expected)).collect();
        while let Some((expr, expected)) = pending.pop() {
            let Some(actual) = self.expr_types.get(&expr.id()) else {
                continue;
            };
            // A nested branch may have resolved since its parent's join.
            if !array_placeholder_matches(actual, expected)
                && !self.types_compatible(expected, actual)
            {
                let actual = actual.clone();
                self.push_value_type_mismatch(expected, &actual, expr.span(), expr);
                continue;
            }
            if !array_placeholder_matches(actual, expected) {
                continue;
            }
            if self.resolve_empty_array_value(expr.id(), expected) {
                continue;
            }
            match expr {
                Expr {
                    kind: ExprKind::Var { name },
                    ..
                } if self.pending_empty_array(expr) => {
                    self.resolve_empty_array_binding(name, expected);
                }
                Expr {
                    kind: ExprKind::ArrayLiteral { elements },
                    ..
                } => {
                    let Type::Array(element) = expected else {
                        continue;
                    };
                    pending.extend(elements.iter().map(|e| (e, element.as_ref())));
                }
                Expr {
                    kind: ExprKind::Match { data: m },
                    ..
                } => {
                    pending.extend(m.arms.iter().filter_map(|arm| match &arm.body {
                        MatchBody::Expr(e) => Some((e.as_ref(), expected)),
                        _ => None,
                    }));
                }
                Expr {
                    kind: ExprKind::Ternary { data: t },
                    ..
                } => {
                    pending.push((&t.then_expr, expected));
                    pending.push((&t.else_expr, expected));
                }
                _ => continue,
            }
            #[cfg(test)]
            super::check_lambda_match::EMPTY_ARRAY_REFINEMENTS
                .with(|count| count.set(count.get() + 1));
            self.expr_types.insert(expr.id(), expected.clone());
        }
    }

    /// Re-read authoritative evidence after checking another child, without
    /// rechecking expressions or copying already concrete types again.
    pub(super) fn refreshed_array_type(&self, value: &Expr, ty: Type) -> Type {
        if super::check_lambda_match::has_array_placeholder(&ty) {
            let current = match value {
                Expr {
                    kind: ExprKind::Var { name },
                    ..
                } => self.symbols.lookup_var(name).map(|info| &info.ty),
                _ => self.expr_types.get(&value.id()),
            };
            current.cloned().unwrap_or(ty)
        } else {
            ty
        }
    }

    pub(super) fn pending_empty_array(&self, expr: &Expr) -> bool {
        self.local.inferred_array_values.contains_key(&expr.id())
            || (!self.local.inferred_arrays.is_empty()
                && matches!(expr, Expr { kind: ExprKind::Var { name }, .. } if self.symbols.lookup_var(name)
            .is_some_and(|info| self.local.inferred_arrays.contains_key(&info.declaration_span))))
    }

    pub(super) fn require_array_element(&mut self, value: &Expr) -> bool {
        if !self
            .expr_types
            .get(&value.id())
            .is_some_and(super::check_lambda_match::has_array_placeholder)
        {
            return true;
        }
        if let Expr {
            kind: ExprKind::Var { name },
            ..
        } = value
            && let Some(info) = self.symbols.lookup_var(name)
            && let Some(pending) = self.local.inferred_arrays.get_mut(&info.declaration_span)
        {
            pending.reported = true;
        }
        self.push(Self::error_at(ErrorCode::E1001,
            "cannot use array contents before its element type is known",
            value.span(), "array element type is still ambiguous")
            .with_help("annotate the array or supply a typed push, assignment, or argument before reading elements"));
        false
    }

    /// Nested storage cannot retain a pending array's declaration identity.
    /// Reject it at construction, while a type annotation can still fix it.
    pub(super) fn reject_unresolved_array_storage(&mut self, ty: Type, span: Span) -> Type {
        if matches!(
            ty,
            Type::Generic(..) | Type::FixedArray(..) | Type::Fn(..) | Type::Closure(..)
        ) && contains_array_placeholder(&ty)
        {
            self.push(Self::error_at(
                ErrorCode::E1001,
                "cannot store an array before its element type is known; annotate the containing value",
                span,
                "nested array element type is still ambiguous",
            ).with_help("annotate the containing value with a concrete element type or supply a typed use before storing the array"));
            Self::error_type()
        } else {
            ty
        }
    }

    /// Ordinary values keep their declared element type. Only empty syntax or
    /// pending declaration identities may acquire a later element constraint.
    pub(super) fn reject_noninferable_array_value(&mut self, value: &Expr, ty: Type) -> Type {
        if !matches!(&ty, Type::Array(element) if **element == Type::Void)
            || self.pending_empty_array(value)
            || matches!(value, Expr { kind: ExprKind::ArrayLiteral { elements }, .. } if elements.is_empty())
            || matches!(
                value,
                Expr {
                    kind: ExprKind::Ternary { .. },
                    ..
                } | Expr {
                    kind: ExprKind::Match { .. },
                    ..
                }
            )
            || self.is_contextual_empty_array_constructor(value)
        {
            return ty;
        }
        self.push(
            Self::error_at(
                ErrorCode::E0201,
                "cannot infer an element type for this array value",
                value.span(),
                "this value has a declared `Array<void>` type, not an inferable empty literal",
            )
            .with_help("annotate the producing declaration with a concrete array element type"),
        );
        Self::error_type()
    }

    /// The bundled constructor can acquire a type from its immediate context;
    /// unrelated methods named `new` must retain their declared return type.
    pub(super) fn is_contextual_empty_array_constructor(&self, value: &Expr) -> bool {
        let Expr {
            kind: ExprKind::StaticCall { data: call },
            ..
        } = value
        else {
            return false;
        };
        crate::stdlib_schema::is_empty_array_constructor(&call.method)
            && call.type_args.is_empty()
            && self
                .resolve_static_call_class_quiet(&call.class)
                .is_some_and(|name| {
                    builtin_types::BuiltinTypeId::from_name(&name)
                        == Some(builtin_types::BuiltinTypeId::Array)
                })
    }

    pub(super) fn register_empty_array_binding(
        &mut self,
        binding: &LetStmt,
        ty: &Type,
        infer: bool,
    ) {
        if matches!(ty, Type::Array(element) if **element == Type::Void)
            && (!infer
                || !self
                    .local
                    .inferred_array_values
                    .contains_key(&binding.init.id()))
        {
            self.push(
                Self::error_at(
                    ErrorCode::E0201,
                    "array element type must be a value type; `void` cannot supply an element type",
                    binding.span,
                    "array element type is still ambiguous",
                )
                .with_help("annotate the binding with a concrete value type, such as `Array<i64>`"),
            );
            return;
        }
        if infer
            && matches!(ty, Type::Array(element) if **element == Type::Void)
            && self
                .local
                .inferred_array_values
                .contains_key(&binding.init.id())
        {
            self.local.inferred_arrays.insert(
                binding.span,
                PendingArray {
                    uses: Vec::new(),
                    name: binding.name.clone(),
                    depth: self.symbols.local_scope_depth().saturating_sub(1),
                    declaration_index: (self.capture_call_sites && binding.name != "_")
                        .then_some(self.analysis_symbols.declarations.len()),
                    owns_literal: false,
                    reported: false,
                },
            );
            self.record_empty_array_value(binding.span, &binding.init);
        }
    }

    pub(super) fn register_empty_array_value(&mut self, value: &Expr, ty: &Type) {
        if !matches!(ty, Type::Array(element) if **element == Type::Void)
            || self.local.inferred_array_values.contains_key(&value.id())
        {
            return;
        }
        let mut node = PendingArrayValue {
            values: Vec::new(),
            bindings: Vec::new(),
            depends_on_binding: false,
            methods: Vec::new(),
            owns_literal: matches!(value, Expr { kind: ExprKind::ArrayLiteral { elements }, .. } if elements.is_empty()),
        };
        match value {
            Expr {
                kind: ExprKind::Var { name },
                ..
            } => {
                if let Some(info) = self.symbols.lookup_var(name)
                    && let Some(binding) =
                        self.local.inferred_arrays.get_mut(&info.declaration_span)
                {
                    binding.uses.push(value.id());
                    node.bindings.push(info.declaration_span);
                    node.depends_on_binding = true;
                } else {
                    return;
                }
            }
            Expr {
                kind: ExprKind::Ternary { data: t },
                ..
            } => node.values.extend([t.then_expr.id(), t.else_expr.id()]),
            Expr {
                kind: ExprKind::Match { data: m },
                ..
            } => node
                .values
                .extend(m.arms.iter().filter_map(|arm| match &arm.body {
                    MatchBody::Expr(expr) => Some(expr.id()),
                    _ => None,
                })),
            Expr {
                kind: ExprKind::ArrayLiteral { elements },
                ..
            } if elements.is_empty() => {}
            _ => return,
        }
        node.values.retain(|id| {
            if let Some(child) = self.local.inferred_array_values.get_mut(id) {
                node.owns_literal |= child.owns_literal;
                node.depends_on_binding |= child.depends_on_binding;
                child.values.push(value.id());
                true
            } else {
                false
            }
        });
        // A type spelling alone is not provenance: only an empty literal,
        // pending binding or a value depending on such a node is inferable.
        if !node.owns_literal && node.bindings.is_empty() && node.values.is_empty() {
            return;
        }
        #[cfg(test)]
        REGISTERED_ARRAY_VALUES.with(|count| count.set(count.get() + 1));
        self.local.inferred_array_values.insert(value.id(), node);
    }

    /// Attach a declaration to the initializer/assignment's root. Its child
    /// edges already exist, so aliases and deeply nested values need no rescan.
    pub(super) fn record_empty_array_value(&mut self, declaration: Span, value: &Expr) {
        if let Some(node) = self.local.inferred_array_values.get_mut(&value.id())
            && let Some(binding) = self.local.inferred_arrays.get_mut(&declaration)
        {
            node.bindings.push(declaration);
            node.depends_on_binding = true;
            binding.uses.push(value.id());
            binding.owns_literal |= node.owns_literal;
        }
    }

    pub(super) fn finish_empty_array_bindings(&mut self, block: &Block) {
        for stmt in &block.stmts {
            let discarded = match stmt {
                Stmt::Expr(statement) => Some(&statement.expr),
                Stmt::Defer(deferred) => match &deferred.body {
                    DeferBody::Expr(expr) => Some(expr),
                    DeferBody::Block(_) => None,
                },
                _ => None,
            };
            if let Some(value) = discarded
                && self
                    .expr_types
                    .get(&value.id())
                    .is_some_and(super::check_lambda_match::has_array_placeholder)
            {
                self.push(Self::error_at(
                    ErrorCode::E1001,
                    "cannot infer discarded array element type; annotate the array",
                    value.span(), "array element type is still ambiguous",
                ).with_help("bind the value with a concrete array type or supply a typed use in this scope"));
            }
            if let Stmt::Let(binding) = stmt
                && let Some(pending) = self.local.inferred_arrays.get_mut(&binding.span)
                && pending.owns_literal
                && !pending.reported
            {
                pending.reported = true;
                self.push(Self::error_at(
                    ErrorCode::E1001,
                    "cannot infer array element type; annotate the binding",
                    binding.span,
                    "no use in this scope determines the element type",
                ).with_help(format!(
                    "add an element type, e.g. `let {}: Array<i64> = [];`, or supply a typed value through push, assignment, or a function argument",
                    binding.name,
                )));
            }
        }
    }

    pub(super) fn resolve_empty_array_binding(&mut self, name: &str, ty: &Type) -> bool {
        if self.local.inferred_arrays.is_empty() {
            return false;
        }
        let Type::Array(element) = ty else {
            return false;
        };
        let Some(info) = self.symbols.lookup_var(name) else {
            return false;
        };
        let declaration = info.declaration_span;
        if !self.local.inferred_arrays.contains_key(&declaration) {
            return false;
        }
        if matches!(**element, Type::Void | Type::Never)
            || Self::contains_error_type(ty)
            || super::check_lambda_match::has_array_placeholder(ty)
        {
            return false;
        }
        self.resolve_array_constraints(vec![declaration], Vec::new(), ty);
        true
    }

    pub(super) fn resolve_empty_array_value(&mut self, id: ExprId, ty: &Type) -> bool {
        if !self.local.inferred_array_values.contains_key(&id)
            || !matches!(ty, Type::Array(element) if !matches!(**element, Type::Void | Type::Never))
            || super::check_lambda_match::has_array_placeholder(ty)
            || Self::contains_error_type(ty)
        {
            return false;
        }
        self.resolve_array_constraints(Vec::new(), vec![id], ty);
        true
    }

    fn resolve_array_constraints(
        &mut self,
        declarations: Vec<Span>,
        values: Vec<ExprId>,
        ty: &Type,
    ) {
        let mut declarations = declarations;
        let mut values = values;
        let mut methods = Vec::new();
        while !declarations.is_empty() || !values.is_empty() {
            if let Some(declaration) = declarations.pop() {
                let Some(pending) = self.local.inferred_arrays.remove(&declaration) else {
                    continue;
                };
                self.symbols
                    .refine_local_type(pending.depth, &pending.name, declaration, ty);
                if let Some(index) = pending.declaration_index
                    && let Some(record) = self.analysis_symbols.declarations.get_mut(index)
                    && record.span == declaration
                {
                    record.ty = Some(ty.clone());
                }
                values.extend(pending.uses);
                continue;
            }
            let id = values
                .pop()
                .expect("the nonempty value worklist remains after declaration work");
            let Some(pending) = self.local.inferred_array_values.remove(&id) else {
                continue;
            };
            methods.extend(pending.methods);
            declarations.extend(pending.bindings);
            values.extend(pending.values);
            #[cfg(test)]
            {
                REFINED_USES.with(|count| count.set(count.get() + 1));
                super::check_lambda_match::EMPTY_ARRAY_REFINEMENTS
                    .with(|count| count.set(count.get() + 1));
            }
            self.expr_types.insert(id, ty.clone());
        }
        // These methods have no arguments or element-dependent return type.
        // Delay their effect edge as well as specialization until T is known.
        for call in methods {
            self.local.pending_array_methods.remove(&call.id);
            self.check_receiver_method_call(
                ty,
                Expr {
                    span: call.span,
                    id: call.id,
                    kind: &call.kind,
                },
            );
            self.record_resolved_call(&Expr {
                span: call.span,
                id: call.id,
                kind: ExprKind::MethodCall {
                    data: Box::new(call.kind),
                },
            });
        }
    }

    pub(super) fn infer_empty_array_method(
        &mut self,
        call: Expr<&MethodCallExpr>,
        receiver: &mut Type,
    ) -> Option<Type> {
        if !self
            .local
            .inferred_array_values
            .contains_key(&call.object.id())
        {
            return None;
        }
        if call.method.kind() == MethodName::Push && call.args.len() == 1 {
            let generation = self.error_generation;
            let element = self.check_expr(&call.args[0].expr);
            let element = self.array_element_storage_type(element);
            let ty = Type::Array(Box::new(element));
            self.resolve_empty_array_value(call.object.id(), &ty);
            if !self
                .local
                .inferred_array_values
                .contains_key(&call.object.id())
            {
                // The argument can fix the receiver before this push supplies
                // evidence. Its concrete type still constrains the argument.
                *receiver = self.expr_types[&call.object.id()].clone();
                self.local.inferred_array_calls.insert(call.id);
                return None;
            }
            if self.error_generation == generation {
                self.push(
                    Self::error_at(
                        ErrorCode::E1001,
                        "cannot infer array element type from this push argument",
                        call.args[0].span,
                        "a value with a known element type is required",
                    )
                    .with_help("annotate the array binding or supply a typed value"),
                );
            }
            return Some(Self::error_type());
        }
        if call.method.kind() == MethodName::Len && call.args.is_empty() && call.spawn.is_none() {
            // A detached literal has no binding through which a later use
            // could constrain it. Its len result cannot carry that constraint.
            if !self.local.inferred_array_values[&call.object.id()].depends_on_binding {
                self.require_array_element(&call.object);
                return Some(Self::error_type());
            }
            self.local.pending_array_methods.insert(call.id);
            self.local
                .inferred_array_values
                .get_mut(&call.object.id())
                .expect("the deferred array receiver was registered before method analysis")
                .methods
                // Specialization/effect recording only needs the already
                // checked receiver's identity and span. Do not clone its AST:
                // nested deferred calls could otherwise duplicate subtrees.
                .push(Expr {
                    id: call.id,
                    span: call.span,
                    kind: MethodCallExpr {
                        object: Expr {
                            kind: ExprKind::ArrayLiteral {
                                elements: Vec::new(),
                            },
                            span: call.object.span(),
                            id: call.object.id(),
                        },
                        method: call.method.clone(),
                        type_args: Vec::new(),
                        args: Vec::new(),
                        spawn: None,
                        chain_start: call.chain_start,
                    },
                });
            #[cfg(test)]
            DELAYED_ARRAY_METHODS.with(|count| count.set(count.get() + 1));
            return Some(Type::I64);
        }
        None
    }
}

/// Visit each type node at most once, including arrays inside enum payloads.
fn contains_array_placeholder(ty: &Type) -> bool {
    let mut pending = vec![ty];
    while let Some(ty) = pending.pop() {
        #[cfg(test)]
        STORAGE_TYPE_NODES.with(|count| count.set(count.get() + 1));
        match ty {
            Type::Array(element) if **element == Type::Void => return true,
            Type::Array(element) | Type::FixedArray(element, _) | Type::Reference(element, _) => {
                pending.push(element)
            }
            Type::Generic(_, args) => pending.extend(args),
            Type::Fn(params, result, _) | Type::Closure(params, result, _) => {
                pending.extend(params);
                pending.push(result);
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_array_storage_type_scan_is_linear() {
        for n in [8, 32, 128, 512] {
            for ambiguous in [false, true] {
                let element = if ambiguous { Type::Void } else { Type::I64 };
                let mut deep = Type::Array(Box::new(element.clone()));
                for _ in 0..n {
                    deep = Type::Generic("Wrapper".into(), vec![deep]);
                }
                let mut args = vec![Type::Array(Box::new(Type::I64)); n];
                args[0] = Type::Array(Box::new(element));
                let wide = Type::Generic("Tuple".into(), args);
                for (shape, ty, expected) in [
                    ("deep", deep, n + 2 - usize::from(ambiguous)),
                    ("wide", wide, 2 * n + 1 - usize::from(ambiguous)),
                ] {
                    STORAGE_TYPE_NODES.with(|count| count.set(0));
                    assert_eq!(contains_array_placeholder(&ty), ambiguous);
                    let visited = STORAGE_TYPE_NODES.with(|count| count.get());
                    assert_eq!(visited, expected);
                    eprintln!(
                        "array storage scan shape={shape} ambiguous={ambiguous} n={n} nodes={visited}"
                    );
                }
            }
        }
    }
}
