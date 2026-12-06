use crate::qualified_name::QualifiedName;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity};
use crate::lexer::Lexer;
use crate::module::source_file::SourceFile;
use crate::module::{ModuleGraph, ModuleKey, std_registry};
use crate::package::{PackageId, PackageImport, PackageImports};
use crate::parser::{Parser, ast::Program};

/// A single-item import (`import math::add;`), binding a local name to a public
/// item of a module. The binding is validated and wired up later by the type
/// checker and backend.
#[derive(Debug, Clone)]
pub struct ItemImport {
    /// Local name introduced into scope (the alias, or the item name).
    pub local: String,
    /// The module prefix as this file wrote it (`a` in `import a::Op;`), which
    /// the file may still use for qualified calls such as `a::twice()`.
    pub access: String,
    /// Package-local module path; combine with `package` for identity.
    pub canonical_module: String,
    /// Owning package; aliases never participate in this identity.
    pub package: PackageId,
    /// The item's own name in that module (e.g. `add`).
    pub item: String,
    pub span: crate::diagnostics::Span,
}

/// One `import module;` binding, as seen from a single file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleBinding {
    /// Build-global identity retained across consumer alias classification.
    pub unit: super::ModuleId,
    /// The name this file calls the module by: its alias, or the last segment
    /// of the path.
    pub access: String,
    /// The name the module graph registered this module under, which is the
    /// FIRST importer's spelling. Equal to `access` unless another file got
    /// there first with a different alias.
    pub graph_name: String,
    /// Canonical `::`-separated module identity.
    pub canonical_path: String,
}

/// What one file's `import` lines bind, classified the same way
/// [`resolve_import`] classified them when it loaded the files.
#[derive(Debug, Clone, Default)]
pub struct UnitImports {
    pub modules: Vec<ModuleBinding>,
    pub items: Vec<ItemImport>,
}

/// Classify `program`'s imports against the modules the resolver loaded.
///
/// `import a::b;` is a MODULE import when `a::b` is itself a loaded module, and
/// an ITEM import of module `a` otherwise — the same module-first precedence
/// [`resolve_import`] applies against the file system, replayed here against
/// what it loaded. `std` paths bind neither and are skipped.
///
/// The back end needs the distinction for two things it cannot get from the
/// import path alone. An item import binds the ITEM, so the module it came from
/// is not a name this file can write, and letting it count as visible makes an
/// unrelated class of the same bare name ambiguous. And the local
/// name an item import does bind has to be wired to that module's mangled
/// symbol per file: two files can bind the same local name to different
/// modules' functions.
pub fn classify_unit_imports(program: &Program, modules: &[SourceFile]) -> UnitImports {
    classify_unit_imports_with(program, |path| {
        modules.iter().find(|m| m.canonical_path == path)
    })
}

/// Session callers supply the shared canonical-path index. Keep classification
/// semantics in the resolver instead of duplicating them in a query consumer.
pub(crate) fn classify_unit_imports_with<'a>(
    program: &Program,
    find: impl Fn(&str) -> Option<&'a SourceFile>,
) -> UnitImports {
    let mut out = UnitImports::default();
    for import in &program.imports {
        if std_registry::is_builtin_std_path(&import.path) {
            continue;
        }
        if let Some(dependency) = find(&import.path) {
            out.modules.push(ModuleBinding {
                unit: dependency.id,
                access: import
                    .alias
                    .clone()
                    .unwrap_or_else(|| module_access_name(&import.path).to_string()),
                graph_name: dependency.name.clone(),
                canonical_path: dependency.canonical_path.clone(),
            });
            continue;
        }
        if let Some((parent, item)) = QualifiedName::new(&import.path).split_last()
            && let Some(dependency) = find(parent)
        {
            out.items.push(ItemImport {
                local: import.alias.clone().unwrap_or_else(|| item.to_string()),
                access: parent.to_string(),
                canonical_module: dependency.canonical_path.clone(),
                package: dependency.package,
                item: item.to_string(),
                span: import.span,
            });
        }
    }
    out
}

#[derive(Debug)]
pub struct ImportResolution {
    pub graph: ModuleGraph,
    pub item_imports: Vec<ItemImport>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Resolve all imports reachable from `entry_program`, loading source files
/// from `src_root` (i.e. `import math;` → `src_root/math.wi`).
///
/// Returns the resolved modules in dependency order (dependencies before
/// dependents) together with the entry file's single-item imports.
pub fn resolve_imports(entry_program: &Program, src_root: &Path) -> ImportResolution {
    resolve_imports_in_graph(
        entry_program,
        src_root,
        ModuleGraph::new(src_root.to_path_buf()),
        &Default::default(),
    )
}

#[cfg(test)]
pub(crate) fn resolve_imports_spooled(
    entry_program: &Program,
    src_root: &Path,
    artifacts: super::artifacts::UnitArtifacts,
) -> ImportResolution {
    resolve_imports_spooled_entry(
        entry_program,
        src_root,
        artifacts,
        None,
        None,
        false,
        &Default::default(),
    )
}

pub(crate) fn resolve_imports_spooled_entry(
    entry_program: &Program,
    src_root: &Path,
    mut artifacts: super::artifacts::UnitArtifacts,
    entry_path: Option<PathBuf>,
    package_graph: Option<std::sync::Arc<crate::package::PackageGraph>>,
    project_mode: bool,
    check_modules: &std::collections::BTreeMap<String, PathBuf>,
) -> ImportResolution {
    let mut graph = ModuleGraph::new(src_root.to_path_buf());
    graph.retain_source_ids(std::mem::take(&mut artifacts.previous_modules));
    graph.entry_path = entry_path;
    graph.project_mode = project_mode;
    graph.package_graph = package_graph;
    graph.artifacts = Some(artifacts);
    resolve_imports_in_graph(entry_program, src_root, graph, check_modules)
}

pub(crate) fn resolve_imports_in_graph(
    entry_program: &Program,
    src_root: &Path,
    mut graph: ModuleGraph,
    check_modules: &std::collections::BTreeMap<String, PathBuf>,
) -> ImportResolution {
    struct BoundImport {
        span: crate::diagnostics::Span,
        path: String,
        alias: Option<String>,
    }

    let mut errors: Vec<Diagnostic> = Vec::new();
    let mut item_imports: Vec<ItemImport> = Vec::new();
    let bundled_path = "std::collections";
    if !graph
        .files
        .iter()
        .any(|unit| unit.canonical_path == bundled_path)
    {
        let path = Path::new("<std>/collections.wi");
        let id = graph.reserve_source_key(ModuleKey::new(PackageId(0), bundled_path), path);
        let mut source = include_str!("../../std/collections.wi").to_owned();
        let parsed = if let Some(queries) = graph
            .artifacts
            .as_ref()
            .and_then(|a| a.syntax_queries.as_ref())
        {
            queries.borrow_mut().parse(path, id.file_id(), &source)
        } else {
            Ok(
                match Lexer::with_file_id(&source, id.file_id()).tokenize() {
                    Ok(tokens) => {
                        let (program, diagnostics) = Parser::new(tokens).parse();
                        (program, diagnostics, false)
                    }
                    Err(diagnostics) => (
                        Program {
                            instantiation_types: vec![],
                            type_uses: vec![],
                            module: None,
                            imports: vec![],
                            items: vec![],
                        },
                        diagnostics.into_iter().collect(),
                        true,
                    ),
                },
            )
        };
        match parsed {
            Ok((mut program, diagnostics, false)) => {
                errors.extend(diagnostics);
                if let Some(artifacts) = &mut graph.artifacts
                    && artifacts.revision_enabled
                    && let Err(error) =
                        artifacts.retain_parse(id.file_id(), path, &source, &mut program)
                {
                    errors.push(Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0700,
                        format!("cannot retain bundled syntax: {error:#}"),
                    ));
                }
                crate::stdlib_schema::attach_array_storage(&mut program);
                if let Some(artifacts) = &mut graph.artifacts {
                    if let Err(error) = artifacts
                        .snapshot_source(id.file_id(), &source)
                        .and_then(|()| artifacts.offload(&mut program))
                    {
                        errors.push(Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0700,
                            format!("cannot store bundled source: {error:#}"),
                        ));
                    }
                    source.clear();
                }
                graph.add_file(
                    "$collections".into(),
                    bundled_path.into(),
                    PathBuf::from("<std>/collections.wi"),
                    source,
                    program,
                );
                let unit = graph.files.last_mut().expect("bundled module inserted");
                unit.symbol_namespace = Some(std::sync::Arc::from("$std::collections"));
                unit.symbol_module = None;
            }
            Ok((_, diagnostics, true)) => errors.extend(diagnostics),
            Err(error) => errors.push(Diagnostic::new(
                Severity::Error,
                ErrorCode::E0700,
                format!("cannot parse bundled source: {error:#}"),
            )),
        }
    }

    // Names each entry import introduces (module access name or item local),
    // for detecting import-vs-import collisions (duplicate aliases / items).
    let mut bound: HashMap<String, BoundImport> = HashMap::new();

    let packages = graph.package_graph.clone();
    let routing = match packages.as_deref().map(PackageImports::new).transpose() {
        Ok(routing) => routing,
        Err(error) => {
            let diagnostic = Diagnostic::new(Severity::Error, ErrorCode::E0401, error.to_string());
            graph.package_import_error = Some(error);
            return ImportResolution {
                graph,
                item_imports,
                diagnostics: vec![diagnostic],
            };
        }
    };
    let consumer = packages
        .as_ref()
        .map_or(PackageId(0), |packages| packages.root);

    for import in &entry_program.imports {
        let item_count_before = item_imports.len();
        resolve_import(
            &import.path,
            (import.alias.as_deref(), import.span),
            consumer,
            (src_root, routing.as_ref()),
            &mut graph,
            &mut errors,
            Some(&mut item_imports),
        );

        // Determine the local name this import introduced, then check for a
        // collision with an earlier import.
        let bound_name = if std_registry::is_builtin_std_path(&import.path) {
            std_import_bound_name(&import.path, import.alias.as_deref(), import.span)
        } else if item_imports.len() > item_count_before {
            item_imports.last().map(|i| i.local.clone())
        } else {
            Some(
                import
                    .alias
                    .clone()
                    .unwrap_or_else(|| module_access_name(&import.path).to_string()),
            )
        };
        if let Some(name) = bound_name {
            if let Some(prev) = bound.get(&name) {
                let identical = prev.path == import.path && prev.alias == import.alias;
                if identical {
                    errors.push(
                        Diagnostic::new(
                            Severity::Warning,
                            ErrorCode::W2002,
                            format!(
                                "duplicate import `{}`",
                                std_registry::display_path(&import.path)
                            ),
                        )
                        .with_label(Label::primary(import.span, "duplicate import"))
                        .with_label(Label::secondary(prev.span, "first imported here")),
                    );
                } else {
                    errors.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E2004,
                            format!("import name `{name}` is defined multiple times"),
                        )
                        .with_label(Label::primary(import.span, "redefined here"))
                        .with_label(Label::secondary(prev.span, "first imported here"))
                        .with_help("rename one of them with `import ... as <alias>;`"),
                    );
                }
            } else {
                bound.insert(
                    name,
                    BoundImport {
                        span: import.span,
                        path: import.path.clone(),
                        alias: import.alias.clone(),
                    },
                );
            }
        }
    }

    // Load additional roots into the same graph without importing their names
    // into the entry scope. Shared dependencies are parsed and checked once.
    for (name, path) in check_modules {
        if graph.entry_path.as_ref() == Some(path) {
            continue;
        }
        resolve_one(
            &ModuleKey::new(consumer, name.clone()),
            path.clone(),
            (None, crate::diagnostics::Span::dummy()),
            src_root,
            routing.as_ref(),
            &mut graph,
            &mut errors,
        );
    }

    ImportResolution {
        graph,
        item_imports,
        diagnostics: errors,
    }
}

/// Classify an import as `std`, a module import, or a single-item import, then
/// dispatch to the right loader. Item imports load the *parent* module and (for
/// the entry file) record an [`ItemImport`] binding via `item_sink`.
#[willow_continuations::function(resolve_import, resolve_one)]
fn resolve_import(
    path: &str,
    site: (Option<&str>, crate::diagnostics::Span),
    consumer: PackageId,
    location: (&Path, Option<&PackageImports<'_>>),
    graph: &mut ModuleGraph,
    errors: &mut Vec<Diagnostic>,
    item_sink: Option<&mut Vec<ItemImport>>,
) -> Option<ModuleKey> {
    let (alias, span) = site;
    let (src_root, routing) = location;
    // The reserved `std` namespace resolves against the built-in registry.
    if std_registry::is_builtin_std_path(path) {
        if graph.mark_import_seen(path)
            && let Err(diag) = std_registry::resolve_std_import(path, span)
        {
            errors.push(diag);
        }
        return None;
    }

    #[cfg(test)]
    {
        graph.import_routes += 1;
    }
    let resolved = if let Some((module, item)) = std_registry::source_std_module(path) {
        Some((
            ModuleKey::new(PackageId(0), module.path),
            PathBuf::from(module.file),
            item.map(str::to_owned),
        ))
    } else if let Some(routing) = routing {
        match routing.resolve(consumer, path) {
            Ok(PackageImport::Module { key, file, item }) => Some((key, file, item)),
            Ok(PackageImport::Std) => unreachable!("std handled above"),
            Err(error) => {
                errors.push(
                    Diagnostic::new(Severity::Error, ErrorCode::E0401, error.to_string())
                        .with_label(Label::primary(span, "module not found")),
                );
                if graph.package_import_error.is_none() {
                    graph.package_import_error = Some(error);
                }
                return None;
            }
        }
    } else {
        find_module_file(src_root, path)
            .map(|file| (ModuleKey::new(consumer, path), file, None))
            .or_else(|| {
                let (parent, item) = QualifiedName::new(&path).split_last()?;
                find_module_file(src_root, parent).map(|file| {
                    (
                        ModuleKey::new(consumer, parent),
                        file,
                        Some(item.to_string()),
                    )
                })
            })
    };
    let Some((key, file, item)) = resolved else {
        let candidates = candidate_module_paths(src_root, path);
        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E0401,
            format!("unresolved import `{path}`"),
        )
        .with_label(Label::primary(span, "module not found"))
        .with_note(format!(
            "tried to find module at:\n{}",
            candidates
                .iter()
                .map(|candidate| format!("  - {}", candidate.display()))
                .collect::<Vec<_>>()
                .join("\n")
        ))
        .with_help(format!(
            "create `{}` or check the import name",
            candidates[0].display()
        ));
        // A missing qualified name can also be a misspelled local module.
        // Preserve the lookup diagnostic and explain the external-package case
        // without guessing an alias or discovering a manifest implicitly.
        if !graph.project_mode && QualifiedName::new(&path).is_qualified() {
            diagnostic = diagnostic.with_note(
                "external dependency requires a project.toml; declare the dependency in a project and build that project",
            );
        }
        errors.push(diagnostic);
        return None;
    };
    let module_alias = if item.is_some() { None } else { alias };
    resolve_one(
        &key,
        file,
        (module_alias, span),
        src_root,
        routing,
        graph,
        errors,
    );
    if let (Some(item), Some(sink)) = (item, item_sink) {
        sink.push(ItemImport {
            local: alias.unwrap_or(&item).to_string(),
            access: QualifiedName::new(path)
                .qualifier()
                .unwrap_or(path)
                .to_string(),
            canonical_module: key.path.0.clone(),
            package: key.package,
            item,
            span,
        });
    }
    graph.contains_key(&key).then_some(key)
}

#[willow_continuations::function(resolve_import, resolve_one)]
fn resolve_one(
    key: &ModuleKey,
    module_path: PathBuf,
    site: (Option<&str>, crate::diagnostics::Span),
    src_root: &Path,
    routing: Option<&PackageImports<'_>>,
    graph: &mut ModuleGraph,
    errors: &mut Vec<Diagnostic>,
) {
    let (alias, span) = site;
    if graph.contains_key(key) {
        return;
    }
    let path = key.path.0.as_str();
    if matches!(
        module_path.extension().and_then(|e| e.to_str()),
        Some("wi" | "rs")
    ) {
        let alternatives = if module_path
            .extension()
            .expect("the extension was matched as wi or rs")
            == "rs"
        {
            vec![
                module_path.with_extension("wi"),
                module_path.with_extension("").join("mod.wi"),
            ]
        } else if module_path.file_name().is_some_and(|name| name == "mod.wi") {
            vec![
                module_path
                    .parent()
                    .expect("a mod.wi filename has a parent path")
                    .with_extension("rs"),
            ]
        } else {
            vec![module_path.with_extension("rs")]
        };
        if let Some(other) = alternatives
            .into_iter()
            .find(|other| other.is_file() && crate::compiler_db::captured::source_is_visible(other))
        {
            errors.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0401,
                    format!(
                        "ambiguous module `{path}`: both {} and {} exist",
                        module_path.display(),
                        other.display()
                    ),
                )
                .with_label(Label::primary(span, "conflicting Willow and Rust modules")),
            );
            return;
        }
    }

    if module_path.extension().is_some_and(|e| e == "rs") {
        let physical = std::fs::canonicalize(&module_path).unwrap_or_else(|_| module_path.clone());
        if let Some(previous) = graph.rust_source_paths.get(&physical) {
            if previous != key {
                errors.push(Diagnostic::new(Severity::Error,ErrorCode::E0401,
                    format!("Rust source {} has multiple module paths (`{}` and `{path}`); import one module with `as` aliases", physical.display(), previous.path.0))
                    .with_label(Label::primary(span,"ambiguous Rust source identity")));
                return;
            }
        } else {
            graph.rust_source_paths.insert(physical, key.clone());
        }
    }

    if graph
        .entry_path
        .as_ref()
        .is_some_and(|entry| std::fs::canonicalize(&module_path).ok().as_ref() == Some(entry))
    {
        errors.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0403,
                "import cycle reaches the entry program",
            )
            .with_label(Label::primary(
                span,
                "the entry already owns this source file",
            )),
        );
        return;
    }

    if let Err(cycle) = graph.begin_key_visit(key) {
        errors.push(
            Diagnostic::new(Severity::Error, ErrorCode::E0403, "import cycle detected")
                .with_label(Label::primary(span, "this import creates a cycle"))
                .with_note(format!(
                    "import cycle: {}",
                    cycle
                        .iter()
                        .map(|key| key.path.0.as_str())
                        .collect::<Vec<_>>()
                        .join(" -> ")
                ))
                .with_help(
                    "remove one of the imports or move shared declarations into another module",
                ),
        );
        return;
    }

    let Some((module_path, source, program)) =
        load_module_program(key, module_path, site, graph, errors)
    else {
        return;
    };

    // An imported file's declared module identity must match the import path
    // that reached it (both canonical `::`-normalized). Files without a `module`
    // declaration keep deriving their identity from the path (backward compatible).
    if let Some(decl) = &program.module
        && decl.path != path
    {
        errors.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E2011,
                format!(
                    "module declaration `{}` does not match import path `{}`",
                    std_registry::display_path(&decl.path),
                    std_registry::display_path(path)
                ),
            )
            .with_label(Label::primary(decl.span, "declared module here"))
            .with_help(format!(
                "rename the module to `{}` or import it by its declared path",
                std_registry::display_path(path)
            )),
        );
    }

    // Recursively resolve this module's own imports first. Transitive item
    // imports are classified (so their files load) but not yet bound into the
    // importing module's scope — that is a later stage.
    for sub_import in &program.imports {
        let dependency = resolve_import(
            &sub_import.path,
            (sub_import.alias.as_deref(), sub_import.span),
            key.package,
            (src_root, routing),
            graph,
            errors,
            None,
        );
        if let Some(dependency) = dependency {
            graph.add_key_dependency(key, &dependency);
        }
    }

    graph.end_key_visit(key);

    let name = alias
        .map(str::to_string)
        .unwrap_or_else(|| module_access_name(path).to_string());
    graph.add_package_file(name, key.clone(), module_path, source, program);
}

/// Load, recover and offload one unit before the resolver descends into imports.
fn load_module_program(
    key: &ModuleKey,
    module_path: PathBuf,
    site: (Option<&str>, crate::diagnostics::Span),
    graph: &mut ModuleGraph,
    errors: &mut Vec<Diagnostic>,
) -> Option<(PathBuf, String, Program)> {
    let (alias, span) = site;
    let path = key.path.0.as_str();
    #[cfg(test)]
    {
        graph.source_loads += 1;
        if module_path.extension().is_some_and(|e| e == "rs") {
            graph.rust_source_loads += 1;
        }
    }
    let mut encoding_diagnostic = None;
    let source = if let Some((module, None)) = std_registry::source_std_module(path) {
        module.source.to_owned()
    } else {
        match crate::compiler_db::captured::FileInput::read(module_path.clone()) {
            Ok(input) => input.source,
            Err(e) if crate::diagnostics::source_encoding::invalid_utf8(&e).is_some() => {
                let id = graph.reserve_source_key(key.clone(), &module_path);
                let (diagnostic, display) = crate::diagnostics::source_encoding::diagnostic(
                    crate::diagnostics::source_encoding::invalid_utf8(&e)
                        .expect("the error guard identified invalid UTF-8"),
                    id.file_id(),
                );
                encoding_diagnostic = Some(diagnostic);
                display
            }
            Err(e) => {
                errors.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0401,
                        format!("cannot read module `{}`: {}", path, e),
                    )
                    .with_label(Label::primary(span, "failed to read")),
                );
                graph.end_key_visit(key);
                return None;
            }
        }
    };

    let module_id = graph.reserve_source_key(key.clone(), &module_path);
    let tracked = graph
        .artifacts
        .as_ref()
        .filter(|_| encoding_diagnostic.is_none())
        .and_then(|a| a.syntax_queries.as_ref())
        .map(|queries| {
            queries
                .borrow_mut()
                .parse(&module_path, module_id.file_id(), &source)
        });
    let tracked = match tracked.transpose() {
        Ok(parsed) => parsed,
        Err(error) => {
            errors.push(Diagnostic::new(
                Severity::Error,
                ErrorCode::E0700,
                format!("cannot evaluate parsed unit: {error:#}"),
            ));
            graph.end_key_visit(key);
            return None;
        }
    };
    let cached = if tracked.is_some() || encoding_diagnostic.is_some() {
        None
    } else {
        match graph
            .artifacts
            .as_ref()
            .map(|a| a.cached_parse(module_id.file_id(), &source))
            .transpose()
        {
            Ok(program) => program.flatten(),
            Err(error) => {
                errors.push(Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0700,
                    format!("cannot read parsed unit: {error:#}"),
                ));
                graph.end_key_visit(key);
                return None;
            }
        }
    };
    let (mut program, parse_errs) = if let Some(diagnostic) = encoding_diagnostic {
        // Keep the file addressable, but never parse/cache the display-only text.
        (
            Program {
                instantiation_types: Vec::new(),
                type_uses: Vec::new(),
                module: None,
                imports: Vec::new(),
                items: Vec::new(),
            },
            vec![diagnostic],
        )
    } else if let Some((program, diagnostics, _lexer_failed)) = tracked {
        // Both lexer and parser failures preserve a diagnostic-addressable
        // recovery unit below; neither reaches semantic checking.
        (program, diagnostics)
    } else {
        match cached {
            Some(program) => (program, Vec::new()),
            None if module_path.extension().is_some_and(|e| e == "rs") => {
                crate::rust_module::parse(&module_path, &source, module_id.file_id())
            }
            None => {
                let tokens = match Lexer::with_file_id(&source, module_id.file_id()).tokenize() {
                    Ok(t) => t,
                    Err(errs) => {
                        graph.has_syntax_errors = true;
                        errors.extend(errs);
                        // Keep the imported file addressable by lexer diagnostic FileIds,
                        // just as parse-error recovery below does.
                        let mut source = source;
                        if let Some(artifacts) = &mut graph.artifacts {
                            match artifacts.snapshot_source(module_id.file_id(), &source) {
                                Ok(()) => source.clear(),
                                Err(error) => errors.push(Diagnostic::new(
                                    Severity::Error,
                                    ErrorCode::E0700,
                                    format!("cannot store compiler unit: {error:#}"),
                                )),
                            }
                        }
                        let name = alias
                            .unwrap_or_else(|| module_access_name(path))
                            .to_string();
                        graph.add_package_file(
                            name,
                            key.clone(),
                            module_path,
                            source,
                            Program {
                                instantiation_types: Vec::new(),
                                type_uses: Vec::new(),
                                module: None,
                                imports: vec![],
                                items: vec![],
                            },
                        );
                        graph.end_key_visit(key);
                        return None;
                    }
                };

                Parser::new(tokens).parse()
            }
        }
    };
    if parse_errs.is_empty()
        && let Some(artifacts) = &mut graph.artifacts
        && artifacts.revision_enabled
        && let Err(error) =
            artifacts.retain_parse(module_id.file_id(), &module_path, &source, &mut program)
    {
        errors.push(Diagnostic::new(
            Severity::Error,
            ErrorCode::E0700,
            format!("cannot retain parsed unit: {error:#}"),
        ));
        graph.end_key_visit(key);
        return None;
    }
    // Release the current source/body before descending into dependencies.
    // Only declaration shells and import paths survive on the resolver stack.
    let mut source = source;
    if let Some(artifacts) = &mut graph.artifacts {
        let snapshot = artifacts
            .snapshot_source(module_id.file_id(), &source)
            .and_then(|()| artifacts.offload(&mut program));
        if let Err(error) = snapshot {
            errors.push(Diagnostic::new(
                Severity::Error,
                ErrorCode::E0700,
                format!("cannot store compiler unit: {error:#}"),
            ));
            graph.end_key_visit(key);
            return None;
        }
        source = String::new();
    }

    if !parse_errs.is_empty() {
        graph.has_syntax_errors = true;
        errors.extend(parse_errs);
        // Keep import discovery and source locations available. The frontend
        // stops before semantic checking when any loaded syntax is incomplete.
    }

    Some((module_path, source, program))
}

/// The existing module source file for `path`, if any.
fn find_module_file(src_root: &Path, path: &str) -> Option<PathBuf> {
    candidate_module_paths(src_root, path)
        .into_iter()
        .find(|candidate| {
            crate::compiler_db::captured::source_is_visible(candidate) && candidate.exists()
        })
}

fn candidate_module_paths(src_root: &Path, path: &str) -> Vec<PathBuf> {
    let path_buf = module_path_buf(path);
    vec![
        src_root.join(path_buf.with_extension("wi")),
        src_root.join(path_buf.with_extension("rs")),
        src_root.join(path_buf).join("mod.wi"),
    ]
}

fn module_path_buf(path: &str) -> PathBuf {
    QualifiedName::new(&path).segments().collect()
}

fn module_access_name(path: &str) -> &str {
    QualifiedName::new(path).last_segment()
}

fn std_import_bound_name(
    path: &str,
    alias: Option<&str>,
    span: crate::diagnostics::Span,
) -> Option<String> {
    if !std_registry::is_builtin_std_path(path) {
        return None;
    }
    if std_registry::resolve_std_import(path, span).is_err() {
        return None;
    }
    alias
        .map(str::to_string)
        .or_else(|| Some(QualifiedName::new(path).last_segment().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TempProject(PathBuf);

    impl TempProject {
        fn new(files: &[(&str, &str)]) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "willow_module_graph_{}_{}",
                std::process::id(),
                id
            ));
            std::fs::create_dir_all(&root).unwrap();
            for (name, source) in files {
                let path = root.join(name);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(path, source).unwrap();
            }
            Self(root)
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn parse(source: &str) -> Program {
        let tokens = Lexer::new(source).tokenize().unwrap();
        let (program, diagnostics) = Parser::new(tokens).parse();
        assert!(diagnostics.is_empty());
        program
    }

    // module import bindings / imported enum matching — what one file's imports bind, as the back end
    // has to be told rather than guess from the path shape.

    /// The classification of `entry`'s imports against a project's modules.
    fn classify(files: &[(&str, &str)], entry_source: &str) -> (UnitImports, TempProject) {
        let project = TempProject::new(files);
        let entry = parse(entry_source);
        let resolution = resolve_imports(&entry, &project.0);
        assert!(
            resolution.diagnostics.is_empty(),
            "{:?}",
            resolution.diagnostics
        );
        let imports = classify_unit_imports(&entry, &resolution.graph.files);
        (imports, project)
    }

    #[test]
    fn classify_p1_a_module_import_binds_the_module() {
        let (imports, _project) = classify(
            &[("sales.wi", "module sales; pub fn v() -> i64 { return 1; }")],
            "import sales; fn main() {}",
        );
        assert!(imports.items.is_empty());
        assert_eq!(imports.modules.len(), 1);
        assert_eq!(imports.modules[0].access, "sales");
        assert_eq!(imports.modules[0].canonical_path, "sales");
    }

    #[test]
    fn classify_p2_a_child_module_import_binds_the_child_alone() {
        // The parent is a module of this build, and importing the child is
        // still not a way to name it.
        let (imports, _project) = classify(
            &[
                (
                    "pricing.wi",
                    "module pricing; pub fn v() -> i64 { return 1; }",
                ),
                (
                    "pricing/rules.wi",
                    "module pricing::rules; pub fn markup(n: i64) -> i64 { return n; }",
                ),
            ],
            "import pricing::rules; fn main() {}",
        );
        assert!(imports.items.is_empty());
        assert_eq!(
            imports
                .modules
                .iter()
                .map(|m| m.access.as_str())
                .collect::<Vec<_>>(),
            ["rules"]
        );
        assert_eq!(imports.modules[0].canonical_path, "pricing::rules");
    }

    #[test]
    fn classify_p3_an_item_import_binds_the_item_and_no_module() {
        let (imports, _project) = classify(
            &[(
                "calc.wi",
                "module calc; pub fn add(n: i64) -> i64 { return n; }",
            )],
            "import calc::add; fn main() {}",
        );
        assert!(imports.modules.is_empty(), "{:?}", imports.modules);
        assert_eq!(imports.items.len(), 1);
        assert_eq!(imports.items[0].local, "add");
        assert_eq!(imports.items[0].canonical_module, "calc");
        assert_eq!(imports.items[0].item, "add");
    }

    #[test]
    fn classify_p4_aliases_are_the_local_names() {
        let (imports, _project) = classify(
            &[
                ("sales.wi", "module sales; pub fn v() -> i64 { return 1; }"),
                (
                    "calc.wi",
                    "module calc; pub fn add(n: i64) -> i64 { return n; }",
                ),
            ],
            "import sales as market; import calc::add as plus; fn main() {}",
        );
        assert_eq!(imports.modules[0].access, "market");
        assert_eq!(imports.modules[0].canonical_path, "sales");
        assert_eq!(imports.items[0].local, "plus");
        assert_eq!(imports.items[0].item, "add");
    }

    #[test]
    fn classify_p5_a_std_import_binds_neither() {
        let (imports, _project) = classify(&[], "import std::collections::Array; fn main() {}");
        assert!(imports.modules.is_empty());
        assert!(imports.items.is_empty());
    }

    #[test]
    fn classify_p6_the_graph_name_is_the_first_importers_spelling() {
        // `sales` reaches the graph under the entry's alias, so a module that
        // imports it plainly has to be told both spellings: the back end's
        // module tables are keyed by the graph's.
        let project = TempProject::new(&[
            ("sales.wi", "module sales; pub fn v() -> i64 { return 1; }"),
            (
                "ledger.wi",
                "module ledger; import sales; pub fn t() -> i64 { return sales::v(); }",
            ),
        ]);
        let entry = parse("import sales as market; import ledger; fn main() {}");
        let resolution = resolve_imports(&entry, &project.0);
        assert!(
            resolution.diagnostics.is_empty(),
            "{:?}",
            resolution.diagnostics
        );
        let ledger = resolution
            .graph
            .files
            .iter()
            .find(|file| file.canonical_path == "ledger")
            .expect("ledger module");
        let imports = classify_unit_imports(&ledger.program, &resolution.graph.files);
        let binding = imports
            .modules
            .iter()
            .find(|m| m.canonical_path == "sales")
            .expect("sales binding");
        assert_eq!(binding.access, "sales");
        assert_eq!(binding.graph_name, "market");
    }

    #[test]
    fn graph_caches_files_in_dependency_first_order() {
        let project = TempProject::new(&[
            ("a.wi", "module a; import b; import c; pub fn a() {}"),
            ("b.wi", "module b; import c; pub fn b() {}"),
            ("c.wi", "module c; pub fn c() {}"),
        ]);
        let entry = parse("import a; fn main() {}");
        let resolution = resolve_imports(&entry, &project.0);
        assert!(resolution.diagnostics.is_empty());
        assert_eq!(
            resolution
                .graph
                .files
                .iter()
                .map(|file| file.canonical_path.as_str())
                .collect::<Vec<_>>(),
            ["std::collections", "c", "b", "a"]
        );
        assert_eq!(resolution.graph.dependencies("a"), ["b", "c"]);
        assert_eq!(resolution.graph.dependencies("b"), ["c"]);
        assert_eq!(
            resolution.graph.module_id("c"),
            Some(super::super::ModuleId(4))
        );
    }

    #[test]
    fn duplicate_import_reuses_cached_source_file() {
        let project =
            TempProject::new(&[("a.wi", "module a; pub fn value() -> i64 { return 1; }")]);
        let entry = parse("import a; import a; fn main() {}");
        let resolution = resolve_imports(&entry, &project.0);
        // The bundled standard unit plus `a`, loaded once.
        assert_eq!(resolution.graph.files.len(), 2);
        assert!(
            resolution
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == ErrorCode::W2002)
        );
    }

    // Grouped-import resolver perspectives continue the parser P01-P17 list.

    #[test]
    fn grouped_import_p18_resolves_known_std_items() {
        let project = TempProject::new(&[]);
        let entry = parse("import std::collections::{Array, Map}; fn main() {}");
        let resolution = resolve_imports(&entry, &project.0);
        assert!(resolution.diagnostics.is_empty());
    }

    #[test]
    fn grouped_import_p19_reports_unknown_std_item() {
        let project = TempProject::new(&[]);
        let entry = parse("import std::collections::{Array, Missing}; fn main() {}");
        let resolution = resolve_imports(&entry, &project.0);
        assert!(resolution.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ErrorCode::E2006 && diagnostic.message.contains("Missing")
        }));
    }

    #[test]
    fn grouped_import_p20_warns_for_duplicate_across_group_and_ordinary_import() {
        let project = TempProject::new(&[]);
        let entry = parse(
            "import std::collections::{Array, Map}; \
             import std::collections::Array; \
             fn main() {}",
        );
        let resolution = resolve_imports(&entry, &project.0);
        assert!(resolution.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ErrorCode::W2002 && diagnostic.message.contains("Array")
        }));
    }

    #[test]
    fn grouped_import_p21_reports_alias_conflict() {
        let project = TempProject::new(&[]);
        let entry = parse(
            "import std::collections::{Array as Collection, Map as Collection}; fn main() {}",
        );
        let resolution = resolve_imports(&entry, &project.0);
        assert!(resolution.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ErrorCode::E2004 && diagnostic.message.contains("Collection")
        }));
    }

    #[test]
    fn grouped_import_p22_loads_user_module_once_and_binds_each_item() {
        let project = TempProject::new(&[(
            "math.wi",
            "module math; pub fn add() -> i64 { return 1; } \
             pub fn sub() -> i64 { return 2; }",
        )]);
        let entry = parse("import math::{add, sub as subtract}; fn main() {}");
        let resolution = resolve_imports(&entry, &project.0);
        assert!(resolution.diagnostics.is_empty());
        // The bundled standard unit plus `math`, loaded once.
        assert_eq!(resolution.graph.files.len(), 2);
        assert_eq!(
            resolution
                .item_imports
                .iter()
                .map(|item| (item.local.as_str(), item.item.as_str()))
                .collect::<Vec<_>>(),
            [("add", "add"), ("subtract", "sub")]
        );
    }

    #[test]
    fn grouped_import_prefers_child_module_when_module_and_item_names_collide() {
        let project = TempProject::new(&[
            ("math.wi", "module math; pub fn add() -> i64 { return 1; }"),
            (
                "math/add.wi",
                "module math::add; pub fn value() -> i64 { return 2; }",
            ),
        ]);
        let entry = parse("import math::{add}; fn main() {}");
        let resolution = resolve_imports(&entry, &project.0);

        assert!(resolution.diagnostics.is_empty());
        assert!(
            resolution.item_imports.is_empty(),
            "the colliding `add` name must bind the child module, not math::add()"
        );
        assert_eq!(
            resolution
                .graph
                .files
                .iter()
                .map(|module| module.canonical_path.as_str())
                .collect::<Vec<_>>(),
            ["std::collections", "math::add"]
        );
    }

    #[test]
    fn graph_cycle_detection_reports_full_path() {
        let project = TempProject::new(&[
            ("a.wi", "module a; import b; pub fn a() {}"),
            ("b.wi", "module b; import a; pub fn b() {}"),
        ]);
        let entry = parse("import a; fn main() {}");
        let resolution = resolve_imports(&entry, &project.0);
        let cycle = resolution
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == ErrorCode::E0403)
            .expect("cycle diagnostic");
        assert!(cycle.notes.iter().any(|note| note.contains("a -> b -> a")));
    }
}

#[cfg(test)]
#[path = "package_loader_tests.rs"]
mod package_loader_tests;
