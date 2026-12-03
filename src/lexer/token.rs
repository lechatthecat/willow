use crate::diagnostics::Span;

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    // Keywords
    Fn,
    Let,
    Mut,
    If,
    Else,
    While,
    Break,
    Continue,
    Defer,
    For,
    In,
    Return,
    True,
    False,
    Nil,
    Class,
    Pub,
    Prot,
    Override,
    Static,
    New,
    Extends,
    Interface,
    Implements,
    SelfKw,
    Import,
    Module,
    As,
    Async,
    Await,
    /// `spawn f(args)` starts an async call as a task.
    Spawn,
    Select,
    Match,
    Enum,
    /// `const NAME: T = literal;` module-level constant.
    Const,
    ColonColon,

    // Types
    I64,
    I8,
    I16,
    I32,
    U16,
    U32,
    U64,
    Char,
    U8,
    Bool,
    F64,

    // Literals
    Integer(i128),
    CharLiteral(char),
    Float(f64),
    StringLiteral(String),

    // Identifiers
    Ident(String),

    // Operators
    Plus,
    PlusEq,
    Minus,
    MinusEq,
    Star,
    StarEq,
    /// `**`, the right-associative exponentiation operator.
    StarStar,
    Slash,
    SlashEq,
    Percent,
    PercentEq,
    Eq,
    EqEq,
    BangEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Ampersand,
    /// `&=`, `|=`, `^=` and `^`. `<<`/`>>` and their
    /// compound forms are adjacent `<`/`>` tokens assembled by the parser.
    AmpersandEq,
    Or,
    Pipe,
    PipeEq,
    Caret,
    CaretEq,
    Bang,
    Question,

    // Delimiters
    At,
    Semicolon,
    Colon,
    Comma,
    Dot,
    DotDot,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Arrow,
    FatArrow,

    // Special
    Eof,
}

impl TokenKind {
    /// Whether this token reserves a primitive type spelling as a keyword.
    pub(crate) fn is_primitive_type_keyword(&self) -> bool {
        matches!(
            self,
            Self::I8
                | Self::I16
                | Self::I32
                | Self::I64
                | Self::U8
                | Self::U16
                | Self::U32
                | Self::U64
                | Self::F64
                | Self::Bool
                | Self::Char
        )
    }

    /// Source spelling for every lexically recognized keyword, including types.
    pub fn keyword_name(&self) -> Option<&'static str> {
        match self {
            Self::Fn => Some("fn"),
            Self::Let => Some("let"),
            Self::Mut => Some("mut"),
            Self::If => Some("if"),
            Self::Else => Some("else"),
            Self::While => Some("while"),
            Self::Break => Some("break"),
            Self::Continue => Some("continue"),
            Self::Defer => Some("defer"),
            Self::For => Some("for"),
            Self::In => Some("in"),
            Self::Return => Some("return"),
            Self::True => Some("true"),
            Self::False => Some("false"),
            Self::Nil => Some("nil"),
            Self::Class => Some("class"),
            Self::Pub => Some("pub"),
            Self::Prot => Some("prot"),
            Self::Override => Some("override"),
            Self::Static => Some("static"),
            Self::New => Some("new"),
            Self::Extends => Some("extends"),
            Self::Interface => Some("interface"),
            Self::Implements => Some("implements"),
            Self::SelfKw => Some("self"),
            Self::Import => Some("import"),
            Self::Module => Some("module"),
            Self::As => Some("as"),
            Self::Async => Some("async"),
            Self::Await => Some("await"),
            Self::Spawn => Some("spawn"),
            Self::Select => Some("select"),
            Self::Match => Some("match"),
            Self::Enum => Some("enum"),
            Self::Const => Some("const"),
            Self::I64 => Some("i64"),
            Self::I8 => Some("i8"),
            Self::I16 => Some("i16"),
            Self::I32 => Some("i32"),
            Self::U16 => Some("u16"),
            Self::U32 => Some("u32"),
            Self::U64 => Some("u64"),
            Self::Char => Some("char"),
            Self::U8 => Some("u8"),
            Self::F64 => Some("f64"),
            Self::Bool => Some("bool"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

impl Token {
    pub fn new(kind: TokenKind, span: Span) -> Self {
        Self { kind, span }
    }
}
