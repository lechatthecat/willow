/// The Willow standard prelude.
///
/// Items in the prelude are implicitly available in every source file without
/// an explicit `import`.  Like Rust's `std::prelude::v1`, this is intentionally
/// small: only the types and functions needed to write basic programs.
///
/// The prelude is compiled from Willow source (PRELUDE_SOURCE) before the user
/// program and its enums / functions are registered in the symbol table.
pub const PRELUDE_SOURCE: &str = r#"
pub enum Option<T> {
    Some(T),
    None,
}

pub enum Result<T, E> {
    Ok(T),
    Err(E),
}

pub enum ParseIntError {
    Invalid(String),
}

pub enum ParseFloatError {
    Invalid(String),
}

// File-system error (std::fs, filesystem support): carries the failing path + OS
// message.
pub enum IoError {
    Failed(String),
}

// Error type of cancellation-aware Task waiting: `task.join_result()` returns
// `Err(Cancelled)` after the task reaches terminal cancellation.
pub enum Cancelled {
    Cancelled,
}

pub interface Into<T> {
    fn into(self) -> T;
}

// Compiler-known marker interfaces for safe concurrency.
// `Send` = a value may be transferred across worker/task boundaries.
// `Sync` = a value may be shared by multiple workers/tasks concurrently.
// These are not normal interfaces: the compiler INFERS them from a type's
// structure, and user code may not implement them manually (error E2401).
// An interface may `extends Send` / `extends Sync` to require its
// implementations (and thus its interface values) to be Send / Sync.
pub interface Send {}
pub interface Sync {}

// Standard bound interfaces. Classes implement them by declaration; the
// builtin scalars and `String` satisfy them through their builtin
// `compare_to` and `to_string` methods, so `fn max<T: Comparable<T>>` serves
// `i64`, `String` and a user class alike.
// `a.compare_to(b)` is negative, zero or positive as `a` orders before, with
// or after `b`.
pub interface Comparable<T> {
    fn compare_to(self, other: T) -> i64;
}
pub interface Display {
    fn to_string(self) -> String;
}
"#;

/// Core collection names available through the common prelude.
pub(crate) const COLLECTION_TYPES: &[&str] = &["Array", "Map", "FrozenArray", "FrozenMap"];

/// Shared declarations for semantic passes, with a source identity distinct
/// from user files. In particular an implicit interface method must use the
/// same evidence key when registered and when its implementation family is solved.
pub(crate) fn program() -> &'static crate::parser::ast::Program {
    static PROGRAM: std::sync::OnceLock<crate::parser::ast::Program> = std::sync::OnceLock::new();
    PROGRAM.get_or_init(|| {
        let tokens =
            crate::lexer::Lexer::with_file_id(PRELUDE_SOURCE, crate::diagnostics::FileId(u32::MAX))
                .tokenize()
                .expect("prelude lexes");
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "prelude parses: {errors:?}");
        program
    })
}
