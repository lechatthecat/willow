//! Linker output belongs on stderr in both human and machine CLI modes.
use crate::diagnostics::{Diagnostic, ErrorCode, Severity};
use std::{
    io::Write,
    path::Path,
    process::{Command, Output},
};

pub(super) fn run(command: &mut Command) -> std::io::Result<Output> {
    // A fixed locale makes textual GNU/LLVM diagnostics classifiable without
    // assuming numeric errno values shared by Unix and Windows.
    let output = command.env("LC_ALL", "C").output()?;
    let mut stderr = std::io::stderr().lock();
    stderr.write_all(&output.stdout)?;
    stderr.write_all(&output.stderr)?;
    Ok(output)
}

pub(crate) fn failure(text: &str, output: &str, runtime: &Path) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(
        Severity::Error,
        ErrorCode::E0700,
        "linking failed: the linker exited with a non-zero status",
    );
    let mut undefined = false;
    for detail in text.lines() {
        match classify_line(detail) {
            LinkFailure::Io(cause) => {
                // Preserve the actual diagnostic line, including the pathname
                // chosen by the linker for its output or temporary file.
                return diagnostic.with_help(format!(
                    "{cause} while producing {output}; temporary directory: {}. Linker reported: {detail}. Check space, file-size limits and write permissions; set TMPDIR to relocate temporary files (TMP/TEMP on Windows)",
                    std::env::temp_dir().display(),
                ));
            }
            LinkFailure::Undefined => undefined = true,
            LinkFailure::Other => {}
        }
    }
    // An actual I/O diagnostic on any line takes precedence over ABI advice.
    if undefined {
        diagnostic = diagnostic.with_help(format!(
            "check that {} exports the required Willow runtime ABI symbols",
            runtime.display()
        ));
    }
    diagnostic
}

#[derive(Debug, PartialEq, Eq)]
enum LinkFailure {
    Io(&'static str),
    Undefined,
    Other,
}

fn message_starts(field: &str, prefix: &str) -> bool {
    field
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// Linkers separate tool/location prefixes, the operation and the terminal
/// cause with `: `. Recognize the message before looking at its operands:
/// `undefined symbol: ENOSPC` names a symbol, never an I/O cause. Likewise a
/// `cannot open ...` message owns the rest of its line, including path text
/// that happens to look like an undefined-symbol diagnostic.
fn classify_line(line: &str) -> LinkFailure {
    #[cfg(test)]
    tests::record_line(line.len());
    let lower = line.to_ascii_lowercase();
    let cause = || {
        let field = lower.rsplit(": ").next().unwrap_or(&lower).trim();
        io_cause(field).map_or(LinkFailure::Other, LinkFailure::Io)
    };
    for field in lower.split(": ").map(str::trim) {
        let coded_message = field
            .strip_prefix("fatal error ")
            .or_else(|| field.strip_prefix("error "));
        let message = coded_message.unwrap_or(field);
        // MSVC codes need an error prefix (or a standalone code line). A
        // location such as `ld: LNK2019: Permission denied` names a file.
        if ["lnk2001", "lnk2019", "lnk1120"].iter().any(|code| {
            coded_message.is_some_and(|message| message_starts(message, code))
                || lower.trim() == *code
        }) || message.split_once(' ').is_some_and(|(count, rest)| {
            rest == "unresolved externals" && count.parse::<usize>().is_ok()
        }) {
            return LinkFailure::Undefined;
        }
        if [
            "undefined reference",
            "undefined symbol",
            "undefined symbols",
            "unresolved external",
        ]
        .iter()
        .any(|prefix| message_starts(message, prefix))
        {
            return LinkFailure::Undefined;
        }
        if [
            "cannot",
            "can't",
            "could not",
            "unable to",
            "failed to",
            "final link failed",
            "final close failed",
            "write error",
            "write failed",
            "error writing",
            "error opening",
        ]
        .iter()
        .any(|prefix| message_starts(message, prefix))
        {
            return cause();
        }
    }
    cause()
}

/// Match a complete cause field, not errno-like bytes inside a path or symbol.
/// Keep textual OS errors portable; the numeric errno annotation is optional
/// presentation and never used to decide which operating-system error occurred.
fn io_cause(field: &str) -> Option<&'static str> {
    let field = field.trim_end_matches(['.', ';']);
    let field = match field.rsplit_once(" (os error ") {
        Some((cause, code))
            if code
                .strip_suffix(')')
                .is_some_and(|code| code.parse::<i32>().is_ok()) =>
        {
            cause.trim_end_matches(['.', ';'])
        }
        _ => field,
    };
    let field = match field.rsplit_once(" for architecture ") {
        Some((cause, "arm64" | "arm64e" | "x86_64")) => cause,
        _ => field,
    };
    Some(match field {
        "disk quota exceeded" | "edquot" | "disk quota exceeded (edquot)" => {
            "disk quota exceeded (EDQUOT)"
        }
        "no space left on device"
        | "no space left"
        | "enospc"
        | "disk full"
        | "disk is full"
        | "the disk is full"
        | "there is not enough space on the disk"
        | "no space left on device (enospc)" => "no space left on device (ENOSPC)",
        "file too large" | "efbig" | "file too large (efbig)" => "file too large (EFBIG)",
        "read-only file system" | "erofs" | "read-only file system (erofs)" => {
            "read-only file system (EROFS)"
        }
        "permission denied" | "access is denied" | "eacces" | "permission denied (eacces)" => {
            "permission denied (EACCES)"
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    thread_local! {
        static WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    }
    pub(super) fn record_line(bytes: usize) {
        WORK.with(|work| {
            let (lines, total) = work.get();
            work.set((lines + 1, total + bytes));
        });
    }

    #[test]
    fn link_failure_classifies_io_before_abi_and_preserves_paths() {
        for cause in [
            "Disk quota exceeded",
            "EDQUOT",
            "No space left on device",
            "ENOSPC",
            "File too large",
            "EFBIG",
            "Read-only file system",
            "EROFS",
            "Permission denied",
            "EACCES",
            "The disk is full",
            "Access is denied",
        ] {
            for path in ["/tmp/link output", "C:\\Temp\\link output"] {
                let text =
                    format!("ld: cannot write {path}: {cause}\nundefined symbol: willow_init");
                let diagnostic = failure(&text, "app", Path::new("runtime.a"));
                let help = diagnostic.helps.join(" ");
                assert!(help.contains(cause), "{help}");
                assert!(help.contains(path), "{help}");
                assert!(help.contains("app"), "{help}");
                assert!(!help.contains("runtime ABI"), "{help}");
            }
        }
    }

    #[test]
    fn link_failure_abi_help_only_for_undefined_symbols() {
        for text in [
            "undefined reference to willow_init",
            "Undefined symbols for architecture arm64",
            "ld.lld: error: undefined symbol: willow_init",
            "LNK2001: unresolved external symbol willow_init",
            "LNK2019",
            "LNK1120: 2 unresolved externals",
        ] {
            assert!(
                failure(text, "app", Path::new("runtime.a")).helps[0]
                    .contains("runtime.a exports the required Willow runtime ABI symbols")
            );
        }
        for text in [
            "",
            "killed by signal",
            "unknown option --bogus",
            "invalid file format",
            "LNK1104: cannot open file 'input.lib'",
        ] {
            assert!(
                failure(text, "app", Path::new("runtime.a"))
                    .helps
                    .is_empty()
            );
        }
    }
    #[test]
    fn link_failure_errno_names_in_paths_and_symbols_are_not_causes() {
        for name in [
            "ENOSPC",
            "EFBIG",
            "EDQUOT",
            "EROFS",
            "EACCES",
            "File too large",
            "Permission denied",
        ] {
            for path in [
                format!("/tmp/{name}-app"),
                format!("C:\\Temp\\{name} output"),
            ] {
                for reason in ["Is a directory", "No such file or directory"] {
                    let text = format!("ld: cannot open output file {path}: {reason}");
                    assert!(
                        failure(&text, &path, Path::new("runtime.a"))
                            .helps
                            .is_empty(),
                        "{text}"
                    );
                }
                let text = format!("ld: cannot open output file {path}: Permission denied");
                let help = failure(&text, &path, Path::new("runtime.a"))
                    .helps
                    .join(" ");
                assert!(
                    help.starts_with("permission denied (EACCES)"),
                    "{text}: {help}"
                );
            }
            for text in [
                format!("ld: undefined reference to `{name}'"),
                format!("ld.lld: error: undefined symbol: {name}"),
                format!(
                    "error LNK2019: unresolved external symbol {name} referenced in function main"
                ),
                format!(
                    "Undefined symbols for architecture arm64:\n  \"{name}\", referenced from: _main in main.o"
                ),
            ] {
                let help = failure(&text, "app", Path::new("runtime.a"))
                    .helps
                    .join(" ");
                assert!(help.contains("runtime ABI symbols"), "{text}: {help}");
            }
        }
    }

    #[test]
    fn link_failure_causes_are_complete_fields_and_abi_markers_are_messages() {
        for text in [
            "ld: cannot open output file /tmp/undefined symbol: Is a directory",
            "ld: cannot open output file /tmp/LNK2019: Is a directory",
            "ld: ENOSPC: file format not recognized",
            "ld: LNK2019: file format not recognized",
            "ld.lld: error: cannot open output file 'Permission denied': Is a directory",
            "ld: cannot open output file /tmp/ENOSPC.ext: No such file or directory",
            "ld: failed to write output: Permission denied (os error name.wi)",
        ] {
            assert!(
                failure(text, "app", Path::new("runtime.a"))
                    .helps
                    .is_empty(),
                "{text}"
            );
        }
        for (text, cause) in [
            (
                "ld: cannot write /tmp/enospc-app: Permission denied (os error 13)",
                "EACCES",
            ),
            ("ld: final link failed: File too large (EFBIG)", "EFBIG"),
            ("ld: final close failed: Disk quota exceeded.", "EDQUOT"),
            ("ld.lld: error: ENOSPC", "ENOSPC"),
            ("ld: LNK2019: Permission denied", "EACCES"),
            (
                "ld: final link failed: File too large for architecture arm64",
                "EFBIG",
            ),
            (
                "failed to run linker: Access is denied. (os error 5)",
                "EACCES",
            ),
            (
                "LINK : error: failed to write C:\\Temp\\EFBIG.exe: Access is denied.",
                "EACCES",
            ),
        ] {
            let help = failure(text, "app", Path::new("runtime.a")).helps.join(" ");
            assert!(
                help.split(" while ").next().unwrap().contains(cause),
                "{text}: {help}"
            );
        }
    }

    #[test]
    fn link_failure_transcript_scan_is_linear_and_real_io_wins() {
        for lines in [1, 8, 64, 512] {
            for width in [8, 128, 1024] {
                let symbol = format!(
                    "ld.lld: error: undefined symbol: ENOSPC_{}\n",
                    "x".repeat(width)
                );
                let text = symbol.repeat(lines);
                WORK.with(|work| work.set((0, 0)));
                assert!(
                    failure(&text, "app", Path::new("runtime.a")).helps[0]
                        .contains("runtime ABI symbols")
                );
                WORK.with(|work| assert_eq!(work.get(), (lines, text.len() - lines)));
                for text in [
                    format!("{text}ld: final link failed: Read-only file system"),
                    format!("ld: final link failed: Read-only file system\n{text}"),
                ] {
                    let help = failure(&text, "app", Path::new("runtime.a"))
                        .helps
                        .join(" ");
                    assert!(help.starts_with("read-only file system (EROFS)"), "{help}");
                    assert!(!help.contains("runtime ABI"));
                }
            }
        }
    }
}
