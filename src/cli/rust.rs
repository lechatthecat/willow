//! Rust command adapter. Cargo resolution and wrapper ownership stay in toolchain.
use super::request::{Args, OutputFormat};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use willow_compiler::project::{self, ProjectManifest, RustDependencySpec};
use willow_compiler::toolchain::rust_bridge_build::commands::{self, Mutation};
use willow_compiler::toolchain::rust_bridge_build::{BridgeOptions, build_bridge, inspect_bridge};
use willow_compiler::{BuildMode, CompilerOptions, toolchain::HostToolchain};

mod proposals;

struct WillowDiagnostics {
    human: bool,
    values: Vec<Value>,
}

impl willow_compiler::diagnostics::DiagnosticEmitter for WillowDiagnostics {
    fn emit(
        &mut self,
        diagnostic: &willow_compiler::diagnostics::Diagnostic,
        sources: &dyn willow_compiler::diagnostics::source_map::SourceLookup,
    ) -> std::io::Result<()> {
        if self.human {
            return willow_compiler::diagnostics::HumanEmitter.emit(diagnostic, sources);
        }
        let mut value =
            serde_json::to_value(diagnostic.public_view()).map_err(std::io::Error::other)?;
        value["severity"] = json!(diagnostic.severity.as_str());
        for (label, location) in value["labels"]
            .as_array_mut()
            .expect("serialized diagnostics always contain a labels array")
            .iter_mut()
            .zip(&diagnostic.labels)
        {
            label["path"] = json!(sources.display_path(location.span.file_id));
        }
        for (fix, location) in value["fix_suggestions"]
            .as_array_mut()
            .expect("serialized diagnostics always contain a fix_suggestions array")
            .iter_mut()
            .zip(&diagnostic.fix_suggestions)
        {
            fix["path"] = json!(sources.display_path(location.span.file_id));
        }
        self.values.push(value);
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct RustCommand {
    proposal: Option<Box<proposals::Request>>,
    operation: String,
    selector: Option<String>,
    directory: PathBuf,
    pub(super) format: OutputFormat,
    options: BridgeOptions,
    mutation: Option<Box<Mutation>>,
    discovery: Option<willow_compiler::toolchain::rust_bridge_build::discovery::Request>,
}

/// Discover native source presence using
/// directory entries only; signature derivation owns the one source read.
fn has_native_sources(root: &std::path::Path) -> Result<bool> {
    if !root.is_dir() {
        return Ok(false);
    }
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "rs") {
                return Ok(true);
            }
            if entry.file_type()?.is_dir() && entry.file_name() != ".willow-edits" {
                pending.push(path);
            }
        }
    }
    Ok(false)
}

impl RustCommand {
    pub(super) fn parse(command: &str, args: Args<'_, '_>) -> Result<Self> {
        let operation = if command == "doctor" {
            "doctor"
        } else {
            let operation = args
                .next()
                .context("expected rust add, remove, update, tree, check or metadata")?;
            ensure!(
                matches!(
                    operation.as_str(),
                    "check"
                        | "metadata"
                        | "tree"
                        | "add"
                        | "remove"
                        | "update"
                        | "rust-bridge"
                        | "discover"
                        | "propose"
                ),
                "unknown rust command `{operation}`"
            );
            operation.as_str()
        };
        if operation == "propose" {
            return proposals::Request::parse(args);
        }
        let mut options = BridgeOptions::new(BuildMode::Debug)?;
        let mut directory = None;
        let mut format = None;
        let mut cache = None;
        let mut name = None;
        let mut spec = RustDependencySpec::default();
        let mut breaking = false;
        let mut provider_toolchain = None;
        let mut discovery_package = None;
        while let Some(arg) = args.next() {
            let (key, inline) = super::request::split_option(arg);
            match key {
                "--provider-toolchain" | "--package" | "--target" if operation == "discover" => {
                    let value = inline
                        .or_else(|| args.next().map(String::as_str))
                        .filter(|v| !v.is_empty() && !v.starts_with('-'))
                        .with_context(|| format!("missing {key} value"))?;
                    match key {
                        "--provider-toolchain" => ensure!(
                            provider_toolchain.replace(PathBuf::from(value)).is_none(),
                            "duplicate {key}"
                        ),
                        "--package" => ensure!(
                            discovery_package.replace(value.to_owned()).is_none(),
                            "duplicate {key}"
                        ),
                        _ => ensure!(
                            options.target.replace(value.to_owned()).is_none(),
                            "duplicate {key}"
                        ),
                    }
                }
                "--dry-run" if operation == "update" && inline.is_none() => {
                    ensure!(!options.read_only, "duplicate --dry-run");
                    options.read_only = true;
                }

                "--breaking" if operation == "update" && inline.is_none() => {
                    ensure!(!breaking, "duplicate --breaking");
                    breaking = true;
                }
                "--version" | "--git" | "--rev" | "--tag" | "--path" if operation == "add" => {
                    let value = inline
                        .or_else(|| args.next().map(String::as_str))
                        .context("missing dependency option value")?;
                    ensure!(
                        !value.is_empty() && !value.starts_with('-'),
                        "missing {key} value"
                    );
                    let slot = match key {
                        "--version" => &mut spec.version,
                        "--git" => &mut spec.git,
                        "--rev" => &mut spec.rev,
                        "--tag" => &mut spec.tag,
                        _ => &mut spec.path,
                    };
                    ensure!(slot.replace(value.to_owned()).is_none(), "duplicate {key}");
                }
                "--format" | "--project-dir" | "--cache-dir" => {
                    let value = inline
                        .or_else(|| args.next().map(String::as_str))
                        .with_context(|| format!("missing {key} value"))?;
                    ensure!(
                        !value.is_empty() && !value.starts_with('-'),
                        "missing {key} value"
                    );
                    match key {
                        "--format" => {
                            let value = OutputFormat::parse(value)
                                .with_context(|| format!("invalid output format `{value}`"))?;
                            ensure!(format.replace(value).is_none(), "duplicate --format");
                        }
                        "--project-dir" => ensure!(
                            directory.replace(PathBuf::from(value)).is_none(),
                            "duplicate project directory"
                        ),
                        _ => ensure!(
                            cache.replace(PathBuf::from(value)).is_none(),
                            "duplicate --cache-dir"
                        ),
                    }
                }
                "--sandbox-rust" if inline.is_none() => options.sandbox = Some(Default::default()),
                "--sandbox-rust-policy" => {
                    let path = inline
                        .or_else(|| args.next().map(String::as_str))
                        .context("missing sandbox policy path")?;
                    options.sandbox = Some(
                        willow_compiler::toolchain::rust_bridge_build::sandbox::Policy::load(
                            Path::new(path),
                        )?,
                    );
                }
                "--offline" if inline.is_none() => options.offline = true,
                "--locked" if inline.is_none() => options.locked = true,
                "--frozen" if inline.is_none() => {
                    options.offline = true;
                    options.locked = true;
                }
                _ if arg.starts_with('-') => anyhow::bail!("unknown {operation} option `{arg}`"),
                _ if matches!(operation, "add" | "remove" | "update" | "rust-bridge") => {
                    ensure!(
                        name.replace(arg.clone()).is_none(),
                        "too many dependency names"
                    );
                }
                _ => ensure!(
                    directory.replace(PathBuf::from(arg)).is_none(),
                    "duplicate project directory"
                ),
            }
        }
        if options.sandbox.is_some() {
            ensure!(
                !matches!(operation, "add" | "remove" | "update"),
                "SandboxPolicyInvalid: dependency edits require an explicit trusted command"
            );
            options.offline = true;
        }
        if let Some(cache) = cache {
            options.cache_root = cache;
        }
        let selector = if operation == "rust-bridge" {
            name.take()
        } else {
            None
        };
        let mutation = match operation {
            "add" => {
                let mut name = name.context("rust add requires a dependency name")?;
                if let Some((package, version)) = name.split_once('@') {
                    ensure!(
                        spec.version.replace(version.to_owned()).is_none(),
                        "duplicate version requirement"
                    );
                    name = package.to_owned();
                }
                spec.normalize(&name)?;
                Some(Mutation::Add { name, spec })
            }
            "remove" => Some(Mutation::Remove {
                name: name.context("rust remove requires a dependency name")?,
            }),
            "update" => Some(Mutation::Update { name, breaking }),
            _ => None,
        };
        Ok(Self {
            proposal: None,
            operation: operation.into(),
            selector,
            directory: directory.unwrap_or_else(|| ".".into()),
            format: format.unwrap_or_default(),
            options,
            mutation: mutation.map(Box::new),
            discovery: if operation == "discover" {
                Some(willow_compiler::toolchain::rust_bridge_build::discovery::Request {
                    toolchain: provider_toolchain.ok_or_else(|| willow_compiler::package::CommandError::new("DiscoveryUnavailable", "--provider-toolchain must select an installed toolchain directory; use an explicit Rust adapter"))?,
                    package: discovery_package.context("rust discover requires --package ALIAS_OR_ID")?,
                    limits: Default::default(),
                })
            } else {
                None
            },
        })
    }

    fn query_bridge(
        &mut self,
        project: &ProjectManifest,
        root: &std::path::Path,
        snapshot: &mut willow_compiler::ai::Snapshot,
        enabled: bool,
        diagnostics: &WillowDiagnostics,
    ) -> Result<()> {
        self.options.read_only = true;
        let has_native_sources = snapshot.sources.keys().any(|path| {
            std::path::Path::new(path)
                .extension()
                .is_some_and(|ext| ext == "rs")
        });
        let graph = &mut snapshot.semantic.interop;
        let mut review = None;
        let has_claim = self.options.symbols.iter().any(|s| s.has_assumptions());
        let recorded = willow_compiler::toolchain::rust_bridge_build::review::recorded(root)?;
        if enabled && (!has_native_sources || has_claim || recorded.is_some()) {
            let build =
                inspect_bridge(project, root, &self.options)?.context("Rust bridge missing")?;
            graph.resolved_crates(&build.direct_dependencies)?;
            review = Some(build.review_fingerprint);
        }
        let mut value = graph.query(self.selector.as_deref());
        value["review_fingerprint"] = serde_json::json!(review);
        value["willow_diagnostics"] = json!(diagnostics.values);
        super::write_machine_output(&value)?;
        Ok(())
    }

    pub(super) fn execute(self) -> Result<i32> {
        use willow_compiler::package::CommandErrorFamily;
        let family = match self.operation.as_str() {
            "doctor" => CommandErrorFamily::Doctor,
            "rust-bridge" => CommandErrorFamily::Query,
            _ => CommandErrorFamily::Rust,
        };
        let mut diagnostics = WillowDiagnostics {
            human: self.format == OutputFormat::Human,
            values: Vec::new(),
        };
        match self.execute_with_diagnostics(&mut diagnostics) {
            Err(error) if !diagnostics.human && !diagnostics.values.is_empty() => {
                let mut value = family.render(&error);
                value["error"]["willow_diagnostics"] = json!(diagnostics.values);
                super::write_machine_output(&value)?;
                Ok(1)
            }
            result => result,
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Keep Rust command execution and structured diagnostic reporting together"
    )]
    fn execute_with_diagnostics(mut self, diagnostics: &mut WillowDiagnostics) -> Result<i32> {
        let directory = std::fs::canonicalize(&self.directory)?;
        let (_, root) =
            project::find_project_manifest(&directory).context("no project.toml found")?;
        let project = ProjectManifest::load(&root.join("project.toml"))?;
        if let Some(request) = &self.proposal {
            return request.execute(&root, &project, &self.options, diagnostics);
        }
        if let Some(request) = &self.discovery {
            let value = willow_compiler::toolchain::rust_bridge_build::discovery::discover(
                &project,
                &root,
                &self.options,
                request,
            )?;
            // Discovery is a structured inspection document in every format.
            super::write_machine_output(&value)?;
            return Ok(0);
        }
        let mut enabled = !project.rust_dependencies.is_empty();
        let entry = project.entry_point(&root);
        let mut snapshot = if (self.operation == "check"
            || self.operation == "rust-bridge"
            || self.options.read_only
            || (entry.try_exists()? && has_native_sources(&root.join("src"))?))
            && (entry.try_exists()?
                || project.project.entry.is_some()
                || root.join("src").try_exists()?)
        {
            std::fs::metadata(&entry)
                .with_context(|| format!("cannot read {}", entry.display()))?;
            let mut options = CompilerOptions::debug();
            options.locked = self.options.locked;
            options.offline = self.options.offline;
            options.sandbox_rust = self.options.sandbox.clone();
            let session = willow_compiler::CompilerSession::new(
                entry.to_str().context("non UTF-8 entry path")?,
                "",
                &options,
                Some(root.clone()),
            );
            let snapshot = if self.operation == "rust-bridge" {
                session.analysis_for_verification(diagnostics)?
            } else {
                session.analysis_for_edit_with_emitter(diagnostics)?
            };
            self.options.symbols = snapshot.semantic.rust_bridges.clone();
            Some(snapshot)
        } else {
            None
        };
        enabled |= self
            .options
            .symbols
            .iter()
            .any(|symbol| symbol.native.is_some());
        if self.operation == "rust-bridge" {
            self.query_bridge(
                &project,
                &root,
                snapshot
                    .as_mut()
                    .context("query rust-bridge requires Willow sources")?,
                enabled,
                diagnostics,
            )?;
            return Ok(0);
        }
        let mut value = if let Some(mutation) = self.mutation {
            let mut value = commands::mutate(&root, &self.options, *mutation)?;
            if self.options.read_only {
                if let Some(snapshot) = &mut snapshot {
                    snapshot.semantic.interop.resolved_crates(&value["from"])?;
                    let graph = &snapshot.semantic.interop;
                    let bridges: Vec<_> = graph.bridges.iter().collect();
                    let index = willow_compiler::ai::interop::CallerIndex::new(snapshot);
                    let mut impact = index.affected(&bridges);
                    let mut bridge_query = graph.query(None);
                    value["bridge_symbols"] = bridge_query["bridges"].take();
                    value["crate_candidates"] = bridge_query["crate_candidates"].take();
                    value["affected_willow_callers"] = impact
                        .as_object_mut()
                        .expect("caller impact queries produce a JSON object")
                        .remove("affected_willow_callers")
                        .expect("caller impact queries include affected_willow_callers");
                    value["impact"] = impact;
                } else {
                    value["bridge_symbols"] = json!([]);
                    value["affected_willow_callers"] = json!([]);
                    value["coverage"] = json!("no Willow sources available");
                }
            }
            value
        } else if self.operation == "doctor" {
            let mut target = CompilerOptions::debug().target;
            target.runtime_lib = willow_abi::environment::Setting::RuntimeLib
                .os()
                .map(PathBuf::from);
            target.cargo_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
            let host = HostToolchain::new(&target);
            let mut runtime = host.runtime_library_status();
            if self.options.sandbox.is_some() && runtime["cargo_required"] == true {
                runtime["origin"] = json!("sandbox-development");
                runtime["path"] = Value::Null;
                runtime["available"] = json!(false);
                runtime["error"] =
                    json!("runtime will be built in a temporary sandbox on explicit request");
            }
            let rust_required = enabled || runtime["cargo_required"] == true;
            let (sandbox, linker, cargo, rustc) = if self.options.sandbox.is_some() {
                let report = willow_compiler::toolchain::rust_bridge_build::sandbox::doctor(
                    &self.options,
                    rust_required,
                )?;
                (
                    report["sandbox"].clone(),
                    report["native_linker"].clone(),
                    report["cargo"].clone(),
                    report["rustc"].clone(),
                )
            } else {
                (
                    willow_compiler::toolchain::rust_bridge_build::sandbox::capabilities(),
                    host.native_linker_status(),
                    probe(&self.options.cargo, "--version", &root, rust_required),
                    probe(&self.options.rustc, "-vV", &root, rust_required),
                )
            };
            let unavailable = self.options.sandbox.is_some() && sandbox["available"] != true;
            let ok = !unavailable
                && runtime["available"] == true
                && linker["available"] == true
                && (!rust_required || (cargo["available"] == true && rustc["available"] == true));
            json!({"schema":1, "ok":ok, "kind":"doctor", "runtime":runtime,
                "native_linker":linker, "rust_interop":{"enabled":enabled}, "cargo":cargo, "rustc":rustc, "rust_build_sandbox":sandbox})
        } else {
            let build = if self.operation == "check" {
                build_bridge(&project, &root, &self.options, true).map_err(|mut error| {
                    if let Some(details) =
                        error.downcast_mut::<willow_compiler::package::CommandError>()
                        && let Some(snapshot) = &snapshot
                    {
                        let graph = &snapshot.semantic.interop;
                        details
                            .fields
                            .insert("bridge_declarations".into(), graph.query(None));
                        let bridges: Vec<_> = graph.bridges.iter().collect();
                        details.fields.insert(
                            "willow_callers".into(),
                            willow_compiler::ai::interop::CallerIndex::new(snapshot)
                                .affected(&bridges),
                        );
                    }
                    error
                })?
            } else {
                inspect_bridge(&project, &root, &self.options)?
            };
            let mut value = json!({"schema":1, "ok":true, "kind":format!("rust.{}", self.operation), "enabled":enabled,
                "toolchain":{"cargo":null,"rustc":null}, "direct_dependencies":[], "bridge":{"source":null,"artifact":null}, "diagnostics":[]});
            if let Some(build) = build {
                let sandboxed = build.sandboxed();
                value["toolchain"] = json!({"cargo":build.toolchain.cargo_version, "rustc":build.toolchain.rustc_version});
                value["direct_dependencies"] = build.direct_dependencies;
                value["bridge"] = json!({"artifact":build.staticlib, "cache_key":build.cache_key, "sandboxed":sandboxed,
                    "manifest":build.directory.join("Cargo.toml")});
                value["diagnostics"] = json!(build.messages.diagnostics);
                if self.operation == "tree" {
                    value["tree"] = commands::tree(&build.metadata);
                }
            }
            value
        };
        enabled = value["enabled"].as_bool().unwrap_or(enabled);
        // Explicit inspection surfaces carry the notice on every invocation;
        // build/run retain their streaming diagnostic protocol unchanged.
        let notice = enabled && matches!(self.operation.as_str(), "doctor" | "metadata");
        if notice {
            value["rust_dependency_build_execution_notice"] = json!({"build_time_code_execution_possible":true,
                "message":"Cargo builds may execute dependency build.rs scripts and procedural macros."});
        }
        if self.format == OutputFormat::Human {
            if notice {
                println!(
                    "note: Cargo builds may execute dependency build.rs scripts and procedural macros."
                );
            }
            if self.operation == "doctor" {
                println!("Rust interop enabled: {enabled}");
                println!("Rust build sandbox: {}", value["rust_build_sandbox"]);
                for name in ["runtime", "native_linker", "cargo", "rustc"] {
                    println!(
                        "{name}: {} ({})",
                        if value[name]["available"] == true {
                            "available"
                        } else {
                            "missing"
                        },
                        if value[name]["required"] == true {
                            "required"
                        } else {
                            "optional"
                        }
                    );
                }
                println!(
                    "runtime origin: {} ({})",
                    value["runtime"]["origin"], value["runtime"]["path"]
                );
                println!("Cargo required: {}", value["cargo"]["required"]);
                if let Some(error) = value["runtime"]["error"].as_str() {
                    println!("runtime diagnostic: {error}");
                }
            } else {
                println!(
                    "Rust {}: {}",
                    self.operation,
                    if enabled {
                        "ok"
                    } else {
                        "disabled (no Rust dependencies)"
                    }
                );
                if self.operation == "tree" && !value["tree"].is_null() {
                    print!("{}", commands::display_tree(&value["tree"])?);
                }
                for diagnostic in value["diagnostics"].as_array().into_iter().flatten() {
                    if diagnostic["kind"] == "rust_bridge_unused_declaration_candidate" {
                        println!(
                            "note: {} ({})",
                            diagnostic["message"]
                                .as_str()
                                .expect("Rust command results serialize this field as a string"),
                            diagnostic["dependency"]
                                .as_str()
                                .expect("Rust command results serialize this field as a string")
                        );
                    }
                }
                for dependency in value["direct_dependencies"]
                    .as_array()
                    .expect("Rust command responses always contain a direct_dependencies array")
                {
                    println!(
                        "{} {} ({})",
                        dependency["alias"]
                            .as_str()
                            .expect("Rust command results serialize this field as a string"),
                        dependency["version"]
                            .as_str()
                            .expect("Rust command results serialize this field as a string"),
                        dependency["name"]
                            .as_str()
                            .expect("Rust command results serialize this field as a string")
                    );
                }
            }
        } else {
            value["willow_diagnostics"] = json!(diagnostics.values);
            super::write_machine_output(&value)?;
        }
        Ok(i32::from(value["ok"] == false))
    }
}

fn probe(program: &Path, argument: &str, root: &Path, required: bool) -> Value {
    match willow_compiler::toolchain::rust_bridge_build::interop_command(program)
        .arg(argument)
        .current_dir(root)
        .output()
    {
        Ok(output) => {
            json!({"required":required, "available":output.status.success(), "program":program,
            "version":String::from_utf8_lossy(&output.stdout).trim(), "stderr":String::from_utf8_lossy(&output.stderr)})
        }
        Err(error) => {
            json!({"required":required,"available":false,"program":program,"error":error.to_string()})
        }
    }
}
