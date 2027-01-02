//! Instance-field reassignment summary.
//!
//! Willow fields have no `readonly` spelling: every instance field can be
//! assigned wherever it is visible. A class value shared by several tasks is
//! only race-free when none of its fields is written after construction, so
//! the `Sync` rule needs to know which fields are ever reassigned.
//!
//! The summary is syntactic and whole-program. One walk per body records the
//! field writes it contains; resolution then maps them to field declarations:
//!
//! * `self.f = …` (or `&self.f`) inside a class method resolves through the
//!   enclosing class's declared base chain to the declaration of `f`;
//! * the same write directly in an `init` body is construction and is ignored
//!   while the object is still private to `init`. Once `self` escapes (any use
//!   other than `self.f` — a call argument or receiver, a binding, a capture),
//!   another task may already hold it, so every later write counts, as do
//!   deferred writes and writes in a lambda created by `init`;
//! * a subclass `init`'s writes after `super.init` count when a constructor
//!   on the base chain lets `self` escape; a base missing from the class
//!   index (import alias, mangled name) is assumed to escape;
//! * parameter types, annotated locals, `new` expressions and local aliases
//!   identify the receiver's class. Lexical shadowing is tracked. Import paths
//!   resolve to module-scoped class declarations, including inherited fields;
//! * other receivers remain unknown and conservatively mark every field named
//!   `f`. Unknown/shadowed generic parameters are never treated as a class.
//!
//! A `&expr.f` call argument counts as a write because a reference parameter
//! may be `&mut`. The analysis over-approximates writes (never misses one), so
//! it can only make fewer classes `Sync`.

use crate::parser::ast::ExprKind;
use crate::qualified_name::QualifiedName;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::diagnostics::{FileId, Span};
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::array_evidence::ArrayEvidence;
use crate::semantic::scopes::Scopes;

/// One syntactic field write. `self_class` is the receiver's nominal type
/// spelling in `file` (also used for `self`); `None` means unresolved.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RawFieldWrite {
    pub(crate) file: FileId,
    pub(crate) self_class: Option<String>,
    pub(crate) field: String,
    pub(crate) kind: WriteKind,
}

/// How a recorded fact of a body takes part in the summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WriteKind {
    /// A write after construction.
    Write,
    /// A constructor's `self.f` write that runs after its base constructor
    /// (`super.init`, or anywhere when that call is implicit). It is a write
    /// only when a constructor on the base chain lets `self` escape.
    AfterBaseInit,
    /// Marker (empty `field`): a constructor of `self_class` lets `self`
    /// escape, so its subclasses' later `init` writes can race.
    InitEscapes,
}

/// Where a body sits, which decides how `self.f = …` is classified.
#[derive(Clone, Copy)]
pub(crate) enum WriteContext<'a> {
    /// Free function, static initializer, or interface default body.
    Free,
    Method(&'a str),
    Constructor(&'a str),
}

/// Fields that may be written after their object has been constructed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FieldWrites {
    /// A retained check replaces this between revisions; every environment
    /// that shares this summary then reads the new evidence.
    arrays: RefCell<Rc<ArrayEvidence>>,
    /// Field names written through an unresolved receiver.
    pub(crate) by_name: HashMap<String, usize>,
    /// Resolved field declarations, including writes through other receivers.
    pub(crate) declarations: HashMap<Span, usize>,
    /// Declarations of classes whose base constructor chain may let `self`
    /// escape (an unresolved base counts as escaping).
    escaping_base_init: HashSet<Span>,
}

impl FieldWrites {
    /// The array evidence every checker of the current revision reads.
    pub(crate) fn arrays(&self) -> Rc<ArrayEvidence> {
        Rc::clone(&self.arrays.borrow())
    }

    pub(crate) fn set_arrays(&self, evidence: Rc<ArrayEvidence>) -> Rc<ArrayEvidence> {
        self.arrays.replace(evidence)
    }

    /// Whether the instance field declared at `span` as `name` may be
    /// reassigned after construction.
    pub fn is_reassigned(&self, name: &str, span: Span) -> bool {
        self.by_name.contains_key(name) || self.declarations.contains_key(&span)
    }

    /// Whether `super.init(…)` of the class declared at `class_span` may let
    /// `self` escape: some constructor on its base chain uses `self` other
    /// than as a direct `self.f` read or write. Such a subclass must assign
    /// its own fields before `super.init(…)`, because the escaped object
    /// (or a virtual call on it) can read them.
    pub fn base_init_escapes(&self, class_span: Span) -> bool {
        self.escaping_base_init.contains(&class_span)
    }

    /// Resolve against declarations and import identities without hydrating bodies.
    pub(crate) fn resolve_programs<'a, 'w>(
        programs: impl IntoIterator<Item = (&'a str, &'a Program)>,
        dependencies: Option<&'a crate::compiler_db::dependencies::ModuleDependencies>,
        writes: impl IntoIterator<Item = &'w RawFieldWrite>,
    ) -> Self {
        Self::resolve_with_index(programs, dependencies, writes, None)
    }

    pub(crate) fn resolve_with_index<'a, 'w>(
        programs: impl IntoIterator<Item = (&'a str, &'a Program)>,
        dependencies: Option<&'a crate::compiler_db::dependencies::ModuleDependencies>,
        writes: impl IntoIterator<Item = &'w RawFieldWrite>,
        index: Option<&mut Resolution>,
    ) -> Self {
        let programs: Vec<_> = programs.into_iter().collect();
        let mut resolver = Resolver::new(programs.iter().flat_map(|(_, p)| classes(p)));
        resolver.names.dependencies = dependencies;
        for (namespace, program) in programs {
            for class in classes(program) {
                let id = resolver
                    .names
                    .local(class.span.file_id, &class.name)
                    .expect("indexed class");
                resolver.names.qualify(namespace, &class.name, id);
            }
            resolver.names.add_imports(program);
        }
        resolver.resolve(writes, index).0
    }

    #[cfg(test)]
    pub(crate) fn resolve_counted<'c, 'w>(
        classes: impl IntoIterator<Item = &'c ClassDecl>,
        writes: impl IntoIterator<Item = &'w RawFieldWrite>,
    ) -> (Self, usize) {
        Resolver::new(classes).resolve(writes, None)
    }

    pub(crate) fn from_program(program: &Program) -> Self {
        let mut writes = HashSet::new();
        for_each_body(program, |body, context, params, type_params| {
            writes.extend(body.collect_with_bindings(context, params, type_params));
        });
        let result = Self::resolve_programs(std::iter::once(("", program)), None, &writes);
        result.set_arrays(Rc::new(ArrayEvidence::new(
            super::array_method_effects::solve(&[("", program)], &HashMap::new()),
        )));
        result
    }
}

/// Build-wide lookup of one kind of named declaration (classes,
/// interfaces, functions, ...). A declaration's identity is its index in the
/// caller's inventory, never a bare name. A name resolves in its own file,
/// then through the file's import aliases, then as a qualified path (including
/// package dependencies).
#[derive(Default)]
pub(crate) struct DeclNames<'a> {
    pub(crate) dependencies: Option<&'a crate::compiler_db::dependencies::ModuleDependencies>,
    local: HashMap<FileId, HashMap<std::borrow::Cow<'a, str>, usize>>,
    qualified: HashMap<String, usize>,
    implicit: HashMap<String, usize>,
    imports: HashMap<FileId, HashMap<String, String>>,
}

impl<'a> DeclNames<'a> {
    /// Index `decls` (declaring file, name) by their position.
    pub(crate) fn new(decls: impl IntoIterator<Item = (FileId, &'a str)>) -> Self {
        let mut local: HashMap<FileId, HashMap<std::borrow::Cow<'_, str>, usize>> = HashMap::new();
        for (id, (file, name)) in decls.into_iter().enumerate() {
            local.entry(file).or_default().insert(name.into(), id);
        }
        Self {
            dependencies: None,
            local,
            qualified: HashMap::new(),
            implicit: HashMap::new(),
            imports: HashMap::new(),
        }
    }

    /// The declaration named `name` in `file` itself.
    pub(crate) fn local(&self, file: FileId, name: &str) -> Option<usize> {
        self.local.get(&file)?.get(name).copied()
    }

    /// Make declaration `id` reachable as `namespace::name`.
    pub(crate) fn qualify(&mut self, namespace: &str, name: &str, id: usize) {
        let qualified = if namespace.is_empty() {
            name.to_owned()
        } else {
            QualifiedName::join(namespace, name)
        };
        self.qualified.insert(qualified, id);
    }

    /// Register a prelude name after local declarations and explicit imports,
    /// but before another unit's unqualified declaration.
    pub(crate) fn add_implicit(&mut self, name: &str, id: usize) {
        self.implicit.insert(name.to_owned(), id);
    }

    /// Record the import aliases of `program`.
    pub(crate) fn add_imports(&mut self, program: &Program) {
        for import in &program.imports {
            let alias = import
                .alias
                .as_deref()
                .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment());
            self.imports
                .entry(import.span.file_id)
                .or_default()
                .insert(alias.to_owned(), import.path.clone());
        }
    }

    pub(crate) fn import_path(&self, file: FileId, alias: &str) -> Option<&str> {
        self.imports.get(&file)?.get(alias).map(String::as_str)
    }

    pub(crate) fn lookup(&self, file: FileId, name: &str) -> Option<usize> {
        self.resolve_name(file, name, self.dependencies)
    }

    fn resolve_name(
        &self,
        file: FileId,
        name: &str,
        dependencies: Option<&crate::compiler_db::dependencies::ModuleDependencies>,
    ) -> Option<usize> {
        if let Some(id) = self.local(file, name) {
            return Some(id);
        }
        // A specialization spells each nominal argument with a private
        // `$type$mono$` alias. It was registered with the build-wide
        // identity of its declaration (module-qualified, bare in the root
        // module), which is never relative to the file using the alias.
        if QualifiedName::new(name).last_segment().starts_with('$')
            && crate::semantic::ids::synthetic_name_kind(name)
                == crate::qualified_name::SyntheticKind::NominalAlias
        {
            let identity = crate::semantic::ids::source_name(name);
            return (identity != name)
                .then(|| self.qualified(file, &identity, dependencies))
                .flatten();
        }
        let (head, tail) = QualifiedName::new(name)
            .split_first()
            .map_or((name, None), |(h, t)| (h, Some(t)));
        if let Some(path) = self.import_path(file, head) {
            return match tail {
                Some(tail) => self.qualified(file, &QualifiedName::join(path, tail), dependencies),
                None => self.qualified(file, path, dependencies),
            };
        }
        self.implicit
            .get(name)
            .copied()
            .or_else(|| self.qualified(file, name, dependencies))
    }

    fn qualified(
        &self,
        file: FileId,
        name: &str,
        dependencies: Option<&crate::compiler_db::dependencies::ModuleDependencies>,
    ) -> Option<usize> {
        if let Some(id) = self.qualified.get(name) {
            return Some(*id);
        }
        let (module, decl) = QualifiedName::new(&name).split_last()?;
        let unit = dependencies?.unit_for_path(crate::module::ModuleId(file.0), module)?;
        self.local(FileId(unit.0), decl)
    }
}

/// Immutable resolution environment shared with later body revisions.
/// Each class extends the persistent field map of its base.
#[derive(Default)]
pub(crate) struct Resolution {
    names: DeclNames<'static>,
    classes: Vec<(Span, im::HashMap<String, Span>)>,
    pub(crate) children: HashMap<Span, Vec<Span>>,
    pub(crate) escapes: HashMap<Span, usize>,
    pub(crate) conditional: HashMap<Span, im::HashMap<(String, Option<Span>), usize>>,
}
impl Resolution {
    pub(crate) fn resolve(
        &self,
        write: &RawFieldWrite,
        deps: &crate::compiler_db::dependencies::ModuleDependencies,
    ) -> Option<(Span, Option<Span>)> {
        let id = self
            .names
            .resolve_name(write.file, write.self_class.as_deref()?, Some(deps))?;
        let (class, fields) = self.classes.get(id)?;
        Some((*class, fields.get(&write.field).copied()))
    }
}

/// Declaration identity is an index into the input class inventory, never a
/// bare class or field name. Fields and lexical scopes both have indexed lookup.
struct Resolver<'a> {
    classes: Vec<&'a ClassDecl>,
    names: DeclNames<'a>,
    fields: Vec<HashMap<&'a str, Span>>,
    bases: Vec<Option<Result<usize, ()>>>,
    escaping: HashSet<usize>,
    escapes: HashMap<usize, bool>,
}

impl<'a> Resolver<'a> {
    fn new(classes: impl IntoIterator<Item = &'a ClassDecl>) -> Self {
        let classes: Vec<_> = classes.into_iter().collect();
        let names = DeclNames::new(classes.iter().map(|c| (c.span.file_id, c.name.as_str())));
        let fields = classes
            .iter()
            .map(|c| {
                c.fields
                    .iter()
                    .filter(|f| !f.is_static())
                    .map(|f| (f.name.as_str(), f.span))
                    .collect()
            })
            .collect();
        Self {
            classes,
            names,
            fields,
            bases: Vec::new(),
            escaping: HashSet::new(),
            escapes: HashMap::new(),
        }
    }

    fn class(&self, file: FileId, name: &str) -> Option<usize> {
        self.names.lookup(file, name)
    }

    fn resolve<'w>(
        mut self,
        writes: impl IntoIterator<Item = &'w RawFieldWrite>,
        mut index: Option<&mut Resolution>,
    ) -> (FieldWrites, usize) {
        self.bases = self
            .classes
            .iter()
            .map(|c| {
                c.base_class
                    .as_ref()
                    .map(|base| self.class(c.span.file_id, &base.spelling()).ok_or(()))
            })
            .collect();
        let writes: Vec<_> = writes.into_iter().collect();
        for write in &writes {
            if write.kind == WriteKind::InitEscapes
                && let Some(id) = write
                    .self_class
                    .as_deref()
                    .and_then(|name| self.class(write.file, name))
            {
                self.escaping.insert(id);
                if let Some(r) = index.as_deref_mut() {
                    *r.escapes.entry(self.classes[id].span).or_default() += 1;
                }
            }
        }
        let mut summary = FieldWrites::default();
        // Memoized chain walks: every class is resolved once.
        for id in 0..self.classes.len() {
            let escapes = match self.bases[id] {
                None => false,
                Some(Err(())) => true,
                Some(Ok(base)) => self.chain_escapes(base),
            };
            if escapes {
                summary.escaping_base_init.insert(self.classes[id].span);
            }
        }
        if let Some(r) = index.as_deref_mut() {
            r.classes = self
                .classes
                .iter()
                .map(|c| (c.span, im::HashMap::new()))
                .collect();
        }
        let mut by_owner = vec![Vec::new(); self.classes.len()];
        for write in writes {
            if write.kind == WriteKind::InitEscapes {
                continue;
            }
            let owner = write
                .self_class
                .as_deref()
                .and_then(|name| self.class(write.file, name));
            let Some(id) = owner else {
                *summary.by_name.entry(write.field.clone()).or_default() += 1;
                continue;
            };
            if index.is_none()
                && write.kind == WriteKind::AfterBaseInit
                && !summary.escaping_base_init.contains(&self.classes[id].span)
            {
                continue;
            }
            by_owner[id].push(write);
        }

        // Resolve all fields in one traversal of the inheritance forest.
        // Indexed scope stacks provide the nearest declaring field in O(1),
        // avoiding a separate ancestor walk for every distinct written field.
        let mut children = vec![Vec::new(); self.classes.len()];
        let mut stack = Vec::new();
        for (id, base) in self.bases.iter().enumerate() {
            match base {
                Some(Ok(base)) => children[*base].push(id),
                _ => stack.push((id, false)),
            }
        }
        let mut fields = Scopes::default();
        let mut visited = vec![false; self.classes.len()];
        let mut resolutions = 0;
        while let Some((id, exit)) = stack.pop() {
            if exit {
                fields.pop();
                continue;
            }
            visited[id] = true;
            fields.push();
            for (name, span) in &self.fields[id] {
                fields.insert((*name).to_owned(), *span);
            }
            if let Some(r) = index.as_deref_mut() {
                let mut all = if let Some(Ok(base)) = self.bases[id] {
                    r.children
                        .entry(self.classes[base].span)
                        .or_default()
                        .push(self.classes[id].span);
                    r.classes[base].1.clone()
                } else {
                    im::HashMap::new()
                };
                all.extend(
                    self.fields[id]
                        .iter()
                        .map(|(name, span)| ((*name).to_owned(), *span)),
                );
                r.classes[id].1 = all;
            }
            for write in &by_owner[id] {
                if write.kind == WriteKind::AfterBaseInit
                    && let Some(r) = index.as_deref_mut()
                {
                    let class = self.classes[id].span;
                    *r.conditional
                        .entry(class)
                        .or_default()
                        .entry((write.field.clone(), fields.get(&write.field).copied()))
                        .or_default() += 1;
                    if !summary.escaping_base_init.contains(&class) {
                        continue;
                    }
                }
                resolutions += 1;
                match fields.get(&write.field) {
                    Some(span) => {
                        *summary.declarations.entry(*span).or_default() += 1;
                    }
                    None => {
                        *summary.by_name.entry(write.field.clone()).or_default() += 1;
                    }
                }
            }
            stack.push((id, true));
            stack.extend(children[id].iter().map(|&child| (child, false)));
        }
        // Cycles (diagnosed by class checking) and their descendants cannot
        // belong to the rooted forest. Never lose their writes on an error path.
        for (id, writes) in by_owner.iter().enumerate() {
            if !visited[id] {
                for write in writes {
                    *summary.by_name.entry(write.field.clone()).or_default() += 1;
                }
            }
        }
        if let Some(r) = index
            && !r.classes.is_empty()
        {
            r.names.local = self
                .names
                .local
                .into_iter()
                .map(|(file, names)| {
                    (
                        file,
                        names
                            .into_iter()
                            .map(|(n, id)| (std::borrow::Cow::Owned(n.into_owned()), id))
                            .collect(),
                    )
                })
                .collect();
            r.names.imports = self.names.imports;
            r.names.qualified = self.names.qualified;
        }
        (summary, resolutions)
    }

    /// Iterative path compression: each ancestor is computed once, including
    /// missing bases and cycles (both conservatively escaping).
    fn chain_escapes(&mut self, start: usize) -> bool {
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        let mut id = start;
        let result = loop {
            if let Some(result) = self.escapes.get(&id) {
                break *result;
            }
            if !seen.insert(id) {
                break true;
            }
            path.push(id);
            if self.escaping.contains(&id) {
                break true;
            }
            match self.bases[id] {
                None => break false,
                Some(Err(())) => break true,
                Some(Ok(base)) => id = base,
            }
        };
        for id in path {
            self.escapes.insert(id, result);
        }
        result
    }
}

/// Every class declaration of `program`.
pub(crate) fn classes(program: &Program) -> impl Iterator<Item = &ClassDecl> {
    program.items.iter().filter_map(|item| match item {
        Item::Class(class) => Some(class),
        _ => None,
    })
}

/// A body-bearing slot of a program.
pub(crate) enum BodyRef<'a> {
    Block(&'a Block),
    /// A static-field initializer expression.
    Initializer(&'a Expr),
}

impl BodyRef<'_> {
    pub(crate) fn collect_with_bindings(
        &self,
        context: WriteContext<'_>,
        params: &[Param],
        type_params: &[String],
    ) -> HashSet<RawFieldWrite> {
        let mut collector = Collector {
            context,
            bindings: Scopes::with_frame([]),
            type_params: type_params.iter().map(String::as_str).collect(),
            lambda_depth: 0,
            scope_kinds: Vec::new(),
            let_types: Vec::new(),
            self_escaped: false,
            after_base_init: false,
            writes: HashSet::new(),
        };
        for param in params {
            let ty = collector.nominal(&param.ty);
            collector.bindings.insert(param.name.clone(), ty);
        }
        match self {
            BodyRef::Block(block) if matches!(context, WriteContext::Constructor(_)) => {
                collector.visit_constructor_body(block)
            }
            BodyRef::Block(block) => collector.walk(AstEvent::Block(block)),
            BodyRef::Initializer(expr) => collector.walk(AstEvent::Expr(expr)),
        }
        collector.writes
    }
}

/// Visit every body slot of `program` with its write context.
pub(crate) fn for_each_body<'a>(
    program: &'a Program,
    mut f: impl FnMut(BodyRef<'a>, WriteContext<'a>, &'a [Param], &'a [String]),
) {
    for item in &program.items {
        match item {
            Item::Effect(_) => {}
            Item::Function(function) => f(
                BodyRef::Block(&function.body),
                WriteContext::Free,
                &function.params,
                &function.type_params,
            ),
            Item::Class(class) => {
                for method in &class.methods {
                    f(
                        BodyRef::Block(&method.body),
                        WriteContext::Method(&class.name),
                        &method.params,
                        &class.type_params,
                    );
                }
                for constructor in &class.constructors {
                    f(
                        BodyRef::Block(&constructor.body),
                        WriteContext::Constructor(&class.name),
                        &constructor.params,
                        &class.type_params,
                    );
                }
                for field in &class.fields {
                    if let Some(expr) = &field.initializer {
                        f(
                            BodyRef::Initializer(expr),
                            WriteContext::Free,
                            &[],
                            &class.type_params,
                        );
                    }
                }
            }
            Item::Interface(interface) => {
                for method in &interface.methods {
                    if let Some(body) = &method.default_body {
                        f(
                            BodyRef::Block(body),
                            WriteContext::Free,
                            &method.params,
                            &interface.type_params,
                        );
                    }
                }
            }
            Item::Enum(_) => {}
        }
    }
}

struct Collector<'a> {
    context: WriteContext<'a>,
    bindings: Scopes<Option<String>>,
    type_params: HashSet<&'a str>,
    lambda_depth: usize,
    /// One entry per open walker scope: whether it is a lambda's scope.
    scope_kinds: Vec<bool>,
    /// Receiver types of the `let`s whose initializer is being walked.
    let_types: Vec<Option<String>>,
    /// In a constructor: `self` may already be visible outside `init`.
    self_escaped: bool,
    /// In a constructor: the base constructor has already run.
    after_base_init: bool,
    writes: HashSet<RawFieldWrite>,
}

fn is_self(expr: &Expr) -> bool {
    matches!(expr, Expr { kind: ExprKind::Var { name }, .. } if name == "self")
}

fn is_super(expr: &Expr) -> bool {
    matches!(expr, Expr { kind: ExprKind::Var { name }, .. } if name == "super")
}

impl Collector<'_> {
    fn nominal(&self, mut ty: &Type) -> Option<String> {
        // Lambda annotations retain reference mode in the type. The inventory
        // still resolves field writes against the referenced nominal owner.
        while let Type::Reference(inner, _) = ty {
            ty = inner;
        }
        match ty {
            Type::Named(name) | Type::Generic(name, _)
                if !self.type_params.contains(name.as_str()) =>
            {
                Some(name.clone())
            }
            _ => None,
        }
    }

    fn receiver(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr {
                kind: ExprKind::New { data: call },
                ..
            } if !self.type_params.contains(call.class_name.as_str()) => {
                Some(call.class_name.clone())
            }
            Expr {
                kind: ExprKind::Var { name },
                ..
            } => self.bindings.get(name).cloned().flatten(),
            _ => None,
        }
    }
    /// Top-level statements run in order and a loop is one statement, so
    /// every write in or after the first statement where `self` escapes may
    /// run while another holder can observe it. Deferred statements run at
    /// exit, after any escape.
    ///
    /// `super.init(…)` hands `self` to the base constructor, which may let it
    /// escape; writes from that statement on are recorded as
    /// [`WriteKind::AfterBaseInit`] and resolved against the base chain.
    fn visit_constructor_body(&mut self, block: &Block) {
        let scans: Vec<EscapeScan> = block.stmts.iter().map(EscapeScan::of).collect();
        let first_escape = scans.iter().position(|scan| scan.escaped);
        // Without an explicit call the base constructor runs first.
        let base_init = scans.iter().position(|scan| scan.super_init).unwrap_or(0);
        if first_escape.is_some()
            && let WriteContext::Constructor(class) = self.context
        {
            self.writes.insert(RawFieldWrite {
                file: block.span.file_id,
                self_class: Some(class.to_string()),
                field: String::new(),
                kind: WriteKind::InitEscapes,
            });
        }
        for (index, stmt) in block.stmts.iter().enumerate() {
            let deferred = matches!(stmt, Stmt::Defer(_));
            self.self_escaped = first_escape.is_some_and(|first| index >= first || deferred);
            self.after_base_init = index >= base_init || deferred;
            self.walk(AstEvent::Stmt(stmt));
        }
    }

    fn record(&mut self, object: &Expr, field: &str) {
        let is_self = is_self(object);
        let mut kind = WriteKind::Write;
        let self_class = match self.context {
            WriteContext::Constructor(class)
                if is_self && self.lambda_depth == 0 && !self.self_escaped =>
            {
                if !self.after_base_init {
                    return;
                }
                kind = WriteKind::AfterBaseInit;
                Some(class.to_string())
            }
            WriteContext::Method(class) | WriteContext::Constructor(class) if is_self => {
                Some(class.to_string())
            }
            _ => self.receiver(object),
        };
        self.writes.insert(RawFieldWrite {
            file: object.span().file_id,
            self_class,
            field: field.to_string(),
            kind,
        });
    }

    fn record_reference_args(&mut self, args: &[CallArg]) {
        for arg in args {
            if matches!(arg.mode, CallArgMode::Reference { .. })
                && let Expr {
                    kind: ExprKind::FieldAccess { object, field },
                    ..
                } = &arg.expr
            {
                self.record(object, field);
            }
        }
    }
}

/// Whether one top-level constructor statement uses `self` other than as a
/// direct `self.f` read or write, and whether it calls `super.init(…)`.
#[derive(Default)]
struct EscapeScan {
    escaped: bool,
    super_init: bool,
}

impl EscapeScan {
    /// Explicit-stack walk: O(1) native stack in nesting depth.
    fn of(stmt: &Stmt) -> Self {
        let mut scan = Self::default();
        let mut walk = AstWalk::new(AstEvent::Stmt(stmt));
        while let Some(event) = walk.next() {
            match event {
                AstEvent::Stmt(Stmt::FieldAssign(assign)) if is_self(&assign.object) => {
                    walk.skip_children();
                    walk.push(AstEvent::Expr(&assign.value));
                }
                AstEvent::Stmt(Stmt::SuperInit(_)) => scan.super_init = true,
                AstEvent::Expr(Expr {
                    kind: ExprKind::FieldAccess { object, .. },
                    ..
                }) if is_self(object) => walk.skip_children(),
                // `super.m(…)` runs a base method on `self`.
                AstEvent::Expr(expr) if is_self(expr) || is_super(expr) => scan.escaped = true,
                _ => {}
            }
        }
        scan
    }
}

impl Collector<'_> {
    /// Explicit-stack walk of one body slot: O(1) native stack in nesting
    /// depth, so deeply nested blocks cannot overflow the checker thread.
    fn walk(&mut self, root: AstEvent<'_>) {
        let mut walk = AstWalk::new(root);
        while let Some(event) = walk.next() {
            match event {
                AstEvent::EnterScope => {
                    self.bindings.push();
                    self.scope_kinds.push(false);
                }
                AstEvent::ExitScope => {
                    self.bindings.pop();
                    if self.scope_kinds.pop() == Some(true) {
                        self.lambda_depth -= 1;
                    }
                }
                AstEvent::Bind(name) => self.bindings.insert(name.to_owned(), None),
                AstEvent::Stmt(Stmt::Let(binding)) => {
                    // An initializer cannot change the bindings it sees from
                    // outside (every nested binder is scoped), so the
                    // receiver type is the same before and after it is walked.
                    let ty = match &binding.ty {
                        Some(ty) => self.nominal(ty),
                        None => self.receiver(&binding.init),
                    };
                    self.let_types.push(ty);
                }
                AstEvent::ExitStmt(Stmt::Let(binding)) => {
                    // Replaces the untyped binding the walker just made.
                    let ty = self.let_types.pop().expect("let entered");
                    self.bindings.insert(binding.name.clone(), ty);
                }
                AstEvent::Stmt(Stmt::FieldAssign(assign)) => {
                    self.record(&assign.object, &assign.field)
                }
                AstEvent::Stmt(Stmt::SuperInit(init)) => self.record_reference_args(&init.args),
                AstEvent::Expr(Expr {
                    kind: ExprKind::Call { data: call },
                    ..
                }) => self.record_reference_args(&call.args),
                AstEvent::Expr(Expr {
                    kind: ExprKind::MethodCall { data: call },
                    ..
                }) => self.record_reference_args(&call.args),
                AstEvent::Expr(Expr {
                    kind: ExprKind::StaticCall { data: call },
                    ..
                }) => self.record_reference_args(&call.args),
                AstEvent::Expr(Expr {
                    kind: ExprKind::New { data: new },
                    ..
                }) => self.record_reference_args(&new.args),
                AstEvent::Lambda(lambda) => {
                    // Parameters bind with their annotated types instead of
                    // the walker's untyped bindings; the scope's exit closes
                    // the lambda.
                    walk.skip_children();
                    self.lambda_depth += 1;
                    self.bindings.push();
                    self.scope_kinds.push(true);
                    for param in &lambda.params {
                        let ty = param.ty.as_ref().and_then(|ty| self.nominal(ty));
                        self.bindings.insert(param.name.clone(), ty);
                    }
                    walk.push(AstEvent::ExitScope);
                    walk.push(match &lambda.body {
                        LambdaBody::Expr(expr) => AstEvent::Expr(expr),
                        LambdaBody::Block(block) => AstEvent::Block(block),
                    });
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Program {
        let tokens = crate::lexer::Lexer::new(source).tokenize().expect("lex");
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        program
    }

    /// `class.field` → reassigned?
    fn reassigned(source: &str, class: &str, field: &str) -> bool {
        let program = parse(source);
        let summary = FieldWrites::from_program(&program);
        let decl = classes(&program)
            .find(|c| c.name == class)
            .and_then(|c| c.fields.iter().find(|f| f.name == field))
            .expect("field");
        summary.is_reassigned(&decl.name, decl.span)
    }

    #[test]
    fn imported_base_writes_keep_the_declaring_field() {
        for (import, base) in [
            ("import provider;", "provider::Base"),
            ("import provider as model;", "model::Base"),
            ("import provider::Base;", "Base"),
            ("import provider::Base as Parent;", "Parent"),
        ] {
            let provider = parse("pub open class Base{pub n:i64;}pub class Other{pub n:i64;}");
            let source = format!(
                "{import} class Child extends {base}{{pub fn write(self){{self.n=1;}}}}class Other{{pub n:i64;}}"
            );
            let (main, errors) = crate::parser::Parser::new(
                crate::lexer::Lexer::with_file_id(&source, FileId(1))
                    .tokenize()
                    .unwrap(),
            )
            .parse();
            assert!(errors.is_empty(), "{errors:?}");
            let mut writes = HashSet::new();
            for_each_body(&main, |body, context, params, type_params| {
                writes.extend(body.collect_with_bindings(context, params, type_params))
            });
            let result = FieldWrites::resolve_programs(
                [("provider", &provider), ("", &main)],
                None,
                &writes,
            );
            for class in classes(&provider)
                .chain(classes(&main))
                .filter(|c| !c.fields.is_empty())
            {
                assert_eq!(
                    result.is_reassigned("n", class.fields[0].span),
                    class.name == "Base",
                    "{base}: {}",
                    class.name
                );
            }
        }
    }

    #[test]
    fn new_construction_scan_resolves_imported_receivers() {
        for name in ["model::A", "m::A", "Container"] {
            let model = parse("pub class A { pub n: i64; } pub class B { pub n: i64; }");
            let source = format!(
                "import model; import model as m; import model::A as Container; fn main() {{ let a = new {name}(1); let alias = a; alias.n = 2; }}"
            );
            let (main, errors) = crate::parser::Parser::new(
                crate::lexer::Lexer::with_file_id(&source, FileId(1))
                    .tokenize()
                    .unwrap(),
            )
            .parse();
            assert!(errors.is_empty(), "{errors:?}");
            let mut writes = HashSet::new();
            for_each_body(&main, |body, context, params, type_params| {
                writes.extend(body.collect_with_bindings(context, params, type_params))
            });
            let result =
                FieldWrites::resolve_programs([("model", &model), ("main", &main)], None, &writes);
            for class in classes(&model) {
                assert_eq!(
                    result.is_reassigned("n", class.fields[0].span),
                    class.name == "A",
                    "{source}"
                );
            }
        }
    }

    #[test]
    fn new_construction_scan_preserves_receiver_identity() {
        let source = "class A { pub n: i64; } class B { pub n: i64; } fn main() { let a = new A(1); let alias = a; alias.n = 2; }";
        assert!(reassigned(source, "A", "n"));
        assert!(!reassigned(source, "B", "n"));
        for (declaration, binding) in [
            ("", ""),
            ("fn A(n: i64) -> B { new B(n) }", ""),
            ("", "let A = |n: i64| new B(n);"),
        ] {
            let source = format!(
                "class A {{ pub n: i64; }} class B {{ pub n: i64; }} {declaration} fn main() {{ {binding} let a = A(1); a.n = 2; }}"
            );
            // A call result is an unknown receiver: it conservatively covers
            // every `n` and is never taken as a construction of `A` alone.
            assert!(reassigned(&source, "A", "n"), "{source}");
            assert!(reassigned(&source, "B", "n"), "{source}");
        }
    }

    #[test]
    fn method_self_write_marks_declaring_field_only() {
        let source = "class A { pub n: i64; pub fn f(self) { self.n = 1; } } class B { pub n: i64; } fn main() {}";
        assert!(reassigned(source, "A", "n"));
        assert!(!reassigned(source, "B", "n"));
    }

    #[test]
    fn constructor_self_write_is_construction() {
        let source = "class A { pub n: i64; pub init(self) { self.n = 1; } } fn main() {}";
        assert!(!reassigned(source, "A", "n"));
    }

    #[test]
    fn known_receiver_marks_only_its_declaration() {
        let source = "class A { pub n: i64; } class B { pub n: i64; pub m: i64; } fn main() { let b = new B(1, 2); b.n = 3; }";
        assert!(!reassigned(source, "A", "n"));
        assert!(reassigned(source, "B", "n"));
        assert!(!reassigned(source, "B", "m"));
    }

    #[test]
    fn reference_arguments_count_as_writes() {
        let source = "class A { pub n: i64; pub m: i64; } fn inc(x: &mut i64) { x = x + 1; } fn main() { let a = new A(1, 2); inc(&mut a.n); }";
        assert!(reassigned(source, "A", "n"));
        assert!(!reassigned(source, "A", "m"));
    }

    #[test]
    fn super_init_reference_argument_counts() {
        let source = "open class P { pub init(self, x: &mut i64) { x = 1; } } class A { pub n: i64; } class C extends P { pub init(self, a: A) { super.init(&mut a.n); } } fn main() {}";
        assert!(reassigned(source, "A", "n"));
    }

    #[test]
    fn subclass_method_resolves_to_base_declaration() {
        let source = "open class Base { pub n: i64; } class Sub extends Base { pub fn f(self) { self.n = 2; } } class Other { pub n: i64; } fn main() {}";
        assert!(reassigned(source, "Base", "n"));
        assert!(!reassigned(source, "Other", "n"));
    }

    #[test]
    fn lambda_in_constructor_is_not_construction() {
        let program = parse("class A { pub n: i64; pub init(self) { self.n = 0; } } fn main() {}");
        let class = classes(&program).next().unwrap();
        let mut collector = Collector {
            context: WriteContext::Constructor(&class.name),
            bindings: Scopes::with_frame([]),
            type_params: HashSet::new(),
            lambda_depth: 1,
            scope_kinds: Vec::new(),
            let_types: Vec::new(),
            self_escaped: false,
            after_base_init: false,
            writes: HashSet::new(),
        };
        collector.walk(AstEvent::Block(&class.constructors[0].body));
        assert_eq!(
            collector.writes,
            HashSet::from([RawFieldWrite {
                file: FileId::ENTRY,
                self_class: Some("A".into()),
                field: "n".into(),
                kind: WriteKind::Write,
            }])
        );
    }

    #[test]
    fn constructor_writes_after_self_escapes_count() {
        let escaping = "class A { pub n: i64; pub m: i64; pub init(self) { self.m = 1; self.n = 0; let t = spawn spawn_reader(self); self.n = 5; } } fn spawn_reader(a: A) -> i64 { return a.n; } fn main() {}";
        assert!(reassigned(escaping, "A", "n"));
        // Written only before the escape: still construction.
        assert!(!reassigned(escaping, "A", "m"));
        // A receiver call may hand `self` on; a loop is one statement.
        let looped = "class A { pub n: i64; pub init(self) { self.n = 0; while self.n < 3 { self.n = self.n + 1; self.touch(); } } pub fn touch(self) {} } fn main() {}";
        assert!(reassigned(looped, "A", "n"));
        let deferred = "class A { pub n: i64; pub init(self) { defer { self.n = 9; } self.n = 0; let me = self; } } fn main() {}";
        assert!(reassigned(deferred, "A", "n"));
        let private = "class A { pub n: i64; pub init(self) { self.n = 0; self.n = self.n + 1; defer { self.n = 2; } } } fn main() {}";
        assert!(!reassigned(private, "A", "n"));
    }

    #[test]
    fn writes_after_escaping_base_init_count() {
        let base = "open class P { pub x: i64; pub init(self) { self.x = 0; let _t = spawn reader(self); } } fn reader(p: P) -> i64 { return p.x; }";
        let sub = format!(
            "{base} class C extends P {{ pub y: i64; pub init(self) {{ super.init(); self.x = 5; self.y = 1; }} }} fn main() {{}}"
        );
        assert!(reassigned(&sub, "P", "x"));
        assert!(reassigned(&sub, "C", "y"));
        // Implicit base construction runs first.
        let implicit = format!(
            "{base} class C extends P {{ pub y: i64; pub init(self) {{ self.y = 1; }} }} fn main() {{}}"
        );
        assert!(reassigned(&implicit, "C", "y"));
        // Through a deeper chain.
        let deep = format!(
            "{base} open class Q extends P {{ pub init(self) {{ super.init(); }} }} class C extends Q {{ pub y: i64; pub init(self) {{ super.init(); self.y = 2; }} }} fn main() {{}}"
        );
        assert!(reassigned(&deep, "C", "y"));
        // A base whose constructor keeps `self` private does not promote.
        let private = "open class P { pub x: i64; pub init(self) { self.x = 0; } } class C extends P { pub y: i64; pub init(self) { super.init(); self.y = 1; self.x = 2; } } fn main() {}";
        assert!(!reassigned(private, "C", "y"));
        assert!(!reassigned(private, "P", "x"));
    }

    #[test]
    fn unknown_base_is_assumed_to_escape() {
        // `B` is not in the class index (an import alias or a mangled name),
        // so its constructor may let `self` escape.
        let source = "class C extends B { pub y: i64; pub init(self) { super.init(); self.y = 1; self.x = 2; } } fn main() {}";
        assert!(reassigned(source, "C", "y"));
        let program = parse(source);
        let mut writes = HashSet::new();
        for_each_body(&program, |body, context, params, type_params| {
            writes.extend(body.collect_with_bindings(context, params, type_params))
        });
        let (summary, _) = FieldWrites::resolve_counted(classes(&program), &writes);
        // `x` is declared outside the index: the conservative name set.
        assert!(summary.by_name.contains_key("x"));
    }

    #[test]
    fn static_writes_and_reads_are_ignored() {
        let source = "class A { pub static mut total: i64 = 0; pub n: i64; } fn main() { A::total = 1; let a = new A(1); println(a.n); }";
        assert!(!reassigned(source, "A", "n"));
    }

    /// Deep chain: every class writes the root's field. The shared inheritance
    /// traversal resolves each write with an indexed scope lookup.
    #[test]
    fn deep_chain_resolution_is_linear() {
        for depth in [16usize, 64, 256, 4096] {
            let mut source =
                String::from("open class C0 { pub f: i64; pub fn w(self) { self.f = 1; } }\n");
            for i in 1..depth {
                source.push_str(&format!(
                    "open class C{i} extends C{} {{ pub fn w{i}(self) {{ self.f = {i}; }} }}\n",
                    i - 1
                ));
            }
            source.push_str("fn main() {}\n");
            let program = parse(&source);
            let mut writes = HashSet::new();
            for_each_body(&program, |body, context, params, type_params| {
                writes.extend(body.collect_with_bindings(context, params, type_params))
            });
            assert_eq!(writes.len(), depth);
            let (summary, resolutions) = FieldWrites::resolve_counted(classes(&program), &writes);
            assert_eq!(resolutions, depth, "one resolution per (class, field)");
            assert_eq!(summary.declarations.len(), 1);
            assert!(summary.by_name.is_empty());
        }
    }

    /// Repeated identical writes collapse before resolution.
    #[test]
    fn repeated_writes_resolve_once() {
        let mut source = String::from("class A { pub n: i64;");
        for i in 0..100 {
            source.push_str(&format!(" pub fn w{i}(self) {{ self.n = {i}; }}"));
        }
        source.push_str(" } fn main() {}");
        let program = parse(&source);
        let mut writes = HashSet::new();
        for_each_body(&program, |body, context, params, type_params| {
            writes.extend(body.collect_with_bindings(context, params, type_params))
        });
        let (_, resolutions) = FieldWrites::resolve_counted(classes(&program), &writes);
        assert_eq!(resolutions, 1);
    }

    #[test]
    fn cyclic_base_chain_terminates() {
        let program = parse(
            "open class A extends B { pub fn w(self) { self.x = 1; } } open class B extends A {} fn main() {}",
        );
        let writes = HashSet::from([RawFieldWrite {
            file: FileId::ENTRY,
            self_class: Some("A".into()),
            field: "x".into(),
            kind: WriteKind::Write,
        }]);
        let (summary, _) = FieldWrites::resolve_counted(classes(&program), &writes);
        // Undeclared on the chain: falls back to the conservative name set.
        assert!(summary.by_name.contains_key("x"));
    }
    #[test]
    fn unresolved_and_shadowed_receivers_stay_conservative() {
        for source in [
            "class A { pub n: i64; } class B { pub n: i64; } fn make() -> B { return new B(0); } fn f() { let a = new A(0); if true { let a = make(); a.n = 1; } }",
            "class A { pub n: i64; } class B { pub n: i64; } fn f() { let a = new A(0); let write = |a| { a.n = 1; }; write(new B(0)); }",
            "class A { pub n: i64; } class B { pub n: i64; } fn f() { let a = new A(0); for a in [new B(0)] { a.n = 1; } }",
            "class A { pub n: i64; } class B { pub n: i64; } fn f<B>(b: B) { b.n = 1; }",
        ] {
            let program = parse(source);
            let summary = FieldWrites::from_program(&program);
            assert!(summary.by_name.contains_key("n"), "{source}");
        }
    }

    #[test]
    fn lexical_receiver_lookup_is_independent_of_scope_depth() {
        for depth in [16, 64, 256] {
            let mut source = String::from("class A { pub n: i64; } fn f() { let a = new A(0);");
            for _ in 0..depth {
                source.push_str("if true { a.n = 1;");
            }
            for _ in 0..=depth {
                source.push('}');
            }
            let program = parse(&source);
            crate::semantic::scopes::LOOKUP_PROBES.with(|n| n.set(0));
            let mut writes = HashSet::new();
            for_each_body(&program, |body, context, params, type_params| {
                writes.extend(body.collect_with_bindings(context, params, type_params));
            });
            let probes = crate::semantic::scopes::LOOKUP_PROBES.with(|n| n.get());
            assert_eq!(probes, 2 * depth);
            assert_eq!(writes.len(), 1);
            let (summary, resolutions) = FieldWrites::resolve_counted(classes(&program), &writes);
            assert_eq!(resolutions, 1);
            assert_eq!(summary.declarations.len(), 1);
            println!(
                "scope_depth={depth} receiver_probes={probes} distinct_writes=1 resolutions=1"
            );
        }
    }

    #[test]
    fn field_inventory_and_resolution_scale_in_independent_dimensions() {
        for (depth, fields) in [(16, 4), (64, 4), (256, 4), (64, 16), (64, 64)] {
            let mut source = String::from("open class C0 {");
            for f in 0..fields {
                source.push_str(&format!("pub f{f}: i64;"));
            }
            source.push('}');
            for c in 1..depth {
                source.push_str(&format!(
                    "open class C{c} extends C{} {{ pub fn write(self) {{",
                    c - 1
                ));
                for f in 0..fields {
                    source.push_str(&format!("self.f{f} = 1;"));
                }
                source.push_str("} }");
            }
            let program = parse(&source);
            let mut writes = HashSet::new();
            for_each_body(&program, |body, context, params, type_params| {
                writes.extend(body.collect_with_bindings(context, params, type_params));
            });
            let resolver = Resolver::new(classes(&program));
            let indexed_fields: usize = resolver.fields.iter().map(HashMap::len).sum();
            assert_eq!(indexed_fields, fields);
            let (summary, resolutions) = resolver.resolve(&writes, None);
            assert_eq!(resolutions, (depth - 1) * fields);
            assert_eq!(summary.declarations.len(), fields);
            assert!(summary.by_name.is_empty());
            println!(
                "depth={depth} fields={fields} indexed_fields={indexed_fields} write_lookups={resolutions}"
            );
        }
    }
    #[test]
    fn many_fields_at_a_deep_leaf_do_not_multiply_chain_walks() {
        for depth in [16, 64, 256, 4096] {
            let mut source = String::from("open class C0 {");
            for f in 0..64 {
                source.push_str(&format!("pub f{f}: i64;"));
            }
            source.push('}');
            for c in 1..depth {
                source.push_str(&format!("open class C{c} extends C{} {{", c - 1));
                if c == depth - 1 {
                    source.push_str("pub fn write(self) {");
                    for f in 0..64 {
                        source.push_str(&format!("self.f{f} = 1;"));
                    }
                    source.push('}');
                }
                source.push('}');
            }
            let program = parse(&source);
            let mut writes = HashSet::new();
            for_each_body(&program, |body, context, params, type_params| {
                writes.extend(body.collect_with_bindings(context, params, type_params));
            });
            crate::semantic::scopes::LOOKUP_PROBES.with(|n| n.set(0));
            let (summary, resolutions) = FieldWrites::resolve_counted(classes(&program), &writes);
            let probes = crate::semantic::scopes::LOOKUP_PROBES.with(|n| n.get());
            assert_eq!(resolutions, 64);
            assert_eq!(probes, 128);
            assert_eq!(summary.declarations.len(), 64);
            println!(
                "leaf_depth={depth} fields=64 write_lookups={resolutions} field_probes={probes}"
            );
        }
    }

    #[test]
    fn iterative_walk_keeps_typed_bindings_and_lambda_scopes() {
        let classes_ab = "class A { pub n: i64; pub m: i64; } class B { pub n: i64; }";
        // `let a = a;` takes the receiver type the initializer saw.
        let alias = format!("{classes_ab} fn f(a: A) {{ let a = a; a.n = 1; }} fn main() {{}}");
        assert!(reassigned(&alias, "A", "n"));
        assert!(!reassigned(&alias, "B", "n"));
        // Annotated lambda parameters bind their type; the outer binding
        // returns when the lambda's scope closes.
        let lambda = format!(
            "{classes_ab} fn f(a: A) {{ let w = |a: B| {{ a.n = 1; }}; a.m = 2; }} fn main() {{}}"
        );
        assert!(reassigned(&lambda, "B", "n"));
        assert!(!reassigned(&lambda, "A", "n"));
        assert!(reassigned(&lambda, "A", "m"));
        // A `let` inside a lambda inside an initializer pairs with its own type.
        let nested = format!(
            "{classes_ab} fn f() {{ let a = new A(0, 0); let w = || {{ let a = new B(0); a.n = 1; }}; a.m = 2; }} fn main() {{}}"
        );
        assert!(reassigned(&nested, "B", "n"));
        assert!(!reassigned(&nested, "A", "n"));
        assert!(reassigned(&nested, "A", "m"));
        // A constructor lambda's write counts; the write after the lambda
        // closes is construction again.
        let ctor = "class A { pub n: i64; pub m: i64; pub init(self) { let w = || { self.n = 1; }; self.m = 2; } } fn main() {}";
        assert!(reassigned(ctor, "A", "n"));
        assert!(!reassigned(ctor, "A", "m"));
    }

    #[test]
    fn deep_nesting_collects_on_a_small_stack() {
        // Collector and escape scan both use an explicit work stack, so the
        // native stack does not grow with nesting depth. Initialize the
        // bundled declarations here, like the parsed input below, so the
        // worker measures collection rather than first-use prelude parsing.
        let _ = crate::prelude::program();
        for depth in [64, 1024, 4096] {
            let source = format!(
                "class A {{ pub n: i64; pub m: i64; pub init(self) {{ {open} self.m = 1; keep(self); {close} self.n = 2; }} }} \
                 class B {{ pub n: i64; }} fn keep(a: A) {{}} \
                 fn f(a: A) {{ {open} let b = a; b.n = 1; {close} }} fn main() {{}}",
                open = "if true {".repeat(depth),
                close = "}".repeat(depth),
            );
            let program = parse(&source);
            // The program returns with the answers: dropping it here would
            // measure the parser's tree instead of the collector.
            let (answers, _program) = std::thread::Builder::new()
                .stack_size(64 * 1024)
                .spawn(move || {
                    let summary = FieldWrites::from_program(&program);
                    let field = |class: &str, name: &str| {
                        let decl = classes(&program)
                            .find(|c| c.name == class)
                            .and_then(|c| c.fields.iter().find(|f| f.name == name))
                            .unwrap();
                        summary.is_reassigned(&decl.name, decl.span)
                    };
                    let answers = [
                        field("A", "n"),
                        field("A", "m"),
                        field("B", "n"),
                        summary.by_name.is_empty(),
                    ];
                    (answers, program)
                })
                .unwrap()
                .join()
                .unwrap();
            // `self.n = 2` follows the statement where `self` escapes, and
            // `self.m = 1` precedes the escape inside the same statement.
            assert_eq!(answers, [true, true, false, true], "depth {depth}");
        }
    }
}

#[cfg(test)]
#[test]
fn closure_demand_index_meets_negative_and_missing_owner_evidence() {
    use super::array_method_effects::Effect;
    let span = Span::dummy();
    let first = Span {
        start: 1,
        end: 2,
        ..span
    };
    let second = Span {
        start: 3,
        end: 4,
        ..span
    };
    for other in [
        vec![],
        vec![(span, false)],
        vec![(span, true), (span, false)],
        vec![(span, true)],
    ] {
        let expected = other == vec![(span, true)];
        let evidence = ArrayEvidence::new(
            [(first, vec![(span, true)]), (second, other)]
                .into_iter()
                .map(|(owner, obligation_free_closures)| {
                    let effect = Effect {
                        non_rebinding_closures: vec![(span, true)],
                        obligation_free_closures,
                        ..Default::default()
                    };
                    (owner, effect)
                })
                .collect(),
        );
        assert_eq!(
            evidence.obligation_free(span, None),
            Some((expected, [first, second].as_slice()))
        );
    }
}

#[test]
fn implicit_names_respect_local_and_imported_declarations() {
    let mut names = DeclNames::new([(FileId(0), "Into"), (FileId(1), "Into")]);
    names.qualify("", "Into", 0);
    names.qualify("other", "Into", 1);
    names.add_implicit("Into", 2);
    assert_eq!(names.lookup(FileId(0), "Into"), Some(0));
    assert_eq!(names.lookup(FileId(1), "Into"), Some(1));
    assert_eq!(names.lookup(FileId(2), "Into"), Some(2));
    for source in ["import other::Into;", "import other::Into as Convert;"] {
        let tokens = crate::lexer::Lexer::with_file_id(source, FileId(2))
            .tokenize()
            .unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        let mut imported = DeclNames::new([]);
        imported.qualify("other", "Into", 1);
        imported.add_implicit("Into", 2);
        imported.add_imports(&program);
        let selected = if source.contains("Convert") {
            "Convert"
        } else {
            "Into"
        };
        assert_eq!(imported.lookup(FileId(2), selected), Some(1));
        assert_eq!(imported.lookup(FileId(3), "Into"), Some(2));
    }
}
