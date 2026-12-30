// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The parser implementation using Pratt parsing for expressions.

use std::collections::{HashMap, HashSet};

use rask_ast::decl::{AnnotationDecl, AssocTypeBinding, AssocTypeDecl, BenchmarkDecl, Bound, CImportDecl, ConstDecl, Decl, DeclKind, EnumDecl, ExternDecl, Field, FieldVisibility, FnDecl, ImplDecl, ImportDecl, Param, StructDecl, TestDecl, InterfaceDecl, TypeAliasDecl, TypeParam, UnionDecl, Variant, Discriminant};
use rask_ast::expr::{binding, ArgMode, BinOp, CallArg, ClosureParam, Expr, ExprKind, MatchArm, Pattern, PatternKind, SelectArm, SelectArmKind, SpawnTarget, StringSegment, UnaryOp, WithBinding};
use rask_ast::stmt::{ForBinding, Stmt, StmtKind, TuplePat};
use rask_ast::token::{IntSuffix, StrPositions, Token, TokenKind};
use rask_ast::{NodeId, Span};
use rask_ast::ty::TypeExpr;
use rask_ast::WrittenAt;

/// Maximum number of errors to collect before stopping.
const MAX_ERRORS: usize = 20;

/// The parser for Rask source code.
pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// Track pending `>` from splitting `>>` in generics
    pending_gt: bool,
    /// Whether a `{` right after a value can belong to it — `spawn { … }`.
    /// False in a condition, where the `{` opens the body.
    allow_brace_expr: bool,
    /// Set while parsing an element of a comma list — call arguments, struct
    /// literal fields, array/tuple elements. A diverging `??`/`catch` right
    /// side there needs parens (ER45a).
    in_comma_list: bool,
    /// Set inside a `comptime for` written as an argument, whose body is
    /// `(f.name): value` entries (std.encoding/E26).
    field_entries: bool,
    /// Collected errors during parsing
    errors: Vec<ParseError>,
    /// Counter for generating unique NodeIds
    next_node_id: u32,
    /// Pending declarations from expanded grouped imports
    pending_decls: Vec<Decl>,
    /// Buffer for doc comments collected during skip_newlines
    doc_buffer: Vec<String>,
    /// File index for multi-file packages (0 for single-file).
    file_id: u16,
    /// Stub files declare `func assert(...)` and friends so the checker knows
    /// their signatures. Real source can't — the call would parse as the
    /// keyword form — so only stub parsing sets this.
    allow_keyword_fn_names: bool,
    /// Loop labels enclosing the statement being parsed. `break ident` is
    /// ambiguous on its own — a label or a value — and this is what decides it.
    loop_labels: Vec<String>,
    /// Inside `@message("…")`, where `{0}` is the variant's first payload, as
    /// it is `format`'s first argument (type.errors/ER36, std.fmt/F2).
    in_message_template: bool,
    /// Inside `format`'s template, where `{}` and `{0}` are placeholders for
    /// its arguments (std.fmt/F2).
    in_format_template: bool,
}

impl Parser {
    pub fn new(tokens: Vec<Token>) -> Self {
        Self::new_with_start_id(tokens, 0)
    }

    /// Create a parser with a custom starting NodeId.
    /// Used by multi-file parsing to ensure unique NodeIds across files.
    pub fn new_with_start_id(tokens: Vec<Token>, start_id: u32) -> Self {
        Self::new_with_file_id(tokens, start_id, 0)
    }

    /// Create a parser with a custom starting NodeId and file index.
    pub fn new_with_file_id(tokens: Vec<Token>, start_id: u32, file_id: u16) -> Self {
        Self { tokens, pos: 0, pending_gt: false, allow_brace_expr: true, in_comma_list: false, field_entries: false, errors: Vec::new(), next_node_id: start_id, pending_decls: Vec::new(), doc_buffer: Vec::new(), file_id, allow_keyword_fn_names: false, loop_labels: Vec::new(), in_message_template: false, in_format_template: false }
    }

    /// Let top-level `func` declarations use keyword names. Only stub files
    /// need this — see `allow_keyword_fn_names`.
    pub fn allow_keyword_fn_names(mut self) -> Self {
        self.allow_keyword_fn_names = true;
        self
    }

    /// Return the next available NodeId (for chaining across files).
    pub fn next_node_id(&self) -> u32 {
        self.next_node_id
    }

    fn next_id(&mut self) -> NodeId {
        let id = NodeId(self.next_node_id);
        self.next_node_id += 1;
        id
    }

    /// Create a span tagged with this parser's file_id.
    fn span(&self, start: usize, end: usize) -> Span {
        Span::with_file(start, end, self.file_id)
    }

    /// Where the token just consumed is written.
    fn prev_span(&self) -> Span {
        let t = &self.tokens[self.pos.saturating_sub(1)];
        self.span(t.span.start, t.span.end)
    }

    /// The script-mode consts some non-const declaration names, by name,
    /// plus the consts their initializers name in turn. Read from the tokens,
    /// so a const named as an array length (`[i64; N]`) counts.
    /// Script mode: the consts a declaration reads, each with who reads it.
    /// They stay module consts; the rest move into the synthetic main.
    fn consts_read_by_declarations(&self, decls: &[Decl]) -> HashMap<String, String> {
        let consts: Vec<(&str, Span)> = decls
            .iter()
            .filter_map(|d| match &d.kind {
                DeclKind::Const(c) => Some((c.name.as_str(), d.span)),
                _ => None,
            })
            .collect();
        let mut read: HashMap<&str, String> = HashMap::new();
        for d in decls.iter().filter(|d| !matches!(d.kind, DeclKind::Const(_))) {
            let reader = d.name().map_or_else(|| "a declaration".to_string(), |n| format!("`{n}`"));
            for name in self.names_in(d.span) {
                read.entry(name).or_insert_with(|| reader.clone());
            }
        }
        let mut kept: HashMap<String, String> = HashMap::new();
        loop {
            let newly: Vec<(&str, Span)> = consts
                .iter()
                .copied()
                .filter(|(n, _)| read.contains_key(n) && !kept.contains_key(*n))
                .collect();
            if newly.is_empty() {
                return kept;
            }
            for (name, span) in newly {
                kept.insert(name.to_string(), read[name].clone());
                for inner in self.names_in(span) {
                    read.entry(inner).or_insert_with(|| format!("`{name}`"));
                }
            }
        }
    }

    /// Identifier texts in the tokens within `span`.
    fn names_in(&self, span: Span) -> HashSet<&str> {
        self.tokens
            .iter()
            .filter(|t| t.span.start >= span.start && t.span.end <= span.end)
            .filter_map(|t| match &t.kind {
                TokenKind::Ident(n) => Some(n.as_str()),
                _ => None,
            })
            .collect()
    }

    /// A const kept at module level has its value before the script runs,
    /// so it can't read a variable the script binds.
    fn check_kept_consts(&mut self, decls: &[Decl], stmts: &[Stmt], kept: &HashMap<String, String>) {
        fn bound(pats: &[TuplePat], out: &mut Vec<String>) {
            for p in pats {
                match p {
                    TuplePat::Name(n) => out.push(n.clone()),
                    TuplePat::Nested(inner) => bound(inner, out),
                    TuplePat::Wildcard => {}
                }
            }
        }
        let mut script_vars = Vec::new();
        for s in stmts {
            match &s.kind {
                StmtKind::Let { name, .. } | StmtKind::Mut { name, .. } => script_vars.push(name.clone()),
                StmtKind::LetTuple { patterns, .. } | StmtKind::MutTuple { patterns, .. } => {
                    bound(patterns, &mut script_vars)
                }
                _ => {}
            }
        }
        let mut errors = Vec::new();
        for d in decls {
            let DeclKind::Const(c) = &d.kind else { continue };
            let Some(reader) = kept.get(&c.name) else { continue };
            let names = self.names_in(d.span);
            if let Some(var) = script_vars.iter().find(|v| names.contains(v.as_str())) {
                errors.push(ParseError {
                    span: d.span,
                    message: format!(
                        "const `{}` reads `{var}`, a variable the script sets, but {reader} reads `{}`",
                        c.name, c.name
                    ),
                    hint: Some(format!(
                        "pass `{var}` to {reader} as an argument, or compute `{}` without it",
                        c.name
                    )),
                    why: Some(
                        "In a file without main(), a const only the script reads runs in source \
                         order. One a function or type reads needs its value before anything runs."
                            .to_string(),
                    ),
                });
            }
        }
        self.errors.extend(errors);
    }

    /// Record error, return if should continue.
    fn record_error(&mut self, error: ParseError) -> bool {
        self.errors.push(error);
        self.errors.len() < MAX_ERRORS
    }

    /// Skip to next declaration after error.
    fn synchronize(&mut self) {
        let mut brace_depth = 0;

        while !self.at_end() {
            match self.current_kind() {
                TokenKind::LBrace => {
                    brace_depth += 1;
                    self.advance();
                }
                TokenKind::RBrace => {
                    if brace_depth > 0 {
                        brace_depth -= 1;
                        self.advance();
                        if brace_depth == 0 {
                            self.skip_newlines();
                            return;
                        }
                    } else {
                        self.advance();
                    }
                }
                TokenKind::Func | TokenKind::Struct | TokenKind::Enum |
                TokenKind::Interface | TokenKind::Extend | TokenKind::Import | TokenKind::Type |
                TokenKind::Extern | TokenKind::Public | TokenKind::Private if brace_depth == 0 => {
                    return;
                }
                _ => { self.advance(); }
            }
        }
    }

    // =========================================================================
    // Token Navigation
    // =========================================================================

    fn current(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or_else(|| self.tokens.last().unwrap())
    }

    fn current_kind(&self) -> &TokenKind {
        &self.current().kind
    }

    fn peek(&self, n: usize) -> &TokenKind {
        self.tokens.get(self.pos + n).map(|t| &t.kind).unwrap_or(&TokenKind::Eof)
    }

    fn at_end(&self) -> bool {
        matches!(self.current_kind(), TokenKind::Eof)
    }

    /// True if the token `n` ahead is the contextual identifier `word`.
    /// Conversion verbs (`truncate`, `saturate`, `float`, `convert`, `to`, `int`,
    /// `saturating`) aren't reserved keywords — they're matched positionally.
    fn peek_is_word(&self, n: usize, word: &str) -> bool {
        matches!(self.peek(n), TokenKind::Ident(s) if s == word)
    }

    fn advance(&mut self) -> &Token {
        if !self.at_end() {
            self.pos += 1;
        }
        self.tokens.get(self.pos - 1).unwrap()
    }

    fn check(&self, kind: &TokenKind) -> bool {
        std::mem::discriminant(self.current_kind()) == std::mem::discriminant(kind)
    }

    fn match_token(&mut self, kind: &TokenKind) -> bool {
        if self.check(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &TokenKind) -> Result<&Token, ParseError> {
        if self.check(kind) {
            Ok(self.advance())
        } else {
            Err(ParseError::expected(
                kind.display_name(),
                self.current_kind(),
                self.current().span,
            ))
        }
    }

    fn skip_newlines(&mut self) {
        loop {
            if self.check(&TokenKind::Newline) {
                self.advance();
            } else if let TokenKind::DocComment(text) = self.current_kind().clone() {
                self.doc_buffer.push(text);
                self.advance();
            } else {
                break;
            }
        }
    }

    fn take_doc(&mut self) -> Option<String> {
        if self.doc_buffer.is_empty() {
            None
        } else {
            let doc = self.doc_buffer.join("\n");
            self.doc_buffer.clear();
            Some(doc)
        }
    }

    fn expect_terminator(&mut self) -> Result<(), ParseError> {
        if self.check(&TokenKind::Newline) || self.check(&TokenKind::Semi) {
            self.advance();
            self.skip_newlines();
            Ok(())
        } else if self.check(&TokenKind::Eof) || self.check(&TokenKind::RBrace) {
            Ok(())
        } else {
            Err(ParseError::expected(
                "newline or ';'",
                self.current_kind(),
                self.current().span,
            ))
        }
    }

    fn expect_ident(&mut self) -> Result<String, ParseError> {
        match self.current_kind().clone() {
            TokenKind::Ident(name) => {
                self.advance();
                Ok(name)
            }
            _ => Err(ParseError::expected(
                "a name",
                self.current_kind(),
                self.current().span,
            )),
        }
    }

    fn expect_string(&mut self) -> Result<String, ParseError> {
        match self.current_kind().clone() {
            TokenKind::String(s, _) => {
                self.advance();
                Ok(s)
            }
            _ => Err(ParseError::expected(
                "a string",
                self.current_kind(),
                self.current().span,
            )),
        }
    }

    /// A string literal that is fixed text, like a test's name: braces read
    /// as in any string, and a hole is an error.
    fn expect_fixed_text(&mut self, what: &str) -> Result<String, ParseError> {
        match self.current_kind().clone() {
            TokenKind::String(s, positions) => {
                let span = self.current().span;
                self.advance();
                Ok(self.fixed_text(&s, &positions, span, what))
            }
            _ => Err(ParseError::expected("a string", self.current_kind(), self.current().span)),
        }
    }

    /// Allow keywords as field/method names.
    /// After `.` or `?.`, any keyword can be used as an identifier.
    /// Match a contextual parameter mode: the word only counts as a mode when an
    /// identifier follows it, so it stays usable as an ordinary name.
    fn match_contextual_mode(&mut self, word: &str) -> bool {
        if let TokenKind::Ident(name) = &self.current().kind {
            if name == word {
                // A mode when a parameter name follows — or another mode word,
                // since `deleting mutate s` is legal. Anything else and this is an
                // ordinary parameter called `deleting`.
                if matches!(
                    self.peek(1),
                    TokenKind::Ident(_) | TokenKind::MutateKw | TokenKind::Take
                ) {
                    self.advance();
                    return true;
                }
            }
        }
        false
    }

    fn expect_ident_or_keyword(&mut self) -> Result<String, ParseError> {
        let name = match self.current_kind() {
            TokenKind::Ident(name) => name.clone(),
            other => match other.keyword() {
                Some(kw) => kw.to_string(),
                None => return Err(ParseError::expected(
                    "a name",
                    self.current_kind(),
                    self.current().span,
                ).with_hint("Names start with a letter or '_'")),
            },
        };
        self.advance();
        Ok(name)
    }

    fn is_type_name(name: &str) -> bool {
        name.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
    }

    /// At `{ field: …`, the Rust/Go/C# way of building a struct. A labelled
    /// loop (`{ outer: loop`) is a block, not a field.
    fn looks_like_brace_struct_literal(&self) -> bool {
        self.brace_struct_literal_at(0)
    }

    /// `{ name:` at `peek(at)`, and not `{ label: loop`.
    fn brace_struct_literal_at(&self, at: usize) -> bool {
        if self.peek(at) != &TokenKind::LBrace {
            return false;
        }
        let mut i = at + 1;
        while self.peek(i) == &TokenKind::Newline {
            i += 1;
        }
        matches!(self.peek(i), TokenKind::Ident(_))
            && self.peek(i + 1) == &TokenKind::Colon
            && !matches!(self.peek(i + 2), TokenKind::Loop | TokenKind::For | TokenKind::While)
    }

    /// `Point { x: 1, y: 2 }`: recorded as one error, and read as the call
    /// `Point(x: 1, y: 2)` it means, so nothing downstream trips over it.
    fn parse_brace_struct_literal(
        &mut self,
        name: String,
        name_span: Span,
        type_args: Vec<TypeExpr>,
        start: usize,
        name_end: usize,
    ) -> Result<Expr, ParseError> {
        let open = self.advance().span;
        let args = self.parse_arg_list(false, &TokenKind::RBrace)?;
        self.expect(&TokenKind::RBrace)?;
        let end = self.tokens[self.pos - 1].span.end;

        let fields: Vec<String> = args
            .iter()
            .map(|a| match &a.name {
                Some(n) => format!("{n}: …"),
                None => "..base".to_string(),
            })
            .collect();
        let written = if type_args.is_empty() {
            name.clone()
        } else {
            let args: Vec<String> = type_args.iter().map(ToString::to_string).collect();
            format!("{name}<{}>", args.join(", "))
        };
        self.errors.push(ParseError {
            span: self.span(start, open.end),
            message: format!("a struct is built with parentheses, not braces: `{written}(…)`"),
            hint: Some(format!("write `{written}({})`", fields.join(", "))),
            why: Some(
                "Rask builds a struct like a call with named arguments, so `{` always opens a block"
                    .to_string(),
            ),
        });

        let callee_kind = if type_args.is_empty() {
            ExprKind::Ident(name)
        } else {
            ExprKind::GenericName { name, name_span, type_args }
        };
        let func = Expr { id: self.next_id(), kind: callee_kind, span: self.span(start, name_end) };
        Ok(Expr {
            id: self.next_id(),
            kind: ExprKind::Call { func: Box::new(func), args },
            span: self.span(start, end),
        })
    }

    /// Check for postfix operator after newlines (method chaining).
    fn peek_past_newlines_is_postfix(&self) -> bool {
        let mut pos = self.pos + 1;
        while pos < self.tokens.len() {
            match &self.tokens[pos].kind {
                TokenKind::Newline => pos += 1,
                TokenKind::Dot | TokenKind::QuestionDot | TokenKind::Question | TokenKind::LBracket => return true,
                _ => return false,
            }
        }
        false
    }

    /// Check for unambiguous infix operator after newlines (expression continuation).
    /// Excludes `+`, `-` (prefix ambiguity), `*` (deref ambiguity), `<`/`>` (generics
    /// ambiguity), and `..`/`..=`: a line starting with one is a `..base` spread
    /// in a value's list, or an open-start range of its own.
    fn peek_past_newlines_is_infix(&self) -> bool {
        let mut pos = self.pos + 1;
        while pos < self.tokens.len() {
            match &self.tokens[pos].kind {
                TokenKind::Newline => pos += 1,
                TokenKind::AmpAmp | TokenKind::PipePipe
                | TokenKind::EqEq | TokenKind::BangEq
                | TokenKind::LtEq | TokenKind::GtEq
                | TokenKind::QuestionQuestion | TokenKind::Catch
                | TokenKind::Pipe | TokenKind::Caret | TokenKind::Amp
                | TokenKind::LtLt | TokenKind::GtGt
                | TokenKind::Slash | TokenKind::Percent => return true,
                _ => return false,
            }
        }
        false
    }

    /// Check for `else` after newlines (if-else continuation).
    fn peek_past_newlines_is_else(&self) -> bool {
        let mut pos = self.pos + 1;
        while pos < self.tokens.len() {
            match &self.tokens[pos].kind {
                TokenKind::Newline => pos += 1,
                TokenKind::Else => return true,
                _ => return false,
            }
        }
        false
    }

    /// Check if `<` starts generic method call: `<T>(`.
    fn looks_like_generic_method_call(&self) -> bool {
        self.looks_like_generic_followed_by(&TokenKind::LParen)
    }

    /// Check if `<` starts generic type with static method: `<T>.`.
    fn looks_like_generic_type_with_static_method(&self) -> bool {
        self.looks_like_generic_followed_by(&TokenKind::Dot)
    }

    fn looks_like_generic_followed_by(&self, expected: &TokenKind) -> bool {
        self.generic_args_end().is_some_and(|pos| &self.tokens[pos].kind == expected)
    }

    /// At a `<`: the index of the token after the `>` that would close it as
    /// type arguments, or `None` when what follows can't be type arguments.
    ///
    /// Only tokens a type can contain are accepted, so `lo < hi && v > (x)`
    /// and `p.f < (1 >> 2)` stay comparisons. A `>` can't close the `<` while
    /// a paren or bracket opened after it is still open, and a `>>` that would
    /// close it with a `>` to spare (`a < b >> (1)`) is a shift.
    fn generic_args_end(&self) -> Option<usize> {
        let mut pos = self.pos + 1;
        let mut depth: i32 = 1;
        let mut paren_depth: i32 = 0;
        let mut bracket_depth: i32 = 0;

        while pos < self.tokens.len() && depth > 0 {
            let in_group = paren_depth > 0 || bracket_depth > 0;
            match &self.tokens[pos].kind {
                TokenKind::Lt => depth += 1,
                TokenKind::Gt if in_group && depth == 1 => return None,
                TokenKind::GtGt if (in_group && depth == 2) || depth == 1 => return None,
                TokenKind::Gt => depth -= 1,
                TokenKind::GtGt => depth -= 2,
                TokenKind::LParen => paren_depth += 1,
                TokenKind::RParen => {
                    paren_depth -= 1;
                    if paren_depth < 0 { return None; }
                }
                TokenKind::LBracket => bracket_depth += 1,
                TokenKind::RBracket => {
                    bracket_depth -= 1;
                    if bracket_depth < 0 { return None; }
                }
                // An array type's `;` sits inside its brackets:
                // `size_of<[u16; 3]>()`.
                TokenKind::Semi if bracket_depth > 0 => {}
                // Everything else a type can be spelled with.
                TokenKind::Ident(_)
                | TokenKind::Int(..)
                | TokenKind::Comma
                | TokenKind::Dot
                | TokenKind::Question
                | TokenKind::Or
                | TokenKind::Func
                | TokenKind::Arrow
                | TokenKind::Pipe
                | TokenKind::Colon
                | TokenKind::Star
                | TokenKind::Void
                | TokenKind::None
                | TokenKind::MutateKw
                | TokenKind::Take => {}
                _ => return None,
            }
            pos += 1;
        }

        (depth == 0 && pos < self.tokens.len()).then_some(pos)
    }

    /// Handle `>>` splitting in generic contexts.
    fn expect_gt_in_generic(&mut self) -> Result<(), ParseError> {
        if self.pending_gt {
            self.pending_gt = false;
            return Ok(());
        }

        match self.current_kind() {
            TokenKind::Gt => {
                self.advance();
                Ok(())
            }
            TokenKind::GtGt => {
                self.advance();
                self.pending_gt = true;
                Ok(())
            }
            TokenKind::GtGtEq => {
                Err(ParseError::expected(
                    "'>'",
                    self.current_kind(),
                    self.current().span,
                ))
            }
            _ => Err(ParseError::expected(
                "'>'",
                self.current_kind(),
                self.current().span,
            )),
        }
    }

    // =========================================================================
    // Top-Level Parsing
    // =========================================================================

    pub fn parse(&mut self) -> ParseResult {
        let mut decls = Vec::new();
        let mut top_level_stmts: Vec<Stmt> = Vec::new();
        self.skip_newlines();

        while !self.at_end() || !self.pending_decls.is_empty() {
            // Save position to retry as statement if declaration parse fails
            let saved_pos = self.pos;
            let saved_errors = self.errors.len();

            match self.parse_decl() {
                Ok(decl) => decls.push(decl),
                Err(decl_err) => {
                    // Reset to saved position and try parsing as a statement
                    self.pos = saved_pos;
                    self.errors.truncate(saved_errors);

                    // Declaration-only keywords can never start a statement.
                    // Use the original decl error (more specific) and synchronize.
                    // `annotation name` is contextual but just as declaration-only:
                    // without it, an error inside an annotation body was replaced by
                    // the statement retry's generic "expected newline".
                    let is_annotation_decl =
                        matches!(self.current_kind(), TokenKind::Ident(s) if s == "annotation")
                            && matches!(self.peek(1), TokenKind::At | TokenKind::Ident(_));
                    // `T implements I` starts with a plain identifier too, and its
                    // errors (a second interface after the comma) are the ones
                    // worth keeping over the statement retry's generic line.
                    let is_conformance = self.at_conformance_header() || self.at_claim_header();
                    // `comptime struct …`: a modifier in front of a
                    // declaration keyword, which a statement can't start with.
                    let modified_decl = matches!(self.current_kind(), TokenKind::Comptime | TokenKind::Unsafe)
                        && matches!(self.peek(1),
                            TokenKind::Struct | TokenKind::Enum | TokenKind::Union | TokenKind::Interface
                            | TokenKind::Extend | TokenKind::Type | TokenKind::Import | TokenKind::Export
                            | TokenKind::Test | TokenKind::Benchmark | TokenKind::Const | TokenKind::Func);
                    if is_annotation_decl || is_conformance || modified_decl || matches!(self.current_kind(),
                        TokenKind::Func | TokenKind::Struct | TokenKind::Enum |
                        TokenKind::Union | TokenKind::Interface | TokenKind::Extend | TokenKind::Type |
                        TokenKind::Import | TokenKind::Export | TokenKind::Extern |
                        TokenKind::Test | TokenKind::Benchmark |
                        TokenKind::Public | TokenKind::Private |
                        // Attributes go on declarations only.
                        TokenKind::At
                    ) {
                        if !self.record_error(decl_err) { break; }
                        self.synchronize();
                        // These keywords are in the synchronize recovery set,
                        // so synchronize stops AT them without advancing.
                        // Force progress to prevent infinite loops.
                        if self.pos == saved_pos && !self.at_end() {
                            self.advance();
                            self.synchronize();
                        }
                    // Reject rebindable bindings at top level
                    } else if matches!(self.current_kind(), TokenKind::Mut) {
                        let err = ParseError {
                            span: self.current().span,
                            message: "rebindable 'mut' bindings are not allowed at the top level".to_string(),
                            hint: Some("use 'const' for module-level constants, or move into a function".to_string()),
                            why: None,
                        };
                        if !self.record_error(err) { break; }
                        self.synchronize();
                    } else if matches!(self.current_kind(), TokenKind::Ident(ref s) if s == "pub") {
                        let err = ParseError {
                            span: self.current().span,
                            message: "unknown keyword 'pub'".to_string(),
                            hint: Some("use 'public' instead of 'pub'".to_string()),
                            why: None,
                        };
                        if !self.record_error(err) { break; }
                        self.synchronize();
                    } else if matches!(self.current_kind(), TokenKind::Ident(ref s) if s == "fn") {
                        let err = ParseError {
                            span: self.current().span,
                            message: "unknown keyword 'fn'".to_string(),
                            hint: Some("use 'func' instead of 'fn'".to_string()),
                            why: None,
                        };
                        if !self.record_error(err) { break; }
                        self.synchronize();
                    } else {
                        match self.parse_stmt() {
                            Ok(stmt) => top_level_stmts.push(stmt),
                            Err(stmt_err) => {
                                if !self.record_error(stmt_err) {
                                    break;
                                }
                                self.synchronize();
                            }
                        }
                    }
                }
            }
            self.skip_newlines();
        }

        // Script mode: when there's no explicit main(), top-level const
        // declarations become statements so everything executes in source
        // order. Without this, consts are evaluated at registration time
        // (before any statements run), which is surprising when consts
        // read from sync primitives modified by earlier statements.
        let has_main = decls.iter().any(|d| matches!(&d.kind,
            DeclKind::Fn(f) if f.name == "main" || rask_ast::attr::has(&f.attrs, "entry")));

        if !has_main && !top_level_stmts.is_empty() {
            // A const a declaration reads stays a module const: moved into
            // the synthetic main, it was a local there, and
            // `func lim() -> i64 { return LIMIT }` said `LIMIT` was undefined
            // (#2820). So does a const such a const reads.
            let kept = self.consts_read_by_declarations(&decls);
            self.check_kept_consts(&decls, &top_level_stmts, &kept);
            let mut const_stmts: Vec<Stmt> = Vec::new();
            decls.retain(|d| {
                if let DeclKind::Const(c) = &d.kind {
                    if kept.contains_key(&c.name) {
                        return true;
                    }
                    const_stmts.push(Stmt {
                        id: d.id,
                        kind: StmtKind::Let {
                            name: c.name.clone(),
                            name_span: d.span,
                            ty: c.ty.clone(),
                            init: c.init.clone(),
                        },
                        span: d.span,
                    });
                    false
                } else {
                    true
                }
            });
            top_level_stmts.extend(const_stmts);
            top_level_stmts.sort_by_key(|s| s.span.start);
        }

        // Wrap top-level statements in a synthetic main function
        if !top_level_stmts.is_empty() {
            if has_main {
                self.errors.push(ParseError {
                    span: top_level_stmts[0].span,
                    message: "top-level statements cannot coexist with an explicit main function".to_string(),
                    hint: Some("move statements into main() or remove the main function".to_string()),
                    why: None,
                });
            } else {
                let span = self.span(
                    top_level_stmts.first().map(|s| s.span.start).unwrap_or(0),
                    top_level_stmts.last().map(|s| s.span.end).unwrap_or(0),
                );
                decls.push(Decl {
                    id: self.next_id(),
                    kind: DeclKind::Fn(FnDecl {
                        id: self.next_id(),
                        name: "main".to_string(),
                        type_params: vec![],
                        params: vec![],
                        ret_ty: None,
                        body: top_level_stmts,
                        is_pub: false, is_private: false,
                        is_comptime: false,
                        is_unsafe: false,
                        abi: None,
                        attrs: vec![rask_ast::attr::Attr::synthetic("entry", None)],
                        doc: None,
                        span,
                        decl_start: span.start, header: None}),
                    span,
                });
            }
        }

        // The lexer already reported each unreadable character. A parse error
        // that lands on one is that same mistake seen again.
        let mut errors = std::mem::take(&mut self.errors);
        errors.retain(|e| {
            !self.tokens.iter().any(|t| matches!(t.kind, TokenKind::Invalid) && t.span.start == e.span.start)
        });
        ParseResult { decls, errors }
    }

    fn parse_decl(&mut self) -> Result<Decl, ParseError> {
        // FIFO. `pop()` handed them back last-first, so an `extern "C" { … }`
        // block's five functions came out of the parser in reverse — harmless to
        // the compiler, and `rask fmt` reprinted them in that order, reordering
        // declarations in the source it was asked to tidy (#805).
        if !self.pending_decls.is_empty() {
            return Ok(self.pending_decls.remove(0));
        }

        let start = self.current().span.start;
        // An `extern` block flattens into one declaration per member, each with its
        // own span; the first keeps the `extern "C"` keywords, so its span is the
        // declaration's start through its own end rather than the whole block's.
        let mut extern_first_span: Option<Span> = None;

        let mut attrs = Vec::new();
        while self.check(&TokenKind::At) {
            attrs.push(self.parse_attribute()?);
            self.skip_newlines();
        }

        let is_pub = self.match_token(&TokenKind::Public);
        let is_comptime = self.match_token(&TokenKind::Comptime);
        let is_unsafe = if !is_comptime { self.match_token(&TokenKind::Unsafe) } else { false };

        let doc = self.take_doc();

        // Contextual modifier: `duck interface` (G1 shape-matched). A plain
        // identifier followed by the real keyword, so no lexer keyword is needed.
        let is_duck = matches!(self.current_kind(), TokenKind::Ident(s) if s == "duck")
            && matches!(self.peek(1), TokenKind::Interface);
        if is_duck {
            self.advance();
        }

        // Contextual: `annotation @name { ... }` (type.annotations/AN1). Plain
        // identifier followed by the sigiled name, so no lexer keyword. The
        // name keeps its `@` — you declare exactly what you attach. A bare
        // Ident is matched too so the old spelling gets a pointed error
        // instead of the generic declaration one.
        if matches!(self.current_kind(), TokenKind::Ident(s) if s == "annotation")
            && matches!(self.peek(1), TokenKind::At | TokenKind::Ident(_))
        {
            if is_comptime || is_unsafe || !attrs.is_empty() {
                return Err(ParseError {
                    span: self.current().span,
                    message: "annotation declarations cannot have modifiers".to_string(),
                    hint: Some("remove 'comptime', 'unsafe', or attributes".to_string()),
                    why: None,
                });
            }
            let kind = self.parse_annotation_decl(is_pub, doc)?;
            let end = self.tokens.get(self.pos.saturating_sub(1)).map(|t| t.span.end).unwrap_or(start);
            return Ok(Decl { id: self.next_id(), kind, span: self.span(start, end) });
        }

        // Contextual: `claim name(params) { body }` (type.claims/CL1). A claim
        // is a function the build calls with generated inputs, so it parses into
        // one, marked; only a claims source may hold it (CL2).
        if self.at_claim_header() {
            if is_pub || is_comptime || is_unsafe {
                return Err(ParseError {
                    span: self.current().span,
                    message: "a claim can't be `public`, `comptime` or `unsafe`".to_string(),
                    hint: Some("write `claim name(inputs) { … }` on its own".to_string()),
                    why: Some("nothing calls a claim but the build, which runs it on generated inputs".to_string()),
                });
            }
            let mut kind = self.parse_claim_decl(attrs, doc)?;
            if let DeclKind::Fn(f) = &mut kind {
                f.decl_start = start;
            }
            let end = self.tokens.get(self.pos.saturating_sub(1)).map(|t| t.span.end).unwrap_or(start);
            return Ok(Decl { id: self.next_id(), kind, span: self.span(start, end) });
        }

        // Detect common Rust keywords
        if let TokenKind::Ident(s) = self.current_kind() {
            if s == "pub" {
                return Err(ParseError {
                    span: self.current().span,
                    message: "unknown keyword 'pub'".to_string(),
                    hint: Some("use 'public' instead of 'pub'".to_string()),
                    why: None,
                });
            } else if s == "fn" {
                return Err(ParseError {
                    span: self.current().span,
                    message: "unknown keyword 'fn'".to_string(),
                    hint: Some("use 'func' instead of 'fn'".to_string()),
                    why: None,
                });
            }
        }

        let is_conformance = self.at_conformance_header();
        // Each declaration takes only the modifiers it reads. The rest were
        // parsed and dropped: `comptime struct`, `unsafe enum`, `public
        // import`, `@resource type alias` all compiled and meant nothing.
        let what = if is_conformance {
            Some(("a conformance", false, true, false))
        } else {
            match self.current_kind() {
                // (what, takes `public`, takes `unsafe`, takes attributes)
                TokenKind::Struct => Some(("a struct", true, false, true)),
                TokenKind::Enum => Some(("an enum", true, false, true)),
                TokenKind::Union => Some(("a union", true, false, true)),
                TokenKind::Interface => Some(("an interface", true, true, true)),
                TokenKind::Extend => Some(("an extend block", true, true, false)),
                TokenKind::Import => Some(("an import", false, false, false)),
                TokenKind::Export => Some(("an export", false, false, false)),
                TokenKind::Const => Some(("a const", true, false, true)),
                TokenKind::Type => Some(("a type declaration", true, false, false)),
                TokenKind::Test => Some(("a test", false, false, true)),
                TokenKind::Benchmark => Some(("a benchmark", false, false, true)),
                _ => None,
            }
        };
        if let Some((what, takes_pub, takes_unsafe, takes_attrs)) = what {
            // `comptime test` is a test that runs at compile time; nothing
            // else here takes `comptime`.
            let comptime_ok = what == "a test";
            let bad = if is_pub && !takes_pub && !(is_conformance) {
                Some("public")
            } else if is_comptime && !comptime_ok {
                Some("comptime")
            } else if is_unsafe && !takes_unsafe {
                Some("unsafe")
            } else if !attrs.is_empty() && !takes_attrs {
                Some("an attribute")
            } else {
                None
            };
            if let Some(modifier) = bad {
                let hint = if what == "an import" && modifier == "public" {
                    "to re-export a name, write `export` on its own line".to_string()
                } else {
                    format!("remove `{}`", if modifier == "an attribute" { "@…" } else { modifier })
                };
                return Err(ParseError {
                    span: self.current().span,
                    message: format!("{} doesn't apply to {}", if modifier == "an attribute" { modifier.to_string() } else { format!("`{modifier}`") }, what),
                    hint: Some(hint),
                    why: Some("a modifier the declaration doesn't read would be dropped without a word".to_string()),
                });
            }
        }
        let kind = if is_conformance {
            self.parse_conformance_decl(is_pub, is_unsafe, doc)?
        } else { match self.current_kind() {
            TokenKind::Func => {
                self.reject_keyword_fn_name()?;
                self.parse_fn_decl(is_pub, false, is_comptime, is_unsafe, attrs, doc)?
            }
            TokenKind::Struct => self.parse_struct_decl(is_pub, attrs, doc)?,
            TokenKind::Enum => self.parse_enum_decl(is_pub, attrs, doc)?,
            TokenKind::Union => self.parse_union_decl(is_pub, attrs, doc)?,
            TokenKind::Interface => self.parse_interface_decl(is_pub, is_unsafe, is_duck, attrs, doc)?,
            TokenKind::Extend => self.parse_extend_decl(is_pub, is_unsafe, doc)?,
            TokenKind::Import => self.parse_import_decl()?,
            TokenKind::Export => self.parse_export_decl()?,
            TokenKind::Const => self.parse_const_decl(is_pub, attrs, doc)?,
            TokenKind::Type => self.parse_type_alias_decl(is_pub)?,
            TokenKind::Test => self.parse_test_decl(is_comptime, attrs)?,
            TokenKind::Benchmark => self.parse_benchmark_decl(attrs)?,
            TokenKind::Extern => {
                let mut members = self.parse_extern_decls(attrs, doc)?;
                let (first, first_span) = members.remove(0);
                let pending: Vec<Decl> = members.into_iter().map(|(kind, span)| {
                    let id = self.next_id();
                    Decl { id, kind, span }
                }).collect();
                self.pending_decls.extend(pending);
                // In the single form the first member carries the `extern "C"`
                // keywords with it, so its span starts where the declaration did.
                //
                // Not in the block form. There the members each keep the span of
                // their own `func`, and the block's own start lives on
                // `ExternDecl.block_start` — which is what the formatter reads to
                // put the braces back. Stretching the first member's span over the
                // `extern "C" {` swallowed any comment written on the first line
                // inside the braces, so it came out attached to the second member
                // instead (#805).
                let from_block =
                    matches!(&first, DeclKind::Extern(e) if e.block_start.is_some());
                if !from_block {
                    extern_first_span = Some(self.span(start, first_span.end));
                } else {
                    extern_first_span = Some(first_span);
                }
                first
            }
            _ => {
                return Err(ParseError::expected(
                    "declaration (func, struct, enum, union, interface, extend, `T implements I`, import, export, const, type, test, benchmark, extern)",
                    self.current_kind(),
                    self.current().span,
                ));
            }
        } };

        let mut kind = kind;
        if let DeclKind::Fn(f) = &mut kind {
            f.decl_start = start;
        }
        if let Some(span) = extern_first_span {
            return Ok(Decl { id: self.next_id(), kind, span });
        }
        let end = self.tokens.get(self.pos.saturating_sub(1)).map(|t| t.span.end).unwrap_or(start);
        Ok(Decl { id: self.next_id(), kind, span: self.span(start, end) })
    }

    /// `@name`, `@a.b`, `@name(args)`. Each argument is split here into its
    /// label, if it has one, and the text of its value, so nothing after the
    /// parser re-splits attribute text.
    fn parse_attribute(&mut self) -> Result<rask_ast::attr::Attr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::At)?;
        // Use expect_ident_or_keyword so @test, @benchmark etc. work
        let mut path = vec![self.expect_ident_or_keyword()?];
        // `@liba.validate`: a user annotation named through its package
        // (type.annotations/AN5).
        while self.check(&TokenKind::Dot) && matches!(self.peek(1), TokenKind::Ident(_))
        {
            self.advance();
            path.push(self.expect_ident()?);
        }

        // `@allow(idiom/duck-interface)`: lint and warning names, not
        // expressions.
        let rule_names = path.len() == 1
            && rask_ast::attr::compiler_attr(&path[0]) == Some(rask_ast::attr::ArgForm::RuleNames);
        let mut args = None;
        if self.match_token(&TokenKind::LParen) {
            let mut list = Vec::new();
            self.skip_newlines();
            loop {
                if self.check(&TokenKind::RParen) || self.at_end() {
                    break;
                }
                let label = match (self.current_kind(), self.peek(1)) {
                    (TokenKind::Ident(name), TokenKind::Colon) => {
                        let name = name.clone();
                        self.advance();
                        self.advance();
                        Some(name)
                    }
                    _ => None,
                };
                let value = if rule_names {
                    rask_ast::attr::AttrValue::RuleName(self.rule_name_text())
                } else {
                    let outer = self.in_message_template;
                    self.in_message_template = path.len() == 1 && path[0] == "message";
                    let expr = self.parse_expr();
                    self.in_message_template = outer;
                    rask_ast::attr::AttrValue::Expr(expr?)
                };
                if label.is_none() && self.check(&TokenKind::Eq) {
                    if let Some(name) = value.ident() {
                        return Err(ParseError {
                            span: self.current().span,
                            message: format!("attribute argument `{name}` is labelled with `=`"),
                            hint: Some(format!("write `{name}: value`")),
                            why: Some("attribute arguments read like struct literal fields: `label: value`".to_string()),
                        });
                    }
                }
                list.push(rask_ast::attr::AttrArg { label, value });
                if !self.list_continues(&TokenKind::RParen)? {
                    break;
                }
            }
            self.skip_newlines();
            self.expect(&TokenKind::RParen)?;
            args = Some(list);
        }

        let end = self.tokens.get(self.pos.saturating_sub(1)).map(|t| t.span.end).unwrap_or(start);
        Ok(rask_ast::attr::Attr { path, args, span: self.span(start, end), declared: None })
    }

    /// `name:` at the current token, as a label: a field or argument name,
    /// which may be a word the language also uses (`check:`, `type:`).
    fn take_label(&mut self) -> Option<(String, Span)> {
        if self.peek(1) != &TokenKind::Colon {
            return None;
        }
        let name = match self.current_kind() {
            TokenKind::Ident(n) => n.clone(),
            other => other.keyword()?.to_string(),
        };
        self.advance();
        let at = self.prev_span();
        self.advance();
        Some((name, at))
    }

    /// After one item of a `( )` or `[ ]` list: is there another? A comma
    /// separates items, and so does a newline — the statement rule, applied to
    /// lists (SYNTAX.md, "Continuation"). A line that continues an item starts
    /// with a continuation token, which the item's own expression already took.
    /// After a member of a struct or enum body: a comma, a line break, or
    /// the closing brace. `struct Pt { x: i32 y: i32 }` read as two fields
    /// with nothing between them, unlike a body's statements, which already
    /// refuse that.
    fn end_member(&mut self, what: &str) -> Result<(), ParseError> {
        let separated = self.match_token(&TokenKind::Comma)
            || self.check(&TokenKind::Newline)
            || self.check(&TokenKind::RBrace)
            || self.at_end();
        if !separated {
            return Err(ParseError {
                span: self.current().span,
                message: format!("expected `,` or a new line after this {what}"),
                hint: Some(format!("put each {what} on its own line, or separate them with commas")),
                why: Some("a newline or a comma ends a member; two side by side read as one".to_string()),
            });
        }
        self.skip_newlines();
        Ok(())
    }

    fn list_continues(&mut self, close: &TokenKind) -> Result<bool, ParseError> {
        if self.match_token(&TokenKind::Comma) {
            self.skip_newlines();
            return Ok(!self.check(close) && !self.at_end());
        }
        if !self.check(&TokenKind::Newline) {
            return Ok(false);
        }
        self.skip_newlines();
        if self.check(close) || self.at_end() {
            return Ok(false);
        }
        // `-x` and `*p` are values on their own, so a line starting with one
        // reads as a new item. Nobody means `a` and `-b` that way by accident
        // often, but when they do the call silently takes an extra argument.
        if let TokenKind::Minus | TokenKind::Star = self.current_kind() {
            let op = if self.check(&TokenKind::Minus) { "-" } else { "*" };
            // Recorded, and read on as the new item it looks like, so one
            // misplaced operator is one error.
            self.errors.push(ParseError {
                span: self.current().span,
                message: format!("a list item starts with `{op}` on a new line"),
                hint: Some(format!(
                    "to continue the line above, end that line with `{op}`; for a new item, put a comma before it"
                )),
                why: Some(format!(
                    "a newline separates items, and `{op}` also starts a value of its own"
                )),
            });
        }
        Ok(true)
    }

    /// A rule name inside `@allow(…)`, as source text, up to the comma or
    /// closing parenthesis that ends it: `idiom/duck-interface` is five
    /// tokens and one name.
    fn rule_name_text(&mut self) -> String {
        let mut text = String::new();
        while !self.at_end() {
            match self.current_kind() {
                TokenKind::Comma | TokenKind::RParen | TokenKind::Newline => break,
                TokenKind::Ident(s) => text.push_str(s),
                // `display_name` is how a diagnostic quotes the token, so a
                // keyword or operator comes back quoted: `'as'`, `'/'`.
                k => text.push_str(k.display_name().trim_matches('\'')),
            }
            self.advance();
        }
        text
    }

    // =========================================================================
    // Declaration Parsing
    // =========================================================================


    /// A method's own type parameters stay in `type_params`; they don't belong
    /// in its name. `parse_fn_decl` folds them into the name for display, which
    /// is what a free function wants — but a method is looked up by the name the
    /// call site writes, and `w.tag(7)` writes `tag`, not `tag<E>`.
    /// `start` is where the member's text begins, attributes and modifiers
    /// included.
    fn as_method(mut fn_decl: FnDecl, start: usize) -> FnDecl {
        fn_decl.decl_start = start;
        if let Some(base) = fn_decl.name.split('<').next() {
            if base.len() != fn_decl.name.len() {
                fn_decl.name = base.to_string();
            }
        }
        fn_decl
    }

    /// A free function named with a keyword can be declared but never called
    /// (#500). Say so at the declaration, where the name is, instead of leaving
    /// a type error pointing at some argument. Methods are exempt: `x.check()`
    /// is unambiguous, and that's how `Option.or` is spelled.
    ///
    /// There are two ways it goes wrong and the reason has to match, or the
    /// message claims something that isn't true. `check(r)` parses as the
    /// check-expression — the call is read as something else. `func struct()`
    /// doesn't get that far: `struct` opens a declaration, so the name is never
    /// read as a name at all.
    fn reject_keyword_fn_name(&mut self) -> Result<(), ParseError> {
        if self.allow_keyword_fn_names {
            return Ok(());
        }
        let name_tok = &self.tokens[(self.pos + 1).min(self.tokens.len() - 1)];
        let keyword = match &name_tok.kind {
            TokenKind::Ident(_) => return Ok(()),
            other => other.keyword(),
        };
        let Some(keyword) = keyword else { return Ok(()) };
        let (why, hint) = if starts_an_expression(&name_tok.kind) {
            (
                format!(
                    "`{0}(…)` at a call site parses as the `{0}` expression, so this function could never be called",
                    keyword
                ),
                format!("pick another name, or make it a method so the call reads `x.{}()`", keyword),
            )
        } else {
            (
                format!(
                    "`{0}` only ever starts a declaration, so the parser never reads it as a name",
                    keyword
                ),
                "pick another name".to_string(),
            )
        };
        Err(ParseError {
            span: name_tok.span,
            message: format!("`{}` is a keyword, so it can't name a function", keyword),
            hint: Some(hint),
            why: None,
        }
        .with_why(why))
    }

    fn parse_fn_decl(&mut self, is_pub: bool, is_private: bool, is_comptime: bool, is_unsafe: bool, attrs: Vec<rask_ast::attr::Attr>, doc: Option<String>) -> Result<DeclKind, ParseError> {
        let fn_start = self.current().span.start;
        self.expect(&TokenKind::Func)?;
        // Allow keywords as function names (e.g., `or` for Option.or)
        let name_at = self.current().span;
        let name = self.expect_ident_or_keyword()?;

        let mut type_params = if self.match_token(&TokenKind::Lt) {
            let params = self.parse_type_params(ParamOwner::Function)?;
            params
        } else {
            vec![]
        };

        self.expect(&TokenKind::LParen)?;
        let params = self.parse_params()?;
        self.skip_newlines();
        self.expect(&TokenKind::RParen)?;
        let params_end = self.tokens[self.pos.saturating_sub(1)].span.end;
        let written_type_params = type_params.len();

        self.reject_signature_using()?;

        let mut ret_at = None;
        let ret_ty = if self.match_token(&TokenKind::Arrow) {
            let start = self.current().span.start;
            let ty = self.parse_type_name()?;
            ret_at = Some(self.span(start, self.tokens[self.pos.saturating_sub(1)].span.end));
            Some(ty)
        } else {
            // Elided return type: `func foo()` means returns void.
            // `or E` must attach to an explicit return type — a bare `or` here
            // would mean "void or E", which the spec forbids (type.errors, SYNTAX.md).
            if self.check(&TokenKind::Or) {
                let or_span = self.current().span;
                return Err(ParseError {
                    span: or_span,
                    message: "`or` must follow an explicit return type".to_string(),
                    hint: Some("write `-> void or E` (or pick the concrete success type)".to_string()),
                    why: None,
                });
            }
            None
        };

        // `@noreturn` says what the function produces: nothing, ever. It is
        // the result type, so writing another one beside it contradicts it.
        let ret_ty = if attrs.iter().any(|a| a.is("noreturn")) {
            if let Some(written) = &ret_ty {
                return Err(ParseError {
                    span: self.current().span,
                    message: format!("a `@noreturn` function doesn't return `{}`, or anything", written.source()),
                    hint: Some("drop the `-> …`: the function never comes back".to_string()),
                    why: None,
                });
            }
            Some(rask_ast::ty::TypeExpr::NoReturn)
        } else {
            ret_ty
        };

        self.reject_signature_using()?;

        // `where` closes the signature (after return type + using clauses).
        self.parse_where_clause(&mut type_params)?;

        let body = if self.check(&TokenKind::LBrace) {
            self.parse_block_body()?
        } else if self.check(&TokenKind::Newline) {
            self.skip_newlines();
            if self.check(&TokenKind::LBrace) {
                self.parse_block_body()?
            } else {
                Vec::new()
            }
        } else if self.check(&TokenKind::Semi) {
            self.advance();
            self.skip_newlines();
            Vec::new()
        } else if self.check(&TokenKind::Eof) || self.check(&TokenKind::RBrace) {
            Vec::new()
        } else {
            return Err(ParseError::expected(
                "'{' or newline",
                self.current_kind(),
                self.current().span,
            ));
        };

        let fn_end = self.tokens[self.pos.saturating_sub(1)].span.end;
        let fn_span = self.span(fn_start, fn_end);
        Ok(DeclKind::Fn(FnDecl { id: self.next_id(), name, type_params, params, ret_ty, body, is_pub, is_private, is_comptime, is_unsafe, abi: None, attrs, doc, span: fn_span, decl_start: fn_start, header: Some(rask_ast::decl::FnHeader { name: name_at, params_end, ret: ret_at, type_params: written_type_params })}))
    }

    /// `using` on a signature is gone. It only ever declared a pool context, and
    /// pools went with it (rask-lang/rask#908), so a signature has no ambient
    /// dependency to declare any more. The block form — `using Multitasking { … }`
    /// — is a different thing and still parses, one statement at a time.
    fn reject_signature_using(&mut self) -> Result<(), ParseError> {
        // Peek past newlines so `func f()\n    using X` is caught too, and put
        // the position back when it isn't a `using`.
        let saved = self.pos;
        if self.check(&TokenKind::Newline) {
            self.skip_newlines();
        }
        if !self.check(&TokenKind::Using) {
            self.pos = saved;
            return Ok(());
        }
        let span = self.current().span;
        Err(ParseError {
            span,
            message: "`using` is not a signature clause".to_string(),
            hint: Some(
                "pass what the function needs as a parameter, or open a block: \
                 `using Multitasking { … }`"
                    .to_string(),
            ),
            why: Some(
                "a signature `using` clause declared a `Pool<T>` the compiler threaded \
                 in as a hidden parameter. Pools are gone, and with them the one thing \
                 the clause named — a `Rack<T>` needs no context, because a `Link<T>` \
                 is the node rather than a ticket to look one up"
                    .to_string(),
            ),
        })
    }

    fn parse_params(&mut self) -> Result<Vec<Param>, ParseError> {
        let (params, variadic) = self.parse_params_or_variadic()?;
        if let Some(span) = variadic {
            return Err(ParseError {
                span,
                message: "only an `extern \"C\"` declaration can take `...`".to_string(),
                hint: Some("a Rask function takes a `Vec` for any number of arguments".to_string()),
                why: None,
            });
        }
        Ok(params)
    }

    /// The parameters, and where a trailing `...` was written, if one was.
    fn parse_params_or_variadic(&mut self) -> Result<(Vec<Param>, Option<Span>), ParseError> {
        let mut params = Vec::new();

        self.skip_newlines();
        if self.check(&TokenKind::RParen) {
            return Ok((params, None));
        }

        loop {
            // `...`, which lexes as `..` then `.`: a C variadic tail.
            if self.check(&TokenKind::DotDot) && matches!(self.peek(1), TokenKind::Dot) {
                let start = self.current().span.start;
                self.advance();
                let end = self.current().span.end;
                self.advance();
                self.skip_newlines();
                return Ok((params, Some(self.span(start, end))));
            }
            let is_take = self.match_token(&TokenKind::Take);
            let is_mutate = if !is_take { self.match_token(&TokenKind::MutateKw) } else { false };
            // `deleting` is contextual: only a mode when another identifier
            // follows it, so `deleting: i32` and a parameter actually named
            // `deleting` both keep working. Composes with `mutate` in either
            // order — they answer different questions and neither implies the
            // other (analysis.fourth-option).
            // Either order parses. `deleting` implies `mutate`, so writing both is
            // redundant rather than different — `deleting s` is the idiom.
            let mut is_deleting = self.match_contextual_mode("deleting");
            let is_mutate = is_mutate || (is_deleting && self.match_token(&TokenKind::MutateKw));
            if !is_deleting && !is_take {
                is_deleting = self.match_contextual_mode("deleting");
            }
            // `deleting` implies `mutate`: you cannot delete a node without
            // mutating the store it lives in. So the call site marks `mutate` as
            // it already does, and the extra word appears only on the
            // declaration — deletion is backstopped by the use-after-delete
            // error, mutation isn't, which is the rule E0373 already applies.
            let is_mutate = is_mutate || is_deleting;
            let name_span = self.current().span;
            let name = self.expect_ident_or_keyword()?;

            let ty = if self.match_token(&TokenKind::Colon) {
                Some(self.parse_type_name()?)
            } else if name == "self" {
                Some(TypeExpr::named("Self"))
            } else {
                // GC1: Allow omitting parameter type — inferred from body
                None
            };

            let default = if self.match_token(&TokenKind::Eq) {
                Some(self.parse_expr()?)
            } else {
                None
            };

            params.push(Param { name, name_span, ty, is_take, is_mutate, is_deleting, default });

            if !self.list_continues(&TokenKind::RParen)? {
                break;
            }
        }

        // Validate: optional params (with defaults) must come after all required params
        let mut saw_default = false;
        for param in &params {
            if param.name == "self" { continue; }
            if param.default.is_some() {
                saw_default = true;
            } else if saw_default {
                return Err(ParseError::expected(
                    "default value",
                    &TokenKind::Eq,
                    param.name_span,
                ).with_hint(
                    "Required parameters must come before optional ones. Add a default value with `= expr`"
                ));
            }
        }

        Ok((params, None))
    }

    /// Parse one parameter inside a function type: `T`, `name: T`, or `mutate name: T`.
    /// In type position, names and modifiers are noise — only the type part is kept.
    /// One parameter of a function type: `T`, `mutate T`, `take T`, with an
    /// optional `name:` before the type (names are noise in type position).
    fn parse_func_type_param(&mut self) -> Result<rask_ast::ty::FuncParam, ParseError> {
        use rask_ast::ty::ParamMode;
        let mode = if self.match_token(&TokenKind::Take) {
            ParamMode::Take
        } else if self.match_token(&TokenKind::MutateKw) {
            ParamMode::Mutate
        } else {
            ParamMode::Borrow
        };

        if let TokenKind::Ident(_) = self.current_kind() {
            if matches!(self.peek(1), TokenKind::Colon) {
                self.advance(); // name
                self.advance(); // :
            }
        }

        Ok(rask_ast::ty::FuncParam { mode, ty: self.parse_type_name()? })
    }

    /// The whole token stream as one type, or `None`.
    pub fn parse_whole_type(&mut self) -> Option<TypeExpr> {
        let ty = self.parse_type_name().ok()?;
        self.skip_newlines();
        self.at_end().then_some(ty)
    }

    /// `{N}` in a variant's `@message` names payload N, so it needs a payload
    /// there: the variant is positional, and has more than N of them. A named
    /// variant's message names its payloads instead (type.errors/ER36).
    fn check_positional_holes(&mut self, attrs: &[rask_ast::attr::Attr], variant: &str, fields: &[Field]) {
        let Some(template) = rask_ast::attr::find(attrs, "message").and_then(|a| a.positional()).and_then(|v| v.expr())
        else {
            return;
        };
        let ExprKind::StringInterp(segments) = &template.kind else { return };
        let named = fields.first().is_some_and(|f| !rask_ast::decl::is_positional_field_name(&f.name));
        for seg in segments {
            let StringSegment::Expr(hole, _) = seg else { continue };
            let ExprKind::Ident(name) = &hole.kind else { continue };
            if !rask_ast::decl::is_positional_field_name(name) {
                continue;
            }
            let index: usize = name[1..].parse().unwrap_or(usize::MAX);
            let written = format!("{{{}}}", index);
            if named {
                let names: Vec<String> = fields.iter().map(|f| format!("{{{}}}", f.name)).collect();
                self.errors.push(ParseError {
                    span: hole.span,
                    message: format!("`{}` in the message of `{}`, which names its payloads", written, variant),
                    hint: Some(format!("name the payload: {}", names.join(", "))),
                    why: Some("`{0}` is a positional variant's first payload; a named variant's are reached by name [type.errors/ER36]".to_string()),
                });
            } else if index >= fields.len() {
                let what = match fields.len() {
                    0 => "no payload".to_string(),
                    1 => "one payload, `{0}`".to_string(),
                    n => format!("{} payloads, `{{0}}` to `{{{}}}`", n, n - 1),
                };
                self.errors.push(ParseError {
                    span: hole.span,
                    message: format!("`{}` in the message of `{}`, which has {}", written, variant, what),
                    hint: None,
                    why: Some("`{N}` is payload N, counted from 0, as it is `format`'s argument N [type.errors/ER36]".to_string()),
                });
            }
        }
    }

    /// A type and the source it was written in.
    fn parse_type_spanned(&mut self) -> Result<(TypeExpr, Span), ParseError> {
        let start = self.current().span.start;
        let ty = self.parse_type_name()?;
        let end = self.tokens[self.pos - 1].span.end;
        Ok((ty, self.span(start, end)))
    }

    fn parse_type_name(&mut self) -> Result<TypeExpr, ParseError> {
        let base = self.parse_base_type()?;

        // After a split `>>` the `or` belongs to the enclosing type:
        // `Vec<Vec<i64>> or E` is a Vec or an E, not a Vec of results.
        if !self.pending_gt && self.check(&TokenKind::Or) {
            self.advance();
            let error_ty = self.parse_error_type()?;
            return Ok(TypeExpr::Result { ok: Box::new(base), err: Box::new(error_ty) });
        }

        Ok(base)
    }

    /// Parse an error type, which may be a union: `E` or `(E1 | E2 | E3)` or `E1 | E2`.
    fn parse_error_type(&mut self) -> Result<TypeExpr, ParseError> {
        // Check for parenthesized union: (E1 | E2)
        if self.check(&TokenKind::LParen) {
            self.advance();
            let mut types = vec![self.parse_base_type()?];
            while self.match_token(&TokenKind::Pipe) {
                types.push(self.parse_base_type()?);
            }
            self.expect(&TokenKind::RParen)?;
            if types.len() == 1 {
                return Ok(types.into_iter().next().unwrap());
            }
            return Ok(TypeExpr::Union(types));
        }

        // Single error type, possibly followed by | for bare union
        let first = self.parse_base_type()?;
        if self.check(&TokenKind::Pipe) {
            let mut types = vec![first];
            while self.match_token(&TokenKind::Pipe) {
                types.push(self.parse_base_type()?);
            }
            return Ok(TypeExpr::Union(types));
        }
        Ok(first)
    }

    fn parse_base_type(&mut self) -> Result<TypeExpr, ParseError> {
        // Reference types are not yet implemented
        if self.check(&TokenKind::Amp) {
            let span = self.current().span;
            return Err(ParseError::not_implemented(
                "reference types",
                "remove the '&' - Rask currently uses owned values",
                span,
            ));
        }

        // `*T`. A `?` written after it belongs to the pointer: `*u8?` is a
        // pointer that may be absent, the one C hands back (mem.unsafe/PT6).
        // A pointer to an optional is written `*(u8?)`. `or` binds outside
        // the pointer too: `*u8 or E` is a result holding a pointer.
        if self.check(&TokenKind::Star) {
            self.advance();
            let mut absent = 0;
            let pointee = if self.match_token(&TokenKind::LParen) {
                // `*(T?)?`: the group ends at its `)`, and a `?` after that is
                // the pointer's like any other. Parsing the group as a whole
                // type let it take that `?` too, so `*(*u8?)?`, C's `char **`,
                // was a never-null pointer to a doubly optional one.
                let mut parts = vec![self.parse_type_name()?];
                while self.match_token(&TokenKind::Comma) {
                    if self.check(&TokenKind::RParen) {
                        break;
                    }
                    parts.push(self.parse_type_name()?);
                }
                self.expect(&TokenKind::RParen)?;
                if parts.len() == 1 { parts.pop().expect("one part") } else { TypeExpr::Tuple(parts) }
            } else {
                let mut bare = self.parse_base_type()?;
                while let TypeExpr::Optional(inner) = bare {
                    bare = *inner;
                    absent += 1;
                }
                bare
            };
            // `void` takes no suffix of its own, so `*void?`'s `?` is still
            // waiting here, and so is the `?` after a group.
            while self.match_token(&TokenKind::Question) {
                absent += 1;
            }
            let mut ty = TypeExpr::RawPtr(Box::new(pointee));
            for _ in 0..absent {
                ty = TypeExpr::Optional(Box::new(ty));
            }
            return Ok(ty);
        }

        if self.check(&TokenKind::LParen) {
            let lparen_span = self.current().span;
            self.advance();
            if self.check(&TokenKind::RParen) {
                // type.primitives/P6: () is no longer the unit type — use `void`.
                let rparen_span = self.current().span;
                let span = Span::with_file(lparen_span.start, rparen_span.end, lparen_span.file_id);
                return Err(ParseError {
                    span,
                    message: "`()` is not a type".to_string(),
                    hint: Some("use `void` for the zero-sized type".to_string()),
                    why: None,
                });
            }
            let first_ty = self.parse_type_name()?;
            if self.match_token(&TokenKind::Comma) {
                // Tuple type: (T, U, ...) — arity >= 2 (type.tuples/TU1)
                let mut types = vec![first_ty];
                while !self.check(&TokenKind::RParen) && !self.at_end() {
                    types.push(self.parse_type_name()?);
                    if !self.match_token(&TokenKind::Comma) { break; }
                }
                let rparen_span = self.current().span;
                self.expect(&TokenKind::RParen)?;
                if types.len() == 1 {
                    // type.tuples/TU3: 1-tuples are not a thing
                    let span = Span::with_file(lparen_span.start, rparen_span.end, lparen_span.file_id);
                    return Err(ParseError {
                        span,
                        message: "1-tuples are not supported".to_string(),
                        hint: Some(format!("tuples have arity >= 2; use `{}` directly", types[0])),
                        why: None,
                    });
                }
                return Ok(self.parse_optional_suffix(TypeExpr::Tuple(types)));
            }
            // Parenthesized type: (T) — not a tuple
            self.expect(&TokenKind::RParen)?;
            return Ok(self.parse_optional_suffix(first_ty));
        }

        // `void` keyword: zero-sized unit type (type.primitives/P6)
        if self.check(&TokenKind::Void) {
            self.advance();
            return Ok(TypeExpr::Unit);
        }

        // `none` keyword: zero-sized absent-sentinel type (type.primitives/P7).
        // Allowed in type position only; the same token is also the absent
        // literal in expression position.
        if self.check(&TokenKind::None) {
            self.advance();
            return Ok(TypeExpr::NoneType);
        }

        if self.check(&TokenKind::LBracket) {
            let lbracket_span = self.current().span;
            self.advance();

            // `[]T` used to mean a borrowed run of elements. There is no slice
            // type: a run of elements is a `Vec<T>`, part of one is a sequence
            // over it, and only a string slices to another string.
            if self.check(&TokenKind::RBracket) {
                let rbracket_span = self.current().span;
                self.advance();
                let elem_ty = self.parse_type_name()?;
                let end = self.tokens[self.pos - 1].span.end;
                let _ = rbracket_span;
                return Err(ParseError {
                    span: Span::with_file(lbracket_span.start, end, lbracket_span.file_id),
                    message: format!("`[]{}` is not a type", elem_ty),
                    hint: Some(format!("write `Vec<{}>`", elem_ty)),
                    why: Some(
                        "there is no slice type — a run of elements is a `Vec<T>`, and part of \
                         one is `v.skip(a).take(n)`"
                            .to_string(),
                    ),
                });
            }

            // [N]T — fixed-count type (used by @binary byte arrays)
            if let TokenKind::Int(n, _) = self.current_kind().clone() {
                if matches!(self.peek(1), TokenKind::RBracket) {
                    let count = n;
                    self.advance(); // consume N
                    self.advance(); // consume ]
                    let elem_ty = self.parse_base_type()?;
                    return Ok(TypeExpr::FixedCount { count: count.to_string(), elem: Box::new(elem_ty) });
                }
            }

            let elem_ty = self.parse_type_name()?;
            self.expect(&TokenKind::Semi)?;
            let size = match self.current_kind().clone() {
                TokenKind::Int(n, _) => {
                    self.advance();
                    n.to_string()
                }
                TokenKind::Ident(name) => {
                    self.advance();
                    name
                }
                _ => return Err(ParseError::expected(
                    "array size (number or name)",
                    self.current_kind(),
                    self.current().span,
                )),
            };
            self.expect(&TokenKind::RBracket)?;
            return Ok(TypeExpr::Array { elem: Box::new(elem_ty), len: size });
        }

        if let TokenKind::Int(n, _) = self.current_kind().clone() {
            self.advance();
            return Ok(TypeExpr::Int(n.to_string()));
        }

        // Closure type: |T1, T2| -> R, or with named/modified params:
        //   |name: T|, |mutate name: T| (names are noise in type position)
        if self.check(&TokenKind::Pipe) {
            self.advance();
            let mut params = Vec::new();
            if !self.check(&TokenKind::Pipe) {
                loop {
                    params.push(self.parse_func_type_param()?);
                    if !self.match_token(&TokenKind::Comma) { break; }
                }
            }
            self.expect(&TokenKind::Pipe)?;

            let ret_ty = if self.match_token(&TokenKind::Arrow) {
                self.parse_type_name()?
            } else {
                TypeExpr::Unit
            };

            // A written return already took any `?` after it; with none, a
            // `?` here makes the function itself optional.
            return Ok(self.parse_optional_suffix(TypeExpr::Func { params, ret: Box::new(ret_ty) }));
        }

        if self.check(&TokenKind::Func) {
            self.advance();
            self.expect(&TokenKind::LParen)?;

            let mut params = Vec::new();
            if !self.check(&TokenKind::RParen) {
                loop {
                    params.push(self.parse_func_type_param()?);
                    if !self.match_token(&TokenKind::Comma) { break; }
                }
            }
            self.expect(&TokenKind::RParen)?;

            let ret_ty = if self.match_token(&TokenKind::Arrow) {
                self.parse_type_name()?
            } else {
                TypeExpr::Unit
            };

            // A written return already took any `?` after it; with none, a
            // `?` here makes the function itself optional.
            return Ok(self.parse_optional_suffix(TypeExpr::Func { params, ret: Box::new(ret_ty) }));
        }

        let name = self.expect_ident()?;

        // `any Interface` — the interface's own name reads exactly like any other, so
        // the same code reads it.
        //
        // It used to be a copy that handled a name and its generic arguments
        // and stopped, which left out the qualification below: `any io.Reader`
        // stopped at the dot with "Expected ')'" and no hint that the spelling
        // was the problem rather than the signature (#1159). Every other type
        // position took a qualified name, so the only way to write an interface
        // object of another module's interface was to import the interface under a name
        // of its own first.
        if name == "any" {
            if let TokenKind::Ident(_) = self.current_kind() {
                let interface = self.parse_type_body()?;
                return Ok(self.parse_optional_suffix(TypeExpr::Any(Box::new(interface))));
            }
        }

        self.parse_type_body_from(name).map(|n| self.parse_optional_suffix(n))
    }

    /// A type name and everything that binds tighter than its optional suffix:
    /// the qualification (`io.Buffer`) and the generic arguments (`Map<K, V>`).
    fn parse_type_body(&mut self) -> Result<TypeExpr, ParseError> {
        let name = self.expect_ident()?;
        self.parse_type_body_from(name)
    }

    /// The same, with the leading identifier already consumed.
    fn parse_type_body_from(&mut self, name: String) -> Result<TypeExpr, ParseError> {
        let mut path = vec![name];
        let mut at = self.prev_span();
        while self.check(&TokenKind::Dot) && !matches!(self.peek(1), TokenKind::LBrace) {
            self.advance();
            path.push(self.expect_ident()?);
            at = self.prev_span();
        }

        let mut args = Vec::new();
        if self.match_token(&TokenKind::Lt) {
            args = self.parse_generic_args_until_gt()?;
        }

        Ok(TypeExpr::Named { path, args, at: WrittenAt(at) })
    }

    /// The arguments of a generic, after its `<` and through its closing `>`.
    fn parse_generic_args_until_gt(&mut self) -> Result<Vec<TypeExpr>, ParseError> {
        let mut args = Vec::new();
        loop {
            if let TokenKind::Int(n, _) = self.current_kind().clone() {
                self.advance();
                args.push(TypeExpr::Int(n.to_string()));
            } else {
                args.push(self.parse_type_name()?);
            }
            // If >> was split, pending_gt means the next > belongs to this
            // generic's closing bracket — don't consume a comma.
            if self.pending_gt {
                break;
            }
            if !self.match_token(&TokenKind::Comma) {
                break;
            }
        }
        self.expect_gt_in_generic()?;
        Ok(args)
    }

    /// Consume trailing `?`/`??` optional markers, one `Optional` layer each.
    /// `T?`, `T??`, … each `?` adds a `none` layer (type.optionals/OPT28,
    /// OPT31). The lexer hands back `??` as one token — in type position
    /// there is no coalescing operator, so it is just two markers.
    fn parse_optional_suffix(&mut self, mut base: TypeExpr) -> TypeExpr {
        // A split `>>` already closed an enclosing generic: in
        // `Vec<Vec<i64>>?` the `?` is the outer Vec's, not the inner one's.
        if self.pending_gt {
            return base;
        }
        loop {
            if self.match_token(&TokenKind::QuestionQuestion) {
                base = TypeExpr::Optional(Box::new(TypeExpr::Optional(Box::new(base))));
            } else if self.match_token(&TokenKind::Question) {
                base = TypeExpr::Optional(Box::new(base));
            } else {
                break;
            }
        }
        base
    }

    /// Parse type parameters like `<T, comptime N: usize>`. `owner` is what
    /// declares them, which decides whether a parameter may carry a default.
    fn parse_type_params(&mut self, owner: ParamOwner) -> Result<Vec<TypeParam>, ParseError> {
        let mut type_params = Vec::new();

        loop {
            let is_comptime = self.match_token(&TokenKind::Comptime);
            let param_name = self.expect_ident()?;

            if is_comptime {
                // Const generic: `comptime N: usize`
                self.expect(&TokenKind::Colon)?;
                let comptime_type = self.parse_type_name()?;

                type_params.push(TypeParam {
                    name: param_name.clone(),
                    is_comptime: true,
                    comptime_type: Some(comptime_type.clone()),
                    bounds: vec![],
                    default: None,
                });
            } else {
                // Regular type parameter: `T` or `T: Interface` or `T: A + B`
                let mut bounds = vec![];
                if self.match_token(&TokenKind::Colon) {
                    bounds = self.parse_interface_bounds()?;
                }

                // GT4: `<Rhs = Self>` — the meaning of the bare interface name.
                // Nothing else reads a default, so anywhere else it would be
                // dropped without a word (#1486).
                let eq_start = self.current().span.start;
                let default = if self.match_token(&TokenKind::Eq) {
                    let ty = self.parse_type_name()?;
                    if let Some(kind) = owner.refuses_defaults() {
                        let span = self.span(eq_start, self.tokens[self.pos.saturating_sub(1)].span.end);
                        return Err(ParseError {
                            span,
                            message: format!("{}'s type parameter `{}` can't have a default", kind, param_name),
                            hint: Some(format!(
                                "remove `= {}` and write the argument where the type is used",
                                ty
                            )),
                            why: Some(
                                "only an interface's parameters take defaults (`interface Mul<Rhs = Self>`); \
                                 a type's or function's arguments are written or inferred at each use"
                                    .to_string(),
                            ),
                        });
                    }
                    Some(ty)
                } else {
                    None
                };

                type_params.push(TypeParam {
                    name: param_name.clone(),
                    is_comptime: false,
                    comptime_type: None,
                    bounds,
                    default,
                });
            }

            // If >> was split in a nested generic bound, pending_gt is our closing >
            if self.pending_gt {
                break;
            }
            if !self.match_token(&TokenKind::Comma) {
                break;
            }
        }

        self.expect_gt_in_generic()?;

        Ok(type_params)
    }

    /// Parse `+`-separated interface bounds: `A + B<X> + io.Writer`, each
    /// with where it was written.
    fn parse_interface_bounds(&mut self) -> Result<Vec<Bound>, ParseError> {
        let mut bounds = Vec::new();
        loop {
            let start = self.current().span.start;
            let ty = self.parse_type_body()?;
            let end = self.tokens[self.pos.saturating_sub(1)].span.end;
            bounds.push(Bound { ty, span: self.span(start, end.max(start)) });
            if !self.match_token(&TokenKind::Plus) {
                break;
            }
        }
        Ok(bounds)
    }

    /// Parse an optional `where` clause and fold its bounds into `type_params`.
    ///
    /// `where T: A + B, U: C` — bounds attach to the named parameter. A name
    /// that isn't an explicitly-declared param (an implicit single-letter
    /// generic like `T` in `func sort(items: Vec<T>) where T: Comparable`)
    /// gets a fresh entry, so the clause is equivalent to writing `<T: A + B>`.
    ///
    /// Signature grammar order is `generics → params → return → using → where`,
    /// so this runs last, after the return type and `using` clauses.
    fn parse_where_clause(&mut self, type_params: &mut Vec<TypeParam>) -> Result<(), ParseError> {
        // `where` may sit on its own line below the signature.
        if self.check(&TokenKind::Newline) {
            let saved = self.pos;
            self.skip_newlines();
            if !self.check(&TokenKind::Where) {
                self.pos = saved;
                return Ok(());
            }
        }

        if !self.match_token(&TokenKind::Where) {
            return Ok(());
        }

        loop {
            self.skip_newlines();
            let name = self.expect_ident()?;
            self.expect(&TokenKind::Colon)?;
            let bounds = self.parse_interface_bounds()?;

            match type_params.iter_mut().find(|tp| tp.name == name) {
                Some(tp) => tp.bounds.extend(bounds),
                None => type_params.push(TypeParam {
                    name,
                    is_comptime: false,
                    comptime_type: None,
                    bounds,
                    default: None,
                }),
            }

            // Constraints are comma-separated; a newline ends the clause.
            if !self.match_token(&TokenKind::Comma) {
                break;
            }
        }

        Ok(())
    }

    fn parse_struct_decl(&mut self, is_pub: bool, attrs: Vec<rask_ast::attr::Attr>, doc: Option<String>) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Struct)?;
        let name = self.expect_ident()?;
        let decl_name_span = self.prev_span();

        let type_params = if self.match_token(&TokenKind::Lt) {
            let params = self.parse_type_params(ParamOwner::Struct)?;
            params
        } else {
            vec![]
        };

        self.skip_newlines();
        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();

        let mut fields = Vec::new();
        let mut methods = Vec::new();

        while !self.check(&TokenKind::RBrace) && !self.at_end() {
            let member_start = self.current().span.start;
            let method_doc = self.take_doc();

            // Field annotations: @rename("..."), @skip, @default(expr).
            let mut field_attrs = Vec::new();
            while self.check(&TokenKind::At) {
                field_attrs.push(self.parse_attribute()?);
                self.skip_newlines();
            }

            let field_private = self.match_token(&TokenKind::Private);
            let field_pub = if !field_private { self.match_token(&TokenKind::Public) } else { false };

            if self.check(&TokenKind::Func) {
                if let DeclKind::Fn(fn_decl) = self.parse_fn_decl(field_pub, field_private, false, false, field_attrs, method_doc)? {
                    methods.push(Self::as_method(fn_decl, member_start));
                }
            } else {
                let visibility = if field_private {
                    FieldVisibility::Private
                } else if field_pub {
                    FieldVisibility::Public
                } else {
                    FieldVisibility::Package
                };
                let name_span = self.current().span;
                let field_name = self.expect_ident_or_keyword()?;
                self.expect(&TokenKind::Colon)?;
                let (ty, ty_span) = self.parse_type_spanned()?;
                // FD1: declared default — `port: i32 = 8080`.
                // Comptime-const validation happens in desugar (same as param defaults).
                let default = if self.match_token(&TokenKind::Eq) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                fields.push(Field { name: field_name, name_span, ty, ty_span, visibility, attrs: field_attrs, default, doc: method_doc });
            }

            self.end_member("field")?;
        }

        self.expect(&TokenKind::RBrace)?;
        Ok(DeclKind::Struct(StructDecl {
            name,
            type_params,
            fields,
            methods,
            is_pub,
            attrs,
            doc, name_span: decl_name_span
        }))
    }

    /// `annotation @name { field: T [= default], ... }`
    /// (type.annotations/AN1). The name keeps its `@` sigil — the declaration
    /// spells exactly what attachment sites write, so keyword and name can't
    /// blur. Fields only — no methods, no visibility keywords: annotations are
    /// pure data records. Reads exactly like a struct; nothing else to learn.
    fn parse_annotation_decl(&mut self, is_pub: bool, doc: Option<String>) -> Result<DeclKind, ParseError> {
        self.advance(); // 'annotation'
        if !self.match_token(&TokenKind::At) {
            return Err(ParseError {
                span: self.current().span,
                message: "annotation names keep their `@` sigil".to_string(),
                hint: Some("declare it the way it attaches: annotation @name { ... }".to_string()),
                why: None,
            });
        }
        let name_span = self.current().span;
        let name = self.expect_ident()?;

        self.skip_newlines();
        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();

        let mut fields = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.at_end() {
            if self.check(&TokenKind::Func) {
                return Err(ParseError {
                    span: self.current().span,
                    message: "annotations cannot have methods".to_string(),
                    hint: Some("annotations are pure data; behavior belongs in the code that reads them".to_string()),
                    why: None,
                });
            }
            let field_name_span = self.current().span;
            let field_name = self.expect_ident_or_keyword()?;
            self.expect(&TokenKind::Colon)?;
            let (ty, ty_span) = self.parse_type_spanned()?;
            let default = if self.match_token(&TokenKind::Eq) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            fields.push(Field {
                name: field_name,
                name_span: field_name_span,
                ty,
                ty_span,
                visibility: FieldVisibility::Package,
                attrs: vec![],
                default,
                doc: None,
            });
            self.match_token(&TokenKind::Comma);
            self.skip_newlines();
        }
        self.expect(&TokenKind::RBrace)?;

        Ok(DeclKind::Annotation(AnnotationDecl { name, name_span, fields, is_pub, doc }))
    }

    fn parse_union_decl(&mut self, is_pub: bool, attrs: Vec<rask_ast::attr::Attr>, doc: Option<String>) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Union)?;
        let name = self.expect_ident()?;
        let decl_name_span = self.prev_span();

        self.skip_newlines();
        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();

        let mut fields = Vec::new();

        while !self.check(&TokenKind::RBrace) && !self.at_end() {
            let field_doc = self.take_doc();
            let field_private = self.match_token(&TokenKind::Private);
            let field_pub = if !field_private { self.match_token(&TokenKind::Public) } else { false };

            if self.check(&TokenKind::Func) {
                return Err(ParseError {
                    span: self.current().span,
                    message: "unions cannot have methods".to_string(),
                    hint: Some("define methods separately with extend".to_string()),
                    why: None,
                });
            }

            let visibility = if field_private {
                FieldVisibility::Private
            } else if field_pub {
                FieldVisibility::Public
            } else {
                FieldVisibility::Package
            };
            let name_span = self.current().span;
            let field_name = self.expect_ident_or_keyword()?;
            self.expect(&TokenKind::Colon)?;
            let (ty, ty_span) = self.parse_type_spanned()?;
            fields.push(Field { name: field_name, name_span, ty, ty_span, visibility, attrs: vec![], default: None, doc: field_doc });

            self.match_token(&TokenKind::Comma);
            self.skip_newlines();
        }

        self.expect(&TokenKind::RBrace)?;
        Ok(DeclKind::Union(UnionDecl {
            name,
            fields,
            is_pub,
            attrs,
            doc, name_span: decl_name_span
        }))
    }

    fn parse_enum_decl(&mut self, is_pub: bool, attrs: Vec<rask_ast::attr::Attr>, doc: Option<String>) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Enum)?;
        let name = self.expect_ident()?;
        let decl_name_span = self.prev_span();

        let type_params = if self.match_token(&TokenKind::Lt) {
            let params = self.parse_type_params(ParamOwner::Enum)?;
            params
        } else {
            vec![]
        };

        // E14: Optional backing type (e.g., enum Foo: u8 { ... })
        let backing_type = if self.match_token(&TokenKind::Colon) {
            Some(TypeExpr::named(self.expect_ident()?))
        } else {
            None
        };

        self.skip_newlines();
        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();

        let mut variants = Vec::new();
        let mut methods = Vec::new();

        while !self.check(&TokenKind::RBrace) && !self.at_end() {
            let member_start = self.current().span.start;
            // Parse variant-level attributes (e.g., @message("template"))
            let mut variant_attrs = Vec::new();
            while self.check(&TokenKind::At) {
                variant_attrs.push(self.parse_attribute()?);
                self.skip_newlines();
            }

            let item_doc = self.take_doc();
            if self.check(&TokenKind::Func) || (self.check(&TokenKind::Public) && matches!(self.peek(1), TokenKind::Func)) || (self.check(&TokenKind::Private) && matches!(self.peek(1), TokenKind::Func)) {
                let m_private = self.match_token(&TokenKind::Private);
                let m_pub = if !m_private { self.match_token(&TokenKind::Public) } else { false };
                if let DeclKind::Fn(fn_decl) = self.parse_fn_decl(m_pub, m_private, false, false, vec![], item_doc)? {
                    methods.push(Self::as_method(fn_decl, member_start));
                }
            } else {
                let _variant_doc = item_doc;
                let variant_name_span = self.current().span;
                let variant_name = self.expect_ident()?;
                let mut fields = Vec::new();

                if self.match_token(&TokenKind::LParen) {
                    // `Circle(f64)` or `Resize(w: i32, h: i32)`: every field
                    // named, or none (type.enums/E12-E14).
                    self.skip_newlines();
                    let mut named: Option<bool> = None;
                    let mut idx = 0;
                    while !self.check(&TokenKind::RParen) && !self.at_end() {
                        let this_named = matches!(self.current_kind(), TokenKind::Ident(_))
                            && self.peek(1) == &TokenKind::Colon;
                        if *named.get_or_insert(this_named) != this_named {
                            return Err(ParseError {
                                span: self.current().span,
                                message: format!("variant `{}` names some of its fields and not others", variant_name),
                                hint: Some("name every field, or none".to_string()),
                                why: Some("a variant is filled by name or by position, and one variant can't be both [type.enums/E14]".to_string()),
                            });
                        }
                        let (field_name, name_span, ty, ty_span) = if this_named {
                            let span = self.current().span;
                            let name = self.expect_ident()?;
                            self.advance();
                            let (ty, ty_span) = self.parse_type_spanned()?;
                            (name, span, ty, ty_span)
                        } else {
                            let type_span = self.current().span;
                            let (ty, ty_span) = self.parse_type_spanned()?;
                            (rask_ast::decl::positional_field_name(idx), type_span, ty, ty_span)
                        };

                        fields.push(Field { name: field_name, name_span, ty, ty_span, visibility: FieldVisibility::Package, attrs: vec![], default: None, doc: None });
                        idx += 1;

                        if !self.list_continues(&TokenKind::RParen)? { break; }
                    }
                    self.skip_newlines();
                    self.expect(&TokenKind::RParen)?;
                } else if self.check(&TokenKind::LBrace) {
                    return Err(ParseError {
                        span: self.current().span,
                        message: format!("variant `{}` lists its fields in braces", variant_name),
                        hint: Some(format!("write `{}(name: Type, …)`", variant_name)),
                        why: Some("a variant's fields are what its constructor takes, and values go in parentheses [type.enums/E13]".to_string()),
                    });
                }

                // E15: Optional explicit discriminant value (e.g., = 42)
                let discriminant = if self.match_token(&TokenKind::Eq) {
                    let start = self.current().span.start;
                    let negative = self.match_token(&TokenKind::Minus);
                    if let TokenKind::Int(n, _) = &self.current().kind {
                        let val = *n as i128;
                        let end = self.current().span.end;
                        self.advance();
                        Some(Discriminant { value: if negative { -val } else { val }, span: Span::new(start, end) })
                    } else {
                        return Err(ParseError::expected(
                        "integer literal",
                        self.current_kind(),
                        self.current().span,
                    ));
                    }
                } else {
                    None
                };

                self.check_positional_holes(&variant_attrs, &variant_name, &fields);
                variants.push(Variant {
                    name: variant_name,
                    name_span: variant_name_span,
                    fields,
                    attrs: variant_attrs,
                    discriminant,
                });
            }

            self.end_member("variant")?;
        }

        self.expect(&TokenKind::RBrace)?;
        Ok(DeclKind::Enum(EnumDecl {
            name,
            type_params,
            variants,
            methods,
            is_pub,
            attrs,
            doc,
            backing_type, name_span: decl_name_span
        }))
    }

    fn parse_interface_decl(&mut self, is_pub: bool, is_unsafe: bool, is_duck: bool, attrs: Vec<rask_ast::attr::Attr>, doc: Option<String>) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Interface)?;
        let name = self.expect_ident()?;
        let decl_name_span = self.prev_span();

        // GT1: `interface Scale<Rhs>`. The parameter is bound by the conformance
        // header and substituted through every required signature before it's
        // checked. It used to be skipped without being recorded, so the name
        // resolved to nothing and every conformance failed claiming a missing
        // method the block plainly had (#1164).
        let type_params = if self.match_token(&TokenKind::Lt) {
            let params = self.parse_type_params(ParamOwner::Interface)?;
            params
        } else {
            Vec::new()
        };

        // Super-interfaces: interface Display: ToString, Debug { ... }
        let mut super_interfaces = Vec::new();
        if self.match_token(&TokenKind::Colon) {
            loop {
                self.skip_newlines();
                super_interfaces.push(self.parse_type_name()?);
                if !self.match_token(&TokenKind::Comma) {
                    break;
                }
            }
        }

        self.skip_newlines();
        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();

        let mut methods = Vec::new();
        let mut assoc_types = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.at_end() {
            let saved_pos = self.pos;
            let method_doc = self.take_doc();
            if self.check(&TokenKind::Func) {
                if let DeclKind::Fn(fn_decl) = self.parse_fn_decl(false, false, false, false, vec![], method_doc)? {
                    let start = fn_decl.span.start;
                    methods.push(Self::as_method(fn_decl, start));
                }
            } else if self.check(&TokenKind::Type) {
                assoc_types.push(self.parse_assoc_type_decl()?);
            } else if let TokenKind::Ident(_) = self.current_kind() {
                let mut fn_decl = self.parse_interface_method_shorthand()?;
                fn_decl.doc = method_doc;
                methods.push(fn_decl);
            } else {
                let err = self.interface_body_error();
                if !self.record_error(err) { break; }
                self.synchronize_to_next_interface_member();
            }
            self.skip_newlines();
            // Backstop against a hang: nothing above consumed a token. The
            // synchronize should always move, but a spin is the one failure
            // mode here worth being certain about.
            if self.pos == saved_pos && !self.at_end() {
                self.advance();
                self.skip_newlines();
            }
        }

        self.expect(&TokenKind::RBrace)?;
        Ok(DeclKind::Interface(InterfaceDecl { name, type_params, super_interfaces, methods, assoc_types, is_pub, is_unsafe, is_duck, attrs, doc, name_span: decl_name_span }))

    }

    /// AT1: `type Out`, `type Out: Comparable`, `type Out = Self`.
    fn parse_assoc_type_decl(&mut self) -> Result<AssocTypeDecl, ParseError> {
        let start = self.current().span;
        self.expect(&TokenKind::Type)?;
        let name = self.expect_ident()?;
        let bounds = if self.match_token(&TokenKind::Colon) {
            self.parse_interface_bounds()?
        } else {
            Vec::new()
        };
        let default = if self.match_token(&TokenKind::Eq) {
            Some(self.parse_type_name()?)
        } else {
            None
        };
        let end = self.tokens[self.pos - 1].span.end;
        Ok(AssocTypeDecl {
            name,
            bounds,
            default,
            span: Span::with_file(start.start, end, start.file_id),
        })
    }

    /// Skip the rest of a malformed interface-body member: to the newline that ends
    /// it, or to the closing brace.
    ///
    /// `synchronize_to_next_method` can't do this job. It stops on `@`, `public`
    /// and friends without moving, because in an impl block those legitimately
    /// start the next method — an interface body allows none of them. So recovery
    /// from `@allow(dead_code)` advanced a single token, landed on `allow`, and
    /// the shorthand branch parsed `allow(dead_code)` as a method signature:
    /// untyped params are legal (GC1), so it succeeded and invented an interface
    /// method nobody wrote. A conformer providing exactly the real methods was
    /// then told it was missing `allow` — the same wrong-blame this whole change
    /// set is about.
    ///
    /// A member is one line, or one braced block, so the line is the unit to
    /// skip. Brace depth carries `struct Nested { a: i64 }` past its own
    /// newlines.
    fn synchronize_to_next_interface_member(&mut self) {
        let mut brace_depth: i32 = 0;
        while !self.at_end() {
            match self.current_kind() {
                TokenKind::LBrace => {
                    brace_depth += 1;
                    self.advance();
                }
                TokenKind::RBrace if brace_depth > 0 => {
                    brace_depth -= 1;
                    self.advance();
                }
                // The body's own closing brace — the caller's loop ends on it.
                TokenKind::RBrace => return,
                TokenKind::Newline if brace_depth == 0 => {
                    self.advance();
                    return;
                }
                _ => { self.advance(); }
            }
        }
    }

    /// TD4: an interface body holds method signatures and associated types.
    fn interface_body_error(&self) -> ParseError {
        let span = self.current().span;
        ParseError {
            span,
            message: format!("an interface body holds methods and associated types, found {}", self.current_kind().display_name()),
            hint: Some("move the declaration out of the interface".to_string()),
            why: Some("an interface states what conformers must provide: method signatures and the types they name".to_string()),
        }
    }

    fn parse_interface_method_shorthand(&mut self) -> Result<FnDecl, ParseError> {
        let fn_start = self.current().span.start;
        let name = self.expect_ident()?;

        let mut type_params = if self.match_token(&TokenKind::Lt) {
            let params = self.parse_type_params(ParamOwner::Function)?;
            params
        } else {
            vec![]
        };

        self.expect(&TokenKind::LParen)?;
        let params = self.parse_params()?;
        self.skip_newlines();
        self.expect(&TokenKind::RParen)?;

        self.reject_signature_using()?;

        let ret_ty = if self.match_token(&TokenKind::Arrow) {
            Some(self.parse_type_name()?)
        } else {
            None
        };

        self.reject_signature_using()?;

        self.parse_where_clause(&mut type_params)?;

        if self.check(&TokenKind::Newline) {
            self.skip_newlines();
        }
        let body = if self.check(&TokenKind::LBrace) {
            self.parse_block_body()?
        } else {
            Vec::new()
        };

        let fn_end = self.tokens[self.pos.saturating_sub(1)].span.end;
        Ok(FnDecl {
            id: self.next_id(),
            name,
            type_params,
            params,
            ret_ty,
            body,
            is_pub: false, is_private: false,
            is_comptime: false,
            is_unsafe: false,
            abi: None,
            attrs: vec![],
            doc: None,
            span: self.span(fn_start, fn_end),
            decl_start: fn_start, header: None})
    }

    /// `extend T { … }`: the type's own methods.
    fn parse_extend_decl(&mut self, is_pub: bool, is_unsafe: bool, doc: Option<String>) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Extend)?;
        let header_pos = self.pos;
        let target_ty = match self.parse_type_name() {
            Ok(t) => t,
            // `extend Holder<T: Named>`: the bound already lives on the type.
            Err(_) if self.check(&TokenKind::Colon) => {
                let name = match &self.tokens[header_pos].kind {
                    TokenKind::Ident(n) => n.clone(),
                    _ => "T".to_string(),
                };
                return Err(ParseError {
                    message: format!("a bound can't go in an `extend {}<…>` header", name),
                    span: self.current().span,
                    hint: Some(format!(
                        "write `extend {name}<T>`: the bounds on `struct {name}<…>` hold in every method, and `extend {name}<T> where T: Bound` adds one"
                    )),
                    why: Some("a type's bounds are declared once, on the type, so its methods can't disagree about them".to_string()),
                });
            }
            Err(e) => return Err(e),
        };
        self.parse_impl_body(target_ty, None, is_pub, is_unsafe, doc)
    }

    /// `T implements I { … }`: one interface per block (CD1), so the block is
    /// exactly that interface's contract.
    fn parse_conformance_decl(&mut self, is_pub: bool, is_unsafe: bool, doc: Option<String>) -> Result<DeclKind, ParseError> {
        let target_ty = self.parse_type_name()?;
        self.expect(&TokenKind::Implements)?;
        self.skip_newlines();
        let name = self.parse_type_name()?;
        if self.check(&TokenKind::Comma) {
            let span = self.current().span;
            return Err(ParseError {
                message: format!("`{} implements {}` names a second interface", target_ty, name),
                span,
                hint: Some("one interface per block: write a second block for the other one".to_string()),
                why: Some("the block is the interface's contract, so a reader can see which methods belong to it".to_string()),
            });
        }
        self.parse_impl_body(target_ty, Some(name), is_pub, is_unsafe, doc)
    }

    /// Does a `T implements I` header start here? Reads a type name and looks
    /// at the token after it, then puts the position back.
    fn at_conformance_header(&mut self) -> bool {
        if !matches!(self.current_kind(), TokenKind::Ident(_)) {
            return false;
        }
        let saved = self.pos;
        let hit = self.parse_type_name().is_ok() && self.check(&TokenKind::Implements);
        self.pos = saved;
        hit
    }

    fn parse_impl_body(
        &mut self,
        target_ty: TypeExpr,
        interface: Option<TypeExpr>,
        is_pub: bool,
        is_unsafe: bool,
        doc: Option<String>,
    ) -> Result<DeclKind, ParseError> {

        // CC2: conditional conformance condition — `where T: Displayable`.
        let mut where_bounds = Vec::new();
        self.parse_where_clause(&mut where_bounds)?;

        self.skip_newlines();
        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();

        let mut methods = Vec::new();
        let mut assoc_bindings = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.at_end() {
            let saved_pos = self.pos;
            // AT2: `type Out = Meters` — what this conformance answers with.
            if self.check(&TokenKind::Type) {
                match self.parse_assoc_type_binding() {
                    Ok(b) => assoc_bindings.push(b),
                    Err(e) => {
                        self.record_error(e);
                        self.synchronize_to_next_method();
                        if self.pos == saved_pos && !self.at_end() {
                            self.advance();
                        }
                    }
                }
                self.skip_newlines();
                continue;
            }
            let member_start = self.current().span.start;
            let mut method_attrs = Vec::new();
            while self.check(&TokenKind::At) {
                match self.parse_attribute() {
                    Ok(attr) => method_attrs.push(attr),
                    Err(e) => {
                        self.record_error(e);
                        self.synchronize_to_next_method();
                        continue;
                    }
                }
                self.skip_newlines();
            }
            let method_doc = self.take_doc();
            let m_private = self.match_token(&TokenKind::Private);
            let m_pub = if !m_private { self.match_token(&TokenKind::Public) } else { false };
            let m_comptime = self.match_token(&TokenKind::Comptime);
            let m_unsafe = if !m_comptime { self.match_token(&TokenKind::Unsafe) } else { false };
            match self.parse_fn_decl(m_pub, m_private, m_comptime, m_unsafe, method_attrs, method_doc) {
                Ok(DeclKind::Fn(fn_decl)) => methods.push(Self::as_method(fn_decl, member_start)),
                Ok(_) => {}
                Err(e) => {
                    self.record_error(e);
                    self.synchronize_to_next_method();
                    if self.pos == saved_pos && !self.at_end() {
                        self.advance();
                    }
                    self.skip_newlines();
                    continue;
                }
            }
            self.skip_newlines();
        }

        self.expect(&TokenKind::RBrace)?;
        Ok(DeclKind::Impl(ImplDecl { interface, target_ty, methods, is_unsafe, is_pub, where_bounds, assoc_bindings, doc, header_params: None }))
    }

    /// AT2: `type Out = Meters` inside a `T implements I` block.
    fn parse_assoc_type_binding(&mut self) -> Result<AssocTypeBinding, ParseError> {
        let start = self.current().span;
        self.expect(&TokenKind::Type)?;
        let name = self.expect_ident()?;
        self.expect(&TokenKind::Eq)?;
        let ty = self.parse_type_name()?;
        let end = self.tokens[self.pos - 1].span.end;
        Ok(AssocTypeBinding {
            name,
            ty,
            span: Span::with_file(start.start, end, start.file_id),
        })
    }

    fn parse_import_decl(&mut self) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Import)?;

        // CI1: Check for `import c "header.h"` syntax
        if matches!(self.current_kind(), TokenKind::Ident(s) if s == "c") {
            return self.parse_c_import();
        }

        let is_lazy = self.match_token(&TokenKind::Lazy);

        let mut path = Vec::new();
        let mut is_glob = false;

        let mut name_span = self.current().span;
        path.push(self.expect_ident()?);

        while self.match_token(&TokenKind::Dot) {
            if self.match_token(&TokenKind::Star) {
                is_glob = true;
                break;
            }
            if self.check(&TokenKind::LBrace) {
                return self.parse_grouped_imports(path, is_lazy);
            }
            name_span = self.current().span;
            path.push(self.expect_ident()?);
        }

        let alias = if self.match_token(&TokenKind::As) {
            Some(self.expect_ident()?)
        } else {
            None
        };

        self.expect_terminator()?;
        Ok(DeclKind::Import(ImportDecl { path, alias, is_glob, is_lazy, implicit: false, from_glob: false, member_span: None, name_span: Some(name_span) }))
    }

    /// Parse `import c "header.h"` (CI1).
    /// Variants:
    /// - `import c "header.h"` — single header, `c` namespace
    /// - `import c "header.h" as name` — aliased namespace
    /// - `import c { "a.h", "b.h" }` — multiple headers
    /// - `import c "header.h" hiding { symbol1, symbol2 }` — suppress symbols
    fn parse_c_import(&mut self) -> Result<DeclKind, ParseError> {
        self.expect_ident()?; // consume "c"

        let mut headers = Vec::new();

        if self.match_token(&TokenKind::LBrace) {
            // Multiple headers: import c { "a.h", "b.h" }
            self.skip_newlines();
            loop {
                if self.check(&TokenKind::RBrace) { break; }
                headers.push(self.expect_string()?);
                if !self.match_token(&TokenKind::Comma) { break; }
                self.skip_newlines();
            }
            self.expect(&TokenKind::RBrace)?;
        } else {
            headers.push(self.expect_string()?);
        }

        // Optional alias: `as name`
        let alias = if self.match_token(&TokenKind::As) {
            self.expect_ident()?
        } else {
            "c".to_string()
        };

        // Optional hiding: `hiding { symbol1, symbol2 }`
        let mut hiding = Vec::new();
        if matches!(self.current_kind(), TokenKind::Ident(s) if s == "hiding") {
            self.advance();
            self.expect(&TokenKind::LBrace)?;
            self.skip_newlines();
            loop {
                if self.check(&TokenKind::RBrace) { break; }
                hiding.push(self.expect_ident()?);
                if !self.match_token(&TokenKind::Comma) { break; }
                self.skip_newlines();
            }
            self.expect(&TokenKind::RBrace)?;
        }

        self.expect_terminator()?;
        Ok(DeclKind::CImport(CImportDecl { headers, alias, hiding }))
    }

    /// Expand grouped imports into individual decls.
    fn parse_grouped_imports(&mut self, base_path: Vec<String>, is_lazy: bool) -> Result<DeclKind, ParseError> {
        let start = self.tokens.get(self.pos.saturating_sub(base_path.len() + 2))
            .map(|t| t.span.start)
            .unwrap_or(0);

        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();

        let mut items: Vec<(String, Option<String>, Span, Span)> = Vec::new();

        loop {
            if self.check(&TokenKind::RBrace) {
                if items.is_empty() {
                    return Err(ParseError::expected("identifier", self.current_kind(), self.current().span));
                }
                break;
            }

            let name_span = self.current().span;
            let member_start = name_span.start;
            let name = self.expect_ident()?;
            let alias = if self.match_token(&TokenKind::As) {
                Some(self.expect_ident()?)
            } else {
                None
            };
            let member_end = self.tokens.get(self.pos.saturating_sub(1)).map(|t| t.span.end).unwrap_or(member_start);
            items.push((name, alias, self.span(member_start, member_end), name_span));

            if !self.match_token(&TokenKind::Comma) {
                break;
            }
            self.skip_newlines();
        }

        self.skip_newlines();
        self.expect(&TokenKind::RBrace)?;
        self.expect_terminator()?;

        let end = self.tokens.get(self.pos.saturating_sub(1)).map(|t| t.span.end).unwrap_or(start);

        // Forward order: `pending_decls` is consumed FIFO, so pushing in reverse
        // (which is what the LIFO drain used to need) would hand the imports back
        // last-first.
        for i in 1..items.len() {
            let (ref name, ref alias, member, name_span) = items[i];
            let mut path = base_path.clone();
            path.push(name.clone());
            let decl = Decl {
                id: self.next_id(),
                kind: DeclKind::Import(ImportDecl {
                    path,
                    alias: alias.clone(),
                    is_glob: false,
                    is_lazy,
                    implicit: false,
                    from_glob: false,
                    member_span: Some(member),
                    name_span: Some(name_span),
                }),
                span: self.span(start, end),
            };
            self.pending_decls.push(decl);
        }

        let (name, alias, member, name_span) = items.into_iter().next().unwrap();
        let mut path = base_path;
        path.push(name);
        Ok(DeclKind::Import(ImportDecl { path, alias, is_glob: false, is_lazy, implicit: false, from_glob: false, member_span: Some(member), name_span: Some(name_span) }))
    }

    fn parse_export_decl(&mut self) -> Result<DeclKind, ParseError> {
        use rask_ast::decl::{ExportDecl, ExportItem};

        self.expect(&TokenKind::Export)?;

        let mut items = Vec::new();

        loop {
            let mut path = Vec::new();
            path.push(self.expect_ident()?);
            while self.match_token(&TokenKind::Dot) {
                path.push(self.expect_ident()?);
            }

            let alias = if self.match_token(&TokenKind::As) {
                Some(self.expect_ident()?)
            } else {
                None
            };

            items.push(ExportItem { path, alias });

            if !self.match_token(&TokenKind::Comma) {
                break;
            }
        }

        self.expect_terminator()?;
        Ok(DeclKind::Export(ExportDecl { items }))
    }

    /// Parse a top-level const declaration.
    fn parse_const_decl(&mut self, is_pub: bool, attrs: Vec<rask_ast::attr::Attr>, doc: Option<String>) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Const)?;
        let name = self.expect_ident()?;
        let decl_name_span = self.prev_span();
        let ty = if self.match_token(&TokenKind::Colon) {
            Some(self.parse_type_name()?)
        } else {
            None
        };
        self.expect(&TokenKind::Eq)?;
        let init = self.parse_expr()?;
        self.expect_terminator()?;
        Ok(DeclKind::Const(ConstDecl { name, ty, init, is_pub, attrs, doc, name_span: decl_name_span }))
    }

    /// Parse type declaration:
    /// - `type Name = TargetType` (nominal, default)
    /// - `type Name = TargetType implements Interface1, Interface2` (nominal with interfaces)
    /// - `type alias Name = TargetType` (transparent)
    fn parse_type_alias_decl(&mut self, is_pub: bool) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Type)?;

        // Check for `type alias` (transparent)
        let is_transparent = if matches!(self.current_kind(), TokenKind::Ident(ref s) if s == "alias") {
            self.advance();
            true
        } else {
            false
        };

        let name = self.expect_ident()?;
        let decl_name_span = self.prev_span();
        let type_params = if self.check(&TokenKind::Lt) {
            self.advance();
            let params = self.parse_type_params(ParamOwner::TypeAlias)?;
            params
        } else {
            Vec::new()
        };
        self.expect(&TokenKind::Eq)?;
        let target = self.parse_type_name()?;

        // Optional `implements A, B` clause (nominal types only): the
        // interfaces the newtype takes over from its underlying type.
        let with_interfaces = if !is_transparent && self.check(&TokenKind::Implements) {
            self.advance();
            let mut interfaces = Vec::new();
            loop {
                interfaces.push(TypeExpr::named(self.expect_ident()?));
                if !self.match_token(&TokenKind::Comma) { break; }
            }
            interfaces
        } else {
            Vec::new()
        };

        self.expect_terminator()?;
        Ok(DeclKind::TypeAlias(TypeAliasDecl {
            name, type_params, target, is_pub, is_transparent, with_interfaces, name_span: decl_name_span
        }))
    }

    /// `claim` followed by a name and `(`: an identifier can't start a
    /// declaration any other way, so this never takes a statement.
    fn at_claim_header(&self) -> bool {
        matches!(self.current_kind(), TokenKind::Ident(s) if s == "claim")
            && matches!(self.peek(1), TokenKind::Ident(_))
            && matches!(self.peek(2), TokenKind::LParen | TokenKind::Lt)
    }

    /// `claim name<T: Bound>(params) { body }` (type.claims/CL1, G1), parsed
    /// into the function it is, with the compiler's `claim` marker.
    fn parse_claim_decl(&mut self, mut attrs: Vec<rask_ast::attr::Attr>, doc: Option<String>) -> Result<DeclKind, ParseError> {
        let claim_start = self.current().span.start;
        self.advance();
        let name = self.expect_ident()?;
        let type_params = if self.match_token(&TokenKind::Lt) {
            self.parse_type_params(ParamOwner::Function)?
        } else {
            Vec::new()
        };
        self.expect(&TokenKind::LParen)?;
        let params = self.parse_params()?;
        self.skip_newlines();
        self.expect(&TokenKind::RParen)?;
        if self.check(&TokenKind::Arrow) {
            return Err(ParseError {
                span: self.current().span,
                message: "a claim has no return type".to_string(),
                hint: Some("check with `assert` inside the body, and `return` to discard an input".to_string()),
                why: Some("a claim holds or it doesn't; a bare `return` skips the input it was given (type.claims/CL5)".to_string()),
            });
        }
        self.skip_newlines();
        let body = self.parse_block_body()?;
        attrs.push(rask_ast::attr::Attr::synthetic("claim", None));
        let claim_end = self.tokens[self.pos.saturating_sub(1)].span.end;
        Ok(DeclKind::Fn(FnDecl {
            id: self.next_id(),
            name,
            type_params,
            params,
            ret_ty: None,
            body,
            is_pub: false,
            is_private: false,
            is_comptime: false,
            is_unsafe: false,
            abi: None,
            attrs,
            doc,
            span: self.span(claim_start, claim_end),
            decl_start: claim_start, header: None}))
    }

    /// Parse a test block: `test "name" { body }` or `comptime test "name" { body }`
    fn parse_test_decl(&mut self, is_comptime: bool, attrs: Vec<rask_ast::attr::Attr>) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Test)?;
        let name = self.expect_fixed_text("a test name")?;
        self.skip_newlines();
        let body = self.parse_block_body()?;
        Ok(DeclKind::Test(TestDecl { name, body, is_comptime, attrs }))
    }

    /// Parse a benchmark block: `benchmark "name" { body }`
    fn parse_benchmark_decl(&mut self, attrs: Vec<rask_ast::attr::Attr>) -> Result<DeclKind, ParseError> {
        self.expect(&TokenKind::Benchmark)?;
        let name = self.expect_fixed_text("a benchmark name")?;
        self.skip_newlines();
        let body = self.parse_block_body()?;
        Ok(DeclKind::Benchmark(BenchmarkDecl { name, body, attrs }))
    }

    /// Parse `extern "C" func name(...)` or `extern "C" { func ...; func ... }`.
    /// Returns one or more extern declarations.
    /// The functions of an `extern` declaration, each with the span of its own
    /// `func` keyword through its signature.
    ///
    /// The block form flattens into one declaration per function, so each needs a
    /// span of its own: given the whole block's, a comment written *inside* the
    /// braces started after every member's span start, and nothing emitted it until
    /// the next declaration came along — below the block, reading as a comment
    /// about that instead (#805).
    fn parse_extern_decls(
        &mut self,
        attrs: Vec<rask_ast::attr::Attr>,
        doc: Option<String>,
    ) -> Result<Vec<(DeclKind, Span)>, ParseError> {
        let extern_start = self.current().span.start;
        self.expect(&TokenKind::Extern)?;
        let abi = self.expect_string()?;

        // `extern "C" struct Name`: a C type known only by name, used behind a
        // pointer (struct.c-interop/TM3).
        if self.check(&TokenKind::Struct) {
            let start = self.current().span.start;
            self.advance();
            let name = self.expect_ident()?;
            let decl_name_span = self.prev_span();
            let end = self.tokens[self.pos.saturating_sub(1)].span.end;
            let mut attrs = attrs;
            attrs.push(rask_ast::attr::Attr::synthetic(rask_ast::attr::OPAQUE, None));
            return Ok(vec![(
                DeclKind::Struct(StructDecl {
                    name,
                    type_params: vec![],
                    fields: vec![],
                    methods: vec![],
                    is_pub: true,
                    attrs,
                    doc, name_span: decl_name_span
                }),
                self.span(start, end),
            )]);
        }

        // Block form: extern "C" { func ...; func ... }
        self.skip_newlines();
        if self.check(&TokenKind::LBrace) {
            self.advance();
            self.skip_newlines();
            let mut decls = Vec::new();
            while !self.check(&TokenKind::RBrace) && !self.at_end() {
                let func_doc = self.take_doc();
                let member_start = self.current().span.start;
                self.expect(&TokenKind::Func)?;
                let kind = self.parse_extern_func(&abi, func_doc, Some(extern_start), attrs.clone())?;
                let member_end = self.tokens[self.pos.saturating_sub(1)].span.end;
                decls.push((kind, self.span(member_start, member_end)));
                self.skip_newlines();
            }
            self.expect(&TokenKind::RBrace)?;
            return Ok(decls);
        }

        // Single form: extern "C" func name(...)
        let single_start = self.current().span.start;
        self.expect(&TokenKind::Func)?;
        let kind = self.parse_extern_func(&abi, doc, None, attrs)?;
        let end = self.tokens[self.pos.saturating_sub(1)].span.end;
        Ok(vec![(kind, self.span(single_start, end))])
    }

    /// Parse a single extern function — signature-only (import) or with body (export).
    ///
    /// `block_start` is the offset of the `extern` keyword when this member came
    /// from the block form, so the formatter can print the braces back (#805).
    fn parse_extern_func(
        &mut self,
        abi: &str,
        doc: Option<String>,
        block_start: Option<usize>,
        attrs: Vec<rask_ast::attr::Attr>,
    ) -> Result<DeclKind, ParseError> {
        let fn_start = self.current().span.start;
        let name = self.expect_ident()?;
        self.expect(&TokenKind::LParen)?;
        let (params, variadic) = self.parse_params_or_variadic()?;
        // A foreign signature has no body to infer a type from.
        if let Some(p) = params.iter().find(|p| p.ty.is_none()) {
            return Err(ParseError {
                span: p.name_span,
                message: format!("extern parameter `{}` needs a type", p.name),
                hint: Some(format!("write the C type, e.g. `{}: c_int`", p.name)),
                why: None,
            });
        }
        self.skip_newlines();
        self.expect(&TokenKind::RParen)?;
        let ret_ty = if self.match_token(&TokenKind::Arrow) {
            Some(self.parse_type_name()?)
        } else {
            None
        };

        // If followed by a body, this is an exported function definition
        self.skip_newlines();
        if self.check(&TokenKind::LBrace) {
            if let Some(span) = variadic {
                return Err(ParseError {
                    span,
                    message: "Rask can't define a variadic C function, only call one".to_string(),
                    hint: Some("take the extra arguments as a pointer and a count".to_string()),
                    why: None,
                });
            }
            let body = self.parse_block_body()?;
            return Ok(DeclKind::Fn(FnDecl {
                id: self.next_id(),
                name,
                type_params: vec![],
                params,
                ret_ty,
                body,
                is_pub: true,
                is_private: false,
                is_comptime: false,
                is_unsafe: false,
                abi: Some(abi.to_string()),
                attrs,
                doc,
                span: self.span(fn_start, self.tokens[self.pos.saturating_sub(1)].span.end),
                decl_start: fn_start, header: None}));
        }

        Ok(DeclKind::Extern(ExternDecl {
            abi: abi.to_string(),
            name,
            params,
            is_variadic: variadic.is_some(),
            ret_ty,
            doc,
            attrs,
            block_start,
        }))
    }


    // =========================================================================
    // Statement Parsing
    // =========================================================================

    /// Parse a block body (statements inside braces), with error recovery.
    fn parse_block_body(&mut self) -> Result<Vec<Stmt>, ParseError> {
        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();
        // Statements inside a block are not elements of any enclosing comma list.
        let outer_list = std::mem::replace(&mut self.in_comma_list, false);

        let mut stmts = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.at_end() {
            match self.parse_stmt() {
                Ok(stmt) => stmts.push(stmt),
                Err(e) => {
                    // Record error but stay within the block
                    if !self.record_error(e) {
                        // Too many errors - skip to closing brace
                        self.skip_to_closing_brace();
                        break;
                    }
                    // Synchronize within the block - skip to next statement
                    self.synchronize_in_block();
                }
            }
            self.skip_newlines();
        }

        self.in_comma_list = outer_list;
        self.expect(&TokenKind::RBrace)?;
        Ok(stmts)
    }

    /// Synchronize within a block - skip to the next statement boundary.
    fn synchronize_in_block(&mut self) {
        while !self.at_end() {
            // Stop at block end
            if self.check(&TokenKind::RBrace) {
                return;
            }
            // Stop at statement boundaries
            if self.check(&TokenKind::Newline) || self.check(&TokenKind::Semi) {
                self.advance();
                self.skip_newlines();
                return;
            }
            // Stop before statement-starting keywords
            match self.current_kind() {
                TokenKind::Mut | TokenKind::Let | TokenKind::Const | TokenKind::Return |
                TokenKind::If | TokenKind::While | TokenKind::For |
                TokenKind::Loop | TokenKind::Match | TokenKind::Break |
                TokenKind::Continue | TokenKind::Ensure |
                TokenKind::Assert | TokenKind::Check => return,
                _ => { self.advance(); }
            }
        }
    }

    /// Skip to the next method boundary inside an extend/impl block.
    /// Tracks brace depth so nested blocks are skipped properly. Stops
    /// before `func` at depth 0 or before the closing `}` at depth 0,
    /// so the caller's loop can continue or exit normally.
    fn synchronize_to_next_method(&mut self) {
        let mut brace_depth: i32 = 0;
        while !self.at_end() {
            match self.current_kind() {
                TokenKind::LBrace => {
                    brace_depth += 1;
                    self.advance();
                }
                TokenKind::RBrace if brace_depth > 0 => {
                    brace_depth -= 1;
                    self.advance();
                }
                TokenKind::RBrace => return,
                TokenKind::Func | TokenKind::Public | TokenKind::Private
                | TokenKind::Comptime | TokenKind::Unsafe | TokenKind::At
                    if brace_depth == 0 => return,
                _ => { self.advance(); }
            }
        }
    }

    /// Skip to the closing brace of a block.
    fn skip_to_closing_brace(&mut self) {
        let mut depth = 1;
        while !self.at_end() && depth > 0 {
            match self.current_kind() {
                TokenKind::LBrace => depth += 1,
                TokenKind::RBrace => depth -= 1,
                _ => {}
            }
            if depth > 0 {
                self.advance();
            }
        }
    }

    /// Parse a statement.
    fn parse_stmt(&mut self) -> Result<Stmt, ParseError> {
        let start = self.current().span.start;

        // Check for labeled statement: `label: loop { }`
        let label = if let TokenKind::Ident(name) = self.current_kind().clone() {
            if matches!(self.peek(1), TokenKind::Colon) {
                // Check if this is actually a label (followed by loop/for/while)
                if matches!(self.peek(2), TokenKind::Loop | TokenKind::For | TokenKind::While) {
                    self.advance(); // consume identifier
                    self.advance(); // consume colon
                    Some(name)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let kind = match self.current_kind() {
            TokenKind::Mut => self.parse_mut_stmt()?,
            TokenKind::Let => self.parse_let_stmt()?,
            // Recorded, and the rest read as the `let` it was meant to be:
            // same reason as `let mut`.
            TokenKind::Const => {
                self.record_error(ParseError {
                    span: self.current().span,
                    message: "'const' is only for module-level constants".to_string(),
                    hint: Some("use 'let' for local bindings ('mut' if it needs to change)".to_string()),
                    why: None,
                });
                self.advance();
                self.parse_let_binding()?
            }
            TokenKind::Return => self.parse_return_stmt()?,
            TokenKind::Break => self.parse_break_stmt()?,
            TokenKind::Continue => self.parse_continue_stmt()?,
            // A loop ends like an `if` statement: newline, `;` or `}`.
            TokenKind::While | TokenKind::Loop | TokenKind::For => {
                let kind = match self.current_kind() {
                    TokenKind::While => self.parse_while_stmt(label)?,
                    TokenKind::Loop => self.parse_loop_stmt(label)?,
                    _ => self.parse_for_stmt(label)?,
                };
                self.expect_terminator()?;
                kind
            }
            TokenKind::Ensure => self.parse_ensure_stmt()?,
            TokenKind::Comptime => self.parse_comptime_stmt()?,
            TokenKind::Discard => self.parse_discard_stmt()?,
            TokenKind::If => {
                let expr = self.parse_if_expr()?;
                self.expect_terminator()?;
                StmtKind::Expr(expr)
            }
            TokenKind::Match => {
                let expr = self.parse_match_expr()?;
                self.expect_terminator()?;
                StmtKind::Expr(expr)
            }
            TokenKind::Using => {
                let expr = self.parse_using_block()?;
                self.expect_terminator()?;
                StmtKind::Expr(expr)
            }
            TokenKind::With => {
                let expr = self.parse_with_binding()?;
                self.expect_terminator()?;
                StmtKind::Expr(expr)
            }
            _ => {
                let bare = !self.check(&TokenKind::LParen);
                let expr = self.parse_expr()?;

                if self.match_token(&TokenKind::Eq) {
                    let value = self.parse_expr()?;
                    self.expect_terminator()?;
                    StmtKind::Assign { target: expr, value, op: None }
                } else if let Some(op) = self.match_compound_assign() {
                    let rhs = self.parse_expr()?;
                    let value = Expr {
                        id: self.next_id(),
                        kind: ExprKind::Binary {
                            op,
                            left: Box::new(expr.clone()),
                            right: Box::new(rhs),
                        },
                        span: expr.span.clone(),
                    };
                    self.expect_terminator()?;
                    StmtKind::Assign { target: expr, value, op: Some(op) }
                } else if self.field_entries && self.match_token(&TokenKind::Colon) {
                    // `(f.name): value` names the field by what `f.name`
                    // holds; a bare `x: value` names the field `x`.
                    let name = match expr.kind {
                        ExprKind::Ident(n) if bare => Expr { kind: ExprKind::String(n), ..expr },
                        kind => Expr { kind, ..expr },
                    };
                    let value = self.parse_expr()?;
                    self.match_token(&TokenKind::Comma);
                    self.expect_terminator()?;
                    StmtKind::NamedArg { name, value }
                } else {
                    self.expect_terminator()?;
                    StmtKind::Expr(expr)
                }
            }
        };

        let end = self.tokens.get(self.pos.saturating_sub(1)).map(|t| t.span.end).unwrap_or(start);
        Ok(Stmt { id: self.next_id(), kind, span: self.span(start, end) })
    }

    fn match_compound_assign(&mut self) -> Option<BinOp> {
        let op = match self.current_kind() {
            TokenKind::PlusEq => Some(BinOp::Add),
            TokenKind::MinusEq => Some(BinOp::Sub),
            TokenKind::StarEq => Some(BinOp::Mul),
            TokenKind::SlashEq => Some(BinOp::Div),
            TokenKind::PercentEq => Some(BinOp::Mod),
            TokenKind::AmpEq => Some(BinOp::BitAnd),
            TokenKind::PipeEq => Some(BinOp::BitOr),
            TokenKind::CaretEq => Some(BinOp::BitXor),
            TokenKind::LtLtEq => Some(BinOp::Shl),
            TokenKind::GtGtEq => Some(BinOp::Shr),
            _ => None,
        };
        if op.is_some() {
            self.advance();
        }
        op
    }

    /// Parse a single element in a tuple destructuring pattern.
    /// Supports names, wildcards `_`, and nested tuples `(a, b)`.
    fn parse_tuple_pat_element(&mut self) -> Result<rask_ast::stmt::TuplePat, ParseError> {
        use rask_ast::stmt::TuplePat;
        if self.match_token(&TokenKind::LParen) {
            let mut pats = Vec::new();
            loop {
                pats.push(self.parse_tuple_pat_element()?);
                if !self.list_continues(&TokenKind::RParen)? { break; }
            }
            self.skip_newlines();
            self.expect(&TokenKind::RParen)?;
            Ok(TuplePat::Nested(pats))
        } else if matches!(self.current_kind(), TokenKind::Ident(s) if s == "_") {
            self.advance();
            Ok(TuplePat::Wildcard)
        } else {
            Ok(TuplePat::Name(self.expect_ident()?))
        }
    }

    /// A let whose left side is a pattern: `let Point(x, y) = p`, and the guard
    /// `let Shape.Circle(r) = s else { return }` or `let Point as p = r else { … }`.
    /// `None` when it's a plain name, so the ordinary binding path takes over.
    ///
    /// A binding is followed by `=` or `:`, so a type name followed by `(`, `.`
    /// or `<` starts a pattern, and so does any name followed by `as`
    /// (`let string as s = v`). A lowercase name before `(` falls through on
    /// purpose: it can't be a struct, and the error it gets is the one about a
    /// missing `=`.
    fn try_parse_pattern_binding(&mut self, is_mut: bool) -> Result<Option<StmtKind>, ParseError> {
        let TokenKind::Ident(name) = &self.current().kind else { return Ok(None) };
        let starts_pattern = match self.peek(1) {
            TokenKind::As => true,
            TokenKind::LParen | TokenKind::Dot | TokenKind::Lt => Self::is_type_name(name),
            _ => false,
        };
        if !starts_pattern {
            return Ok(None);
        }
        let pattern = self.parse_pattern()?;
        self.expect(&TokenKind::Eq)?;
        let init = self.parse_expr()?;
        let else_start = self.current().span.start;
        let else_branch = if self.match_token(&TokenKind::Else) {
            Some(Box::new(self.parse_body(else_start)?))
        } else {
            None
        };
        self.expect_terminator()?;
        Ok(Some(StmtKind::LetPattern { pattern, init, is_mut, else_branch }))
    }

    /// `let sock = state is Connected else { … }` was the guard before the
    /// pattern moved to the left of `=`. Reported with the spelling that
    /// replaced it, and read as that spelling so the rest of the file parses.
    fn reject_right_side_guard(&mut self, name: String, is_mut: bool, init: Expr) -> Result<StmtKind, ParseError> {
        let ExprKind::IsPattern { expr, pattern } = init.kind else {
            unreachable!("caller checked for `is … else`")
        };
        let kw = if is_mut { "mut" } else { "let" };
        let fixed = match &pattern.kind {
            PatternKind::Ident(v) => format!("{kw} {v}({name}) = … else {{ … }}"),
            PatternKind::Constructor { name: v, fields, .. } if fields.is_empty() => {
                format!("{kw} {v}({name}) = … else {{ … }}")
            }
            PatternKind::TypePat { ty, binding } => {
                format!("{kw} {ty} as {} = … else {{ … }}", binding.as_deref().unwrap_or(&name))
            }
            _ => format!("{kw} <pattern> = … else {{ … }}"),
        };
        self.record_error(ParseError {
            span: init.span,
            message: "a guard's pattern goes on the left of `=`".to_string(),
            hint: Some(format!("`{fixed}`")),
            why: Some("the pattern names what it binds, as in `if s is Circle(r)`".to_string()),
        });
        let else_start = self.current().span.start;
        self.expect(&TokenKind::Else)?;
        let else_branch = self.parse_body(else_start)?;
        self.expect_terminator()?;
        Ok(StmtKind::LetPattern { pattern, init: *expr, is_mut, else_branch: Some(Box::new(else_branch)) })
    }

    /// `let Dot = s else { … }`: a guard whose pattern is a bare name. A
    /// capital tests a variant; a lowercase name binds anything, and the
    /// checker reports that its `else` never runs, with the `??` or `catch`
    /// that fits the value's type.
    fn parse_name_guard(&mut self, name: String, name_span: Span, is_mut: bool, init: Expr) -> Result<StmtKind, ParseError> {
        let pattern = Pattern::new(self.next_id(), PatternKind::Ident(name), name_span);
        let else_start = self.current().span.start;
        self.expect(&TokenKind::Else)?;
        let else_branch = self.parse_body(else_start)?;
        self.expect_terminator()?;
        Ok(StmtKind::LetPattern { pattern, init, is_mut, else_branch: Some(Box::new(else_branch)) })
    }

    /// `let x: i64 = e else { … }` and `let (a, b) = pair else { … }`: the
    /// left side takes every value, so the `else` can't run. Reported, and the
    /// `else` is read and dropped so the rest of the file parses.
    fn reject_typed_guard(&mut self) -> Result<(), ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::Else)?;
        let body = self.parse_body(start)?;
        self.record_error(ParseError {
            span: body.span,
            message: "this `let` always matches, so its `else` never runs".to_string(),
            hint: Some("drop the `else`; to leave on a missing value, `let x = … ?? return`".to_string()),
            why: Some("a typed name or a tuple takes every value; a guard's pattern has to be able to miss [ctrl.flow/CF14]".to_string()),
        });
        Ok(())
    }

    fn parse_mut_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::Mut)?;

        if self.match_token(&TokenKind::LParen) {
            let mut patterns = Vec::new();
            loop {
                patterns.push(self.parse_tuple_pat_element()?);
                if !self.match_token(&TokenKind::Comma) { break; }
            }
            self.expect(&TokenKind::RParen)?;
            self.expect(&TokenKind::Eq)?;
            let init = self.parse_expr()?;
            if self.check(&TokenKind::Else) {
                self.reject_typed_guard()?;
            }
            self.expect_terminator()?;
            return Ok(StmtKind::MutTuple { patterns, init });
        }

        if let Some(stmt) = self.try_parse_pattern_binding(true)? {
            return Ok(stmt);
        }

        let name_span = self.current().span;
        let name = self.expect_ident()?;
        let ty = if self.match_token(&TokenKind::Colon) { Some(self.parse_type_name()?) } else { None };
        self.expect(&TokenKind::Eq)?;
        let init = self.parse_expr()?;
        if matches!(init.kind, ExprKind::IsPattern { .. }) && self.check(&TokenKind::Else) {
            return self.reject_right_side_guard(name, true, init);
        }
        if self.check(&TokenKind::Else) {
            if ty.is_none() {
                return self.parse_name_guard(name, name_span, true, init);
            }
            self.reject_typed_guard()?;
        }
        self.expect_terminator()?;
        Ok(StmtKind::Mut { name, name_span, ty, init })
    }

    fn parse_let_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::Let)?;

        // Catch Rust muscle memory: `let mut x = ...`. The error is recorded
        // and the statement is read as the `mut x = ...` it was meant to be,
        // so `x` is still declared. Giving up on the statement left its tail
        // to be re-read as a new one, and every later use of `x` reported
        // "undefined symbol" on top of the one real mistake.
        if self.check(&TokenKind::Mut) {
            self.record_error(ParseError {
                span: self.current().span,
                message: "'let mut' is not Rask".to_string(),
                hint: Some("'mut x = ...' declares a rebindable binding — drop the 'let'".to_string()),
                why: None,
            });
            return self.parse_mut_stmt();
        }

        self.parse_let_binding()
    }

    /// What follows `let`.
    fn parse_let_binding(&mut self) -> Result<StmtKind, ParseError> {
        if self.match_token(&TokenKind::LParen) {
            let mut patterns = Vec::new();
            loop {
                patterns.push(self.parse_tuple_pat_element()?);
                if !self.match_token(&TokenKind::Comma) { break; }
            }
            self.expect(&TokenKind::RParen)?;
            self.expect(&TokenKind::Eq)?;
            let init = self.parse_expr()?;
            if self.check(&TokenKind::Else) {
                self.reject_typed_guard()?;
            }
            self.expect_terminator()?;
            return Ok(StmtKind::LetTuple { patterns, init });
        }

        if let Some(stmt) = self.try_parse_pattern_binding(false)? {
            return Ok(stmt);
        }

        let name_span = self.current().span;
        let name = self.expect_ident()?;
        let ty = if self.match_token(&TokenKind::Colon) { Some(self.parse_type_name()?) } else { None };
        self.expect(&TokenKind::Eq)?;
        let init = self.parse_expr()?;
        if matches!(init.kind, ExprKind::IsPattern { .. }) && self.check(&TokenKind::Else) {
            return self.reject_right_side_guard(name, false, init);
        }
        if self.check(&TokenKind::Else) {
            if ty.is_none() {
                return self.parse_name_guard(name, name_span, false, init);
            }
            self.reject_typed_guard()?;
        }
        self.expect_terminator()?;
        Ok(StmtKind::Let { name, name_span, ty, init })
    }

    fn parse_discard_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::Discard)?;
        let name_start = self.current().span.start;
        let name = self.expect_ident()?;
        let name_end = self.tokens.get(self.pos.saturating_sub(1)).map(|t| t.span.end).unwrap_or(name_start);
        self.expect_terminator()?;
        Ok(StmtKind::Discard {
            name,
            name_span: self.span(name_start, name_end),
        })
    }

    fn parse_return_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::Return)?;
        let value = if self.check(&TokenKind::Newline) || self.check(&TokenKind::Semi) || self.check(&TokenKind::RBrace) {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect_terminator()?;
        Ok(StmtKind::Return(value))
    }

    fn parse_break_stmt(&mut self) -> Result<StmtKind, ParseError> {
        let kind = self.parse_break_after_keyword()?;
        self.expect_terminator()?;
        Ok(kind)
    }

    /// True where a statement ends: a terminator, or a closing brace / comma
    /// that belongs to whatever encloses it.
    fn at_stmt_end(&self) -> bool {
        self.check(&TokenKind::Newline)
            || self.check(&TokenKind::Semi)
            || self.at_end()
            || self.check(&TokenKind::RBrace)
            || self.check(&TokenKind::Comma)
    }

    /// Parse everything after the `break` keyword. Does not consume the
    /// terminator — a match arm (`Done => break x,`) ends at the comma.
    ///
    /// ```text
    /// break              → no label, no value
    /// break label        → label, no value
    /// break expr         → no label, value
    /// break label expr   → label, value
    /// ```
    ///
    /// `break ident` reads either way, so the enclosing labels decide: a name
    /// that labels a loop we're inside is a label, anything else is a value.
    /// Guessing from the next token instead used to make `break total` a jump
    /// to a nonexistent label, which left the loop's value type with nothing to
    /// unify against (#620).
    fn parse_break_after_keyword(&mut self) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::Break)?;

        if self.at_stmt_end() {
            return Ok(StmtKind::Break { label: None, value: None });
        }

        if let TokenKind::Ident(name) = self.current_kind().clone() {
            if self.loop_labels.contains(&name) {
                self.advance();
                let value = if self.at_stmt_end() || !self.is_expr_start() {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                return Ok(StmtKind::Break { label: Some(name), value });
            }
        }

        if self.is_expr_start() {
            let value = self.parse_expr()?;
            return Ok(StmtKind::Break { label: None, value: Some(value) });
        }
        // `break` followed by non-expr token (e.g., comma in match arms)
        Ok(StmtKind::Break { label: None, value: None })
    }

    /// Parse a loop body with `label` in scope, so `break ident` inside it can
    /// tell a label from a value. Nested loops see it too — the label stays up
    /// for the whole body.
    fn parse_loop_body(&mut self, label: &Option<String>) -> Result<Vec<Stmt>, ParseError> {
        if let Some(l) = label {
            self.loop_labels.push(l.clone());
        }
        let body = self.parse_body_stmts();
        if label.is_some() {
            self.loop_labels.pop();
        }
        body
    }

    fn parse_continue_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::Continue)?;
        let label = if let TokenKind::Ident(name) = self.current_kind().clone() {
            self.advance();
            Some(name)
        } else {
            None
        };
        self.expect_terminator()?;
        Ok(StmtKind::Continue(label))
    }

    /// `@embed_file("path")`, the one `@name(…)` written as an expression.
    /// The path is a plain literal (ctrl.comptime/CT40): the file is read
    /// before the program is checked, so nothing computed can name it.
    fn parse_embed_file(&mut self, start: usize) -> Result<Expr, ParseError> {
        self.advance();
        let name_span = self.current().span;
        let name = match self.current_kind() {
            TokenKind::Ident(n) => n.clone(),
            _ => String::new(),
        };
        if name != "embed_file" {
            return Err(ParseError {
                span: name_span,
                message: if name.is_empty() {
                    "expected an expression, found `@`".to_string()
                } else {
                    format!("`@{name}` isn't an expression")
                },
                hint: Some("the one `@` form an expression can be is `@embed_file(\"path\")`".to_string()),
                why: Some("an `@name` elsewhere is an annotation, and goes on the line before a declaration".to_string()),
            });
        }
        self.advance();
        self.expect(&TokenKind::LParen)?;
        let path = match self.current_kind() {
            TokenKind::String(s, _) if !s.contains('{') && !s.contains('}') => s.clone(),
            _ => {
                return Err(ParseError {
                    span: self.current().span,
                    message: "`@embed_file` takes the path as a string literal".to_string(),
                    hint: Some("write the path out: `@embed_file(\"data/world.json\")`".to_string()),
                    why: Some(
                        "the file is read when the program compiles, so its path has to be known \
                         then; one computed at run time would name a file the build never saw \
                         [ctrl.comptime/CT40]"
                            .to_string(),
                    ),
                });
            }
        };
        self.advance();
        self.expect(&TokenKind::RParen)?;
        let end = self.tokens[self.pos - 1].span.end;
        Ok(Expr { id: self.next_id(), kind: ExprKind::EmbedFile { path, contents: None }, span: self.span(start, end) })
    }

    fn is_expr_start(&self) -> bool {
        matches!(
            self.current_kind(),
            TokenKind::Int(_, _) | TokenKind::Float(_, _) | TokenKind::String(..) | TokenKind::Bytes(_) | TokenKind::Bool(_)
                | TokenKind::Ident(_) | TokenKind::LParen | TokenKind::LBrace | TokenKind::LBracket
                | TokenKind::If | TokenKind::Match | TokenKind::With
                | TokenKind::Select | TokenKind::SelectPriority
                | TokenKind::Minus | TokenKind::Bang | TokenKind::Pipe | TokenKind::Try
                | TokenKind::Take
                | TokenKind::Amp | TokenKind::Star | TokenKind::Tilde
                | TokenKind::None | TokenKind::At
        )
    }

    fn parse_while_stmt(&mut self, label: Option<String>) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::While)?;

        let cond = self.parse_expr_no_braces()?;

        if let ExprKind::IsPattern { expr: scrutinee, pattern } = cond.kind {
            let body = self.parse_loop_body(&label)?;
            return Ok(StmtKind::WhileLet { label, pattern, expr: *scrutinee, body });
        }

        let body = self.parse_loop_body(&label)?;
        Ok(StmtKind::While { label, cond, body })
    }

    fn parse_loop_stmt(&mut self, label: Option<String>) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::Loop)?;
        let body = self.parse_loop_body(&label)?;
        Ok(StmtKind::Loop { label, body })
    }

    fn parse_for_stmt(&mut self, label: Option<String>) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::For)?;

        let mutate = self.match_token(&TokenKind::MutateKw);

        let binding = if self.match_token(&TokenKind::LParen) {
            let mut names = Vec::new();
            loop {
                names.push(self.expect_ident()?);
                if !self.match_token(&TokenKind::Comma) { break; }
            }
            self.expect(&TokenKind::RParen)?;
            ForBinding::Tuple(names)
        } else {
            let name = self.expect_ident()?;
            // `for k, v in m` — the two-name form written without parentheses.
            // Left to `expect(In)` this came out as "Expected 'in', found ','",
            // which says nothing about the spelling that does work (#738).
            if self.check(&TokenKind::Comma) {
                let second = match self.peek(1) {
                    TokenKind::Ident(n) => n.clone(),
                    _ => "value".to_string(),
                };
                let mutate_kw = if mutate { "mutate " } else { "" };
                return Err(ParseError {
                    span: self.current().span,
                    message: "two-name iteration needs parentheses".to_string(),
                    hint: Some(format!("for {}({}, {}) in …", mutate_kw, name, second)),
                    why: None,
                }
                .with_why(
                    "one `for` binding is one name; a key and its value are a pair, \
                     and the parentheses are what say so [ctrl.loops/LP13]",
                ));
            }
            ForBinding::Single(name)
        };

        self.expect(&TokenKind::In)?;
        let iter = self.parse_expr_no_braces()?;
        let body = self.parse_loop_body(&label)?;
        Ok(StmtKind::For { label, binding, mutate, iter, body })
    }

    fn parse_ensure_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::Ensure)?;
        let body = if self.check(&TokenKind::LBrace) {
            self.parse_block_body()?
        } else {
            let expr = self.parse_expr()?;
            let span = expr.span.clone();
            vec![Stmt { id: self.next_id(), kind: StmtKind::Expr(expr), span }]
        };

        let else_handler = if self.check(&TokenKind::Else) {
            self.advance();
            self.expect(&TokenKind::Pipe)?;
            let name = self.expect_ident()?;
            self.expect(&TokenKind::Pipe)?;
            let handler = if self.check(&TokenKind::LBrace) {
                self.parse_block_body()?
            } else {
                let expr = self.parse_expr()?;
                let span = expr.span.clone();
                vec![Stmt { id: self.next_id(), kind: StmtKind::Expr(expr), span }]
            };
            Some((name, handler))
        } else {
            None
        };

        self.expect_terminator()?;
        Ok(StmtKind::Ensure { body, else_handler })
    }

    fn parse_comptime_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.expect(&TokenKind::Comptime)?;

        // CT48: `comptime for` — compile-time loop unrolling
        if self.check(&TokenKind::For) {
            self.advance();
            let binding = if self.match_token(&TokenKind::LParen) {
                let mut names = Vec::new();
                loop {
                    names.push(self.expect_ident()?);
                    if !self.match_token(&TokenKind::Comma) { break; }
                }
                self.expect(&TokenKind::RParen)?;
                ForBinding::Tuple(names)
            } else {
                ForBinding::Single(self.expect_ident()?)
            };
            self.expect(&TokenKind::In)?;
            let iter = self.parse_expr_no_braces()?;
            let body = self.parse_body_stmts()?;
            return Ok(StmtKind::ComptimeFor { binding, iter, body });
        }

        // CT1: `comptime mut x = expr` — the *expression* runs at compile time
        // and `x` is an ordinary local of the enclosing scope.
        //
        // There was no case for it, so it fell through to the block form below
        // and parsed as `comptime { mut x = expr }`. The declaration landed
        // inside that implicit block and died with it: the name was invisible
        // to the next statement, and an unused one was accepted in silence. A
        // used one blamed the *use* — "undefined symbol: `doubled`, check
        // spelling or add an import" — with nothing pointing at the
        // declaration that never happened (#1220).
        if self.check(&TokenKind::Mut) || self.check(&TokenKind::Let) {
            let mut decl = self.parse_stmt()?;
            match &mut decl.kind {
                StmtKind::Mut { init, .. } | StmtKind::Let { init, .. } => {
                    let span = init.span.clone();
                    let inner = std::mem::replace(
                        init,
                        Expr { id: self.next_id(), kind: ExprKind::None, span: span.clone() },
                    );
                    let stmt = Stmt {
                        id: self.next_id(),
                        kind: StmtKind::Expr(inner),
                        span: span.clone(),
                    };
                    *init = Expr {
                        id: self.next_id(),
                        kind: ExprKind::Comptime { body: vec![stmt] },
                        span,
                    };
                }
                // A destructuring or anything else after `comptime` keeps the
                // block reading rather than being silently reinterpreted.
                _ => return Ok(StmtKind::Comptime(vec![decl])),
            }
            return Ok(decl.kind);
        }

        let body = if self.check(&TokenKind::LBrace) {
            self.parse_block_body()?
        } else {
            let stmt = self.parse_stmt()?;
            if let StmtKind::Expr(e @ Expr { kind: ExprKind::If { .. }, .. }) = stmt.kind {
                return Ok(StmtKind::ComptimeIf(e));
            }
            vec![stmt]
        };
        Ok(StmtKind::Comptime(body))
    }

    // =========================================================================
    // Expression Parsing (Pratt Parser)
    // =========================================================================

    pub fn parse_expr(&mut self) -> Result<Expr, ParseError> {
        self.parse_expr_bp(0)
    }

    /// Disallow brace-started constructs in control flow conditions.
    fn parse_expr_no_braces(&mut self) -> Result<Expr, ParseError> {
        let old = self.allow_brace_expr;
        self.allow_brace_expr = false;
        let result = self.parse_expr_bp(0);
        self.allow_brace_expr = old;
        result
    }

    /// The right side of `??` or the body of `catch` — a value or a divergence
    /// (`return` / `break` / `continue`; `panic(…)` is an ordinary call whose
    /// type is Never). `min_bp` is 0 for a greedy `catch` body, the operator's
    /// right binding power for `??`.
    ///
    /// ER45a: a *diverging* right side inside a comma list reads ambiguously —
    /// the comma could end the exit or continue the list — so it needs parens.
    fn parse_fallback_body(&mut self, min_bp: u8) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        let diverges = matches!(
            self.current_kind(),
            TokenKind::Return | TokenKind::Break | TokenKind::Continue
        );
        if diverges && self.in_comma_list {
            return Err(ParseError {
                span: self.current().span,
                message: "a `return`/`break`/`continue` fallback inside a comma list needs parens"
                    .to_string(),
                hint: Some(
                    "wrap the whole fallback: `f((x ?? return e), y)` — otherwise the comma \
                     could belong to either the exit or the list"
                        .to_string(),
                ),
                why: None,
            });
        }
        if diverges {
            // Statement keywords aren't expressions; wrap in a block, whose type is Never.
            return self.parse_inline_block(start);
        }
        let saved = std::mem::replace(&mut self.in_comma_list, false);
        let body = self.parse_expr_bp(min_bp);
        self.in_comma_list = saved;
        body
    }

    /// The `<binder> => <body>` of a `catch`. The binder is mandatory (ER14);
    /// `catch <expr>` names both spellings instead of silently swallowing.
    fn parse_catch_clause(
        &mut self,
        catch_span: rask_ast::Span,
    ) -> Result<rask_ast::expr::CatchClause, ParseError> {
        let binder = match self.current_kind().clone() {
            TokenKind::Ident(name) if self.peek(1) == &TokenKind::FatArrow => {
                self.advance();
                name
            }
            _ => {
                return Err(ParseError {
                    span: catch_span,
                    message: "`catch` needs a binder".to_string(),
                    hint: Some(
                        "write `catch e => value` to use the error, or `catch _ => value` to \
                         drop it — there is no bare-value form, so an error is never swallowed \
                         silently"
                            .to_string(),
                    ),
                    why: Some(
                        "a fallback is the one form here that can destroy information. `??` \
                         discards a `none`, which carried nothing; `catch` discards or \
                         transforms an error, which carried a payload someone should \
                         look at. So the binder is what makes the second one legible — \
                         `catch _ =>` is the spelling for \"an error dies here\", and it \
                         greps [type.errors/ER14]"
                            .to_string(),
                    ),
                });
            }
        };
        self.expect(&TokenKind::FatArrow)?;
        // Greedy, like a match-arm body: `a catch _ => b catch _ => c` right-nests.
        let body = self.parse_fallback_body(0)?;
        Ok(rask_ast::expr::CatchClause { binder, body: Box::new(body) })
    }

    /// The phrase verbs are gone (CV5–CV10 deleted), so point at the method
    /// that replaced each one rather than failing on a stray word.
    ///
    /// The mapping isn't one-to-one, which is why this says what to write
    /// instead of suggesting a rename: `try convert to T` gave a `T?` and
    /// `to<T>()` gives a result, and the single `float to int` form became
    /// three verbs that each name what happens to the fraction.
    fn try_parse_convert_suffix(
        &mut self,
        lhs: Expr,
        _start: usize,
    ) -> Result<Result<Expr, Expr>, ParseError> {
        let (words, hint) = if self.peek_is_word(0, "truncate") && self.peek_is_word(1, "to") {
            ("truncate to T", "write `x.wrap<T>()` — it keeps the low bits, integers only")
        } else if self.peek_is_word(0, "saturate") && self.peek_is_word(1, "to") {
            ("saturate to T", "write `x.clamp<T>()` — it pins to the target's range, integers only")
        } else if self.peek_is_word(0, "float")
            && self.peek_is_word(1, "to")
            && self.peek_is_word(2, "int")
        {
            (
                "float to int T",
                "say what happens to the fraction: `x.round<T>()`, `x.floor<T>()` or \
                 `x.ceil<T>()`, or `x.to<T>()` if there shouldn't be one. All of them \
                 answer `T or ConvertError`, so add `!` to assert it fits",
            )
        } else {
            // Not a conversion suffix — hand the lhs back untouched.
            return Ok(Err(lhs));
        };
        Err(self.phrase_conversion_removed(words, hint))
    }

    /// The error every deleted conversion phrase produces.
    fn phrase_conversion_removed(&self, words: &str, hint: &str) -> ParseError {
        ParseError {
            span: self.current().span,
            message: format!("`{}` is no longer a conversion", words),
            hint: Some(hint.to_string()),
            why: Some(
                "the phrase verbs were replaced by six methods, because the policy set is \
                 open and grammar can't be — adding `floor` and `ceil` costs one row each \
                 [type.primitives/CV11-CV16]"
                    .to_string(),
            ),
        }
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        let mut lhs = self.parse_prefix()?;

        loop {
            if self.check(&TokenKind::Newline)
                && (self.peek_past_newlines_is_postfix() || self.peek_past_newlines_is_infix())
            {
                self.skip_newlines();
            }

            if let Some(bp) = self.postfix_bp() {
                if bp < min_bp { break; }
                lhs = self.parse_postfix(lhs)?;
                continue;
            }

            if self.check(&TokenKind::As) {
                // Tighter than every binary operator, looser than prefix and
                // postfix (type.operators/P4). 22 is exactly that slot: it clears
                // multiplicative's right power (22, so the cast wins inside
                // `a * b as T`) and stays under `PREFIX_BP` (23, so `-a as T` is
                // `(-a) as T`).
                //
                // `as` used to sit at 21, which is multiplicative's *left* power —
                // so it bound looser than `* / %` and tighter than `+ -`, and
                // `a / b as f64` and `a + b as f64` grouped differently. That's the
                // kind of rule that only shows up as a bug: it cost
                // `examples/sensor_processor.rk` a reading of 2200.02 °C instead
                // of 22.02 (#817).
                let bp = binding::CAST;
                if bp < min_bp { break; }
                self.advance();
                let ty = self.parse_type_name()?;
                let end = self.tokens[self.pos - 1].span.end;
                lhs = Expr {
                    id: self.next_id(),
                    kind: ExprKind::Cast { expr: Box::new(lhs), ty },
                    span: self.span(start, end),
                };
                continue;
            }

            // Lossy conversion suffixes (CV5/CV6/CV8/CV9) bind like `as` (bp 22).
            if (self.peek_is_word(0, "truncate")
                || self.peek_is_word(0, "saturate")
                || self.peek_is_word(0, "float"))
                && binding::CAST >= min_bp
            {
                match self.try_parse_convert_suffix(lhs, start)? {
                    Ok(converted) => {
                        lhs = converted;
                        continue;
                    }
                    Err(orig) => {
                        // `float`/`truncate`/`saturate` used as a plain identifier —
                        // not a conversion. Restore and fall through.
                        lhs = orig;
                    }
                }
            }

            // Pattern test: expr is Pattern (evaluates to bool)
            if self.check(&TokenKind::Is) {
                let bp = binding::IS;
                if bp < min_bp { break; }
                self.advance();
                let pattern = self.parse_pattern()?;
                let end = self.tokens[self.pos - 1].span.end;
                lhs = Expr {
                    id: self.next_id(),
                    kind: ExprKind::IsPattern { expr: Box::new(lhs), pattern },
                    span: self.span(start, end),
                };
                continue;
            }

            if let Some((l_bp, r_bp)) = self.infix_bp() {
                if l_bp < min_bp { break; }

                if self.check(&TokenKind::QuestionQuestion) {
                    self.advance();
                    // OPT11: the right side is a value or any divergence —
                    // `x ?? return y`, `?? break`, `?? continue`, `?? panic(…)`.
                    let default = self.parse_fallback_body(r_bp)?;
                    let end = default.span.end;
                    lhs = Expr {
                        id: self.next_id(),
                        kind: ExprKind::NullCoalesce {
                            value: Box::new(lhs),
                            default: Box::new(default),
                        },
                        span: self.span(start, end),
                    };
                    continue;
                }

                // ER14: `r catch e => body` / `r catch _ => body`. Left side
                // groups at level 7 like `??`; the body is greedy to the right,
                // so a `catch` chain right-nests without parens.
                if self.check(&TokenKind::Catch) {
                    let catch_span = self.current().span;
                    self.advance();
                    let clause = self.parse_catch_clause(catch_span)?;
                    let end = clause.body.span.end;
                    lhs = Expr {
                        id: self.next_id(),
                        kind: ExprKind::Catch { value: Box::new(lhs), clause },
                        span: self.span(start, end),
                    };
                    continue;
                }

                if self.check(&TokenKind::DotDot) || self.check(&TokenKind::DotDotEq) {
                    let inclusive = self.check(&TokenKind::DotDotEq);
                    self.advance();
                    let end_expr = if self.is_expr_start() {
                        Some(Box::new(self.parse_expr_bp(r_bp)?))
                    } else {
                        None
                    };
                    let end = end_expr.as_ref().map(|e| e.span.end).unwrap_or(self.tokens[self.pos - 1].span.end);
                    lhs = Expr {
                        id: self.next_id(),
                        kind: ExprKind::Range {
                            start: Some(Box::new(lhs)),
                            end: end_expr,
                            inclusive,
                        },
                        span: self.span(start, end),
                    };
                    continue;
                }

                let op_tok = self.current_kind().clone();
                let op_span = self.current().span;
                let op = self.parse_binop()?;
                self.skip_newlines();
                let rhs_start = self.current().span.start;
                let rhs = self.parse_expr_bp(r_bp)?;
                let end = rhs.span.end;
                // P5: there is no paren node, but a parenthesized operand's
                // span starts after its `(`, so an operand that starts where
                // its side of the operator does was written bare.
                let bare = |e: &Expr, at: usize| match &e.kind {
                    ExprKind::Binary { op, .. } if e.span.start == at => Some(*op),
                    _ => None,
                };
                if let Some(inner) = bare(&lhs, start).filter(|i| op.mixes_with(*i)) {
                    return Err(mixed_operators(op_span, inner, op, true));
                }
                if let Some(inner) = bare(&rhs, rhs_start).filter(|i| op.mixes_with(*i)) {
                    return Err(mixed_operators(op_span, inner, op, false));
                }
                lhs = Expr {
                    id: self.next_id(),
                    kind: ExprKind::Binary { op, left: Box::new(lhs), right: Box::new(rhs) },
                    span: self.span(start, end),
                };

                // P2: comparisons don't chain. `a < b < c` reads as three
                // related facts and means `(a < b) < c` — comparing a bool
                // against `c`. Rask's `bool` is orderable, so when `c` is a
                // bool that even type-checks and runs, quietly answering the
                // wrong question; when it isn't, the error talks about types
                // instead of about the chain. Catching it here means the
                // message can name what was written.
                //
                // Only an unparenthesized chain trips this: `(a < b) == c`
                // parses its `<` inside the group, so this loop never sees two
                // comparisons in a row.
                if is_comparison_tok(&op_tok) {
                    if let Some(next) = Some(self.current_kind().clone()).filter(is_comparison_tok) {
                        return Err(ParseError {
                            span: self.current().span,
                            message: format!(
                                "comparisons don't chain — `{}` follows a comparison",
                                tok_text(&next),
                            ),
                            hint: Some(format!(
                                "say both halves: `a {} b && b {} c` — or parenthesize if you meant to compare the bool: `(a {} b) {} c`",
                                tok_text(&op_tok), tok_text(&next),
                                tok_text(&op_tok), tok_text(&next),
                            )),
                            why: Some("`a < b < c` groups as `(a < b) < c`, which compares a bool against `c` — rarely what anyone means, and `bool` is orderable so it can silently type-check [type.operators/P2]".to_string()),
                        });
                    }
                }
                continue;
            }

            break;
        }

        Ok(lhs)
    }

    /// `a.b.c` as its segments, when the expression is nothing but names.
    fn name_path(expr: &Expr) -> Option<Vec<String>> {
        match &expr.kind {
            ExprKind::Ident(name) => Some(vec![name.clone()]),
            ExprKind::Field { object, field, .. } => {
                let mut path = Self::name_path(object)?;
                path.push(field.clone());
                Some(path)
            }
            _ => None,
        }
    }

    fn parse_prefix(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;

        match self.current_kind().clone() {
            TokenKind::Int(n, suffix) => {
                self.advance();
                Ok(Expr { id: self.next_id(), kind: ExprKind::Int(n, suffix.clone()), span: self.span(start, self.tokens[self.pos - 1].span.end) })
            }
            TokenKind::Float(n, suffix) => {
                self.advance();
                Ok(Expr { id: self.next_id(), kind: ExprKind::Float(n, suffix.clone()), span: self.span(start, self.tokens[self.pos - 1].span.end) })
            }
            TokenKind::String(s, positions) => {
                self.advance();
                let str_span = self.span(start, self.tokens[self.pos - 1].span.end);
                Ok(self.string_literal(&s, &positions, str_span))
            }
            TokenKind::Bytes(b) => {
                self.advance();
                Ok(Expr { id: self.next_id(), kind: ExprKind::Bytes(b), span: self.span(start, self.tokens[self.pos - 1].span.end) })
            }
            TokenKind::At => self.parse_embed_file(start),
            TokenKind::Char(c) => {
                self.advance();
                Ok(Expr { id: self.next_id(), kind: ExprKind::Char(c), span: self.span(start, self.tokens[self.pos - 1].span.end) })
            }
            TokenKind::Bool(b) => {
                self.advance();
                Ok(Expr { id: self.next_id(), kind: ExprKind::Bool(b), span: self.span(start, self.tokens[self.pos - 1].span.end) })
            }

            TokenKind::None => {
                self.advance();
                let end = self.tokens[self.pos - 1].span.end;
                // OPT3: dedicated absent literal, not the `None` enum variant.
                Ok(Expr { id: self.next_id(), kind: ExprKind::None, span: self.span(start, end) })
            }

            TokenKind::Ident(name) => {
                self.advance();
                let name_span = self.prev_span();

                // `spawn { … }` — a task block (conc.async/S1).
                if name == "spawn" && self.allow_brace_expr && self.check(&TokenKind::LBrace) {
                    return self.parse_spawn_block(SpawnTarget::Green, None, Vec::new(), start);
                }

                // Labeled loop/for/while expression: `label: loop { ... }`
                if self.check(&TokenKind::Colon)
                    && matches!(self.peek(1), TokenKind::Loop | TokenKind::For | TokenKind::While)
                {
                    self.advance(); // consume ':'
                    let label = Some(name);
                    match self.current_kind() {
                        TokenKind::Loop => {
                            self.advance();
                            let body = self.parse_loop_body(&label)?;
                            let end = self.tokens[self.pos - 1].span.end;
                            return Ok(Expr {
                                id: self.next_id(),
                                kind: ExprKind::Loop { label, body },
                                span: self.span(start, end),
                            });
                        }
                        _ => {
                            return Err(ParseError::not_implemented(
                                "labeled for/while expressions",
                                "only labeled `loop` expressions are supported",
                                self.span(start, self.current().span.end),
                            ));
                        }
                    }
                }

                let mut type_args: Vec<TypeExpr> = Vec::new();

                // Parse generic arguments: ident<T>(...), Type<T>.method(), Type<T> { ... }
                if self.check(&TokenKind::Lt) {
                    // Any identifier can have generic args when followed by `(`
                    let is_generic_call = self.looks_like_generic_method_call();
                    // Only type names (uppercase) can have static methods or struct literals
                    let is_static_method = Self::is_type_name(&name)
                        && self.looks_like_generic_type_with_static_method();
                    // `Pair<i64> { a: 1 }`, for the braces error below.
                    let is_brace_struct = Self::is_type_name(&name)
                        && self.allow_brace_expr
                        && self
                            .generic_args_end()
                            .is_some_and(|after| self.brace_struct_literal_at(after - self.pos));
                    if is_generic_call || is_static_method || is_brace_struct {
                        self.advance(); // consume '<'
                        loop {
                            type_args.push(self.parse_type_name()?);
                            if !self.match_token(&TokenKind::Comma) {
                                break;
                            }
                        }
                        self.expect_gt_in_generic()?;
                    }
                }

                let end = self.tokens[self.pos - 1].span.end;

                if Self::is_type_name(&name) && self.allow_brace_expr && self.looks_like_brace_struct_literal() {
                    return self.parse_brace_struct_literal(name, name_span, type_args, start, end);
                }

                if type_args.is_empty() {
                    Ok(Expr { id: self.next_id(), kind: ExprKind::Ident(name), span: self.span(start, end) })
                } else {
                    Ok(Expr {
                        id: self.next_id(),
                        kind: ExprKind::GenericName { name, name_span, type_args },
                        span: self.span(start, end),
                    })
                }
            }

            TokenKind::Minus => {
                self.advance();
                let operand = self.parse_expr_bp(Self::PREFIX_BP)?;
                // A parenthesized operand hands back the inner expression, so
                // its span stops before the `)`. Taking the last consumed token
                // instead keeps the prefix expression's own span balanced —
                // `-(3)` was spanning `-(3`, and the formatter, which echoes a
                // literal's source text, printed exactly that (#805).
                let end = self.tokens[self.pos - 1].span.end;
                // `-N` is one literal, not a negation of `N`. Folding the sign
                // in here is what lets `i64::MIN` be written: the lexer sees
                // 9223372036854775808 on its own, which only fits `u64`, so
                // leaving the `-` as an operator asked for `neg` on a `u64`.
                // A float literal folds its sign the same way, so `-3.5` is the
                // literal a type built from literals sees (type.primitives/L9),
                // not `neg` on one. Every float type is signed, so every
                // suffix folds.
                if let ExprKind::Float(v, suffix) = operand.kind {
                    let kind = ExprKind::Float(-v, suffix);
                    return Ok(Expr { id: self.next_id(), kind, span: self.span(start, end) });
                }
                if let ExprKind::Int(v, suffix) = operand.kind {
                    match suffix {
                        None => {
                            let kind = ExprKind::Int(-v, None);
                            return Ok(Expr { id: self.next_id(), kind, span: self.span(start, end) });
                        }
                        // Only the lexer's "too big for the last type" markers
                        // fold; an explicitly written `u64` keeps meaning `u64`.
                        // Negating moves the literal down one band: what needed
                        // `u64` for its magnitude needs `i64` or `i128` once
                        // it's negative.
                        Some(IntSuffix::U64ByMagnitude) => {
                            // `-9223372036854775808` is `i64::MIN`, the one
                            // value that fits going down but not going up.
                            let kind = if v == -i128::from(i64::MIN) {
                                ExprKind::Int(i128::from(i64::MIN), None)
                            } else {
                                ExprKind::Int(-v, Some(IntSuffix::I128ByMagnitude))
                            };
                            return Ok(Expr { id: self.next_id(), kind, span: self.span(start, end) });
                        }
                        Some(IntSuffix::I128ByMagnitude) => {
                            let kind = ExprKind::Int(-v, Some(IntSuffix::I128ByMagnitude));
                            return Ok(Expr { id: self.next_id(), kind, span: self.span(start, end) });
                        }
                        // Above `i128::MAX` the token carries a bit pattern.
                        // `i128::MIN` is exactly that bit pattern, so it's the
                        // only one a `-` can rescue.
                        Some(IntSuffix::U128ByMagnitude) => {
                            if v == i128::MIN {
                                let kind = ExprKind::Int(i128::MIN, Some(IntSuffix::I128ByMagnitude));
                                return Ok(Expr { id: self.next_id(), kind, span: self.span(start, end) });
                            }
                            return Err(ParseError {
                                span: self.span(start, end),
                                message: format!("integer literal `-{}` is too small for `i128`", v as u128),
                                hint: Some(format!("the smallest `i128` is {}", i128::MIN)),
                                why: Some(
                                    "a negative literal has to land in a signed type, and `i128` is \
                                     the widest one"
                                        .to_string(),
                                ),
                            });
                        }
                        Some(_) => {}
                    }
                    let operand = Expr { id: self.next_id(), kind: ExprKind::Int(v, suffix), span: operand.span };
                    let kind = ExprKind::Unary { op: UnaryOp::Neg, operand: Box::new(operand) };
                    return Ok(Expr { id: self.next_id(), kind, span: self.span(start, end) });
                }
                Ok(Expr { id: self.next_id(), kind: ExprKind::Unary { op: UnaryOp::Neg, operand: Box::new(operand) }, span: self.span(start, end) })
            }
            TokenKind::Bang => {
                self.advance();
                let operand = self.parse_expr_bp(Self::PREFIX_BP)?;
                // A parenthesized operand hands back the inner expression, so
                // its span stops before the `)`. Taking the last consumed token
                // instead keeps the prefix expression's own span balanced —
                // `-(3)` was spanning `-(3`, and the formatter, which echoes a
                // literal's source text, printed exactly that (#805).
                let end = self.tokens[self.pos - 1].span.end;
                // OPT17/ER26: `!x?` is forbidden — prefix `!` with suffix `?`
                // fights the parse. `!` on a plain bool is still fine.
                if matches!(operand.kind, ExprKind::IsPresent { .. }) {
                    return Err(ParseError {
                        span: self.span(start, end),
                        message: "cannot negate `?` with prefix `!`".to_string(),
                        // OPT16: absence has its own spelling; `r is E` tests a result.
                        hint: Some("use `x is none` for an optional, `r is E` for a result".to_string()),
                        why: None,
                    });
                }
                Ok(Expr { id: self.next_id(), kind: ExprKind::Unary { op: UnaryOp::Not, operand: Box::new(operand) }, span: self.span(start, end) })
            }
            TokenKind::Tilde => {
                self.advance();
                let operand = self.parse_expr_bp(Self::PREFIX_BP)?;
                // A parenthesized operand hands back the inner expression, so
                // its span stops before the `)`. Taking the last consumed token
                // instead keeps the prefix expression's own span balanced —
                // `-(3)` was spanning `-(3`, and the formatter, which echoes a
                // literal's source text, printed exactly that (#805).
                let end = self.tokens[self.pos - 1].span.end;
                Ok(Expr { id: self.next_id(), kind: ExprKind::Unary { op: UnaryOp::BitNot, operand: Box::new(operand) }, span: self.span(start, end) })
            }
            // `&x`: the raw address of a variable, field or element
            // (mem.unsafe). Making one is safe; reading through it isn't.
            TokenKind::Amp => {
                self.advance();
                let operand = self.parse_expr_bp(Self::PREFIX_BP)?;
                let end = self.tokens[self.pos - 1].span.end;
                Ok(Expr { id: self.next_id(), kind: ExprKind::Unary { op: UnaryOp::Ref, operand: Box::new(operand) }, span: self.span(start, end) })
            }
            TokenKind::Star => {
                self.advance();
                let operand = self.parse_expr_bp(Self::PREFIX_BP)?;
                // A parenthesized operand hands back the inner expression, so
                // its span stops before the `)`. Taking the last consumed token
                // instead keeps the prefix expression's own span balanced —
                // `-(3)` was spanning `-(3`, and the formatter, which echoes a
                // literal's source text, printed exactly that (#805).
                let end = self.tokens[self.pos - 1].span.end;
                Ok(Expr { id: self.next_id(), kind: ExprKind::Unary { op: UnaryOp::Deref, operand: Box::new(operand) }, span: self.span(start, end) })
            }

            TokenKind::LParen => self.parse_paren_or_tuple(),

            TokenKind::LBracket => self.parse_array_literal(),

            TokenKind::LBrace => {
                let stmts = self.parse_block_body()?;
                let end = self.tokens[self.pos - 1].span.end;
                Ok(Expr { id: self.next_id(), kind: ExprKind::Block(stmts), span: self.span(start, end) })
            }

            TokenKind::PipePipe => {
                self.advance();
                let body = self.parse_closure_body()?;
                let end = body.span.end;
                Ok(Expr {
                    id: self.next_id(),
                    kind: ExprKind::Closure { params: vec![], ret_ty: None, body: Box::new(body) },
                    span: self.span(start, end),
                })
            }

            TokenKind::Pipe => self.parse_closure(),

            TokenKind::If => self.parse_if_expr(),

            TokenKind::Loop => {
                self.advance();
                let body = self.parse_loop_body(&None)?;
                let end = self.tokens[self.pos - 1].span.end;
                Ok(Expr {
                    id: self.next_id(),
                    kind: ExprKind::Loop { label: None, body },
                    span: self.span(start, end),
                })
            }

            TokenKind::Match => self.parse_match_expr(),

            TokenKind::Using => self.parse_using_block(),

            TokenKind::With => self.parse_with_binding(),

            TokenKind::Select => self.parse_select_expr(false),

            TokenKind::SelectPriority => self.parse_select_expr(true),

            TokenKind::Unsafe => {
                self.advance();
                self.skip_newlines();
                let body = if self.check(&TokenKind::LBrace) {
                    self.parse_block_body()?
                } else {
                    let expr = self.parse_expr()?;
                    vec![Stmt { id: self.next_id(), kind: StmtKind::Expr(expr.clone()), span: expr.span }]
                };
                let end = body.last().map(|s| s.span.end).unwrap_or(start);
                Ok(Expr { id: self.next_id(), kind: ExprKind::Unsafe { body }, span: self.span(start, end) })
            }

            TokenKind::Comptime => {
                self.advance();
                self.skip_newlines();
                let body = if self.check(&TokenKind::LBrace) {
                    self.parse_block_body()?
                } else {
                    // `comptime if` decides its branch at compile time and keeps
                    // the branch as runtime code; any other expression runs whole.
                    let expr = self.parse_expr()?;
                    let span = expr.span.clone();
                    let kind = if matches!(expr.kind, ExprKind::If { .. }) {
                        StmtKind::ComptimeIf(expr)
                    } else {
                        StmtKind::Expr(expr)
                    };
                    vec![Stmt { id: self.next_id(), kind, span }]
                };
                let end = body.last().map(|s| s.span.end).unwrap_or(start);
                Ok(Expr { id: self.next_id(), kind: ExprKind::Comptime { body }, span: self.span(start, end) })
            }

            TokenKind::Assert => self.parse_assert_expr(),

            TokenKind::Check => self.parse_check_expr(),

            // A range with no start — `s[..5]`, `buf[..]`. The open-end form
            // falls out of the infix table; this one has nothing to its left.
            TokenKind::DotDot | TokenKind::DotDotEq => {
                let inclusive = self.check(&TokenKind::DotDotEq);
                self.advance();
                let end = if self.is_expr_start() {
                    Some(Box::new(self.parse_expr_bp(4)?))
                } else {
                    None
                };
                let end_span = end
                    .as_ref()
                    .map(|e| e.span.end)
                    .unwrap_or(self.tokens[self.pos - 1].span.end);
                Ok(Expr {
                    id: self.next_id(),
                    kind: ExprKind::Range { start: None, end, inclusive },
                    span: self.span(start, end_span),
                })
            }

            // OPT32: `take <place>` moves the payload out of a mutable
            // optional slot and leaves `none`. Binds like the other prefixes,
            // so `take conn.pending` covers the whole field path.
            TokenKind::Take => {
                self.advance();
                let place = self.parse_expr_bp(Self::PREFIX_BP)?;
                let end = place.span.end;
                Ok(Expr {
                    id: self.next_id(),
                    kind: ExprKind::Take { place: Box::new(place) },
                    span: self.span(start, end),
                })
            }

            TokenKind::Try => {
                self.advance();
                let inner = self.parse_expr_bp(Self::PREFIX_BP)?;

                // `try x convert to T` and `try x float to int T` were the two
                // optional-producing conversions (CV7/CV10). Both are gone, and
                // their replacement changes the shape as well as the spelling —
                // a result rather than an optional — so the fix has to say so.
                if self.peek_is_word(0, "convert") && self.peek_is_word(1, "to") {
                    return Err(self.phrase_conversion_removed(
                        "try x convert to T",
                        "write `x.to<T>()` — it answers `T or ConvertError` rather than \
                         `T?`, so a fallback is `catch _ => …` instead of `?? …`",
                    ));
                }
                if self.peek_is_word(0, "float")
                    && self.peek_is_word(1, "to")
                    && self.peek_is_word(2, "int")
                {
                    return Err(self.phrase_conversion_removed(
                        "try x float to int T",
                        "say what happens to the fraction: `x.round<T>()`, `x.floor<T>()` \
                         or `x.ceil<T>()`. All of them answer `T or ConvertError`, so a \
                         fallback is `catch _ => …` instead of `?? …`",
                    ));
                }

                // `try … else …` is gone (ER45/ER46/ER48 deleted). Point at the
                // replacement rather than failing on a stray `else`.
                if self.check(&TokenKind::Else)
                    || (self.check(&TokenKind::Newline) && self.peek_past_newlines_is_else())
                {
                    if self.check(&TokenKind::Newline) {
                        self.skip_newlines();
                    }
                    let else_span = self.current().span;
                    self.advance();
                    return Err(ParseError {
                        span: else_span,
                        message: "`try` has no `else` clause".to_string(),
                        hint: Some(
                            "handle a failure with `catch e => …` (or `catch _ => …` to drop it), \
                             an absence with `?? …`; bare `try` only propagates"
                                .to_string(),
                        ),
                        why: None,
                    });
                }

                let end = inner.span.end;
                Ok(Expr {
                    id: self.next_id(),
                    kind: ExprKind::Try { expr: Box::new(inner) },
                    span: self.span(start, end),
                })
            }

            _ => Err(ParseError::expected(
                "expression",
                self.current_kind(),
                self.current().span,
            )),
        }
    }

    fn parse_assert_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::Assert)?;
        let condition = Box::new(self.parse_expr()?);
        let message = if self.match_token(&TokenKind::Comma) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        let end = self.tokens[self.pos - 1].span.end;
        Ok(Expr {
            id: self.next_id(),
            kind: ExprKind::Assert { condition, message },
            span: self.span(start, end),
        })
    }

    fn parse_check_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::Check)?;
        let condition = Box::new(self.parse_expr()?);
        let message = if self.match_token(&TokenKind::Comma) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        let end = self.tokens[self.pos - 1].span.end;
        Ok(Expr {
            id: self.next_id(),
            kind: ExprKind::Check { condition, message },
            span: self.span(start, end),
        })
    }

    fn parse_paren_or_tuple(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::LParen)?;

        // Parens close the ambiguity a condition opens: inside them a `{` can
        // only start a struct literal, never the body of the `if`. So this is
        // the way to write one there — `if (c == Shape.Circle { r: 4 }) { … }`.
        let outer_braces = self.allow_brace_expr;
        self.allow_brace_expr = true;
        // Parens end the enclosing comma list — that's the ER45a escape hatch.
        let outer_list = std::mem::replace(&mut self.in_comma_list, false);
        let result = self.parse_paren_or_tuple_inner(start);
        self.in_comma_list = outer_list;
        self.allow_brace_expr = outer_braces;
        result
    }

    fn parse_paren_or_tuple_inner(&mut self, start: usize) -> Result<Expr, ParseError> {
        // type.tuples/TU3: `()` is no value. A `void` function ends with a
        // bare `return`.
        if self.check(&TokenKind::RParen) {
            self.advance();
            let end = self.tokens[self.pos - 1].span.end;
            return Err(ParseError {
                span: self.span(start, end),
                message: "`()` is not a value".to_string(),
                hint: Some("a function returning `void` (or `void or E`) ends with a bare `return`".to_string()),
                why: None,
            });
        }

        self.skip_newlines();
        let first = self.parse_expr()?;

        let tuple = self.check(&TokenKind::Comma);
        if self.list_continues(&TokenKind::RParen)? || tuple {
            let mut elements = vec![first];
            self.in_comma_list = true;
            while !self.check(&TokenKind::RParen) && !self.at_end() {
                elements.push(self.parse_expr()?);
                if !self.list_continues(&TokenKind::RParen)? { break; }
            }
            self.in_comma_list = false;
            self.skip_newlines();
            self.expect(&TokenKind::RParen)?;
            let end = self.tokens[self.pos - 1].span.end;
            if elements.len() == 1 {
                // type.tuples/TU3: no 1-tuples, in values as in types.
                return Err(ParseError {
                    span: self.span(start, end),
                    message: "1-tuples are not supported".to_string(),
                    hint: Some("tuples have two or more elements; drop the comma to use the value itself".to_string()),
                    why: None,
                });
            }
            Ok(Expr { id: self.next_id(), kind: ExprKind::Tuple(elements), span: self.span(start, end) })
        } else {
            self.skip_newlines();
            self.expect(&TokenKind::RParen)?;
            Ok(first)
        }
    }

    fn parse_array_literal(&mut self) -> Result<Expr, ParseError> {
        let outer_list = std::mem::replace(&mut self.in_comma_list, true);
        let result = self.parse_array_literal_inner();
        self.in_comma_list = outer_list;
        result
    }

    fn parse_array_literal_inner(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::LBracket)?;
        self.skip_newlines();

        if self.check(&TokenKind::RBracket) {
            self.advance();
            let end = self.tokens[self.pos - 1].span.end;
            return Ok(Expr { id: self.next_id(), kind: ExprKind::Array(Vec::new()), span: self.span(start, end) });
        }

        let first = self.parse_expr()?;

        if self.match_token(&TokenKind::Semi) {
            let count = self.parse_expr()?;
            self.skip_newlines();
            self.expect(&TokenKind::RBracket)?;
            let end = self.tokens[self.pos - 1].span.end;
            return Ok(Expr {
                id: self.next_id(),
                kind: ExprKind::ArrayRepeat { value: Box::new(first), count: Box::new(count) },
                span: self.span(start, end),
            });
        }

        let mut elements = vec![first];
        if self.list_continues(&TokenKind::RBracket)? {
            while !self.check(&TokenKind::RBracket) && !self.at_end() {
                elements.push(self.parse_expr()?);
                if !self.list_continues(&TokenKind::RBracket)? { break; }
            }
        }

        self.skip_newlines();
        self.expect(&TokenKind::RBracket)?;
        let end = self.tokens[self.pos - 1].span.end;
        Ok(Expr { id: self.next_id(), kind: ExprKind::Array(elements), span: self.span(start, end) })
    }

    fn parse_closure(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::Pipe)?;

        let mut params = Vec::new();
        while !self.check(&TokenKind::Pipe) && !self.at_end() {
            // `|mutate x: T|` needs its type (mem.closures/CP2); `|take x|`
            // hands the argument over (CP4) and may leave it to inference.
            let mutate_span = self.current().span;
            let is_take = self.match_token(&TokenKind::Take);
            let is_mutate = !is_take && self.match_token(&TokenKind::MutateKw);
            let name_span = self.current().span;
            let name = self.expect_ident()?;
            let ty = if self.match_token(&TokenKind::Colon) {
                Some(self.parse_type_name()?)
            } else if is_mutate {
                // Everything between the pipes is a parameter, and a `mutate`
                // one names the type it writes back (CP2). Captures are not
                // written down at all — the closure body writing a variable is
                // what makes the capture mutable (MC1), so there is nothing to
                // annotate and `|mutate x|` names neither feature.
                //
                // Two earlier messages here were worse than this one. The first
                // asked for a type, which silently turns it into the parameter
                // form — a different thing, writing to an argument instead of
                // the enclosing variable. The second called mutable capture
                // unimplemented and pointed at a `Shared` box; it is
                // implemented, by inference, and the box is a real cost to pay
                // for a feature the program already has.
                return Err(ParseError {
                    span: mutate_span,
                    message: format!("`mutate` on the capture `{}`", name),
                    hint: Some(format!(
                        "drop it — `|| {{ {} = … }}` captures `{}` mutably because the \
                         body writes it. Add a type instead (`|mutate {}: T|`) only if \
                         you meant a parameter the *caller* passes",
                        name, name, name
                    )),
                    why: Some(format!(
                        "a closure's captures are inferred, not declared (mem.closures/MC1): \
                         reading `{}` borrows it, writing it borrows it mutably. Only \
                         parameters go between the pipes (CP3)",
                        name
                    )),
                });
            } else {
                None
            };
            params.push(ClosureParam { name, name_span, ty, is_mutate, is_take });
            if !self.match_token(&TokenKind::Comma) { break; }
        }

        self.expect(&TokenKind::Pipe)?;

        // Optional return type annotation
        let ret_ty = if self.match_token(&TokenKind::Arrow) {
            Some(self.parse_type_name()?)
        } else {
            None
        };

        // A closure is a function boundary — `break` can't reach a loop outside
        // it, so a name that labels one is just a variable in here.
        let outer_labels = std::mem::take(&mut self.loop_labels);
        let body = self.parse_closure_body();
        self.loop_labels = outer_labels;
        let body = body?;
        let end = body.span.end;

        Ok(Expr {
            id: self.next_id(),
            kind: ExprKind::Closure { params, ret_ty, body: Box::new(body) },
            span: self.span(start, end),
        })
    }

    /// The block of `spawn { … }` and its `Thread`/`ThreadPool` forms, the
    /// current token being its `{`. The block is wrapped in a parameterless
    /// closure node that only the compiler sees (`ExprKind::Spawn`).
    fn parse_spawn_block(
        &mut self,
        target: SpawnTarget,
        receiver: Option<Box<Expr>>,
        args: Vec<CallArg>,
        start: usize,
    ) -> Result<Expr, ParseError> {
        let block_start = self.current().span.start;
        // The task is its own frame: `break` can't reach a loop outside it.
        let outer_labels = std::mem::take(&mut self.loop_labels);
        let stmts = self.parse_block_body();
        self.loop_labels = outer_labels;
        let stmts = stmts?;
        let end = self.tokens[self.pos - 1].span.end;
        let block = Expr {
            id: self.next_id(),
            kind: ExprKind::Block(stmts),
            span: self.span(block_start, end),
        };
        let body = Expr {
            id: self.next_id(),
            kind: ExprKind::Closure { params: vec![], ret_ty: None, body: Box::new(block) },
            span: self.span(block_start, end),
        };
        Ok(Expr {
            id: self.next_id(),
            kind: ExprKind::Spawn { target, receiver, args, body: Box::new(body) },
            span: self.span(start, end),
        })
    }

    /// Parse a closure body, handling assignment in braceless bodies.
    /// Supports `|c| c = 42` and `|c| c += 1` without requiring braces.
    fn parse_closure_body(&mut self) -> Result<Expr, ParseError> {
        let body = self.parse_expr()?;

        if self.match_token(&TokenKind::Eq) {
            let value = self.parse_expr()?;
            let span = self.span(body.span.start, value.span.end);
            let assign_stmt = Stmt {
                id: self.next_id(),
                kind: StmtKind::Assign { target: body, value, op: None },
                span: span.clone(),
            };
            Ok(Expr { id: self.next_id(), kind: ExprKind::Block(vec![assign_stmt]), span })
        } else if let Some(op) = self.match_compound_assign() {
            let rhs = self.parse_expr()?;
            let value = Expr {
                id: self.next_id(),
                kind: ExprKind::Binary {
                    op,
                    left: Box::new(body.clone()),
                    right: Box::new(rhs),
                },
                span: body.span.clone(),
            };
            let span = self.span(body.span.start, value.span.end);
            let assign_stmt = Stmt {
                id: self.next_id(),
                kind: StmtKind::Assign { target: body, value, op: Some(op) },
                span: span.clone(),
            };
            Ok(Expr { id: self.next_id(), kind: ExprKind::Block(vec![assign_stmt]), span })
        } else {
            Ok(body)
        }
    }

    fn parse_postfix(&mut self, lhs: Expr) -> Result<Expr, ParseError> {
        let start = lhs.span.start;

        match self.current_kind() {
            TokenKind::LParen => {
                self.advance();
                // std.fmt/CM2: `format`'s template has placeholders, `{}` and
                // `{0}`, that no other string has.
                let template = matches!(&lhs.kind, ExprKind::Ident(n) if n == "format");
                let args = self.parse_args_with(template)?;
                self.expect(&TokenKind::RParen)?;
                let end = self.tokens[self.pos - 1].span.end;
                // `Heap(expr)` parses as the call it reads as. Whether it
                // allocates depends on what `Heap` names, which the checker
                // knows and the parser doesn't (#2274).
                Ok(Expr { id: self.next_id(), kind: ExprKind::Call { func: Box::new(lhs), args }, span: self.span(start, end) })
            }

            TokenKind::Dot => {
                self.advance();

                // Dynamic field access: value.(expr) — comptime field name
                if self.check(&TokenKind::LParen) {
                    self.advance();
                    let field_expr = self.parse_expr()?;
                    self.expect(&TokenKind::RParen)?;
                    let end = self.tokens[self.pos - 1].span.end;
                    return Ok(Expr {
                        id: self.next_id(),
                        kind: ExprKind::DynamicField { object: Box::new(lhs), field_expr: Box::new(field_expr) },
                        span: self.span(start, end),
                    });
                }

                // Tuple field access: expr.0, expr.1, ...
                if let TokenKind::Int(n, None) = self.current_kind().clone() {
                    if n < 0 {
                        return Err(ParseError::expected(
                            "a non-negative index",
                            self.current_kind(),
                            self.current().span,
                        ));
                    }
                    let field = n.to_string();
                    self.advance();
                    let field_span = self.prev_span();
                    let end = self.tokens[self.pos - 1].span.end;
                    return Ok(Expr { id: self.next_id(), kind: ExprKind::Field { object: Box::new(lhs), field, reflected: false, type_args: Vec::new(), field_span }, span: self.span(start, end) });
                }

                let field = self.expect_ident_or_keyword()?;
                let field_span = self.prev_span();

                // `Thread.spawn { … }` / `ThreadPool.spawn { … }` (conc.async/S2–S3),
                // and with arguments before the block:
                // `ThreadPool.spawn(requires_pool: false) { … }`.
                if field == "spawn"
                    && self.allow_brace_expr
                    && (self.check(&TokenKind::LBrace) || self.parens_then_brace())
                {
                    let target = match Self::name_path(&lhs).as_deref() {
                        Some([.., last]) if last == "Thread" => Some(SpawnTarget::Thread),
                        Some([.., last]) if last == "ThreadPool" => Some(SpawnTarget::Pool),
                        _ => None,
                    };
                    if let Some(target) = target {
                        let args = if self.match_token(&TokenKind::LParen) {
                            let args = self.parse_args()?;
                            self.expect(&TokenKind::RParen)?;
                            args
                        } else {
                            Vec::new()
                        };
                        return self.parse_spawn_block(target, Some(Box::new(lhs)), args, start);
                    }
                }

                // `collections.Vec<f64>.new()`: a type reached through its
                // module, with type arguments, as `Vec<f64>.new()` is bare.
                if Self::is_type_name(&field)
                    && self.check(&TokenKind::Lt)
                    && self.looks_like_generic_type_with_static_method()
                {
                    self.advance();
                    let mut type_args = Vec::new();
                    loop {
                        type_args.push(self.parse_type_name()?);
                        if !self.match_token(&TokenKind::Comma) { break; }
                    }
                    self.expect_gt_in_generic()?;
                    let end = self.tokens[self.pos - 1].span.end;
                    return Ok(Expr {
                        id: self.next_id(),
                        kind: ExprKind::Field { object: Box::new(lhs), field, reflected: false, type_args, field_span },
                        span: self.span(start, end),
                    });
                }

                let type_args = if self.check(&TokenKind::Lt) && self.looks_like_generic_method_call() {
                    self.advance();
                    let mut args = Vec::new();
                    loop {
                        args.push(self.parse_type_name()?);
                        if !self.match_token(&TokenKind::Comma) { break; }
                    }
                    self.expect_gt_in_generic()?;
                    Some(args)
                } else {
                    None
                };

                if self.check(&TokenKind::LParen) {
                    self.advance();
                    let args = self.parse_args()?;
                    self.expect(&TokenKind::RParen)?;
                    let end = self.tokens[self.pos - 1].span.end;
                    Ok(Expr {
                        id: self.next_id(),
                        kind: ExprKind::MethodCall { object: Box::new(lhs), method: field, type_args, args, method_span: field_span },
                        span: self.span(start, end),
                    })
                } else if type_args.is_some() {
                    // Had generic args but no parens - error
                    Err(ParseError::expected(
                        "'('",
                        self.current_kind(),
                        self.current().span,
                    ).with_hint("Generic type arguments must be followed by ()"))
                } else {
                    let end = self.tokens[self.pos - 1].span.end;
                    Ok(Expr { id: self.next_id(), kind: ExprKind::Field { object: Box::new(lhs), field, reflected: false, type_args: Vec::new(), field_span }, span: self.span(start, end) })
                }
            }

            // Optional chaining
            TokenKind::QuestionDot => {
                self.advance();
                let field = if let TokenKind::Int(n, None) = self.current_kind().clone() {
                    if n < 0 {
                        return Err(ParseError::expected(
                            "a non-negative index",
                            self.current_kind(),
                            self.current().span,
                        ));
                    }
                    self.advance();
                    n.to_string()
                } else {
                    self.expect_ident_or_keyword()?
                };
                let field_span = self.prev_span();
                let end = self.tokens[self.pos - 1].span.end;
                Ok(Expr { id: self.next_id(), kind: ExprKind::OptionalField { object: Box::new(lhs), field, field_span }, span: self.span(start, end) })
            }

            // Index access
            TokenKind::LBracket => {
                self.advance();
                let index = self.parse_expr()?;
                self.expect(&TokenKind::RBracket)?;
                let end = self.tokens[self.pos - 1].span.end;
                Ok(Expr { id: self.next_id(), kind: ExprKind::Index { object: Box::new(lhs), index: Box::new(index) }, span: self.span(start, end) })
            }

            // Presence predicate (postfix ?) — evaluates to bool (OPT10/ER12).
            // OPT20/ER20: `expr? as v` binds the payload as a fresh let in
            // the then-branch. Consuming `as <ident>` here avoids the `as` cast
            // infix operator swallowing `v` as a type name. To cast a bool from
            // `?`, wrap in parens: `(x?) as i32`.
            TokenKind::Question => {
                self.advance();
                let mut end = self.tokens[self.pos - 1].span.end;
                let binding = if self.check(&TokenKind::As)
                    && matches!(self.peek(1), TokenKind::Ident(_))
                {
                    self.advance();
                    let name = self.expect_ident()?;
                    end = self.tokens[self.pos - 1].span.end;
                    Some(name)
                } else {
                    None
                };
                Ok(Expr { id: self.next_id(), kind: ExprKind::IsPresent { expr: Box::new(lhs), binding, chain: false }, span: self.span(start, end) })
            }

            // Unwrap operator (!) - panics if None/Err
            TokenKind::Bang => {
                let bang = self.advance().span;
                let mut end = bang.end;

                // Check for optional custom message: x! "message"
                let message = if matches!(self.peek(0), TokenKind::String(..)) {
                    let msg_token = self.advance().clone();
                    end = msg_token.span.end;
                    if let TokenKind::String(s, positions) = &msg_token.kind {
                        Some(Box::new(self.string_literal(s, positions, msg_token.span)))
                    } else {
                        None
                    }
                } else {
                    None
                };

                Ok(Expr { id: self.next_id(), kind: ExprKind::Unwrap { expr: Box::new(lhs), message, bang }, span: self.span(start, end) })
            }

            // Detect :: path separator (Rust syntax)
            TokenKind::ColonColon => {
                return Err(ParseError {
                    span: self.current().span,
                    message: "unexpected '::'".to_string(),
                    hint: Some("use '.' for paths (e.g., Result.Ok) instead of '::'".to_string()),
                    why: None,
                });
            }

            _ => Ok(lhs),
        }
    }

    /// A parenthesized group at the current token with `{` right after it:
    /// the arguments of a task block rather than a call.
    fn parens_then_brace(&self) -> bool {
        if !self.check(&TokenKind::LParen) {
            return false;
        }
        let mut depth = 0usize;
        let mut i = self.pos;
        while let Some(tok) = self.tokens.get(i) {
            match tok.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(self.tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::LBrace));
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn parse_args(&mut self) -> Result<Vec<CallArg>, ParseError> {
        self.parse_args_with(false)
    }

    /// `template`: a string literal first argument is a `format` template.
    fn parse_args_with(&mut self, template: bool) -> Result<Vec<CallArg>, ParseError> {
        self.parse_arg_list(template, &TokenKind::RParen)
    }

    /// The arguments up to `close`, which is left unconsumed.
    fn parse_arg_list(&mut self, template: bool, close: &TokenKind) -> Result<Vec<CallArg>, ParseError> {
        let mut args = Vec::new();
        self.skip_newlines();
        if self.check(close) { return Ok(args); }

        let outer_list = std::mem::replace(&mut self.in_comma_list, true);
        // Inside `f(` a `{` can't open the body of an enclosing `if`, so
        // `spawn { … }` is a value again.
        let outer_braces = std::mem::replace(&mut self.allow_brace_expr, true);
        let result = self.parse_args_loop(template, &mut args, close);
        self.allow_brace_expr = outer_braces;
        self.in_comma_list = outer_list;
        result?;
        Ok(args)
    }

    fn parse_args_loop(
        &mut self,
        template: bool,
        args: &mut Vec<CallArg>,
        close: &TokenKind,
    ) -> Result<(), ParseError> {
        loop {
            if template && args.is_empty() {
                if let TokenKind::String(s, positions) = self.current_kind().clone() {
                    let str_span = self.current().span;
                    self.advance();
                    let kind = self.format_template(&s, &positions, str_span);
                    args.push(CallArg {
                        name: None,
                        mode: ArgMode::Default,
                        expr: Expr { id: self.next_id(), kind, span: str_span }, name_span: rask_ast::Span::new(0, 0)
                    });
                    if !self.list_continues(close)? { break; }
                    continue;
                }
            }
            // `..base`: the fields not named come from `base`. Last, since
            // the named ones are what it's the rest of.
            if self.match_token(&TokenKind::DotDot) {
                let expr = self.parse_expr()?;
                args.push(CallArg { name: None, mode: ArgMode::Spread, expr, name_span: rask_ast::Span::new(0, 0) });
                self.list_continues(close)?;
                break;
            }
            // `comptime for f in reflect.fields<T>() { (f.name): value }`:
            // fields written out once per item (std.encoding/E26).
            if self.check(&TokenKind::Comptime) && matches!(self.peek(1), TokenKind::For) {
                let start = self.current().span.start;
                let outer = std::mem::replace(&mut self.field_entries, true);
                let kind = self.parse_comptime_stmt();
                self.field_entries = outer;
                let kind = kind?;
                let end = self.tokens[self.pos - 1].span.end;
                let span = self.span(start, end);
                let stmt = Stmt { id: self.next_id(), kind, span };
                let expr = Expr { id: self.next_id(), kind: ExprKind::Block(vec![stmt]), span };
                args.push(CallArg { name: None, mode: ArgMode::ComptimeFor, expr, name_span: rask_ast::Span::new(0, 0) });
                if !self.list_continues(close)? { break; }
                continue;
            }
            // Capture named argument labels (name: expr)
            let (arg_name, name_span) = match self.take_label() {
                Some((name, at)) => (Some(name), at),
                None => (None, Span::new(0, 0)),
            };

            // Call-site mode keywords (PM4). A move needs none: the name is
            // consumed and every later use of it is an error, which says it
            // louder than a marker would.
            let mode = if self.check(&TokenKind::MutateKw) {
                self.advance();
                ArgMode::Mutate
            } else if self.match_contextual_mode("deleting") {
                ArgMode::Deleting
            } else {
                ArgMode::Default
            };

            let expr = self.parse_expr()?;
            args.push(CallArg { name: arg_name, mode, expr, name_span });
            if !self.list_continues(close)? { break; }
        }

        Ok(())
    }

    fn parse_if_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::If)?;

        let cond = self.parse_expr_no_braces()?;
        let then_branch = Box::new(self.parse_body(start)?);
        let (else_branch, else_binding) = self.parse_else(start)?;
        let end = self.tokens[self.pos - 1].span.end;

        let kind = match cond.kind {
            ExprKind::IsPattern { expr: scrutinee, pattern } => {
                ExprKind::IfLet { expr: scrutinee, pattern, then_branch, else_branch, else_binding: else_binding.map(|(name, _)| name) }
            }
            kind => {
                // ER22: `else as e` binds what an `is` test ruled out. A plain
                // condition rules nothing out that has a value. In an `&&`
                // chain the else also runs when a later test fails, and then
                // the value held what the test asked for: no error to bind.
                if let Some((name, span)) = else_binding {
                    let chained = matches!(&kind, ExprKind::Binary { op: BinOp::And, .. });
                    return Err(if chained {
                        ParseError {
                            span,
                            message: format!("`else as {name}` needs the condition to be one `is` test"),
                            hint: Some(format!("test the rest inside: `if r is T as v {{ if v > 5 {{ … }} }} else as {name} {{ … }}`")),
                            why: Some("with `&&`, the else also runs when a later test fails, and then there's no ruled-out value to bind [type.errors/ER22]".to_string()),
                        }
                    } else {
                        ParseError {
                            span,
                            message: format!("`else as {name}` needs an `is` test"),
                            hint: Some(format!("test the type: `if r is T as v {{ … }} else as {name} {{ … }}`")),
                            why: Some("the else branch binds what the test ruled out, and only an `is` test rules out part of a value [type.errors/ER22]".to_string()),
                        }
                    });
                }
                let cond = Expr { kind, ..cond };
                ExprKind::If { cond: Box::new(cond), then_branch, else_branch }
            }
        };
        Ok(Expr { id: self.next_id(), kind, span: self.span(start, end) })
    }

    /// An optional `else [as e] { … }` or `else if …` after an `if` body. The
    /// binding comes back with its span so a plain `if` can reject it.
    fn parse_else(&mut self, start: usize) -> Result<(Option<Box<Expr>>, Option<(String, Span)>), ParseError> {
        if !(self.check(&TokenKind::Else)
            || (self.check(&TokenKind::Newline) && self.peek_past_newlines_is_else()))
        {
            return Ok((None, None));
        }
        if self.check(&TokenKind::Newline) {
            self.skip_newlines();
        }
        self.expect(&TokenKind::Else)?;
        let binding = if self.check(&TokenKind::As) && matches!(self.peek(1), TokenKind::Ident(_)) {
            let as_start = self.current().span.start;
            self.advance();
            let name = self.expect_ident()?;
            let as_end = self.tokens[self.pos - 1].span.end;
            Some((name, self.span(as_start, as_end)))
        } else {
            None
        };
        let body = if self.check(&TokenKind::If) {
            Box::new(self.parse_if_expr()?)
        } else {
            Box::new(self.parse_body(start)?)
        };
        Ok((Some(body), binding))
    }

    /// The braced body of `if`, `else`, a loop, `with`, or a guard's `else`.
    ///
    /// A colon body (`if x: y`) is gone so the colon does one job: joining a
    /// name to its type or value. It's reported, and the statement after it is
    /// read as the braced body it meant, so one mistake is one error.
    fn parse_body_stmts(&mut self) -> Result<Vec<Stmt>, ParseError> {
        if self.check(&TokenKind::Colon) {
            self.record_error(ParseError {
                span: self.current().span,
                message: "a body goes in braces, not after a colon".to_string(),
                hint: Some("braces fit on one line: `if x > 0 { return x } else { return 0 }`".to_string()),
                why: Some("the colon only joins a name to its type or value: `x: i64`, `f(name: v)`".to_string()),
            });
            self.advance();
            return Ok(vec![self.parse_inline_stmt()?]);
        }
        let line_broke = self.check(&TokenKind::Newline);
        self.skip_newlines();
        // `if total⏎ > limit {`: the newline ended the condition, because a
        // line starting with one of these could be a value or a type of its
        // own. Say where the operator goes rather than "expected `{`".
        if line_broke {
            let op = match self.current_kind() {
                TokenKind::Plus => Some("+"),
                TokenKind::Minus => Some("-"),
                TokenKind::Star => Some("*"),
                TokenKind::Lt => Some("<"),
                TokenKind::Gt => Some(">"),
                TokenKind::DotDot => Some(".."),
                TokenKind::DotDotEq => Some("..="),
                _ => None,
            };
            if let Some(op) = op {
                self.record_error(ParseError {
                    span: self.current().span,
                    message: format!("a line starts with `{op}`, but the line above already ended"),
                    hint: Some(format!("to continue the line above, end it with `{op}`")),
                    why: Some(
                        "a line continues the one above only when it starts with an operator nothing else starts with, like `&&`, `||`, `==` or `.`"
                            .to_string(),
                    ),
                });
                // Read past the rest of the line to the body's `{`, which may
                // sit on a line of its own, so the one misplaced operator is
                // one error.
                while !matches!(self.current_kind(), TokenKind::LBrace | TokenKind::Newline | TokenKind::Eof) {
                    self.advance();
                }
                self.skip_newlines();
            }
        }
        self.parse_block_body()
    }

    /// `parse_body_stmts` as a block expression spanning from `start`.
    fn parse_body(&mut self, start: usize) -> Result<Expr, ParseError> {
        let stmts = self.parse_body_stmts()?;
        let end = self.tokens[self.pos - 1].span.end;
        Ok(Expr { id: self.next_id(), kind: ExprKind::Block(stmts), span: self.span(start, end) })
    }

    /// One statement as a block: a match arm's body or a diverging `??`
    /// fallback (doesn't consume the terminator).
    fn parse_inline_block(&mut self, start: usize) -> Result<Expr, ParseError> {
        let stmt = self.parse_inline_stmt()?;
        let end = stmt.span.end;
        Ok(Expr { id: self.next_id(), kind: ExprKind::Block(vec![stmt]), span: self.span(start, end) })
    }

    fn parse_inline_stmt(&mut self) -> Result<Stmt, ParseError> {
        let stmt_start = self.current().span.start;

        let kind = match self.current_kind().clone() {
            TokenKind::Return => {
                self.advance();
                let value = if self.check(&TokenKind::Newline) || self.check(&TokenKind::Semi) {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                StmtKind::Return(value)
            }
            TokenKind::Break => self.parse_break_after_keyword()?,
            TokenKind::Continue => {
                self.advance();
                let label = if let TokenKind::Ident(name) = self.current_kind().clone() {
                    if !self.check(&TokenKind::Newline) && !self.check(&TokenKind::Semi) {
                        self.advance();
                        Some(name)
                    } else { None }
                } else { None };
                StmtKind::Continue(label)
            }
            _ => {
                let expr = self.parse_expr()?;
                if self.match_token(&TokenKind::Eq) {
                    let value = self.parse_expr()?;
                    StmtKind::Assign { target: expr, value, op: None }
                } else if let Some(op) = self.match_compound_assign() {
                    let rhs = self.parse_expr()?;
                    let value = Expr {
                        id: self.next_id(),
                        kind: ExprKind::Binary {
                            op,
                            left: Box::new(expr.clone()),
                            right: Box::new(rhs),
                        },
                        span: expr.span.clone(),
                    };
                    StmtKind::Assign { target: expr, value, op: Some(op) }
                } else {
                    StmtKind::Expr(expr)
                }
            }
        };

        let end = self.tokens.get(self.pos.saturating_sub(1)).map(|t| t.span.end).unwrap_or(stmt_start);
        Ok(Stmt { id: self.next_id(), kind, span: self.span(stmt_start, end) })
    }

    fn parse_match_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::Match)?;

        // The `{` after a scrutinee always opens the arms, never a struct
        // literal — same rule `if`, `while` and `for` already use for their
        // condition. Without it a scrutinee that is a bare capitalised name read
        // as a struct literal and the first arm was parsed as a field:
        //
        //     const LIMIT = 49
        //     match LIMIT { 49 => … }
        //     error[E0100]: Expected name, found a number
        //
        // `match lower { 49 => … }` and `match (LIMIT) { … }` both worked, which
        // is why it took a `const` in a match to find it (#884). Matching on a
        // struct literal directly still works with the parens.
        let scrutinee = self.parse_expr_no_braces()?;
        self.skip_newlines();
        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();

        let mut arms = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.at_end() {
            let pattern = self.parse_pattern()?;
            let guard = if self.match_token(&TokenKind::If) {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };

            self.expect(&TokenKind::FatArrow)?;
            self.skip_newlines();

            // The arm body's own start, not the `match` keyword's. Every arm
            // used to be spanned from `match`, so anything reading the body's
            // source text got the whole expression: the formatter's "did the
            // source have braces?" test never saw a `{`, and it unwrapped a
            // braced arm whose statement was a `for` into an arm body that
            // doesn't parse (#925).
            let body_start = self.current().span.start;
            let body = if self.check(&TokenKind::LBrace) {
                let stmts = self.parse_block_body()?;
                let end = self.tokens[self.pos - 1].span.end;
                Expr { id: self.next_id(), kind: ExprKind::Block(stmts), span: self.span(body_start, end) }
            } else {
                self.parse_inline_block(body_start)?
            };

            arms.push(MatchArm { pattern, guard, body: Box::new(body) });
            self.match_token(&TokenKind::Comma);
            self.skip_newlines();
        }

        self.expect(&TokenKind::RBrace)?;
        let end = self.tokens[self.pos - 1].span.end;
        Ok(Expr { id: self.next_id(), kind: ExprKind::Match { scrutinee: Box::new(scrutinee), arms }, span: self.span(start, end) })
    }

    /// Parse `using Name { }` or `using A, B(args) { }`.
    /// Multi-context desugars to nested blocks:
    /// `using A, B { body }` → `using A { using B { body } }`
    fn parse_using_block(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::Using)?;

        let mut contexts: Vec<(String, Vec<CallArg>)> = Vec::new();
        loop {
            let name = self.expect_ident()?;
            let args = if self.match_token(&TokenKind::LParen) {
                let args = self.parse_args()?;
                self.expect(&TokenKind::RParen)?;
                args
            } else {
                Vec::new()
            };
            contexts.push((name, args));
            if !self.match_token(&TokenKind::Comma) {
                break;
            }
        }

        self.skip_newlines();
        let body = self.parse_block_body()?;
        let end = self.tokens[self.pos - 1].span.end;
        let span = self.span(start, end);

        // Build nested UsingBlock from innermost (last) outward
        let (innermost_name, innermost_args) = contexts.pop().unwrap();
        let mut expr = Expr {
            id: self.next_id(),
            kind: ExprKind::UsingBlock { name: innermost_name, args: innermost_args, body },
            span,
        };

        while let Some((name, args)) = contexts.pop() {
            let wrapper_body = vec![Stmt {
                id: self.next_id(),
                kind: StmtKind::Expr(expr),
                span,
            }];
            expr = Expr {
                id: self.next_id(),
                kind: ExprKind::UsingBlock { name, args, body: wrapper_body },
                span,
            };
        }

        Ok(expr)
    }

    /// Reject a stray keyword after `as` in a with-binding. Bindings are
    /// always mutable — read-only access comes from the source (`.read()`,
    /// frozen pools) — so there is nothing to annotate here.
    fn reject_with_binding_keyword(&mut self) -> Result<(), ParseError> {
        if matches!(self.current_kind(), TokenKind::Mut | TokenKind::Let | TokenKind::Const) {
            let err = ParseError {
                span: self.current().span,
                message: "with-bindings take a bare name".to_string(),
                hint: Some("bindings are mutable; read-only access comes from the source (`.read()`, frozen pools) — write `as name`".to_string()),
                why: None,
            };
            self.advance();
            return Err(err);
        }
        Ok(())
    }

    fn parse_with_binding(&mut self) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        self.expect(&TokenKind::With)?;
        let first_ident = self.expect_ident()?;

        let mut bindings = Vec::new();

        // Parse first binding (ident already consumed)
        let first_expr = self.build_with_as_expr(start, first_ident)?;
        self.expect(&TokenKind::As)?;
        self.reject_with_binding_keyword()?;
        let first_name = self.expect_ident()?;
        bindings.push(WithBinding {
            source: first_expr,
            name: first_name,
        });

        // Parse additional comma-separated bindings
        while self.match_token(&TokenKind::Comma) {
            // Stop above `as`'s power, or `rooms[1] as second` is read as a
            // cast to a type called `second`.
            let expr = self.parse_expr_bp(binding::CAST + 1)?;
            self.expect(&TokenKind::As)?;
            self.reject_with_binding_keyword()?;
            let name = self.expect_ident()?;
            bindings.push(WithBinding {
                source: expr,
                name,
            });
        }

        let body = self.parse_body_stmts()?;
        let end = self.tokens[self.pos - 1].span.end;
        Ok(Expr {
            id: self.next_id(),
            kind: ExprKind::WithAs { bindings, body },
            span: self.span(start, end),
        })
    }


    /// Build an expression from an already-consumed ident, parsing postfix
    /// [index], .field, and .method() until we reach the `as` keyword.
    fn build_with_as_expr(&mut self, start: usize, ident: String) -> Result<Expr, ParseError> {
        let ident_end = self.current().span.start;
        let mut expr = Expr {
            id: self.next_id(),
            kind: ExprKind::Ident(ident),
            span: self.span(start, ident_end),
        };

        loop {
            if self.check(&TokenKind::LBracket) {
                self.advance();
                let index = self.parse_expr_bp(0)?;
                let end = self.current().span.end;
                self.expect(&TokenKind::RBracket)?;
                expr = Expr {
                    id: self.next_id(),
                    kind: ExprKind::Index { object: Box::new(expr), index: Box::new(index) },
                    span: self.span(start, end),
                };
            } else if self.check(&TokenKind::Dot) {
                self.advance();

                // Tuple field access: expr.0, expr.1, ...
                if let TokenKind::Int(n, None) = self.current_kind().clone() {
                    if n < 0 {
                        return Err(ParseError::expected(
                            "a non-negative index",
                            self.current_kind(),
                            self.current().span,
                        ));
                    }
                    let field = n.to_string();
                    self.advance();
                    let end = self.tokens[self.pos - 1].span.end;
                    let field_span = self.prev_span();
                    expr = Expr {
                        id: self.next_id(),
                        kind: ExprKind::Field { object: Box::new(expr), field, reflected: false, type_args: Vec::new(), field_span },
                        span: self.span(start, end),
                    };
                    continue;
                }

                let field = self.expect_ident_or_keyword()?;
                let field_span = self.prev_span();
                // Method call: .field(args...)
                if self.check(&TokenKind::LParen) {
                    self.advance();
                    let args = self.parse_args()?;
                    self.expect(&TokenKind::RParen)?;
                    let end = self.tokens[self.pos - 1].span.end;
                    expr = Expr {
                        id: self.next_id(),
                        kind: ExprKind::MethodCall {
                            object: Box::new(expr),
                            method: field,
                            type_args: None,
                            args, method_span: field_span
                        },
                        span: self.span(start, end),
                    };
                } else {
                    let end = self.tokens[self.pos - 1].span.end;
                    expr = Expr {
                        id: self.next_id(),
                        kind: ExprKind::Field { object: Box::new(expr), field, reflected: false, type_args: Vec::new(), field_span },
                        span: self.span(start, end),
                    };
                }
            } else {
                break;
            }
        }

        Ok(expr)
    }

    fn parse_select_expr(&mut self, is_priority: bool) -> Result<Expr, ParseError> {
        let start = self.current().span.start;
        if is_priority {
            self.expect(&TokenKind::SelectPriority)?;
        } else {
            self.expect(&TokenKind::Select)?;
        }
        self.skip_newlines();
        self.expect(&TokenKind::LBrace)?;
        self.skip_newlines();

        let mut arms = Vec::new();

        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            let arm = self.parse_select_arm()?;
            arms.push(arm);

            // Arms separated by commas or newlines
            if self.match_token(&TokenKind::Comma) {
                self.skip_newlines();
            } else {
                self.skip_newlines();
            }
        }

        self.expect(&TokenKind::RBrace)?;
        let end = self.tokens[self.pos - 1].span.end;

        if arms.is_empty() {
            return Err(ParseError {
                span: self.span(start, end),
                message: "select requires at least one arm".to_string(),
                hint: None,
                why: None,
            });
        }

        Ok(Expr {
            id: self.next_id(),
            kind: ExprKind::Select { arms, is_priority },
            span: self.span(start, end),
        })
    }

    /// The `=>` between a select arm and its body, as a match arm has. A colon
    /// there is recorded with its fix and read as the arrow.
    fn expect_select_arrow(&mut self) -> Result<(), ParseError> {
        if self.check(&TokenKind::Colon) {
            let span = self.current().span;
            self.advance();
            self.record_error(ParseError {
                span,
                message: "a select arm's body follows `=>`".to_string(),
                hint: Some("write `=>` in place of `:`".to_string()),
                why: Some("arms of `select` and `match` are written alike; a colon only ever introduces a type".to_string()),
            });
            return Ok(());
        }
        self.expect(&TokenKind::FatArrow)?;
        Ok(())
    }

    fn parse_select_arm(&mut self) -> Result<SelectArm, ParseError> {
        // Default arm: `_ => body`
        if let TokenKind::Ident(ref name) = self.current_kind().clone() {
            if name == "_" {
                self.advance();
                self.expect_select_arrow()?;
                self.skip_newlines();
                let body = self.parse_expr()?;
                return Ok(SelectArm {
                    kind: SelectArmKind::Default,
                    body: Box::new(body),
                });
            }
        }

        // Parse channel expression at bp 9 (above comparison, so `<` isn't consumed)
        let old = self.allow_brace_expr;
        self.allow_brace_expr = false;
        let channel = self.parse_expr_bp(9)?;
        self.allow_brace_expr = old;

        if self.match_token(&TokenKind::Arrow) {
            // Recv arm: `channel -> binding => body`
            let binding = self.expect_ident()?;
            self.expect_select_arrow()?;
            self.skip_newlines();
            let body = self.parse_expr()?;
            Ok(SelectArm {
                kind: SelectArmKind::Recv { channel, binding },
                body: Box::new(body),
            })
        } else if self.check(&TokenKind::Lt) {
            // Send arm: `channel <- value => body`
            // `<` then `-` as two tokens to avoid breaking `x < -y` elsewhere
            self.advance(); // consume `<`
            self.expect(&TokenKind::Minus)?;
            let value = self.parse_expr_no_braces()?;
            self.expect_select_arrow()?;
            self.skip_newlines();
            let body = self.parse_expr()?;
            Ok(SelectArm {
                kind: SelectArmKind::Send { channel, value },
                body: Box::new(body),
            })
        } else {
            Err(ParseError::expected(
                "'->' or '<-'",
                self.current_kind(),
                self.current().span,
            ))
        }
    }

    /// Parse string interpolation segments from a string like "hello {name}, age {age}".
    /// Returns None for a raw string, a string with no braces, or an error.
    fn parse_string_interpolation(&mut self, s: &str, positions: &StrPositions, str_span: Span) -> Option<Vec<StringSegment>> {
        if !positions.interpolates() {
            if self.in_message_template {
                self.raw_template_error(str_span, "an `@message` template");
            }
            return None;
        }
        let mut segments = Vec::new();
        let mut literal = String::new();
        let chars: Vec<char> = s.chars().collect();
        let bytes: Vec<usize> = s.char_indices().map(|(b, _)| b).collect();
        let mut i = 0;
        // A string with escaped braces but no expressions still comes back as
        // segments, so nothing downstream reads its `{braces}` as a hole
        // (#521, fmt/F4).
        let mut escaped_any = false;
        // The payload the next `{}` stands for in an `@message` template.
        let mut next_payload = 0;

        while i < chars.len() {
            if (chars[i] == '{' || chars[i] == '}') && positions.is_literal_brace(bytes[i]) {
                literal.push(chars[i]);
                escaped_any = true;
                i += 1;
                continue;
            }
            if chars[i] == '{' {
                if chars.get(i + 1) == Some(&'{') {
                    let at = str_span.start + positions.source_offset(bytes[i]);
                    self.errors.push(ParseError {
                        span: self.span(at, at + 2),
                        message: "`{{` in string".to_string(),
                        hint: Some("write `\\{` for a literal `{`".to_string()),
                        why: Some("a `{` in a string starts an interpolation; a brace meant as text is escaped".to_string()),
                    });
                    return None;
                }
                // Start of interpolation expression
                if !literal.is_empty() {
                    segments.push(StringSegment::Literal(std::mem::take(&mut literal)));
                }
                i += 1; // skip '{'
                let expr_start = i;
                let mut depth = 1;
                // Braces inside a nested literal are text, not nesting —
                // `{tag("}")}` used to end the hole at the quoted brace, and
                // `{c == '{'}` never closed. A backslash outside a literal
                // isn't code either; stepping over it as the lexer does keeps
                // `"{\"x\":1}"` one hole the expression parser rejects by name.
                //
                // The same walk finds the `:` that starts a format spec: the
                // first one outside brackets and literals, so neither
                // `{c == ':'}` nor `{f(x: 1)}` splits.
                let mut in_string = false;
                let mut escaped = false;
                let mut brackets = 0usize;
                let mut spec_at: Option<usize> = None;
                while i < chars.len() && depth > 0 {
                    if escaped {
                        escaped = false;
                    } else {
                        match chars[i] {
                            '\\' => escaped = true,
                            '"' => in_string = !in_string,
                            _ if in_string => {}
                            '(' | '[' => brackets += 1,
                            ')' | ']' => brackets = brackets.saturating_sub(1),
                            ':' if depth == 1 && brackets == 0 && spec_at.is_none() => spec_at = Some(i),
                            'r' => {
                                if let Some(after) = rask_lexer::skip_raw_string(s.as_bytes(), bytes[i]) {
                                    // Land on the raw literal's last char.
                                    i = bytes.partition_point(|b| *b < after) - 1;
                                }
                            }
                            '\'' => {
                                if let Some(close) = char_literal_end(&chars, i) {
                                    i = close;
                                }
                            }
                            '{' => depth += 1,
                            '}' => depth -= 1,
                            _ => {}
                        }
                    }
                    if depth > 0 { i += 1; }
                }
                if depth != 0 {
                    self.lone_brace_error(s, positions, str_span, expr_start - 1, '{');
                    return None;
                }
                let expr_str: String = chars[expr_start..i].iter().collect();
                let expr_part: String = chars[expr_start..spec_at.unwrap_or(i)].iter().collect();
                let spec: Option<String> = spec_at.map(|at| chars[at + 1..i].iter().collect());
                i += 1; // skip '}'

                let hole_start = s.char_indices().nth(expr_start).map(|(pos, _)| pos).unwrap_or(0);
                let to_file = |text_byte: usize| str_span.start + positions.source_offset(hole_start + text_byte);
                // `{}` and `{:spec}` take `format`'s next argument, or in
                // `@message` the next payload (error-types/ER36). Anywhere
                // else nothing fills them in: `"hi {}"` is a hole whose name
                // was forgotten.
                if expr_part.is_empty() {
                    if self.in_message_template || self.in_format_template {
                        let parsed_spec = match spec.as_deref().filter(|t| !t.is_empty()) {
                            Some(t) => match rask_ast::fmt_spec::parse_spec(t) {
                                Some(p) => Some(p),
                                None => {
                                    self.errors.push(ParseError {
                                        span: self.span(to_file(0), to_file(expr_str.len())),
                                        message: format!("`{{{expr_str}}}` has no format spec the formatter knows"),
                                        hint: Some("write `\\{` for a literal `{`".to_string()),
                                        why: None,
                                    });
                                    return None;
                                }
                            },
                            None => None,
                        };
                        let span = self.span(to_file(0) - 1, to_file(expr_str.len()) + 1);
                        if self.in_format_template {
                            segments.push(StringSegment::Placeholder { index: None, spec: parsed_spec, span });
                            continue;
                        }
                        let hole = Expr {
                            id: self.next_id(),
                            kind: ExprKind::Ident(rask_ast::decl::positional_field_name(next_payload)),
                            span,
                        };
                        next_payload += 1;
                        segments.push(StringSegment::Expr(Box::new(hole), parsed_spec));
                        continue;
                    } else {
                        let at = to_file(0) - 1;
                        self.errors.push(ParseError {
                            span: self.span(at, to_file(expr_str.len()) + 1),
                            message: format!("`{{{expr_str}}}` names no value"),
                            hint: Some(format!("put the value in the hole, like `{{x{expr_str}}}`, or write `\\{{{expr_str}\\}}` for the text")),
                            why: Some("a placeholder without a name is filled in only by `format` and `@message`".to_string()),
                        });
                        return None;
                    }
                }

                // `{expr}` or `{expr:spec}` (fmt/F1–F4). The spec has to be one
                // the formatters actually understand. A character-class guess
                // accepted ` 1`, so a one-pair JSON body `{"k": 1}` parsed as
                // the expression `"k"` with ` 1` as its spec and printed `k`
                // (#506).
                let parsed_spec = spec.as_deref().map(rask_ast::fmt_spec::parse_spec);
                let spec_is_plausible = !matches!(parsed_spec, Some(None));
                let parsed_spec = parsed_spec.flatten();

                let bad_expr = |parser: &mut Self, detail: &str| {
                    parser.errors.push(ParseError {
                        span: parser.span(to_file(0), to_file(expr_str.len())),
                        message: format!("`{{{}}}` is not a valid interpolation: {}", expr_str, detail),
                        hint: Some("write `\\{` for a literal `{` — a lone `{` starts an interpolation".to_string()),
                        why: None,
                    }.with_why("a `{` in a string always starts an interpolation, so what follows has to be an expression"));
                };

                if !spec_is_plausible {
                    bad_expr(self, "there's more here than an expression and a format spec");
                    return None;
                }

                // Parse the expression using the lexer/parser with correct context
                let lex = rask_lexer::Lexer::new(&expr_part).tokenize();
                if !lex.errors.is_empty() {
                    bad_expr(self, "the text inside doesn't lex");
                    return None;
                }
                // Place the tokens where the text sits in the file, so every
                // node built from them carries a file position.
                let mut tokens = lex.tokens;
                for tok in &mut tokens {
                    tok.span.start = to_file(tok.span.start);
                    tok.span.end = to_file(tok.span.end);
                    tok.span.file_id = str_span.file_id;
                }
                let saved_tokens = std::mem::replace(&mut self.tokens, tokens);
                let saved_pos = std::mem::replace(&mut self.pos, 0);
                // A string inside the hole is an ordinary string, not part of
                // the template: `{tag("{}")}` is no placeholder.
                let outer_message = std::mem::replace(&mut self.in_message_template, false);
                let outer_format = std::mem::replace(&mut self.in_format_template, false);

                let result = self.parse_expr();
                self.in_message_template = outer_message;
                self.in_format_template = outer_format;
                // The whole expression part belongs to the interpolation.
                let leftover = !self.at_end()
                    && !matches!(self.current_kind(), TokenKind::Newline);

                self.tokens = saved_tokens;
                self.pos = saved_pos;

                let parsed = match result {
                    Ok(expr) => expr,
                    Err(e) => {
                        bad_expr(self, &e.message);
                        return None;
                    }
                };
                if leftover {
                    bad_expr(self, "there's more here than one expression");
                    return None;
                }
                // `{"x"}` renders the literal it already is, so nobody writes
                // one on purpose — but a JSON body starts with exactly that
                // shape. `"{\"x\":1}"` splits into the expression `"x"` with
                // `1` as a width spec, and prints `x` (#506). The spec grammar
                // can't tell those apart; the string literal can.
                if matches!(parsed.kind, ExprKind::String(_)) {
                    bad_expr(self, "a string literal on its own isn't something to interpolate");
                    return None;
                }
                // `{1}` is `format`'s second argument.
                if self.in_format_template {
                    if let ExprKind::Int(n, _) = parsed.kind {
                        if n >= 0 {
                            segments.push(StringSegment::Placeholder { index: Some(n as usize), spec: parsed_spec, span: parsed.span });
                            continue;
                        }
                    }
                }
                // In a variant's message, `{0}` is its first payload, the way
                // it's `format`'s first argument. The match arm `message()` is
                // built from binds that payload as `_0`; the variant checks the
                // index once its fields are parsed (`check_positional_holes`).
                if self.in_message_template {
                    if let ExprKind::Int(n, _) = parsed.kind {
                        if n >= 0 {
                            let hole = Expr {
                                id: parsed.id,
                                kind: ExprKind::Ident(rask_ast::decl::positional_field_name(n as usize)),
                                span: parsed.span,
                            };
                            segments.push(StringSegment::Expr(Box::new(hole), parsed_spec));
                            continue;
                        }
                    }
                }
                // `{0}` puts the number 0 in the string, which writing `0`
                // already does. It's never meant: it's a `format` placeholder
                // outside `format` and `@message` (std.fmt/I4).
                if let Some(lit) = parsed.as_literal() {
                    let shown = match lit {
                        rask_ast::expr::Literal::Int(n) => n.to_string(),
                        rask_ast::expr::Literal::Float(f) => f.to_string(),
                        rask_ast::expr::Literal::Bool(b) => b.to_string(),
                        rask_ast::expr::Literal::Char(c) => c.to_string(),
                        rask_ast::expr::Literal::Str(t) => t,
                    };
                    self.errors.push(ParseError {
                        span: self.span(to_file(0), to_file(expr_str.len())),
                        message: format!("`{{{}}}` interpolates a constant", expr_str),
                        hint: Some(format!(
                            "write `{}` in the text itself; a hole takes a name, like `{{id}}`",
                            shown.replace('{', "\\{").replace('}', "\\}")
                        )),
                        why: Some("a `{…}` hole is for a value only known when the string is built".to_string()),
                    });
                    return None;
                }

                segments.push(StringSegment::Expr(Box::new(parsed), parsed_spec));
            } else if chars[i] == '}' {
                self.lone_brace_error(s, positions, str_span, i, '}');
                return None;
            } else {
                literal.push(chars[i]);
                i += 1;
            }
        }

        if !literal.is_empty() {
            segments.push(StringSegment::Literal(literal));
        }

        // Segments are worth returning when there's an expression to evaluate,
        // or an escape whose unescaping would otherwise be lost.
        if escaped_any || segments.iter().any(|s| !matches!(s, StringSegment::Literal(_))) {
            Some(segments)
        } else {
            None
        }
    }

    /// The text of a string literal that can't interpolate: a pattern, a test
    /// name. Braces read as they do in any other string, so `"\\{"`
    /// is one brace here too, and a hole is an error rather than text.
    fn fixed_text(&mut self, s: &str, positions: &StrPositions, span: Span, what: &str) -> String {
        if !s.contains('{') && !s.contains('}') {
            return s.to_string();
        }
        let Some(segments) = self.parse_string_interpolation(s, positions, span) else {
            return s.to_string();
        };
        let mut text = String::new();
        for seg in segments {
            match seg {
                StringSegment::Literal(lit) => text.push_str(&lit),
                StringSegment::Placeholder { span, .. } => {
                    self.errors.push(ParseError {
                        span,
                        message: format!("{what} can't interpolate"),
                        hint: Some("write `\\{` and `\\}` for literal braces".to_string()),
                        why: Some(format!("{what} is fixed text, known before the program runs")),
                    });
                }
                StringSegment::Expr(e, _) => {
                    self.errors.push(ParseError {
                        span: e.span,
                        message: format!("{what} can't interpolate"),
                        hint: Some("write `\\{` and `\\}` for literal braces".to_string()),
                        why: Some(format!("{what} is fixed text, known before the program runs")),
                    });
                }
            }
        }
        text
    }

    /// A string literal as an expression: plain text, or segments when it
    /// interpolates.
    fn string_literal(&mut self, s: &str, positions: &StrPositions, str_span: Span) -> Expr {
        // `}` alone matters too: it closes nothing. An `@message` template is
        // read even without braces, since a raw one is an error either way.
        let kind = if s.contains('{') || s.contains('}') || self.in_message_template {
            match self.parse_string_interpolation(s, positions, str_span) {
                Some(segments) => ExprKind::StringInterp(segments),
                None => ExprKind::String(s.to_string()),
            }
        } else {
            ExprKind::String(s.to_string())
        };
        Expr { id: self.next_id(), kind, span: str_span }
    }

    /// `format`'s template, parsed as any string is but with `{}` and `{0}`
    /// as placeholders for its arguments. Holes, escapes and nested literals
    /// read exactly as they do elsewhere; the desugar gets the pieces.
    fn format_template(&mut self, s: &str, positions: &StrPositions, str_span: Span) -> ExprKind {
        if !positions.interpolates() {
            self.raw_template_error(str_span, "a `format` template");
            return ExprKind::String(s.to_string());
        }
        let outer = std::mem::replace(&mut self.in_format_template, true);
        let segments = self.parse_string_interpolation(s, positions, str_span);
        self.in_format_template = outer;
        match segments {
            Some(segments) => ExprKind::StringInterp(segments),
            None => ExprKind::String(s.to_string()),
        }
    }

    /// A raw string has no placeholders, so as a template it would print
    /// `{}` as text and drop every argument.
    fn raw_template_error(&mut self, str_span: Span, what: &str) {
        self.errors.push(ParseError {
            span: str_span,
            message: format!("a raw string can't be {what}"),
            hint: Some("write it as `\"…\"`, with `\\{` for a literal brace".to_string()),
            why: Some("a raw string is text as written, so its `{}` would never be filled in".to_string()),
        });
    }

    /// A `{` with no `}` after it, or a `}` that closes nothing. Either is a
    /// typo or a brace meant as text, which is escaped: `\\{` (fmt/F4).
    fn lone_brace_error(&mut self, s: &str, positions: &StrPositions, str_span: Span, char_index: usize, brace: char) {
        let byte = s.char_indices().nth(char_index).map(|(pos, _)| pos).unwrap_or(0);
        let at = str_span.start + positions.source_offset(byte);
        let (message, why) = if brace == '{' {
            ("unclosed `{` in string", "a `{` in a string starts an interpolation, which a `}` has to close")
        } else {
            ("`}` in string closes nothing", "braces in strings belong to interpolations, so a brace meant as text is escaped")
        };
        self.errors.push(ParseError {
            span: self.span(at, at + 1),
            message: message.to_string(),
            hint: Some(format!("write `\\{brace}` for a literal `{brace}`")),
            why: Some(why.to_string()),
        });
    }

    fn parse_pattern(&mut self) -> Result<Pattern, ParseError> {
        let start = self.current().span.start;
        let first = self.parse_single_pattern()?;

        if self.check(&TokenKind::Pipe) {
            let mut patterns = vec![first];
            while self.match_token(&TokenKind::Pipe) {
                patterns.push(self.parse_single_pattern()?);
            }
            let end = self.tokens[self.pos - 1].span.end;
            Ok(Pattern::new(self.next_id(), PatternKind::Or(patterns), self.span(start, end)))
        } else {
            Ok(first)
        }
    }

    fn parse_single_pattern(&mut self) -> Result<Pattern, ParseError> {
        let start = self.current().span.start;
        let kind = self.parse_pattern_kind()?;
        let end = self.tokens[self.pos - 1].span.end;
        Ok(Pattern::new(self.next_id(), kind, self.span(start, end)))
    }

    fn parse_pattern_kind(&mut self) -> Result<PatternKind, ParseError> {
        match self.current_kind().clone() {
            TokenKind::LParen => {
                self.advance();
                self.skip_newlines();
                let mut patterns = Vec::new();
                while !self.check(&TokenKind::RParen) && !self.at_end() {
                    patterns.push(self.parse_pattern()?);
                    if !self.list_continues(&TokenKind::RParen)? { break; }
                }
                self.skip_newlines();
                self.expect(&TokenKind::RParen)?;
                Ok(PatternKind::Tuple(patterns))
            }
            TokenKind::Ident(name) if name == "_" => {
                self.advance();
                Ok(PatternKind::Wildcard)
            }
            // OPT15: `x is none` — the absent branch named as a type. `none`
            // is a keyword, so it never reaches the identifier arm. No `as`
            // form: there's no payload to bind.
            TokenKind::None => {
                self.advance();
                Ok(PatternKind::TypePat { ty: TypeExpr::NoneType, binding: None })
            }
            TokenKind::Ident(name) => {
                let name_start = self.current().span.start;
                self.advance();

                // Qualified paths: `Enum.Variant`, and through a module,
                // `bits.BinaryParseError.UnexpectedEnd`, each optionally with
                // `(args)` or `{ fields }`. Stopping after one dot made the
                // module-qualified arm a parse error (#1474).
                let mut path = vec![name];
                let mut at = self.prev_span();
                while self.match_token(&TokenKind::Dot) {
                    path.push(self.expect_ident()?);
                    at = self.prev_span();
                }

                // rask#217: generic type patterns — `is Vec<i32>`, `is Map<K, V>`.
                // After `is`, `<` can't be a comparison, so consume generic args.
                let mut args = Vec::new();
                if self.check(&TokenKind::Lt) {
                    self.advance();
                    args = self.parse_generic_args_until_gt()?;
                }
                let written = TypeExpr::Named { path, args, at: WrittenAt(at) };
                if !written.args().is_empty() {
                    // Arguments only make sense on a type pattern.
                    let binding = if self.check(&TokenKind::As)
                        && matches!(self.peek(1), TokenKind::Ident(_))
                    {
                        self.advance();
                        Some(self.expect_ident()?)
                    } else {
                        None
                    };
                    return Ok(PatternKind::TypePat { ty: written, binding });
                }
                let name = written.to_string();

                if self.match_token(&TokenKind::LParen) {
                    // `Circle(r)`, `Point(x: 0, y)`, `Vertex(x as vx, ..)`.
                    // By position or by name is the declaration's call: with
                    // a label or `..` written it's by name here; otherwise
                    // desugar decides from what `name` declares.
                    self.skip_newlines();
                    let mut items: Vec<(Option<(String, Span)>, Pattern)> = Vec::new();
                    let mut rest = false;
                    while !self.check(&TokenKind::RParen) && !self.at_end() {
                        if self.match_token(&TokenKind::DotDot) {
                            rest = true;
                        } else if let Some(label) = self.take_label() {
                            let pattern = self.parse_pattern()?;
                            // `x: px` used to rename; a field's `:` now only
                            // tests, and `as` names, as everywhere else. A
                            // lowercase name in a pattern binds, unless it is
                            // a builtin type (`found: string`).
                            if let PatternKind::Ident(b) = &pattern.kind {
                                if !Self::is_type_name(b) && !rask_ast::primitives::is_builtin_value_type(b) {
                                    let label = &label.0;
                                    let fix = if b == label { label.clone() } else { format!("{label} as {b}") };
                                    self.record_error(ParseError {
                                        span: pattern.span,
                                        message: format!("`{label}: {b}` in a pattern doesn't rename the field"),
                                        hint: Some(format!("write `{fix}`")),
                                        why: Some("`field: pattern` tests the field; `as` gives a value a name".to_string()),
                                    });
                                }
                            }
                            items.push((Some(label), pattern));
                        } else {
                            items.push((None, self.parse_pattern()?));
                        }
                        if !self.list_continues(&TokenKind::RParen)? { break; }
                    }
                    self.skip_newlines();
                    self.expect(&TokenKind::RParen)?;
                    if !rest && items.iter().all(|(l, _)| l.is_none()) {
                        let fields: Vec<Pattern> = items.into_iter().map(|(_, p)| p).collect();
                        // `Dot()` and `Circle(_)` test what bare `Dot` and
                        // `Circle` test. One spelling: the bare name.
                        let all_wild = fields.iter().all(|p| matches!(p.kind, PatternKind::Wildcard));
                        if all_wild {
                            let written = if fields.is_empty() {
                                format!("{name}()")
                            } else {
                                format!("{name}({})", vec!["_"; fields.len()].join(", "))
                            };
                            let end = self.tokens[self.pos - 1].span.end;
                            self.record_error(ParseError {
                                span: self.span(name_start, end),
                                message: format!("`{written}` is spelled `{name}`"),
                                hint: Some(format!("write `{name}`")),
                                why: Some("a variant's bare name tests the variant whatever its payload; parentheses are for binding or testing what's inside".to_string()),
                            });
                        }
                        return Ok(PatternKind::Constructor { name, fields, as_type: None, name_span: at });
                    }
                    let mut fields = Vec::new();
                    for (label, pattern) in items {
                        if let (None, Some((field, field_span, binding, binding_span))) = (&label, pattern.as_field_rename()) {
                            let renamed = PatternKind::Ident(binding.to_string());
                            fields.push((field.to_string(), field_span, Pattern::new(self.next_id(), renamed, binding_span)));
                            continue;
                        }
                        match (label, pattern) {
                            (Some((l, at)), p) => fields.push((l, at, p)),
                            // Shorthand: `x` is `x: x`.
                            (None, p @ Pattern { kind: PatternKind::Ident(_), .. }) => {
                                let PatternKind::Ident(n) = &p.kind else { unreachable!() };
                                fields.push((n.clone(), p.span, p));
                            }
                            (None, _) => {
                                return Err(ParseError {
                                    span: self.tokens[self.pos - 1].span,
                                    message: format!("`{}(…)` mixes fields by name and by position", name),
                                    hint: Some("name the field this pattern is for: `field: pattern`".to_string()),
                                    why: Some("with a name or `..` written, every field is given by name; a bare name is short for `name: name`".to_string()),
                                });
                            }
                        }
                    }
                    Ok(PatternKind::Struct { name, fields, rest, name_span: at })
                } else if self.check(&TokenKind::As)
                    && matches!(self.peek(1), TokenKind::Ident(_))
                {
                    // ER23: type pattern `Type as binding`. Unqualified name
                    // without a constructor — interpret as a type match.
                    self.advance();
                    let binding = self.expect_ident()?;
                    Ok(PatternKind::TypePat { ty: written, binding: Some(binding) })
                } else {
                    Ok(PatternKind::Ident(name))
                }
            }
            TokenKind::Int(n, suffix) => {
                self.advance();
                let span = self.tokens[self.pos - 1].span.clone();
                let start = Box::new(Expr { id: self.next_id(), kind: ExprKind::Int(n, suffix.clone()), span });
                if self.match_token(&TokenKind::DotDotEq) {
                    let end = self.parse_single_pattern()?;
                    if let PatternKind::Literal(end_expr) = end.kind {
                        return Ok(PatternKind::Range { start, end: end_expr });
                    }
                    return Err(ParseError::expected("literal", self.current_kind(), self.current().span));
                }
                Ok(PatternKind::Literal(start))
            }
            TokenKind::String(s, positions) => {
                self.advance();
                let span = self.tokens[self.pos - 1].span.clone();
                let s = self.fixed_text(&s, &positions, span, "a pattern");
                Ok(PatternKind::Literal(Box::new(Expr { id: self.next_id(), kind: ExprKind::String(s), span })))
            }
            TokenKind::Bool(b) => {
                self.advance();
                let span = self.tokens[self.pos - 1].span.clone();
                Ok(PatternKind::Literal(Box::new(Expr { id: self.next_id(), kind: ExprKind::Bool(b), span })))
            }
            TokenKind::Char(c) => {
                self.advance();
                let span = self.tokens[self.pos - 1].span.clone();
                let start = Box::new(Expr { id: self.next_id(), kind: ExprKind::Char(c), span });
                if self.match_token(&TokenKind::DotDotEq) {
                    let end = self.parse_single_pattern()?;
                    if let PatternKind::Literal(end_expr) = end.kind {
                        return Ok(PatternKind::Range { start, end: end_expr });
                    }
                    return Err(ParseError::expected("literal", self.current_kind(), self.current().span));
                }
                Ok(PatternKind::Literal(start))
            }
            _ => Err(ParseError::expected(
                "pattern",
                self.current_kind(),
                self.current().span,
            )),
        }
    }

    // =========================================================================
    // Operator Precedence
    // =========================================================================

    // Binding powers come from `rask_ast::expr` (`BinOp::binding_power`,
    // `binding`), which the formatter reads too.
    const PREFIX_BP: u8 = binding::PREFIX;

    fn postfix_bp(&self) -> Option<u8> {
        match self.current_kind() {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::Dot | TokenKind::QuestionDot => Some(binding::MEMBER),
            TokenKind::Question | TokenKind::Bang => Some(binding::POSTFIX),
            TokenKind::ColonColon => Some(binding::MEMBER), // Same precedence as dot for better error messages
            _ => None,
        }
    }

    fn infix_bp(&self) -> Option<(u8, u8)> {
        let left = match self.current_kind() {
            TokenKind::QuestionQuestion | TokenKind::Catch => binding::COALESCE,
            TokenKind::DotDot | TokenKind::DotDotEq => binding::RANGE,
            kind => Self::token_binop(kind)?.binding_power(),
        };
        Some((left, left + 1))
    }

    /// The binary operator a token spells, if it spells one.
    fn token_binop(kind: &TokenKind) -> Option<BinOp> {
        Some(match kind {
            TokenKind::Plus => BinOp::Add,
            TokenKind::Minus => BinOp::Sub,
            TokenKind::Star => BinOp::Mul,
            TokenKind::Slash => BinOp::Div,
            TokenKind::Percent => BinOp::Mod,
            TokenKind::EqEq => BinOp::Eq,
            TokenKind::BangEq => BinOp::Ne,
            TokenKind::Lt => BinOp::Lt,
            TokenKind::Gt => BinOp::Gt,
            TokenKind::LtEq => BinOp::Le,
            TokenKind::GtEq => BinOp::Ge,
            TokenKind::AmpAmp => BinOp::And,
            TokenKind::PipePipe => BinOp::Or,
            TokenKind::Amp => BinOp::BitAnd,
            TokenKind::Pipe => BinOp::BitOr,
            TokenKind::Caret => BinOp::BitXor,
            TokenKind::LtLt => BinOp::Shl,
            TokenKind::GtGt => BinOp::Shr,
            _ => return None,
        })
    }

    fn parse_binop(&mut self) -> Result<BinOp, ParseError> {
        let Some(op) = Self::token_binop(self.current_kind()) else {
            return Err(ParseError::expected(
                "operator like '+' or '-'",
                self.current_kind(),
                self.current().span,
            ));
        };
        self.advance();
        Ok(op)
    }
}

/// Result of parsing: declarations plus any errors found.
#[derive(Debug)]
pub struct ParseResult {
    pub decls: Vec<Decl>,
    pub errors: Vec<ParseError>,
}

impl ParseResult {
    /// Returns true if parsing completed without errors.
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// What declares a type parameter list.
#[derive(Clone, Copy)]
enum ParamOwner {
    Interface,
    Struct,
    Enum,
    Function,
    TypeAlias,
}

impl ParamOwner {
    /// GT4: defaults belong to interfaces. Anyone else's, named for the error.
    fn refuses_defaults(self) -> Option<&'static str> {
        match self {
            ParamOwner::Interface => None,
            ParamOwner::Struct => Some("a struct"),
            ParamOwner::Enum => Some("an enum"),
            ParamOwner::Function => Some("a function"),
            ParamOwner::TypeAlias => Some("a type alias"),
        }
    }
}

/// A parser error with location and friendly message.
#[derive(Debug, Clone)]
pub struct ParseError {
    pub span: Span,
    pub message: String,
    pub hint: Option<String>,
    /// Why this is a rule, in the reader's terms. Most parse errors share the
    /// generic "expected valid syntax" line; set this when there's something
    /// more useful to say.
    pub why: Option<String>,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ParseError {}

impl ParseError {
    fn expected(expected: &str, found: &TokenKind, span: Span) -> Self {
        if matches!(expected, "a name" | "identifier") {
            if let Some(word) = found.keyword() {
                return Self {
                    span,
                    // Either the name is missing (`for in v`) or the keyword
                    // was meant as one (`let none = 1`); the message fits both.
                    message: format!("expected a name, found the keyword `{word}`"),
                    hint: Some(format!("a keyword can't be a name: to call it `{word}`, pick another, like `{word}_value`")),
                    why: Some(format!("the parser reads `{word}` as the keyword wherever it appears")),
                };
            }
        }
        let message = format_expected_message(expected, found);
        let hint = crate::hints::for_expected(expected, found).map(String::from);
        Self { span, message, hint, why: None }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Replace the generic "expected valid syntax" explanation with one that
    /// says what the actual rule is.
    fn with_why(mut self, why: impl Into<String>) -> Self {
        self.why = Some(why.into());
        self
    }

    fn not_implemented(feature: &str, hint: &str, span: Span) -> Self {
        Self {
            span,
            message: format!("{} are not yet implemented", feature),
            hint: Some(hint.to_string()),
            why: None,
        }
    }
}

/// Format a user-friendly "expected X, found Y" message.
fn format_expected_message(expected: &str, found: &TokenKind) -> String {
    // Handle common cases with specific messages
    match expected {
        "';'" | "newline or ';'" => "Expected ';' or newline after statement".to_string(),
        "':'" => format!("Expected ':', found {}", found.display_name()),
        "'{'" => format!("Expected '{{' to start block, found {}", found.display_name()),
        "'}'" => format!("Expected '}}' to close block, found {}", found.display_name()),
        "'('" => format!("Expected '(', found {}", found.display_name()),
        "')'" => {
            if matches!(found, TokenKind::Eof) {
                "Unclosed '(' - missing ')'".to_string()
            } else {
                format!("Expected ')', found {}", found.display_name())
            }
        }
        "'['" => format!("Expected '[', found {}", found.display_name()),
        "']'" => {
            if matches!(found, TokenKind::Eof) {
                "Unclosed '[' - missing ']'".to_string()
            } else {
                format!("Expected ']', found {}", found.display_name())
            }
        }
        "'>'" => format!("Expected '>', found {}", found.display_name()),
        "'='" => format!("Expected '=', found {}", found.display_name()),
        "a name" | "identifier" => format!("Expected name, found {}", found.display_name()),
        "expression" => format!("Expected expression, found {}", found.display_name()),
        "type" => format!("Expected type, found {}", found.display_name()),
        "pattern" => format!("Expected pattern, found {}", found.display_name()),
        "declaration (func, struct, enum, interface, extend, import, const)" => {
            format!("Expected declaration, found {}", found.display_name())
        }
        _ => format!("Expected {}, found {}", expected, found.display_name()),
    }
}

/// Keywords the expression parser accepts in prefix position. A function named
/// with one of these is shadowed at every call site; a function named with any
/// other keyword doesn't parse at all. The two need different explanations.
fn starts_an_expression(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Assert
            | TokenKind::Check
            | TokenKind::Comptime
            | TokenKind::If
            | TokenKind::Loop
            | TokenKind::Match
            | TokenKind::None
            | TokenKind::Select
            | TokenKind::SelectPriority
            | TokenKind::Try
            | TokenKind::Take
            | TokenKind::Unsafe
            | TokenKind::Using
            | TokenKind::With
            | TokenKind::For
            | TokenKind::While
            | TokenKind::Return
            | TokenKind::Break
            | TokenKind::Continue
    )
}

/// P5: `outer` has `inner` as a bare operand, on its left or its right, and
/// one of the two is bitwise. The message shows both groupings, so the fix is
/// one copy.
fn mixed_operators(span: Span, inner: BinOp, outer: BinOp, inner_on_left: bool) -> ParseError {
    let (i, o) = (inner.symbol(), outer.symbol());
    let (written, other) = if inner_on_left {
        (format!("(a {i} b) {o} c"), format!("a {i} (b {o} c)"))
    } else {
        (format!("a {o} (b {i} c)"), format!("(a {o} b) {i} c"))
    };
    ParseError {
        span,
        message: format!("`{i}` and `{o}` together need parentheses"),
        hint: Some(format!("this reads as `{written}`; write that, or `{other}` if you meant it")),
        why: Some(
            "where bitwise operators rank against arithmetic and each other differs between \
             languages, so Rask makes the grouping visible [type.operators/P5]"
                .to_string(),
        ),
    }
}

/// The six operators P2 refuses to chain: ordering and equality.
fn is_comparison_tok(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Lt | TokenKind::Gt | TokenKind::LtEq | TokenKind::GtEq
            | TokenKind::EqEq | TokenKind::BangEq
    )
}

/// How a comparison operator is spelled, for quoting it back in a diagnostic.
fn tok_text(kind: &TokenKind) -> &'static str {
    match kind {
        TokenKind::Lt => "<",
        TokenKind::Gt => ">",
        TokenKind::LtEq => "<=",
        TokenKind::GtEq => ">=",
        TokenKind::EqEq => "==",
        TokenKind::BangEq => "!=",
        _ => "?",
    }
}

/// Index of the closing quote of the char literal opening at `open`, if one
/// does: `'x'`, `'\n'`, `'\u{1F600}'`.
fn char_literal_end(chars: &[char], open: usize) -> Option<usize> {
    let close = if chars.get(open + 1) == Some(&'\\') {
        (open + 3..chars.len().min(open + 14)).find(|&j| chars[j] == '\'')?
    } else {
        open + 2
    };
    (chars.get(close) == Some(&'\'')).then_some(close)
}
