//! Structured diagnostics for the compiler's session-private scratch files.
use std::path::{Path, PathBuf};

use super::{Diagnostic, DiagnosticEmitter, ErrorCode, Severity, source_map::SourceLookup};

#[derive(Debug, thiserror::Error)]
#[error("cannot access compiler artifact storage at {path}: {cause}", path = directory.display())]
struct StorageError {
    directory: PathBuf,
    cause: String,
}

/// Attach the scratch directory at the I/O boundary, only on failure. Keep an
/// existing storage cause when copying between packs so the failing path wins.
pub fn context(directory: &Path, error: anyhow::Error) -> anyhow::Error {
    if error.is::<StorageError>() {
        error
    } else {
        StorageError {
            directory: directory.to_owned(),
            cause: error.root_cause().to_string(),
        }
        .into()
    }
}

pub(crate) fn diagnostic(error: &anyhow::Error) -> Option<Diagnostic> {
    error.downcast_ref::<StorageError>().map(|error| {
        Diagnostic::new(Severity::Error, ErrorCode::E0700, error.to_string())
            .with_help("set TMPDIR to a writable directory with enough space to relocate compiler temporary files (on Windows, set TMP/TEMP)")
    })
}

/// Turn propagated storage errors into the same diagnostic used by the resolver.
/// The returned summary deliberately does not print the cause a second time.
pub fn report<T>(
    result: anyhow::Result<T>,
    emitter: &mut dyn DiagnosticEmitter,
    sources: &dyn SourceLookup,
) -> anyhow::Result<T> {
    result.map_err(|error| {
        if let Some(diagnostic) = diagnostic(&error) {
            match emitter.emit(&diagnostic, sources) {
                Ok(()) => anyhow::anyhow!("aborting due to compiler artifact storage failure"),
                Err(error) => error.into(),
            }
        } else {
            error
        }
    })
}

/// Only failures enter the cause index. Ordinary source diagnostics retain
/// their order and multiplicity; repeated storage failures allocate no report.
#[derive(Default)]
pub(crate) struct ResolverDiagnostics {
    diagnostics: Vec<Diagnostic>,
    causes: std::collections::HashSet<String>,
}
impl ResolverDiagnostics {
    pub(crate) fn push(&mut self, diagnostic: Diagnostic) {
        self.diagnostics.push(diagnostic);
    }
    pub(crate) fn extend(&mut self, diagnostics: impl IntoIterator<Item = Diagnostic>) {
        self.diagnostics.extend(diagnostics);
    }
    pub(crate) fn artifact_error(&mut self, operation: &str, error: &anyhow::Error) {
        let cause = error
            .downcast_ref::<StorageError>()
            .map(|error| error.cause.clone())
            .unwrap_or_else(|| error.root_cause().to_string());
        if self.causes.insert(cause) {
            self.push(diagnostic(error).unwrap_or_else(|| {
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0700,
                    format!("{operation}: {error:#}"),
                )
            }));
        }
    }
    pub(crate) fn into_vec(self) -> Vec<Diagnostic> {
        self.diagnostics
    }
}
