use super::Parser;
use super::ast::*;
use crate::diagnostics::{Diagnostic, ErrorCode};
use crate::lexer::token::TokenKind;

#[willow_continuations::parser]
impl Parser<'_> {
    pub(super) fn parse_type(&mut self) -> Result<Type, Diagnostic> {
        enum Frame {
            Generic(String, Vec<Type>),
            Reference(bool),
            FixedArray,
            Tuple(Vec<Type>),
            Params(bool, Vec<Type>),
            Return(bool, Vec<Type>),
        }
        fn callable(closure: bool, params: Vec<Type>, ret: Type) -> Type {
            if closure {
                Type::Closure(params, Box::new(ret), None)
            } else {
                Type::Fn(params, Box::new(ret), None)
            }
        }
        fn generic(name: String, mut args: Vec<Type>) -> Type {
            if crate::parser::ast::SEND_ONLY_BUILTINS.contains(&name.as_str()) {
                args = args
                    .iter()
                    .map(|arg| arg.with_callable_kind(true))
                    .collect();
            }
            if name == "JoinHandle" && args.len() == 1 {
                Type::Generic("Task".into(), args)
            } else {
                Type::Generic(name, args)
            }
        }
        let mut frames = Vec::new();
        loop {
            let type_start = self.current_span();
            if let TokenKind::I8
            | TokenKind::I16
            | TokenKind::I32
            | TokenKind::U16
            | TokenKind::U32
            | TokenKind::U64
            | TokenKind::Char
            | TokenKind::U8
            | TokenKind::I64
            | TokenKind::F64
            | TokenKind::Bool = self.peek_kind()
            {
                let name = match self.peek_kind() {
                    TokenKind::I8 => "i8",
                    TokenKind::I16 => "i16",
                    TokenKind::I32 => "i32",
                    TokenKind::U16 => "u16",
                    TokenKind::U32 => "u32",
                    TokenKind::U64 => "u64",
                    TokenKind::Char => "char",
                    TokenKind::U8 => "u8",
                    TokenKind::I64 => "i64",
                    TokenKind::F64 => "f64",
                    _ => "bool",
                };
                self.type_uses.push(TypeUse {
                    lexical_self: false,
                    name: name.into(),
                    span: type_start,
                });
            }
            let mut value = match self.peek_kind().clone() {
                TokenKind::Ampersand if matches!(frames.last(), Some(Frame::Params(..))) => {
                    self.advance();
                    let mutable = self.eat(TokenKind::Mut);
                    frames.push(Frame::Reference(mutable));
                    continue;
                }
                TokenKind::LBracket => {
                    self.advance();
                    frames.push(Frame::FixedArray);
                    continue;
                }
                TokenKind::I8 => {
                    self.advance();
                    Type::I8
                }
                TokenKind::I16 => {
                    self.advance();
                    Type::I16
                }
                TokenKind::I32 => {
                    self.advance();
                    Type::I32
                }
                TokenKind::U16 => {
                    self.advance();
                    Type::U16
                }
                TokenKind::U32 => {
                    self.advance();
                    Type::U32
                }
                TokenKind::U64 => {
                    self.advance();
                    Type::U64
                }
                TokenKind::Char => {
                    self.advance();
                    Type::Char
                }
                TokenKind::U8 => {
                    self.advance();
                    Type::U8
                }
                TokenKind::I64 => {
                    self.advance();
                    Type::I64
                }
                TokenKind::F64 => {
                    self.advance();
                    Type::F64
                }
                TokenKind::Bool => {
                    self.advance();
                    Type::Bool
                }
                TokenKind::LParen if self.peek_kind_at(1) == &TokenKind::RParen => {
                    self.advance();
                    self.advance();
                    Type::Void
                }
                TokenKind::LParen => {
                    self.advance();
                    frames.push(Frame::Tuple(Vec::new()));
                    continue;
                }
                // `fn(...) -> R` is the one function-value type. Written
                // annotations start as the task-local kind; the positions
                // that require Send (async signatures, Send-only builtin
                // arguments) re-kind it to the shareable one.
                TokenKind::Fn => {
                    self.advance();
                    self.expect(TokenKind::LParen)?;
                    if !self.check(TokenKind::RParen) && !self.at_eof() {
                        frames.push(Frame::Params(true, Vec::new()));
                        continue;
                    }
                    self.expect(TokenKind::RParen)?;
                    if self.eat(TokenKind::Arrow) {
                        frames.push(Frame::Return(true, Vec::new()));
                        continue;
                    }
                    callable(true, Vec::new(), Type::Void)
                }
                TokenKind::Ident(name)
                    if name == "closure" && self.peek_kind_at(1) == &TokenKind::LParen =>
                {
                    return Err(self
                        .err(
                            ErrorCode::E0102,
                            "`closure(...)` is no longer a type; write `fn(...)`",
                        )
                        .with_help(
                            "`fn(T) -> R` accepts both named functions and capturing lambdas",
                        ));
                }
                TokenKind::Ident(ref name) if name == "Self" => {
                    if !self.in_self_signature {
                        return Err(self.err(
                            ErrorCode::E0102,
                            "`Self` is only valid in method parameter and return types",
                        ));
                    }
                    let owner = self
                        .signature_self
                        .clone()
                        .expect("method signature has an owner");
                    self.advance();
                    if matches!(self.peek_kind(), TokenKind::Lt | TokenKind::ColonColon) {
                        return Err(self.err(ErrorCode::E0102, "`Self` already includes its owner's type arguments and cannot be qualified"));
                    }
                    let (Type::Named(name) | Type::Generic(name, _)) = owner.as_ref() else {
                        unreachable!()
                    };
                    self.type_uses.push(TypeUse {
                        lexical_self: true,
                        name: name.clone(),
                        span: type_start,
                    });
                    owner.as_ref().clone()
                }
                TokenKind::Ident(name) => {
                    self.advance();
                    let mut parts = vec![name];
                    while self.eat(TokenKind::ColonColon) {
                        parts.push(self.expect_ident()?);
                    }
                    let name = parts.join("::");
                    self.type_uses.push(TypeUse {
                        lexical_self: false,
                        name: name.clone(),
                        span: type_start.to(self.tokens[self.pos - 1].span),
                    });
                    if self.eat(TokenKind::Lt) {
                        if !self.at_type_gt() && !self.at_eof() {
                            frames.push(Frame::Generic(name, Vec::new()));
                            continue;
                        }
                        self.expect_type_gt()?;
                        generic(name, Vec::new())
                    } else if name == "String" {
                        Type::String
                    } else if name == "void" {
                        Type::Void
                    } else {
                        Type::Named(name)
                    }
                }
                _ => {
                    return Err(self.err_structural(
                        "expected type (`i64`, `f64`, `bool`, `void`, `fn(...)`, or type name)",
                    ));
                }
            };
            loop {
                while self.eat(TokenKind::Question) {
                    value = Type::Generic("Option".into(), vec![value]);
                }
                match frames.pop() {
                    None => return Ok(value),
                    Some(Frame::Reference(mutable)) => {
                        value = Type::Reference(Box::new(value), mutable);
                    }
                    Some(Frame::FixedArray) => {
                        self.expect(TokenKind::Semicolon)?;
                        let TokenKind::Integer(size) = self.peek_kind().clone() else {
                            return Err(
                                self.err_structural("expected a non-negative integer array length")
                            );
                        };
                        if size < 0 {
                            return Err(self.err_structural("array length must be non-negative"));
                        }
                        self.advance();
                        self.expect(TokenKind::RBracket)?;
                        value = Type::FixedArray(Box::new(value), size as u64);
                    }
                    Some(Frame::Return(closure, params)) => {
                        value = callable(closure, params, value);
                        let bound = self.parse_effect_clause()?;
                        if let Some(clause) = &bound
                            && !clause.callbacks.is_empty()
                        {
                            return Err(self.err(ErrorCode::E0102, "callback names in `uses` require named declaration parameters")
                                .with_help("write the callback-dependent clause on a function or method declaration"));
                        }
                        if let Type::Fn(_, _, slot) | Type::Closure(_, _, slot) = &mut value {
                            *slot = bound;
                        }
                    }
                    Some(Frame::Tuple(mut args)) => {
                        args.push(value);
                        let comma = self.eat(TokenKind::Comma);
                        if comma && !self.check(TokenKind::RParen) && !self.at_eof() {
                            frames.push(Frame::Tuple(args));
                            break;
                        }
                        self.expect(TokenKind::RParen)?;
                        if args.len() == 1 && !comma {
                            value = args
                                .pop()
                                .expect("the parenthesized type has exactly one argument");
                        } else {
                            self.tuple_arities.insert(args.len());
                            value = Type::Generic(super::tuples::name(args.len()), args);
                        }
                    }
                    Some(Frame::Generic(name, mut args)) => {
                        args.push(value);
                        if self.eat(TokenKind::Comma) && !self.at_type_gt() && !self.at_eof() {
                            frames.push(Frame::Generic(name, args));
                            break;
                        }
                        self.expect_type_gt()?;
                        value = generic(name, args);
                    }
                    Some(Frame::Params(closure, mut params)) => {
                        params.push(value);
                        if self.eat(TokenKind::Comma)
                            && !self.check(TokenKind::RParen)
                            && !self.at_eof()
                        {
                            frames.push(Frame::Params(closure, params));
                            break;
                        }
                        self.expect(TokenKind::RParen)?;
                        if self.eat(TokenKind::Arrow) {
                            frames.push(Frame::Return(closure, params));
                            break;
                        }
                        value = callable(closure, params, Type::Void);
                    }
                }
            }
        }
    }
}

impl Parser<'_> {
    pub(super) fn signature_owner(name: &str, parameters: &[String]) -> std::rc::Rc<Type> {
        std::rc::Rc::new(if parameters.is_empty() {
            Type::Named(name.into())
        } else {
            Type::Generic(
                name.into(),
                parameters.iter().cloned().map(Type::Named).collect(),
            )
        })
    }

    pub(super) fn expect_type_ident(&mut self) -> Result<String, Diagnostic> {
        if matches!(self.peek_kind(), TokenKind::Ident(name) if name == "Self") {
            return Err(self.err(
                ErrorCode::E0102,
                "`Self` is reserved for the enclosing method's type",
            ));
        }
        self.expect_ident()
    }
}

#[cfg(test)]
mod tests {
    use crate::{diagnostics::Diagnostic, lexer::Lexer, parser::Parser, semantic::TypeChecker};

    #[test]
    fn generic_closer_touching_equals_regression() {
        for ty in ["Option<i64>", "Option<Option<i64>>"] {
            let source = format!("fn main() {{ let x: {ty}= None; }}");
            let (_, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{source}: {errors:?}");
        }
    }

    fn check(source: &str) -> Vec<Diagnostic> {
        let source = format!("import std::collections::Array; {source}");
        let tokens = Lexer::new(&source).tokenize().unwrap();
        let (program, errors) = Parser::new(tokens).parse();
        if !errors.is_empty() {
            return errors;
        }
        let mut checker = TypeChecker::new();
        crate::register_prelude(&mut checker).unwrap();
        checker.check_program(&program);
        checker
            .errors
            .into_iter()
            .filter(|diagnostic| diagnostic.severity == crate::diagnostics::Severity::Error)
            .collect()
    }

    #[test]
    fn unit_task_annotation_has_no_cascades() {
        let errors = check(
            "fn work() {} fn main() { let ts: Array<Task<()>> = []; ts.push(spawn work()); for t in ts { t.join(); } }",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn frozen_iteration_object_elements_have_no_cascades() {
        let errors = check(
            "class Cell { pub n: i64; pub init(self) { self.n = 1; } } fn main() { let edits = [new Cell()].freeze(); for e in edits { println(e.n); } }",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn unit_type_spellings_and_positions() {
        for source in [
            "fn main() -> () {}",
            "fn main() -> void {}",
            "fn main() -> () { yield(); }",
            "fn work() -> () {} fn main() { let t: Task<()> = spawn work(); t.join(); }",
            "fn work() {} fn main() { let t: Task<void> = spawn work(); t.join(); }",
            "fn work() {} fn main() { let t: JoinHandle<()> = spawn work(); t.join(); }",
            "fn consume(t: Task<()>) {} fn main() {}",
            "fn consume(ts: Array<Task<()>>) {} fn main() {}",
            "fn consume(ts: Array<Array<Task<()>>>) {} fn main() {}",
            "fn work() {} fn main() { let f: fn() -> () = work; f(); }",
            "fn consume(f: fn() -> ()) {} fn main() {}",
            "fn consume(f: fn(Task<()>) -> ()) {} fn main() {}",
            "fn consume(t: Task< ( /* empty */ ) >) {} fn main() {}",
            "fn consume(t: Task<(),>) {} fn main() {}",
        ] {
            let errors = check(source);
            assert!(errors.is_empty(), "{source}: {errors:?}");
        }
    }

    #[test]
    fn malformed_tuple_type_is_rejected() {
        for ty in ["(,)", "(i64,, bool)", "(i64, bool,,)"] {
            let errors = check(&format!("fn consume(t: {ty}) {{}} fn main() {{}}"));
            assert!(!errors.is_empty(), "{ty}");
            assert!(errors[0].message.contains("`void`"), "{ty}: {errors:?}");
            assert!(!errors[0].message.contains("`()`"), "{ty}: {errors:?}");
        }
    }

    #[test]
    fn invalid_iteration_keeps_independent_errors() {
        for (ty, help) in [
            ("FrozenMap<i64, i64>", "values.get(key)"),
            ("i64", "Array<T>"),
        ] {
            for use_item in [
                "println(item.field);",
                "item.method();",
                "let x: bool = item;",
                "for nested in item { println(nested); }",
            ] {
                let source = format!(
                    "fn consume(values: {ty}) {{ for item in values {{ {use_item} missing(); }} }} fn main() {{}}"
                );
                let errors = check(&source);
                assert_eq!(errors.len(), 2, "{source}: {errors:?}");
                assert!(
                    errors[0].helps.iter().any(|text| text.contains(help)),
                    "{errors:?}"
                );
                assert!(errors[1].message.contains("missing"), "{errors:?}");
            }
        }
    }

    #[test]
    fn frozen_iteration_map_policy_and_immutability() {
        for ty in ["Map<i64, i64>", "FrozenMap<i64, i64>"] {
            for expr in ["values", "holder.values"] {
                let source = format!(
                    "class Holder {{ pub values: {ty}; }} fn visit(values: {ty}, holder: Holder) {{ for item in {expr} {{}} }} fn main() {{}}"
                );
                let source = if ty.starts_with("Map<") {
                    format!("import std::collections::Map; {source}")
                } else {
                    source
                };
                let errors = check(&source);
                if ty.starts_with("Map<") {
                    // Mutable maps iterate over an entry snapshot.
                    assert!(errors.is_empty(), "{source}: {errors:?}");
                    continue;
                }
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert!(errors[0].message.contains("cannot iterate"));
                assert!(errors[0].helps[0].contains("keep keys in an array"));
                assert!(!errors[0].helps[0].contains("bind"));
            }
        }
        for body in ["x = 2;", "values.push(2);", "values[0] = 2;"] {
            let errors = check(&format!(
                "fn visit(values: FrozenArray<i64>) {{ for x in values {{ {body} }} }} fn main() {{}}"
            ));
            assert!(!errors.is_empty(), "{body}");
            assert!(!errors.iter().any(|e| e.message.contains("cannot iterate")));
        }
    }

    #[test]
    fn bare_task_declaration_does_not_cascade() {
        let errors = check(
            "fn work() {} fn main() { let ts: Array<Task> = []; ts.push(spawn work()); for t in ts { t.join(); } }",
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
    }

    #[test]
    fn invalid_annotations_and_await_keep_independent_errors() {
        for (source, messages) in [
            (
                "fn main() { let t: Task = unknown(); t.join(); }",
                vec![
                    "type `Task` requires type arguments",
                    "cannot find function `unknown`",
                ],
            ),
            (
                "fn main() { let t: Task = 1; t.join(); }",
                vec!["type `Task` requires type arguments"],
            ),
            (
                "fn main() -> i64 { let t: Task = 1; return t.join(); }",
                vec!["type `Task` requires type arguments"],
            ),
            (
                "fn main() { missing.join(); }",
                vec!["cannot find variable `missing`"],
            ),
        ] {
            let errors = check(source);
            assert_eq!(errors.len(), messages.len(), "{source}: {errors:?}");
            for (error, message) in errors.iter().zip(messages) {
                assert!(error.message.contains(message), "{errors:?}");
            }
        }
    }

    #[test]
    fn unit_alias_has_identical_type_tree() {
        for (unit, void) in [
            ("()", "void"),
            ("Task<()>", "Task<void>"),
            ("Array<Task<()>>", "Array<Task<void>>"),
            ("fn() -> ()", "fn() -> void"),
            ("fn(Task<()>) -> ()", "fn(Task<void>) -> void"),
            ("()?", "void?"),
        ] {
            let parse = |text| {
                Parser::new(Lexer::new(text).tokenize().unwrap())
                    .parse_type()
                    .unwrap()
            };
            assert_eq!(parse(unit), parse(void), "{unit}");
        }
    }

    #[test]
    fn unit_type_parser_work_scales_linearly() {
        use crate::parser::PARSER_TOKEN_READS;
        for deep in [false, true] {
            let mut samples = Vec::new();
            for count in [8, 16, 32, 64] {
                let source = if deep {
                    format!(
                        "fn consume(t: {}Task<()>{}) {{}}",
                        "Array<".repeat(count),
                        ">".repeat(count)
                    )
                } else {
                    format!(
                        "fn main() {{ {} }}",
                        "let ts: Array<Task<()>> = [];".repeat(count)
                    )
                };
                let tokens = Lexer::new(&source).tokenize().unwrap();
                PARSER_TOKEN_READS.with(|reads| reads.set(0));
                let (_, errors) = Parser::new(tokens).parse();
                assert!(errors.is_empty(), "{errors:?}");
                samples.push((count, PARSER_TOKEN_READS.with(|reads| reads.get())));
            }
            let slope = (samples[1].1 - samples[0].1) / 8;
            for pair in samples.windows(2) {
                assert_eq!(pair[1].1 - pair[0].1, slope * (pair[1].0 - pair[0].0));
            }
            eprintln!("unit types deep={deep}: {samples:?}");
        }
    }
}
