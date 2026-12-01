//! Task joins: `await join(t0, t1, ...)` waits for every task and returns
//! their results as a tuple.
//!
//! Each arity used in a file gets one hidden async function,
//! `$join<N>(t0: Task<T0>, ...) -> (T0, ...)`, whose body awaits the tasks in
//! argument order. The call evaluates every operand first, so
//! `join(spawn a(), spawn b())` starts both tasks before waiting for either,
//! and awaiting the hidden function runs it inside the awaiting task. The `$`
//! prefix cannot be spelled by a source identifier.
//!
//! A file that declares, imports or binds its own `join` keeps its meaning:
//! only an otherwise unbound `join(...)` call with two or more arguments is
//! the built-in join.
use super::ast::*;
use crate::lexer::token::{Token, TokenKind};

const NAME: &str = "join";

/// Name of the hidden join function for `arity` tasks.
pub(crate) fn name(arity: usize) -> String {
    format!("$join{arity}")
}

/// Whether `name` is a compiler-generated join function.
pub(crate) fn is_join(name: &str) -> bool {
    let last = name.rsplit("::").next().unwrap_or(name);
    last.strip_prefix("$join")
        .is_some_and(|arity| !arity.is_empty() && arity.bytes().all(|b| b.is_ascii_digit()))
}

/// The callee a free call named `callee` with `arity` arguments resolves to,
/// recording the hidden function and tuple it needs.
impl super::Parser {
    pub(super) fn join_callee(&mut self, callee: String, arity: usize) -> String {
        if !self.join_builtin || callee != NAME || arity < 2 {
            return callee;
        }
        self.join_arities.insert(arity);
        self.tuple_arities.insert(arity);
        name(arity)
    }
}

/// Whether a free `join(...)` call in this token stream is the built-in join:
/// no `fn join`, and no use of the name other than a call or a method
/// (`import m::join;`, `let join = ...`, a `join` parameter or field).
/// One pass over the tokens.
pub(super) fn is_builtin(tokens: &[Token]) -> bool {
    tokens.iter().enumerate().all(|(i, token)| {
        if !matches!(&token.kind, TokenKind::Ident(name) if name == NAME) {
            return true;
        }
        let previous = i.checked_sub(1).map(|p| &tokens[p].kind);
        let next = tokens.get(i + 1).map(|t| &t.kind);
        if matches!(previous, Some(TokenKind::Fn)) {
            return false;
        }
        matches!(next, Some(TokenKind::LParen)) || matches!(previous, Some(TokenKind::Dot))
    })
}

/// The hidden join function for `arity` tasks, parsed from Willow source.
pub(super) fn declaration(arity: usize) -> Item {
    let params: Vec<String> = (0..arity).map(|i| format!("T{i}")).collect();
    let source = format!(
        "pub async fn {NAME}<{types}>({args}) -> ({types},) {{ return ({awaits},); }}",
        types = params.join(", "),
        args = (0..arity)
            .map(|i| format!("t{i}: Task<T{i}>"))
            .collect::<Vec<_>>()
            .join(", "),
        awaits = (0..arity)
            .map(|i| format!("await t{i}"))
            .collect::<Vec<_>>()
            .join(", "),
    );
    let tokens = crate::lexer::Lexer::new(&source)
        .tokenize()
        .expect("join template lexes");
    let (program, errors) = super::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "join template parses: {errors:?}");
    program
        .items
        .into_iter()
        .find_map(|item| match item {
            Item::Function(mut f) if f.name == NAME => {
                f.name = name(arity);
                Some(Item::Function(f))
            }
            _ => None,
        })
        .expect("join template declares the function")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Program {
        let tokens = crate::lexer::Lexer::new(source).tokenize().expect("lex");
        let (program, errors) = super::super::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{source}: {errors:?}");
        program
    }

    fn function_names(program: &Program) -> Vec<String> {
        program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Function(f) => Some(f.name.clone()),
                _ => None,
            })
            .collect()
    }

    fn joins(program: &Program) -> Vec<String> {
        function_names(program)
            .into_iter()
            .filter(|n| is_join(n))
            .collect()
    }

    #[test]
    fn hidden_names_are_recognised_only_with_an_arity() {
        assert_eq!(name(3), "$join3");
        assert!(is_join("$join2"));
        assert!(is_join("app::$join12"));
        assert!(!is_join("$join"));
        assert!(!is_join("$joinx"));
        assert!(!is_join("join"));
        assert!(!is_join("join2"));
    }

    #[test]
    fn one_declaration_per_used_arity() {
        let program = parse(
            "async fn main() { let (a, b) = await join(spawn f(), spawn f()); let (c, d) = await join(spawn f(), spawn f()); let (x, y, z) = await join(spawn f(), spawn f(), spawn f()); }",
        );
        assert_eq!(joins(&program), ["$join2", "$join3"]);
        let Some(Item::Function(f)) = program
            .items
            .iter()
            .find(|i| matches!(i, Item::Function(f) if f.name == "$join3"))
        else {
            unreachable!()
        };
        assert!(f.is_async());
        assert_eq!(f.params.len(), 3);
        assert_eq!(f.type_params.len(), 3);
    }

    #[test]
    fn single_argument_and_unused_join_add_nothing() {
        for source in [
            "async fn main() { await f(); }",
            "async fn main() { let t = join(spawn f()); }",
            "fn main() { let s = xs.join(\", \"); }",
        ] {
            assert!(joins(&parse(source)).is_empty(), "{source}");
        }
    }

    #[test]
    fn a_user_binding_of_join_keeps_its_meaning() {
        for source in [
            "fn join(a: i64, b: i64) -> i64 { return a + b; } fn main() { println(join(1, 2)); }",
            "import util::join; fn main() { println(join(1, 2)); }",
            "fn main() { let join = |a: i64, b: i64| a + b; println(join(1, 2)); }",
            "fn apply(join: fn(i64, i64) -> i64) -> i64 { return join(1, 2); }",
        ] {
            let program = parse(source);
            assert!(joins(&program).is_empty(), "{source}");
        }
    }

    #[test]
    fn builtin_detection_is_one_token_pass() {
        let tokens = |s: &str| crate::lexer::Lexer::new(s).tokenize().expect("lex");
        assert!(is_builtin(&tokens("await join(a, b); x.join(y);")));
        assert!(!is_builtin(&tokens("fn join() {}")));
        assert!(!is_builtin(&tokens("let join = 1;")));
        assert!(!is_builtin(&tokens("import m::join;")));
    }
}
