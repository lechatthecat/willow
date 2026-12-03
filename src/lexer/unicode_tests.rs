use super::*;
use crate::diagnostics::label::LabelKind;

fn assert_invalid(source: &str, expected: &[(char, usize, usize, usize)]) {
    let file_id = FileId(7);
    let errors = Lexer::with_file_id(source, file_id).tokenize().unwrap_err();
    assert_eq!(errors.len(), expected.len(), "{source:?}: {errors:?}");
    for (error, &(ch, start, line, col)) in errors.iter().zip(expected) {
        assert_eq!(error.code, ErrorCode::E0050);
        assert_eq!(error.severity, Severity::Error);
        assert_eq!(error.message, format!("invalid character `{ch}`"));
        assert_eq!(error.labels.len(), 1);
        let label = &error.labels[0];
        assert_eq!(label.kind, LabelKind::Primary);
        assert_eq!(
            label.span,
            Span::in_file(file_id, start, start + ch.len_utf8(), line, col),
            "{source:?}"
        );
        assert_eq!(&source[label.span.start..label.span.end], ch.to_string());
    }
}

#[test]
fn unicode_invalid_glyphs_and_spans() {
    // Cover every UTF-8 width and scalar boundaries, including noncharacters.
    for ch in [
        '$',
        '\0',
        '\u{7f}',
        '\u{80}',
        'é',
        '\u{7ff}',
        '\u{800}',
        '変',
        '数',
        '\u{d7ff}',
        '\u{e000}',
        '\u{ffff}',
        '\u{10000}',
        '😀',
        '\u{10ffff}',
        '\u{301}',
        '\u{fe0f}',
        '\u{200d}',
    ] {
        assert_invalid(&ch.to_string(), &[(ch, 0, 1, 1)]);
    }
    assert_invalid("let 変数 = 1;", &[('変', 4, 1, 5), ('数', 7, 1, 6)]);
    assert_invalid("😀🚀", &[('😀', 0, 1, 1), ('🚀', 4, 1, 2)]);
    assert_invalid(
        "e\u{301}\u{308}",
        &[('\u{301}', 1, 1, 2), ('\u{308}', 3, 1, 3)],
    );
    assert_invalid(
        "a変+😀$b",
        &[('変', 1, 1, 2), ('😀', 5, 1, 4), ('$', 9, 1, 5)],
    );
    assert_invalid(
        "変\n 😀\r\n\t$",
        &[('変', 0, 1, 1), ('😀', 5, 2, 2), ('$', 12, 3, 2)],
    );
    assert_invalid("1変 0xFF😀", &[('変', 1, 1, 2), ('😀', 9, 1, 8)]);
    assert_invalid(
        "👩\u{200d}💻",
        &[('👩', 0, 1, 1), ('\u{200d}', 4, 1, 2), ('💻', 7, 1, 3)],
    );
}

#[test]
fn unicode_invalid_after_literals_and_comments() {
    // Legal Unicode in literals/comments must not change the next error's column.
    for prefix in [
        "\"変😀e\u{301}\"",
        "'😀'",
        "'é'",
        "b'x'",
        "/*変😀*/",
        "/*変/*😀*/数*/",
        "//変😀\n",
        "/*変\n😀*/",
        "\"変\n😀\"",
    ] {
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let col = prefix.rsplit('\n').next().unwrap().chars().count() + 1;
        assert_invalid(
            &format!("{prefix}数$"),
            &[
                ('数', prefix.len(), line, col),
                ('$', prefix.len() + 3, line, col + 1),
            ],
        );
    }
}

#[test]
fn unicode_invalid_recovery_preserves_next_token_and_eof() {
    let mut lexer = Lexer::new("変x😀+1");
    assert_eq!(
        lexer.next_token().unwrap_err().message,
        "invalid character `変`"
    );
    assert_eq!((lexer.pos, lexer.col), (3, 2));
    assert_eq!(
        lexer.next_token().unwrap(),
        Some(TokenKind::Ident("x".into()))
    );
    assert_eq!(
        lexer.next_token().unwrap_err().message,
        "invalid character `😀`"
    );
    let tokens = lexer.tokenize().unwrap();
    assert_eq!(tokens[0].kind, TokenKind::Plus);
    assert_eq!(tokens[0].span, Span::new(8, 9, 1, 4));
    assert_eq!(tokens[1].kind, TokenKind::Integer(1));
    assert_eq!(tokens[2].kind, TokenKind::Eof);
    assert_eq!(tokens[2].span, Span::new(10, 10, 1, 6));
}

#[test]
fn unicode_comments_preserve_eof_column() {
    for source in ["//変😀", "/*変😀*/", "/*変\n😀*/", "//変😀\n//é"] {
        let tokens = Lexer::new(source).tokenize().unwrap();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].kind, TokenKind::Eof);
        assert_eq!(
            tokens[0].span,
            Span::new(
                source.len(),
                source.len(),
                source.lines().count(),
                source.rsplit('\n').next().unwrap().chars().count() + 1,
            )
        );
    }
}

#[test]
fn unicode_invalid_underlines_use_scalar_columns() {
    use crate::diagnostics::{SourceMap, reporter::emit_with};
    for (source, start, end, col, underline) in [
        ("é変😀$", 0, 2, 1, "^"),
        ("é変😀$", 2, 5, 2, " ^"),
        ("é変😀$", 5, 9, 3, "  ^"),
        ("é変😀$", 9, 10, 4, "   ^"),
        ("e\u{301}$", 1, 3, 2, " ^"),
        ("é変\n😀", 0, 10, 1, "^^"),
    ] {
        let map = SourceMap::new("unicode.wi", source);
        let diagnostic =
            Diagnostic::new(Severity::Error, ErrorCode::E0050, "invalid character").with_label(
                Label::primary(Span::new(start, end, 1, col), "invalid character"),
            );
        let mut output = Vec::new();
        emit_with(&diagnostic, &map, &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.contains(&format!(" | {underline} invalid character\n")),
            "{output}"
        );
    }
}

#[test]
fn unicode_invalid_recovery_scales_by_scalar_count() {
    for n in [1, 16, 256, 4096] {
        let source = "é変😀\u{301}".repeat(n);
        let mut lexer = Lexer::new(&source);
        let mut steps = 0;
        while lexer.pos < source.len() {
            let start = lexer.pos;
            let error = lexer.next_token().unwrap_err();
            let span = error.labels[0].span;
            assert_eq!(span.start, start);
            assert_eq!(span.end, lexer.pos);
            assert!((1..=4).contains(&(lexer.pos - start)));
            assert_eq!(source[start..lexer.pos].chars().count(), 1);
            steps += 1;
        }
        assert_eq!(steps, 4 * n);
        assert_eq!(lexer.col, steps + 1);
        assert_eq!(lexer.tokenize().unwrap()[0].kind, TokenKind::Eof);
        assert_eq!(Lexer::new(&source).tokenize().unwrap_err().len(), steps);
    }
}
