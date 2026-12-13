//! Versioned command adapter. Semantic work belongs to willow_compiler.
use super::CliCommand;
use serde_json::{Value, json};
use std::io::{self, Write};
use willow_compiler::diagnostics::{
    Diagnostic, DiagnosticEmitter, FileId, Severity, source_map::SourceLookup,
};

pub(super) const CHECK_COMMAND: &str = "willow check . --format ndjson --protocol-version 1";
pub(super) const BUILD_COMMAND: &str = "willow build . --format ndjson --protocol-version 1";

pub(super) struct EventWriter<W> {
    writer: W,
    stream_id: String,
    seq: u64,
    errors: usize,
    failed: bool,
    /// Diagnostics of the current batch, held until the next other event so
    /// roots can be written before the cascades they cause.
    pending: Vec<Pending>,
}

struct Pending {
    code: &'static str,
    identity: Option<willow_compiler::diagnostics::diagnostic::DiagnosticCause>,
    cause: Option<willow_compiler::diagnostics::diagnostic::DiagnosticCause>,
    error: bool,
    syntax: bool,
    /// File containing this diagnostic.
    file: Option<FileId>,
    data: Value,
}

/// For each diagnostic, the index of the root it cascades from.
/// Recovery after a lexing/parsing error can yield later errors in that file.
/// Semantic cascades require explicit provenance: shared codes and co-located
/// labels do not establish causality. Warnings are never cascades.
fn causes(pending: &[Pending]) -> Vec<Option<usize>> {
    let identities: std::collections::HashMap<_, _> = pending
        .iter()
        .enumerate()
        .filter(|(_, item)| item.error && item.cause.is_none())
        .filter_map(|(i, item)| item.identity.map(|key| (key, i)))
        .collect();
    let mut syntax_roots = std::collections::HashMap::new();
    let mut causes = Vec::with_capacity(pending.len());
    for (index, item) in pending.iter().enumerate() {
        let file = item.file;
        let cause = if !item.error {
            None
        } else if let Some(root) = item.cause.and_then(|cause| identities.get(&cause)).copied() {
            Some(root)
        } else if let Some(&root) = syntax_roots.get(&file) {
            Some(root)
        } else if item.syntax {
            syntax_roots.insert(file, index);
            None
        } else {
            None
        };
        causes.push(cause);
    }
    let direct = causes.clone();
    for cause in causes.iter_mut().flatten() {
        if let Some(root) = direct[*cause] {
            *cause = root;
        }
    }
    causes
}

impl<W: Write> EventWriter<W> {
    fn new(writer: W) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            writer,
            stream_id: format!(
                "{}-{nanos}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
            seq: 0,
            errors: 0,
            failed: false,
            pending: Vec::new(),
        }
    }

    pub(super) fn event(&mut self, event: &str, code: &str, data: Value) -> io::Result<()> {
        self.flush_diagnostics()?;
        self.write(event, code, data)
    }

    /// Writes buffered diagnostics, roots first, marking each cascade with the
    /// `seq` of its root.
    pub(super) fn flush_diagnostics(&mut self) -> io::Result<()> {
        let pending = std::mem::take(&mut self.pending);
        let causes = causes(&pending);
        let mut seqs = vec![None; pending.len()];
        let (roots, cascades): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .enumerate()
            .partition(|(index, _)| causes[*index].is_none());
        for (index, mut item) in roots.into_iter().chain(cascades) {
            let root = causes[index].and_then(|root| seqs[root]);
            item.data["cascade"] = json!(root.is_some());
            item.data["root_cause"] = json!(root);
            seqs[index] = Some(self.seq);
            self.write("diagnostic", item.code, item.data)?;
        }
        Ok(())
    }

    fn write(&mut self, event: &str, code: &str, data: Value) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "event stream previously failed",
            ));
        }
        self.failed = true;
        {
            let mut envelope = json!({
                "schema_version": 1, "stream_id": self.stream_id, "seq": self.seq,
                "event": event, "code": code, "data": null
            });
            envelope["data"] = data;
            serde_json::to_writer(&mut self.writer, &envelope)?;
        }
        self.writer.write_all(b"\n")?;
        self.writer.flush()?;
        self.failed = false;
        self.seq += 1;
        Ok(())
    }
}

impl<W: Write> DiagnosticEmitter for EventWriter<W> {
    fn emit(&mut self, diagnostic: &Diagnostic, sources: &dyn SourceLookup) -> io::Result<()> {
        let labels: Vec<_> = diagnostic
            .labels
            .iter()
            .map(|label| {
                json!({
                    "span": label.span, "kind": label.kind, "message": label.message,
                    "path": sources.display_path(label.span.file_id)
                })
            })
            .collect();
        let fixes: Vec<_> = diagnostic
            .fix_suggestions
            .iter()
            .map(|fix| {
                json!({
                    "span": fix.span, "replacement": fix.replacement, "message": fix.message,
                    "path": sources.display_path(fix.span.file_id)
                })
            })
            .collect();
        self.pending.push(Pending {
            code: diagnostic.code.as_str(),
            identity: diagnostic.primary_span().map(|span| {
                willow_compiler::diagnostics::diagnostic::DiagnosticCause {
                    code: diagnostic.code,
                    span,
                }
            }),
            cause: diagnostic.cause,
            error: diagnostic.severity == Severity::Error,
            syntax: diagnostic.is_syntax_error(),
            file: diagnostic.labels.first().map(|label| label.span.file_id),
            data: json!({
                "severity": diagnostic.severity.as_str(), "message": diagnostic.message,
                "labels": labels, "notes": diagnostic.notes, "helps": diagnostic.helps,
                "fix_suggestions": fixes
            }),
        });
        self.errors += usize::from(diagnostic.severity == Severity::Error);
        Ok(())
    }
}

pub(super) enum ArgumentError {
    Invalid(anyhow::Error),
    Version(String),
}

pub(super) fn run(parsed: Result<CliCommand, ArgumentError>) -> anyhow::Result<i32> {
    let mut events = EventWriter::new(io::stdout().lock());
    events.event(
        "request.started",
        "WT0001",
        json!({"compiler_version": env!("CARGO_PKG_VERSION")}),
    )?;
    let mut location = None;
    let (code, exit_code, message) = match parsed {
        Err(ArgumentError::Invalid(error)) => ("WT1001", 2, error.to_string()),
        Err(ArgumentError::Version(version)) => (
            "WT1002",
            2,
            format!("unsupported protocol version {version}"),
        ),
        Ok(CliCommand::Edit(command)) => match command.execute(&mut events) {
            Ok(value) => {
                events.event("analysis.result", "WT0010", value)?;
                ("WT0000", 0, String::new())
            }
            Err(error) => {
                location = error
                    .downcast_ref::<willow_compiler::ai::edit::Rejection>()
                    .map(|rejection| rejection.location.clone());
                ("WT2002", 1, format!("{error:#}"))
            }
        },
        Ok(CliCommand::Analysis(command)) => match command.execute(&mut events) {
            Ok(value) => {
                let failed = value.get("success") == Some(&Value::Bool(false));
                events.event("analysis.result", "WT0010", value)?;
                if failed {
                    (
                        "WT2002",
                        1,
                        "analysis operation failed; see result reasons".into(),
                    )
                } else {
                    ("WT0000", 0, String::new())
                }
            }
            Err(error) => (
                if events.errors > 0 {
                    "WT2001"
                } else {
                    "WT2002"
                },
                1,
                format!("{error:#}"),
            ),
        },
        Ok(CliCommand::Run(command)) => match command.execute_with(&mut events, true) {
            Ok(code) => (
                if code == 0 { "WT0000" } else { "WT2002" },
                code,
                String::new(),
            ),
            Err(error) => (
                if events.errors > 0 {
                    "WT2001"
                } else {
                    "WT2002"
                },
                1,
                format!("{error:#}"),
            ),
        },
        Ok(command) => {
            let operation = match command {
                CliCommand::Check(command) => Some((command, false)),
                CliCommand::Build(command) if !command.emit_hir && !command.emit_lir => {
                    Some((command, true))
                }
                _ => None,
            };
            match operation {
                None => (
                    "WT1001",
                    2,
                    "ndjson supports check/build/run without IR dumps".into(),
                ),
                Some((command, build)) => match command.execute_with(&mut events, build) {
                    Ok(()) => ("WT0000", 0, String::new()),
                    Err(error) => (
                        if events.errors > 0 {
                            "WT2001"
                        } else {
                            "WT2002"
                        },
                        1,
                        format!("{error:#}"),
                    ),
                },
            }
        }
    };
    let mut data = json!({"status": if exit_code == 0 { "ok" } else { "error" }, "exit_code": exit_code, "message": message});
    if let Some(location) = location {
        data["location"] = serde_json::to_value(location)?;
    }
    events.event("request.finished", code, data)?;
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use willow_compiler::diagnostics::{ErrorCode, FileId, FixSuggestion, Label, SourceMap, Span};

    #[derive(Default)]
    struct CountWriter {
        bytes: usize,
        writes: usize,
        flushes: usize,
    }
    impl Write for CountWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes += bytes.len();
            self.writes += 1;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }
    struct CountSources {
        source: SourceMap,
        lookups: Cell<usize>,
    }
    impl SourceLookup for CountSources {
        fn get(&self, id: FileId) -> Option<&SourceMap> {
            self.lookups.set(self.lookups.get() + 1);
            (id == self.source.file_id).then_some(&self.source)
        }
    }

    #[test]
    fn project_diagnostics_rebase_labels_and_fix_paths() {
        use willow_compiler::diagnostics::ProjectEmitter;
        let root = std::env::temp_dir().join("willow-project-fix-paths");
        let source = SourceMap::new(root.join("main.wi").to_str().unwrap(), "x");
        let span = Span::new(0, 1, 1, 1);
        let diagnostic = Diagnostic::new(Severity::Error, ErrorCode::E0001, "bad")
            .with_label(Label::primary(span, "bad"))
            .with_fix(FixSuggestion::new(span, "y", "fix"));
        let mut writer = EventWriter::new(Vec::new());
        ProjectEmitter {
            root: &root,
            inner: &mut writer,
        }
        .emit(&diagnostic, &source)
        .unwrap();
        writer.flush_diagnostics().unwrap();
        let event: Value = serde_json::from_slice(&writer.writer).unwrap();
        assert_eq!(event["data"]["labels"][0]["path"], "main.wi");
        assert_eq!(event["data"]["fix_suggestions"][0]["path"], "main.wi");
    }

    #[test]
    fn protocol_scaling_counts_labels_fixes_and_events_once() {
        for n in [16, 64, 256, 1024] {
            let sources = CountSources {
                source: SourceMap::new("x.wi", "x"),
                lookups: Cell::new(0),
            };
            let span = Span::new(0, 1, 1, 1);
            let mut diagnostic = Diagnostic::new(Severity::Error, ErrorCode::E0001, "bad");
            diagnostic.labels = vec![Label::primary(span, "bad"); n];
            diagnostic.fix_suggestions = vec![FixSuggestion::new(span, "y", "fix"); n];
            let mut writer = EventWriter::new(CountWriter::default());
            writer.stream_id = "test".into();
            writer.emit(&diagnostic, &sources).unwrap();
            writer.flush_diagnostics().unwrap();
            assert_eq!(sources.lookups.get(), 2 * n);
            assert_eq!(writer.writer.flushes, 1);
            println!(
                "labels={n} fixes={n} lookups={} writes={} bytes={}",
                sources.lookups.get(),
                writer.writer.writes,
                writer.writer.bytes
            );
            let mut events = EventWriter::new(CountWriter::default());
            for _ in 0..n {
                events.event("event", "WT0001", json!({})).unwrap();
            }
            assert_eq!(events.seq, n as u64);
            assert_eq!(events.writer.flushes, n);
            println!(
                "events={n} flushes={} writes={}",
                events.writer.flushes, events.writer.writes
            );
        }
    }

    struct FailAfter {
        remaining: usize,
        flush_fails: bool,
    }
    impl Write for FailAfter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let n = bytes.len().min(self.remaining);
            self.remaining -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.flush_fails {
                Err(io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn partial_writes_and_flush_failures_poison_the_stream() {
        let mut good = EventWriter::new(Vec::new());
        good.stream_id = "test".into();
        good.event(
            "event",
            "WT0001",
            json!({"message": "quote \" newline\n日本語"}),
        )
        .unwrap();
        let parsed: Value = serde_json::from_slice(&good.writer).unwrap();
        assert_eq!(parsed["data"]["message"], "quote \" newline\n日本語");
        assert_eq!(good.writer.iter().filter(|&&b| b == b'\n').count(), 1);
        for bytes in 0..good.writer.len() {
            let mut writer = EventWriter::new(FailAfter {
                remaining: bytes,
                flush_fails: false,
            });
            writer.stream_id = "test".into();
            assert!(
                writer
                    .event("event", "WT0001", parsed["data"].clone())
                    .is_err()
            );
            assert_eq!(writer.seq, 0);
            writer.writer.remaining = usize::MAX;
            assert!(
                writer
                    .event("request.finished", "WT0000", json!({}))
                    .is_err()
            );
        }
        let mut writer = EventWriter::new(FailAfter {
            remaining: usize::MAX,
            flush_fails: true,
        });
        assert!(writer.event("event", "WT0001", json!({})).is_err());
        assert_eq!(writer.seq, 0);
        assert!(writer.failed);
    }

    fn pending(code: ErrorCode, severity: Severity, file: u32, line: usize) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(severity, code, "x");
        let mut span = Span::new(0, 1, line, 1);
        span.file_id = FileId(file);
        diagnostic.labels = vec![Label::primary(span, "x")];
        diagnostic
    }

    fn written(diagnostics: &[Diagnostic]) -> Vec<Value> {
        let sources = CountSources {
            source: SourceMap::new("x.wi", "x"),
            lookups: Cell::new(0),
        };
        let mut writer = EventWriter::new(Vec::new());
        for diagnostic in diagnostics {
            writer.emit(diagnostic, &sources).unwrap();
        }
        assert!(writer.writer.is_empty(), "diagnostics wait for the batch");
        writer
            .event("request.finished", "WT2001", json!({}))
            .unwrap();
        String::from_utf8(writer.writer)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn cascades_are_written_after_roots_and_name_their_root_seq() {
        use ErrorCode::*;
        use willow_compiler::diagnostics::{DiagnosticPhase, diagnostic::DiagnosticCause};
        let root = pending(E0350, Severity::Error, 1, 1);
        let mut dependent = pending(E0201, Severity::Error, 1, 1);
        dependent.cause = Some(DiagnosticCause {
            code: root.code,
            span: root.primary_span().unwrap(),
        });
        let events = written(&[
            pending(E0102, Severity::Error, 0, 3).with_phase(DiagnosticPhase::Parsing),
            pending(E0102, Severity::Error, 0, 3).with_phase(DiagnosticPhase::Parsing),
            root,
            dependent,
            pending(E0201, Severity::Error, 1, 2),
            pending(E0205, Severity::Error, 0, 9),
            pending(E0050, Severity::Error, 2, 4).with_phase(DiagnosticPhase::Lexing),
            pending(E0102, Severity::Error, 2, 5).with_phase(DiagnosticPhase::Parsing),
            pending(E0350, Severity::Warning, 0, 1),
        ]);
        let summary: Vec<_> = events
            .iter()
            .map(|v| {
                (
                    v["seq"].as_u64().unwrap(),
                    v["code"].as_str().unwrap(),
                    v["data"]["cascade"].as_bool(),
                    v["data"]["root_cause"].as_u64(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (0, "E0102", Some(false), None),
                (1, "E0350", Some(false), None),
                (2, "E0201", Some(false), None),
                (3, "E0050", Some(false), None),
                (4, "E0350", Some(false), None),
                (5, "E0102", Some(true), Some(0)),
                (6, "E0201", Some(true), Some(1)),
                (7, "E0205", Some(true), Some(0)),
                (8, "E0102", Some(true), Some(3)),
                (9, "WT2001", None, None),
            ]
        );
    }

    #[test]
    fn phase_classification_preserves_linear_independent_root_counts() {
        for count in [1, 16, 64] {
            let diagnostics: Vec<_> = (0..count)
                .flat_map(|line| {
                    [
                        pending(ErrorCode::E0052, Severity::Error, 0, line + 1),
                        pending(ErrorCode::E0350, Severity::Error, 0, line + 1),
                    ]
                })
                .collect();
            let events = written(&diagnostics);
            assert_eq!(events.len(), count * 2 + 1);
            let roots = events
                .iter()
                .filter(|v| v["data"]["cascade"] == false)
                .count();
            assert_eq!(roots, count * 2);
            assert!(events.iter().all(|v| v["data"]["root_cause"].is_null()));
            println!("phase_pairs={count} roots={roots} events={}", events.len());
        }
    }

    #[test]
    fn proof_recovery_explicit_cascades_use_exact_roots() {
        use willow_compiler::diagnostics::diagnostic::DiagnosticCause;
        let root = pending(ErrorCode::E2402, Severity::Error, 2, 5);
        let mut cascade = pending(ErrorCode::E2610, Severity::Error, 3, 8);
        cascade.cause = Some(DiagnosticCause {
            code: root.code,
            span: root.primary_span().unwrap(),
        });
        let independent = pending(ErrorCode::E2610, Severity::Error, 2, 5);
        let mut warning = cascade.clone();
        warning.severity = Severity::Warning;
        let events = written(&[cascade.clone(), independent, warning, root]);
        assert_eq!(events[0]["data"]["cascade"], false);
        assert_eq!(events[1]["data"]["cascade"], false);
        assert_eq!(events[2]["code"], "E2402");
        assert_eq!(events[3]["data"]["cascade"], true);
        assert_eq!(events[3]["data"]["root_cause"], events[2]["seq"]);
        assert_eq!(
            written(&[cascade])[0]["data"]["cascade"],
            false,
            "absent roots cannot be referenced"
        );
    }

    #[test]
    fn proof_recovery_unrelated_semantic_error_is_not_an_ndjson_root() {
        let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
        let _scope = symbols.enter();
        let source = "@pure fn leaf(x:i64)->i64 {let bad:i64=true; return x;} @pure @verified @effects(no_panic) fn dependent(x:i64)->i64 requires x>=0 && x<100 {return leaf(x)+1;} @pure @verified @effects(no_panic) fn safe(x:i64)->i64 requires x>=0 && x<100 {return x+1;}";
        let (program, errors) = willow_compiler::parser::Parser::new(
            willow_compiler::lexer::Lexer::new(source)
                .tokenize()
                .unwrap(),
        )
        .parse();
        assert!(errors.is_empty());
        let mut checker = willow_compiler::semantic::TypeChecker::new();
        checker.set_enforce_send_sync(true);
        checker.check_program(&program);
        let events = written(&checker.errors);
        let cascade = events.iter().find(|e| e["code"] == "E2610").unwrap();
        assert!(
            cascade["data"]["message"]
                .as_str()
                .unwrap()
                .contains("`dependent`"),
            "{events:?}"
        );
        assert_eq!(cascade["data"]["cascade"], false);
        assert_eq!(cascade["data"]["root_cause"], Value::Null);
        assert!(events.iter().any(|e| e["code"] == "E0201"));
        assert_eq!(events.iter().filter(|e| e["code"] == "E2610").count(), 1);
    }

    #[test]
    fn proof_recovery_independent_panic_stays_a_root() {
        let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
        let _scope = symbols.enter();
        for value in ["true", "1"] {
            let source = format!(
                "@pure @verified @effects(no_panic) fn bad(x:i64)->i64 {{let bad:i64={value}; let y=x+1; panic(\"real\"); return y;}}"
            );
            let (program, errors) = willow_compiler::parser::Parser::new(
                willow_compiler::lexer::Lexer::new(&source)
                    .tokenize()
                    .unwrap(),
            )
            .parse();
            assert!(errors.is_empty());
            let mut checker = willow_compiler::semantic::TypeChecker::new();
            checker.check_program(&program);
            let events = written(&checker.errors);
            assert_eq!(events.iter().any(|e| e["code"] == "E0201"), value == "true");
            let effect = events.iter().find(|e| e["code"] == "E2610").unwrap();
            assert_eq!(effect["data"]["cascade"], false, "{events:?}");
            assert_eq!(effect["data"]["root_cause"], Value::Null);
        }
    }

    #[test]
    fn proof_recovery_arithmetic_ndjson_does_not_blame_initializer() {
        let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
        let _scope = symbols.enter();
        for expression in ["100/0", "100%0", "x+1", "100/x"] {
            for value in ["true", "1"] {
                let source = format!(
                    "@pure @verified @effects(no_panic) fn bad(x:i64)->i64 {{let bad:i64={value}; return {expression};}}"
                );
                let (program, errors) = willow_compiler::parser::Parser::new(
                    willow_compiler::lexer::Lexer::new(&source)
                        .tokenize()
                        .unwrap(),
                )
                .parse();
                assert!(errors.is_empty());
                let mut checker = willow_compiler::semantic::TypeChecker::new();
                checker.check_program(&program);
                let events = written(&checker.errors);
                assert_eq!(events.iter().any(|e| e["code"] == "E0201"), value == "true");
                if expression.ends_with("/0") || expression.ends_with("%0") {
                    assert!(events.iter().any(|e| e["code"] == "E0202"));
                }
                let effect = events.iter().find(|e| e["code"] == "E2610").unwrap();
                assert_eq!(effect["data"]["cascade"], false, "{events:?}");
                assert_eq!(effect["data"]["root_cause"], Value::Null);
            }
        }
    }

    #[test]
    fn proof_recovery_ndjson_batch_counts() {
        use willow_compiler::diagnostics::diagnostic::DiagnosticCause;
        for n in [16usize, 64, 256] {
            let roots: Vec<_> = (0..n)
                .map(|i| pending(ErrorCode::E2402, Severity::Error, 0, i + 1))
                .collect();
            let mut diagnostics: Vec<_> = roots
                .iter()
                .map(|root| {
                    let mut d = pending(ErrorCode::E2610, Severity::Error, 1, 1);
                    d.cause = Some(DiagnosticCause {
                        code: root.code,
                        span: root.primary_span().unwrap(),
                    });
                    d
                })
                .collect();
            diagnostics.extend(roots);
            let events = written(&diagnostics);
            assert_eq!(events.len(), 2 * n + 1);
            for i in 0..n {
                assert_eq!(events[i]["data"]["cascade"], false);
                assert_eq!(events[n + i]["data"]["root_cause"], events[i]["seq"]);
            }
        }
    }

    #[test]
    fn a_batch_ends_at_each_other_event() {
        let sources = CountSources {
            source: SourceMap::new("x.wi", "x"),
            lookups: Cell::new(0),
        };
        let mut writer = EventWriter::new(Vec::new());
        writer
            .emit(&pending(ErrorCode::E0102, Severity::Error, 0, 1), &sources)
            .unwrap();
        writer
            .event("analysis.result", "WT0010", json!({}))
            .unwrap();
        writer
            .emit(&pending(ErrorCode::E0102, Severity::Error, 0, 1), &sources)
            .unwrap();
        writer
            .event("analysis.result", "WT0010", json!({}))
            .unwrap();
        assert_eq!(writer.errors, 2);
        let events: Vec<Value> = String::from_utf8(writer.writer)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // A new batch starts with fresh roots.
        assert_eq!(events[2]["code"], "E0102");
        assert_eq!(events[2]["data"]["cascade"], false);
    }

    #[test]
    fn app_arguments_do_not_select_protocol_mode() {
        let args = [
            "run",
            "main.wi",
            "--",
            "--format=ndjson",
            "--protocol-version=99",
        ]
        .map(str::to_owned);
        assert!(matches!(
            super::super::request::Request::parse(&args),
            super::super::request::Request::Human(Ok(CliCommand::Run(_)))
        ));
    }
}
