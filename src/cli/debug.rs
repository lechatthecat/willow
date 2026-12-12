//! Keep native process control in established debuggers. The compiler owns
//! DWARF; this command owns artifact lifetime, source-map entry selection and
//! debugger invocation, never a shell command line.
use super::{DebugCommand, RunDirectory};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::{Command, ExitStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Debugger {
    Gdb,
    Lldb,
}

impl Debugger {
    pub(super) fn parse(value: &str) -> Result<Self> {
        match value {
            "gdb" => Ok(Self::Gdb),
            "lldb" => Ok(Self::Lldb),
            _ => bail!("unknown debugger `{value}`; expected gdb or lldb"),
        }
    }

    fn program(self) -> &'static str {
        match self {
            Self::Gdb => "gdb",
            Self::Lldb => "lldb",
        }
    }

    fn discover() -> Result<Self> {
        let choices = if cfg!(target_os = "macos") {
            [Self::Lldb, Self::Gdb]
        } else {
            [Self::Gdb, Self::Lldb]
        };
        for debugger in choices {
            if Command::new(debugger.program())
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
            {
                return Ok(debugger);
            }
        }
        bail!(
            "no native debugger found; install GDB or LLDB, or select one with --debugger gdb|lldb"
        )
    }

    fn command(self, executable: &Path, script: &Path, batch: bool, args: &[String]) -> Command {
        let mut command = Command::new(self.program());
        match self {
            Self::Gdb => {
                command.args([
                    "--nx",
                    "--quiet",
                    "-iex",
                    "set auto-load off",
                    "-iex",
                    "set debuginfod enabled off",
                ]);
                if batch {
                    command.arg("--batch");
                }
                command.arg("--command").arg(script);
                command.arg("--args").arg(executable).args(args);
            }
            Self::Lldb => {
                command.arg("--no-lldbinit");
                if batch {
                    command.arg("--batch");
                }
                command.arg("--source").arg(script);
                command.arg("--").arg(executable).args(args);
            }
        }
        command
    }

    fn script(self, entry: &Entry, commands: &[String]) -> Result<String> {
        let file = quote(&entry.file)?;
        let mut script = match self {
            Self::Gdb => {
                let location = if entry.has_statement {
                    format!("{file}:{}", entry.line)
                } else {
                    "willow_user_main".into()
                };
                format!(
                    "set pagination off\nskip -rfu ^willow_runtime::\nskip -rfu ^willow_continuations::\nalias locals = info locals\ntbreak {location}\nrun\n"
                )
            }
            Self::Lldb => {
                let location = if entry.has_statement {
                    format!("--file {file} --line {}", entry.line)
                } else {
                    "--name willow_user_main".into()
                };
                format!(
                    "settings set target.process.thread.step-avoid-regexp \"^(willow_runtime|willow_continuations)::\"\ncommand alias locals frame variable\nbreakpoint set {location} --one-shot true\nrun\n"
                )
            }
        };
        // One command file aborts on a startup error. Separate -ex options
        // would let a later successful command mask a failed launch in batch mode.
        for text in commands {
            script.push_str(text);
            script.push('\n');
        }
        Ok(script)
    }
}

/// These are debugger-language strings, not shell arguments. Reject line
/// terminators instead of permitting source filenames to inject commands.
fn quote(value: &str) -> Result<String> {
    if value.contains(['\n', '\r', '\0']) {
        bail!("debugger paths cannot contain line breaks or NUL bytes");
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    file: String,
    line: usize,
    has_statement: bool,
}

/// Read only the entry unit: imported modules are separated by `---`.
/// Select the first executable statement rather than the function declaration.
fn entry(source_map: &str) -> Result<Entry> {
    let mut lines = source_map.lines();
    if lines.next() != Some("willow_debug_source_map_v1") {
        bail!("unsupported or missing debug source map header");
    }
    let file = lines
        .next()
        .and_then(|line| line.strip_prefix("file="))
        .context("debug source map has no entry file")?;
    let mut main = false;
    let mut declaration = None;
    for line in lines.take_while(|line| *line != "---") {
        if line.starts_with("function ") {
            main = line.split_whitespace().any(|field| field == "name=main");
            if main {
                declaration = line_number(line);
            }
        }
        if main && line.trim_start().starts_with("statement ") {
            return Ok(Entry {
                file: file.into(),
                line: line_number(line).context("invalid entry statement line in source map")?,
                has_statement: true,
            });
        }
    }
    Ok(Entry {
        file: file.into(),
        line: declaration.context("debug source map has no main function")?,
        has_statement: false,
    })
}

fn line_number(text: &str) -> Option<usize> {
    text.split_whitespace()
        .find_map(|word| word.strip_prefix("line="))?
        .parse()
        .ok()
        .filter(|line| *line > 0)
}

pub(super) fn execute(options: DebugCommand) -> Result<ExitStatus> {
    let debugger = match options.debugger {
        Some(debugger) => debugger,
        None => Debugger::discover()?,
    };
    let directory = RunDirectory::create()?;
    let executable = directory
        .0
        .join(if cfg!(windows) { "debug.exe" } else { "debug" });
    let output = executable
        .to_str()
        .context("debug output path is not UTF-8")?;
    // Canonical source paths keep the line table and sidecar valid after the
    // debugger changes its working directory or encounters imported modules.
    let source = std::fs::canonicalize(&options.source)
        .with_context(|| format!("cannot read {}", options.source))?;
    let source = source.to_str().context("debug source path is not UTF-8")?;
    quote(source)?;
    willow_compiler::compile(source, output, &options.options, None)?;
    let source_map = std::fs::read_to_string(format!("{output}.wsmap"))
        .context("cannot read debug build source map")?;
    let entry = entry(&source_map)?;
    let script = directory.0.join("debugger-commands");
    std::fs::write(&script, debugger.script(&entry, &options.commands)?)?;
    eprintln!(
        "{}: stopping at {}:{}",
        debugger.program(),
        entry.file,
        entry.line
    );
    eprintln!(
        "Commands: break, step, next, continue, backtrace, locals, print <variable>; quit to exit."
    );
    debugger
        .command(&executable, &script, options.batch, &options.program_args)
        .status()
        .with_context(|| {
            format!(
                "failed to launch {}; install it and ensure it is on PATH",
                debugger.program()
            )
        })
    // RunDirectory drops here, including on launch/compile errors.
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "Unit test fixtures require valid debugger commands and source maps"
)]
mod tests {
    use super::*;

    const MAP: &str = "willow_debug_source_map_v1\nfile=/tmp/a space.wi\ntotal_lines=8\nfunction name=main line=2 col=1\n  statement kind=let line=3 col=3\n";

    #[test]
    fn selects_first_statement() {
        assert_eq!(entry(MAP).unwrap().line, 3);
    }
    #[test]
    fn preserves_file_spaces() {
        assert_eq!(entry(MAP).unwrap().file, "/tmp/a space.wi");
    }
    #[test]
    fn falls_back_for_empty_main() {
        assert_eq!(
            entry(MAP.split("  statement").next().unwrap())
                .unwrap()
                .line,
            2
        );
    }
    #[test]
    fn rejects_unknown_version() {
        assert!(entry(&MAP.replace("map_v1", "map_v2")).is_err());
    }
    #[test]
    fn rejects_missing_file() {
        assert!(entry("willow_debug_source_map_v1\n").is_err());
    }
    #[test]
    fn rejects_missing_main() {
        assert!(entry(&MAP.replace("name=main", "name=other")).is_err());
    }
    #[test]
    fn rejects_zero_line() {
        assert!(entry(&MAP.replace("line=3", "line=0")).is_err());
    }
    #[test]
    fn rejects_invalid_line() {
        assert!(entry(&MAP.replace("line=3", "line=no")).is_err());
    }
    #[test]
    fn ignores_module_main() {
        assert!(entry(&format!("willow_debug_source_map_v1\nfile=x\n---\n{MAP}")).is_err());
    }
    #[test]
    fn rejects_unknown_debugger() {
        assert!(Debugger::parse("sh").is_err());
    }
    #[test]
    fn accepts_native_debuggers() {
        assert_eq!(Debugger::parse("gdb").unwrap(), Debugger::Gdb);
        assert_eq!(Debugger::parse("lldb").unwrap(), Debugger::Lldb);
    }
    #[test]
    fn escapes_debugger_path() {
        assert_eq!(quote("a\\b\"c").unwrap(), "\"a\\\\b\\\"c\"");
    }
    #[test]
    fn rejects_path_injection() {
        for path in ["a\nb", "a\rb", "a\0b"] {
            assert!(quote(path).is_err());
        }
    }
    fn argv(debugger: Debugger, batch: bool) -> Vec<String> {
        debugger
            .command(
                Path::new("/tmp/bin space"),
                Path::new("/tmp/debugger-commands"),
                batch,
                &["a b".into(), "--flag".into()],
            )
            .get_args()
            .map(|arg| arg.to_string_lossy().into())
            .collect()
    }
    #[test]
    fn gdb_disables_init_and_auto_loading() {
        let args = argv(Debugger::Gdb, false);
        assert!(args.contains(&"--nx".into()));
        assert!(args.contains(&"set auto-load off".into()));
    }
    #[test]
    fn lldb_disables_init() {
        assert!(argv(Debugger::Lldb, false).contains(&"--no-lldbinit".into()));
    }
    #[test]
    fn batch_is_explicit() {
        for debugger in [Debugger::Gdb, Debugger::Lldb] {
            assert!(argv(debugger, true).contains(&"--batch".into()));
            assert!(!argv(debugger, false).contains(&"--batch".into()));
        }
    }
    #[test]
    fn program_args_are_separate() {
        for debugger in [Debugger::Gdb, Debugger::Lldb] {
            assert!(argv(debugger, false).ends_with(&[
                "/tmp/bin space".into(),
                "a b".into(),
                "--flag".into()
            ]));
        }
    }
    #[test]
    fn gdb_uses_source_map_location() {
        assert!(
            Debugger::Gdb
                .script(&entry(MAP).unwrap(), &[])
                .unwrap()
                .contains("tbreak \"/tmp/a space.wi\":3")
        );
    }
    #[test]
    fn lldb_uses_source_map_location() {
        assert!(
            Debugger::Lldb
                .script(&entry(MAP).unwrap(), &[])
                .unwrap()
                .contains("breakpoint set --file \"/tmp/a space.wi\" --line 3 --one-shot true")
        );
    }
    #[test]
    fn user_command_after_run() {
        for debugger in [Debugger::Gdb, Debugger::Lldb] {
            let script = debugger
                .script(&entry(MAP).unwrap(), &["print n".into()])
                .unwrap();
            let args: Vec<_> = script.lines().collect();
            assert!(
                args.iter().position(|x| *x == "run") < args.iter().position(|x| *x == "print n")
            );
        }
    }

    #[test]
    fn empty_entry_uses_native_symbol_instead_of_nonexistent_line() {
        let entry =
            entry("willow_debug_source_map_v1\nfile=empty.wi\nfunction name=main line=1 col=1\n")
                .unwrap();
        for debugger in [Debugger::Gdb, Debugger::Lldb] {
            assert!(
                debugger
                    .script(&entry, &[])
                    .unwrap()
                    .contains("willow_user_main")
            );
        }
    }

    #[test]
    fn parses_debugger_commands_batch_and_program_arguments() {
        let args = [
            "main.wi",
            "--debugger",
            "lldb",
            "--batch",
            "--command",
            "next",
            "--command",
            "locals",
            "--",
            "a b",
            "--release",
        ]
        .map(str::to_string);
        let command = DebugCommand::parse(&mut args.iter()).unwrap();
        assert_eq!(command.debugger, Some(Debugger::Lldb));
        assert!(command.batch);
        assert_eq!(command.commands, ["next", "locals"]);
        assert_eq!(command.program_args, ["a b", "--release"]);
    }

    #[test]
    fn rejects_incomplete_or_incompatible_debug_options() {
        for args in [
            vec!["main.wi", "--debugger"],
            vec!["main.wi", "--command"],
            vec!["main.wi", "--emit-lir"],
            vec!["main.wi", "--emit-hir"],
            vec!["main.wi", "--debugger", "sh"],
            vec!["--batch"],
        ] {
            assert!(
                DebugCommand::parse(
                    &mut args
                        .iter()
                        .map(|s| s.to_string())
                        .collect::<Vec<_>>()
                        .iter()
                )
                .is_err(),
                "{args:?}"
            );
        }
    }
}
