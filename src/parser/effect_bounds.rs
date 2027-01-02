use super::{Parser, ast::*};
use crate::diagnostics::{Diagnostic, ErrorCode};
use crate::lexer::token::TokenKind;
use std::sync::Arc;

impl Parser<'_> {
    pub(super) fn parse_effect_clause(&mut self) -> Result<Option<Arc<EffectClause>>, Diagnostic> {
        if !matches!(self.peek_kind(), TokenKind::Ident(name) if name == "uses") {
            return Ok(None);
        }
        if self.pos > 0 && self.tokens[self.pos - 1].kind == TokenKind::RBrace {
            return Err(self.err(ErrorCode::E0102, "adjacent interaction bounds need grouping")
                .with_help("parenthesize the returned function type: `-> (fn() -> T uses { ... }) uses { ... }`"));
        }
        self.interaction_syntax = true;
        let start = self.current_span();
        self.advance();
        self.expect(TokenKind::LBrace)?;
        let mut names = Vec::new();
        let mut callbacks = Vec::new();
        let mut callback_part = false;
        while !self.check(TokenKind::RBrace) && !self.at_eof() {
            if self.eat(TokenKind::Pipe) {
                if callback_part {
                    return Err(self.err(
                        ErrorCode::E0102,
                        "an effect clause has only one callback separator `|`",
                    ));
                }
                callback_part = true;
            }
            let span = self.current_span();
            let mut name = self.expect_ident()?;
            if !callback_part {
                while self.eat(TokenKind::ColonColon) {
                    name.push_str("::");
                    name.push_str(&self.expect_ident()?);
                }
            }
            let entry = EffectName {
                name,
                span: span.to(self.previous_span()),
            };
            if callback_part {
                callbacks.push(entry);
            } else {
                names.push(entry);
            }
            if self.eat(TokenKind::Comma) || self.check(TokenKind::Pipe) {
                continue;
            }
            break;
        }
        self.expect(TokenKind::RBrace)?;
        names.sort_by(|a, b| a.name.cmp(&b.name));
        names.dedup_by(|a, b| a.name == b.name);
        callbacks.sort_by(|a, b| a.name.cmp(&b.name));
        if callbacks.windows(2).any(|p| p[0].name == p[1].name) {
            return Err(self.err(
                ErrorCode::E0102,
                "duplicate callback parameter in effect clause",
            ));
        }
        Ok(Some(Arc::new(EffectClause {
            names,
            callbacks,
            span: start.to(self.previous_span()),
            resolved: None,
            inferred: None,
        })))
    }

    pub(super) fn parse_positive_contracts(
        &mut self,
        has_return_type: bool,
    ) -> Result<Vec<EffectContract>, Diagnostic> {
        if !has_return_type && matches!(self.peek_kind(), TokenKind::Ident(name) if name == "uses")
        {
            return Err(self
                .err(
                    ErrorCode::E0102,
                    "an interaction bound follows an explicit return type",
                )
                .with_help("write `-> void uses { ... }` for a function without a result"));
        }
        Ok(self
            .parse_effect_clause()?
            .into_iter()
            .map(|clause| EffectContract {
                kind: EffectContractKind::Uses,
                span: clause.span,
                interaction: Some(clause),
            })
            .collect())
    }

    pub(super) fn parse_effect_decl(&mut self, public: bool) -> Result<EffectDecl, Diagnostic> {
        self.interaction_syntax = true;
        let start = self.current_span();
        self.advance();
        let name = self.expect_ident()?;
        if self.check(TokenKind::LBrace) {
            return Err(self
                .err(
                    ErrorCode::E0102,
                    "operation-bearing effect declarations are not supported yet",
                )
                .with_help("declare an operationless marker with `effect name;`"));
        }
        self.expect(TokenKind::Semicolon)?;
        Ok(EffectDecl {
            name,
            public,
            span: start.to(self.previous_span()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positive_effect_type_render_wire_and_identity_roundtrip() {
        use std::hash::{Hash, Hasher};
        fn parse_type(text: &str) -> Type {
            let source = format!("fn take(value:{text}) {{}}");
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{source}: {errors:?}");
            let Item::Function(function) = &program.items[0] else {
                panic!("expected function");
            };
            function.params[0].ty.clone()
        }
        fn hash(ty: &Type) -> u64 {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            ty.hash(&mut hasher);
            hasher.finish()
        }
        for text in [
            "fn()->fn(i64)->i64 uses {console}",
            "fn()->(fn(i64)->i64) uses {console}",
            "fn()->(fn(i64)->i64 uses {console}) uses {}",
            "fn(fn()->void uses {db})->(fn()->void uses {}) uses {console,db}",
        ] {
            let ty = parse_type(text);
            let rendered = crate::semantic::type_checker::type_name(&ty);
            assert_eq!(ty, parse_type(&rendered), "{text} -> {rendered}");
            let restored: Type =
                serde_json::from_value(serde_json::to_value(&ty).unwrap()).unwrap();
            assert_eq!(ty, restored);
            assert_eq!(hash(&ty), hash(&restored));
        }
        let left = parse_type("fn()->void uses {console,db,console}");
        let right = parse_type("fn() -> void uses {db, console}");
        assert_eq!(left, right);
        assert_eq!(hash(&left), hash(&right));
        let resolve = |ty: &Type| {
            ty.map_effect_clauses(|clause| {
                let mut clause = (**clause).clone();
                clause.resolved = Some(InteractionRow {
                    markers: ["store::db".to_string()].into_iter().collect(),
                    ..Default::default()
                });
                Arc::new(clause)
            })
        };
        let left = resolve(&parse_type("fn()->void uses {db}"));
        let right = resolve(&parse_type("fn()->void uses {database}"));
        assert_eq!(left, right);
        assert_eq!(hash(&left), hash(&right));
        assert_ne!(left, resolve(&parse_type("fn()->i64 uses {db}")));
    }

    #[test]
    fn positive_effect_clause_grouping_is_shared() {
        for frame in [
            "fn make()->TYPE {}",
            "class C { pub fn make(self)->TYPE {} }",
            "interface I { fn make(self)->TYPE; }",
            "fn take(f:fn()->TYPE) {}",
        ] {
            for (ty, valid) in [
                ("fn()->void uses {} uses {}", false),
                ("(fn()->void uses {}) uses {}", true),
            ] {
                let source = frame.replace("TYPE", ty);
                let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
                let (_, errors) = Parser::new(tokens).parse();
                assert_eq!(errors.is_empty(), valid, "{source}: {errors:?}");
                if !valid {
                    assert!(
                        errors.iter().any(|error| error
                            .helps
                            .iter()
                            .any(|help| help.contains("parenthesize")))
                    );
                }
            }
        }
    }
}
