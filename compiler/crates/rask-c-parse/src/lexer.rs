// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! C header lexer — tokenizes preprocessed C source.

use crate::parser::ParseError;

#[derive(Debug, Clone, PartialEq)]
pub struct CToken {
    pub kind: CTokenKind,
    pub line: usize,
    /// True if whitespace preceded this token (used for #define disambiguation).
    pub space_before: bool,
    /// Index into the lexer's `files`: where the preprocessor said this
    /// token came from.
    pub file: u32,
    /// What layout attributes were written just before this token.
    pub layout: LayoutAttr,
}

/// What `__attribute__((aligned(N)))`, `packed` and `_Alignas(N)` ask of a
/// record or field's layout. Nothing else in an attribute changes what a
/// binding has to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayoutAttr {
    /// The strictest alignment asked for.
    pub align: Option<u64>,
    pub packed: bool,
    /// An alignment that isn't a plain number (`aligned(__alignof__(long))`).
    pub unknown_align: bool,
}

impl LayoutAttr {
    pub const NONE: LayoutAttr = LayoutAttr { align: None, packed: false, unknown_align: false };

    pub fn is_none(&self) -> bool {
        *self == LayoutAttr::NONE
    }

    pub fn merge(&mut self, other: LayoutAttr) {
        self.align = match (self.align, other.align) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.packed |= other.packed;
        self.unknown_align |= other.unknown_align;
    }

    fn ask_align(&mut self, arg: Option<&str>) {
        // A bare `aligned` is the strictest alignment the C compiler's
        // flags allow: 16 on x86-64 by default, 32 with `-mavx`. bindc can't
        // see those flags, so it isn't a plain number.
        let n = arg.and_then(plain_number);
        match n {
            Some(n) if n.is_power_of_two() => self.merge(LayoutAttr { align: Some(n), ..LayoutAttr::NONE }),
            _ => self.unknown_align = true,
        }
    }
}

/// `16`, `(16)`, `0x10`, `16u`: a number written out, which is all an
/// alignment can be without evaluating C types.
fn plain_number(text: &str) -> Option<u64> {
    let mut t = text.trim();
    while let Some(inner) = t.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        t = inner.trim();
    }
    let t = t.trim_end_matches(['u', 'U', 'l', 'L']);
    match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => t.parse().ok(),
    }
}

/// The layout requests in an attribute list's text: `aligned`, `aligned(N)`
/// and `packed`, in either spelling. Strings are skipped, so a deprecation
/// message that says "packed" asks for nothing.
fn layout_in(text: &str) -> LayoutAttr {
    let b = text.as_bytes();
    let mut out = LayoutAttr::NONE;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'"' || c == b'\'' {
            i += 1;
            while i < b.len() && b[i] != c {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let word = &text[start..i];
            let mut j = i;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            let arg = if j < b.len() && b[j] == b'(' {
                let open = j;
                let mut depth = 0;
                while j < b.len() {
                    match b[j] {
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                i = (j + 1).min(b.len());
                Some(&text[open + 1..j.min(b.len())])
            } else {
                None
            };
            match word {
                "aligned" | "__aligned__" => out.ask_align(arg),
                "packed" | "__packed__" => out.packed = true,
                _ => {}
            }
        } else {
            i += 1;
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub enum CTokenKind {
    // Literals
    Ident(String),
    IntLit(i64),
    UIntLit(u64),
    /// A hex literal without a `u` suffix. C gives it `unsigned int` when it
    /// fits there and not in `int`, which a decimal literal never gets.
    HexLit(u64),
    /// An integer literal with an `L` suffix (`20UL`, `5LL`): `long`, so 64
    /// bits on every target Rask builds for, and unsigned with a `U`.
    LongLit(u64, bool),
    /// A floating literal, and whether an `f` suffix made it a `float`.
    FloatLit(f64, bool),
    StringLit(String),
    CharLit(char),

    // Keywords
    Void,
    Char,
    Short,
    Int,
    Long,
    Float,
    Double,
    Signed,
    Unsigned,
    Struct,
    Union,
    Enum,
    Typedef,
    Const,
    Volatile,
    Restrict,
    Static,
    Extern,
    Inline,
    Bool,       // _Bool / bool
    Sizeof,
    Alignof,    // _Alignof

    // Punctuation
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Semi,
    Comma,
    Star,
    Ampersand,
    Eq,
    Plus,
    Minus,
    Slash,
    Percent,
    Dot,
    Arrow,      // ->
    Ellipsis,   // ...
    Hash,       // #
    DoubleHash, // ##
    Pipe,       // |
    Caret,      // ^
    Tilde,      // ~
    Bang,       // !
    Lt,
    Gt,
    LtEq,      // <=
    GtEq,      // >=
    EqEq,      // ==
    BangEq,    // !=
    LShift,    // <<
    RShift,    // >>
    Question,
    Colon,

    // Preprocessor (kept as tokens for #define parsing)
    PPDefine,
    PPInclude,
    PPIfdef,
    PPIfndef,
    PPIf,
    PPElse,
    PPElif,
    PPEndif,
    PPUndef,
    PPPragma,
    PPError,
    PPLine,

    Newline,
    Eof,
}

pub struct CLexer<'a> {
    source: &'a [u8],
    pos: usize,
    line: usize,
    /// Every file a line marker named; index 0 is the header itself.
    pub files: Vec<String>,
    file: u32,
    /// Inside a `#` directive, where a newline ends it. Anywhere else a
    /// newline is whitespace: a declaration can span lines, and the
    /// preprocessor splits one wherever a macro expanded.
    in_directive: bool,
    /// Layout attributes read since the last token, for the next one.
    pending: LayoutAttr,
}

impl<'a> CLexer<'a> {
    pub fn new(source: &'a str) -> Self {
        Self {
            source: source.as_bytes(),
            pos: 0,
            line: 1,
            files: vec![String::new()],
            file: 0,
            in_directive: false,
            pending: LayoutAttr::NONE,
        }
    }

    pub fn tokenize(&mut self) -> Result<Vec<CToken>, ParseError> {
        let mut tokens = Vec::new();
        loop {
            let mut tok = self.next_token()?;
            tok.layout = std::mem::take(&mut self.pending);
            let is_eof = tok.kind == CTokenKind::Eof;
            tokens.push(tok);
            if is_eof {
                break;
            }
        }
        Ok(tokens)
    }

    fn peek(&self) -> u8 {
        if self.pos < self.source.len() {
            self.source[self.pos]
        } else {
            0
        }
    }

    fn peek_at(&self, offset: usize) -> u8 {
        let idx = self.pos + offset;
        if idx < self.source.len() {
            self.source[idx]
        } else {
            0
        }
    }

    fn advance(&mut self) -> u8 {
        let ch = self.peek();
        if ch == b'\n' {
            self.line += 1;
        }
        self.pos += 1;
        ch
    }

    fn skip_whitespace_no_newline(&mut self) {
        while self.pos < self.source.len() {
            match self.peek() {
                b' ' | b'\t' | b'\r' => { self.advance(); }
                _ => break,
            }
        }
    }

    fn next_token(&mut self) -> Result<CToken, ParseError> {
        // Skip whitespace and track whether there was any (for #define disambiguation).
        let pos_before_ws = self.pos;
        self.skip_whitespace_no_newline();
        let had_space = self.pos > pos_before_ws;

        let mut tok = self.next_token_raw()?;
        tok.space_before = had_space;
        tok.file = self.file;
        Ok(tok)
    }

    fn next_token_raw(&mut self) -> Result<CToken, ParseError> {
        if self.pos >= self.source.len() {
            return Ok(CToken { kind: CTokenKind::Eof, line: self.line, space_before: false, file: 0, layout: LayoutAttr::NONE });
        }

        let line = self.line;
        let ch = self.peek();

        // Newline
        if ch == b'\n' {
            self.advance();
            if !self.in_directive {
                return self.next_token();
            }
            self.in_directive = false;
            return Ok(CToken { kind: CTokenKind::Newline, line, space_before: false, file: 0, layout: LayoutAttr::NONE });
        }

        // Line continuation
        if ch == b'\\' && self.peek_at(1) == b'\n' {
            self.advance(); // backslash
            self.advance(); // newline
            return self.next_token();
        }

        // Preprocessor directive
        if ch == b'#' {
            self.advance();
            // ## ?
            if self.peek() == b'#' {
                self.advance();
                return Ok(CToken { kind: CTokenKind::DoubleHash, line, space_before: false, file: 0, layout: LayoutAttr::NONE });
            }
            self.skip_whitespace_no_newline();
            if self.peek().is_ascii_digit() {
                while self.peek().is_ascii_digit() {
                    self.advance();
                }
                self.skip_whitespace_no_newline();
                if self.peek() == b'"' {
                    if let CTokenKind::StringLit(f) = self.read_string_lit(line)?.kind {
                        self.file = match self.files.iter().position(|x| *x == f) {
                            Some(i) => i as u32,
                            None => {
                                self.files.push(f);
                                (self.files.len() - 1) as u32
                            }
                        };
                    }
                }
                while self.pos < self.source.len() && self.peek() != b'\n' {
                    self.advance();
                }
                return self.next_token();
            }
            self.in_directive = true;
            let directive = self.read_ident();
            let kind = match directive.as_str() {
                "define" => CTokenKind::PPDefine,
                "include" => CTokenKind::PPInclude,
                "ifdef" => CTokenKind::PPIfdef,
                "ifndef" => CTokenKind::PPIfndef,
                "if" => CTokenKind::PPIf,
                "else" => CTokenKind::PPElse,
                "elif" => CTokenKind::PPElif,
                "endif" => CTokenKind::PPEndif,
                "undef" => CTokenKind::PPUndef,
                "pragma" => CTokenKind::PPPragma,
                "error" => CTokenKind::PPError,
                "line" => CTokenKind::PPLine,
                _ => CTokenKind::Hash, // unknown directive, treat as hash
            };
            return Ok(CToken { kind, line, space_before: false, file: 0, layout: LayoutAttr::NONE });
        }

        // Numbers
        if ch.is_ascii_digit() || (ch == b'.' && self.peek_at(1).is_ascii_digit()) {
            return self.read_number(line);
        }

        // String literal
        if ch == b'"' {
            return self.read_string_lit(line);
        }

        // Char literal
        if ch == b'\'' {
            return self.read_char_lit(line);
        }

        // Identifiers and keywords
        if ch.is_ascii_alphabetic() || ch == b'_' {
            let ident = self.read_ident();
            let kind = match ident.as_str() {
                "void" => CTokenKind::Void,
                "char" => CTokenKind::Char,
                "short" => CTokenKind::Short,
                "int" => CTokenKind::Int,
                "long" => CTokenKind::Long,
                "float" => CTokenKind::Float,
                "double" => CTokenKind::Double,
                "signed" => CTokenKind::Signed,
                "unsigned" => CTokenKind::Unsigned,
                "struct" => CTokenKind::Struct,
                "union" => CTokenKind::Union,
                "enum" => CTokenKind::Enum,
                "typedef" => CTokenKind::Typedef,
                "const" => CTokenKind::Const,
                "volatile" => CTokenKind::Volatile,
                "restrict" | "__restrict" | "__restrict__" => CTokenKind::Restrict,
                "static" => CTokenKind::Static,
                "extern" => CTokenKind::Extern,
                "inline" | "__inline" | "__inline__" | "__forceinline" => CTokenKind::Inline,
                "_Bool" | "bool" => CTokenKind::Bool,
                "sizeof" => CTokenKind::Sizeof,
                "_Alignof" | "alignof" => CTokenKind::Alignof,
                // GCC/Clang attributes and glibc macros — skip entirely
                "__attribute__" | "__attribute" => {
                    let text = self.read_parens();
                    self.pending.merge(layout_in(&text));
                    return self.next_token();
                }
                "_Alignas" | "alignas" => {
                    let text = self.read_parens();
                    let inner = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')).unwrap_or("");
                    self.pending.ask_align(Some(inner));
                    return self.next_token();
                }
                "__declspec" => {
                    self.skip_attribute();
                    return self.next_token();
                }
                "__extension__" => return self.next_token(),
                "__asm__" | "__asm" | "asm" => {
                    self.skip_attribute();
                    return self.next_token();
                }
                // glibc function attributes — skip ident + optional parens
                "__THROW" | "__THROWNL" | "__nonnull" | "__wur"
                | "__attribute_pure__" | "__attribute_const__"
                | "__attribute_malloc__" | "__attribute_format_strfmon__"
                | "__attribute_warn_unused_result__"
                | "__attr_access" | "__attr_access_none" | "__attr_dealloc"
                | "__attr_dealloc_free" | "__fortified_attr_access"
                | "__nonnull_attribute__" | "__returns_nonnull"
                | "__glibc_fortify" | "__glibc_fortify_n"
                | "__REDIRECT" | "__REDIRECT_NTH" | "__REDIRECT_NTHNL"
                | "__COLD" | "__warnattr" | "__errordecl" => {
                    self.skip_optional_parens();
                    return self.next_token();
                }
                // glibc scope markers — skip
                "__BEGIN_DECLS" | "__END_DECLS"
                | "__BEGIN_NAMESPACE_STD" | "__END_NAMESPACE_STD"
                | "__USING_NAMESPACE_STD"
                | "__BEGIN_NAMESPACE_C99" | "__END_NAMESPACE_C99"
                | "__USING_NAMESPACE_C99" => {
                    return self.next_token();
                }
                _ => CTokenKind::Ident(ident),
            };
            return Ok(CToken { kind, line, space_before: false, file: 0, layout: LayoutAttr::NONE });
        }

        // Punctuation
        self.advance();
        let kind = match ch {
            b'(' => CTokenKind::LParen,
            b')' => CTokenKind::RParen,
            b'{' => CTokenKind::LBrace,
            b'}' => CTokenKind::RBrace,
            b'[' => CTokenKind::LBracket,
            b']' => CTokenKind::RBracket,
            b';' => CTokenKind::Semi,
            b',' => CTokenKind::Comma,
            b'*' => CTokenKind::Star,
            b'&' => CTokenKind::Ampersand,
            b'+' => CTokenKind::Plus,
            b'%' => CTokenKind::Percent,
            b'^' => CTokenKind::Caret,
            b'~' => CTokenKind::Tilde,
            b'?' => CTokenKind::Question,
            b':' => CTokenKind::Colon,
            b'|' => CTokenKind::Pipe,
            b'/' => CTokenKind::Slash,
            b'.' => {
                if self.peek() == b'.' && self.peek_at(1) == b'.' {
                    self.advance();
                    self.advance();
                    CTokenKind::Ellipsis
                } else {
                    CTokenKind::Dot
                }
            }
            b'-' => {
                if self.peek() == b'>' {
                    self.advance();
                    CTokenKind::Arrow
                } else {
                    CTokenKind::Minus
                }
            }
            b'=' => {
                if self.peek() == b'=' {
                    self.advance();
                    CTokenKind::EqEq
                } else {
                    CTokenKind::Eq
                }
            }
            b'!' => {
                if self.peek() == b'=' {
                    self.advance();
                    CTokenKind::BangEq
                } else {
                    CTokenKind::Bang
                }
            }
            b'<' => {
                if self.peek() == b'=' {
                    self.advance();
                    CTokenKind::LtEq
                } else if self.peek() == b'<' {
                    self.advance();
                    CTokenKind::LShift
                } else {
                    CTokenKind::Lt
                }
            }
            b'>' => {
                if self.peek() == b'=' {
                    self.advance();
                    CTokenKind::GtEq
                } else if self.peek() == b'>' {
                    self.advance();
                    CTokenKind::RShift
                } else {
                    CTokenKind::Gt
                }
            }
            _ => {
                return Err(ParseError::new(
                    format!("unexpected character: {:?}", ch as char),
                    line,
                ));
            }
        };
        Ok(CToken { kind, line, space_before: false, file: 0, layout: LayoutAttr::NONE })
    }

    fn read_ident(&mut self) -> String {
        let start = self.pos;
        while self.pos < self.source.len()
            && (self.source[self.pos].is_ascii_alphanumeric() || self.source[self.pos] == b'_')
        {
            self.pos += 1;
        }
        String::from_utf8_lossy(&self.source[start..self.pos]).into_owned()
    }

    fn read_number(&mut self, line: usize) -> Result<CToken, ParseError> {
        let start = self.pos;

        // Hex
        if self.peek() == b'0' && (self.peek_at(1) == b'x' || self.peek_at(1) == b'X') {
            self.advance();
            self.advance();
            let hex_start = self.pos;
            while self.pos < self.source.len() && self.source[self.pos].is_ascii_hexdigit() {
                self.pos += 1;
            }
            let hex = String::from_utf8_lossy(&self.source[hex_start..self.pos]);
            let val = u64::from_str_radix(&hex, 16)
                .map_err(|e| ParseError::new(format!("bad hex literal: {}", e), line))?;
            let kind = match self.skip_int_suffix() {
                (u, true) => CTokenKind::LongLit(val, u),
                (true, false) => CTokenKind::UIntLit(val),
                (false, false) => CTokenKind::HexLit(val),
            };
            return Ok(CToken { kind, line, space_before: false, file: 0, layout: LayoutAttr::NONE });
        }

        // Octal check
        let is_octal = self.peek() == b'0' && self.peek_at(1).is_ascii_digit();

        // Read digits
        while self.pos < self.source.len() && self.source[self.pos].is_ascii_digit() {
            self.pos += 1;
        }

        // Float?
        let is_float = self.peek() == b'.' || self.peek() == b'e' || self.peek() == b'E';
        if is_float {
            if self.peek() == b'.' {
                self.pos += 1;
                while self.pos < self.source.len() && self.source[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
            }
            if self.peek() == b'e' || self.peek() == b'E' {
                self.pos += 1;
                if self.peek() == b'+' || self.peek() == b'-' {
                    self.pos += 1;
                }
                while self.pos < self.source.len() && self.source[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
            }
            // The suffix: `f` makes it a `float`; `l` a `long double`,
            // which Rask reads as a `double`.
            let single = matches!(self.peek(), b'f' | b'F');
            if matches!(self.peek(), b'f' | b'F' | b'l' | b'L') {
                self.pos += 1;
            }
            let text = String::from_utf8_lossy(&self.source[start..self.pos]);
            // Strip suffix for parsing
            let clean: String = text.chars().filter(|c| !matches!(c, 'f' | 'F' | 'l' | 'L')).collect();
            let val: f64 = clean.parse()
                .map_err(|e| ParseError::new(format!("bad float literal: {}", e), line))?;
            return Ok(CToken { kind: CTokenKind::FloatLit(val, single), line, space_before: false, file: 0, layout: LayoutAttr::NONE });
        }

        let text = String::from_utf8_lossy(&self.source[start..self.pos]);
        let val = if is_octal && text.len() > 1 {
            u64::from_str_radix(&text[1..], 8)
                .map_err(|e| ParseError::new(format!("bad octal literal: {}", e), line))?
        } else {
            text.parse::<u64>()
                .map_err(|e| ParseError::new(format!("bad integer literal: {}", e), line))?
        };

        // A decimal literal past `i64::MAX` only fits an unsigned type.
        let (unsigned, long) = self.skip_int_suffix();
        let is_unsigned = unsigned || val > i64::MAX as u64;
        if long {
            return Ok(CToken { kind: CTokenKind::LongLit(val, is_unsigned), line, space_before: false, file: 0, layout: LayoutAttr::NONE });
        }
        if is_unsigned {
            Ok(CToken { kind: CTokenKind::UIntLit(val), line, space_before: false, file: 0, layout: LayoutAttr::NONE })
        } else {
            Ok(CToken { kind: CTokenKind::IntLit(val as i64), line, space_before: false, file: 0, layout: LayoutAttr::NONE })
        }
    }

    /// Skip integer suffixes (u, U, l, L, ll, LL, etc): (unsigned, long).
    fn skip_int_suffix(&mut self) -> (bool, bool) {
        let (mut unsigned, mut long) = (false, false);
        loop {
            match self.peek() {
                b'u' | b'U' => { unsigned = true; self.pos += 1; }
                b'l' | b'L' => { long = true; self.pos += 1; }
                _ => break,
            }
        }
        (unsigned, long)
    }

    fn read_string_lit(&mut self, line: usize) -> Result<CToken, ParseError> {
        self.advance(); // opening quote
        let mut s = String::new();
        loop {
            if self.pos >= self.source.len() {
                return Err(ParseError::new("unterminated string literal".into(), line));
            }
            let ch = self.advance();
            match ch {
                b'"' => break,
                b'\\' => {
                    let esc = self.advance();
                    match esc {
                        b'n' => s.push('\n'),
                        b't' => s.push('\t'),
                        b'r' => s.push('\r'),
                        b'0' => s.push('\0'),
                        b'\\' => s.push('\\'),
                        b'"' => s.push('"'),
                        b'\'' => s.push('\''),
                        _ => {
                            s.push('\\');
                            s.push(esc as char);
                        }
                    }
                }
                _ => s.push(ch as char),
            }
        }
        Ok(CToken { kind: CTokenKind::StringLit(s), line, space_before: false, file: 0, layout: LayoutAttr::NONE })
    }

    fn read_char_lit(&mut self, line: usize) -> Result<CToken, ParseError> {
        self.advance(); // opening quote
        let ch = if self.peek() == b'\\' {
            self.advance();
            match self.advance() {
                b'n' => '\n',
                b't' => '\t',
                b'r' => '\r',
                b'0' => '\0',
                b'\\' => '\\',
                b'\'' => '\'',
                other => other as char,
            }
        } else {
            self.advance() as char
        };
        if self.peek() == b'\'' {
            self.advance();
        }
        Ok(CToken { kind: CTokenKind::CharLit(ch), line, space_before: false, file: 0, layout: LayoutAttr::NONE })
    }

    /// Skip `__attribute__((...))` or `__declspec(...)` or `asm(...)`.
    fn skip_attribute(&mut self) {
        self.skip_whitespace_no_newline();
        if self.peek() != b'(' {
            return;
        }
        self.skip_balanced_parens();
    }

    /// The text of the parenthesized group at the cursor, parentheses
    /// included, consumed. Empty when no `(` follows.
    fn read_parens(&mut self) -> String {
        self.skip_whitespace_no_newline();
        if self.peek() != b'(' {
            return String::new();
        }
        let start = self.pos;
        self.skip_balanced_parens();
        String::from_utf8_lossy(&self.source[start..self.pos]).into_owned()
    }

    /// Skip optional parenthesized arguments (for glibc macros like `__nonnull ((1, 2))`).
    fn skip_optional_parens(&mut self) {
        self.skip_whitespace_no_newline();
        if self.peek() == b'(' {
            self.skip_balanced_parens();
        }
    }

    /// Consume balanced parentheses starting at current `(`.
    fn skip_balanced_parens(&mut self) {
        let mut depth = 0u32;
        loop {
            if self.pos >= self.source.len() {
                break;
            }
            match self.peek() {
                b'(' => { depth += 1; self.advance(); }
                b')' => {
                    self.advance();
                    depth -= 1;
                    if depth == 0 { break; }
                }
                b'\n' => { self.advance(); }
                _ => { self.advance(); }
            }
        }
    }
}
