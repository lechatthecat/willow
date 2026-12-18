pub mod token;

#[cfg(test)]
mod unicode_tests;

use crate::diagnostics::{Diagnostic, DiagnosticPhase, ErrorCode, FileId, Label, Severity, Span};
use crate::errors::LexError;
use token::{Token, TokenKind};

pub struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    col: usize,
    file_id: FileId,
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str) -> Self {
        Self::with_file_id(src, FileId::ENTRY)
    }

    pub fn with_file_id(src: &'a str, file_id: FileId) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
            file_id,
        }
    }

    pub(crate) fn block_end(&mut self) -> Option<usize> {
        let mut depth = 0usize;
        loop {
            self.skip_whitespace_and_comments().ok()?;
            if self.pos >= self.bytes.len() {
                return None;
            }
            match self.next_token().ok()?? {
                TokenKind::LBrace => depth += 1,
                TokenKind::RBrace => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(self.pos);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn tokenize(&mut self) -> Result<Vec<Token>, LexError> {
        let mut tokens = Vec::new();
        let mut errors = Vec::new();

        loop {
            if let Err(diag) = self.skip_whitespace_and_comments() {
                // An unterminated block comment consumes to end of input; record
                // the error and let the next iteration emit `Eof` and finish.
                errors.push(diag.with_phase(DiagnosticPhase::Lexing));
            }
            if self.pos >= self.bytes.len() {
                tokens.push(Token::new(TokenKind::Eof, self.span(self.pos, self.pos)));
                break;
            }

            let start = self.pos;
            let line = self.line;
            let col = self.col;

            match self.next_token() {
                Ok(Some(kind)) => {
                    let span = self.span_at(start, self.pos, line, col);
                    tokens.push(Token::new(kind, span));
                }
                Ok(None) => {}
                Err(diag) => {
                    errors.push(diag.with_phase(DiagnosticPhase::Lexing));
                }
            }
        }

        if errors.is_empty() {
            Ok(tokens)
        } else {
            Err(LexError::new(errors))
        }
    }

    fn next_token(&mut self) -> Result<Option<TokenKind>, Diagnostic> {
        let b = self.bytes[self.pos];
        let kind = match b {
            b'+' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::PlusEq
                } else {
                    TokenKind::Plus
                }
            }
            b'-' => {
                self.advance();
                if self.peek() == Some(b'>') {
                    self.advance();
                    TokenKind::Arrow
                } else if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::MinusEq
                } else {
                    TokenKind::Minus
                }
            }
            b'*' => {
                self.advance();
                // Maximal munch: `**` is exponentiation, so `***` is `**` then
                // `*`. `**=` remains `**` followed by `=`.
                if self.peek() == Some(b'*') {
                    self.advance();
                    TokenKind::StarStar
                } else if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::StarEq
                } else {
                    TokenKind::Star
                }
            }
            b'/' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::SlashEq
                } else {
                    TokenKind::Slash
                }
            }
            b'%' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::PercentEq
                } else {
                    TokenKind::Percent
                }
            }
            b'!' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::BangEq
                } else {
                    TokenKind::Bang
                }
            }
            b'=' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::EqEq
                } else if self.peek() == Some(b'>') {
                    self.advance();
                    TokenKind::FatArrow
                } else {
                    TokenKind::Eq
                }
            }
            b'<' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::LtEq
                } else {
                    TokenKind::Lt
                }
            }
            b'>' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::GtEq
                } else {
                    TokenKind::Gt
                }
            }
            b'&' => {
                self.advance();
                if self.peek() == Some(b'&') {
                    self.advance();
                    TokenKind::And
                } else if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::AmpersandEq
                } else {
                    TokenKind::Ampersand
                }
            }
            b'|' => {
                self.advance();
                if self.peek() == Some(b'|') {
                    self.advance();
                    TokenKind::Or
                } else if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::PipeEq
                } else {
                    TokenKind::Pipe
                }
            }
            b'^' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::CaretEq
                } else {
                    TokenKind::Caret
                }
            }
            b'"' => return self.lex_string().map(Some),
            b'\'' => return self.lex_char().map(Some),
            b'@' => {
                self.advance();
                TokenKind::At
            }
            b';' => {
                self.advance();
                TokenKind::Semicolon
            }
            b':' => {
                self.advance();
                if self.peek() == Some(b':') {
                    self.advance();
                    TokenKind::ColonColon
                } else {
                    TokenKind::Colon
                }
            }
            b',' => {
                self.advance();
                TokenKind::Comma
            }
            b'.' => {
                self.advance();
                if self.peek() == Some(b'.') {
                    self.advance();
                    TokenKind::DotDot
                } else {
                    TokenKind::Dot
                }
            }
            b'{' => {
                self.advance();
                TokenKind::LBrace
            }
            b'}' => {
                self.advance();
                TokenKind::RBrace
            }
            b'(' => {
                self.advance();
                TokenKind::LParen
            }
            b')' => {
                self.advance();
                TokenKind::RParen
            }
            b'[' => {
                self.advance();
                TokenKind::LBracket
            }
            b']' => {
                self.advance();
                TokenKind::RBracket
            }
            b'?' => {
                self.advance();
                TokenKind::Question
            }
            b'b' if self.bytes.get(self.pos + 1) == Some(&b'\'') => {
                return self.lex_byte().map(Some);
            }
            b'0'..=b'9' => return self.lex_number().map(Some),
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => self.lex_ident_or_keyword(),
            _ => return Err(self.err_invalid_char()),
        };
        Ok(Some(kind))
    }

    fn err_invalid_char(&mut self) -> Diagnostic {
        let start = self.pos;
        let line = self.line;
        let col = self.col;
        // Token boundaries are UTF-8 boundaries. Recover by one scalar, keeping
        // byte offsets for the span and scalar columns for the next token.
        let ch = self.advance_char().expect("token starts at a character");
        let span = self.span_at(start, self.pos, line, col);
        Diagnostic::new(
            Severity::Error,
            ErrorCode::E0050,
            format!("invalid character `{ch}`"),
        )
        .with_label(Label::primary(span, "invalid character"))
    }

    fn err_unterminated_string_at(&mut self, start: usize, line: usize, col: usize) -> Diagnostic {
        // consume the opening quote and scan to end of line
        if self.pos == start {
            self.advance();
        }
        while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
            self.advance();
        }
        let span = self.span_at(start, start + 1, line, col);
        Diagnostic::new(
            Severity::Error,
            ErrorCode::E0050,
            "unterminated string literal",
        )
        .with_label(Label::primary(span, "string starts here but never ends"))
    }

    /// Scan once without allocating, including malformed long literals.
    fn lex_char(&mut self) -> Result<TokenKind, Diagnostic> {
        let start = self.pos;
        let line = self.line;
        let col = self.col;
        self.advance();
        let body_start = self.pos;
        while let Some(byte) = self.peek() {
            if matches!(byte, b'\n' | b'\r') {
                break;
            }
            if byte == b'\'' {
                let end = self.pos;
                self.advance();
                if let Some(value) = char_literal_value(&self.src[body_start..end]) {
                    return Ok(TokenKind::CharLiteral(value));
                }
                break;
            }
            self.advance_char();
            if byte == b'\\' && !matches!(self.peek(), None | Some(b'\n' | b'\r')) {
                self.advance_char();
            }
        }
        Err(Diagnostic::new(
            Severity::Error,
            ErrorCode::E0050,
            "invalid character literal",
        )
        .with_label(Label::primary(
            self.span_at(start, self.pos, line, col),
            "expected exactly one Unicode scalar value or a valid escape",
        )))
    }

    /// Byte literals remain contextually typed integers (0..=255).
    /// Scan once, retaining only offsets even for malformed long literals.
    fn lex_byte(&mut self) -> Result<TokenKind, Diagnostic> {
        let start = self.pos;
        let line = self.line;
        let col = self.col;
        self.advance(); // b
        self.advance(); // opening quote
        let body_start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'\n' || b == b'\r' {
                break;
            }
            if b == b'\'' {
                let end = self.pos;
                self.advance();
                let body = &self.bytes[body_start..end];
                let value = match body {
                    [b] if (b' '..=b'~').contains(b) && *b != b'\\' => Some(*b),
                    [b'\\', b'n'] => Some(b'\n'),
                    [b'\\', b'r'] => Some(b'\r'),
                    [b'\\', b't'] => Some(b'\t'),
                    [b'\\', b'e'] => Some(0x1b),
                    [b'\\', b'0'] => Some(0),
                    [b'\\', b @ (b'\\' | b'\'' | b'"')] => Some(*b),
                    [b'\\', b'x', hi, lo] => (*hi as char)
                        .to_digit(16)
                        .zip((*lo as char).to_digit(16))
                        .map(|(hi, lo)| (hi * 16 + lo) as u8),
                    _ => None,
                };
                return value
                    .map(|b| TokenKind::Integer(i128::from(b)))
                    .ok_or_else(|| self.err_byte_literal(start, line, col));
            }
            self.advance_char();
            if b == b'\\' && !matches!(self.peek(), None | Some(b'\n' | b'\r')) {
                self.advance_char();
            }
        }
        Err(self.err_byte_literal(start, line, col))
    }

    fn err_byte_literal(&self, start: usize, line: usize, col: usize) -> Diagnostic {
        Diagnostic::new(Severity::Error, ErrorCode::E0050, "invalid byte literal").with_label(
            Label::primary(
                self.span_at(start, self.pos, line, col),
                r#"expected one ASCII character or escape (\n, \r, \t, \e, \0, \\, \', \", \xHH)"#,
            ),
        )
    }

    fn lex_string(&mut self) -> Result<TokenKind, Diagnostic> {
        let start = self.pos;
        let line = self.line;
        let col = self.col;
        self.advance(); // opening quote

        let mut value = String::new();
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.advance();
                    return Ok(TokenKind::StringLiteral(value));
                }
                b'\n' => {
                    self.advance();
                    value.push('\n');
                }
                b'\\' => {
                    self.advance();
                    if self.pos >= self.bytes.len() || self.bytes[self.pos] == b'\n' {
                        return Err(self.err_unterminated_string_at(start, line, col));
                    }
                    let escaped = match self.advance_char().unwrap_or('\0') {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        'e' => '\x1b',
                        '"' => '"',
                        '\\' => '\\',
                        '0' => '\0',
                        other => other,
                    };
                    value.push(escaped);
                }
                _ => {
                    if let Some(ch) = self.advance_char() {
                        value.push(ch);
                    }
                }
            }
        }

        Err(self.err_unterminated_string_at(start, line, col))
    }

    /// Lexes a numeric literal. Rules:
    ///
    /// - `0x` (hex), `0o` (octal) and `0b` (binary) prefixes introduce an
    ///   integer literal; hex digits may be either case, the prefix must be
    ///   lowercase.
    /// - `_` is a digit separator. It may appear only between two digits, or
    ///   directly after a radix prefix (`0x_FF`); a leading, trailing or
    ///   doubled `_` is rejected. Decimal integers and both halves of a float
    ///   accept separators too.
    /// - An integer magnitude must fit `u64`; checking later applies the
    ///   contextual type or the default `i64` range without discarding bits.
    /// - A decimal literal with a fraction or an exponent (`1e3`, `2.5E-4`) is
    ///   an `f64`. Its value is the runtime `f64::parse` of
    ///   the text without separators; a value that rounds to infinity is E0052.
    fn lex_number(&mut self) -> Result<TokenKind, Diagnostic> {
        let start = self.pos;
        let line = self.line;
        let col = self.col;
        if self.bytes[self.pos] == b'0' {
            let radix = match self.bytes.get(self.pos + 1) {
                Some(b'x' | b'X') => Some(16),
                Some(b'o' | b'O') => Some(8),
                Some(b'b' | b'B') => Some(2),
                _ => None,
            };
            if let Some(radix) = radix {
                return self.lex_prefixed_integer(radix, start, line, col);
            }
        }
        self.skip_decimal_digits();
        let mut is_float = false;
        if self.pos + 1 < self.bytes.len()
            && self.bytes[self.pos] == b'.'
            && self.bytes[self.pos + 1].is_ascii_digit()
        {
            self.advance(); // consume '.'
            self.skip_decimal_digits();
            is_float = true;
        } else if self.bytes.get(self.pos) == Some(&b'.') && self.starts_exponent(self.pos + 1) {
            // `1.e3`: a point needs fractional digits. Rejecting it here keeps
            // the literal from lexing as a field access `1 . e3`.
            self.advance(); // consume '.'
            self.skip_exponent();
            let s = &self.src[start..self.pos];
            return Err(self.err_float_literal(FloatError::MissingFraction, s, start, line, col));
        }
        let exponent_at = self.pos;
        if matches!(self.peek(), Some(b'e' | b'E')) {
            if !self.skip_exponent() {
                let s = &self.src[start..self.pos];
                return Err(self.err_float_literal(
                    FloatError::NoExponentDigits,
                    s,
                    start,
                    line,
                    col,
                ));
            }
            is_float = true;
        }
        if is_float {
            let s = &self.src[start..self.pos];
            // Only the separator rules apply; a mantissa or exponent may exceed
            // `i64`. The sign and `e` sit outside every checked digit run.
            let (mantissa, exponent) = s.split_at(exponent_at - start);
            let exponent = exponent.get(1..).map(|e| e.trim_start_matches(['+', '-']));
            for part in mantissa.split('.').chain(exponent) {
                match scan_digits(part.as_bytes(), 10) {
                    Ok(_) | Err(NumberError::OutOfRange) => {}
                    Err(err) => {
                        return Err(self.err_numeric_literal(err, s, 10, start, line, col));
                    }
                }
            }
            // The text is now valid Rust float syntax once separators are
            // removed, so this is the exact parse `f64::parse` performs at
            // runtime: correctly rounded, subnormals and underflow to zero
            // included. Only overflow to infinity is rejected.
            let f: f64 = if s.contains('_') {
                s.replace('_', "").parse()
            } else {
                s.parse()
            }
            .expect("validated float literal is valid `f64` syntax");
            if f.is_infinite() {
                return Err(self.err_float_literal(FloatError::OutOfRange, s, start, line, col));
            }
            return Ok(TokenKind::Float(f));
        }
        let s = &self.src[start..self.pos];
        // Preserve the full unsigned magnitude until contextual type checking.
        // Values beyond every supported integer type remain lexical errors.
        match scan_digits(s.as_bytes(), 10) {
            Ok(n) => Ok(TokenKind::Integer(n)),
            Err(err) => Err(self.err_numeric_literal(err, s, 10, start, line, col)),
        }
    }

    fn skip_decimal_digits(&mut self) {
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_digit() || self.bytes[self.pos] == b'_')
        {
            self.advance();
        }
    }

    /// Whether an exponent (`e`/`E`, an optional sign, then a digit) starts
    /// at `at`.
    fn starts_exponent(&self, at: usize) -> bool {
        if !matches!(self.bytes.get(at), Some(b'e' | b'E')) {
            return false;
        }
        let digit_at = match self.bytes.get(at + 1) {
            Some(b'+' | b'-') => at + 2,
            _ => at + 1,
        };
        self.bytes.get(digit_at).is_some_and(u8::is_ascii_digit)
    }

    /// Consumes `e`/`E`, an optional sign and the exponent digits (with
    /// separators). Returns whether the exponent has at least one digit.
    fn skip_exponent(&mut self) -> bool {
        self.advance(); // 'e' / 'E'
        if matches!(self.peek(), Some(b'+' | b'-')) {
            self.advance();
        }
        let digits_at = self.pos;
        self.skip_decimal_digits();
        self.bytes[digits_at..self.pos]
            .iter()
            .any(u8::is_ascii_digit)
    }

    /// Lexes `0x…`/`0o…`/`0b…`. The body takes every following identifier
    /// byte so that `0b102` or `0xFG` is one malformed literal with a precise
    /// diagnostic rather than a literal glued to an identifier.
    fn lex_prefixed_integer(
        &mut self,
        radix: u32,
        start: usize,
        line: usize,
        col: usize,
    ) -> Result<TokenKind, Diagnostic> {
        self.advance(); // '0'
        self.advance(); // prefix letter
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_alphanumeric() || self.bytes[self.pos] == b'_')
        {
            self.advance();
        }
        let s = &self.src[start..self.pos];
        if self.bytes[start + 1].is_ascii_uppercase() {
            return Err(self.err_numeric_literal(
                NumberError::UppercasePrefix,
                s,
                radix,
                start,
                line,
                col,
            ));
        }
        let body = &s.as_bytes()[2..];
        // One `_` may directly follow the prefix (`0x_FF`).
        let body = match body {
            [b'_', rest @ ..] if rest.first().is_some_and(|b| b.is_ascii_alphanumeric()) => rest,
            _ => body,
        };
        match scan_digits(body, radix) {
            Ok(n) => Ok(TokenKind::Integer(n)),
            Err(NumberError::InvalidDigit(offset)) => {
                // Translate the body offset back to a literal offset.
                let offset = s.len() - body.len() + offset;
                Err(self.err_numeric_literal(
                    NumberError::InvalidDigit(offset),
                    s,
                    radix,
                    start,
                    line,
                    col,
                ))
            }
            Err(err) => Err(self.err_numeric_literal(err, s, radix, start, line, col)),
        }
    }

    fn err_numeric_literal(
        &self,
        err: NumberError,
        lit: &str,
        radix: u32,
        start: usize,
        line: usize,
        col: usize,
    ) -> Diagnostic {
        let span = self.span_at(start, self.pos, line, col);
        let (kind, prefix, digits) = match radix {
            16 => ("hexadecimal", "0x", "`0`-`9` and `a`-`f` (either case)"),
            8 => ("octal", "0o", "`0`-`7`"),
            2 => ("binary", "0b", "`0` and `1`"),
            _ => ("decimal", "", "`0`-`9`"),
        };
        match err {
            NumberError::OutOfRange => Diagnostic::new(
                Severity::Error,
                ErrorCode::E0052,
                format!("integer literal `{lit}` out of range for `u64`"),
            )
            .with_label(Label::primary(span, "value does not fit in `u64`"))
            .with_help(format!(
                "integer literal magnitudes range from 0 to {}",
                u64::MAX
            )),
            NumberError::InvalidDigit(offset) => {
                let digit = lit.as_bytes()[offset] as char;
                let span = self.span_at(start + offset, start + offset + 1, line, col + offset);
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0050,
                    format!("invalid digit `{digit}` in {kind} literal `{lit}`"),
                )
                .with_label(Label::primary(span, format!("not a {kind} digit")))
                .with_help(format!("{kind} digits are {digits}"))
            }
            NumberError::NoDigits => Diagnostic::new(
                Severity::Error,
                ErrorCode::E0050,
                format!("{kind} literal `{lit}` has no digits"),
            )
            .with_label(Label::primary(
                span,
                format!("expected digits after `{prefix}`"),
            )),
            NumberError::MisplacedSeparator => Diagnostic::new(
                Severity::Error,
                ErrorCode::E0050,
                format!("misplaced `_` in numeric literal `{lit}`"),
            )
            .with_label(Label::primary(span, "`_` must sit between two digits"))
            .with_help(
                "a `_` separator may appear only between two digits, or directly after \
                 a `0x`, `0o` or `0b` prefix",
            ),
            NumberError::UppercasePrefix => Diagnostic::new(
                Severity::Error,
                ErrorCode::E0050,
                format!("uppercase radix prefix in `{lit}`"),
            )
            .with_label(Label::primary(span, "radix prefix must be lowercase"))
            .with_help(format!("write `{prefix}`")),
        }
    }

    fn err_float_literal(
        &self,
        err: FloatError,
        lit: &str,
        start: usize,
        line: usize,
        col: usize,
    ) -> Diagnostic {
        let span = self.span_at(start, self.pos, line, col);
        match err {
            FloatError::NoExponentDigits => Diagnostic::new(
                Severity::Error,
                ErrorCode::E0050,
                format!("float literal `{lit}` has no exponent digits"),
            )
            .with_label(Label::primary(span, "expected digits after the exponent"))
            .with_help(
                "an exponent is `e` or `E`, an optional `+` or `-`, then digits: `1e3`, `2.5e-4`",
            ),
            FloatError::MissingFraction => {
                let fixed = lit.replacen('.', ".0", 1);
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0050,
                    format!("float literal `{lit}` has no digits after `.`"),
                )
                .with_label(Label::primary(span, "expected digits after the point"))
                .with_help(format!("write `{fixed}`"))
            }
            FloatError::OutOfRange => Diagnostic::new(
                Severity::Error,
                ErrorCode::E0052,
                format!("float literal `{lit}` out of range for `f64`"),
            )
            .with_label(Label::primary(span, "value rounds to infinity"))
            .with_help(format!("the largest finite `f64` is {:e}", f64::MAX)),
        }
    }

    fn lex_ident_or_keyword(&mut self) -> TokenKind {
        let start = self.pos;
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_alphanumeric() || self.bytes[self.pos] == b'_')
        {
            self.advance();
        }
        let word = &self.src[start..self.pos];
        match word {
            "fn" => TokenKind::Fn,
            "let" => TokenKind::Let,
            "mut" => TokenKind::Mut,
            "if" => TokenKind::If,
            "else" => TokenKind::Else,
            "while" => TokenKind::While,
            "break" => TokenKind::Break,
            "continue" => TokenKind::Continue,
            "defer" => TokenKind::Defer,
            "for" => TokenKind::For,
            "in" => TokenKind::In,
            "return" => TokenKind::Return,
            "true" => TokenKind::True,
            "false" => TokenKind::False,
            "nil" => TokenKind::Nil,
            "class" => TokenKind::Class,
            "pub" => TokenKind::Pub,
            "prot" => TokenKind::Prot,
            "override" => TokenKind::Override,
            "static" => TokenKind::Static,
            "new" => TokenKind::New,
            "extends" => TokenKind::Extends,
            "interface" => TokenKind::Interface,
            "implements" => TokenKind::Implements,
            "self" => TokenKind::SelfKw,
            "import" => TokenKind::Import,
            "module" => TokenKind::Module,
            "as" => TokenKind::As,
            "async" => TokenKind::Async,
            "await" => TokenKind::Await,
            "spawn" => TokenKind::Spawn,
            "select" => TokenKind::Select,
            "match" => TokenKind::Match,
            "enum" => TokenKind::Enum,
            "const" => TokenKind::Const,
            "i64" => TokenKind::I64,
            "i8" => TokenKind::I8,
            "i16" => TokenKind::I16,
            "i32" => TokenKind::I32,
            "u16" => TokenKind::U16,
            "u32" => TokenKind::U32,
            "u64" => TokenKind::U64,
            "char" => TokenKind::Char,
            "u8" => TokenKind::U8,
            "f64" => TokenKind::F64,
            "bool" => TokenKind::Bool,
            _ => TokenKind::Ident(word.to_string()),
        }
    }

    fn skip_whitespace_and_comments(&mut self) -> Result<(), Diagnostic> {
        loop {
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
                if self.bytes[self.pos] == b'\n' {
                    self.line += 1;
                    self.col = 1;
                } else {
                    self.col += 1;
                }
                self.pos += 1;
            }
            // line comments
            if self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos] == b'/'
                && self.bytes[self.pos + 1] == b'/'
            {
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.advance_char();
                }
            } else if self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos] == b'/'
                && self.bytes[self.pos + 1] == b'*'
            {
                // block comments (Rust-style, may nest)
                self.skip_block_comment()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    /// Skip a `/* ... */` block comment. Block comments nest, so `/* /* */ */`
    /// is a single comment. Returns an `unterminated block comment` error if the
    /// input ends before the outermost comment is closed. Assumes the cursor is
    /// positioned at the opening `/*`.
    fn skip_block_comment(&mut self) -> Result<(), Diagnostic> {
        let start = self.pos;
        let line = self.line;
        let col = self.col;
        self.advance(); // '/'
        self.advance(); // '*'
        let mut depth = 1usize;
        while self.pos < self.bytes.len() {
            if self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos] == b'/'
                && self.bytes[self.pos + 1] == b'*'
            {
                self.advance();
                self.advance();
                depth += 1;
            } else if self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos] == b'*'
                && self.bytes[self.pos + 1] == b'/'
            {
                self.advance();
                self.advance();
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            } else {
                self.advance_char();
            }
        }
        let span = self.span_at(start, start + 2, line, col);
        Err(Diagnostic::new(
            Severity::Error,
            ErrorCode::E0050,
            "unterminated block comment",
        )
        .with_label(Label::primary(
            span,
            "block comment starts here but is never closed",
        )))
    }

    fn advance(&mut self) {
        if self.pos < self.bytes.len() {
            if self.bytes[self.pos] == b'\n' {
                self.line += 1;
                self.col = 1;
            } else {
                self.col += 1;
            }
            self.pos += 1;
        }
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.src.get(self.pos..)?.chars().next()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(ch)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn span(&self, start: usize, end: usize) -> Span {
        self.span_at(start, end, self.line, self.col)
    }

    fn span_at(&self, start: usize, end: usize, line: usize, col: usize) -> Span {
        Span::in_file(self.file_id, start, end, line, col)
    }
}

/// Decode only after the scanner has found the matching quote. No input-sized
/// buffer or recursive escape parser is needed.
fn char_literal_value(body: &str) -> Option<char> {
    if let Some(escape) = body.strip_prefix('\\') {
        return match escape {
            "n" => Some('\n'),
            "r" => Some('\r'),
            "t" => Some('\t'),
            "e" => Some('\u{1b}'),
            "0" => Some('\0'),
            "\\" => Some('\\'),
            "'" => Some('\''),
            "\"" => Some('"'),
            _ => {
                let digits = if let Some(hex) = escape.strip_prefix('x') {
                    if hex.len() != 2 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return None;
                    }
                    let value = u32::from_str_radix(hex, 16).ok()?;
                    return char::from_u32(value).filter(|_| value <= 0x7f);
                } else {
                    escape.strip_prefix("u{")?.strip_suffix('}')?
                };
                if digits.is_empty()
                    || digits.len() > 6
                    || !digits.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return None;
                }
                char::from_u32(u32::from_str_radix(digits, 16).ok()?)
            }
        };
    }
    let mut chars = body.chars();
    let value = chars.next()?;
    (chars.next().is_none() && !value.is_control()).then_some(value)
}

/// Why a float literal is malformed beyond its digit runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FloatError {
    /// `1e`, `1e+`, `1e_`: an exponent marker without digits.
    NoExponentDigits,
    /// `1.e3`: a point followed directly by an exponent.
    MissingFraction,
    /// The value rounds to infinity (`1e309`).
    OutOfRange,
}

/// Why a digit sequence is not a valid integer magnitude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumberError {
    /// Byte offset of the first byte that is not a digit of the radix.
    InvalidDigit(usize),
    NoDigits,
    MisplacedSeparator,
    OutOfRange,
    UppercasePrefix,
}

/// Validates `digits` (digits of `radix` and `_` separators, no prefix) and
/// returns their value in one pass. Errors are reported in priority order:
/// the first invalid digit, then an empty body, then a misplaced separator,
/// then overflow, so the diagnostic names the most specific problem.
fn scan_digits(digits: &[u8], radix: u32) -> Result<i128, NumberError> {
    let mut value: u64 = 0;
    let mut overflow = false;
    let mut count = 0usize;
    let mut misplaced = false;
    for (i, &b) in digits.iter().enumerate() {
        if b == b'_' {
            // A separator needs a digit on both sides.
            let after = digits.get(i + 1).is_some_and(|n| *n != b'_');
            if i == 0 || !after {
                misplaced = true;
            }
            continue;
        }
        let Some(d) = (b as char).to_digit(radix) else {
            return Err(NumberError::InvalidDigit(i));
        };
        count += 1;
        match value
            .checked_mul(u64::from(radix))
            .and_then(|v| v.checked_add(u64::from(d)))
        {
            Some(v) => value = v,
            None => overflow = true,
        }
    }
    if count == 0 {
        Err(NumberError::NoDigits)
    } else if misplaced {
        Err(NumberError::MisplacedSeparator)
    } else if overflow {
        Err(NumberError::OutOfRange)
    } else {
        Ok(i128::from(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use token::TokenKind;

    // Tokenize and return the kinds (without the trailing Eof) on success.
    fn kinds(src: &str) -> Result<Vec<TokenKind>, LexError> {
        Lexer::new(src).tokenize().map(|toks| {
            toks.into_iter()
                .map(|t| t.kind)
                .filter(|k| *k != TokenKind::Eof)
                .collect()
        })
    }

    fn first_error(src: &str) -> Diagnostic {
        Lexer::new(src)
            .tokenize()
            .err()
            .and_then(|mut e| e.drain(..).next())
            .expect("expected a lexer error")
    }

    // ── Block comments: valid ────────────────────────────────────────────────

    // Perspective 1: a simple block comment between tokens is skipped.
    #[test]
    fn block_comment_between_tokens() {
        assert_eq!(
            kinds("1 /* c */ + 2").unwrap(),
            vec![
                TokenKind::Integer(1),
                TokenKind::Plus,
                TokenKind::Integer(2)
            ]
        );
    }

    // Perspective 2: a block comment spanning multiple lines is skipped.
    #[test]
    fn block_comment_multiline() {
        assert_eq!(
            kinds("1 /* line one\n line two */ 2").unwrap(),
            vec![TokenKind::Integer(1), TokenKind::Integer(2)]
        );
    }

    // Perspective 3: an empty block comment `/**/` is valid.
    #[test]
    fn block_comment_empty() {
        assert_eq!(kinds("/**/ 5").unwrap(), vec![TokenKind::Integer(5)]);
    }

    // Perspective 4: block comments nest (`/* /* */ */` is one comment).
    #[test]
    fn block_comment_nested() {
        assert_eq!(
            kinds("1 /* a /* b */ c */ 2").unwrap(),
            vec![TokenKind::Integer(1), TokenKind::Integer(2)]
        );
    }

    // Perspective 5: deeply nested block comments (3 levels) are one comment.
    #[test]
    fn block_comment_deeply_nested() {
        assert_eq!(
            kinds("/* a /* b /* c */ d */ e */ 9").unwrap(),
            vec![TokenKind::Integer(9)]
        );
    }

    // Perspective 6: a `//` inside a block comment does not change nesting.
    #[test]
    fn block_comment_contains_line_marker() {
        assert_eq!(
            kinds("/* not a // line comment */ 3").unwrap(),
            vec![TokenKind::Integer(3)]
        );
    }

    // Perspective 7: code-like text and keywords inside a block comment are not
    // tokenized.
    #[test]
    fn block_comment_contains_codeish_text() {
        assert_eq!(
            kinds("/* fn main() { let x = 1; } */ 4").unwrap(),
            vec![TokenKind::Integer(4)]
        );
    }

    // Perspective 8: lone `*` / `/` inside a block comment do not close it.
    #[test]
    fn block_comment_contains_loose_star_slash() {
        assert_eq!(
            kinds("/* a * b / c */ 6").unwrap(),
            vec![TokenKind::Integer(6)]
        );
    }

    // Perspective 9: block comments adjacent to tokens with no spaces.
    #[test]
    fn block_comment_adjacent_no_spaces() {
        assert_eq!(
            kinds("1/*x*/+/*y*/2").unwrap(),
            vec![
                TokenKind::Integer(1),
                TokenKind::Plus,
                TokenKind::Integer(2)
            ]
        );
    }

    // Perspective 10: `//` line comments still work (regression).
    #[test]
    fn line_comment_still_skipped() {
        assert_eq!(
            kinds("1 // trailing\n+ 2").unwrap(),
            vec![
                TokenKind::Integer(1),
                TokenKind::Plus,
                TokenKind::Integer(2)
            ]
        );
    }

    // Perspective 11: a multi-line block comment keeps line numbers correct for
    // a later token's span.
    #[test]
    fn block_comment_preserves_line_numbers() {
        let toks = Lexer::new("/* one\n two\n three */\nx").tokenize().unwrap();
        let ident = toks
            .iter()
            .find(|t| matches!(t.kind, TokenKind::Ident(_)))
            .unwrap();
        assert_eq!(
            ident.span.line, 4,
            "token after 3-line comment is on line 4"
        );
    }

    // ── Block comments: invalid ──────────────────────────────────────────────

    // Perspective 12: an unterminated block comment is E0050.
    #[test]
    fn block_comment_unterminated() {
        let d = first_error("1 /* never closed");
        assert_eq!(d.code, ErrorCode::E0050);
        assert!(d.message.contains("unterminated block comment"));
    }

    // Perspective 13: a nested comment whose inner closes but outer does not is
    // still unterminated.
    #[test]
    fn block_comment_unterminated_nested() {
        let d = first_error("/* outer /* inner */ still open");
        assert_eq!(d.code, ErrorCode::E0050);
    }

    // Perspective 14: `/*/` is not self-closing — it is unterminated.
    #[test]
    fn block_comment_slash_star_slash_is_unterminated() {
        let d = first_error("/*/");
        assert_eq!(d.code, ErrorCode::E0050);
    }

    // ── Integer literals: valid ──────────────────────────────────────────────

    // Perspective 15: ordinary integers are unaffected.
    #[test]
    fn integer_ordinary() {
        assert_eq!(
            kinds("0 7 1000").unwrap(),
            vec![
                TokenKind::Integer(0),
                TokenKind::Integer(7),
                TokenKind::Integer(1000),
            ]
        );
    }

    // Perspective 16: `i64::MAX` parses exactly.
    #[test]
    fn integer_i64_max_ok() {
        assert_eq!(
            kinds("9223372036854775807").unwrap(),
            vec![TokenKind::Integer(i128::from(i64::MAX))]
        );
    }

    // Perspective 17: a large but in-range integer parses.
    #[test]
    fn integer_large_in_range() {
        assert_eq!(
            kinds("1000000000000").unwrap(),
            vec![TokenKind::Integer(1_000_000_000_000)]
        );
    }

    // ── Integer literals: invalid ────────────────────────────────────────────

    // Bitwise operators: `<`/`>` stay single tokens so the
    // parser can tell `>>` from two generic closers.
    #[test]
    fn bitwise_operator_tokens() {
        assert_eq!(
            kinds("& &= && | |= || ^ ^= << >>= ").unwrap(),
            vec![
                TokenKind::Ampersand,
                TokenKind::AmpersandEq,
                TokenKind::And,
                TokenKind::Pipe,
                TokenKind::PipeEq,
                TokenKind::Or,
                TokenKind::Caret,
                TokenKind::CaretEq,
                TokenKind::Lt,
                TokenKind::Lt,
                TokenKind::Gt,
                TokenKind::GtEq,
            ]
        );
    }

    // Perspective 18: an obviously-too-big integer is E0052 (was silently 0).
    #[test]
    fn integer_overflow_is_error() {
        let d = first_error("99999999999999999999");
        assert_eq!(d.code, ErrorCode::E0052);
        assert!(d.message.contains("out of range"));
    }

    // Perspective 19: `u64::MAX + 1` is rejected (boundary).
    #[test]
    fn integer_one_past_max_is_error() {
        let d = first_error("18446744073709551616");
        assert_eq!(d.code, ErrorCode::E0052);
    }

    // Perspective 20: a very long digit run is rejected (no panic / no 0).
    #[test]
    fn integer_very_long_is_error() {
        let d = first_error("123456789012345678901234567890");
        assert_eq!(d.code, ErrorCode::E0052);
    }

    // Perspective 21: the overflow error help mentions the integer magnitude range.
    #[test]
    fn integer_overflow_help_mentions_range() {
        let d = first_error("99999999999999999999");
        let has_label = d.labels.iter().any(|l| l.message.contains("does not fit"));
        assert!(has_label || !d.helps.is_empty());
    }

    // ── Interaction / regression ─────────────────────────────────────────────

    // Perspective 22: float literals are unaffected by the integer range check.
    #[test]
    fn float_literal_unaffected() {
        assert_eq!(kinds("3.5").unwrap(), vec![TokenKind::Float(3.5)]);
    }

    // Perspective 23: an integer immediately followed by `.method`-style dot is
    // still an integer then a dot (range check does not consume the dot).
    #[test]
    fn integer_then_dotdot_range() {
        assert_eq!(
            kinds("1..3").unwrap(),
            vec![
                TokenKind::Integer(1),
                TokenKind::DotDot,
                TokenKind::Integer(3),
            ]
        );
    }

    // Perspective 24: block comment and a valid max integer combine cleanly.
    #[test]
    fn block_comment_then_max_integer() {
        assert_eq!(
            kinds("/* c */ 9223372036854775807").unwrap(),
            vec![TokenKind::Integer(i128::from(i64::MAX))]
        );
    }

    // ── Exponentiation `**` tokenization ─────────────────────
    //
    // `**` is lexed with maximal munch out of the same `*` arm that produces
    // multiplication, so the perspectives below pin both the new token and the
    // fact that every pre-existing `*` spelling is unchanged.

    // Perspective 25: a lone `*` is still multiplication, not exponentiation.
    #[test]
    fn pow_01_single_star_is_multiplication() {
        assert_eq!(
            kinds("2 * 3").unwrap(),
            vec![
                TokenKind::Integer(2),
                TokenKind::Star,
                TokenKind::Integer(3)
            ]
        );
    }

    // Perspective 26: `**` is one StarStar token, not two Stars.
    #[test]
    fn pow_02_double_star_is_one_token() {
        assert_eq!(
            kinds("2 ** 3").unwrap(),
            vec![
                TokenKind::Integer(2),
                TokenKind::StarStar,
                TokenKind::Integer(3)
            ]
        );
    }

    // Perspective 27: maximal munch splits `***` as `**` then `*` (the parser
    // rejects the trailing `*`; the lexer must not invent a third operator).
    #[test]
    fn pow_03_triple_star_is_starstar_then_star() {
        assert_eq!(
            kinds("2 *** 3").unwrap(),
            vec![
                TokenKind::Integer(2),
                TokenKind::StarStar,
                TokenKind::Star,
                TokenKind::Integer(3)
            ]
        );
    }

    // Perspective 28: four stars are two StarStar tokens.
    #[test]
    fn pow_04_quad_star_is_two_starstar() {
        assert_eq!(
            kinds("****").unwrap(),
            vec![TokenKind::StarStar, TokenKind::StarStar]
        );
    }

    // Perspective 29: no whitespace is required around `**`.
    #[test]
    fn pow_05_adjacency_without_spaces() {
        assert_eq!(
            kinds("2**3").unwrap(),
            vec![
                TokenKind::Integer(2),
                TokenKind::StarStar,
                TokenKind::Integer(3)
            ]
        );
    }

    // Perspective 30: two `*` separated by whitespace stay two Star tokens —
    // maximal munch works on adjacent bytes only.
    #[test]
    fn pow_06_spaced_stars_are_not_starstar() {
        assert_eq!(
            kinds("2 * * 3").unwrap(),
            vec![
                TokenKind::Integer(2),
                TokenKind::Star,
                TokenKind::Star,
                TokenKind::Integer(3)
            ]
        );
    }

    // Perspective 31: a comment separating two stars also blocks the munch.
    #[test]
    fn pow_07_comment_between_stars_is_not_starstar() {
        assert_eq!(
            kinds("2 */* c */* 3").unwrap(),
            vec![
                TokenKind::Integer(2),
                TokenKind::Star,
                TokenKind::Star,
                TokenKind::Integer(3)
            ]
        );
    }

    // Perspective 32: stars inside a line comment produce no tokens.
    #[test]
    fn pow_08_stars_in_line_comment_are_skipped() {
        assert_eq!(
            kinds("1 // ** stars **\n+ 2").unwrap(),
            vec![
                TokenKind::Integer(1),
                TokenKind::Plus,
                TokenKind::Integer(2)
            ]
        );
    }

    // Perspective 33: stars inside a block comment produce no tokens, and the
    // empty comment `/**/` is still an empty comment rather than `/`+`**`+`/`.
    #[test]
    fn pow_09_stars_in_block_comment_are_skipped() {
        assert_eq!(
            kinds("1 /* ** */ /**/ /***/ + 2").unwrap(),
            vec![
                TokenKind::Integer(1),
                TokenKind::Plus,
                TokenKind::Integer(2)
            ]
        );
    }

    // Perspective 34: stars inside a string literal are literal content.
    #[test]
    fn pow_10_stars_in_string_literal_are_content() {
        assert_eq!(
            kinds("\"a ** b\"").unwrap(),
            vec![TokenKind::StringLiteral("a ** b".to_string())]
        );
    }

    #[test]
    fn quoted_string_can_contain_raw_newlines_and_resume_on_next_line() {
        let tokens = Lexer::new("\"first\nsecond\"\n42")
            .tokenize()
            .expect("multi-line string");
        assert_eq!(
            tokens[0].kind,
            TokenKind::StringLiteral("first\nsecond".into())
        );
        assert_eq!(tokens[1].span.line, 3);
        assert_eq!(tokens[1].kind, TokenKind::Integer(42));
    }

    #[test]
    fn unclosed_multi_line_string_reports_opening_quote() {
        let error = Lexer::new("\"first\nsecond")
            .tokenize()
            .expect_err("missing closing quote");
        assert_eq!(error.diagnostics[0].code, ErrorCode::E0050);
        assert_eq!(error.diagnostics[0].primary_span().unwrap().start, 0);
    }

    // Perspective 35: there is no `**=` operator — it lexes as `**` then `=`,
    // which the parser rejects as a malformed assignment.
    #[test]
    fn pow_11_star_star_equals_is_starstar_then_eq() {
        assert_eq!(
            kinds("x **= 2").unwrap(),
            vec![
                TokenKind::Ident("x".to_string()),
                TokenKind::StarStar,
                TokenKind::Eq,
                TokenKind::Integer(2)
            ]
        );
    }

    // Perspective 36: `*=` is a compound assignment token.
    #[test]
    fn pow_12_star_equals_is_compound_assignment() {
        assert_eq!(
            kinds("x *= 2").unwrap(),
            vec![
                TokenKind::Ident("x".to_string()),
                TokenKind::StarEq,
                TokenKind::Integer(2)
            ]
        );
    }

    // Perspective 37: the StarStar span covers both bytes, so diagnostics that
    // point at the operator underline `**` and not just the first `*`.
    #[test]
    fn pow_13_starstar_span_covers_both_bytes() {
        let tokens = Lexer::new("2 ** 3").tokenize().unwrap();
        let op = tokens
            .iter()
            .find(|t| t.kind == TokenKind::StarStar)
            .expect("expected a StarStar token");
        assert_eq!(op.span.end - op.span.start, 2);
    }

    // Perspective 38: `**` at end of input terminates cleanly instead of
    // running past the buffer looking for a third byte.
    #[test]
    fn pow_14_trailing_starstar_at_eof() {
        assert_eq!(
            kinds("2 **").unwrap(),
            vec![TokenKind::Integer(2), TokenKind::StarStar]
        );
    }

    // Perspective 39: a glob-style `use x::*;` tail keeps a single Star, so the
    // import parser's "wildcard imports are not supported" path is unaffected.
    #[test]
    fn pow_15_import_glob_star_is_unchanged() {
        assert_eq!(
            kinds("import math::*;").unwrap(),
            vec![
                TokenKind::Import,
                TokenKind::Ident("math".to_string()),
                TokenKind::ColonColon,
                TokenKind::Star,
                TokenKind::Semicolon
            ]
        );
    }

    // ── Radix prefixes and digit separators ─────────────────

    fn ints(src: &str) -> Vec<i128> {
        kinds(src)
            .unwrap()
            .into_iter()
            .map(|k| match k {
                TokenKind::Integer(n) => n,
                other => panic!("expected an integer, got {other:?}"),
            })
            .collect()
    }

    // Radix 1: each prefix reads its digits in its own base.
    #[test]
    fn radix_01_prefixes() {
        assert_eq!(ints("0xff 0o17 0b1011 0x0"), vec![255, 15, 11, 0]);
    }

    // Radix 2: hex digits may be upper or lower case, mixed.
    #[test]
    fn radix_02_hex_digit_case() {
        assert_eq!(ints("0xFF 0xfF 0xDeadBeef"), vec![255, 255, 0xDEAD_BEEF]);
    }

    // Radix 3: `i64::MAX` is reachable in every radix.
    #[test]
    fn radix_03_i64_max_in_every_radix() {
        let max = format!("0b{:b} 0o{:o} 0x7FFF_FFFF_FFFF_FFFF", i64::MAX, i64::MAX);
        assert_eq!(ints(&max), vec![i128::from(i64::MAX); 3]);
    }

    // Radix 4: the signed high bit remains a positive source magnitude.
    #[test]
    fn radix_04_sign_bit_preserves_magnitude() {
        for src in [
            "0x8000_0000_0000_0000",
            "0o1000000000000000000000",
            "0b1000000000000000000000000000000000000000000000000000000000000000",
        ] {
            assert_eq!(ints(src), vec![1_i128 << 63], "{src}");
        }
    }

    // Radix 5: all bits set is the u64 maximum, never a signed -1.
    #[test]
    fn radix_05_all_bits_set_preserves_magnitude() {
        assert_eq!(ints("0xFFFF_FFFF_FFFF_FFFF"), vec![i128::from(u64::MAX)]);
    }

    // Radix 6: very long hex bodies are rejected without panicking.
    #[test]
    fn radix_06_very_long_hex_is_out_of_range() {
        let d = first_error(&format!("0x{}", "F".repeat(200)));
        assert_eq!(d.code, ErrorCode::E0052);
    }

    // Radix 7: leading zeros after the prefix keep the value in range.
    #[test]
    fn radix_07_leading_zeros() {
        assert_eq!(
            ints("0x0000_0000_0000_0000_00FF 0b0001 007"),
            vec![255, 1, 7]
        );
    }

    // Radix 8: invalid digits are E0050 pointing at the offending byte.
    #[test]
    fn radix_08_invalid_digit_span() {
        let d = first_error("0b102");
        assert_eq!(d.code, ErrorCode::E0050);
        assert!(d.message.contains("invalid digit `2` in binary literal"));
        let span = d.labels[0].span;
        assert_eq!((span.start, span.end, span.col), (4, 5, 5));
    }

    // Radix 9: octal rejects 8/9 and hex rejects letters past `f`.
    #[test]
    fn radix_09_invalid_digit_per_radix() {
        assert!(first_error("0o78").message.contains("octal"));
        let d = first_error("0xFG");
        assert_eq!(d.code, ErrorCode::E0050);
        assert!(d.message.contains("`G`"));
    }

    // Radix 10: a bare prefix has no digits.
    #[test]
    fn radix_10_no_digits() {
        for src in ["0x", "0b", "0o", "0x_", "0x;"] {
            let d = first_error(src);
            assert_eq!(d.code, ErrorCode::E0050, "{src}");
            assert!(d.message.contains("has no digits"), "{src}");
        }
    }

    // Radix 11: uppercase prefixes are rejected with a lowercase suggestion.
    #[test]
    fn radix_11_uppercase_prefix() {
        let d = first_error("0XFF");
        assert_eq!(d.code, ErrorCode::E0050);
        assert!(d.helps.iter().any(|h| h.contains("`0x`")));
        assert_eq!(first_error("0B1").code, ErrorCode::E0050);
        assert_eq!(first_error("0O7").code, ErrorCode::E0050);
    }

    // Radix 12: separators between digits are ignored in every radix.
    #[test]
    fn separator_12_between_digits() {
        assert_eq!(
            ints("1_000_000 0xFF_FF 0b1111_0000 0o7_7"),
            vec![1_000_000, 0xFFFF, 0b1111_0000, 0o77]
        );
    }

    // Radix 13: one separator may follow the prefix.
    #[test]
    fn separator_13_after_prefix() {
        assert_eq!(ints("0x_FF 0b_1"), vec![255, 1]);
    }

    // Radix 14: trailing, doubled, or prefix-doubled separators are E0050.
    #[test]
    fn separator_14_misplaced() {
        for src in ["1_", "1__0", "0xFF_", "0x__FF", "0b1__0"] {
            let d = first_error(src);
            assert_eq!(d.code, ErrorCode::E0050, "{src}");
            assert!(d.message.contains("misplaced `_`"), "{src}");
        }
    }

    // Radix 15: a leading `_` is still an identifier, not a number.
    #[test]
    fn separator_15_leading_underscore_is_ident() {
        assert_eq!(
            kinds("_1").unwrap(),
            vec![TokenKind::Ident("_1".to_string())]
        );
    }

    // Radix 16: floats accept separators in both halves and keep their value.
    #[test]
    fn separator_16_float() {
        assert_eq!(
            kinds("1_000.5 2.718_5").unwrap(),
            vec![TokenKind::Float(1000.5), TokenKind::Float(2.7185)]
        );
    }

    // Radix 17: a misplaced separator next to the float point is rejected.
    #[test]
    fn separator_17_float_misplaced() {
        assert_eq!(first_error("1_.5").code, ErrorCode::E0050);
        assert_eq!(first_error("1.5_").code, ErrorCode::E0050);
    }

    // Radix 18: a float whose integer half exceeds `i64` is still a float.
    #[test]
    fn separator_18_large_float_is_not_out_of_range() {
        assert_eq!(
            kinds("99999999999999999999.5").unwrap(),
            vec![TokenKind::Float(99999999999999999999.5)]
        );
    }

    // Radix 19: decimal overflow still reports E0052 when separators are used.
    #[test]
    fn separator_19_decimal_overflow_with_separators() {
        let d = first_error("18_446_744_073_709_551_616");
        assert_eq!(d.code, ErrorCode::E0052);
        assert_eq!(
            ints("18_446_744_073_709_551_615"),
            vec![i128::from(u64::MAX)]
        );
    }

    // Radix 20: a prefixed literal stops at `.`, operators and delimiters, and
    // its span covers exactly the literal.
    #[test]
    fn radix_20_boundaries_and_span() {
        assert_eq!(
            kinds("0xF..0b11").unwrap(),
            vec![
                TokenKind::Integer(15),
                TokenKind::DotDot,
                TokenKind::Integer(3)
            ]
        );
        assert_eq!(
            kinds("(0xff)+0o1").unwrap(),
            vec![
                TokenKind::LParen,
                TokenKind::Integer(255),
                TokenKind::RParen,
                TokenKind::Plus,
                TokenKind::Integer(1)
            ]
        );
        let toks = Lexer::new("  0x_FF ").tokenize().unwrap();
        assert_eq!((toks[0].span.start, toks[0].span.end), (2, 7));
    }

    // Radix 21: lexing recovers after a malformed literal and reports later
    // errors too.
    #[test]
    fn radix_21_recovers_after_error() {
        let errs = Lexer::new("0b2 + 0x1_0000_0000_0000_0000 + 0x")
            .tokenize()
            .unwrap_err();
        let codes: Vec<_> = errs.iter().map(|d| d.code).collect();
        assert_eq!(
            codes,
            vec![ErrorCode::E0050, ErrorCode::E0052, ErrorCode::E0050]
        );
    }

    // Radix 22: a plain `0` and decimal numbers starting with `0` are unchanged.
    #[test]
    fn radix_22_zero_forms_unchanged() {
        assert_eq!(ints("0 01 0"), vec![0, 1, 0]);
        assert_eq!(kinds("0.5").unwrap(), vec![TokenKind::Float(0.5)]);
    }

    // ── Float exponents ───────────────────────────────────

    fn floats(src: &str) -> Vec<f64> {
        kinds(src)
            .unwrap()
            .into_iter()
            .map(|k| match k {
                TokenKind::Float(f) => f,
                other => panic!("expected a float, got {other:?}"),
            })
            .collect()
    }

    /// The literal's bits must equal the runtime `f64::parse` of its text.
    fn assert_parse_identical(src: &str) {
        let expected: f64 = src.replace('_', "").parse().unwrap();
        let got = floats(src);
        assert_eq!(got.len(), 1, "{src}");
        assert_eq!(got[0].to_bits(), expected.to_bits(), "{src}");
    }

    // Exponent 1: an integer mantissa with an exponent is an `f64`.
    #[test]
    fn exponent_01_integer_mantissa_is_float() {
        assert_eq!(kinds("1e3").unwrap(), vec![TokenKind::Float(1000.0)]);
    }

    // Exponent 2: `E` is accepted like `e`.
    #[test]
    fn exponent_02_uppercase_marker() {
        assert_eq!(floats("1E3 2.5E2"), vec![1000.0, 250.0]);
    }

    // Exponent 3: a negative exponent after a fraction.
    #[test]
    fn exponent_03_negative_exponent() {
        assert_eq!(floats("1.5e-3"), vec![0.0015]);
    }

    // Exponent 4: an explicit `+` sign.
    #[test]
    fn exponent_04_plus_sign() {
        assert_eq!(floats("2.0e+10"), vec![2.0e10]);
    }

    // Exponent 5: separators in mantissa and exponent follow the digit rules.
    #[test]
    fn exponent_05_separators() {
        assert_eq!(floats("1_000e1_0 1.000_5e-0_1"), vec![1e13, 0.10005]);
    }

    // Exponent 6: values are bit-identical to `f64::parse`, including
    // correctly rounded, many-digit and leading-zero forms.
    #[test]
    fn exponent_06_bit_identical_to_parse() {
        for src in [
            "1e3",
            "0.1e1",
            "1.7976931348623157e308",
            "2.2250738585072014e-308",
            "123456789012345678901234567890e-10",
            "1e0",
            "1e-0",
            "0e999",
            "00012.5e002",
            "9007199254740993e0",
            "1.000_000_000_000_000_1e0",
        ] {
            assert_parse_identical(src);
        }
    }

    // Exponent 7: subnormals keep their exact bits.
    #[test]
    fn exponent_07_subnormal() {
        assert_parse_identical("5e-324");
        assert_parse_identical("2.225e-308");
        assert_eq!(floats("5e-324")[0].to_bits(), 1);
    }

    // Exponent 8: a value below the smallest subnormal rounds to zero, as
    // `f64::parse` does.
    #[test]
    fn exponent_08_underflow_is_zero() {
        assert_eq!(floats("1e-400")[0].to_bits(), 0.0f64.to_bits());
        assert_parse_identical("1e-99999999999999999999");
    }

    // Exponent 9: overflow to infinity is E0052, not a silent `inf`.
    #[test]
    fn exponent_09_overflow_is_e0055() {
        for src in ["1e309", "1.8e308", "1e99999999999999999999"] {
            let d = first_error(src);
            assert_eq!(d.code, ErrorCode::E0052, "{src}");
            assert!(d.message.contains("out of range for `f64`"), "{src}");
            assert!(d.helps.iter().any(|h| h.contains("1.7976931348623157e308")));
        }
    }

    // Exponent 10: the largest finite value is accepted.
    #[test]
    fn exponent_10_max_finite_accepted() {
        assert_eq!(floats("1.7976931348623157e308"), vec![f64::MAX]);
    }

    // Exponent 11: a long decimal float that rounds to infinity is E0052 too.
    #[test]
    fn exponent_11_long_decimal_overflow() {
        let src = format!("1{}.0", "0".repeat(400));
        assert_eq!(first_error(&src).code, ErrorCode::E0052);
    }

    // Exponent 12: a marker without digits is a dedicated E0050.
    #[test]
    fn exponent_12_missing_digits() {
        for src in ["1e", "1e+", "1E-", "1.5e", "1e_", "1ex"] {
            let d = first_error(src);
            assert_eq!(d.code, ErrorCode::E0050, "{src}");
            assert!(d.message.contains("has no exponent digits"), "{src}");
        }
    }

    // Exponent 13: `1.e3` is rejected with a `1.0e3` suggestion.
    #[test]
    fn exponent_13_missing_fraction() {
        for (src, fixed) in [("1.e3", "1.0e3"), ("2.E-4", "2.0E-4"), ("7.e+1", "7.0e+1")] {
            let d = first_error(src);
            assert_eq!(d.code, ErrorCode::E0050, "{src}");
            assert!(d.message.contains("no digits after `.`"), "{src}");
            assert!(d.helps.iter().any(|h| h.contains(fixed)), "{src}");
        }
    }

    // Exponent 14: misplaced separators around the exponent are E0050.
    #[test]
    fn exponent_14_misplaced_separators() {
        for src in ["1_e3", "1e_3", "1e3_", "1.5_e3", "1e+_3", "1e3__0"] {
            let d = first_error(src);
            assert_eq!(d.code, ErrorCode::E0050, "{src}");
            assert!(d.message.contains("misplaced `_`"), "{src}");
        }
    }

    // Exponent 15: the diagnostic span covers the whole literal.
    #[test]
    fn exponent_15_error_span() {
        let d = first_error("  1e+ ");
        assert_eq!((d.labels[0].span.start, d.labels[0].span.end), (2, 5));
        let toks = Lexer::new(" 2.5e-3;").tokenize().unwrap();
        assert_eq!((toks[0].span.start, toks[0].span.end), (1, 7));
    }

    // Exponent 16: the literal stops at operators, so `1e3-1` is a subtraction.
    #[test]
    fn exponent_16_boundaries() {
        assert_eq!(
            kinds("1e3-1 2e2..3").unwrap(),
            vec![
                TokenKind::Float(1000.0),
                TokenKind::Minus,
                TokenKind::Integer(1),
                TokenKind::Float(200.0),
                TokenKind::DotDot,
                TokenKind::Integer(3),
            ]
        );
    }

    // Exponent 17: hex digits `e`/`E` are not exponents.
    #[test]
    fn exponent_17_hex_unchanged() {
        assert_eq!(ints("0x1e3 0xE"), vec![0x1e3, 14]);
    }

    // Exponent 18: a method call or range on an integer is not an exponent.
    #[test]
    fn exponent_18_dot_identifier_unchanged() {
        assert_eq!(
            kinds("1.exp 1.e").unwrap(),
            vec![
                TokenKind::Integer(1),
                TokenKind::Dot,
                TokenKind::Ident("exp".to_string()),
                TokenKind::Integer(1),
                TokenKind::Dot,
                TokenKind::Ident("e".to_string()),
            ]
        );
    }

    // Exponent 19: a following identifier separated by space is unaffected.
    #[test]
    fn exponent_19_spaced_identifier() {
        assert_eq!(
            kinds("1 e3").unwrap(),
            vec![TokenKind::Integer(1), TokenKind::Ident("e3".to_string())]
        );
    }

    // Exponent 20: lexing recovers after malformed exponents.
    #[test]
    fn exponent_20_recovers_after_error() {
        let errs = Lexer::new("1e + 1e400 + 1.e2 + 2e2")
            .tokenize()
            .unwrap_err();
        let codes: Vec<_> = errs.iter().map(|d| d.code).collect();
        assert_eq!(
            codes,
            vec![ErrorCode::E0050, ErrorCode::E0052, ErrorCode::E0050]
        );
    }

    // Exponent 21: a zero mantissa stays zero whatever its exponent.
    #[test]
    fn exponent_21_zero_mantissa() {
        assert_eq!(
            floats("0e0 0.0e-5 0e99999999999999999999"),
            vec![0.0, 0.0, 0.0]
        );
    }
}

#[cfg(test)]
mod scalar_literal_tests {
    use super::*;

    #[test]
    fn scalar_integer_full_unsigned_range() {
        for source in [
            "18446744073709551615".to_owned(),
            "18_446_744_073_709_551_615".to_owned(),
            format!("0x{:x}", u64::MAX),
            format!("0o{:o}", u64::MAX),
            format!("0b{:b}", u64::MAX),
        ] {
            let tokens = Lexer::new(&source).tokenize().unwrap();
            assert_eq!(tokens[0].kind, TokenKind::Integer(i128::from(u64::MAX)));
        }
        let tokens = Lexer::new("-9223372036854775808").tokenize().unwrap();
        assert_eq!(tokens[0].kind, TokenKind::Minus);
        assert_eq!(tokens[1].kind, TokenKind::Integer(1_i128 << 63));
    }

    #[test]
    fn scalar_integer_overflow_and_error_priority() {
        for source in [
            "18446744073709551616".to_owned(),
            format!("0x{:x}", 1_u128 << 64),
            format!("0o{:o}", 1_u128 << 64),
            format!("0b{:b}", 1_u128 << 64),
            "9".repeat(10000),
        ] {
            let errors = Lexer::new(&source).tokenize().unwrap_err();
            assert_eq!(errors.diagnostics[0].code, ErrorCode::E0052);
        }
        for source in ["0x10000000000000000G", "18446744073709551616_", "0b222"] {
            let errors = Lexer::new(source).tokenize().unwrap_err();
            assert_eq!(errors.diagnostics[0].code, ErrorCode::E0050);
        }
    }

    #[test]
    fn scalar_character_unicode_and_escapes() {
        for (source, value) in [
            ("'a'", 'a'),
            ("'é'", 'é'),
            ("'🌲'", '🌲'),
            ("' '", ' '),
            (r"'\0'", '\0'),
            (r"'\n'", '\n'),
            (r"'\r'", '\r'),
            (r"'\t'", '\t'),
            (r"'\e'", '\u{1b}'),
            (r"'\\'", '\\'),
            (r"'\''", '\''),
            (r#"'\"'"#, '"'),
            (r"'\x7f'", '\u{7f}'),
            (r"'\u{0}'", '\0'),
            (r"'\u{d7ff}'", '\u{d7ff}'),
            (r"'\u{e000}'", '\u{e000}'),
            (r"'\u{10ffff}'", '\u{10ffff}'),
        ] {
            let tokens = Lexer::new(source).tokenize().unwrap();
            assert_eq!(tokens[0].kind, TokenKind::CharLiteral(value), "{source}");
            assert_eq!(tokens[0].span.start, 0);
            assert_eq!(tokens[0].span.end, source.len());
        }
    }

    #[test]
    fn scalar_character_rejects_invalid_scalars_and_escapes() {
        for source in [
            "''",
            "'ab'",
            "'é'",
            "'",
            "'a",
            "'\n'",
            "'\r'",
            "'\t'",
            r"'\q'",
            r"'\x'",
            r"'\x1'",
            r"'\x80'",
            r"'\xff'",
            r"'\xgg'",
            r"'\u{}'",
            r"'\u{d800}'",
            r"'\u{dfff}'",
            r"'\u{110000}'",
            r"'\u{0000000}'",
            r"'\u{1_2}'",
            r"'\u{gg}'",
            r"'\u{12'",
        ] {
            let errors = Lexer::new(source).tokenize().unwrap_err();
            assert_eq!(errors.diagnostics[0].code, ErrorCode::E0050, "{source}");
        }
        let source = format!("'{}'", "a".repeat(10000));
        assert!(Lexer::new(&source).tokenize().is_err());
    }

    #[test]
    fn scalar_character_recovers_and_preserves_byte_literals() {
        let mut lexer = Lexer::new("'bad\n42");
        assert!(lexer.next_token().is_err());
        lexer.skip_whitespace_and_comments().unwrap();
        assert_eq!(lexer.next_token().unwrap(), Some(TokenKind::Integer(42)));
        let tokens = Lexer::new("'é' b'a' char").tokenize().unwrap();
        assert_eq!(tokens[0].kind, TokenKind::CharLiteral('é'));
        assert_eq!(tokens[1].kind, TokenKind::Integer(97));
        assert_eq!(tokens[2].kind, TokenKind::Char);
        assert_eq!(tokens[1].span.col, 5);
    }
}

#[cfg(test)]
mod byte_literal_tests {
    use super::*;

    #[test]
    fn byte_literals_values_and_spans() {
        for (source, value) in [
            ("b'a'", 97),
            ("b' '", 32),
            ("b'~'", 126),
            (r"b'\0'", 0),
            (r"b'\n'", 10),
            (r"b'\r'", 13),
            (r"b'\t'", 9),
            (r"b'\e'", 27),
            (r"b'\\'", 92),
            (r"b'\''", 39),
            (r#"b'\"'"#, 34),
            (r#"b'"'"#, 34),
            (r"b'\x00'", 0),
            (r"b'\xff'", 255),
            (r"b'\xAf'", 175),
        ] {
            let tokens = Lexer::new(source).tokenize().unwrap();
            assert_eq!(tokens[0].kind, TokenKind::Integer(value), "{source}");
            assert_eq!(tokens[0].span.start, 0);
            assert_eq!(tokens[0].span.end, source.len());
        }
    }

    #[test]
    fn byte_literals_reject_malformed_and_non_ascii() {
        for source in [
            "b''",
            "b'ab'",
            "b'é'",
            "b'🌲'",
            "b'",
            "b'a",
            "b'\n'",
            "b'\r'",
            "b'\t'",
            r"b'\q'",
            r"b'\x1'",
            r"b'\xGG'",
            r"b'\x100'",
            r"b'\u{41}'",
            r"b'\",
            r"b'\''x'",
        ] {
            let err = Lexer::new(source).tokenize().unwrap_err();
            assert_eq!(err.diagnostics[0].code, ErrorCode::E0050, "{source}");
        }
    }

    #[test]
    fn byte_literals_recover_at_newline_and_preserve_identifiers() {
        let mut lexer = Lexer::new("b'bad\n42");
        assert!(lexer.next_token().is_err());
        lexer.skip_whitespace_and_comments().unwrap();
        assert_eq!(lexer.next_token().unwrap(), Some(TokenKind::Integer(42)));
        let tokens = Lexer::new("b byte b'a'+1").tokenize().unwrap();
        assert_eq!(tokens[0].kind, TokenKind::Ident("b".into()));
        assert_eq!(tokens[1].kind, TokenKind::Ident("byte".into()));
        assert_eq!(tokens[2].kind, TokenKind::Integer(97));
        assert_eq!(tokens[3].kind, TokenKind::Plus);
    }
}
