use super::ast::*;
use super::{Parser, modifiers::MemberHead};
use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::lexer::token::TokenKind;
use crate::parser::ast::ExprKind;

pub(crate) const EFFECT_CONTRACT_NAMES: [&str; 14] = [
    "no_wait",
    "no_block",
    "no_suspend",
    "no_io",
    "no_fs_write",
    "no_fs_read",
    "no_console",
    "no_net",
    "no_process",
    "no_other_io",
    "no_io_except_callbacks",
    "no_panic",
    "no_alloc",
    "pure",
];

// Candidates are fixed ASCII names, so the DP row is bounded independently of
// the invalid identifier's length. Ties follow the documented candidate order.
pub(crate) fn closest_effect_contract(name: &str) -> &'static str {
    EFFECT_CONTRACT_NAMES
        .into_iter()
        .min_by_key(|candidate| {
            let mut row: Vec<usize> = (0..=candidate.len()).collect();
            for (i, ch) in name.chars().enumerate() {
                let mut diagonal = row[0];
                row[0] = i + 1;
                for (j, byte) in candidate.bytes().enumerate() {
                    #[cfg(test)]
                    effect_contract_diagnostic_tests::EDIT_CELLS.with(|n| n.set(n.get() + 1));
                    let above = row[j + 1];
                    row[j + 1] = (row[j] + 1)
                        .min(above + 1)
                        .min(diagonal + usize::from(ch != char::from(byte)));
                    diagonal = above;
                }
            }
            row[candidate.len()]
        })
        .expect("the effect contract candidate list is nonempty")
}

#[willow_continuations::parser]
impl Parser<'_> {
    pub(super) fn parse_module_decl(&mut self) -> Result<ModuleDecl, Diagnostic> {
        let span = self.current_span();
        self.expect(TokenKind::Module)?;
        let path = self.parse_module_path()?;
        let span = span.to(self.current_span());
        self.expect(TokenKind::Semicolon)?;
        // `std` is a reserved namespace; user files may not claim it.
        if path == "std" || path.starts_with("std::") {
            return Err(Diagnostic::new(
                Severity::Error,
                ErrorCode::E2005,
                "`std` is a reserved namespace and cannot be declared as a module",
            )
            .with_label(Label::primary(span, "reserved module namespace"))
            .with_help("choose a different module name"));
        }
        Ok(ModuleDecl { path, span })
    }

    pub(super) fn parse_module_path(&mut self) -> Result<String, Diagnostic> {
        // Module paths use `::` only (like imports); `.` is reserved for member
        // access.
        let mut parts = vec![self.expect_path_segment()?];
        while self.eat(TokenKind::ColonColon) {
            parts.push(self.expect_path_segment()?);
        }
        Ok(parts.join("::"))
    }

    /// Parse one import statement. Grouped imports are expanded immediately
    /// into ordinary declarations so every later phase reuses the exact same
    /// resolution, visibility, duplicate, and conflict rules.
    pub(super) fn parse_import(&mut self) -> Result<Vec<ImportDecl>, Diagnostic> {
        let span = self.current_span();
        self.expect(TokenKind::Import)?;
        let mut parts = vec![self.expect_path_segment()?];
        while self.eat(TokenKind::ColonColon) {
            if self.check(TokenKind::Star) {
                return Err(self.glob_import_error());
            }
            if self.eat(TokenKind::LBrace) {
                return self.parse_grouped_import(parts);
            }
            parts.push(self.expect_path_segment()?);
        }

        let path = parts.join("::");
        let alias = if self.eat(TokenKind::As) {
            Some(self.expect_ident()?)
        } else {
            None
        };
        let span = span.to(self.current_span());
        self.expect(TokenKind::Semicolon)?;
        Ok(vec![ImportDecl { path, alias, span }])
    }

    fn parse_grouped_import(&mut self, prefix: Vec<String>) -> Result<Vec<ImportDecl>, Diagnostic> {
        if self.check(TokenKind::RBrace) {
            return Err(self.err(
                ErrorCode::E0102,
                "grouped import must contain at least one item",
            ));
        }

        let prefix = prefix.join("::");
        let mut imports = Vec::new();
        loop {
            if self.check(TokenKind::Star) {
                return Err(self.glob_import_error());
            }

            let span = self.current_span();
            let item = self.expect_path_segment()?;
            let alias = if self.eat(TokenKind::As) {
                Some(self.expect_ident()?)
            } else {
                None
            };
            let span = span.to(self.tokens[self.pos - 1].span);
            imports.push(ImportDecl {
                path: format!("{prefix}::{item}"),
                alias,
                span,
            });

            if !self.eat(TokenKind::Comma) {
                break;
            }
            if self.check(TokenKind::RBrace) {
                break;
            }
        }

        self.expect(TokenKind::RBrace)?;
        self.expect(TokenKind::Semicolon)?;
        Ok(imports)
    }

    fn glob_import_error(&self) -> Diagnostic {
        Diagnostic::new(
            Severity::Error,
            ErrorCode::E0102,
            "glob imports are not supported",
        )
        .with_label(Label::primary(
            self.current_span(),
            "replace `*` with explicit item names",
        ))
        .with_help("list imported items explicitly, for example `::{Array, Map}`")
    }

    pub(super) fn expect_path_segment(&mut self) -> Result<String, Diagnostic> {
        self.expect_ident()
    }

    /// Resolve the closed set of built-in contract names at declaration time.
    pub(super) fn parse_effect_contracts(&mut self) -> Result<Vec<EffectContract>, Diagnostic> {
        let mut contracts = Vec::<EffectContract>::new();
        // Contracts form a set. The closed vocabulary bounds this scan,
        // including under arbitrarily repeated attributes.
        let mut custom_seen = std::collections::HashSet::new();
        let mut push = |contract: EffectContract| {
            if contract.kind == EffectContractKind::NoNamed {
                if let Some(clause) = &contract.interaction
                    && custom_seen.insert(clause.names[0].name.clone())
                {
                    contracts.push(contract);
                }
                return;
            }
            if !contracts
                .iter()
                .filter(|c| c.kind != EffectContractKind::NoNamed)
                .any(|c| {
                    #[cfg(test)]
                    effect_contract_diagnostic_tests::CONTRACT_COMPARISONS
                        .with(|n| n.set(n.get() + 1));
                    c.kind == contract.kind
                })
            {
                contracts.push(contract);
            }
        };
        while self.eat(TokenKind::At) {
            let start = self.previous_span();
            let attribute = self.expect_ident()?;
            let simple = match attribute.as_str() {
                "pure" => Some(EffectContractKind::Pure),
                "verified" => Some(EffectContractKind::Verified),
                "sending" => Some(EffectContractKind::Sending),
                _ => None,
            };
            if let Some(kind) = simple {
                if kind == EffectContractKind::Verified && self.eat(TokenKind::LParen) {
                    if self.expect_ident()? != "heap" {
                        return Err(self.err(ErrorCode::E0102, "expected @verified(heap)"));
                    }
                    self.expect(TokenKind::RParen)?;
                    push(EffectContract {
                        interaction: None,
                        kind: EffectContractKind::VerificationHeap,
                        span: start.to(self.previous_span()),
                    });
                }
                push(EffectContract {
                    interaction: None,
                    kind,
                    span: start.to(self.previous_span()),
                });
                continue;
            }
            if attribute != "effects" {
                return Err(self.err(
                    ErrorCode::E0102,
                    "unknown declaration attribute; expected `effects`, `pure`, `sending`, or `verified`",
                ));
            }
            self.expect(TokenKind::LParen)?;
            loop {
                let name = self.expect_ident()?;
                let kind = match name.as_str() {
                    "pure" => EffectContractKind::Pure,
                    "no_wait" => EffectContractKind::NoWait,
                    "no_block" => EffectContractKind::NoBlock,
                    "no_suspend" => EffectContractKind::NoSuspend,
                    "no_io" => EffectContractKind::NoIo,
                    "no_fs_write" => EffectContractKind::NoFsWrite,
                    "no_fs_read" => EffectContractKind::NoFsRead,
                    "no_console" => EffectContractKind::NoConsole,
                    "no_net" => EffectContractKind::NoNet,
                    "no_process" => EffectContractKind::NoProcess,
                    "no_other_io" => EffectContractKind::NoOtherIo,

                    "no_io_except_callbacks" => EffectContractKind::NoIoExceptCallbacks,
                    "no_panic" => EffectContractKind::NoPanic,
                    "no_alloc" => EffectContractKind::NoAlloc,
                    name if name.starts_with("no_") => EffectContractKind::NoNamed,
                    _ => {
                        return Err(Self::err_at(
                            ErrorCode::E0102,
                            format!("unknown effect contract `{name}`"),
                            self.previous_span(),
                        )
                        .with_help(format!(
                            "valid effect contracts: {}; did you mean `{}`?",
                            EFFECT_CONTRACT_NAMES.join(", "),
                            closest_effect_contract(&name),
                        )));
                    }
                };
                self.interaction_syntax |= kind == EffectContractKind::NoNamed;
                let interaction = (kind == EffectContractKind::NoNamed).then(|| {
                    std::sync::Arc::new(EffectClause {
                        names: vec![EffectName {
                            name: name[3..].to_string(),
                            span: self.previous_span(),
                        }],
                        callbacks: Vec::new(),
                        span: self.previous_span(),
                        resolved: None,
                        inferred: None,
                    })
                });
                push(EffectContract {
                    interaction,
                    kind,
                    span: start.to(self.previous_span()),
                });
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RParen)?;
        }
        // Normalize the implication once, before registration, checking, query
        // capture and proof generation. An explicit purity span takes precedence.
        if !contracts.iter().any(|c| {
            matches!(
                c.kind,
                EffectContractKind::Pure | EffectContractKind::VerificationHeap
            )
        }) && let Some(index) = contracts
            .iter()
            .position(|c| c.kind == EffectContractKind::Verified)
        {
            // Match the established `@pure @verified` order so adding the
            // implication does not change protected contract digests.
            contracts.insert(
                index,
                EffectContract {
                    interaction: None,
                    kind: EffectContractKind::Pure,
                    span: contracts[index].span,
                },
            );
        }
        Ok(contracts)
    }

    /// `@sending` is a checked ownership contract on concrete top-level
    /// functions. Methods can be overridden or dispatched through interfaces,
    /// and generic bodies are checked before their element types are known,
    /// so neither can carry it soundly yet.
    pub(super) fn reject_sending(
        contracts: &[EffectContract],
        params: &[Param],
        place: &str,
    ) -> Result<(), Diagnostic> {
        let span = contracts
            .iter()
            .find(|c| c.kind == EffectContractKind::Sending)
            .map(|c| c.span)
            .or_else(|| params.iter().find(|p| p.sending).map(|p| p.span));
        match span {
            Some(span) => Err(Self::err_at(
                ErrorCode::E0102,
                format!("`@sending` is not supported on {place}"),
                span,
            )
            .with_help(
                "declare `@sending` on a concrete top-level function or its parameters; \
                     call such a function from this declaration instead",
            )),
            None => Ok(()),
        }
    }

    /// `Ok(None)`: the item was consumed but rejected, with its diagnostic
    /// already recorded in `recovered_errors` (see [`Self::parse_const`]).
    pub(super) fn parse_item(&mut self) -> Result<Option<Item>, Diagnostic> {
        let contracts = self.parse_effect_contracts()?;
        let modifiers = self.parse_item_modifiers();
        let public = modifiers.contains(Modifiers::PUBLIC);
        if !contracts.is_empty() && !self.check(TokenKind::Fn) {
            return Err(self.err_structural("effect contracts require a function or method"));
        }
        match self.peek_kind() {
            TokenKind::Ident(name) if name == "effect" => {
                Ok(Some(Item::Effect(self.parse_effect_decl(public)?)))
            }
            TokenKind::Fn => {
                let mut function = self.parse_fn(modifiers & Modifiers::PUBLIC)?;
                if !function.type_params.is_empty() {
                    Self::reject_sending(&contracts, &function.params, "generic functions")?;
                }
                function.effect_contracts.splice(0..0, contracts);
                Ok(Some(Item::Function(function)))
            }
            TokenKind::Class => Ok(Some(Item::Class(
                self.parse_class(modifiers & (Modifiers::PUBLIC | Modifiers::OPEN))?,
            ))),
            TokenKind::Enum => Ok(Some(Item::Enum(self.parse_enum_decl(public)?))),
            TokenKind::Const if modifiers.contains(Modifiers::OPEN) => {
                Err(self.err_structural("`open` cannot be used on a `const` declaration"))
            }
            TokenKind::Const => Ok(self
                .parse_const(modifiers & Modifiers::PUBLIC)?
                .map(Item::Function)),
            TokenKind::Interface if modifiers.contains(Modifiers::OPEN) => {
                Err(self.err_structural("`open` cannot be used on an interface declaration"))
            }
            TokenKind::Interface => Ok(Some(Item::Interface(self.parse_interface(public)?))),
            _ => {
                Err(self.err_structural("expected `fn`, `class`, `enum`, `interface`, or `const`"))
            }
        }
    }

    fn parse_type_parameters(&mut self) -> Result<(Vec<String>, Vec<TypeBound>), Diagnostic> {
        self.parse_type_parameters_within(&[])
    }

    /// `<T, U: Show>`; `enclosing` holds the declaration's outer parameters
    /// (a class's or interface's for a method's own list), which a name may
    /// not repeat.
    fn parse_type_parameters_within(
        &mut self,
        enclosing: &[String],
    ) -> Result<(Vec<String>, Vec<TypeBound>), Diagnostic> {
        let mut params = Vec::new();
        let mut bounds = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if !self.eat(TokenKind::Lt) {
            return Ok((params, bounds));
        }
        loop {
            let span = self.current_span();
            let name = self.expect_type_ident()?;
            #[cfg(test)]
            GENERIC_PARAMETER_LOOKUPS.with(|count| count.set(count.get() + 1));
            if !seen.insert(name.clone()) {
                return Err(Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0351,
                    format!("duplicate type parameter `{name}`"),
                )
                .with_label(Label::primary(
                    span,
                    "already declared in this parameter list",
                )));
            }
            if enclosing.contains(&name) {
                return Err(Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0351,
                    format!(
                        "type parameter `{name}` repeats a parameter of the enclosing declaration"
                    ),
                )
                .with_label(Label::primary(
                    span,
                    "already declared on the class or interface",
                ))
                .with_help("give the method's type parameter a different name"));
            }
            if self.check(TokenKind::Colon) {
                let bound = self.parse_type_bound(name.clone(), span)?;
                bounds.push(bound);
            }
            params.push(name);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::Gt)?;
        Ok((params, bounds))
    }

    /// `: Show + Comparable<T>` after a type parameter, with the parser at
    /// the `:`. Bounds are types here; the checker requires each to name an
    /// interface.
    fn parse_type_bound(
        &mut self,
        parameter: String,
        start: Span,
    ) -> Result<TypeBound, Diagnostic> {
        self.expect(TokenKind::Colon)?;
        let mut interfaces = vec![self.parse_type()?];
        while self.eat(TokenKind::Plus) {
            interfaces.push(self.parse_type()?);
        }
        Ok(TypeBound {
            parameter,
            interfaces,
            span: start.to(self.previous_span()),
        })
    }

    /// A `where T: Show, U: Eq + Hash` clause on a function or class
    /// declaration: the same bounds as `<T: Show>`, merged into `bounds`.
    /// Only a method's `where` restricts a class type parameter to listed
    /// scalar types instead.
    fn parse_where_clause(
        &mut self,
        type_params: &[String],
        bounds: &mut Vec<TypeBound>,
    ) -> Result<(), Diagnostic> {
        if !matches!(self.peek_kind(), TokenKind::Ident(n) if n == "where") {
            return Ok(());
        }
        let keyword = self.current_span();
        self.advance();
        loop {
            let start = self.current_span();
            let TokenKind::Ident(parameter) = self.peek_kind().clone() else {
                return Err(unsupported_where(keyword));
            };
            self.advance();
            if !self.check(TokenKind::Colon) {
                return Err(unsupported_where(keyword));
            }
            if !type_params.contains(&parameter) {
                return Err(Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0350,
                    format!("`where` names unknown type parameter `{parameter}`"),
                )
                .with_label(Label::primary(
                    start,
                    "not a type parameter of this declaration",
                ))
                .with_help(
                    "a `where` bound must name one of the declaration's own type parameters",
                ));
            }
            let bound = self.parse_type_bound(parameter, start)?;
            match bounds.iter_mut().find(|b| b.parameter == bound.parameter) {
                Some(existing) => {
                    existing.interfaces.extend(bound.interfaces);
                    existing.span = existing.span.to(bound.span);
                }
                None => bounds.push(bound),
            }
            if !self.eat(TokenKind::Comma) {
                return Ok(());
            }
        }
    }

    pub(super) fn parse_enum_decl(&mut self, public: bool) -> Result<EnumDecl, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::Enum)?;
        let name = self.expect_type_ident()?;
        let (type_params, bounds) = self.parse_type_parameters()?;
        self.expect(TokenKind::LBrace)?;
        let mut variants = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
            let v_start = self.current_span();
            let v_name = self.expect_ident()?;
            let mut payload = Vec::new();
            if matches!(self.peek_kind(), TokenKind::LParen) {
                self.advance(); // consume (
                while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                    payload.push(self.parse_type()?);
                    if matches!(self.peek_kind(), TokenKind::Comma) {
                        self.advance();
                    }
                }
                self.expect(TokenKind::RParen)?;
            }
            let v_end = self.current_span();
            let v_span = v_start.to(v_end);
            variants.push(EnumVariant {
                name: v_name,
                payload,
                span: v_span,
            });
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            }
        }
        let end = self.current_span();
        self.expect(TokenKind::RBrace)?;
        let span = start.to(end);
        Ok(EnumDecl {
            name,
            public,
            type_params,
            bounds,
            variants,
            span,
        })
    }

    pub(super) fn parse_class(&mut self, modifiers: Modifiers) -> Result<ClassDecl, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::Class)?;
        let name = self.expect_type_ident()?;

        let (type_params, mut bounds) = match self.parse_type_parameters() {
            Ok(params) => params,
            Err(diagnostic) => {
                // Recover the entire malformed class, without interpreting its
                // fields/constructors as top-level declarations. Item recovery
                // consumes the closing brace and preserves following modifiers.
                let mut depth = 0usize;
                while !self.at_eof() {
                    match self.peek_kind() {
                        TokenKind::LBrace => depth += 1,
                        TokenKind::RBrace if depth <= 1 => break,
                        TokenKind::RBrace => depth -= 1,
                        _ => {}
                    }
                    self.advance();
                }
                return Err(diagnostic);
            }
        };

        let base_class = if self.eat(TokenKind::Extends) {
            Some(self.parse_type_path()?)
        } else {
            None
        };

        // `implements I, J` — comes after `extends` if both are present. Parsed
        // as types so generic interfaces (`implements From<E>`) keep their args.
        let mut implements = Vec::new();
        let mut implements_spans = Vec::new();
        if self.eat(TokenKind::Implements) {
            loop {
                let start = self.current_span();
                implements.push(self.parse_type()?);
                implements_spans.push(start.to(self.previous_span()));
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }

        self.parse_where_clause(&type_params, &mut bounds)?;
        self.expect(TokenKind::LBrace)?;

        let self_type = Self::signature_owner(&name, &type_params);
        let mut fields = Vec::new();
        let mut methods = Vec::new();
        let mut constructors = Vec::new();

        while !self.check(TokenKind::RBrace) && !self.at_eof() {
            let contracts = self.parse_effect_contracts()?;
            match self.parse_member_head(&contracts)? {
                MemberHead::Constant(modifiers) => {
                    if let Some(constant) = self.parse_const(modifiers)? {
                        let Stmt::Return(value) = &constant.body.stmts[0] else {
                            unreachable!()
                        };
                        fields.push(FieldDecl {
                            name: constant.name,
                            ty: constant.return_type,
                            modifiers: modifiers | Modifiers::STATIC,
                            static_constant: false,
                            initializer: value.value.clone(),
                            span: constant.span,
                        });
                    }
                }
                MemberHead::Method(modifiers) => {
                    let saved = self.signature_self.replace(self_type.clone());
                    let result = self.parse_method(modifiers, &type_params);
                    self.signature_self = saved;
                    self.in_self_signature = false;
                    let mut method = result?;
                    Self::reject_sending(&contracts, &method.params, "methods")?;
                    method.effect_contracts.splice(0..0, contracts);
                    methods.push(method);
                }
                MemberHead::Constructor(modifiers) => {
                    let constructor = self.parse_constructor(modifiers)?;
                    Self::reject_sending(&contracts, &constructor.params, "constructors")?;
                    constructors.push(constructor)
                }
                MemberHead::Field(modifiers) => fields.push(self.parse_field(modifiers)?),
            }
        }

        let end = self.current_span();
        self.expect(TokenKind::RBrace)?;
        let span = start.to(end);

        Ok(ClassDecl {
            abi_storage: None,
            type_params,
            bounds,
            name,
            modifiers,
            base_class,
            source_implements_len: implements.len(),
            implements_spans,
            implements,
            fields,
            methods,
            constructors,
            span,
        })
    }

    pub(super) fn parse_interface(&mut self, public: bool) -> Result<InterfaceDecl, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::Interface)?;
        let name = self.expect_type_ident()?;
        // Optional generic type parameters: `<T>` or `<T, U>`.
        let mut type_params = Vec::new();
        let mut bounds = Vec::new();
        if self.eat(TokenKind::Lt) {
            while !matches!(self.peek_kind(), TokenKind::Gt | TokenKind::Eof) {
                let span = self.current_span();
                let parameter = self.expect_type_ident()?;
                if self.check(TokenKind::Colon) {
                    bounds.push(self.parse_type_bound(parameter.clone(), span)?);
                }
                type_params.push(parameter);
                if matches!(self.peek_kind(), TokenKind::Comma) {
                    self.advance();
                }
            }
            self.expect(TokenKind::Gt)?;
        }
        // Optional super-interfaces: `interface B extends A`.
        let mut extends = Vec::new();
        if self.eat(TokenKind::Extends) {
            loop {
                let start = self.current_span();
                let name = self.parse_module_path()?;
                self.type_uses.push(TypeUse {
                    lexical_self: false,
                    name: name.clone(),
                    span: start.to(self.tokens[self.pos - 1].span),
                });
                extends.push(name);
                if self.check(TokenKind::Lt) {
                    let span = self.current_span();
                    // Inheritance currently stores names, not instantiated types.
                    // Skip the rejected declaration, including nested default bodies,
                    // so item recovery cannot mistake its methods for free functions.
                    // Leave the closing brace for recover_to_next_item to consume.
                    let mut depth = 0usize;
                    while !self.at_eof() {
                        match self.peek_kind() {
                            TokenKind::LBrace => depth += 1,
                            TokenKind::RBrace if depth <= 1 => break,
                            TokenKind::RBrace => depth -= 1,
                            _ => {}
                        }
                        self.advance();
                    }
                    return Err(Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0427,
                        "generic interface instantiation in `extends` is not supported yet",
                    )
                    .with_label(Label::primary(span, "type arguments in an interface `extends` clause"))
                    .with_help("use a non-generic super-interface and declare the specialized methods explicitly"));
                }
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(TokenKind::LBrace)?;

        self.default_import_usage.begin(!type_params.is_empty());
        self.default_import_usage.type_parameters(&type_params);
        let self_type = Self::signature_owner(&name, &type_params);
        let mut methods = Vec::new();
        while !self.check(TokenKind::RBrace) && !self.at_eof() {
            let contracts = self.parse_effect_contracts()?;
            // Interface members carry no visibility/modifier keywords: methods are
            // public by contract. A leading `pub`/`prot`/`open`/etc. is not allowed.
            // Static interface members are out of scope (static member support §17 → E0836).
            if self.check(TokenKind::Static) {
                let span = self.current_span();
                return Err(Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0836,
                    "static interface members are not supported yet",
                )
                .with_label(Label::primary(span, "`static` member in an interface"))
                .with_help("declare static members on a class, not an interface"));
            }
            if !self.check(TokenKind::Fn) {
                // Distinguish a stray field (`value: i64;`) from other junk for a
                // clearer diagnostic.
                let span = self.current_span();
                if matches!(self.peek_kind(), TokenKind::Ident(_)) {
                    return Err(Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0421,
                        "interface fields are not allowed",
                    )
                    .with_label(Label::primary(span, "interfaces declare methods only"))
                    .with_help("move state into the implementing class"));
                }
                return Err(
                    self.err_structural("expected an interface method (`fn name(...) -> Type;`)")
                );
            }
            let saved = self.signature_self.replace(self_type.clone());
            let result = self.parse_interface_method(&type_params);
            self.signature_self = saved;
            self.in_self_signature = false;
            let mut method = result?;
            Self::reject_sending(&contracts, &method.params, "interface methods")?;
            method.effect_contracts.splice(0..0, contracts);
            methods.push(method);
        }

        let end = self.current_span();
        self.expect(TokenKind::RBrace)?;
        let span = start.to(end);

        Ok(InterfaceDecl {
            default_import_uses: self.default_import_usage.finish(),
            name,
            public,
            type_params,
            bounds,
            extends,
            methods,
            instance_of: None,
            template_checked: false,
            span,
        })
    }

    fn parse_method_params(&mut self, is_static: bool) -> Result<(bool, Vec<Param>), Diagnostic> {
        self.expect(TokenKind::LParen)?;
        let reference = self.eat(TokenKind::Ampersand);
        let receiver_mutable = reference && self.eat(TokenKind::Mut);
        let has_self = self.check(TokenKind::SelfKw);
        if has_self && is_static {
            let span = self.current_span();
            return Err(Diagnostic::new(
                Severity::Error,
                ErrorCode::E0550,
                "static methods cannot take `self`",
            )
            .with_label(Label::primary(span, "`self` in a static method"))
            .with_help("remove `self`, or make this an instance method by dropping `static`"));
        }
        if !has_self && (!is_static || reference) {
            return Err(Diagnostic::new(
                Severity::Error,
                ErrorCode::E0550,
                "instance methods must declare `self` as the first parameter",
            )
            .with_label(Label::primary(self.current_span(), "expected `self` here"))
            .with_help("add `self` as the first parameter; for a class method without a receiver, use `static fn`"));
        }
        let mut params = Vec::new();
        let mut more = if has_self {
            self.advance();
            self.eat(TokenKind::Comma) && !self.check(TokenKind::RParen)
        } else {
            !self.check(TokenKind::RParen) && !self.at_eof()
        };
        while more {
            params.push(self.parse_param()?);
            // After an explicit receiver and a named parameter, a comma
            // requires another parameter, even at ')' or EOF.
            more = self.eat(TokenKind::Comma)
                && (has_self || (!self.check(TokenKind::RParen) && !self.at_eof()));
        }
        self.expect(TokenKind::RParen)?;
        Ok((receiver_mutable, params))
    }

    pub(super) fn parse_interface_method(
        &mut self,
        enclosing: &[String],
    ) -> Result<InterfaceMethodDecl, Diagnostic> {
        let scope = self.default_import_usage.scope();
        let result = self.parse_interface_method_inner(enclosing);
        self.default_import_usage.restore(scope);
        result
    }

    fn parse_interface_method_inner(
        &mut self,
        enclosing: &[String],
    ) -> Result<InterfaceMethodDecl, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::Fn)?;
        let name_span = self.current_span();
        let name = self.expect_method_name()?;
        if name == "init" {
            return Err(Diagnostic::new(
                Severity::Error,
                ErrorCode::E0102,
                "method name `init` is reserved for constructors",
            )
            .with_label(Label::primary(name_span, "`fn init` is not a method"))
            .with_help("choose a different method name; constructors are class-only `init(self, ...)` declarations"));
        }
        let (type_params, mut bounds) = self.parse_type_parameters_within(enclosing)?;
        self.default_import_usage.type_parameters(&type_params);
        self.in_self_signature = true;
        let (receiver_mutable, params) = self.parse_method_params(false)?;

        let has_return_type = self.eat(TokenKind::Arrow);
        let return_type = if has_return_type {
            self.parse_type()?
        } else {
            Type::Void
        };
        self.in_self_signature = false;
        let effect_contracts = self.parse_positive_contracts(has_return_type)?;
        self.parse_method_where_clause(&type_params, enclosing, true, &mut bounds)?;

        // A method with a body (`{ ... }`) is a DEFAULT method;
        // a method ending in `;` is signature-only (required). Both declare
        // the explicit receiver in their parameter list.
        let (default_body, end) = if self.check(TokenKind::LBrace) {
            #[cfg(test)]
            super::import_usage::DEFAULT_BODY_PARSES.with(|count| count.set(count.get() + 1));
            for param in &params {
                self.default_import_usage.bind(&param.name);
            }
            let body = self.parse_callable_block()?;
            let end = self.previous_span();
            (Some(body), end)
        } else {
            let end = self.current_span();
            self.expect(TokenKind::Semicolon)?;
            (None, end)
        };
        let span = start.to(end);

        Ok(InterfaceMethodDecl {
            receiver_mutable,
            effect_contracts,
            name,
            type_params,
            bounds,
            params,
            is_static: false,
            return_type,
            default_body,
            span,
        })
    }

    pub(super) fn parse_type_path(&mut self) -> Result<TypePath, Diagnostic> {
        let start = self.current_span();
        let mut parts = vec![self.expect_ident()?];
        while self.eat(TokenKind::ColonColon) {
            parts.push(self.expect_ident()?);
        }
        self.type_uses.push(TypeUse {
            lexical_self: false,
            name: parts.join("::"),
            span: start.to(self.tokens[self.pos - 1].span),
        });
        if parts.len() == 1 {
            Ok(TypePath::Local(parts.remove(0)))
        } else {
            Ok(TypePath::Qualified(parts))
        }
    }

    pub(super) fn parse_field(&mut self, modifiers: Modifiers) -> Result<FieldDecl, Diagnostic> {
        let is_static = modifiers.contains(Modifiers::STATIC);
        let span = self.current_span();
        let name = self.expect_ident()?;
        self.expect(TokenKind::Colon)?;
        let ty = self.parse_type()?;
        // Static properties require an initializer in the MVP; instance fields
        // must not have one (they are initialized through `init`/`new`).
        let initializer = if self.eat(TokenKind::Eq) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        if is_static && initializer.is_none() {
            return Err(self.err(
                ErrorCode::E0842,
                format!("static property `{}` requires an initializer", name),
            ));
        }
        if !is_static && initializer.is_some() {
            return Err(self.err_structural(
                "instance fields cannot have an initializer; assign them in `init`",
            ));
        }
        self.expect(TokenKind::Semicolon)?;
        Ok(FieldDecl {
            static_constant: false,
            name,
            ty,
            modifiers,
            initializer,
            span,
        })
    }

    /// A method's own `where` clause. An entry naming one of the method's
    /// type parameters is an interface bound (`U: Show + Eq`), merged into
    /// `bounds`. In a class method, any other entry is the method's single
    /// finite domain for a class type parameter (`T: i64 | f64`); a second one
    /// is rejected. An interface method cannot restrict its interface's
    /// parameters.
    fn parse_method_where_clause(
        &mut self,
        method_params: &[String],
        enclosing: &[String],
        interface: bool,
        bounds: &mut Vec<TypeBound>,
    ) -> Result<Option<Box<MethodConstraint>>, Diagnostic> {
        if !matches!(self.peek_kind(), TokenKind::Ident(n) if n == "where") {
            return Ok(None);
        }
        let keyword = self.current_span();
        self.advance();
        let mut constraint: Option<Box<MethodConstraint>> = None;
        loop {
            let start = self.current_span();
            let TokenKind::Ident(parameter) = self.peek_kind().clone() else {
                return Err(unsupported_where(keyword));
            };
            if method_params.contains(&parameter) {
                self.advance();
                if !self.check(TokenKind::Colon) {
                    return Err(unsupported_where(keyword));
                }
                let bound = self.parse_type_bound(parameter, start)?;
                if self.check(TokenKind::Pipe) {
                    return Err(Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0102,
                        format!(
                            "method type parameter `{}` cannot be restricted to a list of types",
                            bound.parameter
                        ),
                    )
                    .with_label(Label::primary(self.current_span(), "`|` alternatives"))
                    .with_help(
                        "bound a method type parameter by interfaces (`U: Show + Eq`); a finite `|` domain applies only to a class type parameter",
                    ));
                }
                match bounds.iter_mut().find(|b| b.parameter == bound.parameter) {
                    Some(existing) => {
                        existing.interfaces.extend(bound.interfaces);
                        existing.span = existing.span.to(bound.span);
                    }
                    None => bounds.push(bound),
                }
            } else if interface {
                let (code, message, help) = if enclosing.contains(&parameter) {
                    (
                        ErrorCode::E0102,
                        format!(
                            "an interface method cannot add a `where` restriction on interface parameter `{parameter}`"
                        ),
                        "bound the parameter on the interface itself (`interface I<T: Show>`)",
                    )
                } else {
                    (
                        ErrorCode::E0350,
                        format!("`where` names unknown type parameter `{parameter}`"),
                        "a method's `where` bound must name one of the method's own type parameters",
                    )
                };
                return Err(Diagnostic::new(Severity::Error, code, message)
                    .with_label(Label::primary(start, "not a type parameter of this method"))
                    .with_help(help));
            } else {
                if constraint.is_some() {
                    return Err(Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0102,
                        "a method can restrict at most one class type parameter to a list of types",
                    )
                    .with_label(Label::primary(start, "second finite-domain restriction"))
                    .with_help("split the method, or restrict the remaining parameter where the method is called"));
                }
                self.advance();
                self.type_uses.push(TypeUse {
                    lexical_self: false,
                    name: parameter.clone(),
                    span: start,
                });
                self.expect(TokenKind::Colon)?;
                let mut alternatives = vec![self.parse_type()?];
                while self.eat(TokenKind::Pipe) {
                    alternatives.push(self.parse_type()?);
                }
                constraint = Some(Box::new(MethodConstraint {
                    parameter,
                    alternatives,
                }));
            }
            if !self.eat(TokenKind::Comma) {
                return Ok(constraint);
            }
        }
    }

    pub(super) fn parse_method(
        &mut self,
        modifiers: Modifiers,
        enclosing: &[String],
    ) -> Result<MethodDecl, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::Fn)?;
        let name_span = self.current_span();
        let name = self.expect_method_name()?;
        if name == "init" {
            return Err(Diagnostic::new(
                Severity::Error,
                ErrorCode::E0102,
                "method name `init` is reserved for constructors",
            )
            .with_label(Label::primary(name_span, "`fn init` is not a method"))
            .with_help(
                "write `init(self, ...)` for a constructor, or choose a different method name",
            ));
        }
        let (type_params, mut bounds) = self.parse_type_parameters_within(enclosing)?;
        self.in_self_signature = true;
        let (receiver_mutable, params) =
            self.parse_method_params(modifiers.contains(Modifiers::STATIC))?;
        let has_return_type = self.eat(TokenKind::Arrow);
        let return_type = if has_return_type {
            self.parse_type()?
        } else {
            Type::Void
        };
        self.in_self_signature = false;
        let effect_contracts = self.parse_positive_contracts(has_return_type)?;
        let constraint =
            self.parse_method_where_clause(&type_params, enclosing, false, &mut bounds)?;
        let body = self.parse_callable_block()?;
        let span = start.to(body.span);

        Ok(MethodDecl {
            receiver_mutable,
            effect_contracts,
            array_body_optimization: crate::parser::ast::ArrayBodyOptimization::None,
            constraint,
            type_params,
            bounds,
            name,
            modifiers,
            params,
            return_type,
            body,
            span,
            is_default_injected: false,
            is_interface_default: false,
        })
    }

    /// Parse an `init(self, params...) { body }` constructor. No
    /// return type is allowed; the explicit `self` receiver is not stored in
    /// `params`, matching method lowering and `new Class(args...)` arity.
    pub(super) fn parse_constructor(
        &mut self,
        modifiers: Modifiers,
    ) -> Result<ConstructorDecl, Diagnostic> {
        let start = self.current_span();
        self.expect_ident()?; // `init`
        self.expect(TokenKind::LParen)?;
        let mut params = Vec::new();

        if !self.check(TokenKind::SelfKw) {
            let span = self.current_span();
            return Err(Diagnostic::new(
                Severity::Error,
                ErrorCode::E0550,
                "constructor `init` must declare `self` as its first parameter",
            )
            .with_label(Label::primary(span, "expected `self` here"))
            .with_help("write `init(self, ...)` or `init(self)`"));
        }
        let self_span = self.current_span();
        self.advance();
        if !self.check(TokenKind::RParen) && !self.eat(TokenKind::Comma) {
            return Err(Diagnostic::new(
                Severity::Error,
                ErrorCode::E0550,
                "constructor `self` parameter must be bare",
            )
            .with_label(Label::primary(self_span, "constructor receiver"))
            .with_help("write `self` without a type, followed by `,` or `)`"));
        }
        while !self.check(TokenKind::RParen) && !self.at_eof() {
            params.push(self.parse_param()?);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::RParen)?;
        // Constructors must not declare a return type (constructor support §4.2).
        if self.eat(TokenKind::Arrow) {
            return Err(self.err(
                ErrorCode::E0102,
                "constructor `init` must not declare a return type",
            ));
        }
        let body = self.parse_block()?;
        let span = start.to(body.span);
        Ok(ConstructorDecl {
            modifiers,
            params,
            body,
            span,
        })
    }

    pub(super) fn parse_fn(&mut self, modifiers: Modifiers) -> Result<FunctionDecl, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::Fn)?;
        let name = self.expect_ident()?;
        let (type_params, mut bounds) = self.parse_type_parameters()?;
        self.expect(TokenKind::LParen)?;

        let mut params = Vec::new();
        while !self.check(TokenKind::RParen) && !self.at_eof() {
            params.push(self.parse_param()?);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::RParen)?;

        let (return_type, return_type_span) = if self.eat(TokenKind::Arrow) {
            let start = self.current_span();
            let ty = self.parse_type()?;
            (ty, Some(Box::new(start.to(self.previous_span()))))
        } else {
            (Type::Void, None)
        };

        let effect_contracts = self.parse_positive_contracts(return_type_span.is_some())?;
        self.parse_where_clause(&type_params, &mut bounds)?;
        let mut requires = Vec::new();
        let mut ensures = Vec::new();
        while let TokenKind::Ident(keyword) = self.peek_kind() {
            let post = match keyword.as_str() {
                "requires" => false,
                "ensures" => true,
                _ => break,
            };
            self.advance();
            let previous = self.allow_object_literals;
            self.allow_object_literals = false;
            let expression = self.parse_expr();
            self.allow_object_literals = previous;
            let expression = expression?;
            if post {
                ensures.push(expression);
            } else {
                requires.push(expression);
            }
        }
        let body = self.parse_callable_block()?;
        let span = start.to(body.span);
        Ok(FunctionDecl {
            requires,
            ensures,
            effect_contracts,
            type_params,
            bounds,
            name,
            modifiers,
            params,
            return_type,
            return_type_span,
            body,
            span,
            rust_bridge: None,
            constant: None,
        })
    }

    /// `[pub] const NAME: T = literal;`. The constant is
    /// represented as a zero-parameter function returning the literal and
    /// carrying the value in [`FunctionDecl::constant`]; see there.
    ///
    /// A syntactically complete declaration whose initializer or type is not a
    /// supported constant yields `Ok(None)` with its diagnostic recorded in
    /// `recovered_errors`: the whole declaration, `;` included, is consumed, so
    /// item recovery must not run and skip the following item.
    pub(super) fn parse_const(
        &mut self,
        modifiers: Modifiers,
    ) -> Result<Option<FunctionDecl>, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::Const)?;
        let name = self.expect_ident()?;
        self.expect(TokenKind::Colon)?;
        let type_span = self.current_span();
        let return_type = self.parse_type()?;
        let type_span = type_span.to(self.previous_span());
        self.expect(TokenKind::Eq)?;
        let value = self.parse_expr()?;
        let end = self.current_span();
        self.expect(TokenKind::Semicolon)?;
        let span = start.to(end);
        let constant = match const_value(&name, &return_type, type_span, &value) {
            Ok(constant) => constant,
            Err(error) => {
                self.recovered_errors.push(error);
                return Ok(None);
            }
        };
        let return_span = value.span();
        let body = Block {
            id: BodyId::fresh(),
            stmts: vec![Stmt::Return(ReturnStmt {
                value: Some(value),
                span: return_span,
            })],
            span,
        };
        Ok(Some(FunctionDecl {
            requires: Vec::new(),
            ensures: Vec::new(),
            effect_contracts: Vec::new(),
            type_params: Vec::new(),
            bounds: Vec::new(),
            name,
            modifiers,
            params: Vec::new(),
            return_type,
            return_type_span: Some(Box::new(type_span)),
            body,
            span,
            rust_bridge: None,
            constant: Some(constant),
        }))
    }

    pub(super) fn parse_param(&mut self) -> Result<Param, Diagnostic> {
        let sending = if self.eat(TokenKind::At) {
            if self.expect_ident()? != "sending" {
                return Err(Self::err_at(
                    ErrorCode::E0102,
                    "unknown parameter attribute; expected `sending`",
                    self.previous_span(),
                ));
            }
            true
        } else {
            false
        };
        let span = self.current_span();
        let name = self.expect_ident()?;
        self.expect(TokenKind::Colon)?;
        let mode = if self.check(TokenKind::Ampersand) {
            let ampersand_span = self.current_span();
            self.advance();
            let mut_span = if self.check(TokenKind::Mut) {
                let span = self.current_span();
                self.advance();
                Some(span)
            } else {
                None
            };
            ParamMode::Reference {
                mutable: mut_span.is_some(),
                ampersand_span,
                mut_span,
            }
        } else {
            ParamMode::Value
        };
        let type_start = self.current_span();
        let ty = self.parse_type()?;
        let type_end = self.previous_span();
        let type_span = type_start.to(type_end);
        Ok(Param {
            name,
            ty,
            mode,
            sending,
            span,
            type_span,
        })
    }
}

/// Validate a `const` declaration and return its value, or the E0109/E0201
/// diagnostic rejecting it.
pub(crate) fn const_value(
    name: &str,
    declared: &Type,
    type_span: crate::parser::Span,
    value: &Expr,
) -> Result<ConstValue, Diagnostic> {
    let type_name = crate::semantic::type_checker::types::type_name::<String>;
    if let ExprKind::ArrayLiteral { elements } = &value.kind
        && let Some(element) = crate::semantic::builtin_types::unary_arg(
            declared,
            crate::semantic::builtin_types::BuiltinTypeId::FrozenArray,
        )
    {
        let values = elements
            .iter()
            .map(|value| const_value(name, element, type_span, value))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(ConstValue::Array {
            element: element.clone(),
            elements: std::sync::Arc::new(values),
        });
    }

    let Some(constant) = const_literal(value) else {
        let error = Diagnostic::new(
            Severity::Error,
            ErrorCode::E0109,
            format!("`const {name}` requires a scalar literal or a FrozenArray of constant literals"),
        )
        .with_label(Label::primary(value.span(), "unsupported constant initializer"))
        .with_help("use an integer, float, `true`/`false`, or string literal; numeric literals may be negative");
        return Err(if is_array_const(declared, value) {
            error.with_help(frozen_array_static_help(declared))
        } else {
            error.with_help("for computed values, use a function that returns the value instead")
        });
    };
    if !matches!(
        declared,
        Type::I8
            | Type::I16
            | Type::I32
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::Char
            | Type::U8
            | Type::I64
            | Type::F64
            | Type::Bool
            | Type::String
    ) {
        let error = Diagnostic::new(
            Severity::Error,
            ErrorCode::E0109,
            format!("`const {name}` cannot have type `{}`", type_name(declared)),
        )
        .with_label(Label::primary(type_span, "unsupported constant type"))
        .with_help("a constant's type must be `i64`, `f64`, `bool`, or `String`");
        return Err(if is_array_const(declared, value) {
            error.with_help(frozen_array_static_help(declared))
        } else {
            error
        });
    }
    if let (ConstValue::Integer(value), Some(layout)) = (&constant, declared.integer_layout()) {
        if layout.contains(*value) {
            return Ok(constant);
        }
        return Err(Diagnostic::new(
            Severity::Error,
            ErrorCode::E0052,
            format!(
                "integer literal is outside {}..={} for `{}`",
                layout.min(),
                layout.max(),
                type_name(declared)
            ),
        )
        .with_label(Label::primary(type_span, "constant out of range")));
    }
    if constant.ty() != *declared {
        let declared = type_name(declared);
        return Err(Diagnostic::new(
            Severity::Error,
            ErrorCode::E0201,
            format!(
                "mismatched types: `const {name}` is declared `{declared}`, but its value is `{}`",
                type_name(&constant.ty())
            ),
        )
        .with_label(Label::primary(
            value.span(),
            format!("expected `{declared}`"),
        ))
        .with_label(Label::secondary(type_span, "declared type")));
    }
    Ok(constant)
}

/// A rejected `const` meant to hold an array: an array type or an array literal.
fn is_array_const(declared: &Type, value: &Expr) -> bool {
    matches!(
        value,
        Expr {
            kind: ExprKind::ArrayLiteral { .. },
            ..
        }
    ) || match declared {
        Type::Array(_) | Type::FixedArray(..) => true,
        Type::Named(name) | Type::Generic(name, _) => name == "Array" || name == "FrozenArray",
        _ => false,
    }
}

/// Point rejected mutable/computed array declarations at read-only literal data.
fn frozen_array_static_help(declared: &Type) -> String {
    let element = match declared {
        Type::Array(element) | Type::FixedArray(element, _) => {
            crate::semantic::type_checker::types::type_name::<String>(element)
        }
        Type::Generic(_, args) if args.len() == 1 => {
            crate::semantic::type_checker::types::type_name::<String>(&args[0])
        }
        _ => "T".to_string(),
    };
    format!(
        "use `const VALUES: FrozenArray<{element}> = [...];` with literal elements (nested tables use FrozenArray elements)"
    )
}

/// The value of a `const` initializer: a literal, or a negated numeric literal.
fn const_literal(expr: &Expr) -> Option<ConstValue> {
    match expr {
        Expr {
            kind: ExprKind::Integer { value },
            ..
        } => Some(ConstValue::Integer(*value)),
        Expr {
            kind: ExprKind::Char { value },
            ..
        } => Some(ConstValue::Char(*value)),
        Expr {
            kind: ExprKind::Float { value },
            ..
        } => Some(ConstValue::Float(*value)),
        Expr {
            kind: ExprKind::Bool { value },
            ..
        } => Some(ConstValue::Bool(*value)),
        Expr {
            kind: ExprKind::String { value },
            ..
        } => Some(ConstValue::String(value.clone())),
        Expr {
            kind: ExprKind::Unary { data: unary },
            ..
        } if matches!(unary.op, UnaryOp::Neg) => match &unary.expr {
            Expr {
                kind: ExprKind::Integer { value },
                ..
            } => value.checked_neg().map(ConstValue::Integer),
            Expr {
                kind: ExprKind::Float { value },
                ..
            } => Some(ConstValue::Float(-*value)),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
thread_local! {
    static GENERIC_PARAMETER_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod generic_parameter_tests {
    use super::*;
    #[test]
    fn duplicate_detection_has_one_lookup_per_parameter() {
        for count in [1, 16, 256] {
            let parameters = (0..count)
                .map(|i| format!("T{i}"))
                .collect::<Vec<_>>()
                .join(",");
            for duplicate in [false, true] {
                let source = format!(
                    "fn identity<{parameters}{}>(x: i64) -> i64 {{ return x; }}",
                    if duplicate { ",T0" } else { "" }
                );
                GENERIC_PARAMETER_LOOKUPS.with(|visits| visits.set(0));
                let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
                let (_, errors) = Parser::new(tokens).parse();
                assert_eq!(errors.is_empty(), !duplicate);
                if duplicate {
                    assert!(
                        errors
                            .iter()
                            .any(|error| error.message.contains("duplicate type parameter"))
                    );
                }
                let lookups = GENERIC_PARAMETER_LOOKUPS.with(|visits| visits.get());
                assert_eq!(lookups, count + usize::from(duplicate));
                println!(
                    "WILLOW_GENERIC_AUDIT {}",
                    serde_json::json!({"case":"parameter_list", "parameters":count, "duplicate":duplicate, "lookups":lookups})
                );
            }
        }
    }
}

#[cfg(test)]
mod const_diagnostic_tests {
    use super::*;

    #[test]
    fn const_initializer_diagnostic_perspectives() {
        // 12 unsupported forms and 10 supported forms: no semantic expansion.
        for (ty, value, accepted) in [
            ("Array", "[]", false),
            ("Array", "[1]", false),
            ("Array", "[\"alpha\", \"beta\"]", false),
            ("Array<i64>", "[1, 2]", false),
            ("FrozenArray<i64>", "[1, 2]", true),
            ("Array", "[[1], [2]]", false),
            ("i64", "1 + 2", false),
            ("i64", "value()", false),
            ("i64", "OTHER", false),
            ("bool", "!true", false),
            ("String", "\"a\" + \"b\"", false),
            ("i64", "-(1 + 2)", false),
            ("i64", "0", true),
            ("i64", "42", true),
            ("i64", "-42", true),
            ("f64", "0.5", true),
            ("f64", "-0.5", true),
            ("bool", "true", true),
            ("bool", "false", true),
            ("String", "\"\"", true),
            ("String", "\"alpha\"", true),
            ("i64", "(1)", true),
        ] {
            for visibility in ["", "pub "] {
                let source = format!("{visibility}const VALUE: {ty} = {value};");
                let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
                let (_, errors) = Parser::new(tokens).parse();
                if accepted {
                    assert!(errors.is_empty(), "{source}: {errors:?}");
                } else {
                    assert_eq!(errors.len(), 1, "{source}: {errors:?}");
                    let error = &errors[0];
                    assert_eq!(error.code, ErrorCode::E0109, "{source}");
                    assert_eq!(
                        error.message,
                        "`const VALUE` requires a scalar literal or a FrozenArray of constant literals"
                    );
                    assert_eq!(error.labels[0].message, "unsupported constant initializer");
                    assert!(
                        error
                            .helps
                            .iter()
                            .any(|help| help.contains("numeric literals may be negative"))
                    );
                    let array = ty.contains("Array") || value.starts_with('[');
                    let expected = if array {
                        "const VALUES: FrozenArray<"
                    } else {
                        "use a function that returns the value instead"
                    };
                    assert!(
                        error.helps.iter().any(|help| help.contains(expected)),
                        "{source}: {:?}",
                        error.helps
                    );
                    if array {
                        assert!(
                            !error
                                .helps
                                .iter()
                                .any(|help| help.contains("use a function")),
                            "{source}: array help must not recommend a function"
                        );
                    }
                }
            }
        }
    }

    fn parse_errors(source: &str) -> (Program, Vec<Diagnostic>) {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        Parser::new(tokens).parse()
    }

    fn item_names(program: &Program) -> Vec<&str> {
        program
            .items
            .iter()
            .map(|item| match item {
                Item::Effect(e) => e.name.as_str(),
                Item::Function(f) => f.name.as_str(),
                Item::Class(c) => c.name.as_str(),
                Item::Enum(e) => e.name.as_str(),
                Item::Interface(i) => i.name.as_str(),
            })
            .collect()
    }

    // a rejected `const` is fully consumed, so recovery must not
    // skip the next item. Every rejected const is reported once, in source
    // order, and every following valid item is kept.
    #[test]
    fn rejected_consts_do_not_swallow_the_next_item() {
        // (source, expected codes in order, kept item names)
        let cases: &[(&str, &[ErrorCode], &[&str])] = &[
            // The ticket's reproducer: four consecutive const arrays.
            (
                "const KNIGHT: Array<i64> = [6, 10]; const KING: Array<i64> = [1, 7]; \
                 const DIAG: Array<i64> = [7, 9]; const ORTHO: Array<i64> = [1, 8]; fn main() {}",
                &[ErrorCode::E0109; 4],
                &["main"],
            ),
            (
                "const A: Array<i64> = [1]; const B: Array<i64> = [2];",
                &[ErrorCode::E0109; 2],
                &[],
            ),
            (
                "const A: Array<i64> = [1]; fn main() {}",
                &[ErrorCode::E0109],
                &["main"],
            ),
            (
                "const A: Array<i64> = [1]; pub fn f() {}",
                &[ErrorCode::E0109],
                &["f"],
            ),
            (
                "const A: Array<i64> = [1]; fn f() {}",
                &[ErrorCode::E0109],
                &["f"],
            ),
            (
                "const A: Array<i64> = [1]; class C {}",
                &[ErrorCode::E0109],
                &["C"],
            ),
            (
                "const A: Array<i64> = [1]; open class C {}",
                &[ErrorCode::E0109],
                &["C"],
            ),
            (
                "const A: Array<i64> = [1]; enum E { X }",
                &[ErrorCode::E0109],
                &["E"],
            ),
            (
                "const A: Array<i64> = [1]; interface I {}",
                &[ErrorCode::E0109],
                &["I"],
            ),
            (
                "const A: Array<i64> = [1]; const B: i64 = 2;",
                &[ErrorCode::E0109],
                &["B"],
            ),
            (
                "const A: Array<i64> = [1]; pub const B: i64 = 2;",
                &[ErrorCode::E0109],
                &["B"],
            ),
            (
                "pub const A: Array<i64> = [1]; const B: i64 = 2;",
                &[ErrorCode::E0109],
                &["B"],
            ),
            (
                "const A: i64 = 1 + 2; const B: i64 = f(); fn main() {}",
                &[ErrorCode::E0109; 2],
                &["main"],
            ),
            (
                "const A: f64 = 1; const B: i64 = 2;",
                &[ErrorCode::E0201],
                &["B"],
            ),
            ("const A: i32 = 1; const B: i64 = 2;", &[], &["A", "B"]),
            (
                "const A: i32 = 2147483648; const B: i64 = 2;",
                &[ErrorCode::E0052],
                &["B"],
            ),
            (
                "const A: Array<i64> = 1; fn main() {}",
                &[ErrorCode::E0109],
                &["main"],
            ),
            (
                "const A: f64 = 1; const B: Array<i64> = [1]; const C: i32 = 2147483648; const D: bool = 1;",
                &[
                    ErrorCode::E0201,
                    ErrorCode::E0109,
                    ErrorCode::E0052,
                    ErrorCode::E0201,
                ],
                &[],
            ),
            (
                "const A: i64 = 1; const B: Array<i64> = [1]; const C: i64 = 3; const D: FrozenArray<i64> = [2]; const E: i64 = 5;",
                &[ErrorCode::E0109],
                &["A", "C", "D", "E"],
            ),
            (
                "const A: i64 = 1; const B: Array<i64> = [1]; const C: i64 = 3; const D: FrozenArray<i64> = [1 + 1]; const E: i64 = 5;",
                &[ErrorCode::E0109; 2],
                &["A", "C", "E"],
            ),
            (
                "fn main() {} const A: Array<i64> = [1];",
                &[ErrorCode::E0109],
                &["main"],
            ),
            (
                "const A: Array<i64> = [[1], [2]]; fn main() {}",
                &[ErrorCode::E0109],
                &["main"],
            ),
            // A syntax error inside a const still recovers to the next item.
            (
                "const A: i64 = ; const B: i64 = 2;",
                &[ErrorCode::E0102],
                &["B"],
            ),
            // A missing `;` fails on the next item's first token, which is kept.
            (
                "const A: i64 = 1 const B: i64 = 2;",
                &[ErrorCode::E0102],
                &["B"],
            ),
            (
                "const A: i64 = 1 fn main() {}",
                &[ErrorCode::E0102],
                &["main"],
            ),
            (
                "const A: i64 = 1 pub fn f() {} const B: Array<i64> = [1] class C {}",
                &[ErrorCode::E0102, ErrorCode::E0102],
                &["f", "C"],
            ),
        ];
        for (source, codes, kept) in cases {
            let (program, errors) = parse_errors(source);
            let actual: Vec<_> = errors.iter().map(|error| error.code).collect();
            assert_eq!(&actual, codes, "{source}: {errors:#?}");
            assert_eq!(&item_names(&program), kept, "{source}");
        }
    }

    // Recovery work stays linear: n rejected consts yield n diagnostics and keep
    // every interleaved valid item.
    #[test]
    fn rejected_const_recovery_scales_linearly() {
        for count in [1, 16, 256] {
            let source = (0..count)
                .map(|i| format!("const A{i}: Array<i64> = [{i}]; const B{i}: i64 = {i};"))
                .collect::<String>();
            let (program, errors) = parse_errors(&source);
            assert_eq!(errors.len(), count);
            assert!(errors.iter().all(|error| error.code == ErrorCode::E0109));
            assert_eq!(program.items.len(), count);
        }
    }
}

#[cfg(test)]
mod effect_contract_diagnostic_tests {
    use super::*;
    use crate::diagnostics::FileId;
    use crate::lexer::Lexer;

    thread_local! {
        pub(super) static CONTRACT_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static EDIT_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn purity_spelling_normalization_and_bounded_work() {
        for (attributes, expected) in [
            ("@pure", 1),
            ("@effects(pure)", 1),
            ("@verified", 2),
            ("@pure @verified", 2),
            ("@verified @pure", 2),
            ("@effects(pure) @pure", 1),
            ("@pure @effects(pure)", 1),
            ("@effects(pure, pure)", 1),
            ("@effects(pure, no_panic)", 2),
            ("@effects(pure, no_io_except_callbacks)", 2),
            ("@verified @effects(pure, no_panic)", 3),
            (
                "@effects(no_wait, no_block, no_suspend, no_io, no_panic, no_alloc, pure) @verified @sending",
                9,
            ),
        ] {
            for count in [1, 16, 256, 4096] {
                let source = format!("{} fn f() {{}}", attributes.repeat(count));
                let tokens = Lexer::new(&source).tokenize().unwrap();
                CONTRACT_COMPARISONS.with(|n| n.set(0));
                let (program, errors) = Parser::new(tokens).parse();
                assert!(errors.is_empty(), "{attributes}: {errors:?}");
                let Item::Function(f) = &program.items[0] else {
                    panic!("function")
                };
                assert_eq!(f.effect_contracts.len(), expected);
                let pure = f
                    .effect_contracts
                    .iter()
                    .find(|c| c.kind == EffectContractKind::Pure)
                    .unwrap();
                assert!(pure.span.end <= attributes.len());
                // At most nine bounded set comparisons per written contract.
                assert!(CONTRACT_COMPARISONS.with(|n| n.get()) <= 81 * count);
                let restored: Program =
                    serde_json::from_str(&serde_json::to_string(&program).unwrap()).unwrap();
                let Item::Function(restored) = &restored.items[0] else {
                    panic!("function")
                };
                assert_eq!(f.effect_contracts, restored.effect_contracts);
            }
        }
    }

    #[test]
    fn effect_contract_unknown_names_have_precise_spans_and_help() {
        // Substitution, deletion, insertion, case, distant name and stable tie.
        for (name, closest) in [
            ("pur", "pure"),
            ("no_wai", "no_wait"),
            ("no_waitt", "no_wait"),
            ("no_wxit", "no_wait"),
            ("NO_WAIT", "no_wait"),
            ("no_bloc", "no_block"),
            ("no_blockk", "no_block"),
            ("no_blook", "no_block"),
            ("no_allo", "no_alloc"),
            ("no_pani", "no_panic"),
            ("no_suspen", "no_suspend"),
            ("no_suspendd", "no_suspend"),
            ("no_suspond", "no_suspend"),
            ("no_", "no_io"),
        ] {
            for source in [
                format!("@effects({name}) fn f() {{}}"),
                format!("@effects(no_wait, {name}, no_block) fn f() {{}}"),
                format!("@effects(no_wait)\n@effects({name}) fn f() {{}}"),
                format!("class C {{ @effects({name}) fn f(self) {{}} }}"),
                format!("interface I {{ @effects({name}) fn f(self); }}"),
                format!("// offset\n@effects(  {name}  ) fn f() {{}}"),
            ] {
                let tokens = Lexer::with_file_id(&source, FileId(7)).tokenize().unwrap();
                let (program, mut errors) = Parser::new(tokens).parse();
                if errors.is_empty() {
                    let mut checker = crate::semantic::type_checker::TypeChecker::new();
                    checker.check_program(&program);
                    errors = checker.errors;
                }
                let error = errors.iter().find(|e| e.code == ErrorCode::E0102).unwrap();
                assert_eq!(error.code, ErrorCode::E0102);
                let span = error.labels[0].span;
                assert_eq!(span.file_id, FileId(7));
                assert_eq!(&source[span.start..span.end], name, "{source}");
                assert!(
                    error
                        .helps
                        .iter()
                        .any(|help| help.contains(&format!("did you mean `{closest}`?"))),
                    "{source}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn effect_contract_valid_names_and_syntax_errors_are_preserved() {
        for attribute in [
            "@effects(no_wait)",
            "@effects(no_block)",
            "@effects(no_suspend)",
            "@effects(no_io)",
            "@effects(no_wait, no_block, no_suspend)",
            "@pure",
            "@verified",
        ] {
            let source = format!("{attribute} fn f() {{}}");
            let tokens = Lexer::new(&source).tokenize().unwrap();
            assert!(Parser::new(tokens).parse().1.is_empty(), "{source}");
        }
        for attribute in [
            "@effects()",
            "@effects(1)",
            "@effects(no_wait,)",
            "@effects(no_wait",
            "@unknown",
        ] {
            let source = format!("{attribute} fn f() {{}}");
            let tokens = Lexer::new(&source).tokenize().unwrap();
            let errors = Parser::new(tokens).parse().1;
            assert!(!errors.is_empty(), "{source}");
            assert!(
                errors
                    .iter()
                    .all(|e| e.helps.iter().all(|h| !h.contains("did you mean")))
            );
        }
    }

    #[test]
    fn effect_contract_suggestion_work_is_linear_in_name_length() {
        for length in [16, 256, 4096] {
            EDIT_CELLS.with(|n| n.set(0));
            closest_effect_contract(&"x".repeat(length));
            let vocabulary_bytes: usize = EFFECT_CONTRACT_NAMES.iter().map(|name| name.len()).sum();
            EDIT_CELLS.with(|n| assert_eq!(n.get(), vocabulary_bytes * length));
        }
    }
}

fn unsupported_where(span: Span) -> Diagnostic {
    Diagnostic::new(
        Severity::Error,
        ErrorCode::E0102,
        "`where` clauses are not supported here",
    )
    .with_label(Label::primary(span, "`where` clause"))
}
