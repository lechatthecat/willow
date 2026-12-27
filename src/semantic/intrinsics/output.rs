//! Console output identity, resolved at source-name and persisted-symbol boundaries.
use crate::semantic::ids::{FunctionId, TypeId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum OutputBuiltin {
    Print,
    Println,
    Eprintln,
    Eprint,
}

impl OutputBuiltin {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "print" => Some(Self::Print),
            "println" => Some(Self::Println),
            "eprintln" => Some(Self::Eprintln),
            "eprint" => Some(Self::Eprint),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Print => "print",
            Self::Println => "println",
            Self::Eprintln => "eprintln",
            Self::Eprint => "eprint",
        }
    }

    pub(crate) fn newline(self) -> bool {
        match self {
            Self::Print | Self::Eprint => false,
            Self::Println | Self::Eprintln => true,
        }
    }

    pub(crate) fn stderr(self) -> bool {
        matches!(self, Self::Eprint | Self::Eprintln)
    }

    pub(crate) fn from_newline(newline: bool) -> Self {
        if newline { Self::Println } else { Self::Print }
    }

    pub(crate) fn function_id(self) -> FunctionId {
        FunctionId::method(TypeId::local("$output"), self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::lower::{SemanticFacts, lower_program, lower_program_with};
    use crate::ir::typed_ast::{HirExprKind, HirProgram};
    use crate::lexer::Lexer;
    use crate::parser::{Parser, ast::Program};
    use crate::semantic::TypeChecker;
    use crate::semantic::ids::SymbolInterner;

    fn parse(source: &str) -> Program {
        let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        program
    }

    fn flags(hir: &HirProgram) -> Vec<bool> {
        hir.functions
            .iter()
            .flat_map(|f| &f.body)
            .flat_map(|s| s.child_exprs())
            .flat_map(|e| e.walk_postorder(true))
            .filter_map(|e| match e.kind {
                HirExprKind::Print { newline, .. } => Some(newline),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn output_identity_roundtrip_and_user_names() {
        for output in [
            OutputBuiltin::Print,
            OutputBuiltin::Println,
            OutputBuiltin::Eprintln,
            OutputBuiltin::Eprint,
        ] {
            assert_eq!(OutputBuiltin::from_name(output.name()), Some(output));
            if !output.stderr() {
                assert_eq!(OutputBuiltin::from_newline(output.newline()), output);
            } else {
                assert_eq!(output.newline(), output == OutputBuiltin::Eprintln);
            }
            let encoded = {
                let symbols = SymbolInterner::new();
                let _guard = symbols.enter();
                let id = output.function_id();
                assert_eq!(id.output(), Some(output));
                assert_eq!(FunctionId::free(output.name()).output(), None);
                assert_eq!(
                    FunctionId::method(TypeId::local("Printer"), output.name()).output(),
                    None
                );
                assert_eq!(id.in_namespace("user").output(), None);
                serde_json::to_string(&id).unwrap()
            };
            let symbols = SymbolInterner::new();
            let _guard = symbols.enter();
            let restored: FunctionId = serde_json::from_str(&encoded).unwrap();
            assert_eq!(restored.output(), Some(output));
            assert_eq!(restored, output.function_id());
        }
        assert_eq!(OutputBuiltin::from_name("sprintln"), None);
        assert_eq!(
            FunctionId::method(TypeId::local("$output"), "other").output(),
            None
        );
    }

    #[test]
    fn output_identity_checked_aliases_and_scalars() {
        for (imports, print, println) in [
            ("", "print", "println"),
            ("", "std::io::print", "std::io::println"),
            ("import std::io;", "io::print", "io::println"),
            ("import std::io as out;", "out::print", "out::println"),
            (
                "import std::io::print as write; import std::io::println as line;",
                "write",
                "line",
            ),
            // The local spelling deliberately promises the opposite newline behavior.
            (
                "import std::io::print as println; import std::io::println as print;",
                "println",
                "print",
            ),
        ] {
            for argument in ["42", "2.5", "true", "\"hello\"", "\"\"", "\"日本語\""] {
                let source = format!(
                    "{imports} fn main() {{ {print}({argument}); {println}({argument}); }}"
                );
                let program = parse(&source);
                let mut checker = TypeChecker::new();
                checker.check_program(&program);
                assert!(checker.errors.is_empty(), "{source}: {:?}", checker.errors);
                let (hir, errors) =
                    lower_program_with(&program, &SemanticFacts::from_checker(&checker));
                assert!(errors.is_empty(), "{source}: {errors:?}");
                assert_eq!(flags(&hir), [false, true], "{source}");
            }
        }
    }

    #[test]
    fn output_identity_standalone_and_shadowing() {
        for source in [
            "fn main() { print(1); println(2); }",
            "fn main() { std::io::print(1); std::io::println(2); }",
        ] {
            let (hir, errors) = lower_program(&parse(source));
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(flags(&hir), [false, true]);
        }
        for source in [
            "fn print(n: i64) -> i64 { return n; } fn println(n: i64) -> i64 { return n; } fn main() { print(1); println(2); }",
            "fn main() { let print = |n: i64| n; let println = |n: i64| n; print(1); println(2); }",
        ] {
            let (hir, errors) = lower_program(&parse(source));
            assert!(errors.is_empty(), "{errors:?}");
            assert!(flags(&hir).is_empty());
        }
    }

    #[test]
    fn multi_output_nested_display_has_one_conversion_per_argument() {
        for depth in [1, 8, 32] {
            let mut argument = "new Record()".to_string();
            for _ in 0..depth {
                argument =
                    format!("(|| -> Record {{ println({argument}); return new Record(); }})()");
            }
            let source = format!(
                "class Record {{ pub fn to_string(self) -> String {{ return \"record\"; }} }} fn main() {{ println({argument}); }}"
            );
            let program = parse(&source);
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            assert_eq!(checker.output_conversions.len(), depth + 1);
            let (hir, errors) =
                lower_program_with(&program, &SemanticFacts::from_checker(&checker));
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(flags(&hir).len(), depth + 1);
            eprintln!(
                "nested_output_depth={depth} conversions={}",
                checker.output_conversions.len()
            );
        }
    }

    #[test]
    fn multi_output_invalid_arguments_keep_individual_spans() {
        let source =
            "fn noop() {} fn main() { let callback = || 1; println(7, callback, true, noop()); }";
        let program = parse(source);
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        let errors: Vec<_> = checker
            .errors
            .iter()
            .filter(|e| e.code == crate::diagnostics::ErrorCode::E1402)
            .collect();
        assert_eq!(errors.len(), 2, "{:?}", checker.errors);
        let spans: Vec<_> = errors
            .iter()
            .map(|e| {
                let span = e.labels[0].span;
                &source[span.start..span.end]
            })
            .collect();
        // Call-expression spans identify the callee token in the parser.
        assert_eq!(spans, ["callback", "noop"]);
    }

    #[test]
    fn multi_output_zero_many_aliases_lower_every_operand() {
        for source in [
            "fn main() { print(); println(); print(1, true, 2.0); println(1, true, 2.0); }",
            "import std::io::{print, println}; fn main() { print(); println(); print(1, true, 2.0); println(1, true, 2.0); }",
        ] {
            let program = parse(source);
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            let (hir, errors) =
                lower_program_with(&program, &SemanticFacts::from_checker(&checker));
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(flags(&hir), [false, true, false, true]);
            let counts: Vec<_> = hir
                .functions
                .iter()
                .flat_map(|f| &f.body)
                .flat_map(|s| s.child_exprs())
                .flat_map(|e| e.walk_postorder(true))
                .filter_map(|e| match &e.kind {
                    HirExprKind::Print { values, .. } => Some(values.len()),
                    _ => None,
                })
                .collect();
            assert_eq!(counts, [0, 0, 3, 3]);
        }
    }

    #[test]
    fn output_identity_diagnostics_preserved() {
        for (source, message) in [
            ("fn main() { print<i64>(1); }", "remove the type arguments"),
            ("fn main() { let n = 1; println(&n); }", "remove `&`"),
            (
                "fn main() { let p = println; }",
                "concrete callback signature",
            ),
        ] {
            let program = parse(source);
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            assert!(
                format!("{:?}", checker.errors).contains(message),
                "{source}: {:?}",
                checker.errors
            );
        }
    }
    #[test]
    fn output_streams_share_lock_effect_classification() {
        let mut expected = None;
        for name in ["print", "println", "eprint", "eprintln"] {
            let source = format!(
                "fn main() {{ let m = Mutex<i64>::new(0); lock m as value {{ {name}(value); }} }}"
            );
            let program = parse(&source);
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            let codes: Vec<_> = checker.errors.iter().map(|e| e.code).collect();
            if let Some(expected) = &expected {
                assert_eq!(&codes, expected, "{source}");
            } else {
                expected = Some(codes);
            }
        }
    }
}
