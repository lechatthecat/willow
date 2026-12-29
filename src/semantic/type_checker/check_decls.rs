use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::ExprKind;
use crate::parser::ast::*;
use crate::qualified_name::QualifiedName;
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;
use crate::semantic::symbols::*;
use std::collections::HashSet;

use super::*;

#[cfg(test)]
thread_local! {
    pub(super) static DEFAULT_BODY_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[willow_continuations::checker]
impl TypeChecker {
    /// Validate an enum's payload types once every declaration is registered: `enum Box {
    /// Value(Option<i64, i64>) }` and
    /// `enum Box { Value(Bogus) }` are errors of the payload, and the
    /// declaration's own parameters (`enum Wrap<T> { Val(T) }`) are the one
    /// kind of bare name a payload may use without declaring it. Registration
    /// cannot judge this: a payload may name a type declared later in the file.
    pub(super) fn check_enum(&mut self, decl: &EnumDecl) {
        self.cached_enum_validation(decl);
    }
    pub(super) fn check_enum_types(&mut self, decl: &EnumDecl) {
        // The parser creates exactly one bound parameter per tuple position.
        // Revalidating these generated names against a slice would be quadratic.
        if crate::parser::tuples::is_tuple(&decl.name) {
            return;
        }

        // A declaration that failed to register (a reserved name) has nothing
        // to validate; the registration diagnostic already owns it.
        let Some(info) = self.symbols.lookup_enum(&decl.name).cloned() else {
            return;
        };
        let outer = self.enter_type_parameters(decl.type_params.iter().cloned().collect());
        for variant in &info.variants {
            for payload in &variant.payload_types {
                self.validate_type(payload, variant.declaration_span);
            }
        }
        self.validate_declared_bounds(&decl.bounds);
        self.local.declared_type_params = outer;
    }

    /// Validate an interface's `extends` clause:
    /// each super must be a registered interface, with no cycle, and its
    /// method signatures against the registered types.
    pub(super) fn check_interface_header(&mut self, decl: &InterfaceDecl) {
        // Signature types were normalized at registration and are judged here,
        // once a later declaration can be named and the interface's own
        // parameters are known to be parameters (`fn from(e: E) -> Self` in
        // `interface From<E>`).
        if let Some(info) = self.symbols.lookup_interface(&decl.name).cloned() {
            // `Self` is bound by the interface too: `instantiate_interface`
            // substitutes the receiver for it at every use, so a signature
            // may name it as freely as a type parameter.
            let outer = self.enter_type_parameters(
                decl.type_params
                    .iter()
                    .cloned()
                    .chain(std::iter::once("Self".into()))
                    .collect(),
            );
            // Source declarations of generic methods, for their bounds.
            let generic_sources: HashMap<&str, &crate::parser::ast::InterfaceMethodDecl> = decl
                .methods
                .iter()
                .filter(|source| !source.type_params.is_empty())
                .map(|source| (source.name.as_str(), source))
                .collect();
            for name in &info.method_order {
                let Some(m) = info.methods.get(name) else {
                    continue;
                };
                if !m.type_params.is_empty() {
                    self.report_shadowing_method_type_params(
                        name,
                        &m.type_params,
                        m.declaration_span,
                    );
                }
                let method_scope = (!m.type_params.is_empty()).then(|| {
                    let declared = self
                        .local
                        .declared_type_params
                        .iter()
                        .chain(&m.type_params)
                        .cloned()
                        .collect();
                    self.enter_type_parameters(declared)
                });
                self.validate_type(&m.return_type, m.declaration_span);
                for param in &m.param_infos {
                    self.validate_type(&param.ty, param.span);
                }
                if let Some(outer) = method_scope {
                    if let Some(source) = generic_sources.get(name.as_str()) {
                        self.validate_declared_bounds(&source.bounds);
                    }
                    self.local.declared_type_params = outer;
                }
            }
            self.validate_declared_bounds(&decl.bounds);
            self.local.declared_type_params = outer;
        }
        // Each super-interface must exist and be an interface.
        for sup in &decl.extends {
            if self.symbols.lookup_interface(sup).is_none() {
                if self.symbols.lookup_class(sup).is_some() {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0201,
                            format!("`{sup}` is a class, not an interface"),
                        )
                        .with_label(Label::primary(decl.span, "cannot extend a class"))
                        .with_help("interfaces may only `extends` other interfaces"),
                    );
                } else {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0350,
                            format!("cannot find interface `{sup}`"),
                        )
                        .with_label(Label::primary(decl.span, "unknown super-interface")),
                    );
                }
            }
        }
        // Detect an `extends` cycle (e.g. `A extends B`, `B extends A`).
        if self.interface_extends(&decl.name, &decl.name) {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0423,
                    format!("cyclic interface inheritance involving `{}`", decl.name),
                )
                .with_label(Label::primary(
                    decl.span,
                    "interface cannot transitively extend itself",
                )),
            );
        }
    }

    pub(super) fn check_interface(
        &mut self,
        decl: &InterfaceDecl,
        contributions: Option<&mut crate::compiler_db::resident::ImportUses>,
    ) {
        self.cached_interface_validation(decl);
        self.check_default_bodies(decl, contributions);
    }

    pub(super) fn check_default_bodies(
        &mut self,
        decl: &InterfaceDecl,
        mut contributions: Option<&mut crate::compiler_db::resident::ImportUses>,
    ) {
        // Type-check default method bodies even when no class implements the
        // interface. `self` is the opaque `Self`; the body is the
        // canonical default (the injected class copies of non-generic defaults are
        // skipped in check_class to avoid duplicates). Generic interfaces are
        // skipped — their type parameters are not concrete, so the body is checked
        // through each implementing class's substituted copy instead.
        if decl.type_params.is_empty() {
            for m in &decl.methods {
                if m.default_body.is_some() {
                    let fixed = contributions
                        .as_ref()
                        .map(|_| std::mem::take(&mut self.analysis_symbols.used_imports));
                    self.check_interface_default_body(m, decl);
                    if let (Some(uses), Some(fixed)) = (&mut contributions, fixed) {
                        uses.record(
                            super::interface_default_effect_id(&decl.name, &m.name),
                            std::mem::replace(&mut self.analysis_symbols.used_imports, fixed),
                        );
                    }
                }
            }
        }
    }

    /// Type-check an interface default method body with `self` bound to the
    /// opaque receiver type `Self`. Mirrors `check_method`'s scope handling.
    pub(super) fn check_interface_default_body(
        &mut self,
        m: &InterfaceMethodDecl,
        decl: &InterfaceDecl,
    ) {
        if let Some(body) = &m.default_body {
            let start = self.errors.len();
            // A generic default is a template: its own parameters stay
            // opaque, and each receiving class checks its copy per call.
            let template = (!m.type_params.is_empty())
                .then(|| self.enter_method_template(&m.type_params, &m.bounds));
            self.query_body(body.id, m, |checker| checker.check_default_body(m, decl));
            if let Some(scope) = template {
                self.leave_method_template(scope);
            }
            crate::diagnostics::checking::Stage::body(
                &mut self.errors[start..],
                m.span,
                &decl.name,
                || interface_default_effect_id(&decl.name, &m.name),
            );
        }
    }

    fn check_default_body(&mut self, m: &InterfaceMethodDecl, decl: &InterfaceDecl) {
        let Some(body) = &m.default_body else {
            return;
        };
        #[cfg(test)]
        DEFAULT_BODY_CHECKS.with(|count| count.set(count.get() + 1));
        let iface_name = decl.name.as_str();
        let return_type = self.normalize_type(&m.return_type, m.span);
        let param_types = self.normalize_param_types(&m.params);
        let previous_class = self.local.current_class.replace(iface_name.to_string());
        let previous_effect_callable = self
            .local
            .current_effect_callable
            .replace(interface_default_effect_id(iface_name, &m.name));
        let previous_static = self.local.in_static_method;
        let previous_return = std::mem::replace(&mut self.local.current_return_type, return_type);
        // `self` is the receiver, opaque here: `Self`, which converts to the
        // interface (the written instantiation for a generic interface's
        // instance) and reaches its methods. Each receiver's copy lowers it
        // as its own class.
        // An abstract check of a generic template has no instance: `self`
        // is then the interface at its own type parameters (`Meter<T>`).
        let previous_self =
            self.local
                .self_interface
                .replace(decl.instance_of.clone().unwrap_or_else(|| {
                    if decl.type_params.is_empty() {
                        Type::Named(iface_name.to_string())
                    } else {
                        Type::Generic(
                            iface_name.into(),
                            decl.type_params
                                .iter()
                                .map(|param| Type::Named(param.clone()))
                                .collect(),
                        )
                    }
                }));
        self.local.in_static_method = false;
        self.prepare_array_parameters(body.id, m.span, &m.params, Some(m.span));
        self.symbols.push_scope();
        self.define_var(
            "self".to_string(),
            VarInfo {
                ty: Type::Named("Self".to_string()),
                mutable: m.receiver_mutable,
                is_param: true,
                declaration_span: m.span,
            },
        );
        for (param, ty) in m.params.iter().zip(param_types.iter()) {
            self.define_var(
                param.name.clone(),
                VarInfo {
                    ty: ty.clone(),
                    mutable: matches!(&param.mode, ParamMode::Reference { mutable: true, .. }),
                    is_param: true,
                    declaration_span: param.span,
                },
            );
        }
        self.check_block(body);
        self.warn_unused_spawned_tasks(body);
        self.check_all_paths_return(
            body,
            &self.local.current_return_type.clone(),
            m.span,
            ReturnSite::Method {
                class: iface_name,
                name: m.name.as_str(),
            },
        );
        self.symbols.pop_scope();
        self.local.current_class = previous_class;
        self.local.self_interface = previous_self;
        self.local.current_effect_callable = previous_effect_callable;
        self.local.in_static_method = previous_static;
        self.local.current_return_type = previous_return;
    }

    pub(super) fn check_collection_type_imported(&mut self, name: &str, span: Span) {
        // Bundled signatures contain substituted element types. Their
        // collection imports are checked at the argument's source site.
        if crate::prelude::COLLECTION_TYPES.contains(&name)
            || self.array_abi_files.contains(&span.file_id)
            || self.provider_template_files.contains(&span.file_id)
            || self.imported_collection_types.contains(name)
            || self.fully_qualified_collection_types.contains(name)
            || self.imported_collection_targets.contains(name)
        {
            return;
        }
        if !self
            .missing_collection_imports_reported
            .insert(name.to_string())
        {
            return;
        }
        let (code, help) = match Builtin::from_name(name) {
            Some(Builtin::Array) => (ErrorCode::E0350, "add `import std::collections::Array;`"),
            Some(Builtin::Map) => (ErrorCode::E0350, "add `import std::collections::Map;`"),
            _ => return,
        };
        self.push(
            Diagnostic::new(
                Severity::Error,
                code,
                format!("cannot find type `{name}` in scope"),
            )
            .with_label(Label::primary(span, "collection type requires an import"))
            .with_help(help),
        );
    }

    pub(super) fn check_class_header(
        &mut self,
        c: &ClassDecl,
        constructors: Option<&[std::rc::Rc<SuperInitPlacement>]>,
    ) -> Type {
        let receiver_ty = self.normalize_type(&c.receiver_type(), c.span);
        self.check_class_inheritance(c);
        // A class on, or extending into, an `extends` cycle has no usable base
        // chain, so the checks that walk it (base constructor rules, interface
        // conformance through inherited methods) are skipped; E0423 already
        // owns the cycle. Its fields, bodies and constructors are still
        // checked so an editor keeps reporting the errors around the cycle.
        //
        if self.class_extends_cycle(&c.name).is_none() {
            self.check_constructor_inheritance_rules(c, constructors);
            self.check_class_implements(c, &receiver_ty);
            self.check_class_marker_contract(c);
        }
        for field in &c.fields {
            let ty = self.normalize_type(&field.ty, field.span);
            self.validate_type(&ty, field.span);
        }
        receiver_ty
    }

    pub(super) fn check_class(&mut self, c: &ClassDecl) {
        self.check_class_with_imports(c, None);
    }

    pub(super) fn check_class_with_imports(
        &mut self,
        c: &ClassDecl,
        contributions: Option<&mut crate::compiler_db::resident::ImportUses>,
    ) {
        let receiver_ty = self.cached_class_validation(c);
        self.check_static_property_initializers(c);
        let instantiated = self.cached_class_defaults(c);
        self.check_member_bodies(c, receiver_ty, contributions, |name| {
            instantiated.contains(name)
        });
    }

    pub(super) fn check_member_bodies(
        &mut self,
        c: &ClassDecl,
        receiver_ty: Type,
        mut contributions: Option<&mut crate::compiler_db::resident::ImportUses>,
        instantiated: impl Fn(&str) -> bool,
    ) {
        for m in &c.methods {
            // A generic method is a template: its body is checked abstractly
            // with the class's template, or by the owner's template pass for
            // a non-generic class, and per call as a concrete copy.
            if !m.type_params.is_empty() {
                if self.generics.abstract_check {
                    self.check_generic_method_template(m, c, &receiver_ty);
                }
                continue;
            }
            if self.generics.abstract_check && m.constraint.is_some() {
                self.check_constrained_method(m, c);
                continue;
            }
            if m.constraint.is_some() && c.type_params.is_empty() {
                self.generic_error(m.span, "method constraint requires a generic class");
                continue;
            }
            // Checked with its interface instance in the declaring unit.
            if instantiated(m.name.as_str()) {
                continue;
            }
            // A non-generic interface default body is checked once at the
            // interface level; skip the injected class copy to avoid duplicate
            // diagnostics.
            if m.is_default_injected {
                self.reused_bodies.push(m.body.id);
                continue;
            }
            if let Some(uses) = &mut contributions {
                let fixed = std::mem::take(&mut self.analysis_symbols.used_imports);
                self.check_method(m, c, &receiver_ty);
                uses.record(
                    FunctionId::method(TypeId::local(&c.name), &m.name),
                    std::mem::replace(&mut self.analysis_symbols.used_imports, fixed),
                );
            } else {
                self.check_method(m, c, &receiver_ty);
            }
        }
        for ctor in &c.constructors {
            let fixed = contributions.as_ref().map(|_| self.take_region_imports());
            self.check_constructor(ctor, c, &receiver_ty);
            if let (Some(uses), Some(fixed)) = (&mut contributions, fixed) {
                uses.record(
                    FunctionId::method(TypeId::local(&c.name), "init"),
                    std::mem::replace(&mut self.analysis_symbols.used_imports, fixed),
                );
            }
        }
    }

    /// Type-check an `init(...)` constructor body: bind `self`,
    /// reject returning a value (E0102), and require every instance field to be
    /// assigned (E0842).
    pub(super) fn check_constructor(
        &mut self,
        ctor: &ConstructorDecl,
        c: &ClassDecl,
        receiver_ty: &Type,
    ) {
        let start = self.errors.len();
        self.query_body(ctor.body.id, ctor, |checker| {
            checker.check_constructor_body(ctor, c, receiver_ty)
        });
        crate::diagnostics::checking::Stage::body(
            &mut self.errors[start..],
            ctor.span,
            &c.name,
            || {
                crate::semantic::ids::FunctionId::method(
                    crate::semantic::ids::TypeId::local(&c.name),
                    "init",
                )
            },
        );
    }

    fn check_constructor_body(
        &mut self,
        ctor: &ConstructorDecl,
        c: &ClassDecl,
        receiver_ty: &Type,
    ) {
        let param_types = self.normalize_param_types(&ctor.params);
        for (param, ty) in ctor.params.iter().zip(param_types.iter()) {
            self.validate_type(ty, param.type_span);
        }
        // Access ownership must match `self`, including symbolic instances
        // used while validating generic templates.
        let owner = match receiver_ty {
            Type::Named(name) => name,
            _ => &c.name,
        };
        let previous_class = self.local.current_class.replace(owner.clone());
        let previous_effect_callable = self
            .local
            .current_effect_callable
            .replace(FunctionId::method(TypeId::local(c.name.as_str()), "init"));
        let previous_return = std::mem::replace(&mut self.local.current_return_type, Type::Void);
        let previous_ctor = self.local.in_constructor;
        self.local.in_constructor = true;
        self.prepare_array_parameters(ctor.body.id, ctor.span, &ctor.params, Some(ctor.span));
        self.symbols.push_scope();
        // `self` is the new instance being constructed.
        self.define_var(
            "self".to_string(),
            VarInfo {
                ty: receiver_ty.clone(),
                mutable: false,
                is_param: true,
                declaration_span: ctor.span,
            },
        );
        for (param, ty) in ctor.params.iter().zip(param_types.iter()) {
            self.define_var(
                param.name.clone(),
                VarInfo {
                    ty: ty.clone(),
                    mutable: matches!(&param.mode, ParamMode::Reference { mutable: true, .. }),
                    is_param: true,
                    declaration_span: param.span,
                },
            );
        }
        // `return <value>` is reported as E0102 by the Stmt::Return check while
        // `in_constructor` is set.
        self.check_block(&ctor.body);
        self.warn_unused_spawned_tasks(&ctor.body);

        // E0842: every successful exit must initialize every instance field;
        // E0842: no use of `self` may observe an unassigned part.
        // This cached pass treats every call as panicking; a constructor it
        // flags is decided with the unit's effect facts.
        // The cached summary does not depend on the base chain, which is
        // consulted below through the build-wide write summary.
        let fields: Vec<_> = c.fields.iter().filter(|field| !field.is_static()).collect();
        let compute = || {
            super::constructor_flow::analyze(
                &ctor.body,
                fields.iter().map(|field| field.name.as_str()),
                &self.expr_types,
                &super::constructor_flow::every_call_may_panic,
                &self.builtin_calls,
            )
            .summary()
        };
        let missing = match &self.body_queries {
            Some(queries) => {
                match queries.definite_assignment_in_scope(ctor.body.id, &self.symbols, compute) {
                    Ok(missing) => missing,
                    Err(error) => {
                        self.body_query_error = Some(error);
                        return;
                    }
                }
            }
            None => std::sync::Arc::new(compute()),
        };
        if super::constructor_flow::ConstructorFlow::summary_needs_report(
            &missing,
            self.base_init_escapes(c),
        ) {
            self.pending_constructor_flow.push(ctor.body.id);
        }

        self.symbols.pop_scope();
        self.local.current_class = previous_class;
        self.local.current_effect_callable = previous_effect_callable;
        self.local.current_return_type = previous_return;
        self.local.in_constructor = previous_ctor;
    }

    /// Decide E0842 for constructors the call-agnostic pass flagged, now that
    /// the unit's panic facts are solved. Each flagged constructor is rerun
    /// once with O(1) indexed lookups per call site.
    pub(super) fn constructor_flow_diagnostics(
        &self,
        program: &Program,
        pending: &HashSet<BodyId>,
        call_may_panic: super::constructor_flow::CallMayPanic<'_>,
    ) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        for item in &program.items {
            let Item::Class(c) = item else { continue };
            for ctor in c
                .constructors
                .iter()
                .filter(|ctor| pending.contains(&ctor.body.id))
            {
                let fields: Vec<_> = c.fields.iter().filter(|field| !field.is_static()).collect();
                let flow = super::constructor_flow::analyze(
                    &ctor.body,
                    fields.iter().map(|field| field.name.as_str()),
                    &self.expr_types,
                    call_may_panic,
                    &self.builtin_calls,
                );
                self.constructor_use_diagnostics(c, ctor, &fields, &flow, &mut diagnostics);
                for (field, missing) in fields.iter().zip(flow.missing) {
                    if missing {
                        diagnostics.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0842,
                                format!(
                                    "field `{}` is not initialized by constructor `{}::init`",
                                    field.name, c.name
                                ),
                            )
                            .with_label(Label::primary(
                                ctor.span,
                                "field left uninitialized on a normal exit",
                            ))
                            .with_help(format!(
                                "assign `self.{} = ...` on every path that returns from the constructor",
                                field.name
                            )),
                        );
                    }
                }
            }
        }
        diagnostics
    }

    /// Whether `super.init(...)` of `c` may let `self` escape, so `c` must
    /// assign its own fields first. Without a build-wide write summary every
    /// base is assumed to escape.
    fn base_init_escapes(&self, c: &ClassDecl) -> bool {
        if c.base_class.is_none() {
            return false;
        }
        let initial = self
            .field_writes
            .as_ref()
            .is_none_or(|writes| writes.base_init_escapes(c.span));
        if let Some((q, u)) = &self.effect_queries
            && q.observes_fields()
        {
            return q
                .fields
                .base_escapes(*u, self.local.current_effect_callable, c.span, initial);
        }
        initial
    }

    /// E0848/E0842 from one refined constructor analysis.
    fn constructor_use_diagnostics(
        &self,
        c: &ClassDecl,
        ctor: &ConstructorDecl,
        fields: &[&FieldDecl],
        flow: &super::constructor_flow::ConstructorFlow<'_>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        use super::constructor_flow::{Missing, Violation};
        let part = |missing: Missing| match missing {
            Missing::Field(index) => format!("field `{}` is assigned", fields[index].name),
            Missing::Base => "`super.init(...)` runs".to_string(),
        };
        for violation in &flow.violations {
            diagnostics.push(match violation {
                Violation::Read {
                    field,
                    missing,
                    span,
                } => {
                    let (message, help) = match missing {
                        Missing::Field(_) => (
                            format!(
                                "field `{field}` is read before it is assigned in constructor `{}::init`",
                                c.name
                            ),
                            format!(
                                "assign `self.{field} = ...` on every path before this read"
                            ),
                        ),
                        Missing::Base => (
                            format!(
                                "inherited field `{field}` is read before `super.init(...)` in constructor `{}::init`",
                                c.name
                            ),
                            "read inherited fields after `super.init(...)`".to_string(),
                        ),
                    };
                    Diagnostic::new(Severity::Error, ErrorCode::E0842, message)
                        .with_label(Label::primary(*span, "may read an unassigned field"))
                        .with_help(help)
                }
                Violation::Escape { missing, span } => Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0842,
                    format!(
                        "`self` is used before {} in constructor `{}::init`",
                        part(*missing),
                        c.name
                    ),
                )
                .with_label(Label::primary(*span, "partially initialized `self` used here"))
                .with_help(
                    "until every field is assigned and `super.init(...)` has run, `init` may only assign and read `self.field`; \
                     calling a method on `self`, `super.method(...)`, passing, binding or capturing `self` comes after",
                ),
            });
        }
        if flow.base_missing {
            diagnostics.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0848,
                    format!(
                        "constructor `{}::init` can return without calling `super.init(...)`",
                        c.name
                    ),
                )
                .with_label(Label::primary(
                    ctor.span,
                    "base left uninitialized on a normal exit",
                ))
                .with_help("call `super.init(...)` before any `return`"),
            );
        }
        if let Some((span, index)) = flow.before_base_init
            && self.base_init_escapes(c)
        {
            let base = c
                .base_class
                .as_ref()
                .map(type_path_name)
                .unwrap_or_default();
            diagnostics.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0842,
                    format!(
                        "field `{}` must be assigned before `super.init(...)` in constructor `{}::init`",
                        fields[index].name, c.name
                    ),
                )
                .with_label(Label::primary(span, "base constructor may use `self` here"))
                .with_note(format!(
                    "the constructor of base class `{base}` or one of its bases uses `self` (it may call a method that `{}` overrides), so it can observe `{}` fields",
                    c.name, c.name
                ))
                .with_help("assign every own field before `super.init(...)`; those assignments must not use `self`"),
            );
        }
    }

    pub(super) fn check_constructor_inheritance_rules(
        &mut self,
        c: &ClassDecl,
        constructors: Option<&[std::rc::Rc<SuperInitPlacement>]>,
    ) {
        let Some(base_name) = c.base_class.as_ref().map(type_path_name) else {
            return;
        };
        if c.constructors.is_empty() {
            // Constructors are not inherited. Memberwise construction is only
            // valid when it cannot bypass a declared base initializer. Check
            // the immediate base once per declaration, not once per `new`.
            // An invalid intermediate class is diagnosed at its own declaration.
            if let Some(base) = self.symbols.lookup_class(&base_name)
                && let Some(init) = &base.constructor
            {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0848,
                        format!(
                            "class `{}` must declare `init` because base class `{}` declares `init`",
                            c.name, base_name
                        ),
                    )
                    .with_label(Label::primary(c.span, "missing subclass constructor"))
                    .with_label(Label::secondary(init.declaration_span, "base constructor declared here"))
                    .with_help("declare `init(self, ...)` and call `super.init(...)` in it; constructors are not inherited"),
                );
            }
            return;
        }
        for (index, ctor) in c.constructors.iter().enumerate() {
            let fresh;
            let placement = if let Some(placements) = constructors {
                placements[index].as_ref()
            } else {
                fresh = SuperInitPlacement::of(ctor);
                &fresh
            };
            let super_init_spans = &placement.calls;
            if super_init_spans.len() > 1 {
                for span in super_init_spans.iter().skip(1) {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0848,
                            "`super.init(...)` can only be called once",
                        )
                        .with_label(Label::primary(*span, "duplicate base initialization")),
                    );
                }
            }

            if let Some(span) = super_init_spans.first().copied() {
                if !placement.first_is_top_level {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0848,
                            "`super.init(...)` must be a top-level statement of the constructor",
                        )
                        .with_label(Label::primary(span, "move this call out of the nested block"))
                        .with_help("call `super.init(...)` directly in the constructor body, not inside a branch, loop or block"),
                    );
                }
            } else if let Some(base) = self.base_class_requiring_initialization(&base_name) {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0848,
                        format!(
                            "constructor `{}::init` must call `super.init(...)` to initialize base class `{}`",
                            c.name, base_name
                        ),
                    )
                    .with_label(Label::primary(
                        ctor.span,
                        "missing base constructor call",
                    ))
                    .with_label(Label::secondary(
                        base.declaration_span,
                        "base class requires initialization",
                    ))
                    .with_help("add a top-level `super.init(...)` call to this constructor"),
                );
            }
        }
    }

    pub(super) fn check_super_init(&mut self, s: &SuperInitStmt) {
        if !self.local.in_constructor {
            for arg in &s.args {
                self.check_expr(&arg.expr);
            }
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0848,
                    "`super.init(...)` can only be used inside a constructor",
                )
                .with_label(Label::primary(s.span, "not inside `init`")),
            );
            return;
        }

        let Some(current_class) = self.local.current_class.clone() else {
            for arg in &s.args {
                self.check_expr(&arg.expr);
            }
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0848,
                    "`super.init(...)` can only be used inside a class constructor",
                )
                .with_label(Label::primary(s.span, "no current class")),
            );
            return;
        };

        let Some(base_name) = self
            .symbols
            .lookup_class(&current_class)
            .and_then(|class| class.base_class.clone())
        else {
            for arg in &s.args {
                self.check_expr(&arg.expr);
            }
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0848,
                    format!("class `{current_class}` has no base class for `super.init(...)`"),
                )
                .with_label(Label::primary(s.span, "no base class")),
            );
            return;
        };

        let Some(base) = self.symbols.lookup_class(&base_name).cloned() else {
            for arg in &s.args {
                self.check_expr(&arg.expr);
            }
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0350,
                    format!("base class `{base_name}` not found"),
                )
                .with_label(Label::primary(s.span, "unknown base class")),
            );
            return;
        };

        if let Some(caller) = self.local.current_effect_callable {
            let target = self.effect_index.local_target(FunctionId::method(
                TypeId::from_source_name(&base.name),
                "init",
            ));
            self.indirect_lock.super_calls.push((s.span, target));
            self.resolved_calls
                .entry(caller)
                .or_default()
                .targets
                .insert(target);
        }
        let param_infos: Vec<ParamInfo> = match base.constructor.clone() {
            Some(ci) => {
                self.record_method_use("init", "constructor", s.span, ci.declaration_span, &s.args);
                if !ci.public {
                    let allowed = if ci.protected {
                        self.can_access_protected_member(&base_name)
                    } else {
                        self.can_access_private_member(&base_name)
                    };
                    if !allowed {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0402,
                                format!("constructor of `{base_name}` is not visible here"),
                            )
                            .with_label(Label::primary(s.span, "constructor not visible"))
                            .with_label(Label::secondary(
                                ci.declaration_span,
                                "constructor declared here",
                            )),
                        );
                    }
                }
                ci.param_infos
            }
            None => {
                let Some(fields) = self.implicit_constructor_field_infos(&base_name) else {
                    // E0848 owns the missing initializer. Keep independent
                    // argument diagnostics without inventing a signature.
                    for arg in &s.args {
                        self.check_expr(&arg.expr);
                    }
                    return;
                };
                self.indirect_lock.memberwise.push((
                    s.span,
                    fields.iter().map(|(_, name, _)| name.clone()).collect(),
                ));
                self.check_implicit_constructor_field_visibility(&fields, &s.args, s.span);
                let params = fields
                    .iter()
                    .map(|(_, _, field)| field.ty.clone())
                    .collect::<Vec<_>>();
                value_param_infos(&params)
            }
        };

        self.check_call_argument_count(
            "`super.init(...)`",
            param_infos.len(),
            s.args.len(),
            s.span,
        );
        self.check_call_args_against_param_infos(&param_infos, &s.args, false);
        self.check_array_super_arguments(&base, &s.args, s.span);
    }

    /// Whether `object` is the `super` receiver of `super.method(...)`: the
    /// bare name, unless a local binding of that name shadows it.
    pub(super) fn is_super_receiver(&self, object: &Expr) -> bool {
        matches!(object, Expr { kind: ExprKind::Var { name }, .. } if name == "super")
            && self.symbols.lookup_var("super").is_none()
    }

    /// `super.method(args)`: call the implementation the
    /// current class's BASE resolves `method` to, on `self`. Typed exactly as
    /// `method` called on a base-typed receiver; the `super` receiver itself is
    /// recorded as the base class so lowering and the call graph can name the
    /// statically selected body.
    pub(super) fn check_super_method_call(
        &mut self,
        m: Expr<&MethodCallExpr>,
        super_span: Span,
    ) -> Type {
        let base = if self.symbols.lookup_var("self").is_none() {
            Err((
                "`super` can only be used inside an instance method".to_string(),
                "no `self` receiver here",
            ))
        } else {
            match self.local.current_class.clone() {
                None => Err((
                    "`super` can only be used inside a class method".to_string(),
                    "no current class",
                )),
                Some(current) => self
                    .symbols
                    .lookup_class(&current)
                    .and_then(|class| class.base_class.clone())
                    .filter(|base| self.symbols.lookup_class(base).is_some())
                    .ok_or_else(|| {
                        (
                            format!("class `{current}` has no base class for `super`"),
                            "no base class",
                        )
                    }),
            }
        };
        let base = match base {
            Ok(base) => base,
            Err((message, label)) => {
                for arg in &m.args {
                    self.check_expr(&arg.expr);
                }
                self.push(
                    Diagnostic::new(Severity::Error, ErrorCode::E0550, message)
                        .with_label(Label::primary(super_span, label)),
                );
                return Self::error_type();
            }
        };
        let receiver = Type::Named(base.clone());
        if self.capture_call_sites {
            self.analysis_symbols.super_calls.push(m.span);
        }
        self.expr_types.insert(m.object.id(), receiver.clone());
        self.check_task_method_call(&receiver, m, &m.method);
        if let Some(defining) = self.resolved_method_class(&base, &m.method) {
            self.record_lock_effect_call(
                FunctionId::method(TypeId::from_source_name(&defining), m.method.as_str()),
                m.span,
            );
        }
        self.resolve_method(&receiver, m, &m.method, None)
    }

    /// The one body `super.method(...)` runs, for the call graph; `None` when
    /// `call` is not a resolved `super` call.
    pub(super) fn super_call_target(&self, call: &MethodCallExpr) -> Option<FunctionId> {
        if !self.is_super_receiver(&call.object) {
            return None;
        }
        let Some(Type::Named(base)) = self.expr_types.get(&call.object.id()) else {
            return None;
        };
        let defining = self.resolved_method_class(base, &call.method)?;
        Some(FunctionId::method(
            TypeId::from_source_name(&defining),
            call.method.as_str(),
        ))
    }

    /// Type-check `new Class(args...)` (constructor support §10): resolve the class, pick
    /// the explicit `init` or the implicit memberwise constructor, check
    /// visibility and arguments, and yield `Class`.
    pub(super) fn check_new(
        &mut self,
        n: &Construction<'_>,
        class_name: &str,
        checked: bool,
    ) -> Type {
        let resolved = self
            .resolve_static_call_class_name(class_name, n.span)
            .unwrap_or_else(|| class_name.to_owned());

        // Generic expansion already reported the invalid constructor type.
        // Keep independent argument errors, but do not look up the recovery marker.
        if Self::is_error_name(&resolved) {
            for arg in n.args {
                self.check_or_reuse_expr(&arg.expr, checked);
            }
            return Self::error_type();
        }

        let Some(class) = self.symbols.lookup_class(&resolved).cloned() else {
            // No signature exists to provide argument context, but still check
            // every argument so its independent diagnostics are preserved.
            for arg in n.args {
                self.check_or_reuse_expr(&arg.expr, checked);
            }
            if self.symbols.lookup_interface(&resolved).is_some() {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        format!("cannot instantiate interface `{}`", resolved),
                    )
                    .with_label(Label::primary(n.span, "interfaces have no constructor"))
                    .with_help("instantiate a class that implements this interface instead"),
                );
            } else {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0350,
                        format!("unknown class `{}`", resolved),
                    )
                    .with_label(Label::primary(n.span, "no such class")),
                );
            }
            return Type::Void;
        };

        // A class on, or extending into, an `extends` cycle has no meaningful
        // constructor: its memberwise field list and inherited `init` both
        // depend on a base chain that never ends. E0423 already reports the
        // cycle, so only the arguments' own diagnostics are kept and the call
        // still yields the class type for the code around it.
        if self.class_extends_cycle(&resolved).is_some() {
            for arg in n.args {
                self.check_or_reuse_expr(&arg.expr, checked);
            }
            return Type::Named(resolved);
        }

        if resolved == "PanicInfo" {
            for arg in n.args {
                self.check_or_reuse_expr(&arg.expr, checked);
            }
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0402,
                    "`PanicInfo` can only be constructed by the runtime",
                )
                .with_label(Label::primary(n.span, "constructor is not available"))
                .with_help("obtain panic metadata from `recover()` instead"),
            );
            return Type::Named(resolved);
        }

        // Constructor signature: explicit `init`, else implicit memberwise
        // (inherited fields first, then this class's fields in declaration
        // order, matching the runtime object layout).
        let mut param_infos: Vec<ParamInfo> = match &class.constructor {
            Some(ci) => {
                // Visibility of an explicit constructor (constructor support §9).
                if !ci.public {
                    let allowed = if ci.protected {
                        self.can_access_protected_member(&resolved)
                    } else {
                        self.can_access_private_member(&resolved)
                    };
                    if !allowed {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0402,
                                format!(
                                    "constructor of `{}` is not visible here",
                                    self.diagnostic_class_name(&resolved)
                                ),
                            )
                            .with_label(Label::primary(n.span, "private constructor"))
                            .with_help("construct it through a visible factory method"),
                        );
                    }
                }
                ci.param_infos.clone()
            }
            None => {
                let Some(fields) = self.implicit_constructor_field_infos(&resolved) else {
                    for arg in n.args {
                        self.check_or_reuse_expr(&arg.expr, checked);
                    }
                    return Type::Named(resolved);
                };
                self.indirect_lock.memberwise.push((
                    n.span,
                    fields.iter().map(|(_, name, _)| name.clone()).collect(),
                ));
                self.check_implicit_constructor_field_visibility(&fields, n.args, n.span);
                // A memberwise constructor stores every field by value: there is
                // no declaration that could mark one `&`/`&mut`.
                let field_types: Vec<Type> = fields
                    .iter()
                    .map(|(_, _, field)| field.ty.clone())
                    .collect();
                value_param_infos(&field_types)
            }
        };
        // Imported signatures can still contain logical generic applications.
        // Use their concrete identity for both argument context and compatibility.
        for param in &mut param_infos {
            param.ty = self.normalize_type(&param.ty, n.span);
        }

        // A constructor is a typed call like any other call. Propagate each
        // declared parameter/field type into its argument so contextual enum
        // variants work in memberwise and explicit constructors too. In
        // particular, `new Holder(Some(new Dog()))` must construct the inner
        // payload as the Holder field's `Option<Greeter>`.
        // Extra arguments have no corresponding context but are still checked.
        let mut arg_types = Vec::with_capacity(n.args.len());
        for (idx, arg) in n.args.iter().enumerate() {
            arg_types.push(match param_infos.get(idx) {
                Some(param) => self.check_argument_expecting(&arg.expr, &param.ty, checked),
                None => self.check_or_reuse_expr(&arg.expr, checked),
            });
        }

        if arg_types.len() != param_infos.len() {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "constructor `{}::init` expects {} argument(s) but got {}",
                        self.diagnostic_class_name(&resolved),
                        param_infos.len(),
                        arg_types.len()
                    ),
                )
                .with_label(Label::primary(n.span, "wrong number of arguments")),
            );
        } else {
            // A constructor call obeys the same reference ABI as any other call,
            // so the argument MODES are checked here too. Without this, `&x` on
            // a by-value parameter is silently dropped, and a missing `&` on a
            // `&mut` parameter passes a value where `init` dereferences a
            // pointer.
            for (i, (aty, param)) in arg_types.iter().zip(param_infos.iter()).enumerate() {
                let arg = &n.args[i];
                match (&param.mode, &arg.mode) {
                    (ParamMode::Value, CallArgMode::Value) => {
                        if !self.types_compatible(&param.ty, aty) {
                            let expected = self.diagnostic_type_name(&param.ty);
                            self.push(self.with_callable_kind_help(
                                Diagnostic::new(
                                    Severity::Error,
                                    ErrorCode::E0201,
                                    format!(
                                        "constructor argument {} of `{}` expects `{}`, found `{}`",
                                        i + 1,
                                        self.diagnostic_class_name(&resolved),
                                        expected,
                                        self.diagnostic_type_name(aty)
                                    ),
                                )
                                .with_label(Label::primary(
                                    arg.expr.span(),
                                    format!("expected `{expected}`"),
                                )), &param.ty, aty));
                        }
                    }
                    (ParamMode::Value, CallArgMode::Reference { .. }) => {
                        self.push_unexpected_reference_arg(&param.ty, aty, arg.span);
                    }
                    (ParamMode::Reference { .. }, CallArgMode::Value) => {
                        self.push_missing_reference_arg(param, arg);
                    }
                    (ParamMode::Reference { mutable, .. }, CallArgMode::Reference { .. }) => {
                        // Reports the reference-specific mismatch (E0201) itself,
                        // so the by-value comparison above is deliberately skipped.
                        self.check_reference_argument(param, arg, *mutable, false);
                    }
                }
            }
            self.check_mut_reference_aliases(&param_infos, n.args);
        }

        Type::Named(resolved)
    }

    pub(super) fn check_implicit_constructor_field_visibility(
        &mut self,
        fields: &[(String, String, FieldInfo)],
        args: &[CallArg],
        call_span: Span,
    ) {
        for (idx, (owner, field_name, field)) in fields.iter().enumerate() {
            if field.public {
                continue;
            }
            let span = args.get(idx).map(|arg| arg.span).unwrap_or(call_span);
            if field.protected {
                if !self.can_access_protected_member(owner) {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0402,
                            format!(
                                "field `{}` of class `{}` is protected",
                                field_name,
                                self.diagnostic_class_name(owner)
                            ),
                        )
                        .with_label(Label::primary(
                            span,
                            "memberwise constructor initializes a protected field",
                        ))
                        .with_label(Label::secondary(
                            field.declaration_span,
                            "field defined here",
                        ))
                        .with_help(format!(
                            "provide a visible `init` or factory method on `{}`",
                            self.diagnostic_class_name(owner)
                        )),
                    );
                }
            } else if !self.can_access_private_member(owner) {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0402,
                        format!(
                            "field `{}` of class `{}` is private",
                            field_name,
                            self.diagnostic_class_name(owner)
                        ),
                    )
                    .with_label(Label::primary(
                        span,
                        "memberwise constructor initializes a private field",
                    ))
                    .with_label(Label::secondary(
                        field.declaration_span,
                        "field defined here",
                    ))
                    .with_help(format!(
                        "private members are accessible only within their declaring class, even in the same module; provide a public `init` or factory method on `{}`",
                        self.diagnostic_class_name(owner)
                    )),
                );
            }
        }
    }

    /// Type-check `static [mut] name: T = expr` initializers (static member support §10).
    /// Each initializer must be assignable to the declared type, cannot use
    /// `self`. The build-wide dependency plan orders reads and rejects cycles.
    pub(super) fn check_static_property_initializers(&mut self, c: &ClassDecl) {
        for field in &c.fields {
            if !field.is_static() {
                continue;
            }
            if field.is_mut() {
                self.push(
                    Diagnostic::new(
                        Severity::Warning,
                        ErrorCode::W2407,
                        "static mut restricts task execution to a single worker",
                    )
                    .with_label(Label::primary(field.span, "unsynchronized shared storage"))
                    .with_help("set WILLOW_WORKERS=1 when running tasks, or use an immutable static Atomic/Mutex value; read-modify-write across a waiting call is not atomic"),
                );
            }
            let Some(init) = &field.initializer else {
                continue;
            };
            let id = self
                .body_queries
                .as_ref()
                .and_then(|queries| queries.initializer(init.id()));
            if let Some(id) = id {
                self.query_body(id, field, |checker| {
                    checker.check_static_initializer(field, init, c)
                });
            } else {
                self.cached_static_initializer(field, init, c);
            }
        }
    }

    pub(super) fn check_static_initializer(
        &mut self,
        field: &FieldDecl,
        init: &Expr,
        c: &ClassDecl,
    ) {
        let parent_access = std::mem::take(&mut self.local.array_access);
        let previous_class = self.local.current_class.replace(c.name.clone());
        let declared = self.normalize_type(&field.ty, field.span);

        let previous_callable = self.local.current_effect_callable.replace(
            crate::compiler_db::static_init::initializer_id(&c.name, &field.name),
        );

        let previous_init_ctx = self.local.in_static_initializer;
        self.local.in_static_initializer = true;
        let init_ty = self.check_expr_expecting(init, &declared);
        self.check_transfer_ownership(crate::parser::iter::AstEvent::Expr(init));
        self.local.in_static_initializer = previous_init_ctx;
        self.local.current_effect_callable = previous_callable;

        if !self.types_compatible(&declared, &init_ty) && init_ty != Type::Void {
            let mut diagnostic = Diagnostic::new(
                Severity::Error,
                ErrorCode::E0201,
                format!(
                    "static property `{}::{}` has type `{}` but its initializer is `{}`",
                    c.name,
                    field.name,
                    self.diagnostic_type_name(&declared),
                    self.diagnostic_type_name(&init_ty)
                ),
            )
            .with_label(Label::primary(init.span(), "initializer type mismatch"));
            if builtin_types::unary_arg(&declared, B::FrozenArray).is_some()
                && builtin_types::unary_arg(&init_ty, B::Array).is_some()
            {
                diagnostic = diagnostic.with_help(
                    "call `.freeze()` on the array initializer to produce a `FrozenArray`, e.g. `[1, 2].freeze()`; its element type must also match the declared element type",
                );
            }
            self.push(diagnostic);
        }
        self.check_array_access();
        self.local.array_access = parent_access;
        self.local.current_class = previous_class;
    }

    /// Validate a class's `implements` clause: each named interface must exist
    /// and be an interface, must not be repeated, and the class (including its
    /// inherited methods) must satisfy every required method signature exactly.
    pub(super) fn check_class_implements(&mut self, c: &ClassDecl, receiver_ty: &Type) {
        let mut seen: HashSet<String> = HashSet::new();
        for (index, written) in c.implements.iter().enumerate() {
            // Inherited contracts appended by desugaring keep the class span.
            let written_span = c.implements_spans.get(index).copied().unwrap_or(c.span);
            if index < c.source_implements_len {
                self.check_source_type_access(written, c.span);
            }
            // Reuse registration's normalized identity, including enum type
            // arguments and transitive contracts appended by desugaring.
            let iface_ty = self
                .symbols
                .lookup_class(&c.name)
                .expect("class registered before conformance")
                .implements[index]
                .clone();
            let iface_ty = &iface_ty;
            // Split the implemented interface into its name and type arguments:
            // `Animal` -> ("Animal", []), `From<Err>` -> ("From", [Err]).
            let (iface_name, type_args): (String, Vec<Type>) = match iface_ty {
                Type::Named(n) => (n.clone(), Vec::new()),
                Type::Generic(n, args) => (n.clone(), args.clone()),
                other => (type_name(other), Vec::new()),
            };

            // `Send` / `Sync` are compiler-known marker interfaces: the compiler
            // infers them from a type's structure, so they may not be implemented
            // manually (Send/Sync checking, E2401). Incorrect manual `Sync` could make
            // data races possible.
            if iface_name == "Send" || iface_name == "Sync" {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E2401,
                        format!(
                            "`{iface_name}` is a compiler-known marker interface and cannot be implemented manually"
                        ),
                    )
                    .with_label(Label::primary(
                        c.span,
                        format!("cannot manually implement `{iface_name}`"),
                    ))
                    .with_help(
                        "`Send`/`Sync` are inferred from a type's fields; for shared mutable state use `Mutex<T>`, `RwLock<T>`, `Atomic*`, `Channel<T>`, or frozen data",
                    ),
                );
                continue;
            }
            self.check_declared_type_bounds(&iface_name, &type_args, written_span);

            // A class may implement a given interface instantiation at most once,
            // keyed by the FULL instantiated type (name + type arguments). Two
            // distinct instantiations of the same generic interface
            // (`Container<i64>`, `Container<String>`) are allowed:
            // each compiled class method is monomorphic and a generic interface's
            // vtable slot order is independent of its type arguments, so all
            // instantiations of one interface on one class share a single,
            // byte-identical vtable (keyed by interface name in codegen — see
            // `declare_one_vtable`). Conformance still rejects any case where one
            // method body cannot satisfy every instantiation (e.g. `get(self)->T`
            // cannot return both `i64` and `String`, E0201); only interfaces whose
            // type parameters appear in no method signature can be implemented at
            // multiple instantiations. An EXACT-duplicate instantiation
            // (`Container<i64>` twice) remains an error.
            let inst_key = type_name(iface_ty);
            if !seen.insert(inst_key.clone()) {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0351,
                        format!("interface `{inst_key}` is implemented more than once"),
                    )
                    .with_label(Label::primary(c.span, "duplicate interface"))
                    .with_help(
                        "a class may implement a given interface instantiation only once; remove the duplicate",
                    ),
                );
                continue;
            }

            // Resolve: interface? class (wrong kind)? or unknown?
            let iface = match self.symbols.lookup_interface(&iface_name) {
                Some(info) => info.clone(),
                None => {
                    if self.symbols.lookup_class(&iface_name).is_some() {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0201,
                                format!("`{iface_name}` is a class, not an interface"),
                            )
                            .with_label(Label::primary(c.span, "not an interface"))
                            .with_help("a class can only `implements` interfaces; use `extends` for a base class"),
                        );
                    } else {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0350,
                                format!("cannot find interface `{iface_name}`"),
                            )
                            .with_label(Label::primary(c.span, "unknown interface"))
                            .with_help(
                                "define an `interface` with this name, or check the spelling",
                            ),
                        );
                    }
                    continue;
                }
            };

            // Type-argument arity must match the interface's generic parameters.
            if type_args.len() != iface.type_params.len() {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        format!(
                            "interface `{}` takes {} type argument(s), but {} were given",
                            iface_name,
                            iface.type_params.len(),
                            type_args.len()
                        ),
                    )
                    .with_label(Label::primary(c.span, "wrong number of type arguments")),
                );
                continue;
            }

            // Instantiate the interface for this class: substitute its type
            // parameters with the given arguments and `Self` with the class
            // (so `fn from(e: E) -> Self` conforms to a concrete signature).
            let instantiated = Self::instantiate_interface(&iface, &type_args, receiver_ty);
            self.check_interface_conformance(c, &instantiated);
        }
    }

    /// Check that class `c` provides every method required by `iface` with an
    /// exact (MVP: invariant) signature match. Inherited methods count.
    pub(super) fn check_interface_conformance(&mut self, c: &ClassDecl, iface: &InterfaceInfo) {
        for req_name in &iface.method_order {
            let req = &iface.methods[req_name];
            // A method declared on the class itself or inherited from an ancestor
            // can satisfy the requirement.
            let found = self.lookup_method_in_hierarchy(&c.name, req_name);
            if let Some((owner, _)) = &found {
                self.request_class_method(owner, req_name);
            }
            let Some((owner, mut method)) = found else {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0415,
                        format!(
                            "class `{}` does not implement interface `{}`",
                            c.name, iface.name
                        ),
                    )
                    .with_label(Label::primary(
                        c.span,
                        format!(
                            "missing method `{}`",
                            interface_method_signature(req, |ty| self.diagnostic_type_name(ty))
                        ),
                    ))
                    .with_label(Label::secondary(
                        req.declaration_span,
                        "required by this interface method",
                    ))
                    .with_help(format!("add `pub fn {}` to `{}`", req_name, c.name)),
                );
                continue;
            };

            // The implementing method must be public so it is callable through
            // the interface reference.
            if !method.public {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0415,
                        format!(
                            "method `{}` on `{}` must be `pub` to satisfy interface `{}`",
                            req_name, owner, iface.name
                        ),
                    )
                    .with_label(Label::primary(method.declaration_span, "method is private"))
                    .with_help("interface methods are public by contract; mark it `pub`"),
                );
            }

            // Receiver compatibility: an interface instance method requires an
            // instance method to satisfy it. Static methods have no receiver.
            if !req.is_static && method.is_static {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        format!(
                            "static method `{}` on `{}` cannot satisfy instance method of interface `{}`",
                            req_name, owner, iface.name
                        ),
                    )
                    .with_label(Label::primary(
                        method.declaration_span,
                        "static method has no `self` receiver",
                    ))
                    .with_label(Label::secondary(
                        req.declaration_span,
                        "interface requires an instance method",
                    )),
                );
            }

            if !self.conform_generic_requirement(&mut method, req, &iface.name) {
                continue;
            }

            // Parameter count, types AND modes must match exactly (no variance
            // in MVP). The mode matters as much as the type: a `&mut i64`
            // parameter arrives as a POINTER, so a value-parameter method
            // reached through the interface's vtable would dereference an
            // integer.
            // Types compare by identity, not spelling: an imported interface's
            // signature names its types as the provider resolved them
            // (`$local::util::Get`), while the class writes its own access path
            // (`util::Get`, or an alias of it).
            let params_match = method.receiver_mutable == req.receiver_mutable
                && method.params.len() == req.params.len()
                && method
                    .params
                    .iter()
                    .zip(&req.params)
                    .all(|(a, b)| self.same_param_contract(b, a))
                && method.param_infos.len() == req.param_infos.len()
                && method
                    .param_infos
                    .iter()
                    .zip(&req.param_infos)
                    .all(|(a, b)| param_modes_match(&a.mode, &b.mode));
            // A proven shareable function result may satisfy an ordinary
            // function result, but the converse cannot supply that guarantee.
            let actual_return_type = method_call_return_type(&method);
            let return_matches = self.same_return_contract(&req.return_type, &actual_return_type);
            // An inherited generic method is final and statically dispatched:
            // a subclass taking another instantiation of the interface cannot
            // replace it, so the mismatch is reported as that, once.
            if (!params_match || !return_matches)
                && !method.type_params.is_empty()
                && owner != c.name
            {
                let mut diagnostic = Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0701,
                    format!(
                        "class `{}` cannot implement interface `{}`: inherited method `{req_name}` (from `{owner}`) declares its own type parameters, does not match it and cannot be overridden",
                        c.name, iface.name
                    ),
                )
                .with_label(Label::primary(c.span, "implements the interface here"));
                // An inherited interface default is declared at the requirement.
                if method.declaration_span != req.declaration_span {
                    diagnostic = diagnostic.with_label(Label::secondary(
                        method.declaration_span,
                        "inherited method with its own type parameters",
                    ));
                }
                self.push(
                    diagnostic
                        .with_label(Label::secondary(
                            req.declaration_span,
                            "required by this interface method",
                        ))
                        .with_help(format!(
                        "methods with their own type parameters are statically dispatched; implement `{}` on a class that does not inherit `{owner}`",
                        iface.name
                    )),
                );
                continue;
            }
            if !params_match {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        format!(
                            "method `{}` parameters do not match interface `{}`",
                            req_name, iface.name
                        ),
                    )
                    .with_label(Label::primary(
                        method.declaration_span,
                        format!(
                            "found `({})`",
                            method
                                .param_infos
                                .iter()
                                .map(|param| param_info_name(param, |ty| self
                                    .diagnostic_type_name(ty)))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    ))
                    .with_label(Label::secondary(
                        req.declaration_span,
                        format!(
                            "interface requires `({})`",
                            req.param_infos
                                .iter()
                                .map(|param| param_info_name(param, |ty| self
                                    .diagnostic_type_name(ty)))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )),
                );
            }

            if !return_matches {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        format!(
                            "method `{}` returns `{}`, but interface `{}` requires `{}`",
                            req_name,
                            self.diagnostic_type_name(&actual_return_type),
                            iface.name,
                            self.diagnostic_type_name(&req.return_type)
                        ),
                    )
                    .with_label(Label::primary(
                        method.declaration_span,
                        "return type mismatch",
                    ))
                    .with_label(Label::secondary(
                        req.declaration_span,
                        "required return type declared here",
                    )),
                );
            }
        }
    }

    /// A generic requirement is met by a method with as many type
    /// parameters: rename the method's binders positionally to the
    /// requirement's, so the ordinary signature comparison that follows is
    /// alpha-equivalence, and require every bound of the method to be
    /// promised by the requirement's bounds on the same parameter (a weaker
    /// or equal implementation conforms). `false` after reporting a
    /// mismatch, which ends the check of this requirement.
    fn conform_generic_requirement(
        &mut self,
        method: &mut MethodInfo,
        req: &crate::semantic::symbols::InterfaceMethodInfo,
        iface: &str,
    ) -> bool {
        if method.type_params.is_empty() && req.type_params.is_empty() {
            return true;
        }
        if method.type_params.len() != req.type_params.len() {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "method `{}` declares {} type parameter(s), but interface `{iface}` requires {}",
                        req.name,
                        method.type_params.len(),
                        req.type_params.len()
                    ),
                )
                .with_label(Label::primary(
                    method.declaration_span,
                    "type parameter count differs",
                ))
                .with_label(Label::secondary(
                    req.declaration_span,
                    "required by this interface method",
                ))
                .with_note(
                    "a generic requirement is met only by a method with the same number of type parameters",
                ),
            );
            return false;
        }
        let renaming: HashMap<String, Type> = method
            .type_params
            .iter()
            .zip(&req.type_params)
            .map(|(own, required)| (own.clone(), Type::Named(required.clone())))
            .collect();
        let rename = |ty: &Type| crate::semantic::generic_inference::substitute(ty, &renaming);
        for ty in &mut method.params {
            *ty = rename(ty);
        }
        for param in &mut method.param_infos {
            param.ty = rename(&param.ty);
        }
        method.return_type = rename(&method.return_type);
        let required_bounds = |parameter: &str| {
            req.bounds
                .iter()
                .find(|(name, _)| name == parameter)
                .map_or(&[][..], |(_, bounds)| bounds.as_slice())
        };
        for (own, bounds) in &method.bounds {
            let Some(index) = method.type_params.iter().position(|p| p == own) else {
                continue;
            };
            let parameter = &req.type_params[index];
            let promised = required_bounds(parameter);
            for bound in bounds {
                let bound = rename(bound);
                let met = promised.iter().any(|have| {
                    self.same_type_identity(have, &bound)
                        || match (have, &bound) {
                            (Type::Named(child), Type::Named(parent)) => {
                                self.interface_extends(child, parent)
                            }
                            _ => false,
                        }
                });
                if !met {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0201,
                            format!(
                                "method `{}` requires `{parameter}: {}`, which interface `{iface}` does not promise",
                                req.name,
                                self.diagnostic_type_name(&bound)
                            ),
                        )
                        .with_label(Label::primary(
                            method.declaration_span,
                            "bound is stronger than the requirement's",
                        ))
                        .with_label(Label::secondary(
                            req.declaration_span,
                            "required by this interface method",
                        ))
                        .with_help(
                            "an implementation may only drop bounds; add the bound to the interface method or remove it here",
                        ),
                    );
                    return false;
                }
            }
        }
        true
    }

    /// E0423 for the class `extends` cycle `cycle` found on `c`'s base chain.
    ///
    /// Every member of a cycle finds the same cycle from its own declaration,
    /// so the first member checked reports it, labelling every other member,
    /// and later members stay silent. `cycle` starts at `c` whenever `c` is a
    /// member (the walk began there), which keeps the note in declaration
    /// order: `A extends B extends A`.
    fn report_class_extends_cycle(&mut self, c: &ClassDecl, cycle: &[String]) {
        let Some(first) = cycle.first() else {
            return;
        };
        let own_name = self
            .symbols
            .lookup_class(&c.name)
            .map(|info| info.name.clone())
            .unwrap_or_else(|| c.name.clone());
        if *first != own_name
            || cycle
                .iter()
                .any(|member| self.reported_class_cycles.contains(member))
        {
            return;
        }
        self.reported_class_cycles.extend(cycle.iter().cloned());
        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E0423,
            format!("cyclic class inheritance involving `{}`", c.name),
        )
        .with_label(Label::primary(
            c.span,
            "class cannot transitively extend itself",
        ));
        // Members are canonical (`m::Circle` inside module `m`); spell the
        // ones declared in this module the way its source does.
        let module_prefix = self.module_path.as_ref().map(QualifiedName::prefix);
        let display = |member: &str| -> String {
            module_prefix
                .as_deref()
                .and_then(|prefix| member.strip_prefix(prefix))
                .unwrap_or(member)
                .to_string()
        };
        for member in cycle.iter().skip(1) {
            if let Some(info) = self.symbols.lookup_class(member) {
                diagnostic = diagnostic.with_label(Label::secondary(
                    info.declaration_span,
                    format!("`{}` is part of the cycle", display(member)),
                ));
            }
        }
        let mut path = cycle
            .iter()
            .map(|member| display(member))
            .collect::<Vec<_>>();
        path.push(display(first));
        self.push(
            diagnostic
                .with_note(format!("inheritance cycle: {}", path.join(" extends ")))
                .with_help("remove one `extends` so the chain ends at a class with no base"),
        );
    }

    pub(super) fn check_class_inheritance(&mut self, c: &ClassDecl) {
        for method in &c.methods {
            if !method.type_params.is_empty() && method.is_open() {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0701,
                        format!(
                            "method `{}` declares its own type parameters and cannot be `open`; such methods are statically dispatched",
                            method.name
                        ),
                    )
                    .with_label(Label::primary(method.span, "method with type parameters declared `open`"))
                    .with_help(
                        "make the method non-generic or move the varying type to the class",
                    ),
                );
            }
        }
        let Some(base_name) = c.base_class.as_ref().map(type_path_name) else {
            for method in &c.methods {
                if method.is_override() {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0702,
                            format!(
                                "method `{}` is marked `override`, but `{}` has no base class",
                                method.name, c.name
                            ),
                        )
                        .with_label(Label::primary(method.span, "nothing to override"))
                        .with_help("remove `override` or add a base class with a matching method"),
                    );
                }
            }
            return;
        };

        if !self.check_source_type_name(&base_name, c.span) {
            return;
        }
        match self.symbols.lookup_class(&base_name).cloned() {
            None => {
                // A class may not extend an interface; that is what `implements` is for.
                if self.symbols.lookup_interface(&base_name).is_some() {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0201,
                            format!("`{base_name}` is an interface and cannot be extended"),
                        )
                        .with_label(Label::primary(c.span, "cannot `extends` an interface"))
                        .with_help(format!("use `implements {base_name}` instead of `extends`")),
                    );
                    return;
                }
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0350,
                        format!("base class `{}` not found", base_name),
                    )
                    .with_label(Label::primary(c.span, "unknown base class")),
                );
                return;
            }
            Some(base) => {
                // A base chain that never reaches a root makes every hierarchy
                // question below meaningless: a class would "override" its own
                // methods and "hide" its own statics. The cycle is the one
                // diagnostic such a class gets, ahead of E0701, and a class
                // that merely extends into a cycle says nothing of its own
                // (class cycle detection → E0423).
                if let Some(cycle) = self.class_extends_cycle(&c.name) {
                    self.report_class_extends_cycle(c, &cycle);
                    return;
                }
                if !base.is_open {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0701,
                            format!("class `{}` is not open for inheritance", base_name),
                        )
                        .with_label(Label::primary(c.span, "cannot extend this class"))
                        .with_label(Label::secondary(
                            base.declaration_span,
                            "base class defined here",
                        ))
                        .with_help(format!(
                            "declare the base class as `open class {}`",
                            base.name
                        )),
                    );
                }
            }
        }

        // Static members are non-virtual: a subclass may not redefine (hide) a
        // static member inherited from a base class (static member support §16.3 → E0351).
        for method in &c.methods {
            if method.is_static()
                && let Some((owner, _)) = self.lookup_method_in_hierarchy(&base_name, &method.name)
            {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0351,
                        format!(
                            "static member `{}::{}` hides inherited static member `{}::{}`",
                            c.name, method.name, owner, method.name
                        ),
                    )
                    .with_label(Label::primary(
                        method.span,
                        "hides an inherited static member",
                    ))
                    .with_help("use a different name"),
                );
            }
        }
        for field in &c.fields {
            if field.is_static()
                && let Some((owner, _)) =
                    self.lookup_static_prop_in_hierarchy(&base_name, &field.name)
            {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0351,
                        format!(
                            "static member `{}::{}` hides inherited static member `{}::{}`",
                            c.name, field.name, owner, field.name
                        ),
                    )
                    .with_label(Label::primary(
                        field.span,
                        "hides an inherited static member",
                    ))
                    .with_help("use a different name"),
                );
            }
        }

        for method in &c.methods {
            // Static methods participate in the class namespace but are not
            // inherited/overridable like instance methods, so skip override
            // validation for them. Instance methods are still validated.
            if method.is_static() {
                continue;
            }
            let inherited = self.lookup_method_in_ancestors(&base_name, &method.name);
            if !method.is_interface_default
                && let Some((owner, base_method)) = &inherited
                && !base_method.type_params.is_empty()
            {
                // An inherited generic method is final: statically dispatched,
                // so no subclass method may take its name.
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0701,
                        format!(
                            "method `{}` would hide method `{owner}::{}`, which declares its own type parameters",
                            method.name, method.name
                        ),
                    )
                    .with_label(Label::primary(
                        method.span,
                        "hides an inherited method with its own type parameters",
                    ))
                    .with_label(Label::secondary(
                        base_method.declaration_span,
                        "method with type parameters defined here",
                    ))
                    .with_help("methods with their own type parameters are statically dispatched; use a different name"),
                );
                continue;
            }
            if !method.type_params.is_empty() && method.is_override() {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0701,
                        format!(
                            "method `{}` declares its own type parameters and cannot override; such methods are statically dispatched",
                            method.name
                        ),
                    )
                    .with_label(Label::primary(method.span, "method with type parameters declared `override`"))
                    .with_help(
                        "make the method non-generic or move the varying type to the class",
                    ),
                );
                continue;
            }
            match (method.is_override(), inherited) {
                (false, Some((owner, _))) => {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0702,
                            format!(
                                "method `{}` overrides `{}` but is missing `override`",
                                method.name, owner
                            ),
                        )
                        .with_label(Label::primary(method.span, "missing `override`"))
                        .with_help(format!("write `override fn {}`", method.name)),
                    );
                }
                (true, None) => {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0702,
                            format!(
                                "method `{}` is marked `override`, but no inherited method exists",
                                method.name
                            ),
                        )
                        .with_label(Label::primary(method.span, "no matching base method"))
                        .with_help("remove `override` or add a matching method to the base class"),
                    );
                }
                (true, Some((owner, base_method))) => {
                    if !base_method.is_open {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0701,
                                format!(
                                    "method `{}` in `{}` is not open for override",
                                    method.name, owner
                                ),
                            )
                            .with_label(Label::primary(method.span, "cannot override"))
                            .with_label(Label::secondary(
                                base_method.declaration_span,
                                "base method defined here",
                            ))
                            .with_help(format!(
                                "declare the base method as `open fn {}`",
                                method.name
                            )),
                        );
                    }

                    let mut method_params = Vec::with_capacity(method.params.len());
                    for param in &method.params {
                        method_params.push(self.normalize_type(&param.ty, param.type_span));
                    }
                    let method_return_type = self.normalize_type(&method.return_type, method.span);
                    let actual_call_return_type = method_return_type.clone();
                    let base_call_return_type = method_call_return_type(&base_method);
                    // Identity, not spelling: an imported base class's signature
                    // names types as its provider resolved them.
                    if method.receiver_mutable != base_method.receiver_mutable
                        || method_params.len() != base_method.params.len()
                        || method.params.len() != base_method.param_infos.len()
                        || !method
                            .params
                            .iter()
                            .zip(&base_method.param_infos)
                            .all(|(a, b)| param_modes_match(&a.mode, &b.mode))
                        || !method_params
                            .iter()
                            .zip(&base_method.params)
                            .all(|(a, b)| self.same_type_identity(b, a))
                        || !self
                            .same_type_identity(&base_call_return_type, &actual_call_return_type)
                    {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0201,
                                format!(
                                    "override `{}` does not match the inherited method signature",
                                    method.name
                                ),
                            )
                            .with_label(Label::primary(method.span, "signature mismatch"))
                            .with_label(Label::secondary(
                                base_method.declaration_span,
                                "inherited signature defined here",
                            ))
                            .with_help(
                                "use the same parameter and return types as the base method",
                            ),
                        );
                    }
                }
                (false, None) => {}
            }
        }
    }

    pub(super) fn check_method(&mut self, m: &MethodDecl, class: &ClassDecl, receiver_ty: &Type) {
        let start = self.errors.len();
        self.query_body(m.body.id, m, |checker| {
            checker.check_method_body(m, class, receiver_ty)
        });
        crate::diagnostics::checking::Stage::body(
            &mut self.errors[start..],
            m.span,
            &class.name,
            || {
                crate::semantic::ids::FunctionId::method(
                    crate::semantic::ids::TypeId::local(&class.name),
                    &m.name,
                )
            },
        );
    }

    fn check_method_body(&mut self, m: &MethodDecl, class: &ClassDecl, receiver_ty: &Type) {
        let class_name = class.name.as_str();
        let return_type = self.normalize_type(&m.return_type, m.span);
        let param_types = self.normalize_param_types(&m.params);
        self.validate_type(&return_type, m.span);
        for (param, ty) in m.params.iter().zip(param_types.iter()) {
            self.validate_type(ty, param.type_span);
        }
        // Keep private/protected ownership aligned with the receiver binding.
        let owner = match receiver_ty {
            Type::Named(name) => name,
            _ => &class.name,
        };
        let previous_class = self.local.current_class.replace(owner.clone());
        let previous_effect_callable =
            self.local
                .current_effect_callable
                .replace(FunctionId::method(
                    TypeId::local(class_name),
                    m.name.as_str(),
                ));
        let previous_static_method = self.local.in_static_method;
        self.local.in_static_method = m.is_static();
        self.local.current_return_type = return_type.clone();
        self.prepare_array_parameters(
            m.body.id,
            m.span,
            &m.params,
            (!m.is_static()).then_some(m.span),
        );
        self.symbols.push_scope();

        // The parser requires an explicit receiver and removes it from user
        // parameters. Bind it to the enclosing class here. Static methods get
        // no `self`; references to it there are E0550.
        if !m.is_static() {
            self.define_var(
                "self".to_string(),
                VarInfo {
                    ty: receiver_ty.clone(),
                    mutable: m.receiver_mutable,
                    is_param: true,
                    declaration_span: m.span,
                },
            );
        }

        for (param, ty) in m.params.iter().zip(param_types.iter()) {
            self.define_var(
                param.name.clone(),
                VarInfo {
                    ty: ty.clone(),
                    mutable: matches!(&param.mode, ParamMode::Reference { mutable: true, .. }),
                    is_param: true,
                    declaration_span: param.span,
                },
            );
        }

        // Bundled Array storage primitives enforce element capabilities at
        // each call through StorageFlow. Their implementation parameter is
        // the stored element, not a second read-only array borrowing boundary.
        if class
            .abi_storage
            .as_ref()
            .is_some_and(|ty| builtin_types::is(ty, builtin_types::BuiltinTypeId::Array))
            && let Some(crate::semantic::intrinsics::StorageFlow::StoreArgument(index)) =
                crate::stdlib_schema::array_storage_flow(&m.name, m.params.len(), m.is_static())
            && let Some(param) = m.params.get(index)
        {
            self.local
                .array_access
                .storage_implementation_input(param.span);
        }

        let recursion_errors = self.error_generation;
        self.check_block(&m.body);
        // An open receiver can dispatch to a subclass outside this module.
        if self.error_generation == recursion_errors && !m.is_open() {
            self.warn_unconditional_recursion(&m.body, m.span);
        }
        self.warn_unused_spawned_tasks(&m.body);
        self.check_all_paths_return(
            &m.body,
            &return_type,
            m.span,
            ReturnSite::Method {
                class: class_name,
                name: m.name.as_str(),
            },
        );
        self.symbols.pop_scope();
        self.local.current_class = previous_class;
        self.local.current_effect_callable = previous_effect_callable;
        self.local.in_static_method = previous_static_method;
    }

    pub(super) fn check_function(&mut self, f: &FunctionDecl) {
        let start = self.errors.len();
        self.query_body(f.body.id, f, |checker| checker.check_function_body(f));
        crate::diagnostics::checking::Stage::body(
            &mut self.errors[start..],
            f.span,
            &f.name,
            || crate::semantic::ids::FunctionId::free(&f.name),
        );
    }

    fn check_function_body(&mut self, f: &FunctionDecl) {
        if f.rust_bridge.is_some() {
            return;
        }
        // Registration already diagnosed an unresolved Array result. Keep
        // its shape during body checking so an empty literal does not
        // produce a second missing-type error or a spurious void mismatch.
        let return_type = if let Type::Named(name) = &f.return_type
            && self
                .imported_collection_aliases
                .get(name)
                .is_some_and(|item| item == "Array")
            && self.symbols.lookup_func(&f.name).is_some_and(|info| {
                info.declaration_span == f.span && Self::is_error_type(&info.return_type)
            }) {
            Type::Array(Box::new(Type::Void))
        } else {
            self.normalize_type(
                &f.return_type,
                f.return_type_span.as_deref().copied().unwrap_or(f.span),
            )
        };
        let param_types: Vec<_> = f
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                // Reuse registration's error marker. A synthetic Array<void>
                // would report another missing element at each use.
                if let Type::Named(name) = &p.ty
                    && self
                        .imported_collection_aliases
                        .get(name)
                        .is_some_and(|item| item == "Array")
                    && self.symbols.lookup_func(&f.name).is_some_and(|info| {
                        info.declaration_span == f.span
                            && info.params.get(i).is_some_and(Self::is_error_type)
                    })
                {
                    Self::error_type()
                } else {
                    self.normalize_type(&p.ty, p.type_span)
                }
            })
            .collect();
        self.validate_type(
            &return_type,
            f.return_type_span.as_deref().copied().unwrap_or(f.span),
        );
        for (param, ty) in f.params.iter().zip(param_types.iter()) {
            self.validate_type(ty, param.type_span);
        }
        let previous_effect_callable = self
            .local
            .current_effect_callable
            .replace(FunctionId::free(f.name.as_str()));
        self.local.current_return_type = return_type.clone();
        self.prepare_array_parameters(f.body.id, f.span, &f.params, None);
        self.symbols.push_scope();
        for (param, ty) in f.params.iter().zip(param_types.iter()) {
            self.define_var(
                param.name.clone(),
                VarInfo {
                    ty: ty.clone(),
                    mutable: matches!(&param.mode, ParamMode::Reference { mutable: true, .. }),
                    is_param: true,
                    declaration_span: param.span,
                },
            );
        }
        for param in &f.params {
            if param.sending {
                self.local.array_access.transferred(param.span);
            }
        }
        self.bind_array_inputs(f);
        self.check_contracts(f, &return_type);
        let sending_params: Vec<String> = f
            .params
            .iter()
            .filter(|p| p.sending)
            .map(|p| p.name.clone())
            .collect();
        let sending_return = super::signature::sending_function(f);
        let previous_sending = std::mem::replace(
            &mut self.local.sending_body,
            (sending_return || !sending_params.is_empty()).then_some((
                f.body.id,
                sending_return,
                sending_params,
            )),
        );
        let recursion_errors = self.error_generation;
        self.check_block(&f.body);
        if self.error_generation == recursion_errors {
            self.warn_unconditional_recursion(&f.body, f.span);
        }
        self.warn_unused_spawned_tasks(&f.body);
        self.local.sending_body = previous_sending;
        // Entry-point status comes from WHICH PROGRAM this is, never from the
        // name: a module's `main` is called and compiled like any other
        // function.
        let site = if self.entry_program && f.name == "main" {
            ReturnSite::EntryMain
        } else {
            ReturnSite::Function(f.name.as_str())
        };
        self.check_all_paths_return(&f.body, &return_type, f.span, site);
        self.symbols.pop_scope();
        self.local.current_effect_callable = previous_effect_callable;
    }
}
