use super::*;
use willow_compiler::toolchain::rust_bridge_build::proposals::{self, Limits, Selection};

#[derive(Debug)]
pub(super) struct Request {
    metadata: PathBuf,
    alias: String,
    selections: Vec<Selection>,
    destination: Option<PathBuf>,
    limits: Limits,
}
impl Request {
    pub(super) fn parse(args: Args<'_, '_>) -> Result<RustCommand> {
        let mut metadata = None;
        let mut alias = None;
        let mut destination = None;
        let mut directory = None;
        let mut selections = Vec::new();
        let mut check_only = false;
        let mut limits = Limits::default();
        let mut options = BridgeOptions::new(BuildMode::Debug)?;
        let mut seen = std::collections::HashSet::new();
        while let Some(arg) = args.next() {
            let (key, inline) = super::super::request::split_option(arg);
            if !key.starts_with('-') {
                ensure!(
                    directory.replace(PathBuf::from(arg)).is_none(),
                    "duplicate project directory"
                );
                continue;
            }
            ensure!(key == "--select" || seen.insert(key), "duplicate {key}");
            match key {
                "--check-only" if inline.is_none() => check_only = true,
                "--offline" if inline.is_none() => options.offline = true,
                "--metadata" | "--alias" | "--select" | "--destination" | "--project-dir"
                | "--cache-dir" | "--format" | "--max-source-bytes" | "--max-nodes"
                | "--max-depth" | "--max-arity" | "--max-items" | "--max-output-bytes" => {
                    let value = inline
                        .or_else(|| args.next().map(String::as_str))
                        .filter(|v| !v.is_empty() && !v.starts_with('-'))
                        .with_context(|| format!("missing {key}"))?;
                    match key {
                        "--metadata" => metadata = Some(value.into()),
                        "--alias" => alias = Some(value.into()),
                        "--destination" => destination = Some(value.into()),
                        "--project-dir" => ensure!(
                            directory.replace(PathBuf::from(value)).is_none(),
                            "duplicate project directory"
                        ),
                        "--cache-dir" => options.cache_root = value.into(),
                        "--format" => ensure!(value == "json", "rust propose uses --format json"),
                        "--select" => {
                            let (item, name) = value
                                .split_once('=')
                                .unwrap_or((value, value.rsplit("::").next().unwrap_or(value)));
                            selections.push(Selection {
                                item: item.into(),
                                name: name.into(),
                            });
                        }
                        _ => {
                            let n = value.parse()?;
                            match key {
                                "--max-source-bytes" => limits.source_bytes = n,
                                "--max-nodes" => limits.nodes = n,
                                "--max-depth" => limits.depth = n,
                                "--max-arity" => limits.arity = n,
                                "--max-items" => limits.items = n,
                                _ => limits.output_bytes = n,
                            }
                        }
                    }
                }
                _ => anyhow::bail!("unknown propose option `{arg}`"),
            }
        }
        limits.validate()?;
        ensure!(
            check_only != destination.is_some(),
            "select exactly one of --check-only or --destination DIR"
        );
        ensure!(
            !selections.is_empty(),
            "rust propose requires --select PACKAGE::ITEM[=NAME]"
        );
        Ok(RustCommand {
            operation: "propose".into(),
            selector: None,
            directory: directory.unwrap_or_else(|| ".".into()),
            format: OutputFormat::Json,
            options,
            mutation: None,
            discovery: None,
            proposal: Some(Box::new(Self {
                metadata: metadata.context("rust propose requires --metadata FILE")?,
                alias: alias.context("rust propose requires --alias CARGO_ALIAS")?,
                selections,
                destination,
                limits,
            })),
        })
    }
    pub(super) fn execute(
        &self,
        root: &Path,
        project: &ProjectManifest,
        options: &BridgeOptions,
        diagnostics: &mut WillowDiagnostics,
    ) -> Result<i32> {
        let document = proposals::read_document(&self.metadata, self.limits)?;
        let mut explicit = std::collections::HashSet::new();
        let entry = project.entry_point(root);
        if entry.is_file() {
            let mut compiler = CompilerOptions::debug();
            // Adapter reservation is inspection, including in check-only mode:
            // require available Willow dependencies instead of populating caches.
            compiler.offline = true;
            let snapshot = willow_compiler::CompilerSession::new(
                entry.to_str().context("non UTF-8 entry")?,
                "",
                &compiler,
                Some(root.to_owned()),
            )
            .analysis_for_edit_with_emitter(diagnostics)?;
            for symbol in snapshot.semantic.rust_bridges {
                explicit.insert(
                    symbol
                        .willow_function
                        .rsplit("::")
                        .next()
                        .unwrap_or(&symbol.willow_function)
                        .to_owned(),
                );
                explicit.insert(symbol.willow_function);
            }
        }
        let proposal = proposals::plan(
            &document,
            &self.selections,
            &self.alias,
            &explicit,
            self.limits,
        )?;
        let supported = proposal
            .items
            .iter()
            .all(|i| i.status == proposals::Status::Supported);
        if let Some(destination) = &self.destination
            && supported
        {
            proposals::generate(&proposal, &document, project, root, destination, options)?;
        }
        super::super::write_machine_output(
            &json!({"schema":proposals::SCHEMA,"kind":"rust.propose","ok":supported,"compiled":supported && self.destination.is_some(),"proposal":proposal}),
        )?;
        Ok(if supported { 0 } else { 1 })
    }
}
