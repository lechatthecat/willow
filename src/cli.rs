use anyhow::{Context, Result};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use willow_compiler::{CompilerOptions, emit_hir_text, emit_lir_text, project};

mod agent;
mod analysis;
mod debug;
mod direct;
mod edit;
mod init;
mod overview;
mod package;
mod protocol;
mod request;
mod rust;
mod selection;
mod semantic_diff;
mod suggest;

use request::{Args, OutputFormat};

#[derive(Debug)]
enum CliCommand {
    Version,
    DaemonStop { all: bool },
    Agent(agent::AgentCommand),
    Init(init::InitCommand),
    Analysis(Box<analysis::AnalysisCommand>),
    Edit(edit::EditCommand),
    Build(BuildCommand),
    Check(BuildCommand),
    Run(RunCommand),
    Debug(DebugCommand),
    Fetch(FetchCommand),
    Verify(FetchCommand),
    Package(package::PackageCommand),
    Rust(rust::RustCommand),
}

#[derive(Debug)]
struct BuildCommand {
    source: Option<String>,
    project_dir: Option<PathBuf>,
    output: Option<String>,
    emit_hir: bool,
    emit_lir: bool,
    options: CompilerOptions,
}

#[derive(Debug)]
struct RunCommand {
    source: String,
    program_args: Vec<String>,
    options: CompilerOptions,
}

#[derive(Debug)]
struct DebugCommand {
    source: String,
    options: CompilerOptions,
    debugger: Option<debug::Debugger>,
    commands: Vec<String>,
    batch: bool,
    program_args: Vec<String>,
}

#[derive(Default)]
struct CompilerFlags<'a> {
    debug: bool,
    locked: bool,
    offline: bool,
    sandbox_rust: Option<willow_compiler::toolchain::rust_bridge_build::sandbox::Policy>,
    release: bool,
    debug_info: bool,
    overflow_checks: Option<bool>,
    emit_hir: bool,
    emit_lir: bool,
    runtime_lib: Option<&'a str>,
}

impl<'a> CompilerFlags<'a> {
    fn parse(&mut self, arg: &'a str, args: Args<'_, 'a>) -> Result<bool> {
        match arg {
            "--debug" => self.debug = true,
            "--locked" => self.locked = true,
            "--offline" => self.offline = true,
            "--sandbox-rust" => self.sandbox_rust = Some(Default::default()),
            "--sandbox-rust-policy" => {
                let path = args.next().context("missing --sandbox-rust-policy path")?;
                self.sandbox_rust = Some(
                    willow_compiler::toolchain::rust_bridge_build::sandbox::Policy::load(
                        std::path::Path::new(path),
                    )?,
                );
            }
            "--frozen" => {
                self.locked = true;
                self.offline = true;
            }
            "--release" => self.release = true,
            "--debug-info" => self.debug_info = true,
            "--overflow-checks" => {
                let value = args.next().ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing value for `--overflow-checks` (expected true or false)"
                    )
                })?;
                self.overflow_checks = Some(Self::parse_overflow_checks(value)?);
            }
            "--emit-hir" => self.emit_hir = true,
            "--emit-lir" => self.emit_lir = true,
            "--runtime-lib" => {
                let path = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for `--runtime-lib`"))?;
                self.runtime_lib = Some(path);
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--overflow-checks=") {
                    self.overflow_checks = Some(Self::parse_overflow_checks(value)?);
                } else if let Some(path) = arg.strip_prefix("--runtime-lib=") {
                    if path.is_empty() {
                        anyhow::bail!("missing value for `--runtime-lib`");
                    }
                    self.runtime_lib = Some(path);
                } else {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn parse_overflow_checks(value: &str) -> Result<bool> {
        match value {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => anyhow::bail!(
                "invalid `--overflow-checks` value `{value}` (expected true or false)"
            ),
        }
    }

    fn finish(self) -> Result<CompilerOptions> {
        if self.debug && self.release {
            anyhow::bail!("`--debug` and `--release` cannot be used together");
        }
        if self.debug_info && !self.release {
            anyhow::bail!("`--debug-info` requires `--release`");
        }

        let mut options = if self.release {
            if self.debug_info {
                CompilerOptions::release_with_debug_info()
            } else {
                CompilerOptions::release()
            }
        } else {
            CompilerOptions::debug()
        };
        options.target.overflow_checks = self.overflow_checks;
        options.target.runtime_lib = self.runtime_lib.map(PathBuf::from);
        options.locked = self.locked;
        options.offline = self.offline || self.sandbox_rust.is_some();
        options.sandbox_rust = self.sandbox_rust;
        Ok(options)
    }
}

impl CliCommand {
    fn parse(args: Args<'_, '_>) -> Result<Self> {
        let command = args
            .next()
            .with_context(|| format!("missing command or source file\n\n{}", usage()))?;
        match command.as_str() {
            "--version" | "-V" | "version" => {
                anyhow::ensure!(args.next().is_none(), "version accepts no arguments");
                Ok(Self::Version)
            }
            "rust" | "doctor" => Ok(Self::Rust(rust::RustCommand::parse(command, args)?)),
            "agent" => Ok(Self::Agent(agent::AgentCommand::parse(args)?)),
            "init" => Ok(Self::Init(init::InitCommand::parse(args)?)),
            "edit" => Ok(Self::Edit(edit::EditCommand::parse(args)?)),
            "query" | "impact" => {
                let first = args.next();
                if command == "query" && first.is_some_and(|s| s == "rust-bridge") {
                    return Ok(Self::Rust(rust::RustCommand::parse(
                        command,
                        &mut first.into_iter().chain(args),
                    )?));
                }
                Ok(Self::Analysis(Box::new(analysis::AnalysisCommand::parse(
                    command,
                    &mut first.into_iter().chain(args),
                )?)))
            }
            "add" | "remove" | "update" | "deps" | "metadata" | "tidy" | "outdated" => Ok(
                Self::Package(package::PackageCommand::parse(command, args)?),
            ),
            "daemon" => match (
                args.next().map(String::as_str),
                args.next().map(String::as_str),
                args.next(),
            ) {
                (Some("stop"), option @ (None | Some("--all")), None) => Ok(Self::DaemonStop {
                    all: option.is_some(),
                }),
                _ => anyhow::bail!("usage: willow daemon stop [--all]"),
            },
            "check" => {
                let command = BuildCommand::parse(args)?;
                anyhow::ensure!(
                    !command.emit_hir && !command.emit_lir && command.output.is_none(),
                    "check does not emit artifacts"
                );
                Ok(Self::Check(command))
            }
            "build" => Ok(Self::Build(BuildCommand::parse(args)?)),
            "run" => Ok(Self::Run(RunCommand::parse(args)?)),
            "package" if args.next().is_some_and(|arg| arg == "verify") => {
                let command = FetchCommand::parse_named(args, "package verify")?;
                anyhow::ensure!(
                    !command.locked && !command.offline,
                    "package verify resolves independently of project.lock"
                );
                Ok(Self::Verify(command))
            }
            "fetch" => Ok(Self::Fetch(FetchCommand::parse(args)?)),
            "debug" => Ok(Self::Debug(DebugCommand::parse(args)?)),
            source if is_source_arg(source) => Ok(Self::Build(BuildCommand::parse(
                &mut std::iter::once(command).chain(args),
            )?)),
            unknown => anyhow::bail!("unknown command `{unknown}`\n\n{}", usage()),
        }
    }

    fn execute(self) -> Result<i32> {
        match self {
            Self::Version => {
                println!(
                    "willow {} (commit {})",
                    env!("CARGO_PKG_VERSION"),
                    env!("WILLOW_BUILD_COMMIT")
                );
                Ok(())
            }
            Self::Agent(command) => command.execute(),
            Self::Init(command) => command.execute(),
            Self::Edit(command) => {
                println!(
                    "{}",
                    command.execute(&mut willow_compiler::diagnostics::HumanEmitter)?
                );
                Ok(())
            }
            Self::Analysis(command) => {
                let value = command.execute(&mut willow_compiler::diagnostics::HumanEmitter)?;
                println!("{}", serde_json::to_string_pretty(&value)?);
                anyhow::ensure!(
                    value.get("success") != Some(&serde_json::Value::Bool(false)),
                    "analysis operation failed; see result reasons"
                );
                Ok(())
            }
            Self::Rust(command) => return command.execute(),
            Self::Package(command) => command.execute(),
            Self::Build(command) => command.execute(),
            Self::DaemonStop { all } => willow_compiler::compiler_db::owner::stop_daemons(all),
            Self::Check(command) => {
                let mut emitter = CountingEmitter {
                    inner: &mut willow_compiler::diagnostics::HumanEmitter,
                    warnings: 0,
                };
                let emits_ir = command.emit_hir || command.emit_lir;
                command.execute_with(&mut emitter, false)?;
                // Success is otherwise silent after the `checking` header.
                // IR emission prints its dump and runs no check.
                if !emits_ir {
                    eprintln!(
                        "check ok: no errors, {} warning{}",
                        emitter.warnings,
                        if emitter.warnings == 1 { "" } else { "s" }
                    );
                }
                Ok(())
            }
            Self::Run(command) => return command.execute(),
            Self::Debug(command) => return command.execute(),
            Self::Fetch(command) => command.execute(),
            Self::Verify(command) => {
                let report = willow_compiler::package::verify_package(&command.directory);
                if command.format == OutputFormat::Human {
                    print!("{}", report.human());
                } else {
                    println!("{}", serde_json::to_string(&report)?);
                }
                return Ok(i32::from(!report.ok));
            }
        }?;
        Ok(0)
    }
}

#[derive(Debug)]
struct FetchCommand {
    directory: PathBuf,
    locked: bool,
    offline: bool,
    format: OutputFormat,
}
impl FetchCommand {
    fn parse(args: Args<'_, '_>) -> Result<Self> {
        Self::parse_named(args, "fetch")
    }
    fn parse_named(args: Args<'_, '_>, command: &str) -> Result<Self> {
        let mut directory = None;
        let mut locked = false;
        let mut offline = false;
        let mut format = "human";
        let mut format_seen = false;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--locked" => locked = true,
                "--offline" => offline = true,
                "--frozen" => {
                    locked = true;
                    offline = true;
                }
                value if value == "--format" || value.starts_with("--format=") => {
                    anyhow::ensure!(!format_seen, "duplicate --format");
                    format_seen = true;
                    format = if value == "--format" {
                        args.next().context("missing --format value")?.as_str()
                    } else {
                        &value[9..]
                    };
                }
                option if option.starts_with('-') => {
                    anyhow::bail!("unknown {command} option `{option}`")
                }
                value => {
                    anyhow::ensure!(
                        directory.replace(PathBuf::from(value)).is_none(),
                        "{command} accepts one project directory"
                    );
                }
            }
        }
        let format = OutputFormat::parse(format)
            .with_context(|| format!("invalid {command} format `{format}`"))?;
        Ok(Self {
            directory: directory.unwrap_or_else(|| PathBuf::from(".")),
            locked,
            offline,
            format,
        })
    }
    fn execute(self) -> Result<()> {
        let result = (|| {
            let (_, root) = project::find_project_manifest(&self.directory).ok_or_else(|| {
                willow_compiler::package::CommandError::new(
                    "not_willow_package",
                    "no project.toml found",
                )
            })?;
            willow_compiler::package::fetch_with_options(
                &root,
                willow_compiler::package::FetchOptions {
                    locked: self.locked,
                    offline: self.offline,
                },
            )
        })();
        let graph = result?;
        if self.format == OutputFormat::Human {
            println!("Fetched {} dependency packages", graph.packages.len() - 1);
        } else {
            let mut metadata = graph.metadata();
            metadata.kind = "package.fetch";
            let mut value = serde_json::to_value(&metadata)?;
            value["dependencies"] = serde_json::json!(graph.packages.len() - 1);
            println!("{value}");
        }
        Ok(())
    }
}

/// Whether a command-line argument names a `.wi` source file rather than a
/// project directory. Windows file names are case-insensitive, so `MAIN.WI`
/// names the same file as `main.wi` there.
fn is_source_arg(arg: &str) -> bool {
    arg.ends_with(".wi")
        || (cfg!(windows)
            && arg.len() > 3
            && arg.is_char_boundary(arg.len() - 3)
            && arg[arg.len() - 3..].eq_ignore_ascii_case(".wi"))
}

impl BuildCommand {
    fn parse(args: Args<'_, '_>) -> Result<Self> {
        let mut flags = CompilerFlags::default();
        let mut input = None;
        let mut output = None;
        while let Some(arg) = args.next() {
            if flags.parse(arg, args)? {
                continue;
            }
            match arg.as_str() {
                "-o" => {
                    output = Some(args.next().context("missing value for `-o`")?);
                }
                option if option.starts_with('-') => {
                    anyhow::bail!("unknown build option `{option}`")
                }
                value => {
                    if input.replace(value).is_some() {
                        anyhow::bail!("build accepts only one source file or project directory");
                    }
                }
            }
        }

        let (source, project_dir) = match input {
            Some(value) if is_source_arg(value) => (Some(value.to_owned()), None),
            Some(value) => (None, Some(PathBuf::from(value))),
            None => (None, None),
        };
        let emit_hir = flags.emit_hir;
        let emit_lir = flags.emit_lir;
        anyhow::ensure!(
            !((flags.locked || flags.offline) && source.is_some()),
            "`--locked` requires project mode (also --offline/--frozen)"
        );
        anyhow::ensure!(
            !(emit_hir || emit_lir) || source.is_some(),
            "`--emit-hir`/`--emit-lir` require a `.wi` source file"
        );
        Ok(Self {
            source,
            project_dir,
            output: output.cloned(),
            emit_hir,
            emit_lir,
            options: flags.finish()?,
        })
    }

    fn execute(self) -> Result<()> {
        self.execute_with(&mut willow_compiler::diagnostics::HumanEmitter, true)
    }

    fn execute_with(
        self,
        emitter: &mut dyn willow_compiler::diagnostics::DiagnosticEmitter,
        build: bool,
    ) -> Result<()> {
        if (self.options.locked || self.options.offline) && self.source.is_some() {
            anyhow::bail!("`--locked` requires project mode (also --offline/--frozen)");
        }
        if self.emit_hir || self.emit_lir {
            let Some(source) = self.source.as_deref() else {
                anyhow::bail!("`--emit-hir`/`--emit-lir` require a `.wi` source file");
            };
            if self.emit_hir {
                print!("{}", emit_hir_text(source)?);
            }
            if self.emit_lir {
                print!("{}", emit_lir_text(source)?);
            }
            return Ok(());
        }
        if let Some(source) = self.source {
            let output = self.output.unwrap_or_else(|| stem(&source));
            return execute_compiler(&source, &output, &self.options, None, emitter, build);
        }

        let search_dir = self
            .project_dir
            .unwrap_or(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        selection::execute(
            &search_dir,
            selection::Command::Compile { build },
            emitter,
            |entry, root, manifest, emitter| {
                let output = self.output.as_deref().unwrap_or(&manifest.project.name);
                execute_compiler(
                    entry.to_str().context("entry path is not UTF-8")?,
                    output,
                    &self.options,
                    Some(root),
                    emitter,
                    build,
                )
            },
        )
    }
}

impl RunCommand {
    fn parse(args: Args<'_, '_>) -> Result<Self> {
        let mut flags = CompilerFlags::default();
        let mut source = None;
        let mut compiler_args = (&mut *args).take_while(|arg| *arg != "--");
        while let Some(arg) = compiler_args.next() {
            if flags.parse(arg, &mut compiler_args)? {
                continue;
            }
            if arg.starts_with('-') {
                anyhow::bail!("unknown run option `{arg}`");
            }
            if source.replace(arg.as_str()).is_some() {
                anyhow::bail!("run accepts only one source file or project directory");
            }
        }
        anyhow::ensure!(
            !flags.emit_hir && !flags.emit_lir,
            "run does not accept IR dumps"
        );
        Ok(Self {
            source: source.unwrap_or(".").to_owned(),
            program_args: args.cloned().collect(),
            options: flags.finish()?,
        })
    }

    fn execute(self) -> Result<i32> {
        self.execute_with(&mut willow_compiler::diagnostics::HumanEmitter, false)
    }

    fn execute_with(
        self,
        emitter: &mut dyn willow_compiler::diagnostics::DiagnosticEmitter,
        structured: bool,
    ) -> Result<i32> {
        let temporary = willow_compiler::diagnostics::storage::report(
            RunDirectory::create(),
            emitter,
            &willow_compiler::diagnostics::SourceMap::new(&self.source, ""),
        )?;
        let output = temporary.0.join(if cfg!(windows) {
            "program.exe"
        } else {
            "program"
        });
        let output = output
            .to_str()
            .context("run output path is not UTF-8")?
            .to_owned();
        if is_source_arg(&self.source) {
            anyhow::ensure!(
                !(self.options.locked || self.options.offline),
                "`--locked` requires project mode (also --offline/--frozen)"
            );
            execute_compiler(&self.source, &output, &self.options, None, emitter, true)?;
        } else {
            BuildCommand {
                source: None,
                project_dir: Some(PathBuf::from(&self.source)),
                output: Some(output.clone()),
                emit_hir: false,
                emit_lir: false,
                options: self.options,
            }
            .execute_with(emitter, true)?;
        }
        let mut child = Command::new(&output);
        child.args(&self.program_args);
        // Keep stdout a valid event stream; application output remains visible.
        if structured {
            child.stdout(std::process::Stdio::from(std::io::stderr()));
        }
        let status = child
            .status()
            .with_context(|| format!("failed to run {output}"))?;
        Ok(child_exit_code(status))
    }
}

/// Isolate concurrent runs and clean compiler artifacts after the child exits.
struct RunDirectory(PathBuf);
impl RunDirectory {
    fn create() -> Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        loop {
            let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("willow_run_{}_{sequence}", std::process::id()));
            let builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt;
                // Set permissions at creation, before any compiler artifacts exist.
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(willow_compiler::diagnostics::storage::context(
                        &path,
                        e.into(),
                    ));
                }
            }
        }
    }
}
impl Drop for RunDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl DebugCommand {
    fn parse(args: Args<'_, '_>) -> Result<Self> {
        let mut flags = CompilerFlags::default();
        let mut source = None;
        let mut debugger = None;
        let mut commands = Vec::new();
        let mut batch = false;
        let mut program_args = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--" => {
                    program_args.extend(args.cloned());
                    break;
                }
                "--debugger" => {
                    debugger = Some(debug::Debugger::parse(
                        args.next().context("--debugger requires gdb or lldb")?,
                    )?);
                    continue;
                }
                "--command" => {
                    commands.push(
                        args.next()
                            .context("--command requires a debugger command")?
                            .clone(),
                    );
                    continue;
                }
                "--batch" => {
                    batch = true;
                    continue;
                }
                _ => {}
            }
            if flags.parse(arg, args)? {
                continue;
            }
            if arg.starts_with('-') {
                anyhow::bail!("unknown debug option `{arg}`");
            }
            if !is_source_arg(arg) {
                anyhow::bail!("unexpected debug argument `{arg}`; expected a `.wi` source file");
            }
            if source.replace(arg.as_str()).is_some() {
                anyhow::bail!("debug accepts exactly one source file");
            }
        }
        if flags.locked || flags.offline {
            anyhow::bail!("debug command does not accept --locked/--offline/--frozen");
        }
        if flags.release || flags.debug_info {
            anyhow::bail!("debug command does not accept release-mode options");
        }
        if flags.emit_hir || flags.emit_lir {
            anyhow::bail!("debug command does not accept IR output options");
        }
        Ok(Self {
            source: source.context("no source file specified")?.to_owned(),
            options: flags.finish()?,
            debugger,
            commands,
            batch,
            program_args,
        })
    }

    fn execute(self) -> Result<i32> {
        Ok(child_exit_code(debug::execute(self)?))
    }
}

fn child_exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        if let Some(signal) = status.signal() {
            // Preserve signal failure using the shell exit-code convention.
            return 128 + signal;
        }
    }
    status.code().unwrap_or(0)
}

pub(super) fn run(args: Vec<String>) -> i32 {
    use std::io::Write;
    willow_compiler::compiler_db::owner::semantic::register(semantic_serve);
    if args
        .first()
        .is_some_and(|arg| arg == willow_compiler::compiler_db::owner::COMMAND)
    {
        return match args
            .get(1)
            .context("missing compiler owner directory")
            .and_then(|path| willow_compiler::compiler_db::owner::run(std::path::Path::new(path)))
        {
            Ok(()) => 0,
            Err(_) => 1,
        };
    }
    request::Request::parse(&args)
        .execute()
        .unwrap_or_else(|error| {
            // Display includes causes without exposing anyhow's captured Rust
            // backtrace. Debug reports require a Willow-specific opt-in.
            if willow_abi::environment::Setting::DebugErrors
                .os()
                .is_some_and(|value| value == "1")
            {
                let _ = writeln!(std::io::stderr().lock(), "Error: {error:?}");
            } else {
                let _ = writeln!(std::io::stderr().lock(), "Error: {error:#}");
            }
            1
        })
}

fn human_result(result: Result<i32>) -> Result<i32> {
    if let Err(error) = &result
        && let Some(error) = error.downcast_ref::<willow_compiler::package::CommandError>()
        && matches!(
            error.kind,
            "rust_bridge_compile_error"
                | "rust_bridge_symbol_missing"
                | "rust_bridge_signature_mismatch"
        )
    {
        if let Some(diagnostics) = error.fields.get("diagnostics").and_then(|v| v.as_array()) {
            for diagnostic in diagnostics {
                if let Some(rendered) = diagnostic["message"]["rendered"].as_str() {
                    eprint!("{rendered}");
                }
            }
        }
        if let Some(stderr) = error.fields.get("cargo_stderr").and_then(|v| v.as_str()) {
            eprint!("{stderr}");
        }
    }
    result
}

pub(super) fn write_machine_output(value: &serde_json::Value) -> Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

/// `willow --help`, `willow help [command]` and `willow <command> ... --help`
/// print usage (restricted to that command when it is known). Arguments after
/// `--` belong to the program run by `willow run`.
const RUST_SANDBOX_HELP: &str = "--sandbox-rust requests strict offline build isolation; --sandbox-rust-policy FILE selects a policy. Unsupported backends fail closed. This does not isolate native code when the linked application runs.";

fn help_text(command: Option<&str>) -> String {
    if command == Some("suggest") {
        return format!(
            "{}\n{}",
            suggest::HELP,
            willow_compiler::ai::parallel::SUGGEST_PARALLEL_GUIDANCE
        );
    }
    if command == Some("advanced") {
        return advanced_usage();
    }
    let lines: Vec<_> = command
        .map(|c| format!("  willow {c} "))
        .map(|prefix| {
            detailed_usage()
                .lines()
                .filter(|line| {
                    line.starts_with(&prefix)
                        || line.trim_end() == prefix.trim_end()
                        || (command == Some("effects") && line.starts_with("  effects "))
                })
                .collect()
        })
        .unwrap_or_default();
    if lines.is_empty() {
        usage()
    } else {
        let mut text = format!("Usage:\n{}", lines.join("\n"));
        if matches!(command, Some("build" | "run" | "check" | "rust" | "doctor")) {
            text.push('\n');
            text.push_str(RUST_SANDBOX_HELP);
        }
        if command == Some("parallel") {
            text.push('\n');
            text.push_str(willow_compiler::ai::parallel::PARALLEL_GUIDANCE);
        }
        text
    }
}

fn usage() -> String {
    let lines = detailed_usage()
        .lines()
        .filter(|line| !is_advanced_usage(line))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{lines}\n  willow help advanced\n\nInternal CLI error debugging: set WILLOW_DEBUG_ERRORS=1 and RUST_LIB_BACKTRACE=1 to include Rust backtraces in unhandled error reports. Normal errors omit them regardless of RUST_BACKTRACE or RUST_LIB_BACKTRACE."
    )
}

fn advanced_usage() -> String {
    let lines = detailed_usage()
        .lines()
        .filter(|line| is_advanced_usage(line))
        .collect::<Vec<_>>()
        .join("\n");
    format!("Usage (advanced protocol):\n{lines}")
}

fn is_advanced_usage(line: &str) -> bool {
    line.starts_with("  willow edit ")
        || line.starts_with("  willow query ")
        || line.starts_with("  willow impact <source.wi|project-dir>")
}

fn detailed_usage() -> &'static str {
    "Rust builds: --sandbox-rust uses strict Linux build isolation (bubblewrap, systemd user service, Landlock); --sandbox-rust-policy FILE selects a versioned JSON policy. Unsupported hosts fail with SandboxUnavailable. Prefetch dependencies explicitly. Build isolation does not isolate linked native code when the application runs.\n\nUsage:\n  willow version (aliases: --version, -V)\n  willow overview [PATH] [--depth 0|1] [--format human|json|ndjson] [--max-chars N] [--all] [--kind KIND] [--absolute-paths]\n  willow agent instructions <codex|claude> [--format human|json] [--topic start|navigation|effects|verification|parallel|protocol|all]\n  willow agent sync [--yes]\n  willow init [DIR] [--name NAME]\n  init preserves existing Git repositories and .gitignore files; outside a repository, run git init in DIR to activate ignore rules. Parent repositories need no nested git init.\n  willow doctor [project-dir] [--format human|json|ndjson]\n  willow rust <check|metadata|tree> [project-dir] [--format human|json|ndjson] [--offline|--locked|--frozen] [--cache-dir DIR]\n  willow rust propose [project-dir] --metadata FILE --alias CARGO_ALIAS --select PACKAGE::ITEM[=NAME] (--check-only|--destination DIR) [--offline] [--format json]\n  willow rust discover [project-dir] --provider-toolchain DIR --package ALIAS_OR_ID [--target TRIPLE] [--offline|--locked|--frozen] [--format json]\n  willow rust add NAME@VERSION | NAME --version REQ | NAME --git URL [--rev REV|--tag TAG] | NAME --path DIR [--project-dir DIR] [--format human|json|ndjson]\n  willow rust remove NAME [--project-dir DIR] [--format human|json|ndjson]\n  willow rust update [NAME] [--breaking] [--dry-run] [--project-dir DIR] [--format human|json|ndjson]\n  willow metadata [project-dir] [--format human|json|ndjson]\n  Package commands accept --format human|json|ndjson (default human).\n  willow edit prepare --root DIR --entry main.wi [--project] --requests edits.json [--changes full|diff]\n  willow edit preview --root DIR --transaction ID [--changes full|diff]\n  willow edit <validate|apply|recover> --root DIR --transaction ID\n  willow rename SELECTOR NEW_NAME [--kind KIND] [--module MODULE] [--dry-run [--diff] [--max-chars N]] [--source FILE | --project-dir DIR] [--format human|json|ndjson] [--verbose] [--warnings]\n  rename --dry-run reports files / edits (declarations, references) / collisions / unresolved; add --diff for unified diffs.\n  willow impact <source.wi|project-dir> (--file PATH --byte N | --function ID --revision REV) [--direction callers|callees] [--max-nodes N] [--max-depth N]\n  willow query rust-bridge [SYMBOL] [--project-dir DIR] [--format json]\n  willow query <source.wi|project-dir> --requests queries.json\n  willow refs SELECTOR [--project-dir DIR | --source FILE] [--format human|json|ndjson] [--kind KIND] [--module MODULE] [--all] [--explain] [--show-id] [--absolute-paths] [--max-chars N] [--warnings]\n  willow references SELECTOR [--project-dir DIR | --source FILE] [--format human|json|ndjson] [--kind KIND] [--module MODULE] [--all] [--explain] [--show-id] [--absolute-paths] [--max-chars N] [--warnings]\n  willow symbol SELECTOR [--project-dir DIR | --source FILE] [--format human|json|ndjson] [--kind KIND] [--module MODULE] [--all] [--explain] [--show-id] [--absolute-paths] [--max-chars N] [--warnings]\n  willow type SELECTOR [--project-dir DIR | --source FILE] [--format human|json|ndjson] [--kind KIND] [--module MODULE] [--all] [--explain] [--show-id] [--absolute-paths] [--max-chars N] [--warnings]\n  willow suggest parallel [SELECTOR] [--kind function|method] [--module MODULE] [--source FILE | --project-dir DIR] [--format human|json|ndjson] [--all] [--include-unknown] [--explain] [--prepare ID --revision REV]\n  willow parallel SELECTOR [--source FILE | --project-dir DIR] [--format human|json|ndjson] [--explain] [--all] [--kind KIND] [--module MODULE] [--package PACKAGE] [--absolute-paths] [--show-id]\n  willow effects SELECTOR [--project-dir DIR | --source FILE] [--format human|json|ndjson] [--kind KIND] [--module MODULE] [--all] [--explain] [--show-id] [--absolute-paths] [--max-chars N] [--warnings] [--verbose]\n  effects defaults to present/unknown effects and first witness locations. --explain shows full evidence, bounds and allocating builtin paths. --verbose alone restores the former compact-evidence view plus non-allocating builtins. Both detail modes show absent states, no_panic and unknown causes; --all removes evidence caps (default 50).\n  willow impact SELECTOR [--project-dir DIR | --source FILE] [--format human|json|ndjson] [--kind KIND] [--module MODULE] [--all] [--explain] [--show-id] [--absolute-paths] [--max-chars N] [--warnings]\n  Semantic --max-chars N is opt-in; counts Unicode characters including the final newline. Whole human entries, JSON fields/array elements are retained; omitted counts describe output items. Caps too small for omission metadata fail on stderr with empty stdout.\n  Semantic commands count checker warnings instead of printing them (JSON diagnostics.warnings; one human stderr note); --warnings prints them. Errors are always printed.\n  willow verify-edit --base REV [--root DIR] [--entry FILE] [--project] [--format json|text] [--explain] [--fail-on effect-growth|contract-removal|result-change] [--schema v3|v4] [--protected-base COMMIT] [--approval-evidence FILE --approval-verifier EXTERNAL_EXECUTABLE] [--write-contracts-lock]\n  verify-edit defaults to a short summary; --explain restores full human detail, --format json keeps the structured report. It compares a Git revision with the working tree: effects, contracts, public API and call targets per declaration; exit 0 clean, 1 violation, 2 command failure, 3 incomplete.\n  willow daemon stop [--all]\n  willow check <source.wi|project-dir> [--format human|ndjson]\n  willow build <source.wi|project-dir> [--format human|ndjson] [--protocol-version 1]\n  willow add [alias] --git URL [--version REQ] [--dry-run] [--project-dir DIR]\n  willow add [alias] --path DIR [--dry-run] [--project-dir DIR]\n  willow add URL [--dry-run] [--project-dir DIR]\n  willow remove alias [--dry-run] [--project-dir DIR]\n  willow update [alias] [--breaking] [--dry-run] [--project-dir DIR]\n  willow tidy [--project-dir DIR] [--format human|json|ndjson] (report only)\n  willow outdated [--project-dir DIR] [--format human|json|ndjson] (requires network)\n  willow deps tree [--project-dir DIR]\n  willow deps why <alias|package-name> [--project-dir DIR]\n  willow package verify [PATH] [--format human|json|ndjson]\n  willow build <source.wi|project-dir> [-o <output>] [--locked|--offline|--frozen] [--debug|--release] [--debug-info] [--overflow-checks true|false] [--emit-hir] [--emit-lir] [--runtime-lib <path>]\n  willow run [source.wi|project-dir] [--locked|--offline|--frozen] [--debug|--release] [--debug-info] [--overflow-checks true|false] [--runtime-lib <path>] [-- <args>...]\n  willow fetch [project-dir] [--locked|--offline|--frozen] [--format human|json|ndjson]\n  willow debug <source.wi> [--debugger gdb|lldb] [--batch] [--command COMMAND] [--overflow-checks true|false] [--runtime-lib <path>] [-- <args>...] (interactive native source debugger; run --debug executes without a debugger)"
}

fn stem(path: &str) -> String {
    PathBuf::from(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("a")
        .to_string()
}

/// Forwards diagnostics while counting warnings for the human summary.
struct CountingEmitter<'a> {
    inner: &'a mut dyn willow_compiler::diagnostics::DiagnosticEmitter,
    warnings: usize,
}
impl willow_compiler::diagnostics::DiagnosticEmitter for CountingEmitter<'_> {
    fn emit(
        &mut self,
        diagnostic: &willow_compiler::diagnostics::Diagnostic,
        sources: &dyn willow_compiler::diagnostics::source_map::SourceLookup,
    ) -> std::io::Result<()> {
        if diagnostic.severity == willow_compiler::diagnostics::Severity::Warning {
            self.warnings += 1;
        }
        self.inner.emit(diagnostic, sources)
    }
}

fn execute_compiler(
    src: &str,
    out: &str,
    options: &CompilerOptions,
    root: Option<PathBuf>,
    emitter: &mut dyn willow_compiler::diagnostics::DiagnosticEmitter,
    build: bool,
) -> Result<()> {
    let session = willow_compiler::CompilerSession::new(src, out, options, root.clone());
    let mut project_emitter;
    let emitter: &mut dyn willow_compiler::diagnostics::DiagnosticEmitter =
        if let Some(root) = root.as_deref() {
            project_emitter = willow_compiler::diagnostics::ProjectEmitter {
                root,
                inner: &mut *emitter,
            };
            &mut project_emitter
        } else {
            &mut *emitter
        };
    if build {
        session.run_with_emitter(emitter)
    } else {
        willow_compiler::compiler_db::owner::check(src, out, options, root.clone(), emitter)
    }
}

fn semantic_serve(
    payload: serde_json::Value,
    cache: &mut willow_compiler::SemanticCache,
    output: &mut dyn std::io::Write,
    errors: &mut dyn std::io::Write,
) -> Result<i32> {
    match payload.get("family").and_then(serde_json::Value::as_str) {
        Some("direct") => direct::serve(payload, cache, output, errors),
        Some("overview") => overview::serve(payload, cache, output, errors),
        Some("suggest") => suggest::serve(payload, cache, output, errors),
        _ => anyhow::bail!("unknown semantic request"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_argument_extension_follows_platform_case_rules() {
        for arg in ["main.wi", "dir/main.wi", "x.wi"] {
            assert!(is_source_arg(arg), "{arg}");
        }
        for arg in [".", "project", "main.wil", "main", "wi", "é.w"] {
            assert!(!is_source_arg(arg), "{arg}");
        }
        for arg in ["MAIN.WI", "main.Wi", "dir/x.wI"] {
            assert_eq!(is_source_arg(arg), cfg!(windows), "{arg}");
        }
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn help(args: &[String]) -> Option<String> {
        match request::Request::parse(args) {
            request::Request::Help(text) => Some(text),
            _ => None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn child_exit_code_preserves_normal_exits() {
        use std::os::unix::process::ExitStatusExt;

        for code in [0, 1, 42, 255] {
            assert_eq!(child_exit_code(ExitStatus::from_raw(code << 8)), code);
        }
    }

    #[cfg(unix)]
    #[test]
    fn child_exit_code_reports_signal_deaths() {
        use std::os::unix::process::ExitStatusExt;

        // SIGABRT, SIGKILL, SIGSEGV, SIGTERM, and a core-dumping SIGSEGV.
        for raw in [6, 9, 11, 15, 11 | 0x80] {
            let status = ExitStatus::from_raw(raw);
            assert_eq!(child_exit_code(status), 128 + (raw & 0x7f));
        }
    }

    #[test]
    fn help_is_available_for_every_subcommand() {
        let commands = [
            "daemon", "agent", "init", "metadata", "edit", "query", "impact", "check", "build",
            "add", "remove", "update", "deps", "package", "run", "fetch", "debug", "rust",
            "doctor",
        ];
        for command in commands {
            for request in [
                args(&[command, "--help"]),
                args(&[command, "-h"]),
                args(&["help", command]),
            ] {
                let text = help(&request).unwrap();
                assert!(text.starts_with("Usage:\n"), "{request:?}");
                if matches!(command, "build" | "run" | "check" | "rust" | "doctor") {
                    assert!(text.ends_with(RUST_SANDBOX_HELP));
                }
                assert!(
                    text.lines()
                        .skip(1)
                        .all(|line| line.starts_with(&format!("  willow {command} "))
                            || (matches!(command, "build" | "run" | "check" | "rust" | "doctor")
                                && line == RUST_SANDBOX_HELP)),
                    "{request:?}: {text}"
                );
            }
        }
        assert_eq!(help(&args(&["--help"])).unwrap(), usage());
        assert_eq!(help(&args(&["help"])).unwrap(), usage());
        assert_eq!(
            help(&args(&["query", "main.wi", "--help"])).unwrap(),
            help(&args(&["query", "-h"])).unwrap()
        );
        // Arguments after `--` belong to the program being run.
        assert!(help(&args(&["run", "main.wi", "--", "--help"])).is_none());
        assert!(help(&args(&["build", "main.wi"])).is_none());
    }

    #[test]
    fn top_level_help_keeps_protocol_commands_under_advanced() {
        let top = help(&args(&["--help"])).unwrap();
        assert!(top.contains("willow impact SELECTOR"));
        assert!(top.contains("willow verify-edit --base REV"));
        assert!(top.contains("--verbose alone restores the former compact-evidence view"));
        assert!(top.contains("Both detail modes show absent states, no_panic and unknown causes"));
        let effects = help(&args(&["effects", "--help"])).unwrap();
        assert!(effects.contains("--verbose alone restores the former compact-evidence view"));
        assert!(
            effects.contains("Both detail modes show absent states, no_panic and unknown causes")
        );
        assert!(top.contains("willow help advanced"));
        for hidden in [
            "willow impact <source.wi|project-dir>",
            "willow query <source.wi|project-dir>",
            "willow edit prepare",
            "willow edit preview",
            "willow edit <validate|apply|recover>",
        ] {
            assert!(!top.contains(hidden), "{hidden}: {top}");
        }

        let advanced = help(&args(&["help", "advanced"])).unwrap();
        for visible in [
            "willow impact <source.wi|project-dir>",
            "willow query <source.wi|project-dir>",
            "willow edit prepare",
            "willow edit preview",
            "willow edit <validate|apply|recover>",
        ] {
            assert!(advanced.contains(visible), "{visible}: {advanced}");
        }
        assert!(!advanced.contains("willow impact SELECTOR"));
        assert!(
            help(&args(&["impact", "--help"]))
                .unwrap()
                .contains("--function ID")
        );
        assert!(
            help(&args(&["query", "--help"]))
                .unwrap()
                .contains("--requests")
        );
        assert!(
            help(&args(&["edit", "--help"]))
                .unwrap()
                .contains("willow edit prepare")
        );
    }

    #[test]
    fn typed_cli_parser_covers_twenty_one_perspectives() {
        let cases: &[(&[&str], bool)] = &[
            (&["build", "main.wi"], true),              // 01 source build
            (&["build"], true),                         // 02 current-dir project
            (&["build", "project"], true),              // 03 explicit project dir
            (&["build", "main.wi", "-o", "app"], true), // 04 output
            (&["build", "main.wi", "--debug"], true),   // 05 explicit debug
            (&["build", "main.wi", "--release"], true), // 06 release
            (&["build", "main.wi", "--release", "--debug-info"], true), // 07 release debug info
            (&["build", "main.wi", "--runtime-lib", "rt.a"], true), // 08 runtime path
            (&["build", "main.wi", "--runtime-lib=rt.a"], true), // 09 equals runtime path
            (&["build", "main.wi", "--debug", "--release"], false), // 10 conflicting modes
            (&["build", "main.wi", "-o"], false),       // 11 missing output
            (&["build", "main.wi", "--runtime-lib"], false), // 12 missing runtime
            (&["build", "main.wi", "--wat"], false),    // 13 unknown option
            (&["build", "a.wi", "b.wi"], false),        // 14 duplicate input
            (&["run", "main.wi"], true),                // 15 run source
            (&["run", "main.wi", "--", "x", "--flag"], true), // 16 program args
            (&["run"], true),                           // 17 current-dir project run
            (&["run", "project"], true),                // 18 explicit project run
            (&["debug", "main.wi"], true),              // 19 debug source
            (&["debug", "main.wi", "--release"], false), // 20 invalid debug mode
            (&["main.wi", "-o", "app"], true),          // 21 legacy build
        ];
        for (case, expected) in cases {
            assert_eq!(
                CliCommand::parse(&mut args(case).iter()).is_ok(),
                *expected,
                "case: {case:?}"
            );
        }
    }

    #[test]
    fn package_flags_and_fetch_parser() {
        for name in ["build", "run"] {
            let command = CliCommand::parse(&mut args(&[name, "--frozen"]).iter()).unwrap();
            let options = match command {
                CliCommand::Build(c) => c.options,
                CliCommand::Run(c) => c.options,
                _ => unreachable!(),
            };
            assert!(options.locked && options.offline);
        }
        let CliCommand::Fetch(fetch) =
            CliCommand::parse(&mut args(&["fetch", "dir", "--frozen", "--format=json"]).iter())
                .unwrap()
        else {
            unreachable!()
        };
        assert!(fetch.locked && fetch.offline);
        assert_eq!(fetch.directory, PathBuf::from("dir"));
        assert_eq!(fetch.format, OutputFormat::Json);
        for input in [
            &["fetch", "--format"][..],
            &["fetch", "--format", "xml"],
            &["fetch", "a", "b"],
            &["fetch", "--release"],
            &["debug", "main.wi", "--offline"],
        ] {
            assert!(
                CliCommand::parse(&mut args(input).iter()).is_err(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn verify_parser_rejects_extra_paths_flags_and_formats() {
        for input in [
            &["package", "verify", "a", "b"][..],
            &["package", "verify", "--format"],
            &["package", "verify", "--format=xml"],
            &["package", "verify", "--locked"],
            &["package", "verify", "--offline"],
            &["package", "verify", "--frozen"],
            &["package", "verify", "--release"],
            &["package", "unknown"],
        ] {
            assert!(
                CliCommand::parse(&mut args(input).iter()).is_err(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn run_command_preserves_arguments_after_separator() {
        let command =
            CliCommand::parse(&mut args(&["run", "main.wi", "--", "a", "--release"]).iter())
                .unwrap();
        let CliCommand::Run(command) = command else {
            panic!("expected run command");
        };
        assert_eq!(command.source, "main.wi");
        assert_eq!(command.program_args, ["a", "--release"]);
    }

    #[test]
    fn overflow_checks_cli_modes_overrides_and_errors() {
        for command in ["build", "run", "debug"] {
            for (flags, release, checks) in [
                (vec![], false, None),
                (vec!["--overflow-checks=true"], false, Some(true)),
                (vec!["--overflow-checks", "false"], false, Some(false)),
                (
                    vec!["--overflow-checks=true", "--release"],
                    true,
                    Some(true),
                ),
                (
                    vec!["--release", "--overflow-checks=false"],
                    true,
                    Some(false),
                ),
            ] {
                if command == "debug" && release {
                    continue;
                }
                let mut input = vec![command, "main.wi"];
                input.extend(flags);
                let parsed = CliCommand::parse(&mut args(&input).iter()).unwrap();
                let options = match parsed {
                    CliCommand::Build(c) => c.options,
                    CliCommand::Run(c) => c.options,
                    CliCommand::Debug(c) => c.options,
                    _ => panic!("unexpected command"),
                };
                assert_eq!(options.target.overflow_checks, checks);
                assert_eq!(
                    options.target.build_mode == willow_compiler::BuildMode::Release,
                    release
                );
            }
        }
        for flags in [
            vec!["--overflow-checks"],
            vec!["--overflow-checks="],
            vec!["--overflow-checks=yes"],
            vec!["--overflow-checks", "1"],
        ] {
            let mut input = vec!["build", "main.wi"];
            input.extend(flags);
            let err = CliCommand::parse(&mut args(&input).iter()).err().unwrap();
            assert!(err.to_string().contains("--overflow-checks"), "{err}");
        }
    }

    #[test]
    fn build_command_materializes_release_options() {
        let command = CliCommand::parse(
            &mut args(&[
                "build",
                "main.wi",
                "--release",
                "--debug-info",
                "--runtime-lib=rt.a",
            ])
            .iter(),
        )
        .unwrap();
        let CliCommand::Build(command) = command else {
            panic!("expected build command");
        };
        assert!(command.options.target.emit_debug_info);
        assert_eq!(
            command.options.target.runtime_lib,
            Some(PathBuf::from("rt.a"))
        );
    }
}
