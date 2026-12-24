//! Methods with their own type parameters (`fn map<U>(self, f: fn(T) -> U)`).
//!
//! A generic method is a template, exactly like a generic top-level function:
//! its body is checked once abstractly with its parameters opaque, and every
//! call binds the parameters (explicitly or by inference) and requests one
//! concrete copy per (owner class, method, type arguments). The copy is an
//! ordinary method of its owner with a mangled name, so it is statically
//! dispatched; generic methods are final and never take a vtable slot.
use super::*;

/// Saved scope of [`TypeChecker::enter_method_type_params`].
pub(super) struct MethodParamScope {
    declared: body::DeclaredTypeParams,
    method: Vec<String>,
}

/// Saved scope of [`TypeChecker::enter_method_template`].
pub(super) struct MethodTemplateScope {
    abstract_check: bool,
    names: HashSet<String>,
    declared: body::DeclaredTypeParams,
    parameter_bounds: HashMap<String, Vec<Type>>,
}

pub(super) fn mentions_params(ty: &Type, params: &[String]) -> bool {
    let mut found = false;
    ty.map_names(|name| {
        found |= params.contains(name);
        name.clone()
    });
    found
}

#[willow_continuations::checker]
impl TypeChecker {
    /// Bring a generic method's own parameters into scope over the enclosing
    /// declaration's, for normalizing its signature or checking its body.
    pub(super) fn enter_method_type_params(&mut self, params: &[String]) -> MethodParamScope {
        let declared = self
            .local
            .declared_type_params
            .iter()
            .chain(params)
            .cloned()
            .collect();
        let declared = self.enter_type_parameters(declared);
        let mut method = self.generics.method_params.clone();
        method.extend(params.iter().cloned());
        let method = std::mem::replace(&mut self.generics.method_params, method);
        MethodParamScope { declared, method }
    }

    pub(super) fn leave_method_type_params(&mut self, scope: MethodParamScope) {
        self.local.declared_type_params = scope.declared;
        self.generics.method_params = scope.method;
    }
}

#[willow_continuations::checker]
impl TypeChecker {
    /// Check a generic method's body once with its own parameters opaque, on
    /// top of the enclosing class's (opaque too when the class is generic).
    /// Concrete copies are checked again per call through the instance queue.
    pub(super) fn check_generic_method_template(
        &mut self,
        m: &MethodDecl,
        class: &ClassDecl,
        receiver: &Type,
    ) {
        if let Some(attribute) = m
            .effect_contracts
            .iter()
            .find(|a| a.kind == EffectContractKind::Verified)
        {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E2631,
                    "UNKNOWN: @verified requires a concrete method",
                )
                .with_label(Label::primary(
                    attribute.span,
                    "generic verification is unsupported",
                )),
            );
        }
        self.report_shadowing_method_type_params(&m.name, &m.type_params, m.span);
        let scope = self.enter_method_template(&m.type_params, &m.bounds);
        self.check_method(m, class, receiver);
        self.leave_method_template(scope);
    }

    /// A method type parameter may not shadow the method or a module type,
    /// as for generic functions and classes.
    pub(super) fn report_shadowing_method_type_params(
        &mut self,
        method: &str,
        type_params: &[String],
        span: Span,
    ) {
        for name in type_params {
            if name == method
                || self.symbols.lookup_class(name).is_some()
                || self.symbols.lookup_enum(name).is_some()
                || self.symbols.lookup_interface(name).is_some()
                || self.generics.classes.contains_key(name)
            {
                self.generic_error(
                    span,
                    format!("type parameter `{name}` shadows an existing type or declaration"),
                );
            }
        }
    }

    /// Enter the abstract check of a generic method's body: its parameters
    /// opaque template parameters with their bounds, on top of the
    /// enclosing declaration's.
    pub(super) fn enter_method_template(
        &mut self,
        type_params: &[String],
        bounds: &[crate::parser::ast::TypeBound],
    ) -> MethodTemplateScope {
        let abstract_check = std::mem::replace(&mut self.generics.abstract_check, true);
        let names = self.generics.parameter_names.clone();
        self.generics
            .parameter_names
            .extend(type_params.iter().cloned());
        // Opaque here, so a generic class applied to them is instantiated
        // symbolically like in any template body.
        let declared = self
            .local
            .declared_type_params
            .iter()
            .chain(type_params)
            .cloned()
            .collect();
        let declared = self.enter_type_parameters(declared);
        let own = self.validate_declared_bounds(bounds);
        let parameter_bounds = self.generics.parameter_bounds.clone();
        for (name, bounds) in own {
            self.generics
                .parameter_bounds
                .entry(name)
                .or_default()
                .extend(bounds);
        }
        MethodTemplateScope {
            abstract_check,
            names,
            declared,
            parameter_bounds,
        }
    }

    pub(super) fn leave_method_template(&mut self, scope: MethodTemplateScope) {
        self.generics.parameter_bounds = scope.parameter_bounds;
        self.local.declared_type_params = scope.declared;
        self.generics.parameter_names = scope.names;
        self.generics.abstract_check = scope.abstract_check;
    }
}
