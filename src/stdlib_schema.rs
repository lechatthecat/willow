//! Declarative description of Willow's public standard-library namespace.
//!
//! Import validation, type-argument checking, and builtin module registration
//! consume this export index. Source-backed types derive their arity and public
//! methods from the bundled declaration; this table only routes their names.

use crate::parser::ast::ExprKind;
use crate::parser::ast::Type;

/// A type used in a standard-library function signature.
///
/// Recursive on purpose (shared compiler infrastructure, catalog item 11). This enum used to carry
/// one variant per concrete *combination* the table happened to need —
/// `OptionString`, `StringArray`, `StringIoResult`, `VoidIoResult`,
/// `TaskStringIoResult`, `TaskVoidIoResult`, `TaskBool`, `TcpListenerIoResult`,
/// `TaskTcpStreamIoResult`, `FrozenI64Array`, `I64Mapper`, `TaskI64Array`. Every
/// new signature shape cost a variant here *and* an arm in the type checker's
/// lowering, the enum could not express a shape nobody had written down yet, and
/// nothing tied `TaskStringIoResult` to `StringIoResult` beyond the two names
/// looking alike.
///
/// Constructors now compose: `Task<Result<String, IoError>>` is
/// `Task(&Result(&String, &Named("IoError")))`, and the lowering is one
/// recursive walk with an arm per constructor rather than per combination.
///
/// `&'static` rather than `Box` because the whole schema is a compile-time
/// constant; that also keeps the enum `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdType {
    U8,
    I64,
    Bool,
    String,
    Void,
    /// A named std type with no type arguments (`TcpListener`, `IoError`).
    Named(&'static str),
    /// `[T]` — the built-in array constructor, which has its own [`Type`] node
    /// rather than a generic name.
    Array(&'static StdType),
    /// `Option<T>`; used where a runtime raw null is the niche encoding of
    /// semantic absence rather than a source-level value.
    Option(&'static StdType),
    /// `Result<T, E>`.
    Result(&'static StdType, &'static StdType),
    /// `Task<T>` — a scheduler handle, as returned by the blocking-pool and
    /// netpoll-driven functions.
    Task(&'static StdType),
    /// Any other applied generic (`FrozenArray<i64>`, `Map<K, V>`).
    Generic(&'static str, &'static [StdType]),
    /// `fn(params) -> ret` — a non-capturing function value.
    Fn(&'static [StdType], &'static StdType),
    /// The I/O functions accept every printable Willow value. Not a shape but a
    /// polymorphism marker, resolved by `std::io` checking — which is why it is
    /// the one variant with no AST type.
    Printable,
}

impl StdType {
    /// The AST type this schema type denotes, or `None` for [`StdType::Printable`],
    /// which stands for a set of types rather than one.
    ///
    /// One arm per constructor. Adding `Task<Result<Array<i64>, IoError>>` to the
    /// table below needs no change here.
    pub fn to_ast_type(&self) -> Option<Type> {
        Some(match self {
            StdType::I64 => Type::I64,
            StdType::U8 => Type::U8,
            StdType::Bool => Type::Bool,
            StdType::String => Type::String,
            StdType::Void => Type::Void,
            StdType::Named(name) => Type::Named((*name).to_string()),
            StdType::Array(elem) => Type::Array(Box::new(elem.to_ast_type()?)),
            StdType::Option(inner) => {
                Type::Generic("Option".to_string(), vec![inner.to_ast_type()?])
            }
            StdType::Result(ok, err) => Type::Generic(
                "Result".to_string(),
                vec![ok.to_ast_type()?, err.to_ast_type()?],
            ),
            StdType::Task(inner) => Type::Generic("Task".to_string(), vec![inner.to_ast_type()?]),
            StdType::Generic(name, args) => Type::Generic(
                (*name).to_string(),
                args.iter()
                    .map(StdType::to_ast_type)
                    .collect::<Option<Vec<_>>>()?,
            ),
            StdType::Fn(params, ret) => Type::Fn(
                params
                    .iter()
                    .map(StdType::to_ast_type)
                    .collect::<Option<Vec<_>>>()?,
                Box::new(ret.to_ast_type()?),
                None,
            ),
            StdType::Printable => return None,
        })
    }
}

/// The public shape of a standard-library item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdItemKind {
    /// Export of a declaration in the bundled collections source.
    SourceType,
    Type {
        type_params: usize,
        /// Name used after the compiler has resolved an import.
        builtin_name: &'static str,
    },
    Function {
        params: &'static [StdType],
        return_type: StdType,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdItemSchema {
    /// Synchronous operation executed on the current worker, if any.
    pub blocking_operation: Option<&'static str>,
    pub name: &'static str,
    pub kind: StdItemKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdModuleSchema {
    pub name: &'static str,
    pub items: &'static [StdItemSchema],
}

macro_rules! std_type {
    ($name:literal, $arity:literal, $builtin:literal) => {
        StdItemSchema {
            name: $name,
            blocking_operation: None,
            kind: StdItemKind::Type {
                type_params: $arity,
                builtin_name: $builtin,
            },
        }
    };
}

macro_rules! std_function {
    (blocking $module:literal, $name:literal, [$($param:expr),* $(,)?] -> $ret:expr) => {
        StdItemSchema {
            blocking_operation: Some(concat!($module, "::", $name)),
            ..std_function!($name, [$($param),*] -> $ret)
        }
    };
    ($name:literal, [$($param:expr),* $(,)?] -> $ret:expr) => {
        StdItemSchema {
            name: $name,
            blocking_operation: None,
            kind: StdItemKind::Function {
                params: &[$($param),*],
                return_type: $ret,
            },
        }
    };
}

// Short alias so the signature table below reads as types rather than as paths.
use StdType as T;

const IO_ERROR: StdType = T::Named("IoError");
const TCP_LISTENER: StdType = T::Named("TcpListener");
const TCP_STREAM: StdType = T::Named("TcpStream");

// Shapes the table repeats. These are ordinary compositions of the constructors
// above, not enum variants: a new combination costs one line here (or none, if
// it is written inline) and no code anywhere else.
const STRING_IO: StdType = T::Result(&T::String, &IO_ERROR);
const VOID_IO: StdType = T::Result(&T::Void, &IO_ERROR);
const LISTENER_IO: StdType = T::Result(&TCP_LISTENER, &IO_ERROR);
const STREAM_IO: StdType = T::Result(&TCP_STREAM, &IO_ERROR);

const COLLECTIONS: &[StdItemSchema] = &[
    StdItemSchema {
        name: "Array",
        blocking_operation: None,
        kind: StdItemKind::SourceType,
    },
    std_type!("Map", 2, "Map"),
    std_type!("FrozenArray", 1, "FrozenArray"),
    std_type!("FrozenMap", 2, "FrozenMap"),
];
const OPTION: &[StdItemSchema] = &[std_type!("Option", 1, "Option")];
const RESULT: &[StdItemSchema] = &[std_type!("Result", 2, "Result")];
const IO: &[StdItemSchema] = &[
    // Printable is a polymorphic marker, not a fixed parameter signature.
    // print/println accept zero or more values through the output checker.
    std_function!("println", [T::Printable] -> T::Void),
    std_function!("print", [T::Printable] -> T::Void),
    std_function!("eprintln", [T::Printable] -> T::Void),
    std_function!("eprint", [T::Printable] -> T::Void),
];
// Compatibility calls remain synchronous. The `_async` forms isolate regular
// file operations on the bounded blocking pool and return scheduler Tasks.
const FS: &[StdItemSchema] = &[
    std_function!("temp_path", [T::String] -> T::String),
    std_function!(blocking "fs", "read_to_string", [T::String] -> STRING_IO),
    std_function!(blocking "fs", "write_string", [T::String, T::String] -> VOID_IO),
    std_function!(blocking "fs", "exists", [T::String] -> T::Bool),
    std_function!(blocking "fs", "remove_file", [T::String] -> VOID_IO),
    std_function!("read_to_string_async", [T::String] -> T::Task(&STRING_IO)),
    std_function!("write_string_async", [T::String, T::String] -> T::Task(&VOID_IO)),
    std_function!("exists_async", [T::String] -> T::Task(&T::Bool)),
    std_function!("remove_file_async", [T::String] -> T::Task(&VOID_IO)),
];

const TIME: &[StdItemSchema] = &[std_function!("now_ns", [] -> T::I64)];

const ENV: &[StdItemSchema] = &[
    std_function!("args", [] -> T::Array(&T::String)),
    std_function!("arg", [T::I64] -> T::Option(&T::String)),
    std_function!("args_len", [] -> T::I64),
    std_function!("program_name", [] -> T::String),
    std_function!("var", [T::String] -> T::Option(&T::String)),
];

// Lexical path operations with the host platform's separator and prefix rules.
// None of them reads the file system.
const PATH: &[StdItemSchema] = &[
    std_function!("join", [T::String, T::String] -> T::String),
    std_function!("parent", [T::String] -> T::Option(&T::String)),
    std_function!("file_name", [T::String] -> T::Option(&T::String)),
    std_function!("extension", [T::String] -> T::Option(&T::String)),
    std_function!("file_stem", [T::String] -> T::Option(&T::String)),
    std_function!("is_absolute", [T::String] -> T::Bool),
];

// Addresses are numeric `IP:port` strings in v1, so no hidden DNS lookup can
// block a scheduler worker. Socket readiness operations return Tasks and are
// driven by the platform netpoll backend.
const BYTES_IO: T = T::Result(&T::Array(&T::U8), &T::Named("IoError"));
const NET: &[StdItemSchema] = &[
    std_type!("TcpListener", 0, "TcpListener"),
    std_type!("TcpStream", 0, "TcpStream"),
    std_function!("bind", [T::String] -> LISTENER_IO),
    std_function!("local_addr", [TCP_LISTENER] -> STRING_IO),
    std_function!("peer_addr", [TCP_STREAM] -> STRING_IO),
    std_function!("shutdown", [TCP_STREAM] -> VOID_IO),
    std_function!("connect_async", [T::String] -> T::Task(&STREAM_IO)),
    std_function!("accept_async", [TCP_LISTENER] -> T::Task(&STREAM_IO)),
    std_function!("read_bytes_async", [TCP_STREAM, T::I64] -> T::Task(&BYTES_IO)),
    std_function!("write_bytes_async", [TCP_STREAM, T::Array(&T::U8)] -> T::Task(&VOID_IO)),
    std_function!("read_async", [TCP_STREAM, T::I64] -> T::Task(&STRING_IO)),
    std_function!("write_async", [TCP_STREAM, T::String] -> T::Task(&VOID_IO)),
];

const PARALLEL: &[StdItemSchema] = &[std_function!(
    "map",
    [T::Generic("FrozenArray", &[T::I64]), T::Fn(&[T::I64], &T::I64)]
        -> T::Task(&T::Array(&T::I64))
)];

/// Complete public `std` surface.
pub const STDLIB_SCHEMA: &[StdModuleSchema] = &[
    StdModuleSchema {
        name: "text",
        items: &[std_function!("from_scalar", [T::I64] -> T::String)],
    },
    StdModuleSchema {
        name: "collections",
        items: COLLECTIONS,
    },
    StdModuleSchema {
        name: "option",
        items: OPTION,
    },
    StdModuleSchema {
        name: "result",
        items: RESULT,
    },
    StdModuleSchema {
        name: "io",
        items: IO,
    },
    StdModuleSchema {
        name: "time",
        items: TIME,
    },
    StdModuleSchema {
        name: "env",
        items: ENV,
    },
    StdModuleSchema {
        name: "fs",
        items: FS,
    },
    StdModuleSchema {
        name: "net",
        items: NET,
    },
    StdModuleSchema {
        name: "parallel",
        items: PARALLEL,
    },
    StdModuleSchema {
        name: "path",
        items: PATH,
    },
];

/// Builtin modules whose items are runtime functions called as
/// `module::function(...)`. Console output (`io`) is excluded: its functions
/// use polymorphic argument checking and typed output intrinsics.
pub const FUNCTION_MODULES: &[&str] = &["time", "env", "fs", "net", "parallel", "text", "path"];

pub fn is_function_module(name: &str) -> bool {
    FUNCTION_MODULES.contains(&name)
}

pub fn module(name: &str) -> Option<&'static StdModuleSchema> {
    STDLIB_SCHEMA.iter().find(|module| module.name == name)
}

pub fn item(module_name: &str, item_name: &str) -> Option<&'static StdItemSchema> {
    module(module_name)?
        .items
        .iter()
        .find(|item| item.name == item_name)
}

pub fn type_item(module_name: &str, item_name: &str) -> Option<(usize, &'static str)> {
    match item(module_name, item_name)?.kind {
        StdItemKind::Type {
            type_params,
            builtin_name,
        } => Some((type_params, builtin_name)),
        StdItemKind::SourceType => {
            static ARITIES: std::sync::OnceLock<std::collections::HashMap<String, usize>> =
                std::sync::OnceLock::new();
            let arities = ARITIES.get_or_init(|| {
                let tokens = crate::lexer::Lexer::new(include_str!("../std/collections.wi"))
                    .tokenize()
                    .expect("bundled source lexes");
                let (program, errors) = crate::parser::Parser::new(tokens).parse();
                assert!(errors.is_empty(), "bundled source parses");
                program
                    .items
                    .into_iter()
                    .filter_map(|item| match item {
                        crate::parser::ast::Item::Class(class) if class.public() => {
                            Some((class.name, class.type_params.len()))
                        }
                        _ => None,
                    })
                    .collect()
            });
            Some((*arities.get(item_name)?, item(module_name, item_name)?.name))
        }
        StdItemKind::Function { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn schema_names_are_unique() {
        let mut modules = HashSet::new();
        for module in STDLIB_SCHEMA {
            assert!(
                modules.insert(module.name),
                "duplicate std module: {}",
                module.name
            );
            let mut items = HashSet::new();
            for item in module.items {
                assert!(
                    items.insert(item.name),
                    "duplicate item in std::{}: {}",
                    module.name,
                    item.name
                );
            }
        }
    }

    #[test]
    fn type_lookup_exposes_arity_and_builtin_name() {
        assert_eq!(type_item("collections", "Array"), Some((1, "Array")));
        assert_eq!(type_item("result", "Result"), Some((2, "Result")));
        assert_eq!(type_item("net", "TcpStream"), Some((0, "TcpStream")));
        assert_eq!(type_item("io", "println"), None);
    }
}

#[cfg(test)]
mod recursive_schema_tests {
    //! Perspectives 1-22 for the recursive [`StdType`] (shared compiler infrastructure, catalog
    //! item 11).
    //!
    //! The refactor that made `StdType` recursive was meant to change no
    //! behavior, so the load-bearing test is the golden signature table: every
    //! std function's parameter and return types spelled out as the AST types
    //! the checker will register. If a composition is wrong, the golden row
    //! disagrees; if a constructor's lowering is wrong, many rows do.

    use super::*;

    fn ast(ty: StdType) -> Type {
        ty.to_ast_type().expect("schema type has an AST type")
    }

    fn generic(name: &str, args: Vec<Type>) -> Type {
        Type::Generic(name.to_string(), args)
    }

    fn named(name: &str) -> Type {
        Type::Named(name.to_string())
    }

    fn io_error() -> Type {
        named("IoError")
    }

    fn signature(module_name: &str, item_name: &str) -> (Vec<Type>, Type) {
        let StdItemKind::Function {
            params,
            return_type,
        } = item(module_name, item_name)
            .unwrap_or_else(|| panic!("std::{module_name}::{item_name} exists"))
            .kind
        else {
            panic!("std::{module_name}::{item_name} is a type, not a function");
        };
        (params.iter().copied().map(ast).collect(), ast(return_type))
    }

    /// Perspective 1: the four scalar leaves map to their AST counterparts.
    #[test]
    fn p01_scalar_leaves() {
        assert_eq!(ast(StdType::I64), Type::I64);
        assert_eq!(ast(StdType::Bool), Type::Bool);
        assert_eq!(ast(StdType::String), Type::String);
        assert_eq!(ast(StdType::Void), Type::Void);
    }

    /// Perspective 2: `Named` carries an arbitrary nominal name through, which
    /// is what lets `IoError`, `TcpListener` and `TcpStream` stop being
    /// variants.
    #[test]
    fn p02_named_passes_the_name_through() {
        assert_eq!(ast(StdType::Named("IoError")), named("IoError"));
        assert_eq!(ast(StdType::Named("TcpListener")), named("TcpListener"));
        assert_eq!(ast(StdType::Named("Anything")), named("Anything"));
    }

    /// Perspective 3: `Array` lowers to the dedicated `Type::Array` node, not to
    /// a generic named "Array" — the two are different types downstream.
    #[test]
    fn p03_array_uses_the_array_node() {
        assert_eq!(
            ast(StdType::Array(&StdType::String)),
            Type::Array(Box::new(Type::String))
        );
        assert!(matches!(ast(StdType::Array(&StdType::I64)), Type::Array(_)));
    }

    /// Perspective 4: `Option<T>` and `Result<T, E>` lower to the prelude
    /// generics by name, with arguments in declaration order.
    #[test]
    fn p04_option_and_result() {
        assert_eq!(
            ast(StdType::Option(&StdType::String)),
            generic("Option", vec![Type::String])
        );
        assert_eq!(
            ast(StdType::Result(&StdType::I64, &StdType::String)),
            generic("Result", vec![Type::I64, Type::String])
        );
    }

    /// Perspective 5: `Result`'s two arguments do not commute. A lowering that
    /// swapped them would still type-check but would report the error type as
    /// the success type.
    #[test]
    fn p05_result_argument_order_matters() {
        let ok_first = ast(StdType::Result(&StdType::String, &StdType::Void));
        let ok_second = ast(StdType::Result(&StdType::Void, &StdType::String));
        assert_ne!(ok_first, ok_second);
    }

    /// Perspective 6: `Task<T>` nests over anything, including another Task.
    /// The old enum could only express the three Task shapes it had variants for.
    #[test]
    fn p06_task_nests_arbitrarily() {
        assert_eq!(
            ast(StdType::Task(&StdType::Bool)),
            generic("Task", vec![Type::Bool])
        );
        assert_eq!(
            ast(StdType::Task(&StdType::Task(&StdType::I64))),
            generic("Task", vec![generic("Task", vec![Type::I64])])
        );
    }

    /// Perspective 7: three levels of nesting compose in one walk —
    /// `Task<Result<Array<String>, IoError>>` needs no new variant.
    #[test]
    fn p07_deep_composition() {
        let ty = StdType::Task(&StdType::Result(
            &StdType::Array(&StdType::String),
            &StdType::Named("IoError"),
        ));
        assert_eq!(
            ast(ty),
            generic(
                "Task",
                vec![generic(
                    "Result",
                    vec![Type::Array(Box::new(Type::String)), io_error()]
                )]
            )
        );
    }

    /// Perspective 8: `Generic` handles applied generics of any arity, including
    /// zero arguments and two.
    #[test]
    fn p08_generic_arity() {
        assert_eq!(
            ast(StdType::Generic("Marker", &[])),
            generic("Marker", vec![])
        );
        assert_eq!(
            ast(StdType::Generic("FrozenArray", &[StdType::I64])),
            generic("FrozenArray", vec![Type::I64])
        );
        assert_eq!(
            ast(StdType::Generic("Map", &[StdType::String, StdType::I64])),
            generic("Map", vec![Type::String, Type::I64])
        );
    }

    /// Perspective 9: `Fn` lowers parameters and return type independently, and
    /// a zero-parameter function is expressible.
    #[test]
    fn p09_function_types() {
        assert_eq!(
            ast(StdType::Fn(&[StdType::I64], &StdType::I64)),
            Type::Fn(vec![Type::I64], Box::new(Type::I64), None)
        );
        assert_eq!(
            ast(StdType::Fn(&[], &StdType::Void)),
            Type::Fn(vec![], Box::new(Type::Void), None)
        );
        assert_eq!(
            ast(StdType::Fn(
                &[StdType::String, StdType::Bool],
                &StdType::Array(&StdType::I64)
            )),
            Type::Fn(
                vec![Type::String, Type::Bool],
                Box::new(Type::Array(Box::new(Type::I64))),
                None
            )
        );
    }

    /// Perspective 10: `Printable` is the one schema type with no AST type. It
    /// marks polymorphism, and `std::io` resolution handles it separately.
    #[test]
    fn p10_printable_has_no_ast_type() {
        assert_eq!(StdType::Printable.to_ast_type(), None);
    }

    /// Perspective 11: `Printable` nested inside a constructor propagates the
    /// `None` rather than lowering to a bogus type. Nothing in the table does
    /// this, and this test is why it stays that way.
    #[test]
    fn p11_printable_poisons_its_container() {
        assert_eq!(StdType::Task(&StdType::Printable).to_ast_type(), None);
        assert_eq!(StdType::Array(&StdType::Printable).to_ast_type(), None);
        assert_eq!(
            StdType::Generic("Box", &[StdType::I64, StdType::Printable]).to_ast_type(),
            None
        );
        assert_eq!(
            StdType::Fn(&[StdType::Printable], &StdType::Void).to_ast_type(),
            None
        );
    }

    /// Perspective 12: every type in the whole schema lowers, except the
    /// `Printable` markers on `std::io`. A table entry that cannot be lowered is
    /// a signature the checker could never register.
    #[test]
    fn p12_whole_schema_lowers() {
        for module in STDLIB_SCHEMA {
            for entry in module.items {
                let StdItemKind::Function {
                    params,
                    return_type,
                } = entry.kind
                else {
                    continue;
                };
                for (index, param) in params.iter().enumerate() {
                    if *param == StdType::Printable {
                        assert_eq!(
                            module.name, "io",
                            "only std::io takes Printable; std::{}::{} does too",
                            module.name, entry.name
                        );
                        continue;
                    }
                    assert!(
                        param.to_ast_type().is_some(),
                        "std::{}::{} parameter {index} does not lower",
                        module.name,
                        entry.name
                    );
                }
                assert!(
                    return_type.to_ast_type().is_some(),
                    "std::{}::{} return type does not lower",
                    module.name,
                    entry.name
                );
            }
        }
    }

    /// Perspective 13: `std::env` — the array and option shapes that used to be
    /// the `StringArray` and `OptionString` variants.
    #[test]
    fn p13_env_signatures() {
        assert_eq!(
            signature("env", "args"),
            (vec![], Type::Array(Box::new(Type::String)))
        );
        assert_eq!(
            signature("env", "arg"),
            (vec![Type::I64], generic("Option", vec![Type::String]))
        );
        assert_eq!(signature("env", "args_len"), (vec![], Type::I64));
        assert_eq!(signature("env", "program_name"), (vec![], Type::String));
    }

    /// Perspective 14: the synchronous `std::fs` surface.
    #[test]
    fn p14_fs_sync_signatures() {
        let string_io = generic("Result", vec![Type::String, io_error()]);
        let void_io = generic("Result", vec![Type::Void, io_error()]);
        assert_eq!(
            signature("fs", "temp_path"),
            (vec![Type::String], Type::String)
        );
        assert_eq!(
            signature("fs", "read_to_string"),
            (vec![Type::String], string_io)
        );
        assert_eq!(
            signature("fs", "write_string"),
            (vec![Type::String, Type::String], void_io.clone())
        );
        assert_eq!(signature("fs", "exists"), (vec![Type::String], Type::Bool));
        assert_eq!(
            signature("fs", "remove_file"),
            (vec![Type::String], void_io)
        );
    }

    /// Perspective 15: the `_async` `std::fs` surface is the synchronous one
    /// wrapped in `Task`. Before this refactor the relationship was invisible:
    /// `TaskStringIoResult` and `StringIoResult` were unrelated variants.
    #[test]
    fn p15_fs_async_is_the_sync_shape_in_a_task() {
        for (sync, asynchronous) in [
            ("read_to_string", "read_to_string_async"),
            ("write_string", "write_string_async"),
            ("exists", "exists_async"),
            ("remove_file", "remove_file_async"),
        ] {
            let (sync_params, sync_ret) = signature("fs", sync);
            let (async_params, async_ret) = signature("fs", asynchronous);
            assert_eq!(sync_params, async_params, "{asynchronous} parameters");
            assert_eq!(
                async_ret,
                generic("Task", vec![sync_ret]),
                "{asynchronous} return type"
            );
        }
    }

    /// Perspective 16: `std::net`'s synchronous surface, including the two
    /// nominal handle types.
    #[test]
    fn p16_net_sync_signatures() {
        let string_io = generic("Result", vec![Type::String, io_error()]);
        assert_eq!(
            signature("net", "bind"),
            (
                vec![Type::String],
                generic("Result", vec![named("TcpListener"), io_error()])
            )
        );
        assert_eq!(
            signature("net", "local_addr"),
            (vec![named("TcpListener")], string_io.clone())
        );
        assert_eq!(
            signature("net", "peer_addr"),
            (vec![named("TcpStream")], string_io)
        );
        assert_eq!(
            signature("net", "shutdown"),
            (
                vec![named("TcpStream")],
                generic("Result", vec![Type::Void, io_error()])
            )
        );
    }

    /// Perspective 17: `std::net`'s async surface.
    #[test]
    fn p17_net_async_signatures() {
        let stream_io = generic("Result", vec![named("TcpStream"), io_error()]);
        let string_io = generic("Result", vec![Type::String, io_error()]);
        let void_io = generic("Result", vec![Type::Void, io_error()]);
        assert_eq!(
            signature("net", "connect_async"),
            (vec![Type::String], generic("Task", vec![stream_io.clone()]))
        );
        assert_eq!(
            signature("net", "accept_async"),
            (vec![named("TcpListener")], generic("Task", vec![stream_io]))
        );
        assert_eq!(
            signature("net", "read_async"),
            (
                vec![named("TcpStream"), Type::I64],
                generic("Task", vec![string_io])
            )
        );
        assert_eq!(
            signature("net", "write_async"),
            (
                vec![named("TcpStream"), Type::String],
                generic("Task", vec![void_io])
            )
        );
    }

    /// Perspective 18: `std::parallel::map` — the only signature using both
    /// `Generic` and `Fn`, and the only one whose parameters were three separate
    /// combination variants (`FrozenI64Array`, `I64Mapper`, `TaskI64Array`).
    #[test]
    fn p18_parallel_map_signature() {
        assert_eq!(
            signature("parallel", "map"),
            (
                vec![
                    generic("FrozenArray", vec![Type::I64]),
                    Type::Fn(vec![Type::I64], Box::new(Type::I64), None),
                ],
                generic("Task", vec![Type::Array(Box::new(Type::I64))])
            )
        );
    }

    /// Perspective 19: `std::io` functions carry the `Printable` marker and return
    /// void. Their parameter is deliberately not lowerable.
    #[test]
    fn p19_io_signatures_are_printable_to_void() {
        for name in ["println", "print", "eprintln"] {
            let StdItemKind::Function {
                params,
                return_type,
            } = item("io", name).expect("io function").kind
            else {
                panic!("std::io::{name} is a function");
            };
            assert_eq!(params, &[StdType::Printable], "std::io::{name} parameters");
            assert_eq!(return_type, StdType::Void, "std::io::{name} return type");
        }
    }

    /// Perspective 20: the schema's type items are unchanged by the refactor —
    /// arity and builtin name still resolve for every declared type.
    #[test]
    fn p20_type_items_survive() {
        assert_eq!(type_item("collections", "Array"), Some((1, "Array")));
        assert_eq!(type_item("collections", "Map"), Some((2, "Map")));
        assert_eq!(type_item("option", "Option"), Some((1, "Option")));
        assert_eq!(type_item("result", "Result"), Some((2, "Result")));
        assert_eq!(type_item("net", "TcpListener"), Some((0, "TcpListener")));
        assert_eq!(type_item("net", "TcpStream"), Some((0, "TcpStream")));
    }

    /// Perspective 21: the module list and its item counts are what the rest of
    /// the compiler expects. A module accidentally dropped while rewriting the
    /// table would otherwise show up only as a missing-import diagnostic.
    #[test]
    fn p21_module_surface_is_complete() {
        let names: Vec<&str> = STDLIB_SCHEMA.iter().map(|m| m.name).collect();
        assert_eq!(
            names,
            vec![
                "text",
                "collections",
                "option",
                "result",
                "io",
                "time",
                "env",
                "fs",
                "net",
                "parallel",
                "path"
            ]
        );
        for (name, count) in [
            ("text", 1),
            ("collections", 4),
            ("option", 1),
            ("result", 1),
            ("io", 4),
            ("time", 1),
            ("env", 5),
            ("fs", 9),
            ("net", 12),
            ("parallel", 1),
            ("path", 6),
        ] {
            assert_eq!(
                module(name).expect("module exists").items.len(),
                count,
                "std::{name} item count"
            );
        }
    }

    /// Perspective 22: lowering is pure — the same schema type always produces
    /// an equal AST type, and distinct shapes stay distinct.
    #[test]
    fn p22_lowering_is_pure_and_injective_on_shape() {
        let ty = StdType::Task(&STRING_IO);
        assert_eq!(ty.to_ast_type(), ty.to_ast_type());
        assert_ne!(ast(STRING_IO), ast(VOID_IO));
        assert_ne!(ast(STRING_IO), ast(StdType::Task(&STRING_IO)));
        assert_ne!(ast(LISTENER_IO), ast(STREAM_IO));
    }
}

/// Allocation shape of the resolved collection API. Callers must establish
/// bundled owner identity before using this spelling-only classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CollectionAllocation {
    EmptyArray,
    RepeatedArray,
    EmptyMap,
}

pub(crate) fn collection_allocation(owner: &str, method: &str) -> Option<CollectionAllocation> {
    use CollectionAllocation::*;
    match (owner, method) {
        ("Array", "new") => Some(EmptyArray),
        ("Array", "with_len") => Some(RepeatedArray),
        ("Map", "new") => Some(EmptyMap),
        _ => None,
    }
}

/// The source-backed empty constructor is the only Array call whose omitted
/// element type can be supplied by the surrounding expression.
pub(crate) fn is_empty_array_constructor(method: &str) -> bool {
    array_storage_flow(method, 0, true) == Some(crate::semantic::intrinsics::StorageFlow::Empty)
}

/// Storage summaries for the bundled Array API across compilation-unit
/// boundaries. These describe element flow, not method dispatch: signatures
/// and implementations still come from the bundled declaration. The checker
/// records a summary only for a resolved Array call with this arity.
/// Methods that invoke callbacks (such as sort_by) retain ordinary call analysis.
pub(crate) fn array_storage_flow(
    method: &str,
    arity: usize,
    is_static: bool,
) -> Option<crate::semantic::intrinsics::StorageFlow> {
    use crate::semantic::intrinsics::StorageFlow::*;
    Some(match (is_static, method, arity) {
        (true, "new", 0) => Empty,
        (true, "with_len", 2) => ArgumentToResult(1),
        (false, "push" | "fill", 1) => StoreArgument(0),
        (false, "insert", 2) => StoreArgument(1),
        (false, "pop" | "freeze", 0) | (false, "remove", 1) | (false, "slice", 2) => {
            ReceiverToResult
        }
        (false, "concat", 1) => ReceiverAndArgumentToResult(0),
        (false, "len" | "is_empty" | "sort" | "to_string", 0)
        | (false, "index_of" | "contains" | "content_equals" | "join", 1)
        | (false, "swap", 2) => NoElements,
        _ => return None,
    })
}

/// Assign only representation metadata and derive a forwarding optimization
/// from the actual bundled body, never from a public method's spelling.
pub(crate) fn attach_array_storage(program: &mut crate::parser::ast::Program) {
    use crate::parser::ast::{Expr, Item, Stmt, Type};
    for item in &mut program.items {
        let Item::Class(class) = item else { continue };
        if class.name != "Array" {
            continue;
        }
        assert_eq!(
            class.type_params.len(),
            1,
            "array storage has one element type"
        );
        class.abi_storage = Some(Type::Array(Box::new(Type::Named(
            class.type_params[0].clone(),
        ))));
        for method in &mut class.methods {
            let append = !method.is_static()
                && method.constraint.is_none()
                && method.return_type == Type::Void
                && method.params.len() == 1
                && method.params[0].ty == Type::Named(class.type_params[0].clone())
                && method.params[0].mode == crate::parser::ast::ParamMode::Value
                && matches!(method.body.stmts.as_slice(), [Stmt::Let(index), Stmt::Expr(resize), Stmt::IndexAssign(store)]
                    if !index.mutable && index.name != method.params[0].name && index.name != "self"
                        && index.ty.as_ref().is_none_or(|ty| *ty == Type::I64)
                        && matches!(&index.init, Expr { kind: ExprKind::MethodCall { data: call }, span: _call_span, id: _call_id, .. }
                            if matches!(&call.object, Expr { kind: ExprKind::Var { name }, .. } if name == "self")
                                && call.method.kind() == crate::semantic::intrinsics::MethodName::AbiLen && call.args.is_empty())
                        && matches!(&resize.expr, Expr { kind: ExprKind::MethodCall { data: call }, span: _call_span, id: _call_id, .. }
                            if matches!(&call.object, Expr { kind: ExprKind::Var { name }, .. } if name == "self")
                                && call.method.kind() == crate::semantic::intrinsics::MethodName::AbiResize && call.args.len() == 1
                                && call.args[0].mode == crate::parser::ast::CallArgMode::Value
                                && matches!(&call.args[0].expr, Expr { kind: ExprKind::Binary { data: sum },   .. }
                                    if sum.op == crate::parser::ast::BinOp::Add
                                        && matches!(&sum.lhs, Expr { kind: ExprKind::Var { name }, .. } if name == &index.name)
                                        && matches!(&sum.rhs, Expr { kind: ExprKind::Integer { value: 1 }, .. })))
                        && matches!(&store.array, Expr { kind: ExprKind::Var { name }, .. } if name == "self")
                        && matches!(&store.index, Expr { kind: ExprKind::Var { name }, .. } if name == &index.name)
                        && matches!(&store.value, Expr { kind: ExprKind::Var { name }, .. } if name == &method.params[0].name));
            let length = !method.is_static()
                && method.params.is_empty()
                && method.return_type == Type::I64
                && matches!(method.body.stmts.as_slice(), [Stmt::Return(statement)]
                    if matches!(&statement.value, Some(Expr { kind: ExprKind::MethodCall { data: call }, span: _call_span, id: _call_id, .. })
                        if matches!(&call.object, Expr { kind: ExprKind::Var { name }, .. } if name == "self")
                            && call.method.kind() == crate::semantic::intrinsics::MethodName::AbiLen && call.args.is_empty()));
            method.array_body_optimization = if append {
                crate::parser::ast::ArrayBodyOptimization::Append
            } else if length {
                crate::parser::ast::ArrayBodyOptimization::Length
            } else {
                crate::parser::ast::ArrayBodyOptimization::None
            };
        }
    }
}

#[cfg(test)]
mod source_forwarding_tests {
    #[test]
    fn array_append_expansion_is_derived_from_body_not_name() {
        let body =
            "let index = self.__abi_len(); self.__abi_resize(index + 1); self[index] = value;";
        for (declaration, expected) in [
            (format!("pub fn append(self, value: T) {{ {body} }}"), true),
            (
                format!(
                    "pub fn push(self, value: T) {{ {} }}",
                    body.replace("+ 1", "+ 2")
                ),
                false,
            ),
            (
                format!("pub fn push(self, value: T) {{ println(1); {body} }}"),
                false,
            ),
            (
                format!("pub fn push(self, value: T) {{ yield(); {body} }}"),
                false,
            ),
            (format!("pub fn push(self, value: i64) {{ {body} }}"), false),
            (
                format!(
                    "pub fn push(self, value: T) {{ {} }}",
                    body.replace("let index", "let mut index")
                ),
                false,
            ),
        ] {
            let source = format!("class Array<T> {{ {declaration} }}");
            let (mut program, errors) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(errors.is_empty(), "{errors:?}");
            super::attach_array_storage(&mut program);
            let crate::parser::ast::Item::Class(class) = &program.items[0] else {
                panic!()
            };
            assert_eq!(
                (class.methods[0].array_body_optimization
                    == crate::parser::ast::ArrayBodyOptimization::Append),
                expected,
                "{declaration}"
            );
        }
    }

    #[test]
    fn array_length_forwarding_is_derived_from_body_not_name() {
        let source = r#"
class Array<T> {
    pub fn count(self) -> i64 { return self.__abi_len(); }
    pub fn len(self) -> i64 { return 7; }
    pub fn effect(self) -> i64 { println(1); return self.__abi_len(); }
    pub fn argument(self, x: i64) -> i64 { return self.__abi_len(); }
    pub fn suspended(self) -> i64 { yield(); return self.__abi_len(); }
}
"#;
        let (mut program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        super::attach_array_storage(&mut program);
        let crate::parser::ast::Item::Class(class) = &program.items[0] else {
            panic!()
        };
        let forwarded: Vec<_> = class
            .methods
            .iter()
            .filter(|method| {
                method.array_body_optimization == crate::parser::ast::ArrayBodyOptimization::Length
            })
            .map(|method| method.name.as_str())
            .collect();
        assert_eq!(forwarded, ["count"]);
    }
}
