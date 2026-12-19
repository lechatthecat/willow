//! Inject real writer errors without environment switches or production branches.
use super::*;
use crate::diagnostics::{Diagnostic, DiagnosticEmitter, ErrorCode, SourceMap, storage};
use std::{
    cell::Cell,
    io::{self, ErrorKind},
};

thread_local! {
    static FAILURE: Cell<Option<(usize, ErrorKind)>> = const { Cell::new(None) };
}

pub(super) fn before_write() -> io::Result<()> {
    FAILURE.with(|failure| match failure.get() {
        Some((0, kind)) => Err(io::Error::from(kind)),
        _ => Ok(()),
    })
}
pub(super) fn record_written() {
    FAILURE.with(|failure| {
        if let Some((remaining, kind)) = failure.get() {
            failure.set(Some((remaining.saturating_sub(1), kind)));
        }
    });
}
struct Injection;
impl Injection {
    fn after(records: usize, kind: ErrorKind) -> Self {
        FAILURE.with(|failure| failure.set(Some((records, kind))));
        Self
    }
}
impl Drop for Injection {
    fn drop(&mut self) {
        FAILURE.with(|failure| failure.set(None));
    }
}

#[derive(Default)]
struct Capture(Vec<Diagnostic>);
impl DiagnosticEmitter for Capture {
    fn emit(
        &mut self,
        diagnostic: &Diagnostic,
        _: &dyn crate::diagnostics::source_map::SourceLookup,
    ) -> io::Result<()> {
        self.0.push(diagnostic.clone());
        Ok(())
    }
}

#[test]
fn artifact_failure_injected_writer_causes_and_linear_deduplication() {
    for units in [1, 8, 64, 512] {
        let artifacts = UnitArtifacts::new().unwrap();
        let mut diagnostics = storage::ResolverDiagnostics::default();
        for cause in [
            ErrorKind::StorageFull,
            ErrorKind::PermissionDenied,
            ErrorKind::FileTooLarge,
        ] {
            let _injection = Injection::after(0, cause);
            for _ in 0..units {
                let error = artifacts.write(&"unit").unwrap_err();
                let diagnostic = storage::diagnostic(&error).unwrap();
                assert!(
                    diagnostic
                        .message
                        .contains(&artifacts.directory.display().to_string())
                );
                assert!(diagnostic.helps[0].contains("TMPDIR"));
                diagnostics.artifact_error("write unit", &error);
            }
        }
        // O(units * causes) attempted writes, O(causes) retained reports. No
        // failed record may be exposed to a subsequent read as committed data.
        assert!(artifacts.entries.borrow().is_empty());
        assert_eq!(diagnostics.into_vec().len(), 3);
    }
}

#[test]
fn artifact_failure_injected_writer_early_late_and_existing_records() {
    for successful in [0, 1, 8, 64] {
        let artifacts = UnitArtifacts::new().unwrap();
        let _injection = Injection::after(successful, ErrorKind::StorageFull);
        for i in 0..successful {
            assert_eq!(artifacts.write(&i).unwrap(), i);
        }
        let error = artifacts.write(&42).unwrap_err();
        assert_eq!(artifacts.entries.borrow().len(), successful);
        for i in 0..successful {
            assert_eq!(artifacts.read::<usize>(i).unwrap(), i);
        }
        let mut capture = Capture::default();
        let result: Result<()> =
            storage::report(Err(error), &mut capture, &SourceMap::new("main.wi", ""));
        assert!(result.is_err());
        assert_eq!(capture.0.len(), 1);
        assert_eq!(capture.0[0].code, ErrorCode::E0700);
        assert!(!result.unwrap_err().to_string().contains("full"));
    }
}

#[test]
fn artifact_failure_injected_resolver_keeps_source_diagnostics() {
    let symbols = crate::semantic::ids::SymbolInterner::new();
    let _symbols = symbols.enter();
    let root = std::env::temp_dir().join(format!("willow-store-injection-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    for i in 0..16 {
        std::fs::write(
            root.join(format!("unit{i}.wi")),
            "pub fn broken() { let = ; }",
        )
        .unwrap();
    }
    let source = (0..16)
        .map(|i| format!("import unit{i};"))
        .collect::<String>()
        + "fn main() {}";
    let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
    let (program, diagnostics) = crate::parser::Parser::new(tokens).parse();
    assert!(diagnostics.is_empty());
    let artifacts = UnitArtifacts::new().unwrap();
    let _injection = Injection::after(0, ErrorKind::StorageFull);
    let result = crate::module::resolver::resolve_imports_spooled(&program, &root, artifacts);
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|d| d.code == ErrorCode::E0700)
            .count(),
        1
    );
    let files: HashSet<_> = result
        .diagnostics
        .iter()
        .filter(|d| d.code != ErrorCode::E0700)
        .flat_map(|d| d.labels.iter().map(|label| label.span.file_id))
        .collect();
    assert_eq!(files.len(), 16);
    assert!(result.graph.has_syntax_errors);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_failure_compiler_boundary_preserves_diagnostics_in_check_and_build() {
    let root = std::env::temp_dir().join(format!("willow-store-boundary-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("main.wi");
    std::fs::write(&path, "fn main() { let = ; }").unwrap();
    for build in [false, true] {
        for records in [0, 2] {
            let _injection = Injection::after(records, ErrorKind::StorageFull);
            let mut capture = Capture::default();
            let session = crate::driver::CompilerSession::new(
                path.to_str().unwrap(),
                "unused",
                &crate::CompilerOptions::debug(),
                None,
            );
            let result = if build {
                session.run_with_emitter(&mut capture)
            } else {
                session.check_with_emitter(&mut capture)
            };
            assert!(result.is_err());
            assert_eq!(
                capture
                    .0
                    .iter()
                    .filter(|d| d.code == ErrorCode::E0700)
                    .count(),
                1
            );
            assert!(capture.0.iter().any(Diagnostic::is_syntax_error));
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn artifact_failure_copy_flush_names_the_source_pack() {
    let source = UnitArtifacts::new().unwrap();
    let target = UnitArtifacts::new().unwrap();
    let id = source.write(&"x".repeat(100_000)).unwrap();
    {
        let mut pack = source.pack.borrow_mut();
        let pack = pack.as_mut().unwrap();
        pack.writer.flush().unwrap();
        // A buffered flush from the source, rather than the destination's
        // append, is the failing operation in this copy path.
        // The open pack is already unlinked, so fail through another
        // read-only handle in the source directory.
        let read_only = source.directory.join("read-only");
        File::create(&read_only).unwrap();
        pack.writer = BufWriter::new(File::open(read_only).unwrap());
        pack.writer.write_all(b"pending").unwrap();
        pack.written += 7;
    }
    let error = target.copy_record(&source, id).unwrap_err();
    let diagnostic = storage::diagnostic(&error).unwrap();
    assert!(
        diagnostic
            .message
            .contains(&source.directory.display().to_string())
    );
    assert!(
        !diagnostic
            .message
            .contains(&target.directory.display().to_string())
    );
    assert!(target.entries.borrow().is_empty());
}
