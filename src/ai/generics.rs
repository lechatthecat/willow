//! Source declaration provenance retained across monomorphization for AI queries.
use super::*;
use crate::ai::SymbolKind;
use crate::parser::ast::ExprKind;
use crate::parser::ast::ImportDecl;
use crate::qualified_name::QualifiedName;
use crate::semantic::analysis_symbols::{Declaration, Facts};

#[derive(Default)]
pub(crate) struct Source {
    rename_relations: std::sync::Arc<rename::Relations>,
    /// Declaration span of each generic class template this unit can name,
    /// by its spelling here (`Box`, imported `Bag`, aliased `w::Bag`), as the
    /// checker resolved it before expansion removed the templates.
    pub class_templates: HashMap<String, Span>,
    pub imports: Vec<ImportDecl>,
    pub logical_types: HashMap<String, Type>,
    pub nominal_aliases: HashMap<String, String>,
    pub symbols: Facts,
    written: BTreeMap<(u32, usize), String>,
    pub(super) declarations: Vec<Declaration>,
    owners: Vec<(Span, String)>,
    details: HashMap<Span, symbols::DeclarationDetails>,
    pub(super) callables: HashMap<Span, (String, Span, crate::qualified_name::SyntheticKind)>,
    callable_names: HashMap<String, Span>,
    pub(super) items: HashMap<String, Declaration>,
}
impl Source {
    /// Whether this unit declares a template or names an instance.
    pub(super) fn has_workspace_generics(&self) -> bool {
        !self.items.is_empty() || !self.logical_types.is_empty() || !self.nominal_aliases.is_empty()
    }

    pub(crate) fn index_symbols(&mut self) {
        self.callable_names = self
            .callables
            .iter()
            .map(|(span, (name, _, _))| (name.clone(), *span))
            .collect();
        self.declarations.sort_by_key(|d| d.span.start);
        self.owners.sort_by_key(|(span, _)| span.start);
        self.symbols.declarations.sort_by_key(|d| d.span.start);
        self.symbols.references.sort_by_key(|r| r.span.start);
        self.symbols.members.sort_by_key(|(_, d)| d.span.start);
        self.symbols.member_references.sort_by_key(|r| r.span.start);
    }
    pub(super) fn selected_functions(&self, names: &std::collections::HashSet<String>) -> Self {
        fn slice<T: Clone>(items: &[T], span: Span, location: impl Fn(&T) -> Span) -> Vec<T> {
            let start = items.partition_point(|item| location(item).start < span.start);
            let end = items.partition_point(|item| location(item).start < span.end);
            items[start..end]
                .iter()
                .filter(|item| location(item).end <= span.end)
                .cloned()
                .collect()
        }
        let mut selected = Self {
            rename_relations: self.rename_relations.clone(),
            ..Self::default()
        };
        for name in names {
            if let Some(ty) = self.logical_types.get(name) {
                selected.logical_types.insert(name.clone(), ty.clone());
            }
            if let Some(alias) = self.nominal_aliases.get(name) {
                selected.nominal_aliases.insert(name.clone(), alias.clone());
            }
            let (item, span) = if let Some(item) = self.items.get(name) {
                if SymbolKind::from(item.kind.as_str()) != SymbolKind::Function {
                    continue;
                }
                (item, item.span)
            } else if let Some((owner, _)) = QualifiedName::new(&name).split_last() {
                let Some(class) = self.items.get(owner) else {
                    continue;
                };
                let Some(span) = self.callable_names.get(name) else {
                    continue;
                };
                selected.declarations.push(class.clone());
                selected.owners.push((class.span, owner.to_owned()));
                if let Some(template) = self.class_templates.get(owner) {
                    selected.class_templates.insert(owner.to_owned(), *template);
                }
                (class, *span)
            } else {
                continue;
            };
            selected.items.insert(item.name.clone(), item.clone());
            selected
                .declarations
                .extend(slice(&self.declarations, span, |d| d.span));
            selected
                .owners
                .extend(slice(&self.owners, span, |(s, _)| *s));
            selected
                .symbols
                .declarations
                .extend(slice(&self.symbols.declarations, span, |d| d.span));
            selected
                .symbols
                .references
                .extend(slice(&self.symbols.references, span, |r| r.span));
            selected
                .symbols
                .members
                .extend(slice(&self.symbols.members, span, |(_, d)| d.span));
            selected.symbols.member_references.extend(slice(
                &self.symbols.member_references,
                span,
                |r| r.span,
            ));
            if let Some(callable) = self.callables.get(&span) {
                selected.callables.insert(span, callable.clone());
            }
            for (key, value) in self
                .written
                .range((span.file_id.0, span.start)..(span.file_id.0, span.end))
            {
                selected.written.insert(*key, value.clone());
            }
        }
        for declaration in &selected.declarations {
            if let Some(details) = self.details.get(&declaration.span) {
                selected.details.insert(declaration.span, details.clone());
            }
        }
        let target_spans: std::collections::HashSet<_> = selected
            .symbols
            .references
            .iter()
            .map(|reference| reference.target.span)
            .collect();
        for span in target_spans {
            let start = self
                .declarations
                .partition_point(|declaration| declaration.span.start < span.start);
            for declaration in self.declarations[start..]
                .iter()
                .take_while(|declaration| declaration.span.start == span.start)
            {
                if declaration.span == span {
                    selected.declarations.push(declaration.clone());
                }
            }
        }
        selected.index_symbols();
        selected
    }

    pub fn capture(program: &Program, checked: &crate::semantic::symbols::SymbolTable) -> Self {
        let items: Vec<_> = program
            .items
            .iter()
            .filter(|item| match item {
                Item::Function(f) => !f.type_params.is_empty(),
                // Expansion strips generic methods from their classes and
                // interfaces, so their templates are captured too.
                Item::Class(c) => !c.type_params.is_empty() || c.has_generic_methods(),
                Item::Interface(i) => {
                    !i.type_params.is_empty() || i.methods.iter().any(|m| !m.type_params.is_empty())
                }
                _ => false,
            })
            .collect();
        let mut roots = Vec::new();
        for item in &program.items {
            match item {
                Item::Function(f) => roots.push(AstEvent::Block(&f.body)),
                Item::Class(c) => {
                    roots.extend(c.methods.iter().map(|m| AstEvent::Block(&m.body)));
                    roots.extend(c.constructors.iter().map(|m| AstEvent::Block(&m.body)));
                    roots.extend(
                        c.fields
                            .iter()
                            .filter_map(|f| f.initializer.as_ref().map(AstEvent::Expr)),
                    );
                }
                Item::Interface(i) => roots.extend(
                    i.methods
                        .iter()
                        .filter_map(|m| m.default_body.as_ref().map(AstEvent::Block)),
                ),
                _ => {}
            }
        }
        let mut written = BTreeMap::new();
        for event in roots.into_iter().flat_map(AstWalk::new) {
            match event {
                AstEvent::Expr(Expr {
                    kind: ExprKind::Call { data: c },
                    span: _c_span,
                    ..
                }) => {
                    written.insert(
                        (_c_span.to_owned().file_id.0, _c_span.to_owned().start),
                        c.callee.clone(),
                    );
                }
                AstEvent::Expr(Expr {
                    kind: ExprKind::New { data: c },
                    span: _c_span,
                    ..
                }) => {
                    written.insert(
                        (_c_span.to_owned().file_id.0, _c_span.to_owned().start),
                        c.class_name.clone(),
                    );
                }
                _ => {}
            }
        }
        let mut facts = Facts::default();
        symbols::declarations_of(&[], items.iter().copied(), &mut facts, &Default::default());
        let mut callables = HashMap::new();
        for item in &items {
            match item {
                Item::Function(f) => {
                    callables.insert(
                        f.span,
                        (
                            f.name.clone(),
                            f.body.span,
                            crate::qualified_name::SyntheticKind::Source,
                        ),
                    );
                }
                Item::Class(c) => {
                    for m in c.methods.iter().filter(|m| c.span.contains(m.span)) {
                        callables.insert(
                            m.span,
                            (
                                QualifiedName::join(&c.name, &m.name),
                                m.body.span,
                                crate::qualified_name::SyntheticKind::Source,
                            ),
                        );
                    }
                }
                Item::Interface(i) => {
                    for m in &i.methods {
                        if let Some(body) = &m.default_body {
                            callables.insert(
                                m.span,
                                (
                                    QualifiedName::join(
                                        &i.name,
                                        format_args!("$default${}", m.name),
                                    ),
                                    body.span,
                                    crate::qualified_name::SyntheticKind::InterfaceDefault,
                                ),
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        let mut symbols = Facts::default();
        let parameters = crate::semantic::analysis_symbols::TypeParameterScopes::new(program);
        for usage in &program.type_uses {
            if let Some(owner) = parameters.owner(usage) {
                symbols.reference(
                    usage.span,
                    &usage.name,
                    Declaration::new(&usage.name, "type-parameter", owner, None),
                    "type",
                    false,
                );
            }
        }
        Self {
            rename_relations: std::sync::Arc::new(rename::relations_of(
                items.iter().copied(),
                checked,
            )),
            class_templates: HashMap::new(),
            imports: program.imports.clone(),
            logical_types: HashMap::new(),
            nominal_aliases: HashMap::new(),
            symbols,
            written,
            owners: symbols::owners_of(items.iter().copied()),
            details: symbols::details_of(items.iter().copied(), checked),
            items: facts
                .declarations
                .iter()
                .filter(|d| {
                    matches!(
                        SymbolKind::from(d.kind.as_str()),
                        SymbolKind::Function | SymbolKind::Class | SymbolKind::Interface
                    )
                })
                .map(|d| (d.name.clone(), d.clone()))
                .collect(),
            declarations: facts.declarations,
            callables,
            callable_names: HashMap::new(),
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one restoration pass reuses source declaration, alias and owner indexes across captured units, keeping template-first precedence and generated-name normalization together"
)]
pub(super) fn restore(
    sources: &HashMap<UnitId, Source>,
    captures: &mut HashMap<UnitId, CapturedUnit>,
) {
    if sources.is_empty() {
        return;
    }
    let declarations: HashMap<_, _> = sources
        .values()
        .flat_map(|s| &s.declarations)
        .map(|d| ((d.span, d.kind.as_str(), source_spelling(&d.name)), d))
        .collect();
    // Imported function aliases retain the declaration span even when the
    // checker records the local import spelling instead of the source name.
    let function_declarations: HashMap<_, _> = declarations
        .values()
        .filter(|d| SymbolKind::from(d.kind.as_str()) == SymbolKind::Function)
        .map(|d| (d.span, *d))
        .collect();
    let parameters: HashMap<_, _> = sources
        .values()
        .flat_map(|s| &s.symbols.references)
        .filter(|r| SymbolKind::from(r.target.kind.as_str()) == SymbolKind::TypeParameter)
        .map(|r| (r.span, &r.target))
        .collect();
    let written: HashMap<_, _> = sources.values().flat_map(|s| &s.written).collect();
    let class_declarations: HashMap<_, _> = sources
        .values()
        .flat_map(|s| &s.declarations)
        .filter(|d| SymbolKind::from(d.kind.as_str()) == SymbolKind::Class)
        .map(|d| (d.span, d))
        .collect();
    // Local generated names can coincide in different modules. Index fully
    // qualified identities globally, and use a leaf only when unambiguous.
    let mut qualified_types = HashMap::new();
    let mut unique_types: HashMap<&str, Option<&Type>> = HashMap::new();
    for source in sources.values() {
        for (generated, ty) in &source.logical_types {
            let identity = match ty {
                Type::Generic(name, _) => QualifiedName::new(name)
                    .qualifier()
                    .map(|prefix| QualifiedName::join(prefix, generated)),
                _ => None,
            };
            if let Some(identity) = identity {
                qualified_types.insert(identity, ty);
            }
            unique_types
                .entry(generated.as_str())
                .and_modify(|entry| {
                    if entry.is_some_and(|existing| existing != ty) {
                        *entry = None;
                    }
                })
                .or_insert(Some(ty));
        }
    }
    // Alias names hash their module-qualified identity, the recorded value, so
    // units cannot disagree and one global index serves every unit, including
    // instances checked outside the alias's creator.
    let aliases: HashMap<&str, &str> = sources
        .values()
        .flat_map(|s| &s.nominal_aliases)
        .map(|(alias, name)| (alias.as_str(), name.as_str()))
        .collect();
    let imports: HashMap<_, _> = sources
        .values()
        .flat_map(|s| &s.imports)
        .map(|i| {
            let name = i
                .alias
                .as_deref()
                .unwrap_or_else(|| QualifiedName::new(&i.path).last_segment());
            (i.span, Declaration::new(name, "import", i.span, None))
        })
        .collect();
    let owners: HashMap<_, _> = sources.values().flat_map(|s| &s.owners).cloned().collect();
    for (&unit, capture) in captures.iter_mut() {
        if let Some(source) = sources.get(&unit) {
            capture
                .semantic
                .rename_relations
                .extend_missing(&source.rename_relations);
            // Template facts go first: a template-body declaration then keeps
            // its source type (`T`) instead of whichever instance registered
            // first, since instances of one template may disagree.
            let mut symbols = source.symbols.clone();
            symbols.extend(std::mem::take(&mut capture.symbols));
            capture.symbols = symbols;
        }
        let normalize = |ty: &Type| {
            ty.map_names(|name| {
                aliases
                    .get(name.as_str())
                    .map_or_else(|| name.clone(), |&source| source.to_owned())
            })
            .substitute_names(|name| {
                sources
                    .get(&unit)
                    .and_then(|s| s.logical_types.get(name))
                    .or_else(|| qualified_types.get(name).copied())
                    .or_else(|| unique_types.get(name.as_str()).copied().flatten())
                    .cloned()
            })
            .map_names(|name| {
                QualifiedName::from_segments(QualifiedName::new(&name).segments().map(|segment| {
                    use crate::qualified_name::SyntheticKind;
                    match crate::semantic::ids::synthetic_name_kind(segment) {
                        SyntheticKind::LocalNamespace
                        | SyntheticKind::PackageNamespace
                        | SyntheticKind::StdNamespace
                        | SyntheticKind::ForeignReceiver => segment.to_owned(),
                        _ => crate::semantic::ids::source_name(segment),
                    }
                }))
            })
        };
        let restore = |d: &mut Declaration| {
            if SymbolKind::from(d.kind.as_str()) == SymbolKind::Import
                && let Some(source) = imports.get(&d.span)
            {
                *d = source.clone();
            }
            if let Some(source) = declarations
                .get(&(d.span, d.kind.as_str(), source_spelling(&d.name)))
                .copied()
                .or_else(|| {
                    (SymbolKind::from(d.kind.as_str()) == SymbolKind::Function)
                        .then(|| function_declarations.get(&d.span).copied())
                        .flatten()
                })
            {
                *d = source.clone();
            }
            d.name = source_spelling(&d.name);
            if let Some(ty) = &mut d.ty {
                *ty = normalize(ty);
            }
        };
        for d in &mut capture.symbols.declarations {
            restore(d);
        }
        for (_, d) in &mut capture.symbols.members {
            restore(d);
        }
        capture.symbols.references.retain(|r| {
            // Expanding an unqualified generic call into a static module call
            // invents a namespace-type use at the same source token. It is
            // compiler provenance, not a second source symbol for that token.
            !(SymbolKind::from(r.target.kind.as_str()) == SymbolKind::BuiltinType
                && crate::semantic::ids::has_internal_module_prefix(&r.written)
                && written
                    .get(&(r.span.file_id.0, r.span.start))
                    .is_some_and(|source| !QualifiedName::new(&source).is_qualified()))
        });
        for r in &mut capture.symbols.references {
            // Instances retain source annotation spans but resolve their types
            // after substitution. Source binders own those tokens in queries.
            if r.role == "type"
                && let Some(parameter) = parameters.get(&r.span)
            {
                r.target = (*parameter).clone();
                r.ty = None;
            }
            let kind = SymbolKind::from(r.target.kind.as_str());
            let generic_callable = matches!(kind, SymbolKind::Function | SymbolKind::Method)
                && declarations.contains_key(&(
                    r.target.span,
                    r.target.kind.as_str(),
                    source_spelling(&r.target.name),
                ));
            // Expanded programs drop their templates, so an annotation such as
            // `Box<i64>` resolves to no checked class; it names the template.
            let template = (matches!(r.role.as_str(), "type" | "self-type")
                && kind == SymbolKind::BuiltinType)
                .then(|| {
                    let span = sources.get(&unit)?.class_templates.get(&r.target.name)?;
                    class_declarations.get(span).copied()
                })
                .flatten();
            match template {
                Some(template) => r.target = template.clone(),
                None => restore(&mut r.target),
            }
            if let Some(ty) = &mut r.ty {
                *ty = normalize(ty);
            }
            if generic_callable && r.role == "member" {
                r.role = "call".into();
            }
            r.written = if (QualifiedName::new(&r.written).segments().any(|segment| {
                crate::semantic::ids::synthetic_name_kind(segment)
                    == crate::qualified_name::SyntheticKind::Monomorph
            }) || crate::semantic::ids::has_internal_module_prefix(&r.written))
                && let Some(source) = written.get(&(r.span.file_id.0, r.span.start))
            {
                (*source).clone()
            } else {
                source_spelling(&r.written)
            };
        }
        capture.semantic.map_types(normalize);
        for (span, owner) in &mut capture.symbol_owners {
            if let Some(source) = owners.get(span) {
                owner.clone_from(source);
            }
        }
        if let Some(source) = sources.get(&unit) {
            let import_spans: std::collections::HashSet<_> =
                source.imports.iter().map(|i| i.span).collect();
            capture.symbols.declarations.retain(|d| {
                SymbolKind::from(d.kind.as_str()) != SymbolKind::Import
                    || !import_spans.contains(&d.span)
            });
            // Expansion may replace an item alias with an internal module alias.
            // Restore import provenance for type uses from their source spelling,
            // so edits keep explicit aliases (including `Old as Old`) intact.
            let imported: HashMap<_, _> = source
                .imports
                .iter()
                .map(|i| {
                    let name = i
                        .alias
                        .as_deref()
                        .unwrap_or_else(|| QualifiedName::new(&i.path).last_segment());
                    (name, i.span)
                })
                .collect();
            let mut known_imports: std::collections::HashSet<_> = capture
                .symbols
                .references
                .iter()
                .filter(|r| r.role == "import")
                .map(|r| (r.span, r.target.span))
                .collect();
            let import_uses: Vec<_> = capture
                .symbols
                .references
                .iter()
                .filter_map(|r| {
                    if r.role != "type"
                        || !matches!(
                            SymbolKind::from(r.target.kind.as_str()),
                            SymbolKind::Class | SymbolKind::Enum | SymbolKind::Interface
                        )
                    {
                        return None;
                    }
                    let name = QualifiedName::new(&r.written).first_segment();
                    let span = *imported.get(name)?;
                    known_imports
                        .insert((r.span, span))
                        .then(|| (r.span, name.to_owned(), span))
                })
                .collect();
            for (span, name, declaration) in import_uses {
                capture.symbols.reference(
                    span,
                    &name,
                    Declaration::new(&name, "import", declaration, None),
                    "import",
                    false,
                );
            }
            for import in &source.imports {
                let name = import
                    .alias
                    .as_deref()
                    .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment());
                capture.symbols.declarations.push(Declaration::new(
                    name,
                    "import",
                    import.span,
                    None,
                ));
            }
            capture.symbol_details.extend(source.details.clone());
            capture.symbol_owners.extend(source.owners.clone());
            capture
                .symbols
                .declarations
                .extend(source.declarations.clone());
            // Uninstantiated templates still have a source symbol and callable
            // identity. Effects remain unknown until a checked instance exists.
            let instantiated: std::collections::HashSet<_> = capture
                .declarations
                .values()
                .flatten()
                .map(|(s, _)| *s)
                .collect();
            // Invalid duplicate templates still share a callable identity. Pick
            // their first source declaration deterministically rather than let
            // HashMap iteration choose the owner of unknown-effect evidence.
            let mut templates: HashMap<FunctionId, (Span, Span)> = HashMap::new();
            for (&span, (name, body, kind)) in &source.callables {
                if !instantiated.contains(&span) {
                    let id = callable(name, *kind);
                    let first = templates.entry(id).or_insert((span, *body));
                    if (span.file_id.0, span.start, span.end)
                        < (first.0.file_id.0, first.0.start, first.0.end)
                    {
                        *first = (span, *body);
                    }
                }
            }
            for (id, (span, body)) in templates {
                capture.templates.insert(id);
                capture.declarations.insert(id, vec![(span, body)]);
                capture.graph.merge(
                    id,
                    crate::semantic::call_graph::CallSites {
                        has_unknown: true,
                        ..Default::default()
                    },
                );
            }
        }
        for details in capture.symbol_details.values_mut() {
            for ty in details
                .extends
                .iter_mut()
                .chain(&mut details.implements)
                .chain(&mut details.payload)
                .chain(&mut details.parameters)
                .chain(&mut details.constraint_alternatives)
            {
                *ty = normalize(ty);
            }
        }
    }
}
/// Unresolved reason of a never-instantiated template: its effects are
/// unknown, but it never runs, so it cannot call anything at runtime.
pub(super) const UNINSTANTIATED: &str = "uninstantiated-generic-template";

fn callable(name: &str, kind: crate::qualified_name::SyntheticKind) -> FunctionId {
    QualifiedName::new(&name).split_last().map_or_else(
        || FunctionId::synthetic_free(name, kind),
        |(owner, name)| FunctionId::synthetic_method(TypeId::local(owner), name, kind),
    )
}
/// Compiler generated spelling consists of qualified segments; erase only the
/// specialization suffix, retaining method/module segments.
pub(super) fn source_spelling(name: &str) -> String {
    crate::semantic::ids::project_generic_names(name)
}

/// Restore each callable once before remapping graph edges and merging evidence.
fn restore_callable_identities(
    sources: &HashMap<UnitId, Source>,
    paths: &HashMap<UnitId, String>,
    functions: &mut [Function],
) -> HashMap<String, String> {
    let callables: HashMap<_, _> = sources
        .values()
        .flat_map(|s| &s.callables)
        .filter_map(|(span, (name, _, kind))| {
            Some((
                (
                    paths
                        .get(&crate::module::ModuleId(span.file_id.0))?
                        .as_str(),
                    span.start,
                    span.end,
                ),
                (name, kind),
            ))
        })
        .collect();
    let mut ids = HashMap::new();
    for f in functions.iter_mut() {
        let original_name = f.name.clone();
        let mut module_changed = false;
        let name = f.locations.iter().find_map(|l| {
            callables
                .get(&(l.path.as_str(), l.start, l.end))
                .map(|&(name, kind)| (name, *kind, &l.path))
        });
        if let Some((name, kind, module)) = name {
            f.name.clone_from(name);
            f.synthetic_kind = kind;
            // Imported default copies belong to the declaring source callable,
            // even when a consuming unit owns the instantiated class.
            module_changed = f.module != *module;
            if module_changed {
                f.module.clone_from(module);
            }
        } else if f.synthetic_kind == crate::qualified_name::SyntheticKind::Dispatch {
            if let Some(source) = &mut f.source_name {
                let emitted_source = match QualifiedName::new(source).split_first() {
                    Some((namespace, rest))
                        if matches!(
                            crate::semantic::ids::synthetic_name_kind(namespace),
                            crate::qualified_name::SyntheticKind::LocalNamespace
                                | crate::qualified_name::SyntheticKind::PackageNamespace
                        ) =>
                    {
                        QualifiedName::join(namespace, source_spelling(rest))
                    }
                    _ => source_spelling(source),
                };
                let projected = source_spelling(source);
                if projected != *source {
                    *source = projected;
                    f.name = format!("$dispatch${emitted_source}");
                }
            }
        } else {
            f.name = source_spelling(&f.name);
        }
        let id = if f.name == original_name && !module_changed {
            f.id.clone()
        } else {
            hash(
                serde_json::to_vec(&(&f.module, &f.name))
                    .expect("string-based semantic identities always serialize to JSON"),
            )
        };
        ids.insert(f.id.clone(), id.clone());
        f.id = id;
    }
    // Flow buckets name their target set. Project that set before naming the
    // bucket too, so equivalent concrete instances share the same source
    // bucket in both whole-program and retained captures.
    for f in functions {
        if let crate::qualified_name::SyntheticKind::Indirect { slot, .. } = f.synthetic_kind
            && super::indirect::is_flow_id(&f.id)
        {
            let mut targets: Vec<_> = f
                .callees
                .iter()
                .map(|id| ids.get(id).unwrap_or(id).clone())
                .collect();
            targets.sort_unstable();
            targets.dedup();
            let id = super::indirect::flow_id(usize::from(slot), f.unknown, &targets);
            ids.insert(f.id.clone(), id.clone());
            f.id = id;
        }
    }
    ids
}

/// Rename every key to its source declaration, joining the values of keys
/// that meet. Linear in the entries, with one ordered insert each.
fn fold_keys<V>(
    map: &mut BTreeMap<String, V>,
    remap: &impl Fn(&mut String),
    join: impl Fn(V, V) -> V,
) {
    let mut folded = BTreeMap::new();
    for (mut id, value) in std::mem::take(map) {
        remap(&mut id);
        let value = match folded.remove(&id) {
            Some(old) => join(old, value),
            None => value,
        };
        folded.insert(id, value);
    }
    *map = folded;
}

/// Merge instantiations into their source functions. Returns each original
/// id's merged id, or nothing when no function was renamed.
#[expect(
    clippy::too_many_lines,
    reason = "All semantic projections are remapped together using one source identity index"
)]
pub(super) fn aggregate(
    sources: &HashMap<UnitId, Source>,
    paths: &HashMap<UnitId, String>,
    functions: &mut Vec<Function>,
    semantic: &mut SemanticFacts,
) -> HashMap<String, String> {
    if sources.is_empty()
        && !functions.iter().any(|f| {
            QualifiedName::new(f.source_name.as_deref().unwrap_or(&f.name))
                .segments()
                .any(|segment| {
                    crate::semantic::ids::synthetic_name_kind(segment)
                        == crate::qualified_name::SyntheticKind::Monomorph
                })
        })
    {
        return HashMap::new();
    }
    let ids = restore_callable_identities(sources, paths, functions);
    let remap = |id: &mut String| {
        #[cfg(test)]
        REMAPS.with(|count| count.set(count.get() + 1));
        if let Some(source) = ids.get(id) {
            id.clone_from(source);
        }
    };
    let mut merged = BTreeMap::<String, Function>::new();
    for mut f in functions.drain(..) {
        for id in &mut f.callees {
            remap(id);
        }
        for reason in &mut f.unresolved {
            let super::unresolved::UnresolvedReason::Target(unresolved) = reason else {
                continue;
            };
            *unresolved = unresolved.rsplit_once('#').map_or_else(
                || source_spelling(unresolved),
                |(path, name)| format!("{path}#{}", source_spelling(name)),
            );
        }
        match merged.entry(f.id.clone()) {
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(f);
            }
            std::collections::btree_map::Entry::Occupied(mut e) => {
                let source = e.get_mut();
                source.locations.extend(f.locations);
                source.rename_calls.extend(f.rename_calls);
                source.rename_imports.extend(f.rename_imports);
                source.callees.extend(f.callees);
                source.runtime_effects |= f.runtime_effects;
                source.unknown |= f.unknown;
                source.synthetic &= f.synthetic;
                source.unresolved.extend(f.unresolved);
            }
        }
    }
    *functions = merged.into_values().collect();
    for f in functions.iter_mut() {
        f.callees.sort();
        f.callees.dedup();
        for locations in [&mut f.rename_calls, &mut f.rename_imports] {
            locations.sort_by(|a, b| (&a.path, a.start, a.end).cmp(&(&b.path, b.start, b.end)));
            locations.dedup();
        }
    }
    for e in &mut semantic.expressions {
        remap(&mut e.function);
        if let Some(operation) = &mut e.operation {
            operation.map_call_name(source_spelling);
        }
        if let Some(target) = &mut e.target {
            remap(target);
        }
    }
    for f in &mut semantic.flows {
        remap(&mut f.function);
    }
    // Every specialization of one source declaration shares its name; the
    // source declaration may exhibit whatever any of them does.
    fold_keys(&mut semantic.compiler_effects, &remap, |a, b| a | b);
    fold_keys(&mut semantic.interactions, &remap, |mut a, b| {
        a.merge(&b);
        a
    });
    fold_keys(&mut semantic.io_operations, &remap, |mut a, b| {
        a.extend(b);
        a
    });
    for judgments in [&mut semantic.judged, &mut semantic.current_judged] {
        fold_keys(
            judgments,
            &remap,
            crate::semantic::param_effects::Judged::join,
        );
    }
    let mut panic_evidence = BTreeMap::new();
    for (mut id, evidence) in std::mem::take(&mut semantic.panic_evidence) {
        remap(&mut id);
        // A source declaration is proven only if every specialization is.
        panic_evidence
            .entry(id)
            .and_modify(|old: &mut crate::semantic::type_checker::PanicEvidence| {
                old.merge_projection(&evidence);
            })
            .or_insert(evidence);
    }
    semantic.panic_evidence = panic_evidence;
    // Every instantiation reports the same source call sites; key them by the
    // merged source function and keep one entry per site.
    let mut unresolved = BTreeMap::<String, Vec<semantic::UnresolvedCall>>::new();
    for (mut id, calls) in std::mem::take(&mut semantic.unresolved_calls) {
        remap(&mut id);
        unresolved.entry(id).or_default().extend(calls);
    }
    for calls in unresolved.values_mut() {
        for call in calls.iter_mut() {
            call.operation.map_call_name(source_spelling);
            if let Some(target) = &mut call.target {
                remap(target);
                *target = target.rsplit_once('#').map_or_else(
                    || source_spelling(target),
                    |(path, name)| format!("{path}#{}", source_spelling(name)),
                );
            }
        }
        fn location_key(c: &semantic::UnresolvedCall) -> (&str, usize, usize) {
            let l = &c.location;
            (&l.path, l.start, l.end)
        }
        let compare = |a: &semantic::UnresolvedCall, b: &semantic::UnresolvedCall| {
            location_key(a)
                .cmp(&location_key(b))
                .then_with(|| a.operation.wire_cmp(&b.operation))
                .then_with(|| a.target.cmp(&b.target))
        };
        calls.sort_by(|a, b| {
            compare(a, b).then_with(|| a.task_site.is_some().cmp(&b.task_site.is_some()))
        });
        calls.dedup_by(|a, b| compare(a, b).is_eq());
    }
    semantic.unresolved_calls = unresolved;
    semantic.async_functions = std::mem::take(&mut semantic.async_functions)
        .into_iter()
        .map(|mut id| {
            remap(&mut id);
            id
        })
        .collect();
    let mut effect_calls = BTreeMap::<String, Vec<semantic::EffectCall>>::new();
    for (mut id, mut sites) in std::mem::take(&mut semantic.effect_calls) {
        remap(&mut id);
        for site in &mut sites {
            remap(&mut site.target);
        }
        effect_calls.entry(id).or_default().extend(sites);
    }
    for sites in effect_calls.values_mut() {
        let mut seen = HashMap::new();
        let mut merged: Vec<semantic::EffectCall> = Vec::new();
        for site in sites.drain(..) {
            let key = (
                site.target.clone(),
                site.location.path.clone(),
                site.location.start,
                site.location.end,
            );
            if let Some(&index) = seen.get(&key) {
                let existing: &mut semantic::EffectCall = &mut merged[index];
                if site.task_site.is_none() {
                    existing.task_site = None;
                }
                if existing.indirect.is_none() {
                    existing.indirect = site.indirect;
                }
                existing.fallback.extend(site.fallback);
            } else {
                seen.insert(key, merged.len());
                merged.push(site);
            }
        }
        for site in &mut merged {
            site.fallback.sort_unstable();
            site.fallback.dedup();
        }
        *sites = merged;
    }
    semantic.effect_calls = effect_calls;
    let mut witnesses = BTreeMap::<String, Vec<super::evidence::EffectFact>>::new();
    for (mut id, mut values) in std::mem::take(&mut semantic.witnesses) {
        remap(&mut id);
        for value in &mut values {
            if let Some(owner) = &mut value.witness.owner {
                remap(owner);
                *owner = source_spelling(owner);
            }
        }
        witnesses.entry(id).or_default().extend(values);
    }
    // Channel operations are source sites, not one observation per generic
    // instantiation. Preserve source order with an expected-linear hash pass.
    for values in witnesses.values_mut() {
        let mut seen = std::collections::HashSet::new();
        values.retain(|value| {
            let Some(cause) = &value.witness.cause else {
                return true;
            };
            if !cause.operation.channel() {
                return true;
            }
            seen.insert(cause.clone())
        });
    }
    semantic.witnesses = witnesses;
    ids
}

/// Source references in a never-instantiated body still form caller edges.
/// Declaration ranges are disjoint and references already have source order;
/// a merge sweep avoids scanning every template for every call.
pub(super) fn source_edges(
    sources: &HashMap<UnitId, Source>,
    paths: &HashMap<UnitId, String>,
    functions: &mut [Function],
    references: &[symbols::Reference],
) -> usize {
    if sources.is_empty() {
        return 0;
    }
    let spans: std::collections::HashSet<_> = sources
        .values()
        .flat_map(|s| s.callables.keys())
        .filter_map(|span| {
            Some((
                paths
                    .get(&crate::module::ModuleId(span.file_id.0))?
                    .as_str(),
                span.start,
                span.end,
            ))
        })
        .collect();
    let mut ranges: Vec<_> = functions
        .iter()
        .enumerate()
        .filter(|(_, f)| f.body_id.is_none())
        .flat_map(|(i, f)| {
            let spans = &spans;
            f.locations
                .iter()
                .filter(move |l| spans.contains(&(l.path.as_str(), l.start, l.end)))
                .map(move |l| (l.clone(), i))
        })
        .collect();
    if ranges.is_empty() {
        return 0;
    }
    ranges.sort_unstable_by(|a, b| (&a.0.path, a.0.start).cmp(&(&b.0.path, b.0.start)));
    let callable_ids: std::collections::HashSet<_> =
        functions.iter().map(|f| f.id.as_str()).collect();
    let mut pending = Vec::new();
    let mut range = 0;
    let mut visits = 0;
    for reference in references {
        visits += 1;
        let location = &reference.location;
        while ranges.get(range).is_some_and(|(l, _)| {
            l.path < location.path || (l.path == location.path && l.end <= location.start)
        }) {
            visits += 1;
            range += 1;
        }
        if let Some((l, caller)) = ranges.get(range)
            && l.path == location.path
            && l.start <= location.start
            && location.end <= l.end
            && matches!(reference.role.as_str(), "call" | "member")
            && callable_ids.contains(reference.target.as_str())
        {
            pending.push((*caller, reference.target.clone()));
        }
    }
    drop(callable_ids);
    let mut changed = std::collections::HashSet::new();
    for (caller, target) in pending {
        functions[caller].callees.push(target);
        changed.insert(caller);
    }
    for caller in changed {
        functions[caller].callees.sort_unstable();
        functions[caller].callees.dedup();
    }
    visits
}

/// Remove private nominal namespaces only after package identities are attached,
/// so dependency types retain their public package prefix.
pub(super) fn present_types(snapshot: &mut Snapshot, names: &display::TypeNames) {
    let modules: HashMap<_, _> = snapshot
        .functions
        .iter()
        .map(|f| {
            (
                f.id.as_str(),
                f.identity.as_ref().map(|i| i.module.as_str()),
            )
        })
        .collect();
    let present = |ty: &Type, module| {
        ty.map_names(|name| {
            let public = names.name(name, module);
            if crate::semantic::ids::has_internal_module_prefix(&public) {
                source_spelling(&public)
            } else {
                public
            }
        })
    };
    for symbol in &mut snapshot.semantic.symbols {
        let module = symbol.identity.as_ref().map(|i| i.module.as_str());
        if let Some(ty) = &mut symbol.ty {
            *ty = present(ty, module);
        }
        for ty in symbol
            .details
            .extends
            .iter_mut()
            .chain(&mut symbol.details.implements)
            .chain(&mut symbol.details.payload)
            .chain(&mut symbol.details.parameters)
            .chain(&mut symbol.details.constraint_alternatives)
        {
            *ty = present(ty, module);
        }
    }
    for expression in &mut snapshot.semantic.expressions {
        if let Some(ty) = &mut expression.ty {
            *ty = present(
                ty,
                modules.get(expression.function.as_str()).copied().flatten(),
            );
        }
    }
}

#[cfg(test)]
thread_local! { static REMAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_function_fixture(name: &str, id: &str) -> Function {
        serde_json::from_value(serde_json::json!({
            "id": id, "module": "main.wi", "name": name,
            "locations": [], "synthetic": false, "fingerprint": "body",
            "body_fingerprint": "body", "callees": [], "runtime_effects": 0,
            "unknown": false, "unresolved": []
        }))
        .unwrap()
    }

    fn generic_default_source() -> (Program, Source) {
        let tokens = crate::lexer::Lexer::new(
            "interface Read<T> { fn get(self) -> i64 { return 7; } } fn main() {}",
        )
        .tokenize()
        .unwrap();
        let (program, diagnostics) = crate::parser::Parser::new(tokens).parse();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let source = Source::capture(&program, &Default::default());
        (program, source)
    }

    #[test]
    fn unused_generic_default_keeps_creation_kind_through_restore_and_storage() {
        use crate::qualified_name::SyntheticKind;
        let (program, source) = generic_default_source();
        let unit = crate::module::ModuleId(0);
        let paths = HashMap::from([(unit, "main.wi".to_owned())]);
        let sources = HashMap::from([(unit, source)]);
        let mut captures = HashMap::from([(
            unit,
            capture_unit_declarations(
                &program,
                &CallGraph::default(),
                &Default::default(),
                &Facts::default(),
                &crate::semantic::symbols::SymbolTable::default(),
            ),
        )]);
        restore(&sources, &mut captures);
        let expected = FunctionId::synthetic_method(
            TypeId::local("Read"),
            "$default$get",
            SyntheticKind::InterfaceDefault,
        );
        assert!(captures[&unit].templates.contains(&expected));
        assert!(
            !captures[&unit]
                .templates
                .contains(&FunctionId::method(TypeId::local("Read"), "$default$get"))
        );
        let nodes = function_nodes(
            &captures,
            &paths,
            &|unit, id| (unit, id),
            HashMap::new(),
            None,
        )
        .unwrap();
        let function = &nodes[&(unit, expected)];
        assert_eq!(function.synthetic_kind, SyntheticKind::InterfaceDefault);
        let restored: Function =
            serde_json::from_slice(&serde_json::to_vec(function).unwrap()).unwrap();
        assert_eq!(restored.synthetic_kind, SyntheticKind::InterfaceDefault);
        assert_eq!(restored.name, function.name);
    }

    #[test]
    fn instantiated_generic_default_merge_kind_is_independent_of_order() {
        use crate::qualified_name::SyntheticKind;
        let (_, source) = generic_default_source();
        let (&span, _) = source.callables.iter().next().unwrap();
        let unit = crate::module::ModuleId(0);
        let sources = HashMap::from([(unit, source)]);
        let paths = HashMap::from([(unit, "main.wi".to_owned())]);
        for reverse in [false, true] {
            let mut copied = synthetic_function_fixture("Concrete::get", "copied");
            copied.locations.push(Location {
                display: None,
                path: "main.wi".to_owned(),
                start: span.start,
                end: span.end,
            });
            let mut declared = copied.clone();
            declared.name = "Read::$default$get".into();
            declared.id = node_id(&declared.module, &declared.name);
            declared.synthetic_kind = SyntheticKind::InterfaceDefault;
            let mut functions = vec![copied, declared];
            if reverse {
                functions.reverse();
            }
            aggregate(
                &sources,
                &paths,
                &mut functions,
                &mut SemanticFacts::default(),
            );
            assert_eq!(functions.len(), 1);
            assert_eq!(functions[0].name, "Read::$default$get");
            assert_eq!(functions[0].synthetic_kind, SyntheticKind::InterfaceDefault);
            let restored: Vec<Function> =
                serde_json::from_slice(&serde_json::to_vec(&functions).unwrap()).unwrap();
            assert_eq!(restored, functions);
        }
    }

    #[test]
    fn generic_dispatch_projection_uses_stored_source_provenance() {
        use crate::qualified_name::SyntheticKind;
        crate::semantic::ids::register_monomorph_name("Box$mono$abc", "Box", "abc");
        let mut generated = synthetic_function_fixture("$dispatch$Box$mono$abc::get", "dispatch");
        generated.synthetic_kind = SyntheticKind::Dispatch;
        generated.synthetic = true;
        generated.source_name = Some("Box$mono$abc::get".into());
        let mut functions = vec![generated];
        let remap = aggregate(
            &HashMap::new(),
            &HashMap::new(),
            &mut functions,
            &mut SemanticFacts::default(),
        );
        let projected = &functions[0];
        assert_eq!(projected.name, "$dispatch$Box::get");
        assert_eq!(projected.source_name.as_deref(), Some("Box::get"));
        assert_eq!(projected.synthetic_kind, SyntheticKind::Dispatch);
        assert_eq!(remap["dispatch"], projected.id);
        let restored: Function =
            serde_json::from_slice(&serde_json::to_vec(projected).unwrap()).unwrap();
        assert_eq!(restored, *projected);
    }
    #[test]
    fn qualified_dispatch_projection_is_idempotent_after_storage() {
        use crate::qualified_name::SyntheticKind;
        for namespace in ["$local", "$pkgtyped"] {
            crate::semantic::ids::register_synthetic_name(
                namespace,
                "",
                if namespace == "$local" {
                    SyntheticKind::LocalNamespace
                } else {
                    SyntheticKind::PackageNamespace
                },
            );
            crate::semantic::ids::register_monomorph_name("Box$mono$abc", "Box", "abc");
            let source = format!("{namespace}::module::Box$mono$abc::get");
            let name = format!("$dispatch${source}");
            let mut functions: Vec<Function> = vec![serde_json::from_value(serde_json::json!({
                "id":"dispatch", "module":"m.wi", "name":name,
                "source_name":source, "synthetic_kind":"Dispatch", "locations":[],
                "synthetic":true, "fingerprint":"", "body_fingerprint":"", "callees":[], "runtime_effects":0, "unknown":false, "unresolved":[]
            })).unwrap()];
            let sources = HashMap::from([(crate::module::ModuleId(0), Source::default())]);
            aggregate(
                &sources,
                &HashMap::new(),
                &mut functions,
                &mut SemanticFacts::default(),
            );
            assert_eq!(
                functions[0].name,
                format!("$dispatch${namespace}::module::Box::get")
            );
            assert_eq!(
                functions[0].source_name.as_deref(),
                Some("module::Box::get")
            );
            let expected = functions.clone();
            functions = serde_json::from_slice(&serde_json::to_vec(&functions).unwrap()).unwrap();
            aggregate(
                &sources,
                &HashMap::new(),
                &mut functions,
                &mut SemanticFacts::default(),
            );
            assert_eq!(functions, expected);
        }
    }

    #[test]
    fn operation_names_preserve_prefixes_and_scale_per_expression() {
        crate::semantic::ids::register_synthetic_name(
            "$pkg123",
            "",
            crate::qualified_name::SyntheticKind::PackageNamespace,
        );
        for name in ["fold", "push"] {
            crate::semantic::ids::register_monomorph_name(&format!("{name}$mono$abc"), name, "abc");
        }
        for count in [1, 16, 256, 4096] {
            let cases = [
                ("call:fold$mono$abc", "call:fold"),
                ("static:$pkg123::coll::fold$mono$abc", "static:coll::fold"),
                ("static:$local::coll::fold$mono$abc", "static:coll::fold"),
                ("method:push$mono$abc", "method:push"),
                ("io:print", "io:print"),
                ("write:field", "write:field"),
                ("wait:await", "wait:await"),
                ("allocate:new", "allocate:new"),
            ];
            let mut semantic = SemanticFacts::default();
            for _ in 0..count {
                for (operation, _) in cases {
                    semantic.expressions.push(
                        serde_json::from_value(serde_json::json!({
                            "function":"f", "location":{"path":"m.wi","start":0,"end":1},
                            "ty":null,"target":null,"operation":operation,"fingerprint":"same",
                            "flow":0,"node":0,"occurrences":[0]
                        }))
                        .unwrap(),
                    );
                }
            }
            // Source metadata enables aggregation even without concrete functions.
            let sources = HashMap::from([(crate::module::ModuleId(0), Source::default())]);
            REMAPS.with(|visits| visits.set(0));
            aggregate(&sources, &HashMap::new(), &mut vec![], &mut semantic);
            assert_eq!(REMAPS.with(|visits| visits.get()), count * cases.len());
            for (i, expression) in semantic.expressions.iter().enumerate() {
                assert_eq!(
                    expression
                        .operation
                        .as_ref()
                        .map(ToString::to_string)
                        .as_deref(),
                    Some(cases[i % cases.len()].1)
                );
            }
            println!(
                "expressions={} expression_visits={}",
                count * cases.len(),
                REMAPS.with(|visits| visits.get())
            );
        }
    }
    #[test]
    fn source_names_preserve_method_segments_and_lambda_locations() {
        crate::semantic::ids::register_synthetic_name(
            "$pkg123",
            "",
            crate::qualified_name::SyntheticKind::PackageNamespace,
        );
        for name in ["Ring", "fold"] {
            crate::semantic::ids::register_monomorph_name(&format!("{name}$mono$abc"), name, "abc");
        }
        assert_eq!(
            source_spelling("$pkg123::coll::Ring$mono$abc::push"),
            "coll::Ring::push"
        );
        assert_eq!(
            source_spelling("<lambda fold$mono$abc@10:20>"),
            "<lambda fold@10:20>"
        );
        assert_ne!(
            source_spelling("<lambda fold$mono$abc@10:20>"),
            source_spelling("<lambda fold$mono$abc@30:40>")
        );
        let mut functions: Vec<Function> = vec![serde_json::from_value(serde_json::json!({
            "id":"existing-dispatch-id", "module":"m.wi", "name":"C::$dispatch", "locations":[],
            "synthetic":true, "fingerprint":"", "body_fingerprint":"", "callees":[], "runtime_effects":0, "unknown":false, "unresolved":[]
        })).unwrap()];
        aggregate(
            &HashMap::new(),
            &HashMap::new(),
            &mut functions,
            &mut SemanticFacts::default(),
        );
        assert_eq!(functions[0].id, "existing-dispatch-id");
    }
    #[test]
    fn uninstantiated_source_edges_sweep_references_once() {
        for n in [16, 64, 256, 1024] {
            let path = "source.wi";
            let mut source = Source::default();
            let mut functions: Vec<Function> = (0..n).map(|i| {
                let span = Span::new(i * 10, i * 10 + 9, 1, 1);
                source.callables.insert(span, (format!("f{i}"), span, crate::qualified_name::SyntheticKind::Source));
                serde_json::from_value(serde_json::json!({
                    "id":format!("f{i}"), "module":path, "name":format!("f{i}"),
                    "locations":[{"path":path,"start":span.start,"end":span.end}], "synthetic":false,
                    "fingerprint":"", "body_fingerprint":"", "callees":[], "runtime_effects":0, "unknown":true, "unresolved":[]
                })).unwrap()
            }).collect();
            let references: Vec<_> = (0..n)
                .flat_map(|i| {
                    [
                        symbols::Reference {
                            identity: None,
                            target: "f0".into(),
                            role: "call".into(),
                            ty: None,
                            location: Location {
                                display: None,
                                path: path.into(),
                                start: i * 10 + 5,
                                end: i * 10 + 6,
                            },
                        },
                        // The end boundary is outside the declaration. It must never
                        // add the unrelated target to either adjacent caller.
                        symbols::Reference {
                            identity: None,
                            target: "f1".into(),
                            role: "call".into(),
                            ty: None,
                            location: Location {
                                display: None,
                                path: path.into(),
                                start: i * 10 + 9,
                                end: i * 10 + 10,
                            },
                        },
                    ]
                })
                .collect();
            let visits = source_edges(
                &HashMap::from([(UnitId::ENTRY, source)]),
                &HashMap::from([(UnitId::ENTRY, path.into())]),
                &mut functions,
                &references,
            );
            assert_eq!(visits, 3 * n);
            assert!(functions.iter().all(|f| f.callees == ["f0"]));
            println!(
                "unused_bodies={n} references={} sweep_visits={visits} caller_edges={n}",
                references.len()
            );
        }
    }
    #[test]
    fn unresolved_calls_follow_merged_identities_once_per_site() {
        for declarations in [1, 8, 64] {
            for instances in [1, 8, 64] {
                let sites = 4;
                let n = declarations * instances;
                for i in 0..n {
                    let source = format!("f{}", i / instances);
                    crate::semantic::ids::register_monomorph_name(
                        &format!("{source}$mono${i}"),
                        &source,
                        &i.to_string(),
                    );
                    crate::semantic::ids::register_monomorph_name(
                        &format!("g$mono${i}"),
                        "g",
                        &i.to_string(),
                    );
                }
                let mut functions: Vec<Function> = (0..n).map(|i| serde_json::from_value(serde_json::json!({
                    "id":format!("f{i}"), "module":"m.wi", "name":format!("f{}$mono${i}", i / instances),
                    "locations":[{"path":"m.wi","start": i / instances * 10,"end": i / instances * 10+9}],
                    "synthetic":false, "fingerprint":"same", "body_fingerprint":"same",
                    "callees":[], "runtime_effects":0, "unknown":true, "unresolved":["indirect-or-unresolved"]
                })).unwrap()).collect();
                let mut semantic = SemanticFacts::default();
                for i in 0..n {
                    let start = i / instances * 10;
                    let calls = (0..sites)
                        .rev()
                        .map(|s| {
                            serde_json::from_value(serde_json::json!({
                                "operation": if s == 0 { format!("call:g$mono${i}") } else { "f".to_owned() },
                                "location":{"path":"m.wi","start":start + s,"end":start + s + 1}
                            }))
                            .unwrap()
                        })
                        .collect();
                    semantic.unresolved_calls.insert(format!("f{i}"), calls);
                }
                REMAPS.with(|count| count.set(0));
                aggregate(
                    &HashMap::new(),
                    &HashMap::new(),
                    &mut functions,
                    &mut semantic,
                );
                let ids: std::collections::HashSet<_> =
                    functions.iter().map(|f| f.id.as_str()).collect();
                assert_eq!(semantic.unresolved_calls.len(), declarations);
                for (owner, calls) in &semantic.unresolved_calls {
                    assert!(ids.contains(owner.as_str()));
                    assert_eq!(calls.len(), sites);
                    assert!(
                        calls
                            .windows(2)
                            .all(|w| w[0].location.start < w[1].location.start)
                    );
                    assert_eq!(
                        calls[0].operation,
                        super::super::operation::Operation::Call("g".into())
                    );
                    assert!(
                        calls.iter().skip(1).all(|c| c.operation
                            == super::super::operation::Operation::Other("f".into()))
                    );
                }
                // One remap per input owner; callees and other facts are empty.
                let remaps = REMAPS.with(|count| count.get());
                assert_eq!(remaps, n);
                println!(
                    "declarations={declarations} instances={instances} input_sites={} owner_remaps={remaps} output_sites={}",
                    n * sites,
                    semantic
                        .unresolved_calls
                        .values()
                        .map(Vec::len)
                        .sum::<usize>()
                );
            }
        }
    }

    #[test]
    fn generic_call_site_merge_preserves_ordinary_boundaries_in_both_orders() {
        for ordinary_first in [false, true] {
            for i in 0..2 {
                crate::semantic::ids::register_monomorph_name(
                    &format!("boundary$mono${i}"),
                    "boundary",
                    &i.to_string(),
                );
                crate::semantic::ids::register_monomorph_name(
                    &format!("missing$mono${i}"),
                    "missing",
                    &i.to_string(),
                );
            }
            let mut functions: Vec<Function> = (0..2)
                .map(|i| {
                    serde_json::from_value(serde_json::json!({
                        "id":format!("f{i}"), "module":"m.wi", "name":format!("boundary$mono${i}"),
                        "locations":[{"path":"m.wi","start":0,"end":20}],
                        "synthetic":false, "fingerprint":"same", "body_fingerprint":"same",
                        "callees":[], "runtime_effects":0, "unknown":true, "unresolved":[]
                    }))
                    .unwrap()
                })
                .collect();
            let mut semantic = SemanticFacts::default();
            let location = super::Location {
                display: None,
                path: "m.wi".into(),
                start: 2,
                end: 10,
            };
            for i in 0..2 {
                let spawned = (i == 0) != ordinary_first;
                semantic.effect_calls.insert(
                    format!("f{i}"),
                    vec![semantic::EffectCall {
                        target: "f0".into(),
                        indirect: Some("callback".into()),
                        fallback: vec![format!("reason-{i}")],
                        location: location.clone(),
                        task_site: spawned.then(|| location.clone()),
                    }],
                );
                semantic.unresolved_calls.insert(
                    format!("f{i}"),
                    vec![semantic::UnresolvedCall {
                        operation: "missing".into(),
                        target: Some(format!("m.wi#missing$mono${i}")),
                        location: location.clone(),
                        task_site: spawned.then(|| location.clone()),
                    }],
                );
            }
            aggregate(
                &HashMap::new(),
                &HashMap::new(),
                &mut functions,
                &mut semantic,
            );
            assert_eq!(functions.len(), 1);
            let owner = &functions[0].id;
            let calls = &semantic.effect_calls[owner];
            assert_eq!(calls.len(), 1);
            assert!(calls[0].task_site.is_none());
            assert_eq!(calls[0].fallback, ["reason-0", "reason-1"]);
            let unresolved = &semantic.unresolved_calls[owner];
            assert_eq!(unresolved.len(), 1);
            assert!(unresolved[0].task_site.is_none());
            assert_eq!(unresolved[0].target.as_deref(), Some("m.wi#missing"));
        }
    }
    #[test]
    fn aggregation_visits_each_instantiation_evidence_once() {
        for declarations in [1, 8, 64] {
            for instances in [1, 8, 64] {
                let n = declarations * instances;
                for i in 0..n {
                    let source = format!("f{}", i / instances);
                    crate::semantic::ids::register_monomorph_name(
                        &format!("{source}$mono${i}"),
                        &source,
                        &i.to_string(),
                    );
                    crate::semantic::ids::register_monomorph_name(
                        &format!("g$mono${i}"),
                        "g",
                        &i.to_string(),
                    );
                }
                let mut functions: Vec<Function> = (0..n).map(|i| serde_json::from_value(serde_json::json!({
                    "id":format!("f{i}"), "module":"m.wi", "name":format!("f{}$mono${i}", i / instances),
                    "locations":[{"path":"m.wi","start": i / instances * 10,"end": i / instances * 10+9}],
                    "synthetic":false, "fingerprint":"same", "body_fingerprint":"same",
                    "callees":[format!("f{}", (i + 1) % n)], "runtime_effects":1 << (i % 4), "unknown":false, "unresolved":[]
                })).unwrap()).collect();
                let mut semantic = SemanticFacts::default();
                for i in 0..n {
                    semantic
                        .compiler_effects
                        .insert(format!("f{i}"), 1 << (i % 4));
                    semantic.witnesses.insert(
                        format!("f{i}"),
                        vec![super::super::evidence::EffectFact {
                            effect: 1 << (i % 4),
                            witness: super::super::evidence::Witness {
                                owner: Some(format!("f{i}")),
                                ..super::super::evidence::Witness::new(
                                    super::super::evidence::WitnessKind::RuntimeCapability,
                                )
                            },
                            paths: None,
                        }],
                    );
                }
                REMAPS.with(|count| count.set(0));
                aggregate(
                    &HashMap::new(),
                    &HashMap::new(),
                    &mut functions,
                    &mut semantic,
                );
                assert_eq!(functions.len(), declarations);
                assert_eq!(semantic.compiler_effects.len(), declarations);
                assert_eq!(semantic.witnesses.values().map(Vec::len).sum::<usize>(), n);
                let ids: std::collections::HashSet<_> =
                    functions.iter().map(|f| f.id.as_str()).collect();
                for f in &functions {
                    assert!(!f.name.contains("$mono$"));
                    assert!(f.callees.iter().all(|id| ids.contains(id.as_str())));
                    if instances >= 4 {
                        assert_eq!(f.runtime_effects, 15);
                    }
                }
                let remaps = REMAPS.with(|count| count.get());
                assert_eq!(remaps, 4 * n);
                println!(
                    "declarations={declarations} instances={instances} input_nodes={n} id_remaps={remaps} output_nodes={}",
                    functions.len()
                );
            }
        }
    }
}
