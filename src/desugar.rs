//! AST-to-AST desugaring passes that run after module resolution.

use crate::parser::ast::Modifiers;
use crate::qualified_name::QualifiedName;
use crate::semantic::ids::is_self_type_name;
use crate::{diagnostics, module, parser};

#[cfg(test)]
thread_local! {
    static PROVIDER_SIGNATURE_NAMES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Result of desugaring the entry program and its resolved modules.
pub struct DesugarOutput {
    pub diagnostics: Vec<diagnostics::Diagnostic>,
}

/// Composes interface inheritance and injects inherited default methods.
pub struct DesugarPass;

impl DesugarPass {
    pub fn run(
        program: &mut parser::ast::Program,
        modules: &mut [module::ResolvedModule],
    ) -> DesugarOutput {
        Self::run_resolved(program, modules, None)
    }

    pub(crate) fn run_resolved(
        program: &mut parser::ast::Program,
        modules: &mut [module::ResolvedModule],
        dependencies: Option<&crate::compiler_db::dependencies::ModuleDependencies>,
    ) -> DesugarOutput {
        let package_aware = dependencies.is_some();
        let resolve = |program: &parser::ast::Program| {
            let Some(dependencies) = dependencies else {
                return program.imports.clone();
            };
            let paths = dependencies.paths_for(program);
            program
                .imports
                .iter()
                .map(|import| {
                    let mut resolved = import.clone();
                    let (target, item) = if let Some(&target) = paths.get(&import.path) {
                        (Some(target), None)
                    } else if let Some((parent, item)) =
                        QualifiedName::new(&import.path).split_last()
                    {
                        (paths.get(parent).copied(), Some(item))
                    } else {
                        (None, None)
                    };
                    if let Some(target) = target {
                        resolved.alias = Some(import.alias.clone().unwrap_or_else(|| {
                            QualifiedName::new(&import.path).last_segment().to_string()
                        }));
                        resolved.path = match item {
                            Some(item) => {
                                QualifiedName::join(modules[target].registration_name(), item)
                            }
                            None => modules[target].registration_name().to_string(),
                        };
                    }
                    resolved
                })
                .collect()
        };
        let entry_imports = resolve(program);
        let module_imports: Vec<_> = modules
            .iter()
            .map(|module| resolve(&module.program))
            .collect();
        let iface_index = build_module_iface_index_with_imports(modules, &module_imports);
        let default_index = build_module_default_methods(modules, &iface_index);
        let class_shape_index = build_module_class_shapes_with_imports(
            modules,
            &default_index,
            &module_imports,
            package_aware,
        );
        let iface_groups = group_module_names(&iface_index);
        let default_groups = group_module_names(&default_index);
        let class_groups = group_module_names(&class_shape_index);
        // Only reached dependency metadata belongs in a package unit's view.
        // Avoid copying every other package's declarations into disconnected units.
        let names: Vec<_> = modules
            .iter()
            .map(|m| m.registration_name().to_string())
            .collect();
        let entry_scope = dependencies.map(|dependencies| {
            let paths = dependencies.paths_for(program);
            let roots = program.imports.iter().filter_map(|import| {
                paths.get(&import.path).copied().or_else(|| {
                    let (parent, _) = QualifiedName::new(&import.path).split_last()?;
                    paths.get(parent).copied()
                })
            });
            dependencies
                .reachable(roots)
                .into_iter()
                .map(|id| names[id].as_str())
                .collect::<Vec<_>>()
        });
        let module_scope = |unit| {
            dependencies.map(|dependencies| {
                dependencies
                    .reachable(dependencies.direct(unit).unwrap_or(&[]).iter().copied())
                    .into_iter()
                    .map(|id| names[id].as_str())
                    .collect::<Vec<_>>()
            })
        };
        let entry_ifaces = augment_resolved_imports(
            &iface_index,
            &iface_groups,
            &entry_imports,
            package_aware,
            entry_scope.as_deref(),
        );
        let entry_defaults = augment_resolved_imports(
            &default_index,
            &default_groups,
            &entry_imports,
            package_aware,
            entry_scope.as_deref(),
        );
        let entry_class_shapes = augment_resolved_imports(
            &class_shape_index,
            &class_groups,
            &entry_imports,
            package_aware,
            entry_scope.as_deref(),
        );

        let mut diagnostics =
            resolve_interface_inheritance(program, &entry_ifaces, &entry_class_shapes);
        let mut default_diagnostics = Vec::new();
        for (module, imports) in modules.iter_mut().zip(&module_imports) {
            let scope = module_scope(module.id);
            let module_ifaces = augment_resolved_imports(
                &iface_index,
                &iface_groups,
                imports,
                package_aware,
                scope.as_deref(),
            );
            let module_class_shapes = augment_resolved_imports(
                &class_shape_index,
                &class_groups,
                imports,
                package_aware,
                scope.as_deref(),
            );
            diagnostics.extend(resolve_interface_inheritance(
                &mut module.program,
                &module_ifaces,
                &module_class_shapes,
            ));
            let module_defaults = augment_resolved_imports(
                &default_index,
                &default_groups,
                imports,
                package_aware,
                scope.as_deref(),
            );
            default_diagnostics.extend(inject_default_interface_methods(
                &mut module.program,
                &module_defaults,
                &module_ifaces,
                &module_class_shapes,
            ));
        }

        diagnostics.extend(inject_default_interface_methods(
            program,
            &entry_defaults,
            &entry_ifaces,
            &entry_class_shapes,
        ));
        diagnostics.extend(default_diagnostics);
        DesugarOutput { diagnostics }
    }
}

/// Interface inheritance index: interface name -> (direct super names, own
/// method declarations). Built per program, optionally enriched with the
/// module-qualified interfaces of every imported module so cross-module
/// `extends` / `implements` resolve.
type IfaceIndex =
    std::collections::HashMap<String, (Vec<String>, Vec<parser::ast::InterfaceMethodDecl>)>;

/// Snapshot-scoped summaries. References avoid cloning default bodies while
/// merging; materialization happens only at the AST ownership boundary.
#[derive(Default)]
struct IfaceComposition<'a> {
    completed:
        std::collections::HashMap<&'a str, Vec<(&'a parser::ast::InterfaceMethodDecl, &'a str)>>,
    invalid: std::collections::HashSet<&'a str>,
    related_supers: std::collections::HashMap<String, std::collections::HashSet<String>>,
    #[cfg(test)]
    relationship_expansions: usize,
    #[cfg(test)]
    expanded: usize,
    #[cfg(test)]
    merged: usize,
}

impl<'a> IfaceComposition<'a> {
    fn new(snap: &'a IfaceIndex) -> Self {
        // Remove leaves toward their dependents. The remaining vertices are
        // precisely cycles and interfaces reaching a cycle. Invalid declarations
        // retain only own methods; the checker still diagnoses their unchanged
        // extends clauses. This avoids enumerating paths before E0423.
        let mut remaining = std::collections::HashMap::new();
        let mut dependents: std::collections::HashMap<&str, Vec<&str>> =
            std::collections::HashMap::new();
        let mut ready = Vec::new();
        for (name, (supers, _)) in snap {
            let mut count = 0;
            for sup in supers {
                if snap.contains_key(sup) {
                    count += 1;
                    dependents.entry(sup).or_default().push(name);
                }
            }
            remaining.insert(name.as_str(), count);
            if count == 0 {
                ready.push(name.as_str());
            }
        }
        while let Some(name) = ready.pop() {
            if let Some(children) = dependents.get(name) {
                for child in children {
                    let count = remaining
                        .get_mut(child)
                        .expect("every dependent interface has a remaining-super count");
                    *count -= 1;
                    if *count == 0 {
                        ready.push(child);
                    }
                }
            }
        }
        let invalid: std::collections::HashSet<_> = remaining
            .into_iter()
            .filter_map(|(name, count)| (count != 0).then_some(name))
            .collect();
        let mut result = Self {
            invalid,
            ..Self::default()
        };
        for &name in &result.invalid {
            let mut methods = Vec::new();
            let mut positions = std::collections::HashMap::new();
            for method in &snap[name].1 {
                if let Some(&position) = positions.get(&method.name) {
                    methods[position] = (method, name);
                } else {
                    positions.insert(&method.name, methods.len());
                    methods.push((method, name));
                }
            }
            result.completed.insert(name, methods);
        }
        result
    }

    fn related(&mut self, name: &str, other: &str, snap: &IfaceIndex) -> bool {
        if name == other {
            return true;
        }
        for root in [name, other] {
            if !self.related_supers.contains_key(root) {
                let mut supers = Vec::new();
                let visits = iface_all_supers(
                    root,
                    snap,
                    &mut std::collections::HashSet::new(),
                    &mut supers,
                );
                #[cfg(test)]
                {
                    self.relationship_expansions += visits;
                }
                #[cfg(not(test))]
                let _ = visits;
                self.related_supers
                    .insert(root.to_string(), supers.into_iter().collect());
            }
        }
        self.related_supers[name].contains(other) || self.related_supers[other].contains(name)
    }

    fn compose(
        &mut self,
        name: &'a str,
        snap: &'a IfaceIndex,
    ) -> Vec<(&'a parser::ast::InterfaceMethodDecl, &'a str)> {
        struct Frame<'a> {
            name: &'a str,
            next_super: usize,
            methods: Vec<(&'a parser::ast::InterfaceMethodDecl, &'a str)>,
            positions: std::collections::HashMap<&'a str, usize>,
        }
        impl<'a> Frame<'a> {
            fn new(name: &'a str) -> Self {
                Self {
                    name,
                    next_super: 0,
                    methods: Vec::new(),
                    positions: std::collections::HashMap::new(),
                }
            }
            fn merge(&mut self, method: &'a parser::ast::InterfaceMethodDecl, origin: &'a str) {
                if let Some(&position) = self.positions.get(method.name.as_str()) {
                    self.methods[position] = (method, origin);
                } else {
                    self.positions.insert(&method.name, self.methods.len());
                    self.methods.push((method, origin));
                }
            }
        }
        if let Some(summary) = self.completed.get(name) {
            return summary.clone();
        }
        let mut active = std::collections::HashSet::from([name]);
        let mut stack = vec![Frame::new(name)];
        while let Some(frame) = stack.last_mut() {
            if let Some(sup) = snap
                .get(frame.name)
                .and_then(|(supers, _)| supers.get(frame.next_super))
            {
                frame.next_super += 1;
                if active.contains(sup.as_str()) {
                    unreachable!("cycle prepass excludes invalid roots");
                } else if let Some(summary) = self.completed.get(sup.as_str()) {
                    for &(method, origin) in summary {
                        frame.merge(method, origin);
                        #[cfg(test)]
                        {
                            self.merged += 1;
                        }
                    }
                } else {
                    active.insert(sup.as_str());
                    stack.push(Frame::new(sup));
                }
                continue;
            }
            let mut frame = stack
                .pop()
                .expect("the active composition frame remains on the stack");
            #[cfg(test)]
            {
                self.expanded += 1;
            }
            if let Some((_, own)) = snap.get(frame.name) {
                for method in own {
                    frame.merge(method, frame.name);
                    #[cfg(test)]
                    {
                        self.merged += 1;
                    }
                }
            }
            active.remove(frame.name);
            self.completed.insert(frame.name, frame.methods.clone());
            if let Some(parent) = stack.last_mut() {
                for (method, origin) in frame.methods {
                    parent.merge(method, origin);
                    #[cfg(test)]
                    {
                        self.merged += 1;
                    }
                }
            } else {
                return frame.methods;
            }
        }
        unreachable!()
    }

    fn methods(
        &mut self,
        name: &'a str,
        snap: &'a IfaceIndex,
    ) -> Vec<parser::ast::InterfaceMethodDecl> {
        self.compose(name, snap)
            .into_iter()
            .map(|(method, _)| method.clone())
            .collect()
    }
}

/// Transitive super-interface names of `name` (in discovery order).
fn iface_all_supers(
    name: &str,
    snap: &IfaceIndex,
    visiting: &mut std::collections::HashSet<String>,
    out: &mut Vec<String>,
) -> usize {
    enum Step<'a> {
        Enter(&'a str),
        Super(&'a str),
        Leave(&'a str),
    }
    let mut work = vec![Step::Enter(name)];
    let mut seen: std::collections::HashSet<String> = out.iter().cloned().collect();
    let mut completed = std::collections::HashSet::new();
    let mut expanded = 0;
    while let Some(step) = work.pop() {
        match step {
            Step::Super(name) => {
                if seen.insert(name.to_string()) {
                    out.push(name.to_string());
                }
                work.push(Step::Enter(name));
            }
            Step::Enter(name) => {
                if completed.contains(name) || !visiting.insert(name.to_string()) {
                    continue;
                }
                expanded += 1;
                work.push(Step::Leave(name));
                if let Some((supers, _)) = snap.get(name) {
                    work.extend(supers.iter().rev().map(|sup| Step::Super(sup)));
                }
            }
            Step::Leave(name) => {
                visiting.remove(name);
                completed.insert(name);
            }
        }
    }
    expanded
}

fn iface_inherited_default_conflicts<'a>(
    iface_name: &str,
    iface_span: diagnostics::Span,
    extends: &'a [String],
    own_methods: &[parser::ast::InterfaceMethodDecl],
    snap: &'a IfaceIndex,
    composition: &mut IfaceComposition<'a>,
) -> Vec<diagnostics::Diagnostic> {
    use diagnostics::{Diagnostic, ErrorCode, Label, Severity};
    use std::collections::{HashMap, HashSet};

    struct DefaultProvider {
        origin: String,
    }

    if extends.len() < 2 || composition.invalid.contains(iface_name) {
        return Vec::new();
    }

    let own_method_names: HashSet<&str> = own_methods.iter().map(|m| m.name.as_str()).collect();
    let mut inherited_defaults: HashMap<String, Vec<DefaultProvider>> = HashMap::new();
    let mut provider_keys = HashSet::new();

    for sup in extends {
        for (method, origin) in composition.compose(sup, snap) {
            if method.default_body.is_none() || own_method_names.contains(method.name.as_str()) {
                continue;
            }
            let providers = inherited_defaults.entry(method.name.clone()).or_default();
            // A snapshot has one effective declaration per (origin, method).
            if !provider_keys.insert((method.name.as_str(), origin)) {
                continue;
            }
            providers.push(DefaultProvider {
                origin: origin.to_string(),
            });
        }
    }

    let mut diags = Vec::new();
    for (method_name, providers) in inherited_defaults {
        'method: for (idx, left) in providers.iter().enumerate() {
            for right in providers.iter().skip(idx + 1) {
                if composition.related(&left.origin, &right.origin, snap) {
                    continue;
                }
                diags.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0425,
                        format!(
                            "interface `{iface_name}` inherits conflicting default method `{method_name}` from interfaces `{}` and `{}`",
                            left.origin, right.origin
                        ),
                    )
                    .with_label(Label::primary(
                        iface_span,
                        "ambiguous inherited default method",
                    ))
                    .with_help(format!(
                        "declare `{method_name}` in `{iface_name}` to choose a default or require implementors to override it"
                    )),
                );
                break 'method;
            }
        }
    }
    diags
}

/// Build the module-qualified interface index across every imported module:
/// `mod::Iface -> (qualified supers, own methods)`. A same-module super name is
/// qualified to `mod::Super`; an already-qualified super is kept as written.
/// This lets a class in one module `implements`/`extends` an interface defined
/// in another.
fn build_module_iface_index_with_imports(
    modules: &[module::ResolvedModule],
    imports: &[Vec<parser::ast::ImportDecl>],
) -> IfaceIndex {
    use parser::ast::Item;
    let mut index = IfaceIndex::new();
    for (m, imports) in modules.iter().zip(imports) {
        // A source-local super-interface alias must not escape into a
        // consumer's implements list, including standalone multi-file builds.
        let import_names = import_name_index(imports);
        // Index provider-owned nominal types once, before composing inheritance.
        // Copied signatures must keep their declaring module's identities.
        let local: std::collections::HashSet<&str> = m
            .program
            .items
            .iter()
            .filter_map(|it| match it {
                Item::Interface(i) => Some(i.name.as_str()),
                Item::Class(c) => Some(c.name.as_str()),
                Item::Enum(e) => Some(e.name.as_str()),
                _ => None,
            })
            .collect();
        for it in &m.program.items {
            if let Item::Interface(i) = it {
                let qualified = QualifiedName::join(m.registration_name(), &i.name);
                let supers = i
                    .extends
                    .iter()
                    .map(|s| {
                        if !QualifiedName::new(&s).is_qualified() && local.contains(s.as_str()) {
                            QualifiedName::join(m.registration_name(), s)
                        } else {
                            qualify_imported_name(s, &import_names)
                        }
                    })
                    .collect();
                let bound: std::collections::HashSet<&str> =
                    i.type_params.iter().map(String::as_str).collect();
                // A method's own type parameters shadow module types, as the
                // interface's do.
                let qualify = |ty: &parser::ast::Type, own: &[String]| {
                    ty.map_names(|name| {
                        #[cfg(test)]
                        PROVIDER_SIGNATURE_NAMES.with(|count| count.set(count.get() + 1));
                        if is_self_type_name(name)
                            || bound.contains(name.as_str())
                            || own.contains(name)
                        {
                            name.clone()
                        } else if local.contains(name.as_str()) && !parser::tuples::is_tuple(name) {
                            QualifiedName::join(m.registration_name(), name)
                        } else {
                            qualify_imported_name(name, &import_names)
                        }
                    })
                };
                let mut methods = i.methods.clone();
                for method in &mut methods {
                    let own = method.type_params.clone();
                    method.return_type = qualify(&method.return_type, &own);
                    for param in &mut method.params {
                        param.ty = qualify(&param.ty, &own);
                    }
                    for bound in &mut method.bounds {
                        for ty in &mut bound.interfaces {
                            *ty = qualify(ty, &own);
                        }
                    }
                }
                index.insert(qualified, (supers, methods));
            }
        }
    }
    index
}

fn group_module_names<V>(
    base: &std::collections::HashMap<String, V>,
) -> std::collections::HashMap<&str, Vec<&str>> {
    let mut groups = std::collections::HashMap::<_, Vec<_>>::new();
    for key in base.keys() {
        if let Some((module, _)) = QualifiedName::new(key).split_last() {
            groups.entry(module).or_default().push(key.as_str());
        }
    }
    groups
}

fn augment_resolved_imports<V: Clone>(
    base: &std::collections::HashMap<String, V>,
    groups: &std::collections::HashMap<&str, Vec<&str>>,
    imports: &[parser::ast::ImportDecl],
    package_aware: bool,
    scope: Option<&[&str]>,
) -> std::collections::HashMap<String, V> {
    let mut out = match scope {
        None => base.clone(),
        Some(scope) => scope
            .iter()
            .filter_map(|module| groups.get(module))
            .flatten()
            .map(|&key| (key.to_string(), base[key].clone()))
            .collect(),
    };
    let mut seen = std::collections::HashSet::new();
    for import in imports {
        let access = import
            .alias
            .as_deref()
            .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment());
        if !seen.insert((import.path.as_str(), access)) {
            continue;
        }
        if let Some(value) = base.get(&import.path) {
            out.insert(access.to_string(), value.clone());
        }
        if package_aware && let Some(keys) = groups.get(import.path.as_str()) {
            for &key in keys {
                let (_, item) = QualifiedName::new(&key)
                    .split_last()
                    .expect("module import groups contain qualified item names");
                out.insert(QualifiedName::join(access, item), base[key].clone());
            }
        }
    }
    out
}

fn import_name_index(imports: &[parser::ast::ImportDecl]) -> std::collections::HashMap<&str, &str> {
    imports
        .iter()
        .map(|import| {
            (
                import
                    .alias
                    .as_deref()
                    .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment()),
                import.path.as_str(),
            )
        })
        .collect()
}

fn qualify_imported_name(name: &str, imports: &std::collections::HashMap<&str, &str>) -> String {
    let (head, tail) = QualifiedName::new(name)
        .split_first()
        .map_or((name, None), |(head, tail)| (head, Some(tail)));
    match imports.get(head) {
        Some(path) => tail.map_or_else(
            || (*path).to_string(),
            |tail| QualifiedName::join(path, tail),
        ),
        None => name.to_string(),
    }
}

/// Resolve interface inheritance by desugaring on
/// the AST:
///  1. Compose each interface's method list as `[super methods..., own methods]`
///     (transitively, deduped by name; an own method overrides an inherited one
///     in place, preserving slot order so a sub-interface vtable stays layout-
///     compatible with its super's).
///  2. Expand each class's `implements` clause with the transitive super-
///     interfaces of every interface it implements, so the class is usable as
///     (and gets a vtable for) each super, and conformance covers the full set.
///
/// `external` carries the module-qualified interfaces of every imported module
/// so cross-module `extends` / `implements` resolve, and `external_classes` the
/// base class and `implements` clause of every imported CLASS, so step 2 keeps
/// working when the ancestor that names the interface lives in a module. Must run BEFORE
/// default-method injection.
fn resolve_interface_inheritance(
    program: &mut parser::ast::Program,
    external: &IfaceIndex,
    external_classes: &std::collections::HashMap<String, ClassShape>,
) -> Vec<diagnostics::Diagnostic> {
    use parser::ast::{Item, Type};
    use std::collections::{HashMap, HashSet};

    // name -> (direct supers, own methods): this program's own interfaces (bare
    // names) merged with the qualified interfaces of imported modules.
    let mut snapshot: IfaceIndex = external.clone();
    for it in &program.items {
        if let Item::Interface(i) = it {
            snapshot.insert(i.name.clone(), (i.extends.clone(), i.methods.clone()));
        }
    }

    let mut composition = IfaceComposition::new(&snapshot);
    let mut diags = Vec::new();
    for it in &program.items {
        if let Item::Interface(i) = it {
            diags.extend(iface_inherited_default_conflicts(
                &i.name,
                i.span,
                &i.extends,
                &i.methods,
                &snapshot,
                &mut composition,
            ));
        }
    }

    // class name -> (base class name, directly-implemented interface TYPES), so
    // a subclass can inherit the interfaces its ancestors implement — keeping
    // generic type arguments, e.g. `Into<AppErr>`.
    //
    // Imported classes go in FIRST, under their module-qualified name and every
    // import-alias spelling of it, because an ancestor of a class declared here
    // may live in a module: without them `class EntryParcel extends lib::Parcel`
    // inherited nothing, so no `(EntryParcel, lib::Measured)` vtable was ever
    // emitted and boxing it into that interface produced a box with no methods. This program's
    // own classes are inserted after, so a local
    // declaration always wins over an entry of the same spelling. The imported
    // shapes carry each class's DIRECT `implements` only — they are built before
    // any program's propagation runs — which is why the walk below is transitive
    // over the whole base chain rather than reading one ancestor's finished list.
    let mut class_info: HashMap<String, (Option<String>, Vec<Type>)> = external_classes
        .iter()
        .map(|(name, shape)| (name.clone(), (shape.base.clone(), shape.implements.clone())))
        .collect();
    class_info.extend(program.items.iter().filter_map(|it| match it {
        Item::Class(c) => {
            let base = c.base_class.as_ref().map(|tp| tp.spelling());
            Some((c.name.clone(), (base, c.implements.clone())))
        }
        _ => None,
    }));
    // Nothing to do only when there is neither interface inheritance nor any
    // class with a base class (a subclass may inherit its base's interfaces).
    let own_has_inheritance = program.items.iter().any(|it| match it {
        Item::Interface(i) => !i.extends.is_empty(),
        Item::Class(c) => c.base_class.is_some() || !c.implements.is_empty(),
        _ => false,
    });
    if !own_has_inheritance {
        return diags;
    }

    // Interface TYPES implemented by `class`'s ANCESTORS (transitive base-class
    // chain), preserving generic type args; deduped by interface name.
    fn inherited_class_interfaces(
        class: &str,
        class_info: &HashMap<String, (Option<String>, Vec<Type>)>,
        out: &mut Vec<Type>,
    ) {
        fn iface_name(t: &Type) -> Option<&str> {
            match t {
                Type::Named(n) | Type::Generic(n, _) => Some(n.as_str()),
                _ => None,
            }
        }
        let mut current = class_info.get(class).and_then(|(base, _)| base.clone());
        let mut seen = HashSet::new();
        while let Some(name) = current {
            if !seen.insert(name.clone()) {
                break;
            }
            match class_info.get(&name) {
                Some((base, impls)) => {
                    for iface in impls {
                        let already = iface_name(iface)
                            .map(|n| out.iter().any(|o| iface_name(o) == Some(n)))
                            .unwrap_or(true);
                        if !already {
                            out.push(iface.clone());
                        }
                    }
                    current = base.clone();
                }
                None => break,
            }
        }
    }

    let composed: HashMap<String, Vec<parser::ast::InterfaceMethodDecl>> = program
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Interface(i) => Some(i.name.clone()),
            _ => None,
        })
        .map(|n| {
            let methods = composition.methods(
                snapshot
                    .get_key_value(&n)
                    .expect("local interfaces were inserted into the composition snapshot")
                    .0,
                &snapshot,
            );
            (n, methods)
        })
        .collect();

    for item in &mut program.items {
        match item {
            Item::Interface(i) => {
                if let Some(methods) = composed.get(&i.name) {
                    i.methods = methods.clone();
                }
            }
            Item::Class(c) => {
                let mut implemented: HashSet<String> = c
                    .implements
                    .iter()
                    .filter_map(|t| match t {
                        Type::Named(n) | Type::Generic(n, _) => Some(n.clone()),
                        _ => None,
                    })
                    .collect();
                // Interfaces implemented through the base-class chain are added
                // to this subclass too (preserving generic type args), so it gets
                // its own (class, interface) vtable and is usable as that
                // interface.
                let mut inherited = Vec::new();
                inherited_class_interfaces(&c.name, &class_info, &mut inherited);
                for iface_ty in inherited {
                    if let Type::Named(n) | Type::Generic(n, _) = &iface_ty
                        && implemented.insert(n.clone())
                    {
                        c.implements.push(iface_ty.clone());
                    }
                }
                // Add the transitive super-interfaces of every implemented
                // interface (by name).
                let names: Vec<String> = implemented.iter().cloned().collect();
                for iface in names {
                    let mut supers = Vec::new();
                    iface_all_supers(&iface, &snapshot, &mut HashSet::new(), &mut supers);
                    for sup in supers {
                        // `Send`/`Sync` are compiler-known markers (no methods, no
                        // vtable); a class's Send/Sync-ness is INFERRED, not carried
                        // in its `implements` list. Skipping them here keeps the
                        // transitive marker out of `implements` so the manual-impl
                        // check (E2401) only flags directly-written `implements
                        // Send/Sync`.
                        if sup == "Send" || sup == "Sync" {
                            continue;
                        }
                        if implemented.insert(sup.clone()) {
                            c.implements.push(Type::Named(sup));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    diags
}

/// Default (body-carrying) interface methods, indexed for injection: interface
/// name -> (its generic type-parameter names, its default methods). Built per
/// program and enriched with the qualified interfaces of imported modules.
type DefaultMethodIndex =
    std::collections::HashMap<String, (Vec<String>, Vec<parser::ast::InterfaceMethodDecl>)>;

/// The part of an imported class declaration needed to decide whether a
/// default method is already inherited. Unlike the type checker's full class
/// symbol, this is available during AST desugaring.
#[derive(Clone)]
struct ClassShape {
    base: Option<String>,
    declared: std::collections::HashSet<String>,
    implements: Vec<parser::ast::Type>,
}

/// Substitute interface generic type parameters (and `Self`) in a type. Used so
/// a default method inherited into a class that implements `Box<i64>` has its
/// `T`s replaced by `i64` and `Self` by the class.
fn subst_iface_type(
    ty: &parser::ast::Type,
    map: &std::collections::HashMap<String, parser::ast::Type>,
) -> parser::ast::Type {
    ty.substitute_names(|name| map.get(name).cloned())
}

/// Build the cross-module default-method index: for every interface declared in
/// an imported module, its module-qualified name -> (type params, composed
/// default methods). Composition pulls defaults inherited from super-interfaces
/// too. `iface_index` supplies the qualified inheritance graph.
fn build_module_default_methods(
    modules: &[module::ResolvedModule],
    iface_index: &IfaceIndex,
) -> DefaultMethodIndex {
    use parser::ast::Item;
    let mut composition = IfaceComposition::new(iface_index);
    let mut out = DefaultMethodIndex::new();
    for m in modules {
        for it in &m.program.items {
            if let Item::Interface(i) = it {
                let qualified = QualifiedName::join(m.registration_name(), &i.name);
                let composed = composition.methods(
                    iface_index
                        .get_key_value(&qualified)
                        .expect("module interfaces were indexed before composing their methods")
                        .0,
                    iface_index,
                );
                let with_body: Vec<_> = composed
                    .into_iter()
                    .filter(|mm| mm.default_body.is_some())
                    .collect();
                if !with_body.is_empty() {
                    out.insert(qualified, (i.type_params.clone(), with_body));
                }
            }
        }
    }
    out
}

/// Build module-qualified class shapes for default injection in importers.
///
/// A class's declared method set includes defaults its own `implements` clauses
/// will synthesize later in this pass. This lets an entry subclass inherit that
/// method from an imported base instead of receiving a second copy merely
/// because the base's AST lives in another `Program`.
fn build_module_class_shapes_with_imports(
    modules: &[module::ResolvedModule],
    defaults: &DefaultMethodIndex,
    imports: &[Vec<parser::ast::ImportDecl>],
    package_aware: bool,
) -> std::collections::HashMap<String, ClassShape> {
    use parser::ast::{Item, Type, TypePath};
    use std::collections::{HashMap, HashSet};

    let mut out = HashMap::new();
    for (module, imports) in modules.iter().zip(imports) {
        let import_names = if package_aware {
            import_name_index(imports)
        } else {
            Default::default()
        };
        let local_classes: HashSet<&str> = module
            .program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Class(class) => Some(class.name.as_str()),
                _ => None,
            })
            .collect();
        let local_interfaces: HashSet<&str> = module
            .program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Interface(interface) => Some(interface.name.as_str()),
                _ => None,
            })
            .collect();
        let import_aliases: HashMap<String, String> = imports
            .iter()
            .filter_map(|import| {
                QualifiedName::new(&import.path)
                    .split_last()
                    .map(|(_, item)| {
                        (
                            import.alias.clone().unwrap_or_else(|| item.to_string()),
                            import.path.clone(),
                        )
                    })
            })
            .collect();

        for item in &module.program.items {
            let Item::Class(class) = item else { continue };
            let mut declared: HashSet<String> = class
                .methods
                .iter()
                .map(|method| method.name.clone())
                .collect();
            let mut implements = Vec::with_capacity(class.implements.len());
            for interface_ty in &class.implements {
                let qualified = match interface_ty {
                    Type::Named(name) => {
                        let name = if local_interfaces.contains(name.as_str()) {
                            QualifiedName::join(module.registration_name(), name)
                        } else {
                            import_aliases
                                .get(name)
                                .cloned()
                                .unwrap_or_else(|| qualify_imported_name(name, &import_names))
                        };
                        Type::Named(name)
                    }
                    Type::Generic(name, args) => {
                        let name = if local_interfaces.contains(name.as_str()) {
                            QualifiedName::join(module.registration_name(), name)
                        } else {
                            import_aliases
                                .get(name)
                                .cloned()
                                .unwrap_or_else(|| qualify_imported_name(name, &import_names))
                        };
                        Type::Generic(name, args.clone())
                    }
                    _ => interface_ty.clone(),
                };
                let interface_name = match &qualified {
                    Type::Named(name) | Type::Generic(name, _) => Some(name.as_str()),
                    _ => None,
                };
                if let Some((_, methods)) = interface_name.and_then(|name| defaults.get(name)) {
                    declared.extend(methods.iter().map(|method| method.name.clone()));
                }
                implements.push(qualified);
            }

            let base = class.base_class.as_ref().map(|base| match base {
                TypePath::Local(name) if local_classes.contains(name.as_str()) => {
                    QualifiedName::join(module.registration_name(), name)
                }
                TypePath::Local(name) => import_aliases
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| qualify_imported_name(name, &import_names)),
                TypePath::Qualified(parts) => {
                    qualify_imported_name(&QualifiedName::from_segments(parts), &import_names)
                }
            });
            out.insert(
                QualifiedName::join(module.registration_name(), &class.name),
                ClassShape {
                    base,
                    declared,
                    implements,
                },
            );
        }
    }
    out
}

/// The interfaces, own (bare) and imported (qualified), that declare a
/// generic method.
fn generic_method_interfaces(
    program: &parser::ast::Program,
    external_ifaces: &IfaceIndex,
) -> std::collections::HashSet<String> {
    let mut generic: std::collections::HashSet<String> = external_ifaces
        .iter()
        .filter(|(_, (_, methods))| methods.iter().any(|m| !m.type_params.is_empty()))
        .map(|(name, _)| name.clone())
        .collect();
    for item in &program.items {
        if let parser::ast::Item::Interface(i) = item
            && i.methods.iter().any(|m| !m.type_params.is_empty())
        {
            generic.insert(i.name.clone());
        }
    }
    generic
}

/// Whether `name` declares or inherits a generic method. Memoized, so all
/// queries together walk the interface graph once: O(interfaces + extends
/// edges).
fn bound_only_interface(
    name: &str,
    supers: &IfaceIndex,
    generic: &std::collections::HashSet<String>,
    memo: &mut std::collections::HashMap<String, bool>,
) -> bool {
    if let Some(&known) = memo.get(name) {
        return known;
    }
    // Provisional `false` ends a walk around an `extends` cycle.
    memo.insert(name.to_string(), false);
    let result = generic.contains(name)
        || supers.get(name).is_some_and(|(parents, _)| {
            parents
                .iter()
                .any(|parent| bound_only_interface(parent, supers, generic, memo))
        });
    memo.insert(name.to_string(), result);
    result
}

/// Whether an ancestor class of `class` implements an interface of the family
/// of `iface` (the interface itself or one related to it by `extends`).
fn ancestor_implements_family(
    shapes: &std::collections::HashMap<String, ClassShape>,
    class: &str,
    iface: &str,
    related: &dyn Fn(&str, &str) -> bool,
) -> bool {
    use parser::ast::Type;
    let mut seen = std::collections::HashSet::new();
    let mut current = shapes.get(class).and_then(|s| s.base.clone());
    while let Some(name) = current {
        if !seen.insert(name.clone()) {
            return false;
        }
        let Some(shape) = shapes.get(&name) else {
            return false;
        };
        if shape.implements.iter().any(|t| match t {
            Type::Named(n) | Type::Generic(n, _) => related(n, iface),
            _ => false,
        }) {
            return true;
        }
        current = shape.base.clone();
    }
    false
}

/// Inject default interface methods: for each
/// class, for each interface it implements that defines a method with a default
/// body, if the class does not already declare a method of that name, synthesize
/// a class method whose body is the default. `self` then refers to the concrete
/// class, so sibling interface calls dispatch normally. Generic interface type
/// parameters are substituted from the class's `implements Iface<Args>` clause.
///
/// `external` carries the qualified default methods of imported modules so a
/// class can inherit a default from a cross-module interface. Returns diagnostics
/// for ambiguous defaults (E0425): two independent implemented interfaces that
/// both provide a default for the same method the class does not override.
fn inject_default_interface_methods(
    program: &mut parser::ast::Program,
    external: &DefaultMethodIndex,
    external_ifaces: &IfaceIndex,
    external_class_shapes: &std::collections::HashMap<String, ClassShape>,
) -> Vec<diagnostics::Diagnostic> {
    use diagnostics::{Diagnostic, ErrorCode, Label, Severity};
    use parser::ast::{Item, MethodDecl, Type};
    use std::collections::{HashMap, HashSet};

    // interface name -> (type params, default methods): this program's own
    // interfaces (bare, already inheritance-composed) merged with the qualified
    // defaults of imported modules.
    let mut defaults: DefaultMethodIndex = external.clone();
    for item in &program.items {
        if let Item::Interface(iface) = item {
            let with_body: Vec<_> = iface
                .methods
                .iter()
                .filter(|m| m.default_body.is_some())
                .cloned()
                .collect();
            if !with_body.is_empty() {
                defaults.insert(iface.name.clone(), (iface.type_params.clone(), with_body));
            }
        }
    }
    if defaults.is_empty() {
        return Vec::new();
    }

    // Every non-generic default body is type-checked once, at the interface
    // level, in the scope of the unit that declares the interface
    // (check_interface), so each injected class copy is marked to reuse that
    // record instead of being checked here. A copy from another unit's
    // interface is also lowered and emitted in that unit's scope,
    // so the provider's private helpers and types resolve as they do in the
    // interface. A generic interface's copy stays checkable: its substituted
    // signature is this class's own.

    // Inheritance graph (own bare + imported qualified) for super/sub checks so
    // an inherited default does not count as "ambiguous" with its own super.
    let mut supers_index: IfaceIndex = external_ifaces
        .iter()
        .map(|(name, (supers, _))| (name.clone(), (supers.clone(), Vec::new())))
        .collect();
    for item in &program.items {
        if let Item::Interface(i) = item {
            supers_index.insert(i.name.clone(), (i.extends.clone(), Vec::new()));
        }
    }
    // Interfaces with a generic method, declared or inherited, are
    // bound-only: their defaults are checked per receiving class.
    let generic_ifaces = generic_method_interfaces(program, external_ifaces);
    let mut bound_only_memo: HashMap<String, bool> = HashMap::new();

    let related = |a: &str, b: &str| -> bool {
        if a == b {
            return true;
        }
        let mut sa = Vec::new();
        iface_all_supers(a, &supers_index, &mut HashSet::new(), &mut sa);
        if sa.iter().any(|s| s == b) {
            return true;
        }
        let mut sb = Vec::new();
        iface_all_supers(b, &supers_index, &mut HashSet::new(), &mut sb);
        sb.iter().any(|s| s == a)
    };

    // Base class and, per class, the methods it declares itself plus the
    // interfaces it implements — enough to ask whether an ANCESTOR already ends
    // up with a given method name.
    let mut shapes = external_class_shapes.clone();
    shapes.extend(program.items.iter().filter_map(|it| match it {
        Item::Class(c) => Some((
            c.name.clone(),
            ClassShape {
                base: c.base_class.as_ref().map(|tp| tp.spelling()),
                declared: c.methods.iter().map(|m| m.name.clone()).collect(),
                implements: c.implements.clone(),
            },
        )),
        _ => None,
    }));

    // Does some ancestor CLASS of `class` already end up with `method`, either
    // because it declares one itself or because it implements `iface_ty` — the
    // very same interface, type arguments included — and so receives the same
    // injected copy?
    //
    // `implements` is propagated down an `extends` chain, so
    // without this every class in the chain would receive its own copy of the
    // same default body. Two copies of a method that is neither `open` nor
    // `override` have no vtable slot to disambiguate them, which the backend
    // reports as "no virtual slot but 2 candidate implementations". Injecting
    // only at the topmost class that implements the interface leaves the
    // subclasses to INHERIT it, exactly as they inherit any other base method.
    //
    //
    // The interface type must match exactly: an ancestor implementing
    // `Holder<String>` does not provide the `Holder<i64>` copy this class needs,
    // because the substituted signatures differ.
    let ancestor_provides = |class: &str, iface_ty: &Type, method: &str| -> bool {
        let mut seen: HashSet<String> = HashSet::new();
        let mut current = shapes.get(class).and_then(|s| s.base.clone());
        while let Some(name) = current {
            if !seen.insert(name.clone()) {
                return false;
            }
            let Some(shape) = shapes.get(&name) else {
                return false;
            };
            if shape.declared.contains(method) {
                return true;
            }
            if shape.implements.iter().any(|t| t == iface_ty) {
                return true;
            }
            current = shape.base.clone();
        }
        false
    };

    let mut diags = Vec::new();
    for item in &mut program.items {
        let Item::Class(class) = item else { continue };
        let overridden: HashSet<String> = class.methods.iter().map(|m| m.name.clone()).collect();
        // (providing interface, the synthesized decl), in the order the
        // interfaces were listed and each interface declared its methods. The
        // order these are appended in reaches HIR, the LIR dump and the emitted
        // symbols, so a hash map's arbitrary iteration order made those outputs
        // differ between runs of the same compiler on the same source. The name index keeps
        // the conflict check O(1).
        let mut chosen: Vec<(String, MethodDecl)> = Vec::new();
        let mut chosen_at: HashMap<String, usize> = HashMap::new();
        for iface_ty in &class.implements {
            let (iface_name, type_args): (&str, &[Type]) = match iface_ty {
                Type::Named(n) => (n.as_str(), &[]),
                Type::Generic(n, args) => (n.as_str(), args.as_slice()),
                _ => continue,
            };
            let Some((type_params, methods)) = defaults.get(iface_name) else {
                continue;
            };
            // Substitution map: interface type params -> concrete args, Self -> class.
            let mut subst: HashMap<String, Type> = HashMap::new();
            for (p, a) in type_params.iter().zip(type_args.iter()) {
                subst.insert(p.clone(), a.clone());
            }
            subst.insert("Self".to_string(), class.receiver_type());
            let iface_bound_only = bound_only_interface(
                iface_name,
                &supers_index,
                &generic_ifaces,
                &mut bound_only_memo,
            );
            for dm in methods {
                // The class explicitly overrides this default: nothing to inject.
                if overridden.contains(&dm.name) {
                    continue;
                }
                // A base class already ends up with this method: inherit it.
                if ancestor_provides(&class.name, iface_ty, &dm.name) {
                    continue;
                }
                // A generic default is a statically dispatched, final method:
                // a base that implements the same interface family already
                // has it, and this class inherits it. Conformance checking
                // reports an inherited copy that does not fit this class's
                // instantiation.
                if !dm.type_params.is_empty()
                    && ancestor_implements_family(&shapes, &class.name, iface_name, &related)
                {
                    continue;
                }
                let Some(body) = &dm.default_body else {
                    continue;
                };
                if let Some(&at) = chosen_at.get(&dm.name) {
                    let prev_iface = &chosen[at].0;
                    // Two interfaces providing the same default: only ambiguous if
                    // they are independent (neither extends the other).
                    if !related(prev_iface, iface_name) {
                        diags.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0425,
                                format!(
                                    "class `{}` inherits conflicting default method `{}` from interfaces `{}` and `{}`",
                                    class.name, dm.name, prev_iface, iface_name
                                ),
                            )
                            .with_label(Label::primary(class.span, "ambiguous default method"))
                            .with_help(format!(
                                "override `{}` in `{}` to disambiguate",
                                dm.name, class.name
                            )),
                        );
                    }
                    continue;
                }
                let params = dm
                    .params
                    .iter()
                    .map(|p| {
                        let mut p = p.clone();
                        p.ty = subst_iface_type(&p.ty, &subst);
                        p
                    })
                    .collect();
                chosen_at.insert(dm.name.clone(), chosen.len());
                chosen.push((
                    iface_name.to_string(),
                    MethodDecl {
                        receiver_mutable: dm.receiver_mutable,
                        effect_contracts: dm.effect_contracts.clone(),
                        array_body_optimization: crate::parser::ast::ArrayBodyOptimization::None,
                        constraint: None,
                        type_params: dm.type_params.clone(),
                        bounds: dm
                            .bounds
                            .iter()
                            .map(|bound| crate::parser::ast::TypeBound {
                                interfaces: bound
                                    .interfaces
                                    .iter()
                                    .map(|ty| subst_iface_type(ty, &subst))
                                    .collect(),
                                ..bound.clone()
                            })
                            .collect(),
                        name: dm.name.clone(),
                        modifiers: Modifiers::PUBLIC,
                        params,

                        return_type: subst_iface_type(&dm.return_type, &subst),
                        body: body.clone(),
                        span: dm.span,
                        is_default_injected: type_params.is_empty() && !iface_bound_only,
                        is_interface_default: true,
                    },
                ));
            }
        }
        class.methods.extend(chosen.into_iter().map(|(_, m)| m));
    }
    diags
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;
    use crate::parser::ast::{Item, Type};

    fn index_from_source(source: &str) -> IfaceIndex {
        parse(source)
            .items
            .into_iter()
            .filter_map(|item| match item {
                Item::Interface(i) => Some((i.name, (i.extends, i.methods))),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn repeated_diamonds_have_linear_summary_work() {
        for depth in [8, 16, 32, 64, 128] {
            let mut source = String::from("interface I0 { fn ping(self) -> i64; }\n");
            for i in 1..=depth {
                source += &format!(
                    "interface A{i} extends I{} {{}}\ninterface B{i} extends I{} {{}}\ninterface I{i} extends A{i}, B{i} {{}}\n",
                    i - 1,
                    i - 1
                );
            }
            let index = index_from_source(&source);
            let mut composition = IfaceComposition::new(&index);
            // All roots plus repeated equivalent calls share the same summaries.
            for _ in 0..3 {
                for name in index.keys() {
                    let methods = composition.compose(name, &index);
                    assert_eq!(methods.len(), 1);
                    assert_eq!(methods[0].1, "I0");
                }
            }
            assert_eq!(composition.expanded, 3 * depth + 1);
            assert_eq!(composition.merged, 4 * depth + 1);
            let mut supers = Vec::new();
            let expanded = iface_all_supers(
                &format!("I{depth}"),
                &index,
                &mut std::collections::HashSet::new(),
                &mut supers,
            );
            assert_eq!(expanded, 3 * depth + 1);
            assert_eq!(supers.len(), 3 * depth);
            println!(
                "depth={depth} expanded={} merged={} ancestors={expanded}",
                composition.expanded, composition.merged
            );
            let mut program = parse(&source);
            assert!(
                DesugarPass::run(&mut program, &mut [])
                    .diagnostics
                    .is_empty()
            );
            assert_eq!(
                program
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        Item::Interface(i) => Some(i.methods.len()),
                        _ => None,
                    })
                    .sum::<usize>(),
                3 * depth + 1
            );
        }
    }

    #[test]
    fn cyclic_graph_recovery_and_relationship_queries_are_bounded() {
        for size in [8, 16, 32, 64] {
            let mut index = IfaceIndex::new();
            for i in 0..size {
                index.insert(
                    format!("I{i}"),
                    ((0..size).map(|j| format!("I{j}")).collect(), vec![]),
                );
            }
            index.insert("Valid".into(), (vec![], vec![]));
            let mut composition = IfaceComposition::new(&index);
            assert_eq!(composition.invalid.len(), size);
            for name in index.keys() {
                assert!(composition.compose(name, &index).is_empty());
            }
            assert_eq!(
                composition.expanded, 1,
                "invalid roots never enter composition"
            );

            let mut chain = IfaceIndex::new();
            for i in 0..size {
                chain.insert(
                    format!("I{i}"),
                    (
                        if i == 0 {
                            vec![]
                        } else {
                            vec![format!("I{}", i - 1)]
                        },
                        vec![],
                    ),
                );
            }
            let mut composition = IfaceComposition::new(&chain);
            for _ in 0..3 {
                for i in 0..size {
                    for j in 0..size {
                        assert!(composition.related(&format!("I{i}"), &format!("I{j}"), &chain));
                    }
                }
            }
            assert_eq!(composition.relationship_expansions, size * (size + 1) / 2);
        }
    }

    #[test]
    fn growing_summaries_and_fanout_are_bounded_by_summary_inputs() {
        for size in [8, 16, 32, 64] {
            let mut source = String::new();
            for i in 0..size {
                let extends = if i == 0 {
                    String::new()
                } else {
                    format!(" extends I{}", i - 1)
                };
                source += &format!("interface I{i}{extends} {{ fn m{i}(self) -> i64; }}\n");
            }
            for i in 0..size {
                source += &format!("interface F{i} extends I{} {{}}\n", size - 1);
            }
            let index = index_from_source(&source);
            let mut composition = IfaceComposition::new(&index);
            for name in index.keys() {
                composition.compose(name, &index);
            }
            assert_eq!(composition.expanded, 2 * size);
            assert_eq!(composition.merged, size * (size + 1) / 2 + size * size);
        }
    }

    #[test]
    fn summaries_preserve_order_origins_and_cycle_context() {
        // Reference the original path traversal, including cycles. Exhaust all
        // directed graphs on three vertices and query every root twice.
        fn reference<'a>(
            name: &'a str,
            index: &'a IfaceIndex,
            active: &mut std::collections::HashSet<&'a str>,
            out: &mut Vec<(&'a parser::ast::InterfaceMethodDecl, &'a str)>,
        ) {
            if !active.insert(name) {
                return;
            }
            if let Some((supers, own)) = index.get(name) {
                for sup in supers {
                    reference(sup, index, active, out);
                }
                for method in own {
                    if let Some(position) = out.iter().position(|(m, _)| m.name == method.name) {
                        out[position] = (method, name);
                    } else {
                        out.push((method, name));
                    }
                }
            }
            active.remove(name);
        }
        for edges in 0..512 {
            let mut index = index_from_source(
                "interface A { fn same(self) -> i64 { return 1; } fn a(self) -> i64; } interface B { fn same(self) -> i64; fn b(self) -> i64; } interface C { fn c(self) -> i64; }",
            );
            let names = ["A", "B", "C"];
            for (i, name) in names.iter().enumerate() {
                index.get_mut(*name).unwrap().0 = names
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| edges & (1 << (3 * i + j)) != 0)
                    .map(|(_, name)| name.to_string())
                    .collect();
            }
            let mut composition = IfaceComposition::new(&index);
            for _ in 0..2 {
                for name in names {
                    let mut expected = Vec::new();
                    reference(
                        name,
                        &index,
                        &mut std::collections::HashSet::new(),
                        &mut expected,
                    );
                    let actual = composition.compose(name, &index);
                    if composition.invalid.contains(name) {
                        assert!(actual.iter().all(|(_, origin)| *origin == name));
                        continue;
                    }
                    let signature = |items: Vec<(&parser::ast::InterfaceMethodDecl, &str)>| {
                        items
                            .into_iter()
                            .map(|(m, origin)| {
                                (m.name.clone(), origin.to_string(), m.default_body.is_some())
                            })
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(
                        signature(actual),
                        signature(expected),
                        "edges={edges} root={name}"
                    );
                }
            }
        }
        let index = index_from_source(
            "interface A {} interface B extends A {} interface C extends A {} interface D extends B, C {}",
        );
        let mut supers = Vec::new();
        iface_all_supers(
            "D",
            &index,
            &mut std::collections::HashSet::new(),
            &mut supers,
        );
        assert_eq!(supers, ["B", "A", "C"]);
    }

    #[test]
    fn deep_interface_composition_and_type_substitution_use_explicit_worklists() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut index = IfaceIndex::new();
                for depth in 0..8_000 {
                    let supers = if depth == 7_999 {
                        vec![]
                    } else {
                        vec![format!("I{}", depth + 1)]
                    };
                    let methods = if depth == 7_999 {
                        vec![parser::ast::InterfaceMethodDecl {
                            receiver_mutable: false,
                            effect_contracts: Vec::new(),
                            name: "answer".into(),
                            type_params: Vec::new(),
                            bounds: Vec::new(),
                            params: vec![],
                            is_static: false,
                            return_type: Type::I64,
                            default_body: None,
                            span: diagnostics::Span::dummy(),
                        }]
                    } else {
                        vec![]
                    };
                    index.insert(format!("I{depth}"), (supers, methods));
                }
                let methods = IfaceComposition::new(&index).compose("I0", &index);
                assert_eq!(methods.len(), 1);
                assert_eq!(methods[0].1, "I7999");
                let mut supers = Vec::new();
                iface_all_supers(
                    "I0",
                    &index,
                    &mut std::collections::HashSet::new(),
                    &mut supers,
                );
                assert_eq!(supers.len(), 7_999);
                let mut ty = Type::Named("T".into());
                for _ in 0..8_000 {
                    ty = Type::Array(Box::new(ty));
                }
                let substituted = subst_iface_type(
                    &ty,
                    &std::collections::HashMap::from([("T".into(), Type::I64)]),
                );
                let mut leaf = &substituted;
                let mut depth = 0;
                while let Type::Array(inner) = leaf {
                    depth += 1;
                    leaf = inner;
                }
                assert_eq!(depth, 8_000);
                assert_eq!(*leaf, Type::I64);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn parse(source: &str) -> parser::ast::Program {
        let tokens = Lexer::new(source).tokenize().unwrap();
        let (program, diagnostics) = Parser::new(tokens).parse();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        program
    }

    /// Injected defaults must land in interface-declaration order, identically
    /// on every run. Their order reaches HIR, the `--emit-lir` dump and the
    /// emitted symbol order, and `RandomState` reseeds per map instance, so
    /// collecting them in a `HashMap` made one compiler produce two different
    /// binaries for the same source.
    #[test]
    fn injected_defaults_keep_declaration_order_on_every_run() {
        let source = r#"
interface Alpha {
    fn name(self) -> String;
    fn a1(self) -> String { return self.name(); }
    fn a2(self) -> String { return self.a1(); }
    fn a3(self) -> String { return self.a2(); }
    fn a4(self) -> String { return self.a3(); }
}
interface Beta {
    fn b1(self) -> String { return "b1"; }
    fn b2(self) -> String { return "b2"; }
    fn b3(self) -> String { return "b3"; }
    fn b4(self) -> String { return "b4"; }
}
class Thing implements Alpha, Beta {
    pub fn name(self) -> String { return "thing"; }
}
fn main() {}
"#;
        let expected = ["name", "a1", "a2", "a3", "a4", "b1", "b2", "b3", "b4"];
        for _ in 0..16 {
            let mut program = parse(source);
            let output = DesugarPass::run(&mut program, &mut []);
            assert!(output.diagnostics.is_empty(), "{:?}", output.diagnostics);
            let class = program
                .items
                .iter()
                .find_map(|item| match item {
                    Item::Class(c) if c.name == "Thing" => Some(c),
                    _ => None,
                })
                .expect("class Thing");
            let names: Vec<&str> = class.methods.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, expected);
        }
    }

    #[test]
    fn pass_accepts_program_without_desugaring_work() {
        let mut program = parse("fn main() {}");
        let output = DesugarPass::run(&mut program, &mut []);
        assert!(output.diagnostics.is_empty());
    }

    #[test]
    fn pass_composes_interface_methods_and_class_supers() {
        let mut program = parse(
            "interface A { fn a(self) -> i64; }\n\
             interface B extends A { fn b(self) -> i64; }\n\
             class C implements B {\n\
                 pub fn a(self) -> i64 { return 1; }\n\
                 pub fn b(self) -> i64 { return 2; }\n\
             }\
             fn main() {}",
        );
        let output = DesugarPass::run(&mut program, &mut []);
        assert!(output.diagnostics.is_empty());

        let b = program.items.iter().find_map(|item| match item {
            Item::Interface(interface) if interface.name == "B" => Some(interface),
            _ => None,
        });
        assert_eq!(
            b.unwrap()
                .methods
                .iter()
                .map(|method| method.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );

        let class = program.items.iter().find_map(|item| match item {
            Item::Class(class) if class.name == "C" => Some(class),
            _ => None,
        });
        assert!(class.unwrap().implements.contains(&Type::Named("A".into())));
    }

    /// A one-file module, as the driver hands them to [`DesugarPass::run`].
    fn resolved_module(name: &str, source: &str) -> module::ResolvedModule {
        module::ResolvedModule {
            package: crate::package::PackageId(0),
            symbol_module: None,
            symbol_namespace: None,
            id: crate::module::ModuleId(0),
            name: name.to_string(),
            canonical_path: name.to_string(),
            path: std::path::PathBuf::from(format!("{name}.wi")),
            source: source.to_string(),
            program: parse(source),
        }
    }

    #[test]
    fn provider_signature_nested_types_and_bound_names() {
        let mut module = resolved_module(
            "provider",
            "class Payload {} enum Kind { A } interface View {} interface Get<T> { fn pass(self, x: i64) -> i64 { return x; } }",
        );
        module.symbol_namespace = Some("$local::provider".into());
        module.program.imports = parse("import other as o; import other::Thing as Alias;").imports;
        let Item::Interface(interface) = &mut module.program.items[3] else {
            panic!()
        };
        let nested = Type::Fn(
            vec![
                Type::Array(Box::new(Type::Named("Payload".into()))),
                Type::Generic("Option".into(), vec![Type::Named("Kind".into())]),
                Type::Generic("o::Box".into(), vec![Type::Named("T".into())]),
            ],
            Box::new(Type::Closure(
                vec![Type::Named("Alias".into()), Type::Named("Self".into())],
                Box::new(Type::Named("View".into())),
                None,
            )),
            None,
        );
        interface.methods[0].params[0].ty = nested.clone();
        interface.methods[0].return_type = nested;
        let imports = vec![module.program.imports.clone()];
        let index = build_module_iface_index_with_imports(&[module], &imports);
        let method = &index["$local::provider::Get"].1[0];
        let expected = Type::Fn(
            vec![
                Type::Array(Box::new(Type::Named("$local::provider::Payload".into()))),
                Type::Generic(
                    "Option".into(),
                    vec![Type::Named("$local::provider::Kind".into())],
                ),
                Type::Generic("other::Box".into(), vec![Type::Named("T".into())]),
            ],
            Box::new(Type::Closure(
                vec![
                    Type::Named("other::Thing".into()),
                    Type::Named("Self".into()),
                ],
                Box::new(Type::Named("$local::provider::View".into())),
                None,
            )),
            None,
        );
        assert_eq!(method.params[0].ty, expected);
        assert_eq!(method.return_type, expected);
        // Only the signature is rewritten; provider body identifiers stay local.
        assert!(method.default_body.is_some());
    }

    #[test]
    fn provider_signature_qualification_scales_with_declarations_not_receivers() {
        for (methods, receivers) in [(8, 8), (8, 128), (32, 8), (128, 8)] {
            let mut source = String::from("pub class Payload {} pub interface Get {");
            for i in 0..methods {
                source.push_str(&format!(
                    "fn p{i}(self, p: Payload) -> Payload {{ return p; }}"
                ));
            }
            source.push('}');
            let mut modules = vec![resolved_module("provider", &source)];
            let mut source = String::from("import provider;");
            for i in 0..receivers {
                source.push_str(&format!("class C{i} implements provider::Get {{}}"));
            }
            let mut program = parse(&source);
            PROVIDER_SIGNATURE_NAMES.with(|count| count.set(0));
            let result = DesugarPass::run(&mut program, &mut modules);
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
            let visits = PROVIDER_SIGNATURE_NAMES.with(|count| count.get());
            assert_eq!(visits, methods * 2);
            let copies: usize = program
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::Class(class) => {
                        assert_eq!(class.methods.len(), methods);
                        for method in &class.methods {
                            assert_eq!(
                                method.params[0].ty,
                                Type::Named("provider::Payload".into())
                            );
                            assert_eq!(method.return_type, Type::Named("provider::Payload".into()));
                        }
                        Some(class.methods.len())
                    }
                    _ => None,
                })
                .sum();
            assert_eq!(copies, methods * receivers);
            println!(
                "provider signatures methods={methods} receivers={receivers} name_visits={visits} injected_methods={copies}"
            );
        }
    }

    #[test]
    fn provider_signature_deep_inheritance_qualifies_only_the_origin() {
        for depth in [8, 32, 128] {
            let mut source = String::from(
                "pub class Payload {} pub interface I0 { fn echo(self, p: Payload) -> Payload { return p; } }",
            );
            for i in 1..=depth {
                source.push_str(&format!("pub interface I{i} extends I{} {{}}", i - 1));
            }
            let mut modules = vec![resolved_module("provider", &source)];
            let imports = vec![Vec::new()];
            PROVIDER_SIGNATURE_NAMES.with(|count| count.set(0));
            let index = build_module_iface_index_with_imports(&modules, &imports);
            let defaults = build_module_default_methods(&modules, &index);
            assert_eq!(PROVIDER_SIGNATURE_NAMES.with(|count| count.get()), 2);
            assert_eq!(defaults.len(), depth + 1);
            for (_, methods) in defaults.values() {
                assert_eq!(methods.len(), 1);
                assert_eq!(
                    methods[0].return_type,
                    Type::Named("provider::Payload".into())
                );
            }
            let mut program = parse(&format!(
                "import provider; class C implements provider::I{depth} {{}}"
            ));
            let result = DesugarPass::run(&mut program, &mut modules);
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
            let Item::Class(class) = &program.items[0] else {
                panic!()
            };
            assert_eq!(class.methods.len(), 1);
            println!("provider signatures depth={depth} origin_name_visits=2 injected_methods=1");
        }
    }

    #[test]
    fn standalone_canonical_default_fanout_copies_once_per_receiver() {
        for receivers in [8, 32, 128] {
            let mut modules = vec![resolved_module(
                "proto",
                "pub interface Value { fn value(self) -> i64 { return 42; } }",
            )];
            let mut entry = String::new();
            for i in 0..receivers {
                let name = format!("m{i}");
                entry.push_str(&format!("import {name};"));
                modules.push(resolved_module(
                    &name,
                    "import proto as p; import proto::Value; pub class C implements Value {}",
                ));
            }
            for (i, module) in modules.iter_mut().enumerate() {
                module.id = module::ModuleId(i as u32 + 1);
                module.symbol_namespace = Some(format!("$local::{}", module.canonical_path).into());
            }
            let dependencies = crate::compiler_db::dependencies::ModuleDependencies::new(&modules);
            let mut program = parse(&format!("{entry} fn main() {{}}"));
            let output = DesugarPass::run_resolved(&mut program, &mut modules, Some(&dependencies));
            assert!(output.diagnostics.is_empty(), "{:?}", output.diagnostics);
            let mut copies = 0;
            for module in &modules[1..] {
                for item in &module.program.items {
                    if let Item::Class(class) = item {
                        assert_eq!(class.methods.len(), 1);
                        assert!(class.methods[0].is_default_injected);
                        copies += 1;
                    }
                }
            }
            assert_eq!(copies, receivers);
            println!(
                "standalone default receivers={receivers} aliases={} copied_methods={copies}",
                2 * receivers
            );
        }
    }

    fn class_implements(program: &parser::ast::Program, class: &str) -> Vec<Type> {
        program
            .items
            .iter()
            .find_map(|item| match item {
                Item::Class(c) if c.name == class => Some(c.implements.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("class `{class}` not found"))
    }

    #[test]
    fn pass_inherits_implements_from_a_module_base_class() {
        // the ancestor naming the interface lives in an imported
        // module, so the propagation only reaches it through the class shapes
        // built from `modules` — `program.items` alone never sees `lib::Parcel`.
        let mut modules = [resolved_module(
            "lib",
            "module lib;\n\
             pub interface Measured { fn size(self) -> i64; }\n\
             pub open class Parcel implements Measured {\n\
                 pub side: i64;\n\
                 pub open fn size(self) -> i64 { return self.side; }\n\
             }",
        )];
        let mut program = parse(
            "import lib::Parcel;\n\
             class EntryParcel extends Parcel {}\n\
             fn main() {}",
        );
        let output = DesugarPass::run(&mut program, &mut modules);
        assert!(output.diagnostics.is_empty(), "{:?}", output.diagnostics);
        assert!(
            class_implements(&program, "EntryParcel")
                .contains(&Type::Named("lib::Measured".into())),
            "an entry subclass should inherit its module base's `implements`, got {:?}",
            class_implements(&program, "EntryParcel")
        );
    }

    #[test]
    fn pass_walks_a_chain_that_leaves_and_re_enters_the_entry_program() {
        // `Leaf -> Mid (entry) -> lib::Crate -> lib::Parcel`: the interface is
        // named only by the root, and the imported shapes carry each class's
        // DIRECT `implements`, so the walk has to keep going past `lib::Crate`.
        let mut modules = [resolved_module(
            "lib",
            "module lib;\n\
             pub interface Measured { fn size(self) -> i64; }\n\
             pub open class Parcel implements Measured {\n\
                 pub side: i64;\n\
                 pub open fn size(self) -> i64 { return self.side; }\n\
             }\n\
             pub open class Crate extends Parcel {}",
        )];
        let mut program = parse(
            "import lib::Crate;\n\
             open class Mid extends Crate {}\n\
             class Leaf extends Mid {}\n\
             fn main() {}",
        );
        let output = DesugarPass::run(&mut program, &mut modules);
        assert!(output.diagnostics.is_empty(), "{:?}", output.diagnostics);
        for class in ["Mid", "Leaf"] {
            assert!(
                class_implements(&program, class).contains(&Type::Named("lib::Measured".into())),
                "`{class}` should inherit `lib::Measured`, got {:?}",
                class_implements(&program, class)
            );
        }
    }

    #[test]
    fn pass_injects_default_method_body() {
        let mut program = parse(
            "interface Greeter { fn greet(self) -> i64 { return 42; } }\n\
             class C implements Greeter {}\n\
             fn main() {}",
        );
        let output = DesugarPass::run(&mut program, &mut []);
        assert!(output.diagnostics.is_empty());
        let class = program.items.iter().find_map(|item| match item {
            Item::Class(class) if class.name == "C" => Some(class),
            _ => None,
        });
        assert!(
            class
                .unwrap()
                .methods
                .iter()
                .any(|method| method.name == "greet")
        );
    }
}

#[cfg(test)]
mod package_scope_scaling {
    use super::*;
    use std::{cell::Cell, rc::Rc};
    struct Counted(Rc<Cell<usize>>);
    impl Clone for Counted {
        fn clone(&self) -> Self {
            self.0.set(self.0.get() + 1);
            Self(Rc::clone(&self.0))
        }
    }
    #[test]
    fn package_desugar_copies_only_reached_metadata_and_unique_aliases() {
        for modules in [16, 64, 256, 1024] {
            let count = Rc::new(Cell::new(0));
            let names: Vec<_> = (0..modules).map(|n| format!("m{n}")).collect();
            let base = names
                .iter()
                .map(|name| (format!("{name}::Type"), Counted(Rc::clone(&count))))
                .collect();
            let groups = group_module_names(&base);
            for aliases in [1, 8, modules] {
                count.set(0);
                for _ in 0..modules {
                    let empty = augment_resolved_imports(&base, &groups, &[], true, Some(&[]));
                    assert!(empty.is_empty());
                }
                let source = (0..aliases)
                    .map(|i| format!("import m0 as a{i}; import m0 as a{i};"))
                    .collect::<String>();
                let program = crate::parser::Parser::new(
                    crate::lexer::Lexer::new(&source).tokenize().unwrap(),
                )
                .parse()
                .0;
                let scope = names.iter().map(String::as_str).collect::<Vec<_>>();
                let view =
                    augment_resolved_imports(&base, &groups, &program.imports, true, Some(&scope));
                assert_eq!(view.len(), modules + aliases);
                assert_eq!(count.get(), modules + aliases);
                eprintln!(
                    "desugar fanout modules={modules} aliases={aliases} clones={}",
                    count.get()
                );
            }
            count.set(0);
            for end in 0..modules {
                let scope = names[..end].iter().map(String::as_str).collect::<Vec<_>>();
                let view = augment_resolved_imports(&base, &groups, &[], true, Some(&scope));
                assert_eq!(view.len(), end);
            }
            assert_eq!(count.get(), modules * (modules - 1) / 2);
            eprintln!(
                "desugar chain modules={modules} required_scope_entries={}",
                count.get()
            );
        }
    }
}
