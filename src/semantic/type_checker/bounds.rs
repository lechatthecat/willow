//! Interface bounds on declaration type parameters.
//!
//! `fn max<T: Comparable<T>>(a: T, b: T) -> T` is checked twice, like every
//! generic declaration: once abstractly, where `T` is opaque and only the
//! methods its bounds declare are callable on it, and once per concrete
//! instantiation. Each use site's type arguments must satisfy every bound.
//! Instances are monomorphized, so a call through a bound is an ordinary
//! call on the concrete type: bounds introduce no boxing or interface vtable;
//! open class methods retain their ordinary virtual dispatch.
//!
//! A class or interface satisfies a bound nominally (`implements`, an
//! inherited `implements`, or `extends`). A builtin scalar or `String`
//! satisfies it structurally: every method of the bound, with `Self` and the
//! bound's arguments substituted, must exist as a builtin method with the same
//! parameter and result types. The prelude's `Comparable<T>` and `Display` are
//! met that way by `compare_to` and `to_string`. `Send` and `Sync` keep their
//! inferred marker meaning.

use super::*;
use crate::semantic::intrinsics::{Lookup, MethodName};
use crate::semantic::symbols::{InterfaceInfo, TypeParamBounds};

/// The interface a method call on a bounded type parameter resolves to.
pub(super) enum BoundMethod {
    /// The one bound (or a bound's super-interface) declaring the method,
    /// instantiated with the parameter as `Self`.
    Found(String, Box<crate::semantic::symbols::InterfaceMethodInfo>),
    /// Several distinct bounds declare the method.
    Ambiguous(Vec<String>),
    /// No bound declares it.
    Missing,
}

#[cfg(test)]
thread_local! {
    pub(super) static BOUND_LOOKUP_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// Why a type argument does not satisfy one bound.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Unsatisfied {
    /// Required methods the argument lacks (`fn compare_to(self, other: T) -> i64`).
    missing: Vec<String>,
    help: String,
}

/// The environment is part of an obligation: a parameter name alone is not
/// evidence that two enclosing declarations make the same promise.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct BoundObligationKey {
    argument: Type,
    required: Type,
    parameter_bounds: Vec<(String, Vec<Type>)>,
    parameter_names: Vec<String>,
    declared_type_params: Vec<String>,
    self_interface: Option<Type>,
    abstract_check: bool,
}

#[cfg(test)]
thread_local! {
    pub(super) static BOUND_OBLIGATION_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn bound_head(ty: &Type) -> Option<(&str, &[Type])> {
    match ty {
        Type::Named(name) => Some((name, &[])),
        Type::Generic(name, args) => Some((name, args)),
        _ => None,
    }
}

fn is_builtin_value_type(ty: &Type) -> bool {
    matches!(
        ty,
        Type::I8
            | Type::I16
            | Type::I32
            | Type::I64
            | Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::Char
            | Type::F64
            | Type::Bool
            | Type::String
    )
}

#[willow_continuations::checker]
impl TypeChecker {
    /// Normalize written bounds in the current scope. The caller has entered
    /// the declaration's type parameters, so `T` in `Comparable<T>` stays the
    /// parameter.
    pub(super) fn normalize_bounds(&mut self, bounds: &[TypeBound]) -> TypeParamBounds {
        let mut normalized = Vec::with_capacity(bounds.len());
        for bound in bounds {
            let mut interfaces = Vec::with_capacity(bound.interfaces.len());
            for ty in &bound.interfaces {
                interfaces.push(self.normalize_type(ty, bound.span));
            }
            normalized.push((bound.parameter.clone(), interfaces));
        }
        normalized
    }

    /// Normalize a local template's bounds with its parameters in scope.
    pub(super) fn template_bounds(
        &mut self,
        type_params: &[String],
        bounds: &[TypeBound],
    ) -> TypeParamBounds {
        let outer = self.enter_type_parameters(type_params.iter().cloned().collect());
        let normalized = self.normalize_bounds(bounds);
        self.local.declared_type_params = outer;
        normalized
    }

    /// Judge a declaration's own bounds: each must name an interface with the
    /// right number of type arguments. The caller has entered the
    /// declaration's type parameters. Returns the parameter -> bounds map an
    /// abstract check resolves method calls against.
    pub(super) fn validate_declared_bounds(
        &mut self,
        bounds: &[TypeBound],
    ) -> HashMap<String, Vec<Type>> {
        let mut map: HashMap<String, Vec<Type>> = HashMap::new();
        let mut written = Vec::new();
        for bound in bounds {
            let entry = map.entry(bound.parameter.clone()).or_default();
            for ty in &bound.interfaces {
                let ty = self.normalize_type(ty, bound.span);
                if Self::contains_error_type(&ty) {
                    continue;
                }
                let interface = bound_head(&ty)
                    .is_some_and(|(name, _)| self.symbols.lookup_interface(name).is_some());
                if interface {
                    entry.push(ty.clone());
                }
                written.push((bound, ty, interface));
            }
        }
        // A bound may itself mention bounded parameters
        // (`<T: Show, U: Pair<T>>` with `interface Pair<X: Show>`).
        let outer = std::mem::replace(&mut self.generics.parameter_bounds, map.clone());
        for (bound, ty, interface) in written {
            if interface {
                self.validate_bound_head(&ty, bound.span);
                continue;
            }
            let kind = match &ty {
                Type::Named(name) | Type::Generic(name, _)
                    if self.symbols.lookup_class(name).is_some()
                        || self.generics.classes.contains_key(name) =>
                {
                    "class"
                }
                Type::Named(name) | Type::Generic(name, _)
                    if self.symbols.lookup_enum(name).is_some() =>
                {
                    "enum"
                }
                Type::Named(name) if self.local.declared_type_params.contains(name) => {
                    "type parameter"
                }
                Type::Named(name) if B::from_name(name).is_none() => {
                    // An unknown name answers with the ordinary
                    // "cannot find type" diagnostic.
                    self.validate_type(&ty, bound.span);
                    continue;
                }
                _ => "type",
            };
            let shown = self.diagnostic_type_name(&ty);
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "bound `{}: {shown}` must name an interface, but `{shown}` is a {kind}",
                        bound.parameter
                    ),
                )
                .with_label(Label::primary(bound.span, "not an interface"))
                .with_help(
                    "a type parameter bound lists interfaces, as in `<T: Comparable<T> + Display>`; take a class or enum as an ordinary parameter type instead",
                ),
            );
        }
        self.generics.parameter_bounds = outer;
        map
    }

    /// Validate an interface bound `ty`: the head as an interface (a
    /// bound-only one is allowed here), its type arguments as value types.
    fn validate_bound_head(&mut self, ty: &Type, span: Span) {
        match ty {
            Type::Generic(name, args) => {
                self.check_type_argument_count(name, args.len(), span);
                self.check_declared_type_bounds(name, args, span);
                self.check_type_visibility(name, span);
                for arg in args {
                    self.validate_type(arg, span);
                }
            }
            Type::Named(name) => {
                self.check_type_argument_count(name, 0, span);
                self.check_type_visibility(name, span);
            }
            _ => self.validate_type(ty, span),
        }
    }

    /// The bound interface that declares `method` for type parameter
    /// `parameter` of the template under abstract check.
    pub(super) fn bounded_parameter_method(&self, parameter: &str, method: &str) -> BoundMethod {
        let Some(bounds) = self.generics.parameter_bounds.get(parameter) else {
            return BoundMethod::Missing;
        };
        let receiver = Type::Named(parameter.to_string());
        // Desugaring copies inherited methods into every sub-interface, so
        // one declaration can be reached through several bounds
        // (`<T: Titled + Named>` with `Titled extends Named`). Owners are
        // grouped by the declaration and its instantiated signature; only
        // distinct declarations make a call ambiguous.
        let mut found = None;
        let mut origins = HashSet::new();
        let mut owners: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        let mut stack: Vec<(String, Vec<Type>)> = bounds
            .iter()
            .rev()
            .filter_map(|ty| bound_head(ty).map(|(name, args)| (name.to_string(), args.to_vec())))
            .collect();
        while let Some((name, args)) = stack.pop() {
            let Some(info) = self.symbols.lookup_interface(&name) else {
                continue;
            };
            if !seen.insert((info.name.clone(), args.clone())) {
                continue;
            }
            #[cfg(test)]
            BOUND_LOOKUP_WORK.with(|work| {
                let (nodes, signatures) = work.get();
                work.set((nodes + 1, signatures));
            });
            if info.methods.get(method).is_some_and(|m| !m.is_static) {
                #[cfg(test)]
                BOUND_LOOKUP_WORK.with(|work| {
                    let (nodes, signatures) = work.get();
                    work.set((nodes, signatures + 1));
                });
                let mut bindings: HashMap<String, Type> = info
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect();
                bindings.insert("Self".to_string(), receiver.clone());
                let declared = Self::substitute_interface_method(&info.methods[method], &bindings);
                let origin = (
                    declared.declaration_span,
                    declared.params.clone(),
                    declared.return_type.clone(),
                    declared
                        .param_infos
                        .iter()
                        .map(|p| {
                            (
                                match p.mode {
                                    ParamMode::Value => 0u8,
                                    ParamMode::Reference { mutable: false, .. } => 1,
                                    ParamMode::Reference { mutable: true, .. } => 2,
                                },
                                p.sending,
                            )
                        })
                        .collect::<Vec<_>>(),
                    declared.type_params.clone(),
                    declared.bounds.clone(),
                );
                if !origins.insert(origin) {
                    continue;
                }
                owners.push(if args.is_empty() {
                    info.name.clone()
                } else {
                    self.diagnostic_type_name(&Type::Generic(info.name.clone(), args.clone()))
                });
                if found.is_none() {
                    found = Some((info.name.clone(), declared));
                }
                continue;
            }
            // `extends` names no type arguments.
            for parent in info.extends.iter().rev() {
                stack.push((parent.clone(), Vec::new()));
            }
        }
        match found {
            _ if owners.len() > 1 => BoundMethod::Ambiguous(owners),
            Some((owner, method)) => BoundMethod::Found(owner, Box::new(method)),
            None => BoundMethod::Missing,
        }
    }

    /// Check every bound of a generic declaration against the type arguments
    /// of one use. `bounds` are normalized and still mention the declaration's
    /// parameters; `bindings` maps each parameter to its argument. Returns
    /// whether every bound holds; the caller then skips instantiation, so an
    /// unsatisfied bound is reported once, at the use. A use inside a
    /// template is judged by the abstract check from the template's own
    /// bounds; its instances reuse that outcome at the same span, because an
    /// imported template's instance body sees its arguments as nominal
    /// aliases whose conformance keeps the consumer's spellings.
    pub(super) fn check_type_argument_bounds(
        &mut self,
        owner: &str,
        bounds: &TypeParamBounds,
        bindings: &HashMap<String, Type>,
        span: Span,
    ) -> bool {
        if !self.generics.abstract_check && self.generics.abstract_bound_sites.contains(&span) {
            return !self.generics.rejected_bound_sites.contains(&span);
        }
        let satisfied = self.check_bounds_at(owner, bounds, bindings, span);
        if self.generics.abstract_check {
            self.generics.abstract_bound_sites.insert(span);
            if !satisfied {
                self.generics.rejected_bound_sites.insert(span);
            }
        }
        satisfied
    }

    fn check_bounds_at(
        &mut self,
        owner: &str,
        bounds: &TypeParamBounds,
        bindings: &HashMap<String, Type>,
        span: Span,
    ) -> bool {
        let mut satisfied = true;
        for (parameter, interfaces) in bounds {
            let Some(argument) = bindings.get(parameter) else {
                continue;
            };
            // Unresolved payload-free variants (`Wrap::Empty`) get their
            // argument from the expected type, which is checked where written.
            if Self::contains_error_type(argument)
                || matches!(argument, Type::Void)
                || crate::semantic::generic_inference::has_enum_hole(argument)
            {
                continue;
            }
            // Inference binds a generic class argument in its logical form
            // (`G<bool>`); conformance is declared on the registered
            // instance, which normalization answers from the instance cache.
            let instance;
            let argument = if let Type::Generic(head, _) = argument
                && self.generics.classes.contains_key(head)
            {
                instance = self.normalize_type(argument, span);
                &instance
            } else {
                argument
            };
            for bound in interfaces {
                let required = crate::semantic::symbols::substitute_type(bound, bindings);
                let Some(failure) = self.bound_unsatisfied(argument, &required) else {
                    continue;
                };
                let argument_name = self.diagnostic_type_name(argument);
                let required_name = self.diagnostic_type_name(&required);
                let written = self.diagnostic_type_name(bound);
                let mut diagnostic = Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "`{argument_name}` does not implement `{required_name}`, required by bound `{parameter}: {written}` of {owner}"
                    ),
                )
                .with_label(Label::primary(
                    span,
                    format!("type argument `{argument_name}` for `{parameter}`"),
                ));
                for missing in &failure.missing {
                    diagnostic = diagnostic.with_note(format!(
                        "`{argument_name}` has no method `{missing}` required by `{required_name}`"
                    ));
                }
                self.push(diagnostic.with_help(failure.help));
                satisfied = false;
            }
        }
        satisfied
    }

    /// Bounds of a written generic enum or interface type (`Wrap<i64>`).
    /// Generic classes are judged when they are instantiated.
    pub(super) fn check_declared_type_bounds(&mut self, name: &str, args: &[Type], span: Span) {
        let declared = if let Some(info) = self.symbols.lookup_enum(name) {
            ("enum", &info.type_params, &info.bounds)
        } else if let Some(info) = self.symbols.lookup_interface(name) {
            ("interface", &info.type_params, &info.bounds)
        } else {
            return;
        };
        let (kind, type_params, bounds) = declared;
        if bounds.is_empty() || type_params.len() != args.len() {
            return;
        }
        let bindings: HashMap<String, Type> = type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect();
        let bounds = bounds.clone();
        self.check_type_argument_bounds(&format!("{kind} `{name}`"), &bounds, &bindings, span);
    }

    /// The prelude's inferred `Send` / `Sync` markers.
    fn is_marker(info: &InterfaceInfo) -> bool {
        info.module_path.is_none()
            && info.methods.is_empty()
            && matches!(info.name.as_str(), "Send" | "Sync")
    }

    fn marker_satisfied(&self, info: &InterfaceInfo, argument: &Type) -> bool {
        if info.name == "Send" {
            self.is_send(argument)
        } else {
            self.is_sync(argument)
        }
    }

    /// `None` when `argument` satisfies `required`; otherwise what is missing.
    fn bound_unsatisfied(&mut self, argument: &Type, required: &Type) -> Option<Unsatisfied> {
        let (name, _) = bound_head(required)?;
        let info = self.symbols.lookup_interface(name)?;
        // Marker evidence can change with field/capture analysis inside a body.
        // Its existing structural walk owns that lifecycle, not this memo.
        if Self::is_marker(info) || !self.invalid_type_names.borrow().is_empty() {
            return self.bound_unsatisfied_uncached(argument, required);
        }
        self.ensure_bound_obligation_scope();
        let mut parameter_bounds: Vec<_> = self
            .generics
            .parameter_bounds
            .iter()
            .map(|(name, bounds)| (name.clone(), bounds.clone()))
            .collect();
        parameter_bounds.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut parameter_names: Vec<_> = self.generics.parameter_names.iter().cloned().collect();
        parameter_names.sort_unstable();
        let mut declared_type_params: Vec<_> =
            self.local.declared_type_params.iter().cloned().collect();
        declared_type_params.sort_unstable();
        let key = BoundObligationKey {
            argument: argument.clone(),
            required: required.clone(),
            parameter_bounds,
            parameter_names,
            declared_type_params,
            self_interface: self.local.self_interface.clone(),
            abstract_check: self.generics.abstract_check,
        };
        if let Some(result) = self.bound_obligations.get(&key) {
            return result.clone();
        }
        let result = self.bound_unsatisfied_uncached(argument, required);
        self.bound_obligations.insert(key, result.clone());
        result
    }

    fn bound_unsatisfied_uncached(&self, argument: &Type, required: &Type) -> Option<Unsatisfied> {
        #[cfg(test)]
        BOUND_OBLIGATION_WORK.with(|work| work.set(work.get() + 1));
        let (name, args) = bound_head(required)?;
        let info = self.symbols.lookup_interface(name)?;
        let required_name = self.diagnostic_type_name(required);
        if self.same_type_identity(required, argument) {
            return None;
        }
        if let Type::Named(parameter) = argument
            && !self.generics.parameter_names.contains(parameter)
            && self.local.declared_type_params.contains(parameter)
        {
            // A declaration's own signature outside its abstract check
            // (registration, header validation): each concrete use is judged.
            return None;
        }
        if let Type::Named(parameter) = argument
            && self.generics.parameter_names.contains(parameter)
        {
            // An enclosing template's parameter satisfies exactly what its own
            // bounds (or their super-interfaces) promise; the marker walk
            // reads the same bounds.
            let satisfied = if Self::is_marker(info) {
                self.marker_satisfied(info, argument)
            } else {
                self.generics
                    .parameter_bounds
                    .get(parameter)
                    .is_some_and(|own| {
                        own.iter().any(|bound| {
                            self.same_type_identity(bound, required)
                                || (args.is_empty()
                                    && bound_head(bound).is_some_and(|(child, _)| {
                                        self.interface_extends(child, name)
                                    }))
                        })
                    })
            };
            return (!satisfied).then(|| Unsatisfied {
                missing: Vec::new(),
                help: format!(
                    "add the bound to the enclosing declaration's type parameter, as in `<{parameter}: {required_name}>`"
                ),
            });
        }
        // The prelude markers are inferred, never implemented.
        if Self::is_marker(info) {
            return (!self.marker_satisfied(info, argument)).then(|| Unsatisfied {
                missing: Vec::new(),
                help: format!(
                    "`{required_name}` is inferred from the type's contents; see the Send/Sync rules for which values qualify"
                ),
            });
        }
        if is_builtin_value_type(argument) {
            let instantiated = Self::instantiate_interface(info, args, argument);
            let missing = self.builtin_missing_methods(argument, &instantiated);
            return (!missing.is_empty()).then(|| Unsatisfied {
                missing,
                help: format!(
                    "a builtin type satisfies an interface only when it has every method with the same signature; wrap the value in a class that implements `{required_name}`"
                ),
            });
        }
        if self.is_subtype(argument, required) {
            return None;
        }
        let instantiated = Self::instantiate_interface(info, args, argument);
        let missing = instantiated
            .method_order
            .iter()
            .filter(|method| !self.type_declares_method(argument, method))
            .filter_map(|method| {
                instantiated
                    .methods
                    .get(method.as_str())
                    .map(|m| self.required_method_text(m))
            })
            .collect();
        let argument_name = self.diagnostic_type_name(argument);
        let is_class = matches!(argument, Type::Named(n) if self.symbols.lookup_class(n).is_some());
        Some(Unsatisfied {
            missing,
            help: if is_class {
                format!(
                    "interfaces are implemented by declaration: write `class {argument_name} implements {required_name}` and define its methods"
                )
            } else {
                format!("use a class that declares `implements {required_name}`")
            },
        })
    }

    /// Required methods a builtin scalar or `String` does not provide with
    /// exactly the bound's signature.
    fn builtin_missing_methods(&self, argument: &Type, interface: &InterfaceInfo) -> Vec<String> {
        let mut missing = Vec::new();
        for name in interface.method_order.iter() {
            let Some(required) = interface.methods.get(name.as_str()) else {
                continue;
            };
            let by_value = required
                .param_infos
                .iter()
                .all(|param| matches!(param.mode, ParamMode::Value));
            let provided = !required.is_static
                && required.type_params.is_empty()
                && by_value
                && match MethodName::classify(name).lookup::<String>(argument) {
                    Lookup::Intrinsic(sig) => {
                        let params = sig.intrinsic.primitive_parameters(argument);
                        sig.arity == required.params.len()
                            && params.len() == required.params.len()
                            && params
                                .iter()
                                .zip(&required.params)
                                .all(|(have, want)| self.same_type_identity(want, have))
                            && self.same_type_identity(
                                &required.return_type,
                                &sig.return_type(|_| None),
                            )
                    }
                    _ => false,
                };
            if !provided {
                missing.push(self.required_method_text(required));
            }
        }
        missing
    }

    fn required_method_text(
        &self,
        method: &crate::semantic::symbols::InterfaceMethodInfo,
    ) -> String {
        let params = method
            .params
            .iter()
            .map(|ty| self.diagnostic_type_name(ty))
            .collect::<Vec<_>>();
        let receiver = if method.is_static {
            None
        } else {
            Some("self".to_string())
        };
        let params = receiver
            .into_iter()
            .chain(params)
            .collect::<Vec<_>>()
            .join(", ");
        let result = match &method.return_type {
            Type::Void => String::new(),
            ty => format!(" -> {}", self.diagnostic_type_name(ty)),
        };
        format!("fn {}({params}){result}", method.name)
    }
}
