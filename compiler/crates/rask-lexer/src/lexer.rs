// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The lexer implementation using logos.

use logos::Logos;
use rask_ast::token::{FloatSuffix, IntSuffix, StrPositions, Token, TokenKind};
use rask_ast::Span;

/// Why logos couldn't make a token. Anything no rule matches is `Unexpected`;
/// the two scanners that run to end of input say so, so an unclosed string
/// isn't reported as a stray quote.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum RawError {
    #[default]
    Unexpected,
    UnterminatedString,
    UnterminatedComment,
}

/// Raw token type for logos - we parse values in a second pass.
#[derive(Logos, Debug, Clone, PartialEq)]
#[logos(error = RawError)]
#[logos(skip r"[ \t]+")]  // Skip horizontal whitespace (not newlines)
enum RawToken {
    // === Keywords ===
    #[token("func")]
    Func,
    #[token("let")]
    Let,
    #[token("mut")]
    Mut,
    #[token("const")]
    Const,
    #[token("struct")]
    Struct,
    #[token("enum")]
    Enum,
    #[token("interface")]
    Interface,
    #[token("implements")]
    Implements,
    #[token("extend")]
    Extend,
    #[token("public")]
    Public,
    #[token("import")]
    Import,
    #[token("return")]
    Return,
    #[token("if")]
    If,
    #[token("else")]
    Else,
    #[token("match")]
    Match,
    #[token("for")]
    For,
    #[token("in")]
    In,
    #[token("while")]
    While,
    #[token("loop")]
    Loop,
    #[token("break")]
    Break,
    #[token("continue")]
    Continue,
    #[token("select_priority")]
    SelectPriority,
    #[token("select")]
    Select,
    #[token("with")]
    With,
    #[token("ensure")]
    Ensure,
    #[token("take")]
    Take,
    #[token("mutate")]
    MutateKw,
    #[token("where")]
    Where,
    #[token("as")]
    As,
    #[token("is")]
    Is,
    #[token("true")]
    True,
    #[token("false")]
    False,
    // Additional keywords per spec
    #[token("unsafe")]
    Unsafe,
    #[token("extern")]
    Extern,
    #[token("comptime")]
    Comptime,
    #[token("type")]
    Type,
    #[token("none")]
    None,
    #[token("using")]
    Using,
    #[token("export")]
    Export,
    #[token("lazy")]
    Lazy,
    #[token("asm")]
    Asm,
    #[token("native")]
    Native,
    #[token("test")]
    Test,
    #[token("benchmark")]
    Benchmark,
    #[token("assert")]
    Assert,
    #[token("check")]
    Check,
    #[token("try")]
    Try,
    #[token("catch")]
    Catch,
    #[token("or")]
    Or,
    #[token("private")]
    Private,
    #[token("union")]
    Union,
    #[token("discard")]
    Discard,
    #[token("void")]
    Void,

    // === Operators (order matters - longer first) ===
    // Three-character operators
    #[token("..=")]
    DotDotEq,
    #[token("<<=")]
    LtLtEq,
    #[token(">>=")]
    GtGtEq,

    // Two-character operators
    #[token("==")]
    EqEq,
    #[token("!=")]
    BangEq,
    #[token("<=")]
    LtEq,
    #[token(">=")]
    GtEq,
    #[token("&&")]
    AmpAmp,
    #[token("||")]
    PipePipe,
    #[token("??")]
    QuestionQuestion,
    #[token("?.")]
    QuestionDot,
    #[token("..")]
    DotDot,
    #[token("->")]
    Arrow,
    #[token("=>")]
    FatArrow,
    #[token("::")]
    ColonColon,
    #[token("<<")]
    LtLt,
    #[token(">>")]
    GtGt,
    #[token("+=")]
    PlusEq,
    #[token("-=")]
    MinusEq,
    #[token("*=")]
    StarEq,
    #[token("/=")]
    SlashEq,
    #[token("%=")]
    PercentEq,
    #[token("&=")]
    AmpEq,
    #[token("|=")]
    PipeEq,
    #[token("^=")]
    CaretEq,

    // Single-character operators
    #[token("+")]
    Plus,
    #[token("-")]
    Minus,
    #[token("*")]
    Star,
    #[token("/")]
    Slash,
    #[token("%")]
    Percent,
    #[token("=")]
    Eq,
    #[token("<")]
    Lt,
    #[token(">")]
    Gt,
    #[token("!")]
    Bang,
    #[token("?")]
    Question,
    #[token("@")]
    At,
    #[token(".")]
    Dot,
    #[token("&")]
    Amp,
    #[token("|")]
    Pipe,
    #[token("^")]
    Caret,
    #[token("~")]
    Tilde,

    // === Delimiters ===
    #[token("{")]
    LBrace,
    #[token("}")]
    RBrace,
    #[token("(")]
    LParen,
    #[token(")")]
    RParen,
    #[token("[")]
    LBracket,
    #[token("]")]
    RBracket,
    #[token(":")]
    Colon,
    #[token(";")]
    Semi,
    #[token(",")]
    Comma,

    // === Newline (significant in Rask) ===
    #[token("\n")]
    #[token("\r\n")]
    Newline,

    // === Doc comments (preserved in AST) ===
    #[regex(r"///[^\n]*")]
    DocComment,

    // === Comments (skip them) ===
    #[regex(r"//[^\n]*", logos::skip)]
    LineComment,

    // Block comments - handled specially for nesting
    #[token("/*", block_comment)]
    BlockComment,

    // === Literals ===
    // Hex integers: 0x[0-9a-fA-F_]+ with optional type suffix
    #[regex(r"0x[0-9a-fA-F_]+(i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize)?")]
    HexInt,

    // Binary integers: 0b[01_]+ with optional type suffix
    #[regex(r"0b[01_]+(i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize)?")]
    BinInt,

    // Octal integers: 0o[0-7_]+ with optional type suffix
    #[regex(r"0o[0-7_]+(i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize)?")]
    OctInt,

    // Float literals (must come before decimal int to match properly)
    #[regex(r"[0-9][0-9_]*\.[0-9][0-9_]*([eE][+-]?[0-9]+)?(f32|f64)?")]
    Float,

    // Scientific notation without decimal point (1e-7, 2e+3, etc.)
    #[regex(r"[0-9][0-9_]*[eE][+-]?[0-9]+(f32|f64)?")]
    ScientificFloat,

    // Decimal integers: [0-9][0-9_]* with optional type suffix
    #[regex(r"[0-9][0-9_]*(i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize)?")]
    DecInt,

    // Character literal (handles basic escapes and \u{XXXX} unicode escapes)
    #[regex(r"'([^'\\]|\\.|\\u\{[0-9a-fA-F]{1,6}\})'")]
    Char,

    // Raw string literal (r"..." — no escape processing)
    #[token("r\"", one_line_quoted)]
    RawString,

    // Hex bytes literal (x"89 50 4E 47" — std.bytes/BY10)
    #[token("x\"", to_next_quote)]
    HexBytes,

    // Raw string literal with hash delimiters (r#"..."# — handles embedded quotes)
    #[token("r#", raw_hash_string)]
    RawHashString,

    // Every double-quoted string: plain, interpolated, and triple-quoted.
    // Scanned by hand because a `"` inside an interpolation hole doesn't end
    // the string — see `double_quoted_string`.
    #[token("\"", double_quoted_string)]
    String,

    // === Identifier (must come after keywords) ===
    #[regex(r"[a-zA-Z_][a-zA-Z0-9_]*")]
    Ident,
}

/// The bytes of an `x"…"` literal. `base` is the offset of the first
/// character inside the quotes. Whitespace may sit between pairs, not inside
/// one.
fn parse_hex_bytes(inner: &str, base: usize) -> Result<Vec<u8>, LexError> {
    let mut out = Vec::with_capacity(inner.len() / 2);
    let mut high: Option<(u8, usize)> = None;
    for (i, ch) in inner.char_indices() {
        let pos = base + i;
        if ch.is_ascii_whitespace() {
            if let Some((_, at)) = high {
                return Err(LexError::odd_hex_digits(at));
            }
            continue;
        }
        let Some(digit) = ch.to_digit(16) else {
            return Err(LexError::bad_hex_byte(ch, pos));
        };
        match high.take() {
            Some((h, _)) => out.push(h << 4 | digit as u8),
            None => high = Some((digit as u8, pos)),
        }
    }
    if let Some((_, at)) = high {
        return Err(LexError::odd_hex_digits(at));
    }
    Ok(out)
}

/// Lex a raw hash string: r#"..."#, r##"..."##, etc.
/// The `r#` prefix is already consumed by logos. We count additional `#` chars,
/// expect `"`, then scan for the matching `"` + same number of `#`.
fn raw_hash_string(lexer: &mut logos::Lexer<RawToken>) -> Result<(), RawError> {
    let bytes = lexer.remainder().as_bytes();
    let mut pos = 0;

    // Count additional # symbols (we already consumed r#, so start at 1)
    let mut hash_count = 1;
    while pos < bytes.len() && bytes[pos] == b'#' {
        hash_count += 1;
        pos += 1;
    }

    // Expect opening "
    if pos >= bytes.len() || bytes[pos] != b'"' {
        return Err(RawError::Unexpected);
    }
    pos += 1;

    // Scan for closing " followed by hash_count # symbols
    while pos < bytes.len() {
        if bytes[pos] == b'"' {
            let mut count = 0;
            while pos + 1 + count < bytes.len()
                && bytes[pos + 1 + count] == b'#'
                && count < hash_count
            {
                count += 1;
            }
            if count == hash_count {
                pos += 1 + hash_count; // skip " and all #s
                lexer.bump(pos);
                return Ok(());
            }
        }
        pos += 1;
    }

    Err(RawError::UnterminatedString)
}

/// The delimiter a string starting at `rest` opened with: `"`, `"""`,
/// `r"`, `x"` or `r#…#"`.
fn string_opener(rest: &str) -> &str {
    if rest.starts_with("\"\"\"") {
        return &rest[..3];
    }
    if rest.starts_with("r\"") || rest.starts_with("x\"") {
        return &rest[..2];
    }
    if rest.starts_with("r#") {
        let hashes = rest[1..].bytes().take_while(|&b| b == b'#').count();
        return &rest[..2 + hashes];
    }
    &rest[..1]
}

/// Scan a double-quoted string; the opening `"` is already consumed.
///
/// An interpolation hole holds a real expression, and expressions contain
/// string literals, so a `"` inside `{ }` opens a nested literal instead of
/// closing the outer string. Without that,
/// `"missing: {name ?? "unknown"}"` came out as three tokens and the middle
/// of it got parsed as ordinary code (#642).
///
/// Braces are also plain text in plenty of strings — `out.push("{\n")` in the
/// JSON writer — so the hole-aware pass is only believed when it closes the
/// string on the same line and the hole it is reading has something in it
/// before the quote. Otherwise the scan restarts with the old rule: stop at
/// the first unescaped quote.
fn double_quoted_string(lexer: &mut logos::Lexer<RawToken>) -> Result<(), RawError> {
    let bytes = lexer.remainder().as_bytes();

    let len = if bytes.starts_with(b"\"\"") {
        scan_multi_line(bytes)
    } else {
        scan_hole_aware(bytes).or_else(|| scan_plain(bytes))
    };

    match len {
        Some(n) => {
            lexer.bump(n);
            Ok(())
        }
        None => Err(RawError::UnterminatedString),
    }
}

/// `"""..."""` — up to the next unescaped triple quote. Two of the three
/// opening quotes are in `bytes`; the third was consumed as the token start.
/// The body processes escapes, so `"""say \"hi\""""` ends after the escaped quote.
fn scan_multi_line(bytes: &[u8]) -> Option<usize> {
    let mut pos = 2;
    while pos + 3 <= bytes.len() {
        if bytes[pos] == b'\\' {
            pos += 2;
            continue;
        }
        if &bytes[pos..pos + 3] == b"\"\"\"" {
            return Some(pos + 3);
        }
        pos += 1;
    }
    None
}

/// The old rule: end at the first unescaped quote, braces be damned. A
/// plain string stays on its line; `"""` is the one that spans lines.
fn scan_plain(bytes: &[u8]) -> Option<usize> {
    let mut pos = 0;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => pos += 2,
            b'"' => return Some(pos + 1),
            b'\n' => return None,
            _ => pos += 1,
        }
    }
    None
}

/// The rest of an `r"…"` literal, opener already consumed: up to the next
/// quote, on the same line. No escapes.
fn one_line_quoted(lexer: &mut logos::Lexer<RawToken>) -> Result<(), RawError> {
    let bytes = lexer.remainder().as_bytes();
    match bytes.iter().position(|&b| b == b'"' || b == b'\n') {
        Some(n) if bytes[n] == b'"' => {
            lexer.bump(n + 1);
            Ok(())
        }
        _ => Err(RawError::UnterminatedString),
    }
}

/// The rest of an `x"…"` literal: up to the next quote. Hex pairs may be
/// spread over lines (std.bytes/BY10), so a newline doesn't end it.
fn to_next_quote(lexer: &mut logos::Lexer<RawToken>) -> Result<(), RawError> {
    match lexer.remainder().find('"') {
        Some(n) => {
            lexer.bump(n + 1);
            Ok(())
        }
        None => Err(RawError::UnterminatedString),
    }
}

/// End at the first unescaped quote that isn't inside a `{ }` hole.
///
/// Returns `None` when the reading doesn't hold together — an unclosed hole, a
/// nested literal running past end of line, no closing quote at all — which
/// means the braces were text and [`scan_plain`] has the right answer.
fn scan_hole_aware(bytes: &[u8]) -> Option<usize> {
    // Byte just past each open `{`, so a hole's contents can be inspected.
    let mut holes: Vec<usize> = Vec::new();
    let mut pos = 0;

    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => {
                pos += 2;
                continue;
            }
            // Outside a hole, a doubled brace is a mistake the parser reports
            // (the escape is `\{`). Reading `"{{"` as two holes opening would
            // run the string on past its closing quote.
            b'{' | b'}' if holes.is_empty() && bytes.get(pos + 1) == Some(&bytes[pos]) => {
                pos += 2;
                continue;
            }
            b'{' => {
                holes.push(pos + 1);
            }
            b'}' => {
                holes.pop();
            }
            // A raw literal in a hole: its backslashes and braces are text.
            b'r' if !holes.is_empty() => {
                if let Some(after) = skip_raw_string(bytes, pos) {
                    pos = after;
                    continue;
                }
            }
            // A char literal in a hole holds its brace: `{c == '{'}`.
            b'\'' if !holes.is_empty() => {
                if let Some(after) = skip_char_literal(bytes, pos) {
                    pos = after;
                    continue;
                }
            }
            b'"' => {
                let Some(&hole_start) = holes.last() else {
                    return Some(pos + 1);
                };
                let after = skip_nested_string(bytes, pos)?;
                // A hole that is empty so far *and* whose literal is followed by
                // a colon isn't a hole — it's the `{"key": …}` of a JSON body,
                // and the string ended at this quote all along (#506).
                //
                // The emptiness alone used to be enough, which threw out every
                // expression that simply begins with a literal:
                // `"{"lit".len()}"`, `"{"a" < "b"}"`, `"{"42".parse<i64>() …}"`
                // all ended the string at the inner quote and the rest was
                // parsed as code (#877). What follows the literal is what tells
                // the two apart: a colon in JSON, a `.` or an operator in an
                // expression.
                if bytes[hole_start..pos].iter().all(|b| b.is_ascii_whitespace()) {
                    let next = bytes[after..].iter().find(|b| !b.is_ascii_whitespace());
                    if next == Some(&b':') {
                        return None;
                    }
                }
                pos = after;
                continue;
            }
            b'\n' => return None,
            _ => {}
        }
        pos += 1;
    }

    None
}

/// Step over a raw string `r"…"` or `r#"…"#` whose `r` is at `pos`; the
/// result is the byte just past it. `None` if `pos` isn't one, or a
/// single-hash-free one runs past its line.
pub fn skip_raw_string(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
        return None;
    }
    let hashes = bytes[pos + 1..].iter().take_while(|b| **b == b'#').count();
    let mut p = pos + 1 + hashes;
    if bytes.get(p) != Some(&b'"') {
        return None;
    }
    p += 1;
    while p < bytes.len() {
        match bytes[p] {
            b'"' if bytes[p + 1..].iter().take(hashes).filter(|b| **b == b'#').count() == hashes => {
                return Some(p + 1 + hashes);
            }
            b'\n' if hashes == 0 => return None,
            _ => p += 1,
        }
    }
    None
}

/// Step over a string literal nested in an interpolation hole. `pos` is its
/// opening quote; the result is the byte just past its closing quote. `None`
/// if the line ends first — a nested literal that never closes means these
/// weren't holes to begin with.
fn skip_nested_string(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut pos = pos + 1;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => pos += 2,
            b'"' => return Some(pos + 1),
            b'\n' => return None,
            _ => pos += 1,
        }
    }
    None
}

/// Step over a char literal nested in a hole: `'x'` or `'\n'`. `pos` is its
/// opening quote; the result is the byte just past its closing quote.
fn skip_char_literal(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut end = pos + 1;
    if bytes.get(end) == Some(&b'\\') {
        end += 2;
        // `'\u{1F600}'` and the like: run to the closing quote.
        while end < bytes.len() && bytes[end] != b'\'' && bytes[end] != b'\n' && end - pos < 16 {
            end += 1;
        }
    } else {
        // One UTF-8 character.
        end += 1;
        while end < bytes.len() && (bytes[end] & 0xC0) == 0x80 {
            end += 1;
        }
    }
    (bytes.get(end) == Some(&b'\'')).then_some(end + 1)
}

/// Skip block comments, handling nesting.
fn block_comment(lexer: &mut logos::Lexer<RawToken>) -> logos::FilterResult<(), RawError> {
    let mut depth = 1;
    let remainder = lexer.remainder();
    let mut chars = remainder.chars().peekable();
    let mut consumed = 0;

    while depth > 0 {
        match chars.next() {
            Some('/') if chars.peek() == Some(&'*') => {
                chars.next();
                consumed += 2;
                depth += 1;
            }
            Some('*') if chars.peek() == Some(&'/') => {
                chars.next();
                consumed += 2;
                depth -= 1;
            }
            Some(c) => {
                consumed += c.len_utf8();
            }
            None => {
                lexer.bump(consumed);
                return logos::FilterResult::Error(RawError::UnterminatedComment);
            }
        }
    }

    lexer.bump(consumed);
    logos::FilterResult::Skip
}

/// Maximum number of errors to collect before stopping.
const MAX_ERRORS: usize = 20;

/// The lexer for Rask source code.
pub struct Lexer<'a> {
    source: &'a str,
    errors: Vec<LexError>,
    /// Which file these tokens came from. Stamped into every span so the parser
    /// can lift a token's span directly and keep the attribution.
    file_id: u16,
}

impl<'a> Lexer<'a> {
    /// Create a new lexer for the given source code.
    pub fn new(source: &'a str) -> Self {
        Self { source, errors: Vec::new(), file_id: 0 }
    }

    /// Lex a file that isn't the only one in the build.
    ///
    /// Token spans carry the file they came from, so anything the parser lifts
    /// straight off a token — a `let`'s name span, a field's, a parameter's —
    /// keeps pointing at the right file. Without this they all claimed file 0
    /// and rendered against whichever source the formatter happened to hold,
    /// which is how errors landed on the wrong file at impossible columns.
    pub fn new_with_file_id(source: &'a str, file_id: u16) -> Self {
        Self { source, errors: Vec::new(), file_id }
    }

    fn span(&self, start: usize, end: usize) -> Span {
        Span::with_file(start, end, self.file_id)
    }

    /// Tokenize the entire source, collecting multiple errors.
    pub fn tokenize(&mut self) -> LexResult {
        let mut tokens = Vec::new();
        let mut logos_lexer = RawToken::lexer(self.source);

        while let Some(result) = logos_lexer.next() {
            // Stop if we have too many errors
            if self.errors.len() >= MAX_ERRORS {
                break;
            }

            let span = logos_lexer.span();
            let slice = logos_lexer.slice();

            let kind = match result {
                Ok(raw) => {
                    // A bad literal is still a literal where it stands: an
                    // empty one of the same kind takes its place, so the
                    // parser has nothing to add about it (#1644).
                    let placeholder = match raw {
                        RawToken::HexBytes => Some(TokenKind::Bytes(Vec::new())),
                        RawToken::DecInt | RawToken::HexInt | RawToken::BinInt | RawToken::OctInt => {
                            Some(TokenKind::Int(0, None))
                        }
                        RawToken::Float | RawToken::ScientificFloat => Some(TokenKind::Float(0.0, None)),
                        RawToken::Char => Some(TokenKind::Char('\0')),
                        RawToken::String | RawToken::RawString | RawToken::RawHashString => {
                            Some(TokenKind::String(String::new(), StrPositions::raw(0)))
                        }
                        _ => None,
                    };
                    match self.convert_token(raw, slice, span.start, span.end) {
                        Ok(kind) => kind,
                        Err(e) => {
                            self.errors.push(e);
                            match placeholder {
                                Some(kind) => kind,
                                None => continue,
                            }
                        }
                    }
                }
                Err(RawError::Unexpected) => {
                    let ch = self.source[span.start..].chars().next().unwrap_or('?');
                    self.errors.push(LexError::unexpected_char(ch, span.start));
                    // Kept as a token so the parser knows something stood here
                    // and doesn't report the gap as a second mistake.
                    TokenKind::Invalid
                }
                Err(RawError::UnterminatedString) => {
                    let rest = &self.source[span.start..];
                    let opener = string_opener(rest);
                    let spans_lines = matches!(opener, "\"\"\"" | "x\"") || opener.starts_with("r#");
                    self.errors.push(LexError::unterminated_string(span.start, opener, spans_lines));
                    // A string that may span lines ran to the end of input,
                    // so nothing follows to recover. One that stays on its
                    // line ended there, and lexing goes on from the next.
                    if spans_lines {
                        break;
                    }
                    let line_end = rest.find('\n').map_or(self.source.len(), |n| span.start + n);
                    logos_lexer.bump(line_end.saturating_sub(logos_lexer.span().end));
                    tokens.push(Token { kind: TokenKind::Invalid, span: self.span(span.start, line_end) });
                    continue;
                }
                Err(RawError::UnterminatedComment) => {
                    self.errors.push(LexError::unterminated_comment(span.start));
                    break;
                }
            };

            // `n.0.0` on a nested tuple: after the dot, `0.0` looks exactly
            // like a float and got lexed as one, so the second index vanished
            // and the parser complained about a name (#914). Split it back at
            // the dot — from the source text, because the parsed value can't
            // tell `.10` from `.1`.
            let after_dot = matches!(
                tokens.last().map(|t: &Token| &t.kind),
                Some(TokenKind::Dot)
            );
            if after_dot && matches!(kind, TokenKind::Float(_, None))
            {
                if let Some((lhs, rhs)) = slice.split_once('.') {
                    let both_plain = !lhs.is_empty()
                        && !rhs.is_empty()
                        && lhs.chars().all(|c| c.is_ascii_digit())
                        && rhs.chars().all(|c| c.is_ascii_digit());
                    if both_plain {
                        let dot_at = span.start + lhs.len();
                        tokens.push(Token {
                            kind: TokenKind::Int(lhs.parse().unwrap_or(0), None),
                            span: self.span(span.start, dot_at),
                        });
                        tokens.push(Token {
                            kind: TokenKind::Dot,
                            span: self.span(dot_at, dot_at + 1),
                        });
                        tokens.push(Token {
                            kind: TokenKind::Int(rhs.parse().unwrap_or(0), None),
                            span: self.span(dot_at + 1, span.end),
                        });
                        continue;
                    }
                }
            }

            tokens.push(Token {
                kind,
                span: self.span(span.start, span.end),
            });
        }

        tokens.push(Token {
            kind: TokenKind::Eof,
            span: self.span(self.source.len(), self.source.len()),
        });

        LexResult {
            tokens,
            errors: std::mem::take(&mut self.errors),
        }
    }

    /// Convert a raw logos token to our TokenKind, parsing literals.
    fn convert_token(&self, raw: RawToken, slice: &str, start: usize, end: usize) -> Result<TokenKind, LexError> {
        Ok(match raw {
            // Keywords
            RawToken::Func => TokenKind::Func,
            RawToken::Let => TokenKind::Let,
            RawToken::Mut => TokenKind::Mut,
            RawToken::Const => TokenKind::Const,
            RawToken::Struct => TokenKind::Struct,
            RawToken::Enum => TokenKind::Enum,
            RawToken::Interface => TokenKind::Interface,
            RawToken::Implements => TokenKind::Implements,
            RawToken::Extend => TokenKind::Extend,
            RawToken::Public => TokenKind::Public,
            RawToken::Import => TokenKind::Import,
            RawToken::Return => TokenKind::Return,
            RawToken::If => TokenKind::If,
            RawToken::Else => TokenKind::Else,
            RawToken::Match => TokenKind::Match,
            RawToken::For => TokenKind::For,
            RawToken::In => TokenKind::In,
            RawToken::While => TokenKind::While,
            RawToken::Loop => TokenKind::Loop,
            RawToken::Break => TokenKind::Break,
            RawToken::Continue => TokenKind::Continue,
            RawToken::SelectPriority => TokenKind::SelectPriority,
            RawToken::Select => TokenKind::Select,
            RawToken::With => TokenKind::With,
            RawToken::Ensure => TokenKind::Ensure,
            RawToken::Take => TokenKind::Take,
            RawToken::MutateKw => TokenKind::MutateKw,
            RawToken::Where => TokenKind::Where,
            RawToken::As => TokenKind::As,
            RawToken::Is => TokenKind::Is,
            RawToken::True => TokenKind::Bool(true),
            RawToken::False => TokenKind::Bool(false),
            RawToken::Unsafe => TokenKind::Unsafe,
            RawToken::Extern => TokenKind::Extern,
            RawToken::Comptime => TokenKind::Comptime,
            RawToken::Type => TokenKind::Type,
            RawToken::None => TokenKind::None,
            RawToken::Using => TokenKind::Using,
            RawToken::Export => TokenKind::Export,
            RawToken::Lazy => TokenKind::Lazy,
            RawToken::Asm => TokenKind::Asm,
            RawToken::Native => TokenKind::Native,
            RawToken::Test => TokenKind::Test,
            RawToken::Benchmark => TokenKind::Benchmark,
            RawToken::Assert => TokenKind::Assert,
            RawToken::Check => TokenKind::Check,
            RawToken::Try => TokenKind::Try,
            RawToken::Catch => TokenKind::Catch,
            RawToken::Or => TokenKind::Or,
            RawToken::Private => TokenKind::Private,
            RawToken::Union => TokenKind::Union,
            RawToken::Discard => TokenKind::Discard,
            RawToken::Void => TokenKind::Void,

            // Operators
            RawToken::Plus => TokenKind::Plus,
            RawToken::Minus => TokenKind::Minus,
            RawToken::Star => TokenKind::Star,
            RawToken::Slash => TokenKind::Slash,
            RawToken::Percent => TokenKind::Percent,
            RawToken::Eq => TokenKind::Eq,
            RawToken::EqEq => TokenKind::EqEq,
            RawToken::BangEq => TokenKind::BangEq,
            RawToken::Lt => TokenKind::Lt,
            RawToken::Gt => TokenKind::Gt,
            RawToken::LtEq => TokenKind::LtEq,
            RawToken::GtEq => TokenKind::GtEq,
            RawToken::AmpAmp => TokenKind::AmpAmp,
            RawToken::PipePipe => TokenKind::PipePipe,
            RawToken::Bang => TokenKind::Bang,
            RawToken::Question => TokenKind::Question,
            RawToken::QuestionQuestion => TokenKind::QuestionQuestion,
            RawToken::DotDot => TokenKind::DotDot,
            RawToken::Arrow => TokenKind::Arrow,
            RawToken::FatArrow => TokenKind::FatArrow,
            RawToken::At => TokenKind::At,
            RawToken::Dot => TokenKind::Dot,
            RawToken::Amp => TokenKind::Amp,
            RawToken::Pipe => TokenKind::Pipe,
            RawToken::Caret => TokenKind::Caret,
            RawToken::Tilde => TokenKind::Tilde,
            RawToken::LtLt => TokenKind::LtLt,
            RawToken::GtGt => TokenKind::GtGt,
            RawToken::ColonColon => TokenKind::ColonColon,
            RawToken::DotDotEq => TokenKind::DotDotEq,
            RawToken::QuestionDot => TokenKind::QuestionDot,
            RawToken::PlusEq => TokenKind::PlusEq,
            RawToken::MinusEq => TokenKind::MinusEq,
            RawToken::StarEq => TokenKind::StarEq,
            RawToken::SlashEq => TokenKind::SlashEq,
            RawToken::PercentEq => TokenKind::PercentEq,
            RawToken::AmpEq => TokenKind::AmpEq,
            RawToken::PipeEq => TokenKind::PipeEq,
            RawToken::CaretEq => TokenKind::CaretEq,
            RawToken::LtLtEq => TokenKind::LtLtEq,
            RawToken::GtGtEq => TokenKind::GtGtEq,

            // Delimiters
            RawToken::LBrace => TokenKind::LBrace,
            RawToken::RBrace => TokenKind::RBrace,
            RawToken::LParen => TokenKind::LParen,
            RawToken::RParen => TokenKind::RParen,
            RawToken::LBracket => TokenKind::LBracket,
            RawToken::RBracket => TokenKind::RBracket,
            RawToken::Colon => TokenKind::Colon,
            RawToken::Semi => TokenKind::Semi,
            RawToken::Comma => TokenKind::Comma,

            // Special
            RawToken::Newline => TokenKind::Newline,

            // Literals - parse the values
            RawToken::DecInt => {
                let (stripped, suffix) = parse_int_suffix(slice);
                let cleaned: String = stripped
                    .chars()
                    .filter(|c| *c != '_')
                    .collect();
                let (value, suffix) = int_value(&cleaned, 10, suffix)
                    .ok_or_else(|| LexError::bad_int(&cleaned, 10, start, end))?;
                TokenKind::Int(value, suffix)
            }
            RawToken::HexInt => {
                let (stripped, suffix) = parse_int_suffix(slice);
                let cleaned: String = stripped[2..].chars().filter(|c| *c != '_').collect();
                let (value, suffix) = int_value(&cleaned, 16, suffix)
                    .ok_or_else(|| LexError::bad_int(&cleaned, 16, start, end))?;
                TokenKind::Int(value, suffix)
            }
            RawToken::BinInt => {
                let (stripped, suffix) = parse_int_suffix(slice);
                let cleaned: String = stripped[2..].chars().filter(|c| *c != '_').collect();
                let (value, suffix) = int_value(&cleaned, 2, suffix)
                    .ok_or_else(|| LexError::bad_int(&cleaned, 2, start, end))?;
                TokenKind::Int(value, suffix)
            }
            RawToken::OctInt => {
                let (stripped, suffix) = parse_int_suffix(slice);
                let cleaned: String = stripped[2..].chars().filter(|c| *c != '_').collect();
                let (value, suffix) = int_value(&cleaned, 8, suffix)
                    .ok_or_else(|| LexError::bad_int(&cleaned, 8, start, end))?;
                TokenKind::Int(value, suffix)
            }
            RawToken::Float => {
                // Detect suffix
                let suffix = if slice.ends_with("f32") {
                    Some(FloatSuffix::F32)
                } else if slice.ends_with("f64") {
                    Some(FloatSuffix::F64)
                } else {
                    None
                };

                // Remove suffix and underscores
                let cleaned: String = slice
                    .trim_end_matches("f32")
                    .trim_end_matches("f64")
                    .chars()
                    .filter(|c| *c != '_')
                    .collect();
                let value = cleaned.parse::<f64>().map_err(|_| LexError::invalid_number(start, end))?;
                TokenKind::Float(value, suffix)
            }
            RawToken::ScientificFloat => {
                // Detect suffix
                let suffix = if slice.ends_with("f32") {
                    Some(FloatSuffix::F32)
                } else if slice.ends_with("f64") {
                    Some(FloatSuffix::F64)
                } else {
                    None
                };

                // Remove suffix and underscores
                let cleaned: String = slice
                    .trim_end_matches("f32")
                    .trim_end_matches("f64")
                    .chars()
                    .filter(|c| *c != '_')
                    .collect();
                let value = cleaned.parse::<f64>().map_err(|_| LexError::invalid_number(start, end))?;
                TokenKind::Float(value, suffix)
            }
            RawToken::Char => {
                let inner = &slice[1..slice.len() - 1]; // Remove quotes
                let ch = parse_char(inner, start)?;
                TokenKind::Char(ch)
            }
            RawToken::String if slice.starts_with(r#"""""#) => {
                let inner = &slice[3..slice.len() - 3];
                let (s, positions) = parse_string(inner, start, 3)?;
                TokenKind::String(s, positions)
            }
            RawToken::String => {
                let inner = &slice[1..slice.len() - 1]; // Remove quotes
                let (s, positions) = parse_string(inner, start, 1)?;
                TokenKind::String(s, positions)
            }
            RawToken::RawString => {
                // r"content": no escapes, no interpolation.
                let inner = &slice[2..slice.len() - 1];
                TokenKind::String(inner.to_string(), StrPositions::raw(2))
            }
            RawToken::RawHashString => {
                // r#"content"# or r##"content"## etc.
                let after_r = &slice[1..]; // skip 'r'
                let hash_count = after_r.bytes().take_while(|b| *b == b'#').count();
                let content_start = 1 + hash_count + 1; // r + #*n + "
                let content_end = slice.len() - 1 - hash_count; // " + #*n
                let inner = &slice[content_start..content_end];
                TokenKind::String(inner.to_string(), StrPositions::raw(content_start))
            }
            RawToken::HexBytes => {
                let inner = &slice[2..slice.len() - 1];
                TokenKind::Bytes(parse_hex_bytes(inner, start + 2)?)
            }
            RawToken::Ident => TokenKind::Ident(slice.to_string()),

            RawToken::DocComment => {
                let text = if slice.starts_with("/// ") {
                    slice[4..].to_string()
                } else {
                    slice[3..].to_string()
                };
                TokenKind::DocComment(text)
            }

            // These are skipped by logos, but we list them for completeness
            RawToken::LineComment | RawToken::BlockComment => {
                unreachable!("comments are skipped")
            }
        })
    }
}

/// The value of an integer literal, plus the suffix it ends up with.
///
/// Tokens carry an `i128`, so every literal up to `i128::MAX` is its own value.
/// Only the top band — above `i128::MAX`, where just `u128` reaches — still
/// travels as a bit pattern, because that is the one range an `i128` can't
/// hold (#800).
///
/// Where no suffix was written the magnitude picks the narrowest type that
/// fits, and the marker records which band it landed in so the parser can
/// still fold a leading `-` and the checker knows what to call it.
fn int_value(cleaned: &str, radix: u32, suffix: Option<IntSuffix>) -> Option<(i128, Option<IntSuffix>)> {
    if let Ok(v) = i64::from_str_radix(cleaned, radix) {
        return Some((i128::from(v), suffix));
    }
    if let Ok(v) = u64::from_str_radix(cleaned, radix) {
        return Some((i128::from(v), suffix.or(Some(IntSuffix::U64ByMagnitude))));
    }
    if let Ok(v) = i128::from_str_radix(cleaned, radix) {
        return Some((v, suffix.or(Some(IntSuffix::I128ByMagnitude))));
    }
    let v = u128::from_str_radix(cleaned, radix).ok()?;
    Some((v as i128, suffix.or(Some(IntSuffix::U128ByMagnitude))))
}

/// Parse integer type suffix from a number literal.
/// Returns the stripped string and the optional suffix.
fn parse_int_suffix(s: &str) -> (&str, Option<IntSuffix>) {
    const SUFFIXES: &[(&str, IntSuffix)] = &[
        ("i128", IntSuffix::I128), ("i64", IntSuffix::I64), ("i32", IntSuffix::I32),
        ("i16", IntSuffix::I16), ("i8", IntSuffix::I8), ("isize", IntSuffix::Isize),
        ("u128", IntSuffix::U128), ("u64", IntSuffix::U64), ("u32", IntSuffix::U32),
        ("u16", IntSuffix::U16), ("u8", IntSuffix::U8), ("usize", IntSuffix::Usize),
    ];
    for (suffix_str, suffix_enum) in SUFFIXES {
        if let Some(stripped) = s.strip_suffix(suffix_str) {
            return (stripped, Some(*suffix_enum));
        }
    }
    (s, None)
}

/// Parse a character literal (handling escape sequences).
fn parse_char(s: &str, pos: usize) -> Result<char, LexError> {
    let mut chars = s.chars();
    match chars.next() {
        Some('\\') => parse_escape(&mut chars, pos),
        Some(c) => Ok(c),
        None => Err(LexError::invalid_escape(pos)),
    }
}

/// Parse a `"…"` or `"""…"""` literal's body: escapes outside holes become
/// their characters, and a hole is copied as written, because it is code the
/// parser lexes again. `\{` and `\}` are recorded as literal braces.
fn parse_string(s: &str, pos: usize, delimiter_len: usize) -> Result<(String, StrPositions), LexError> {
    let mut result = String::new();
    let mut positions = StrPositions::new(delimiter_len);
    let mut chars = s.chars();

    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                // Any escape that yields a brace is text: `\{`, and `\u{7b}`
                // too, which once became a hole.
                let ch = parse_escape(&mut chars, pos)?;
                if ch == '{' || ch == '}' {
                    positions.literal_brace(result.len());
                }
                result.push(ch);
                positions.anchor(result.len(), delimiter_len + s.len() - chars.as_str().len());
            }
            '{' => {
                let rest = chars.as_str();
                let len = hole_len(rest.as_bytes());
                result.push('{');
                result.push_str(&rest[..len]);
                chars = rest[len..].chars();
            }
            _ => result.push(c),
        }
    }

    Ok((result, positions))
}

/// Bytes of a hole's body after its `{`, up to and including the `}` that
/// closes it, or all of `bytes` if none does. Nested string and char literals
/// keep their braces.
///
/// A backslash is never code, so it and the byte after it are stepped over the
/// way [`scan_hole_aware`] steps over them: `"{\"x\":1}"` is one hole holding
/// `\"x\":1`, which the parser rejects by name, not a quote that opens a
/// nested string and leaves the hole unclosed.
fn hole_len(bytes: &[u8]) -> usize {
    let mut depth = 1;
    let mut pos = 0;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => {
                pos += 2;
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return pos + 1;
                }
            }
            b'"' => {
                pos += 1;
                while pos < bytes.len() && bytes[pos] != b'"' {
                    pos += if bytes[pos] == b'\\' { 2 } else { 1 };
                }
            }
            b'r' => {
                if let Some(after) = skip_raw_string(bytes, pos) {
                    pos = after;
                    continue;
                }
            }
            b'\'' => {
                if let Some(after) = skip_char_literal(bytes, pos) {
                    pos = after;
                    continue;
                }
            }
            _ => {}
        }
        pos += 1;
    }
    bytes.len()
}

/// Parse an escape sequence.
fn parse_escape(chars: &mut impl Iterator<Item = char>, pos: usize) -> Result<char, LexError> {
    match chars.next() {
        Some('n') => Ok('\n'),
        Some('r') => Ok('\r'),
        Some('t') => Ok('\t'),
        Some('\\') => Ok('\\'),
        Some('0') => Ok('\0'),
        Some('\'') => Ok('\''),
        Some('"') => Ok('"'),
        Some('{') => Ok('{'),
        Some('}') => Ok('}'),
        Some('u') => parse_unicode_escape(chars, pos),
        _ => Err(LexError::invalid_escape(pos)),
    }
}

/// Parse a Unicode escape sequence: \u{XXXX} (1-6 hex digits).
fn parse_unicode_escape(chars: &mut impl Iterator<Item = char>, pos: usize) -> Result<char, LexError> {
    // Expect opening brace
    match chars.next() {
        Some('{') => {}
        _ => return Err(LexError::invalid_escape(pos)),
    }

    // Collect hex digits (1-6)
    let mut hex = String::new();
    loop {
        match chars.next() {
            Some('}') => break,
            Some(c) if c.is_ascii_hexdigit() && hex.len() < 6 => hex.push(c),
            _ => return Err(LexError::invalid_escape(pos)),
        }
    }

    if hex.is_empty() {
        return Err(LexError::invalid_escape(pos));
    }

    // Parse the hex value and convert to char
    let code_point = u32::from_str_radix(&hex, 16).map_err(|_| LexError::invalid_escape(pos))?;
    char::from_u32(code_point).ok_or(LexError::invalid_escape(pos))
}

/// Result of lexing: tokens plus any errors found.
#[derive(Debug)]
pub struct LexResult {
    pub tokens: Vec<Token>,
    pub errors: Vec<LexError>,
}

impl LexResult {
    /// Returns true if lexing completed without errors.
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// A lexer error with location and friendly message.
#[derive(Debug, Clone)]
pub struct LexError {
    pub span: Span,
    pub message: String,
    pub hint: Option<String>,
    /// Error code and the two lines that frame the message. A stray `@` and a
    /// literal too big for `u128` are both lexer errors, but "unexpected
    /// character" only describes one of them.
    pub code: &'static str,
    pub label: &'static str,
    pub why: &'static str,
}

impl std::fmt::Display for LexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for LexError {}

impl LexError {
    fn unexpected_char(ch: char, pos: usize) -> Self {
        Self {
            span: Span::new(pos, pos + ch.len_utf8()),
            message: format!("unexpected character '{}'", ch),
            hint: Some("remove this character or check for typos".to_string()),
            code: "E0001",
            label: "unexpected character",
            why: "the lexer expected a valid token at this position",
        }
    }

    fn unterminated_string(start: usize, opener: &str, spans_lines: bool) -> Self {
        // `r##"` closes with `"##`, `"""` with `"""`, `r"`, `x"` and `"` with `"`.
        let quotes = opener.chars().filter(|&c| c == '"');
        let close: String = quotes.chain(opener.chars().filter(|&c| c == '#')).collect();
        let (label, why) = if spans_lines {
            (
                "this string runs to the end of the file",
                "everything after an opening quote is text until the matching closing quote",
            )
        } else {
            (
                "the line ends before this string does",
                if opener == "\"" {
                    "a `\"` string stays on one line; `\"\"\"` is the form that spans lines"
                } else {
                    "an `r\"` string stays on one line; `\"\"\"` is the form that spans lines"
                },
            )
        };
        let hint = if opener == "\"" {
            format!("end the string with `{close}`; a quote inside one is written `\\\"`")
        } else {
            format!("end the string with `{close}`")
        };
        Self {
            span: Span::new(start, start + opener.len()),
            message: "string literal never closed".to_string(),
            hint: Some(hint),
            code: "E0002",
            label,
            why,
        }
    }

    fn unterminated_comment(start: usize) -> Self {
        Self {
            span: Span::new(start, start + 2),
            message: "block comment never closed".to_string(),
            hint: Some("end it with `*/`; block comments nest, so each `/*` inside needs its own `*/`".to_string()),
            code: "E0006",
            label: "this comment runs to the end of the file",
            why: "everything after `/*` is comment until its matching `*/`",
        }
    }

    fn invalid_escape(pos: usize) -> Self {
        Self {
            span: Span::new(pos, pos + 1),
            message: "invalid escape sequence".to_string(),
            hint: Some("valid escapes: \\n \\r \\t \\\\ \\0 \\' \\\" \\{ \\} \\u{...}".to_string()),
            code: "E0003",
            label: "not a valid escape",
            why: "a backslash in a string starts an escape, so every backslash has to name one",
        }
    }

    fn invalid_number(start: usize, end: usize) -> Self {
        Self {
            span: Span::new(start, end),
            message: "invalid number literal".to_string(),
            hint: Some("check for extra digits or invalid prefix (0x, 0b, 0o)".to_string()),
            code: "E0004",
            label: "not a valid number",
            why: "the lexer expected a valid token at this position",
        }
    }

    fn bad_hex_byte(ch: char, pos: usize) -> Self {
        Self {
            span: Span::new(pos, pos + ch.len_utf8()),
            message: format!("'{}' is not a hex digit", ch.escape_default()),
            hint: Some("a bytes literal holds pairs of hex digits, with spaces or newlines between pairs: x\"89 50 4E 47\"".to_string()),
            code: "E0005",
            label: "not a hex digit",
            why: "each byte in x\"…\" is written as two hex digits",
        }
    }

    fn odd_hex_digits(pos: usize) -> Self {
        Self {
            span: Span::new(pos, pos + 1),
            message: "this hex digit has no partner".to_string(),
            hint: Some("each byte takes two digits: write `0F`, not `F`".to_string()),
            code: "E0005",
            label: "half a byte",
            why: "each byte in x\"…\" is written as two hex digits, so the digits come in pairs",
        }
    }

    /// Digits that read fine but name a number no integer type holds get their
    /// own message — "invalid literal" sends people hunting for a typo that
    /// isn't there (#800).
    fn bad_int(cleaned: &str, radix: u32, start: usize, end: usize) -> Self {
        if cleaned.is_empty() || !cleaned.chars().all(|c| c.is_digit(radix)) {
            return Self::invalid_number(start, end);
        }
        Self {
            span: Span::new(start, end),
            message: "integer literal is too large for any integer type".to_string(),
            hint: Some(format!(
                "the widest integer type is `u128`, which tops out at {}",
                u128::MAX
            )),
            code: "E0004",
            label: "no integer type holds this",
            why: "an integer literal has to name a value some integer type can represent",
        }
    }
}

#[cfg(test)]
mod keyword_tests {
    use super::Lexer;
    use rask_ast::token::KEYWORDS;

    /// Each keyword in `rask_ast::token::KEYWORDS` lexes as that keyword.
    #[test]
    fn every_listed_keyword_lexes_as_itself() {
        for (kind, spelling) in KEYWORDS {
            let lexed = Lexer::new(spelling).tokenize();
            let first = lexed.tokens.first().map(|t| &t.kind);
            assert_eq!(first, Some(kind), "`{spelling}` didn't lex as {kind:?}");
        }
    }

    /// And the list has every word this lexer reads as a keyword. The parser,
    /// the diagnostics and the LSP's completions all read the list, so one
    /// missing from it is a keyword they don't know.
    #[test]
    fn every_keyword_the_lexer_has_is_listed() {
        let source = include_str!("lexer.rs");
        let mut missing = Vec::new();
        for line in source.lines() {
            let Some(rest) = line.trim().strip_prefix("#[token(\"") else { continue };
            let Some(word) = rest.split('"').next() else { continue };
            if !word.chars().all(|c| c.is_ascii_alphabetic() || c == '_') {
                continue;
            }
            if !KEYWORDS.iter().any(|(_, s)| *s == word) {
                missing.push(word);
            }
        }
        assert!(missing.is_empty(), "lexer keywords not in KEYWORDS: {missing:?}");
    }
}
