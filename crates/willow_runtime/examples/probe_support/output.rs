use std::fmt::Arguments;
use std::io::Write;

pub fn line(message: Arguments<'_>, stdout: bool) {
    let result = if stdout {
        writeln!(std::io::stdout().lock(), "{message}")
    } else {
        writeln!(std::io::stderr().lock(), "{message}")
    };
    if let Err(error) = result {
        // A broken stderr must not start a second failure.
        let _ = writeln!(std::io::stderr().lock(), "probe output error: {error}");
        std::process::exit(2);
    }
}
