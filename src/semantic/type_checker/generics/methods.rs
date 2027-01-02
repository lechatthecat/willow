//! Calls of generic methods: bind the method's own type parameters through
//! the generic-function call core and request one concrete copy per
//! (owner class, method, type arguments).
use super::calls::{GenericCallSite, GenericSignatureCall};
use super::*;
use crate::semantic::symbols::TypeParamBounds;

/// One call of a generic method, after its owner was resolved.
pub(in crate::semantic::type_checker) struct GenericMethodCall<'a> {
    /// Registered name of the class that declares the method.
    pub owner: &'a str,
    pub method: &'a str,
    pub type_params: &'a [String],
    pub bounds: &'a TypeParamBounds,
    pub param_infos: &'a [ParamInfo],
    pub return_type: &'a Type,
    pub type_args: &'a [Type],
    pub args: &'a [CallArg],
    pub id: ExprId,
    pub span: Span,
    pub context: CallContext<'a>,
}

impl<'a> GenericMethodCall<'a> {
    pub(in crate::semantic::type_checker) fn class(
        owner: &'a str,
        method: &'a str,
        info: &'a MethodInfo,
        site: (&'a [Type], &'a [CallArg], ExprId, Span),
    ) -> Self {
        let (type_args, args, id, span) = site;
        Self {
            owner,
            method,
            type_params: &info.type_params,
            bounds: &info.bounds,
            param_infos: &info.param_infos,
            return_type: &info.return_type,
            type_args,
            args,
            id,
            span,
            context: CallContext {
                expected: None,
                checked: false,
            },
        }
    }
}

/// Prefix of a [`Generics::calls`] target that renames only the method of a
/// method or static call; the receiver or class spelling stays as written.
pub(in crate::semantic::type_checker) const METHOD_RENAME: char = '.';

#[willow_continuations::checker]
impl TypeChecker {
    /// `m<A, B>(...)` on a method that declares no type parameters.
    pub(in crate::semantic::type_checker) fn reject_method_type_args(
        &mut self,
        method: &str,
        type_args: &[Type],
        span: Span,
    ) -> bool {
        if type_args.is_empty() {
            return false;
        }
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0201,
                format!("method `{method}` does not accept type arguments"),
            )
            .with_label(Label::primary(span, "type arguments supplied here")),
        );
        true
    }

    /// Check the arguments of a generic method call and bind its type
    /// parameters; return the substituted result and the bindings.
    fn bind_generic_method_call(
        &mut self,
        call: &GenericMethodCall<'_>,
    ) -> Option<(Type, HashMap<String, Type>)> {
        if !call.type_args.is_empty() && call.type_args.len() != call.type_params.len() {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "method `{}` takes {} type argument(s) but {} were supplied",
                        call.method,
                        call.type_params.len(),
                        call.type_args.len()
                    ),
                )
                .with_label(Label::primary(call.span, "wrong number of type arguments")),
            );
            return None;
        }
        // The method's checked signature, as a function of its value
        // parameters, drives the same inference as a generic function.
        let signature = FunctionDecl {
            requires: Vec::new(),
            ensures: Vec::new(),
            effect_contracts: Vec::new(),
            type_params: call.type_params.to_vec(),
            bounds: Vec::new(),
            rust_bridge: None,
            name: call.method.to_string(),
            modifiers: Modifiers::PUBLIC,
            params: call
                .param_infos
                .iter()
                .enumerate()
                .map(|(index, param)| Param {
                    name: format!("arg{index}"),
                    ty: param.ty.clone(),
                    mode: param.mode.clone(),
                    sending: param.sending,
                    span: param.span,
                    type_span: param.type_span,
                })
                .collect(),
            return_type: call.return_type.clone(),
            return_type_span: None,
            body: Block {
                id: BodyId::fresh(),
                stmts: Vec::new(),
                span: call.span,
            },
            span: call.span,
            constant: None,
        };
        let callee = format!("{}.{}", call.owner, call.method);
        let (result, bindings) = match self.check_generic_signature_call(
            &signature,
            GenericCallSite {
                callee: &callee,
                type_args: call.type_args,
                call_args: call.args,
                span: call.span,
                context: call.context,
            },
            call.id,
        ) {
            GenericSignatureCall::Cached(ty) => return Some((ty, HashMap::new())),
            GenericSignatureCall::Failed => return None,
            GenericSignatureCall::Bound {
                result, bindings, ..
            } => (result, bindings),
        };
        if !call.bounds.is_empty()
            && !self.check_type_argument_bounds(
                &format!("method `{}`", call.method),
                call.bounds,
                &bindings,
                call.span,
            )
        {
            return None;
        }
        Some((result, bindings))
    }

    /// A call of a generic method on an interface-bounded parameter: only
    /// checked abstractly, since a bound-only interface has no values.
    pub(in crate::semantic::type_checker) fn check_generic_interface_method_call(
        &mut self,
        call: GenericMethodCall<'_>,
    ) -> Type {
        self.bind_generic_method_call(&call)
            .map_or_else(Self::error_type, |(result, _)| result)
    }

    /// A call of a generic method of a class: bind its parameters and, in a
    /// concrete body, request the copy and record the call's rename.
    pub(in crate::semantic::type_checker) fn check_generic_class_method_call(
        &mut self,
        call: GenericMethodCall<'_>,
    ) -> Type {
        let Some((result, bindings)) = self.bind_generic_method_call(&call) else {
            return Self::error_type();
        };
        if self.generics.abstract_check || bindings.is_empty() {
            return result;
        }
        let args: Vec<_> = call
            .type_params
            .iter()
            .map(|p| bindings[p].clone())
            .collect();
        if !self.check_instantiation_size(&args, call.span) {
            return Self::error_type();
        }
        let Some(info) = self.symbols.lookup_class(call.owner) else {
            return result;
        };
        let local = QualifiedName::new(&info.name).last_segment().to_string();
        let file = info.declaration_span.file_id;
        let identity_args: Vec<_> = args
            .iter()
            .map(|ty| ty.map_names(|n| self.generic_type_identity(n)))
            .collect();
        let key = (
            3,
            QualifiedName::join(format!("{}:{local}", file.0), call.method),
            identity_args.clone(),
        );
        let name = if let Some(name) = self.generics.instances.get(&key) {
            name.clone()
        } else {
            let name = interaction_symbol(
                call.method,
                &identity_args,
                self.symbols.interactions_enabled,
            );
            if let Some(template) = info.methods.get(call.method) {
                let copy = Self::generic_method_copy_info(template, &bindings);
                // Equal method arguments give equal copy names on every
                // owner instance, so the owner is part of the key.
                self.generics.method_copies.insert(
                    format!("{}:{local}.{name}", file.0),
                    (file, local.clone(), name.clone(), copy),
                );
            }
            self.record_runtime_instance_name(&name, call.method, &args);
            self.generics.instances.insert(key.clone(), name.clone());
            let Some(fresh) = self.reserve_instantiation(&key, call.span) else {
                return Self::error_type();
            };
            if fresh {
                self.request_generic_method_copy(file, &local, call.method, &name, &bindings);
            }
            name
        };
        self.generics
            .calls
            .insert(call.id, format!("{METHOD_RENAME}{name}"));
        result
    }

    /// The signature of a concrete copy of `template` under `bindings`.
    fn generic_method_copy_info(
        template: &MethodInfo,
        bindings: &HashMap<String, Type>,
    ) -> MethodInfo {
        // Both the template signature and the bindings are already resolved
        // identities, so substitution alone gives the copy's signature.
        let mut copy = template.clone();
        let subst = |ty: &Type| crate::semantic::generic_inference::substitute(ty, bindings);
        copy.params = copy.params.iter().map(subst).collect();
        for param in &mut copy.param_infos {
            param.ty = subst(&param.ty);
        }
        copy.return_type = subst(&copy.return_type);
        copy.type_params.clear();
        copy.bounds.clear();
        copy
    }

    /// Queue the concrete copy `name` of `owner.method` under `bindings`,
    /// checked as a method of the owner's shell like a requested method body.
    fn request_generic_method_copy(
        &mut self,
        file: crate::diagnostics::FileId,
        local: &str,
        method: &str,
        name: &str,
        bindings: &HashMap<String, Type>,
    ) {
        let deferred = self
            .generics
            .registry
            .borrow()
            .deferred_classes
            .get(&(file, local.to_string()))
            .cloned();
        let Some(deferred) = deferred else {
            return;
        };
        let template = self
            .generics
            .registry
            .borrow()
            .method_templates
            .get(&(file, deferred.template.clone(), method.to_string()))
            .cloned();
        let Some(template) = template else {
            return;
        };
        #[cfg(test)]
        {
            self.generics.registry.borrow_mut().function_specializations += 1;
        }
        let (method_bindings, classes) = self.instantiation_bindings(template.span, bindings);
        let mut all = deferred.bindings.clone();
        all.extend(method_bindings);
        let mut class = deferred.shell.clone();
        let mut copy = (*template).clone();
        copy.name = name.to_string();
        copy.type_params.clear();
        copy.bounds.clear();
        copy.constraint = None;
        class.methods.push(copy);
        let mut item = Item::Class(class);
        let mut ids = FreshIds::default();
        visit_item(
            &mut item,
            &mut |ty| crate::semantic::generic_inference::substitute(ty, &all),
            &mut |_| {},
            true,
            true,
            Some((&deferred.template, local)),
            &mut ids,
        );
        ids.record_bodies(&mut self.generics.registry.borrow_mut().origins);
        if let Some(index) = &mut self.generics.registry.borrow_mut().retained_bindings
            && let Item::Class(instance) = &item
        {
            index.insert(instance.methods[0].body.id, all);
        }
        self.generics.pending.push_back(Instantiation {
            item,
            classes,
            kind: InstanceKind::GenericMethod,
        });
    }
}
