//! The project entry is selected before the compiler constructs a cache key.
//! Revisit selection when that input changes during a speculative check.
use super::{PathBuf, Result, project};
use std::path::Path;
use willow_compiler::diagnostics::{Diagnostic, DiagnosticEmitter, source_map::SourceLookup};

#[derive(Clone, Copy)]
pub(super) enum Command {
    Compile { build: bool },
    Query { effects: bool },
}

pub(super) fn execute<T>(
    directory: &Path,
    command: Command,
    emitter: &mut dyn DiagnosticEmitter,
    mut run: impl FnMut(
        &Path,
        PathBuf,
        &project::ProjectManifest,
        &mut dyn DiagnosticEmitter,
    ) -> Result<T>,
) -> Result<T> {
    for _ in 0..2 {
        let (path, root) =
            project::find_project_manifest(directory).ok_or_else(|| match command {
                Command::Compile { .. } => anyhow::anyhow!(
                    "no source file or project.toml found (searched from {})",
                    directory.display()
                ),
                Command::Query { .. } => {
                    anyhow::anyhow!("no project.toml found; use --source for a standalone file")
                }
            })?;
        let (manifest, text) = project::ProjectManifest::load_with_source(&path)?;
        let entry = manifest.entry_point(&root);
        let project = &manifest.project;
        if let Command::Compile { build } = command {
            anyhow::ensure!(
                entry.exists(),
                "entry point not found: {} (declared in {})",
                entry.display(),
                path.display()
            );
            if build {
                eprintln!("building project '{}' v{}", project.name, project.version);
            }
        }
        // Never retry a mutating command.
        if matches!(
            command,
            Command::Compile { build: true } | Command::Query { effects: false }
        ) {
            return run(&entry, root, &manifest, emitter);
        }
        let canonical = entry.canonicalize().ok();
        let mut output = Selected {
            inner: emitter,
            accepted: None,
            validate: || {
                if project::find_project_manifest(directory).is_none_or(|(now, _)| now != path)
                    || !project::ProjectManifest::source_matches(&path, &text)
                    || entry.canonicalize().ok() != canonical
                {
                    return false;
                }
                if let Command::Compile { .. } = command {
                    eprintln!("checking project '{}' v{}", project.name, project.version);
                }
                true
            },
        };
        let result = run(&entry, root, &manifest, &mut output);
        if output.current() {
            return result;
        }
    }
    anyhow::bail!("project selection changed during checking")
}

// The compiler already buffers speculative diagnostics. Gate the first visible
// output (including a diagnostic-free return) without copying its source maps.
struct Selected<'a, F> {
    inner: &'a mut dyn DiagnosticEmitter,
    accepted: Option<bool>,
    validate: F,
}

impl<F: FnMut() -> bool> Selected<'_, F> {
    fn current(&mut self) -> bool {
        *self.accepted.get_or_insert_with(&mut self.validate)
    }
}

impl<F: FnMut() -> bool> DiagnosticEmitter for Selected<'_, F> {
    fn emit(&mut self, diagnostic: &Diagnostic, sources: &dyn SourceLookup) -> std::io::Result<()> {
        if self.current() {
            self.inner.emit(diagnostic, sources)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use willow_compiler::diagnostics::{ErrorCode, Severity, SourceMap};

    struct RejectStale;
    impl DiagnosticEmitter for RejectStale {
        fn emit(&mut self, _: &Diagnostic, _: &dyn SourceLookup) -> std::io::Result<()> {
            panic!("released diagnostic from a discarded selection")
        }
    }

    #[test]
    fn project_selection_retries_before_first_diagnostic_or_success() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("willow-entry-selection-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let manifest = root.join("project.toml");
        let select = |name: &str| {
            std::fs::write(
                &manifest,
                format!("[project]\nname='fixture'\nversion='0.1.0'\nentry='{name}'\n"),
            )
        };
        for name in ["first.wi", "last.wi"] {
            std::fs::write(root.join(name), "fn main(){}")?;
        }
        for command in [
            Command::Compile { build: false },
            Command::Query { effects: true },
        ] {
            select("first.wi")?;
            let result = execute(&root, command, &mut RejectStale, |entry, _, _, output| {
                if entry.ends_with("first.wi") {
                    select("last.wi")?;
                    if matches!(command, Command::Compile { .. }) {
                        output.emit(
                            &Diagnostic::new(Severity::Error, ErrorCode::E0001, "obsolete"),
                            &SourceMap::new("first.wi", ""),
                        )?;
                    }
                }
                Ok(entry.to_owned())
            })?;
            assert!(result.ends_with("last.wi"));
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
