//! Preserve original byte positions when a source cannot be decoded.
use super::{Diagnostic, DiagnosticEmitter, ErrorCode, FileId, Label, Severity, SourceMap, Span};
use std::{io, path::Path};

pub(crate) fn read(path: &Path) -> io::Result<String> {
    // Reuse the read buffer on success; retain the decoder's first-error offset
    // on failure instead of erasing it in fs::read_to_string.
    String::from_utf8(std::fs::read(path)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(crate) fn invalid_utf8(error: &io::Error) -> Option<&std::string::FromUtf8Error> {
    error.get_ref()?.downcast_ref()
}

/// Only the valid prefix and placeholders for the first invalid sequence are
/// retained for display. These bytes must never be parsed or cached as source.
pub(crate) fn diagnostic(error: &std::string::FromUtf8Error, file: FileId) -> (Diagnostic, String) {
    let utf8 = error.utf8_error();
    let start = utf8.valid_up_to();
    let end = start + utf8.error_len().unwrap_or(error.as_bytes().len() - start);
    let prefix = std::str::from_utf8(&error.as_bytes()[..start]).expect("validated UTF-8 prefix");
    let line = prefix
        .bytes()
        .filter(|&byte| {
            #[cfg(test)]
            PREFIX_VISITS.with(|count| count.set(count.get() + 1));
            byte == b'\n'
        })
        .count()
        + 1;
    let col = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    let diagnostic = Diagnostic::new(
        Severity::Error,
        ErrorCode::E0056,
        format!("source contains invalid UTF-8 at byte offset {start}"),
    )
    .with_phase(super::DiagnosticPhase::Lexing)
    .with_label(Label::primary(
        Span::in_file(file, start, end, line, col),
        "first invalid UTF-8 sequence (zero-based byte offset)",
    ))
    .with_note("invalid bytes are shown as `?`; the remaining source is omitted")
    .with_help("save the source file as UTF-8");
    let mut display = prefix.to_owned();
    display.extend(std::iter::repeat_n('?', end - start));
    (diagnostic, display)
}

/// Route decoding failures through the caller's existing diagnostic boundary.
/// Other I/O errors keep their original kind and context.
pub(crate) fn report_read(
    result: io::Result<String>,
    path: &str,
    emitter: &mut dyn DiagnosticEmitter,
) -> anyhow::Result<String> {
    match result {
        Ok(source) => Ok(source),
        Err(error) => {
            if let Some(utf8) = invalid_utf8(&error) {
                let (diagnostic, display) = diagnostic(utf8, FileId::ENTRY);
                emitter.emit(&diagnostic, &SourceMap::new(path, display))?;
                return Err(crate::errors::LexError::new(vec![diagnostic]).into());
            }
            Err(anyhow::Error::new(error).context(format!("cannot read {path}")))
        }
    }
}

#[cfg(test)]
thread_local! {
    static PREFIX_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_diagnostic_positions_and_linear_display_size() {
        for n in [16, 64, 256, 1024] {
            let prefix = "// é日本🙂\r\n".repeat(n);
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.extend_from_slice(b"\xf0\x9f\x99");
            // A large suffix containing further failures must not be rendered.
            bytes.extend(std::iter::repeat_n(0xff, n * 16));
            let error = String::from_utf8(bytes).unwrap_err();
            PREFIX_VISITS.with(|count| count.set(0));
            let (diag, display) = diagnostic(&error, FileId(7));
            let visits = PREFIX_VISITS.with(|count| count.get());
            assert_eq!(visits, prefix.len());
            assert!(diag.is_syntax_error());
            assert_eq!(diag.labels.len(), 1);
            assert_eq!(
                diag.labels[0].span,
                Span::in_file(FileId(7), prefix.len(), prefix.len() + 3, n + 1, 1)
            );
            assert_eq!(display.len(), prefix.len() + 3);
            assert_eq!(display, format!("{prefix}???"));
            println!(
                "lines={n} prefix_visits={visits} prefix_bytes={} display_bytes={} labels={}",
                prefix.len(),
                display.len(),
                diag.labels.len()
            );
        }
        let error = String::from_utf8(b"// \xc3\xa9\xff".to_vec()).unwrap_err();
        let (diag, _) = diagnostic(&error, FileId::ENTRY);
        assert_eq!(diag.labels[0].span, Span::new(5, 6, 1, 5));
    }

    #[test]
    fn utf8_read_preserves_valid_buffer_io_errors_and_emitter_failures() {
        struct Reject;
        impl DiagnosticEmitter for Reject {
            fn emit(
                &mut self,
                _: &Diagnostic,
                _: &dyn super::super::source_map::SourceLookup,
            ) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        let source = String::from("// é日本🙂\nfn main() {}");
        let pointer = source.as_ptr();
        let decoded = report_read(Ok(source), "valid.wi", &mut Reject).unwrap();
        assert_eq!(decoded.as_ptr(), pointer);
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::InvalidData,
        ] {
            let result = report_read(Err(kind.into()), "missing.wi", &mut Reject).unwrap_err();
            assert_eq!(result.downcast_ref::<io::Error>().unwrap().kind(), kind);
        }
        let error = String::from_utf8(vec![0xff]).unwrap_err();
        let result = report_read(
            Err(io::Error::new(io::ErrorKind::InvalidData, error)),
            "bad.wi",
            &mut Reject,
        )
        .unwrap_err();
        assert_eq!(
            result.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
