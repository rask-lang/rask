// SPDX-License-Identifier: (MIT OR Apache-2.0)

use rask_ast::decl::*;
use rask_ast::expr::*;
use rask_ast::stmt::*;
use rask_ast::Span;
use rask_ast::ty::TypeExpr;

use crate::comment::{self, CommentList};
use crate::config::FormatConfig;

pub struct Printer<'a> {
    output: String,
    indent: usize,
    source: &'a str,
    comments: CommentList,
    config: &'a FormatConfig,
    /// End of the declaration being printed. The pending-comment cursor is
    /// global and flushed opportunistically, and the block-end drain accepted any
    /// comment indented at least as deep as the block — which is every comment in
    /// every *later* declaration too. One function's body swallowed the comments
    /// out of the next one (#805).
    decl_end: usize,
    /// End of the innermost statement or expression being printed. Same problem
    /// one level down: a comment written in the *next* `if` was drained into the
    /// previous one's body, because both are indented the same.
    block_end: usize,
}

impl<'a> Printer<'a> {
    pub fn new(source: &'a str, comments: CommentList, config: &'a FormatConfig) -> Self {
        Self {
            output: String::new(),
            indent: 0,
            source,
            comments,
            config,
            decl_end: source.len(),
            block_end: source.len(),
        }
    }

    pub fn finish(mut self) -> String {
        // Comments left over after the last declaration. They get the same
        // blank-line treatment as a comment that precedes one: separation the
        // source had is kept, separation it didn't have isn't invented.
        //
        // This ran without either check, so a file ending in an explanatory
        // block came back with that block jammed against the closing brace —
        // and since `stdlib/` is held to `fmt --check`, a stdlib file could
        // fail the gate for a blank line no human would call a formatting
        // mistake (#1043).
        let rest: Vec<comment::Comment> = self.comments.take_rest();
        for c in rest {
            if self.has_blank_line_before(c.span.start) {
                self.emit_blank_line();
            }
            self.output.push_str(&c.text);
            self.output.push('\n');
        }
        // Ensure trailing newline
        if !self.output.ends_with('\n') {
            self.output.push('\n');
        }
        self.output
    }

    // --- Helpers ---

    fn emit(&mut self, s: &str) {
        self.output.push_str(s);
    }

    fn emit_newline(&mut self) {
        self.output.push('\n');
    }

    fn emit_indent(&mut self) {
        let spaces = self.indent * self.config.indent_width;
        for _ in 0..spaces {
            self.output.push(' ');
        }
    }

    fn emit_blank_line(&mut self) {
        if self.output.ends_with("\n\n") {
            return;
        }
        if !self.output.ends_with('\n') {
            self.output.push('\n');
        }
        self.output.push('\n');
    }

    fn emit_type_args(&mut self, args: &[TypeExpr]) {
        if args.is_empty() {
            return;
        }
        let written: Vec<String> = args.iter().map(TypeExpr::source).collect();
        self.emit(&format!("<{}>", written.join(", ")));
    }

    /// Whether a type declaration's `{ … }` body spanned lines in the source.
    /// From the brace on: the span starts at the first attribute, so
    /// `@resource` alone used to make every annotated `struct File { }` multiline.
    fn body_is_multiline(&self, span: Span) -> bool {
        let src = self.source_text(span);
        src.find('{').map_or(src, |i| &src[i..]).contains('\n')
    }

    fn source_text(&self, span: Span) -> &str {
        &self.source[span.start..span.end]
    }

    /// Check if there's a blank line in the source immediately before `pos`,
    /// scanning backward through whitespace only. Returns true if 2+ newlines
    /// are found before hitting non-whitespace content.
    fn has_blank_line_before(&self, pos: usize) -> bool {
        let bytes = self.source.as_bytes();
        let mut newlines = 0;
        let mut p = pos;
        while p > 0 {
            p -= 1;
            match bytes[p] {
                b'\n' => newlines += 1,
                b' ' | b'\t' | b'\r' => {}
                _ => break,
            }
        }
        newlines >= 2
    }

    /// Take comments before `pos`, emit them with proper blank lines.
    /// Returns the comments so caller can check blank line between last comment and next item.
    fn emit_comments_before(&mut self, pos: usize, emit_blank_before_first: bool) -> Vec<comment::Comment> {
        let comments = self.comments.take_before(pos);
        for (i, c) in comments.iter().enumerate() {
            if i == 0 && emit_blank_before_first && self.has_blank_line_before(c.span.start) {
                self.emit_blank_line();
            } else if i > 0 && self.has_blank_line_before(c.span.start) {
                self.emit_blank_line();
            }
            self.emit_indent();
            self.output.push_str(&c.text);
            self.emit_newline();
        }
        comments
    }

    /// Try to emit a trailing comment on the same line as the code.
    /// Returns true if a trailing comment was emitted.
    ///
    /// The test is on the comment's own line, not on the span it came after: a
    /// statement's span runs to the newline that terminates it, and that newline
    /// is *past* the trailing comment, so comparing against the span end said
    /// "not on this line" every time. Every trailing comment in the tree was
    /// getting moved onto a line of its own, which changes what it annotates —
    /// `let a = 4  // one` documents `a`, and above the next line it reads as
    /// documenting that instead (#801).
    fn try_emit_trailing_comment(&mut self, span_end: usize) -> bool {
        let Some(c) = self.comments.peek_next() else { return false };
        let (cstart, cend) = (c.span.start, c.span.end);
        if cstart >= self.source.len() {
            return false;
        }
        let bytes = self.source.as_bytes();

        // A comment with nothing but whitespace before it on its line is a
        // standalone comment and keeps its own line.
        let mut line_start = cstart;
        while line_start > 0 && bytes[line_start - 1] != b'\n' {
            line_start -= 1;
        }
        let before = &self.source[line_start..cstart];
        if before.trim().is_empty() {
            return false;
        }

        if cstart >= span_end {
            // The span stopped before the comment, so "same line" is the gap.
            let mut content_end = span_end;
            while content_end > 0 && bytes[content_end - 1].is_ascii_whitespace() {
                content_end -= 1;
            }
            if self.source[content_end..cstart].contains('\n') {
                return false;
            }
        } else if cend < span_end && !self.only_whitespace_and_comments(cend, span_end) {
            // The span swallowed the comment. Nothing but whitespace and further
            // comments may follow it inside the span — real code after it means
            // the comment is partway through a multi-line statement and stays
            // where it is. Further *comments* are fine: a statement's span runs
            // past any standalone comments that follow it, so requiring bare
            // whitespace here made the trailing comment move on the second pass
            // whenever another comment came after it.
            return false;
        }

        let Some(c) = self.comments.advance() else { return false };
        // Preserve the original spacing, with a two-space minimum.
        let spaces = (before.len() - before.trim_end().len()).max(2);
        for _ in 0..spaces {
            self.output.push(' ');
        }
        self.output.push_str(&c.text);
        true
    }

    /// Whether `source[from..to]` holds nothing but whitespace and comments.
    fn only_whitespace_and_comments(&self, from: usize, to: usize) -> bool {
        let bytes = self.source.as_bytes();
        let mut i = from;
        while i < to {
            if bytes[i].is_ascii_whitespace() {
                i += 1;
            } else if bytes[i] == b'/' && i + 1 < to && bytes[i + 1] == b'/' {
                while i < to && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if bytes[i] == b'/' && i + 1 < to && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < to && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(to);
            } else {
                return false;
            }
        }
        true
    }

    /// Get the indentation level (in spaces) of a source position by scanning back to line start.
    fn source_indent_at(&self, pos: usize) -> usize {
        let bytes = self.source.as_bytes();
        let mut p = pos;
        while p > 0 && bytes[p - 1] != b'\n' {
            p -= 1;
        }
        let mut spaces = 0;
        while p + spaces < pos && bytes[p + spaces] == b' ' {
            spaces += 1;
        }
        spaces
    }

    /// Emit every pending comment that starts before `pos` and stands on a line of
    /// its own, each at the current indent.
    ///
    /// A struct field and an enum variant aren't statements, so nothing was
    /// flushing the comments written among them. They stayed pending until the
    /// *next declaration* emitted them — below the closing brace, where a comment
    /// about a variant reads as a comment about whatever comes next. `stdlib/os.rk`
    /// lost four doc comments out of `Metadata` that way (#805).
    fn emit_standalone_comments_before(&mut self, pos: usize) {
        loop {
            let Some(c) = self.comments.peek_next() else { break };
            if c.span.start >= pos {
                break;
            }
            if !self.comment_is_standalone(c.span.start) {
                break;
            }
            let start = c.span.start;
            let Some(c) = self.comments.advance() else { break };
            if self.has_blank_line_before(start) {
                self.emit_blank_line();
            }
            self.emit_indent();
            self.output.push_str(&c.text);
            self.emit_newline();
        }
    }

    /// Emit the next pending comment inline when it's a trailing comment starting
    /// before `limit`.
    ///
    /// `try_emit_trailing_comment` tests "same line as this span", which a member
    /// with no span of its own can't answer. Source order does: members are printed
    /// in order, so the first trailing comment still pending inside the
    /// declaration belongs to the member just printed.
    fn try_emit_trailing_comment_before(&mut self, limit: usize) -> bool {
        let Some(c) = self.comments.peek_next() else { return false };
        let start = c.span.start;
        if start >= limit || start >= self.source.len() {
            return false;
        }
        if self.comment_is_standalone(start) {
            return false;
        }
        let before = self.line_prefix_before(start);
        let spaces = (before.len() - before.trim_end().len()).max(2);
        let Some(c) = self.comments.advance() else { return false };
        for _ in 0..spaces {
            self.output.push(' ');
        }
        self.output.push_str(&c.text);
        true
    }

    /// An enum value as written (`-0x7F`, `1_000u8`), spaces dropped. A
    /// comment inside it stays where it is and is used up here, so it isn't
    /// printed again as the variant's trailing comment. Only a block comment
    /// can sit inside: the value ends at the line's end.
    fn discriminant_text(&mut self, span: Span) -> String {
        let squeeze = |t: &str| t.split_whitespace().collect::<String>();
        let mut out = String::new();
        let mut pos = span.start;
        while let Some(c) = self.comments.peek_next() {
            if c.span.start < span.start || c.span.start >= span.end {
                break;
            }
            let Some(c) = self.comments.advance() else { break };
            out.push_str(&squeeze(&self.source[pos..c.span.start]));
            out.push_str(&c.text);
            pos = c.span.end;
        }
        out.push_str(&squeeze(&self.source[pos..span.end]));
        out
    }

    /// The text between the start of a comment's line and the comment itself.
    fn line_prefix_before(&self, pos: usize) -> &str {
        let bytes = self.source.as_bytes();
        let mut line_start = pos;
        while line_start > 0 && bytes[line_start - 1] != b'\n' {
            line_start -= 1;
        }
        &self.source[line_start..pos]
    }

    /// A comment with nothing but whitespace before it on its line.
    fn comment_is_standalone(&self, pos: usize) -> bool {
        self.line_prefix_before(pos).trim().is_empty()
    }

    /// Consume trailing comments that belong to the current block (at current indent or deeper).
    fn consume_trailing_block_comments(&mut self) {
        let min_indent = self.indent * self.config.indent_width;
        loop {
            let c = match self.comments.peek_next() {
                Some(c) => c,
                None => break,
            };
            // Never past the node being printed: a comment beyond it belongs to a
            // later statement or declaration, whatever its indent.
            if c.span.start >= self.decl_end.min(self.block_end) {
                break;
            }
            let comment_indent = self.source_indent_at(c.span.start);
            if comment_indent < min_indent {
                break;
            }
            let Some(c) = self.comments.advance() else { break; };
            if self.has_blank_line_before(c.span.start) {
                self.emit_blank_line();
            }
            self.emit_indent();
            self.output.push_str(&c.text);
            self.emit_newline();
        }
    }

    /// A written type in Rask syntax.
    fn format_type(&self, ty: &rask_ast::ty::TypeExpr) -> String {
        ty.source()
    }

    /// The offset of the `extern` keyword when this declaration came from a block.
    fn extern_block_start(decl: &Decl) -> Option<usize> {
        match &decl.kind {
            DeclKind::Extern(e) => e.block_start,
            _ => None,
        }
    }

    // --- File ---

    pub fn format_file(&mut self, decls: &[Decl]) {
        let mut is_first = true;
        let mut prev_was_import = false;

        // `extern "C" { … }` flattens into one declaration per member, so the
        // block has to be put back together here. Members carry the offset of
        // their own `extern` keyword, which groups them without merging two
        // blocks that were written apart (#805).
        let mut i = 0;
        while i < decls.len() {
            let decl = &decls[i];
            let block = Self::extern_block_start(decl);
            let mut run = 1;
            if block.is_some() {
                while i + run < decls.len() && Self::extern_block_start(&decls[i + run]) == block {
                    run += 1;
                }
            }
            let members = &decls[i..i + run];
            i += run;

            let is_import = matches!(decl.kind, DeclKind::Import(_));

            // Emit comments before this decl (with blank lines from source).
            // For a block, the bound is the `extern` keyword — a comment written
            // inside the braces belongs to the member it precedes, not above the
            // block.
            let decl_start = block.unwrap_or(decl.span.start);
            let comments = self.emit_comments_before(decl_start, !is_first);

            // Blank line between previous decl/comment and this decl
            if !is_first && comments.is_empty() {
                if !(prev_was_import && is_import) {
                    self.emit_blank_line();
                }
            }

            // Blank line between last comment and decl (if source had one)
            if !comments.is_empty() && self.has_blank_line_before(decl_start) {
                self.emit_blank_line();
            } else if !is_first && comments.is_empty() {
                // Already handled above
            }

            if block.is_some() {
                self.format_extern_block(members);
            } else {
                self.decl_end = decl.span.end;
                self.format_decl(decl);
                self.decl_end = self.source.len();
            }
            if !self.output.ends_with('\n') {
                self.emit_newline();
            }

            is_first = false;
            prev_was_import = is_import;
        }
    }

    /// Print the members of one `extern "C" { … }` back inside its braces.
    ///
    /// Each member keeps its own span, so a comment written beside one lands
    /// beside it rather than below the block — which is what the flattened form
    /// could not express.
    fn format_extern_block(&mut self, members: &[Decl]) {
        let (abi, attrs) = match &members[0].kind {
            DeclKind::Extern(e) => (e.abi.clone(), e.attrs.clone()),
            _ => return,
        };
        self.emit_indent();
        self.emit_extern_attrs(&attrs);
        self.emit("extern \"");
        self.emit(&abi);
        self.emit("\" {");
        self.emit_newline();
        self.indent += 1;
        let mut first = true;
        for m in members {
            let DeclKind::Extern(e) = &m.kind else { continue };
            let comments = self.emit_comments_before(m.span.start, !first);
            if !first && comments.is_empty() && self.has_blank_line_before(m.span.start) {
                self.emit_blank_line();
            }
            self.decl_end = m.span.end;
            self.format_extern_member(e);
            self.decl_end = self.source.len();
            self.emit_newline();
            first = false;
        }
        // A comment on the last line inside the braces belongs in here, not after.
        let close = self.source[members[members.len() - 1].span.end..]
            .find('}')
            .map(|off| members[members.len() - 1].span.end + off)
            .unwrap_or(self.source.len());
        self.emit_comments_before(close, false);
        self.indent -= 1;
        self.emit_indent();
        self.emit("}");
        self.emit_newline();
    }

    // --- Declarations ---

    fn format_decl(&mut self, decl: &Decl) {
        match &decl.kind {
            DeclKind::Fn(f) => self.format_fn_decl(f, false, false),
            DeclKind::Struct(s) => self.format_struct_decl(s, decl.span),
            DeclKind::Enum(e) => self.format_enum_decl(e, decl.span),
            DeclKind::Interface(t) => self.format_interface_decl(t),
            DeclKind::Impl(i) => self.format_impl_decl(i),
            DeclKind::Import(i) => self.format_import_decl(i),
            DeclKind::Export(e) => self.format_export_decl(e),
            DeclKind::Const(c) => self.format_const_decl(c),
            DeclKind::Test(t) => self.format_test_decl(t),
            DeclKind::Benchmark(b) => self.format_benchmark_decl(b),
            DeclKind::Extern(e) => self.format_extern_decl(e),
            DeclKind::Union(u) => self.format_union_decl(u, decl.span),
            DeclKind::Annotation(a) => self.format_annotation_decl(a),
            DeclKind::TypeAlias(t) => self.format_type_alias_decl(t),
            DeclKind::CImport(ci) => {
                self.emit("import c ");
                if ci.headers.len() == 1 {
                    self.emit(&format!("\"{}\"", ci.headers[0]));
                } else {
                    self.emit("{ ");
                    for (i, h) in ci.headers.iter().enumerate() {
                        if i > 0 { self.emit(", "); }
                        self.emit(&format!("\"{}\"", h));
                    }
                    self.emit(" }");
                }
                if ci.alias != "c" {
                    self.emit(&format!(" as {}", ci.alias));
                }
                if !ci.hiding.is_empty() {
                    self.emit(" hiding { ");
                    self.emit(&ci.hiding.join(", "));
                    self.emit(" }");
                }
                self.emit_newline();
            }
        }
    }

    fn format_fn_decl(&mut self, f: &FnDecl, is_method: bool, is_interface_decl: bool) {
        // A method inside an `extend` block is not a statement or an expression, so
        // without this its body's comment drain was bounded only by the whole
        // `extend` — and pulled the comments out of every method after it.
        // `stdlib/json.rk` collected seven of them into `JsonParser.new` (#805).
        let outer_block_end = self.block_end;
        if f.span.end > 0 {
            self.block_end = f.span.end;
        }
        self.format_fn_decl_inner(f, is_method, is_interface_decl);
        self.block_end = outer_block_end;
    }

    fn format_fn_decl_inner(&mut self, f: &FnDecl, is_method: bool, is_interface_decl: bool) {
        if !is_method {
            self.emit_indent();
        }

        // The parser marks a claim with the compiler's `claim` attribute; it's
        // written as the keyword (type.claims/CL1).
        let is_claim = f.attrs.iter().any(|a| a.is("claim"));
        let written: Vec<_> = f.attrs.iter().filter(|a| !a.is("claim")).collect();
        for (i, attr) in written.iter().enumerate() {
            if i > 0 {
                self.emit_indent();
            }
            self.emit_attr(attr);
            self.emit_newline();
        }

        // A comment written between the attributes and `func`. The
        // declaration's span starts at the first `@`, so the comment sits
        // *inside* it and the top-level flush leaves it pending — it then came
        // out at the next emission point, which is the first statement of the
        // body. `f.span.start` is the `func` keyword, which is the bound that
        // keeps it where it was written.
        if !written.is_empty() {
            self.emit_standalone_comments_before(f.span.start);
            self.emit_indent();
        }

        // A C-callable definition is public by being `extern "C"`; printing
        // it as `public func` would make it a plain Rask function.
        if let Some(abi) = &f.abi {
            self.emit("extern \"");
            self.emit(abi);
            self.emit("\" ");
        } else if f.is_private {
            self.emit("private ");
        } else if f.is_pub {
            self.emit("public ");
        }
        if f.is_comptime {
            self.emit("comptime ");
        }
        if f.is_unsafe {
            self.emit("unsafe ");
        }
        self.emit(if is_claim { "claim " } else { "func " });
        let name = f.name.as_str();
        self.emit(name);

        if !f.type_params.is_empty() {
            self.emit("<");
            for (i, tp) in f.type_params.iter().enumerate() {
                if i > 0 {
                    self.emit(", ");
                }
                self.format_type_param(tp);
            }
            self.emit(">");
        }

        self.emit("(");
        for (i, param) in f.params.iter().enumerate() {
            if i > 0 {
                self.emit(", ");
            }
            self.format_param(param);
        }
        self.emit(")");

        // `@noreturn` is the result; the attribute already printed says it.
        if let Some(ref ret_ty) = f.ret_ty.as_ref().filter(|t| **t != rask_ast::ty::TypeExpr::NoReturn) {
            self.emit(" -> ");
            let ty = self.format_type(ret_ty);
            self.emit(&ty);
        }

        if f.body.is_empty() && is_interface_decl {
            // Interface method declaration with no body — no braces
        } else if f.body.is_empty() && self.comments_within(f.span) {
            // A body that holds nothing but a comment. `{}` would drop the comment
            // out of the braces entirely — it escaped to column 0 below the
            // enclosing `extend` (#805).
            self.emit(" {");
            self.emit_newline();
            self.indent += 1;
            self.consume_trailing_block_comments();
            self.indent -= 1;
            self.emit_indent();
            self.emit("}");
        } else if f.body.is_empty() {
            // `{}` for a function body: that's what hand-written Rask uses (137
            // sites, 103 of them `func main() {}`), against `{ }` which appears
            // 378 times and only ever in `stdlib/`'s signature stubs. An empty
            // *type* body goes the other way, 47 to 4, and gets `{ }`.
            self.emit(" {}");
        } else {
            self.emit(" {");
            self.emit_newline();
            self.indent += 1;
            self.format_stmts(&f.body);
            self.indent -= 1;
            self.emit_indent();
            self.emit("}");
        }
    }

    fn format_type_param(&mut self, tp: &TypeParam) {
        if tp.is_comptime {
            self.emit("comptime ");
        }
        self.emit(&tp.name);
        if let Some(ref ct) = tp.comptime_type {
            self.emit(": ");
            self.emit(&ct.source());
        }
        for (i, bound) in tp.bounds.iter().enumerate() {
            if i == 0 {
                self.emit(": ");
            } else {
                self.emit(" + ");
            }
            self.emit(&bound.ty.source());
        }
    }

    /// `deleting` before `mutate`: it implies `mutate`, so printing both would be
    /// redundant and printing only `mutate` would lose the declaration — which
    /// then contradicts the call site's `deleting` marker.
    fn emit_param_mode(&mut self, param: &Param) {
        if param.is_take {
            self.emit("take ");
        } else if param.is_deleting {
            self.emit("deleting ");
        } else if param.is_mutate {
            self.emit("mutate ");
        }
    }

    fn format_param(&mut self, param: &Param) {
        if param.name == "self" {
            self.emit_param_mode(param);
            self.emit("self");
        } else {
            self.emit_param_mode(param);
            self.emit(&param.name);
            if let Some(ty) = &param.ty {
                self.emit(": ");
                let ty = self.format_type(ty);
                self.emit(&ty);
            }
            if let Some(ref default) = param.default {
                self.emit(" = ");
                self.format_expr(default);
            }
        }
    }

    fn format_struct_decl(&mut self, s: &StructDecl, span: Span) {
        self.emit_indent();

        if s.attrs.iter().any(|a| a.is(rask_ast::attr::OPAQUE)) {
            for attr in s.attrs.iter().filter(|a| !a.is(rask_ast::attr::OPAQUE)) {
                self.emit_attr(attr);
                self.emit_newline();
                self.emit_indent();
            }
            self.emit("extern \"C\" struct ");
            self.emit(&s.name);
            self.emit_newline();
            return;
        }

        for attr in &s.attrs {
            self.emit_attr(attr);
            self.emit_newline();
            self.emit_indent();
        }

        if s.is_pub {
            self.emit("public ");
        }
        self.emit("struct ");
        let name = s.name.as_str();
        self.emit(name);

        if !s.type_params.is_empty() {
            self.emit("<");
            for (i, tp) in s.type_params.iter().enumerate() {
                if i > 0 {
                    self.emit(", ");
                }
                self.format_type_param(tp);
            }
            self.emit(">");
        }

        let source_is_multiline = self.body_is_multiline(span);
        let has_methods = !s.methods.is_empty();

        if !source_is_multiline && !has_methods && s.fields.is_empty() {
            self.emit(" { }");
        } else if !source_is_multiline && !has_methods && s.fields.len() <= 4 && self.struct_fields_fit_one_line(&s.fields) {
            // Inline style: struct Vec3 { x: f64, y: f64, z: f64 }
            self.emit(" { ");
            for (i, field) in s.fields.iter().enumerate() {
                if i > 0 {
                    self.emit(", ");
                }
                for attr in &field.attrs {
                    self.emit_attr(attr);
                    self.emit(" ");
                }
                match field.visibility {
                    FieldVisibility::Private => self.emit("private "),
                    FieldVisibility::Public => self.emit("public "),
                    FieldVisibility::Package => {},
                }
                self.emit(&field.name);
                self.emit(": ");
                let ty = self.format_type(&field.ty);
                self.emit(&ty);
                if let Some(default) = &field.default {
                    self.emit(" = ");
                    self.format_expr(default);
                }
            }
            self.emit(" }");
        } else {
            // Multi-line style: no commas
            self.emit(" {");
            self.emit_newline();

            self.indent += 1;
            for (i, field) in s.fields.iter().enumerate() {
                // A trailing comment belongs to this field only if it comes before
                // the next one. Bounding by the declaration's end instead attached
                // the first pending comment to the first field, whatever line it
                // was really on — `Node { value, next // about next }` moved the
                // comment up onto `value`.
                let next_member = s
                    .fields
                    .get(i + 1)
                    .map(|f| f.name_span.start)
                    .unwrap_or(span.end);
                self.emit_standalone_comments_before(field.name_span.start);
                for attr in &field.attrs {
                    self.emit_indent();
                    self.emit_attr(attr);
                    self.emit_newline();
                }
                self.emit_indent();
                match field.visibility {
                    FieldVisibility::Private => self.emit("private "),
                    FieldVisibility::Public => self.emit("public "),
                    FieldVisibility::Package => {},
                }
                self.emit(&field.name);
                self.emit(": ");
                let ty = self.format_type(&field.ty);
                self.emit(&ty);
                if let Some(default) = &field.default {
                    self.emit(" = ");
                    self.format_expr(default);
                }
                self.try_emit_trailing_comment_before(next_member);
                self.emit_newline();
            }
            if !s.methods.is_empty() {
                self.emit_newline();
                let mut first = true;
                for method in &s.methods {
                    if !first {
                        self.emit_blank_line();
                    }
                    self.emit_indent();
                    self.format_fn_decl(method, true, false);
                    self.emit_newline();
                    first = false;
                }
            }
            self.indent -= 1;
            self.emit_indent();
            self.emit("}");
        }
    }

    fn struct_fields_fit_one_line(&self, fields: &[Field]) -> bool {
        let est: usize = fields.iter().map(|f| {
            f.name.len() + 2 + f.ty.source().len() + match f.visibility {
                FieldVisibility::Private => 8,
                FieldVisibility::Public => 7,
                FieldVisibility::Package => 0,
            }
        }).sum::<usize>() + (fields.len().saturating_sub(1) * 2);
        est < 60
    }

    fn format_union_decl(&mut self, u: &UnionDecl, span: Span) {
        self.emit_indent();

        for attr in &u.attrs {
            self.emit_attr(attr);
            self.emit_newline();
            self.emit_indent();
        }

        if u.is_pub {
            self.emit("public ");
        }
        self.emit("union ");
        self.emit(&u.name);

        let source_is_multiline = self.body_is_multiline(span);

        if !source_is_multiline && u.fields.is_empty() {
            self.emit(" { }");
        } else if !source_is_multiline && u.fields.len() <= 4 && self.struct_fields_fit_one_line(&u.fields) {
            self.emit(" { ");
            for (i, field) in u.fields.iter().enumerate() {
                if i > 0 {
                    self.emit(", ");
                }
                match field.visibility {
                    FieldVisibility::Private => self.emit("private "),
                    FieldVisibility::Public => self.emit("public "),
                    FieldVisibility::Package => {},
                }
                self.emit(&field.name);
                self.emit(": ");
                let ty = self.format_type(&field.ty);
                self.emit(&ty);
            }
            self.emit(" }");
        } else {
            self.emit(" {");
            self.emit_newline();

            self.indent += 1;
            for field in &u.fields {
                self.emit_indent();
                match field.visibility {
                    FieldVisibility::Private => self.emit("private "),
                    FieldVisibility::Public => self.emit("public "),
                    FieldVisibility::Package => {},
                }
                self.emit(&field.name);
                self.emit(": ");
                let ty = self.format_type(&field.ty);
                self.emit(&ty);
                self.emit_newline();
            }
            self.indent -= 1;
            self.emit_indent();
            self.emit("}");
        }
    }

    fn format_annotation_decl(&mut self, a: &rask_ast::decl::AnnotationDecl) {
        self.emit_indent();
        if a.is_pub {
            self.emit("public ");
        }
        self.emit("annotation @");
        self.emit(&a.name);
        self.emit(" {");
        self.emit_newline();
        self.indent += 1;
        for field in &a.fields {
            self.emit_indent();
            self.emit(&field.name);
            self.emit(": ");
            let ty = self.format_type(&field.ty);
            self.emit(&ty);
            if let Some(default) = &field.default {
                self.emit(" = ");
                self.format_expr(default);
            }
            self.emit_newline();
        }
        self.indent -= 1;
        self.emit_indent();
        self.emit("}");
    }

    fn format_enum_decl(&mut self, e: &EnumDecl, span: Span) {
        self.emit_indent();

        // Enums were the one declaration whose attributes weren't printed, so
        // `@message` disappeared and the derived `message()` went with it — the
        // formatted file then failed to check on a call the source made (#805).
        for attr in &e.attrs {
            self.emit_attr(attr);
            self.emit_newline();
            self.emit_indent();
        }

        if e.is_pub {
            self.emit("public ");
        }
        self.emit("enum ");
        let name = e.name.as_str();
        self.emit(name);

        if !e.type_params.is_empty() {
            self.emit("<");
            for (i, tp) in e.type_params.iter().enumerate() {
                if i > 0 {
                    self.emit(", ");
                }
                self.format_type_param(tp);
            }
            self.emit(">");
        }
        // E14/E15: the backing type and each `= N` decide what the variants are
        // as numbers. Dropping them renumbered the variants from 0 (#2350).
        if let Some(bt) = &e.backing_type {
            let ty = self.format_type(bt);
            self.emit(": ");
            self.emit(&ty);
        }

        let source_is_multiline = self.body_is_multiline(span);
        let all_fieldless = e.variants.iter().all(|v| v.fields.is_empty());
        let has_methods = !e.methods.is_empty();

        if !source_is_multiline && !has_methods && e.variants.is_empty() {
            self.emit(" { }");
        } else if !source_is_multiline && !has_methods && all_fieldless && self.enum_variants_fit_one_line(&e.variants) {
            // Inline style: enum Dir { N, S, E, W }
            self.emit(" { ");
            for (i, variant) in e.variants.iter().enumerate() {
                if i > 0 {
                    self.emit(", ");
                }
                self.emit(&variant.name);
                if let Some(d) = variant.discriminant {
                    let text = self.discriminant_text(d.span);
                    self.emit(&format!(" = {text}"));
                }
            }
            self.emit(" }");
        } else {
            // Multi-line style: no commas
            self.emit(" {");
            self.emit_newline();

            self.indent += 1;
            for (i, variant) in e.variants.iter().enumerate() {
                let next_member = e
                    .variants
                    .get(i + 1)
                    .map(|v| v.name_span.start)
                    .unwrap_or(span.end);
                self.emit_standalone_comments_before(variant.name_span.start);
                self.emit_indent();
                // A per-variant `@message("…")` is what the derived message
                // actually reads.
                for attr in &variant.attrs {
                    self.emit_attr(attr);
                    self.emit_newline();
                    self.emit_indent();
                }
                self.emit(&variant.name);
                if !variant.fields.is_empty() {
                    let is_tuple = variant.fields.first().map_or(false, |f| {
                        f.name.starts_with('_') && f.name[1..].parse::<usize>().is_ok()
                            || f.name.parse::<usize>().is_ok()
                    });
                    if is_tuple {
                        self.emit("(");
                        for (i, field) in variant.fields.iter().enumerate() {
                            if i > 0 {
                                self.emit(", ");
                            }
                            let ty = self.format_type(&field.ty);
                            self.emit(&ty);
                        }
                        self.emit(")");
                    } else {
                        self.emit("(");
                        for (i, field) in variant.fields.iter().enumerate() {
                            if i > 0 {
                                self.emit(", ");
                            }
                            self.emit(&field.name);
                            self.emit(": ");
                            let ty = self.format_type(&field.ty);
                            self.emit(&ty);
                        }
                        self.emit(")");
                    }
                }
                if let Some(d) = variant.discriminant {
                    let text = self.discriminant_text(d.span);
                    self.emit(&format!(" = {text}"));
                }
                self.try_emit_trailing_comment_before(next_member);
                self.emit_newline();
            }
            if !e.methods.is_empty() {
                self.emit_newline();
                let mut first = true;
                for method in &e.methods {
                    if !first {
                        self.emit_blank_line();
                    }
                    self.emit_indent();
                    self.format_fn_decl(method, true, false);
                    self.emit_newline();
                    first = false;
                }
            }
            self.indent -= 1;
            self.emit_indent();
            self.emit("}");
        }
    }

    fn enum_variants_fit_one_line(&self, variants: &[Variant]) -> bool {
        let est: usize = variants
            .iter()
            .map(|v| v.name.len() + v.discriminant.map_or(0, |d| d.span.end - d.span.start + 3))
            .sum::<usize>()
            + (variants.len().saturating_sub(1) * 2);
        est < 60
    }

    fn format_interface_decl(&mut self, t: &InterfaceDecl) {
        self.emit_indent();

        // Attributes, `unsafe`, `duck` and super-interfaces were all dropped. Losing
        // `duck` is the one that changes the program: a duck interface matches by
        // shape and a plain one has to be declared, so the conformance the
        // source relied on stopped existing (#805).
        for attr in &t.attrs {
            self.emit_attr(attr);
            self.emit_newline();
            self.emit_indent();
        }

        if t.is_pub {
            self.emit("public ");
        }
        if t.is_unsafe {
            self.emit("unsafe ");
        }
        if t.is_duck {
            self.emit("duck ");
        }
        self.emit("interface ");
        self.emit(&t.name);
        // GT1: the parameter list. Dropping it changes the program the same way
        // dropping `duck` does — the conformance the source declared stops
        // being the one the interface asks for.
        if !t.type_params.is_empty() {
            let params: Vec<String> = t.type_params.iter().map(Self::type_param_text).collect();
            self.emit(&format!("<{}>", params.join(", ")));
        }
        for (i, sup) in t.super_interfaces.iter().enumerate() {
            self.emit(if i == 0 { ": " } else { ", " });
            self.emit(&sup.source());
        }
        self.emit(" {");
        self.emit_newline();

        self.indent += 1;
        // AT1: associated types come first — they're what the methods below
        // are written in terms of.
        for a in &t.assoc_types {
            self.emit_indent();
            self.emit(&format!("type {}", a.name));
            if !a.bounds.is_empty() {
                self.emit(&format!(": {}", Self::bounds_text(&a.bounds)));
            }
            if let Some(d) = &a.default {
                self.emit(&format!(" = {}", d.source()));
            }
            self.emit_newline();
        }
        if !t.assoc_types.is_empty() && !t.methods.is_empty() {
            self.emit_blank_line();
        }
        self.format_block_members(&t.methods, true);
        self.indent -= 1;
        self.emit_indent();
        self.emit("}");
    }

    /// The members of an `extend` or `interface` body.
    ///
    /// Comments between them belong where they were written. Nothing consumed
    /// them here, so a `///` on a method stayed unclaimed until the body's first
    /// statement picked it up — and the doc comment ended up *inside* the method
    /// it documented. Blank lines follow the source too, instead of one being
    /// inserted between every pair of members (#805).
    fn format_block_members(&mut self, methods: &[FnDecl], is_interface_decl: bool) {
        let mut is_first = true;
        for method in methods {
            // Its attributes and modifiers, not the `func` its span starts at:
            // looking back for a blank line from `func` met `public` and found
            // none.
            let start = method.decl_start;
            let comments = self.emit_comments_before(start, !is_first);
            let blank_in_source = self.has_blank_line_before(start);
            if comments.is_empty() {
                if !is_first && blank_in_source {
                    self.emit_blank_line();
                }
            } else if blank_in_source {
                self.emit_blank_line();
            }
            self.emit_indent();
            self.format_fn_decl(method, true, is_interface_decl);
            self.emit_newline();
            is_first = false;
        }
    }

    fn format_impl_decl(&mut self, imp: &ImplDecl) {
        self.emit_indent();
        if imp.is_pub {
            self.emit("public ");
        }
        if imp.is_unsafe {
            self.emit("unsafe ");
        }
        if let Some(name) = &imp.interface {
            self.emit(&imp.target_ty.source());
            self.emit(" implements ");
            self.emit(&name.source());
        } else {
            self.emit("extend ");
            self.emit(&imp.target_ty.source());
        }
        if !imp.where_bounds.is_empty() {
            let clause: Vec<String> = imp.where_bounds.iter()
                .map(|tp| format!("{}: {}", tp.name, Self::bounds_text(&tp.bounds)))
                .collect();
            self.emit(" where ");
            self.emit(&clause.join(", "));
        }
        self.emit(" {");
        self.emit_newline();

        self.indent += 1;
        // AT2: what this conformance answers with.
        for b in &imp.assoc_bindings {
            self.emit_indent();
            self.emit(&format!("type {} = {}", b.name, b.ty.source()));
            self.emit_newline();
        }
        if !imp.assoc_bindings.is_empty() && !imp.methods.is_empty() {
            self.emit_blank_line();
        }
        self.format_block_members(&imp.methods, false);
        self.indent -= 1;
        self.emit_indent();
        self.emit("}");
    }

    /// `A + B<X>`
    fn bounds_text(bounds: &[rask_ast::decl::Bound]) -> String {
        bounds.iter().map(|b| b.ty.source()).collect::<Vec<_>>().join(" + ")
    }

    /// `T`, `T: A + B`, `Rhs = Self`, `comptime N: usize`.
    fn type_param_text(p: &rask_ast::decl::TypeParam) -> String {
        if p.is_comptime {
            let ty = p.comptime_type.as_ref().map(|t| t.source()).unwrap_or_default();
            return format!("comptime {}: {}", p.name, ty);
        }
        let mut out = p.name.clone();
        if !p.bounds.is_empty() {
            out.push_str(&format!(": {}", Self::bounds_text(&p.bounds)));
        }
        if let Some(d) = &p.default {
            out.push_str(&format!(" = {}", d.source()));
        }
        out
    }

    fn format_import_decl(&mut self, imp: &ImportDecl) {
        self.emit_indent();
        self.emit("import ");
        if imp.is_lazy {
            self.emit("lazy ");
        }
        self.emit(&imp.path.join("."));
        if imp.is_glob {
            self.emit(".*");
        }
        if let Some(ref alias) = imp.alias {
            self.emit(" as ");
            self.emit(alias);
        }
    }

    fn format_export_decl(&mut self, exp: &ExportDecl) {
        self.emit_indent();
        self.emit("export ");
        for (i, item) in exp.items.iter().enumerate() {
            if i > 0 {
                self.emit(", ");
            }
            self.emit(&item.path.join("."));
            if let Some(ref alias) = item.alias {
                self.emit(" as ");
                self.emit(alias);
            }
        }
    }

    fn format_type_alias_decl(&mut self, t: &TypeAliasDecl) {
        self.emit_indent();
        if t.is_pub {
            self.emit("public ");
        }
        if t.is_transparent {
            self.emit("type alias ");
        } else {
            self.emit("type ");
        }
        self.emit(&t.name);
        if !t.type_params.is_empty() {
            self.emit("<");
            for (i, tp) in t.type_params.iter().enumerate() {
                if i > 0 {
                    self.emit(", ");
                }
                // The bounds too: `type Wrapping<T: Integer>` came out as
                // `type Wrapping<T>`.
                self.format_type_param(tp);
            }
            self.emit(">");
        }
        self.emit(" = ");
        // The target is a type like any other, and printing it raw left the
        // parser's internal spellings in the output — `-> ()` where the source
        // said nothing at all (#805).
        let target = self.format_type(&t.target);
        self.emit(&target);
        if !t.with_interfaces.is_empty() {
            self.emit(" implements ");
            self.emit(&t.with_interfaces.iter().map(|i| i.source()).collect::<Vec<_>>().join(", "));
        }
    }

    fn format_const_decl(&mut self, c: &ConstDecl) {
        self.emit_indent();
        for attr in &c.attrs {
            self.emit_attr(attr);
            self.emit_newline();
            self.emit_indent();
        }
        if c.is_pub {
            self.emit("public ");
        }
        self.emit("const ");
        self.emit(&c.name);
        if let Some(ref ty) = c.ty {
            self.emit(": ");
            self.emit(&ty.source());
        }
        self.emit(" = ");
        self.format_expr(&c.init);
    }

    fn format_test_decl(&mut self, t: &TestDecl) {
        self.emit_indent();
        for attr in &t.attrs {
            self.emit_attr(attr);
            self.emit_newline();
            self.emit_indent();
        }
        if t.is_comptime {
            self.emit("comptime ");
        }
        self.emit("test \"");
        self.emit(&escape_string_literal(&t.name));
        self.emit("\" {");
        self.emit_newline();

        self.indent += 1;
        self.format_stmts(&t.body);
        self.indent -= 1;
        self.emit_indent();
        self.emit("}");
    }

    fn format_benchmark_decl(&mut self, b: &BenchmarkDecl) {
        self.emit_indent();
        for attr in &b.attrs {
            self.emit_attr(attr);
            self.emit_newline();
            self.emit_indent();
        }
        self.emit("benchmark \"");
        self.emit(&escape_string_literal(&b.name));
        self.emit("\" {");
        self.emit_newline();

        self.indent += 1;
        self.format_stmts(&b.body);
        self.indent -= 1;
        self.emit_indent();
        self.emit("}");
    }

    fn format_extern_decl(&mut self, e: &ExternDecl) {
        self.emit_indent();
        self.emit_extern_attrs(&e.attrs);
        self.emit("extern \"");
        self.emit(&e.abi);
        self.emit("\" ");
        self.format_extern_signature(e);
    }

    /// Attributes before `extern`, one per line, leaving the cursor indented.
    fn emit_extern_attrs(&mut self, attrs: &[rask_ast::attr::Attr]) {
        for attr in attrs {
            self.emit_attr(attr);
            self.emit_newline();
            self.emit_indent();
        }
    }

    /// One member of an `extern "C" { … }` — no `extern "C"` of its own, the
    /// block already said it.
    fn format_extern_member(&mut self, e: &ExternDecl) {
        self.emit_indent();
        self.format_extern_signature(e);
    }

    fn format_extern_signature(&mut self, e: &ExternDecl) {
        self.emit("func ");
        self.emit(&e.name);
        self.emit("(");
        for (i, param) in e.params.iter().enumerate() {
            if i > 0 {
                self.emit(", ");
            }
            self.format_param(param);
        }
        if e.is_variadic {
            self.emit(if e.params.is_empty() { "..." } else { ", ..." });
        }
        self.emit(")");
        if let Some(ref ret_ty) = e.ret_ty {
            self.emit(" -> ");
            let ty = self.format_type(ret_ty);
            self.emit(&ty);
        }
    }

    // --- Statements ---

    fn format_stmts(&mut self, stmts: &[Stmt]) {
        let mut is_first = true;

        for stmt in stmts {
            // Emit comments before this statement (with blank line detection)
            let comments = self.emit_comments_before(stmt.span.start, !is_first);

            // Blank line before statement (only if no comments emitted —
            // if comments were emitted, their blank line handling covers it)
            if !is_first && comments.is_empty() && self.has_blank_line_before(stmt.span.start) {
                self.emit_blank_line();
            }

            // Blank line between last comment and this statement
            if !comments.is_empty() && self.has_blank_line_before(stmt.span.start) {
                self.emit_blank_line();
            }

            self.emit_indent();
            self.format_stmt(stmt);
            // Try to emit a trailing comment on the same line
            self.try_emit_trailing_comment(stmt.span.end);
            if !self.output.ends_with('\n') {
                self.emit_newline();
            }

            is_first = false;
        }

        // Emit trailing comments inside this block (only if at current indent or deeper)
        self.consume_trailing_block_comments();
    }

    fn format_stmt(&mut self, stmt: &Stmt) {
        let outer = self.block_end;
        self.block_end = stmt.span.end;
        self.format_stmt_inner(stmt);
        self.block_end = outer;
    }

    fn format_stmt_inner(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Expr(expr) => {
                self.format_expr(expr);
            }
            StmtKind::ComptimeIf(expr) => {
                self.emit("comptime ");
                self.format_expr(expr);
            }
            StmtKind::NamedArg { name, value } => {
                match &name.kind {
                    ExprKind::String(n) if is_identifier(n) => self.emit(n),
                    _ => {
                        self.emit("(");
                        self.format_expr(name);
                        self.emit(")");
                    }
                }
                self.emit(": ");
                self.format_expr(value);
            }
            StmtKind::Mut { name, name_span: _, ty, init } => {
                self.emit("mut ");
                self.emit(name);
                if let Some(ref ty) = ty {
                    self.emit(": ");
                    let t = self.format_type(ty);
                    self.emit(&t);
                }
                self.emit(" = ");
                self.format_expr(init);
            }
            StmtKind::MutTuple { patterns, init } => {
                self.emit("mut ");
                self.format_tuple_pat_list(patterns);
                self.emit(" = ");
                self.format_expr(init);
            }
            StmtKind::Let { name, name_span: _, ty, init } => {
                self.emit("let ");
                self.emit(name);
                if let Some(ref ty) = ty {
                    self.emit(": ");
                    let t = self.format_type(ty);
                    self.emit(&t);
                }
                self.emit(" = ");
                self.format_expr(init);
            }
            StmtKind::LetTuple { patterns, init } => {
                self.emit("let ");
                self.format_tuple_pat_list(patterns);
                self.emit(" = ");
                self.format_expr(init);
            }
            StmtKind::LetPattern { pattern, init, is_mut, else_branch } => {
                self.emit(if *is_mut { "mut " } else { "let " });
                self.format_pattern(pattern);
                self.emit(" = ");
                self.format_expr(init);
                if let Some(else_branch) = else_branch {
                    self.emit(" else");
                    self.format_branch(else_branch);
                }
            }
            StmtKind::Assign { target, value, op } => {
                self.format_expr(target);
                // A compound assignment is stored expanded — `i += 1` as
                // `i = i + 1` — so writing `value` out rewrote every `+=` in the
                // tree. `op` says which form was written; the right-hand side is
                // then the expansion's own right operand (#805).
                match (op, &value.kind) {
                    (Some(op), ExprKind::Binary { right, .. }) => {
                        self.emit(&format!(" {}= ", op.symbol()));
                        self.format_expr(right);
                    }
                    _ => {
                        self.emit(" = ");
                        self.format_expr(value);
                    }
                }
            }
            StmtKind::Return(None) => {
                self.emit("return");
            }
            StmtKind::Return(Some(expr)) => {
                self.emit("return ");
                self.format_expr(expr);
            }
            StmtKind::Break { label, value } => {
                self.emit("break");
                if let Some(ref l) = label {
                    self.emit(" ");
                    self.emit(l);
                }
                if let Some(ref v) = value {
                    self.emit(" ");
                    self.format_expr(v);
                }
            }
            StmtKind::Continue(label) => {
                self.emit("continue");
                if let Some(ref l) = label {
                    self.emit(" ");
                    self.emit(l);
                }
            }
            StmtKind::While { label, cond, body } => {
                if let Some(l) = label {
                    self.emit(l);
                    self.emit(": ");
                }
                self.emit("while ");
                self.format_expr(cond);
                self.emit(" {");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(body);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
            StmtKind::WhileLet { label, pattern, expr, body } => {
                if let Some(l) = label {
                    self.emit(l);
                    self.emit(": ");
                }
                self.emit("while ");
                self.format_expr(expr);
                self.emit(" is ");
                self.format_pattern(pattern);
                self.emit(" {");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(body);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
            StmtKind::Loop { label, body } => {
                if let Some(ref l) = label {
                    self.emit(l);
                    self.emit(": ");
                }
                self.emit("loop {");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(body);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
            StmtKind::For { label, binding, mutate, iter, body } => {
                if let Some(ref l) = label {
                    self.emit(l);
                    self.emit(": ");
                }
                if *mutate {
                    self.emit("for mutate ");
                } else {
                    self.emit("for ");
                }
                match binding {
                    ForBinding::Single(name) => self.emit(name),
                    ForBinding::Tuple(names) => {
                        self.emit("(");
                        for (i, name) in names.iter().enumerate() {
                            if i > 0 { self.emit(", "); }
                            self.emit(name);
                        }
                        self.emit(")");
                    }
                }
                self.emit(" in ");
                // A range with no end needs parentheses here, because the `{`
                // that follows would otherwise be read as part of the range:
                // `for x in 5.. {` doesn't parse, while `for x in (5..) {`
                // does. Nothing in the corpus had the shape until an unbounded
                // `for` loop started compiling, so `fmt` had been printing
                // source it couldn't read back.
                let bare_endless = matches!(
                    &iter.kind,
                    ExprKind::Range { end: None, .. }
                );
                if bare_endless {
                    self.emit("(");
                }
                self.format_expr(iter);
                if bare_endless {
                    self.emit(")");
                }
                self.emit(" {");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(body);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
            StmtKind::Ensure { body, catch_handler } => {
                self.emit("ensure ");
                // `ensure` takes a bare expression or a block, so the braces
                // come off a one-statement body only when that statement IS an
                // expression. Unwrapping anything else printed `ensure let n =
                // …`, which the parser rejects — and a formatter that emits
                // something it can't read back is worse than a verbose one.
                let inlinable = |stmts: &[Stmt]| stmts.len() == 1 && matches!(stmts[0].kind, StmtKind::Expr(_));
                // A body that is itself a `catch` expression keeps its braces:
                // inline, the parser reads that `catch` as the ensure's
                // handler, and parentheses leave no node to print.
                let body_is_catch = matches!(
                    body.as_slice(),
                    [Stmt { kind: StmtKind::Expr(e), .. }] if matches!(e.kind, ExprKind::Catch { .. })
                );
                self.format_ensure_part(body, inlinable(body) && !body_is_catch);
                if let Some((param, handler)) = catch_handler {
                    self.emit(" catch ");
                    self.emit(param);
                    self.emit(" => ");
                    self.format_ensure_part(handler, inlinable(handler));
                }
            }
            StmtKind::Comptime(stmts) => {
                self.emit("comptime {");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(stmts);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
            StmtKind::ComptimeFor { binding, iter, body } => {
                self.emit("comptime for ");
                match binding {
                    ForBinding::Single(name) => self.emit(name),
                    ForBinding::Tuple(names) => {
                        self.emit("(");
                        for (i, name) in names.iter().enumerate() {
                            if i > 0 { self.emit(", "); }
                            self.emit(name);
                        }
                        self.emit(")");
                    }
                }
                self.emit(" in ");
                // A range with no end needs parentheses here, because the `{`
                // that follows would otherwise be read as part of the range:
                // `for x in 5.. {` doesn't parse, while `for x in (5..) {`
                // does. Nothing in the corpus had the shape until an unbounded
                // `for` loop started compiling, so `fmt` had been printing
                // source it couldn't read back.
                let bare_endless = matches!(
                    &iter.kind,
                    ExprKind::Range { end: None, .. }
                );
                if bare_endless {
                    self.emit("(");
                }
                self.format_expr(iter);
                if bare_endless {
                    self.emit(")");
                }
                self.emit(" {");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(body);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
            StmtKind::Discard { name, .. } => {
                self.emit("discard ");
                self.emit(name);
            }
        }
    }

    fn format_tuple_pat_list(&mut self, pats: &[rask_ast::stmt::TuplePat]) {
        self.emit("(");
        for (i, pat) in pats.iter().enumerate() {
            if i > 0 {
                self.emit(", ");
            }
            self.format_tuple_pat(pat);
        }
        self.emit(")");
    }

    fn format_tuple_pat(&mut self, pat: &rask_ast::stmt::TuplePat) {
        match pat {
            rask_ast::stmt::TuplePat::Name(n) => self.emit(n),
            rask_ast::stmt::TuplePat::Wildcard => self.emit("_"),
            rask_ast::stmt::TuplePat::Nested(pats) => self.format_tuple_pat_list(pats),
        }
    }

    /// An ensure's body or `catch` handler: one expression inline, anything
    /// else as a block.
    fn format_ensure_part(&mut self, stmts: &[Stmt], inline: bool) {
        if inline {
            self.format_stmt_inline(&stmts[0]);
            return;
        }
        self.emit("{");
        self.emit_newline();
        self.indent += 1;
        self.format_stmts(stmts);
        self.indent -= 1;
        self.emit_indent();
        self.emit("}");
    }

    fn format_stmt_inline(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Expr(expr) => self.format_expr(expr),
            _ => self.format_stmt(stmt),
        }
    }

    // --- Expressions ---

    fn format_call_arg(&mut self, arg: &CallArg) {
        if let Some(ref name) = arg.name {
            self.emit(name);
            self.emit(": ");
        }
        match arg.mode {
            ArgMode::Mutate => self.emit("mutate "),
            ArgMode::Deleting => self.emit("deleting "),
            ArgMode::Spread => self.emit(".."),
            ArgMode::Default => {}
            // The block holds the `comptime for` as written; it has no braces
            // of its own in the source.
            ArgMode::ComptimeFor => {
                if let ExprKind::Block(stmts) = &arg.expr.kind {
                    if let [stmt] = stmts.as_slice() {
                        self.format_stmt_inner(stmt);
                        return;
                    }
                }
            }
        }
        self.format_expr(&arg.expr);
    }

    /// Was this list written one item per line? Its first item starts a line,
    /// or a newline sits between two items. A newline inside an item (a
    /// closure body) doesn't count.
    fn written_one_per_line(&self, spans: &[Span]) -> bool {
        let Some(first) = spans.first() else { return false };
        if first.end <= first.start {
            return false;
        }
        let before = self.source[..first.start].trim_end_matches([' ', '\t']);
        if before.ends_with('\n') {
            return true;
        }
        spans.windows(2).any(|w| w[0].end <= w[1].start && self.source[w[0].end..w[1].start].contains('\n'))
    }

    /// `(a, b)`, or one item per line when the source had it that way —
    /// a newline separates items, so no commas then.
    fn emit_list<T>(&mut self, items: &[T], span_of: impl Fn(&T) -> Span, mut each: impl FnMut(&mut Self, &T)) {
        let spans: Vec<Span> = items.iter().map(&span_of).collect();
        if !self.written_one_per_line(&spans) {
            self.emit("(");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    self.emit(", ");
                }
                each(self, item);
            }
            self.emit(")");
            return;
        }
        self.emit("(");
        self.emit_newline();
        self.indent += 1;
        for item in items {
            self.emit_indent();
            each(self, item);
            self.emit_newline();
        }
        self.indent -= 1;
        self.emit_indent();
        self.emit(")");
    }

    /// `@name(label: value, …)`, values printed like any other expression.
    fn emit_attr(&mut self, attr: &rask_ast::attr::Attr) {
        self.emit("@");
        self.emit(&attr.name());
        let Some(args) = &attr.args else { return };
        self.emit("(");
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                self.emit(", ");
            }
            if let Some(label) = &arg.label {
                self.emit(label);
                self.emit(": ");
            }
            match &arg.value {
                rask_ast::attr::AttrValue::Expr(e) => self.format_expr(e),
                rask_ast::attr::AttrValue::RuleName(n) => self.emit(n),
            }
        }
        self.emit(")");
    }

    pub(crate) fn expr(&mut self, expr: &Expr) {
        self.format_expr(expr);
    }

    fn format_expr(&mut self, expr: &Expr) {
        let outer = self.block_end;
        if expr.span.end > 0 {
            self.block_end = expr.span.end;
        }
        // A method chain or a call written across lines, with a comment
        // beside one of them, is left exactly as written. Reflowing it deletes the
        // line the comment annotated, and the comment then lands wherever the
        // cursor happens to flush — `.filter(|n| n % 2 == 0)  // Keep evens` came
        // out as a bare `// Keep evens` above the whole chain (#805). Keeping the
        // comment attached is worth more than normalizing the layout.
        if matches!(expr.kind, ExprKind::MethodCall { .. } | ExprKind::Call { .. })
            && self.comments_within(expr.span)
            && self.source_text(expr.span).contains('\n')
        {
            self.emit_verbatim_consuming_comments(expr.span);
            self.block_end = outer;
            return;
        }
        // A chain broken across lines raises the indent for the rest of the
        // expression, so a `catch` body after it nests under the last link.
        let indent = self.indent;
        self.format_expr_inner(expr, None);
        self.indent = indent;
        self.block_end = outer;
    }

    /// The method calls of a chain, innermost first, and the receiver they
    /// start from. `a.b().c()` is `(a, [b(), c()])`.
    fn method_chain(expr: &Expr) -> (&Expr, Vec<&Expr>) {
        let mut links = vec![expr];
        let mut root = expr;
        while let ExprKind::MethodCall { object, .. } = &root.kind {
            root = object;
            if matches!(root.kind, ExprKind::MethodCall { .. }) {
                links.push(root);
            }
        }
        links.reverse();
        (root, links)
    }

    /// Whether the source breaks the line before this call's `.`. The layout
    /// of a chain is the author's, as gofmt keeps it: a break written before a
    /// call stays, and none is added.
    fn breaks_before_dot(&self, link: &Expr) -> bool {
        let ExprKind::MethodCall { object, .. } = &link.kind else { return false };
        let gap = &self.source[object.span.end..link.span.end];
        gap.find('.').is_some_and(|dot| gap[..dot].contains('\n'))
    }

    /// `.method<T>(args)`, the part of a call after its receiver.
    fn format_method_link(&mut self, link: &Expr) {
        let ExprKind::MethodCall { method, type_args, args, .. } = &link.kind else { return };
        self.emit(".");
        self.emit(method);
        if let Some(ref targs) = type_args {
            let spelled: Vec<String> = targs.iter().map(|t| self.format_type(t)).collect();
            self.emit("<");
            self.emit(&spelled.join(", "));
            self.emit(">");
        }
        self.emit_list(args, |a| a.expr.span, |me, a| me.format_call_arg(a));
    }

    /// Emit the source for this node unchanged, dropping the comments inside it
    /// from the pending list so they aren't emitted a second time.
    fn emit_verbatim_consuming_comments(&mut self, span: Span) {
        while self
            .comments
            .peek_next()
            .is_some_and(|c| c.span.start >= span.start && c.span.start < span.end)
        {
            self.comments.advance();
        }
        let text = self.source_text(span).to_string();
        self.emit(&text);
    }

    fn format_expr_inner(&mut self, expr: &Expr, parent_prec: Option<u8>) {
        match &expr.kind {
            ExprKind::Int(_, _) | ExprKind::Float(_, _) | ExprKind::String(_) | ExprKind::Bytes(_) | ExprKind::EmbedFile { .. } | ExprKind::Char(_) => {
                let text = self.source_text(expr.span).to_string();
                self.emit(&text);
            }
            ExprKind::None => self.emit("none"),
            ExprKind::StringInterp(_) => {
                let text = self.source_text(expr.span).to_string();
                self.emit(&text);
            }
            ExprKind::Bool(b) => {
                self.emit(if *b { "true" } else { "false" });
            }
            ExprKind::GenericName { name, type_args, .. } => {
                self.emit(name);
                self.emit_type_args(type_args);
            }
            ExprKind::Ident(name) => {
                self.emit(name);
            }
            ExprKind::Type(t) => {
                self.emit(&t.source());
            }
            ExprKind::Binary { op, left, right } => {
                let prec = op.binding_power();
                let need_parens = parent_prec.map_or(false, |pp| prec < pp);

                if need_parens {
                    self.emit("(");
                }

                self.format_binary_operand(left, prec, op, false);
                self.emit(" ");
                self.emit(op.symbol());
                self.emit(" ");
                self.format_binary_operand(right, prec, op, true);

                if need_parens {
                    self.emit(")");
                }
            }
            // Heap allocation is a call, not a prefix operator — it parses as
            // `Heap(expr)` and has to print back that way.
            ExprKind::Unary { op: UnaryOp::Heap, operand } => {
                self.emit("Heap(");
                self.format_expr(operand);
                self.emit(")");
            }
            ExprKind::Unary { op, operand } => {
                self.emit(unaryop_str(op));
                self.format_prefix_operand(operand);
            }
            ExprKind::Call { func, args } => {
                // A callee that binds looser than the call keeps its
                // parentheses. A field holding a function is one: `h.run(5)` is
                // a method call on `h` (type.structs/M6), so `(h.run)(5)` is
                // the only way to call the field, and the parser only ever
                // builds a `Call` over a field from the parenthesised form.
                // Printing it bare turned a program that compiled into "`run`
                // is a field on `Handler`, not a method".
                //
                // A deref is the other: `(*b)(2)` calls what the block holds,
                // and `*b(2)` calls `b` and dereferences the answer.
                let callee_needs_parens = matches!(
                    func.kind,
                    ExprKind::Field { .. }
                        | ExprKind::OptionalField { .. }
                        | ExprKind::DynamicField { .. }
                        | ExprKind::Unary { op: rask_ast::expr::UnaryOp::Deref, .. }
                );
                if callee_needs_parens {
                    self.emit("(");
                }
                self.format_expr(func);
                if callee_needs_parens {
                    self.emit(")");
                }
                self.emit_list(args, |a| a.expr.span, |me, a| me.format_call_arg(a));
            }
            ExprKind::MethodCall { object, .. } => {
                // A chain keeps the line breaks it was written with, each
                // continued line one indent in.
                let (root, links) = Self::method_chain(expr);
                if links.iter().any(|l| self.breaks_before_dot(l)) {
                    self.format_postfix_receiver(root);
                    let mut raised = false;
                    for link in links {
                        if self.breaks_before_dot(link) {
                            if !raised {
                                self.indent += 1;
                                raised = true;
                            }
                            self.emit_newline();
                            self.emit_indent();
                        }
                        self.format_method_link(link);
                    }
                    return;
                }
                self.format_postfix_receiver(object);
                self.format_method_link(expr);
            }
            ExprKind::Field { object, field, type_args, .. } => {
                self.format_postfix_receiver(object);
                self.emit(".");
                self.emit(field);
                self.emit_type_args(type_args);
            }
            ExprKind::OptionalField { object, field, .. } => {
                self.format_postfix_receiver(object);
                self.emit("?.");
                self.emit(field);
            }
            ExprKind::DynamicField { object, field_expr } => {
                self.format_postfix_receiver(object);
                self.emit(".(");
                self.format_expr(field_expr);
                self.emit(")");
            }
            ExprKind::Index { object, index } => {
                self.format_postfix_receiver(object);
                self.emit("[");
                self.format_expr(index);
                self.emit("]");
            }
            ExprKind::Block(stmts) => {
                if stmts.is_empty() {
                    self.emit("{}");
                } else {
                    self.emit("{");
                    self.emit_newline();
                    self.indent += 1;
                    self.format_stmts(stmts);
                    self.indent -= 1;
                    self.emit_indent();
                    self.emit("}");
                }
            }
            ExprKind::If { cond, then_branch, else_branch } => {
                self.format_if_expr(cond, then_branch, else_branch);
            }
            ExprKind::IfLet { expr: scrutinee, pattern, then_branch, else_branch, else_binding } => {
                self.emit("if ");
                self.format_expr(scrutinee);
                self.emit(" is ");
                self.format_pattern(pattern);
                self.format_branch(then_branch);
                if let Some(ref else_br) = else_branch {
                    self.emit(" else");
                    // ER22: dropping the `as e` left the body reading a name
                    // nothing declared (#805).
                    if let Some(name) = else_binding {
                        self.emit(" as ");
                        self.emit(name);
                    }
                    self.format_branch(else_br);
                }
            }
            ExprKind::IsPattern { expr, pattern } => {
                // `(a && b) is true` keeps its parentheses: without them the
                // test takes `b` alone.
                self.format_expr_inner(expr, Some(binding::IS + 1));
                self.emit(" is ");
                self.format_pattern(pattern);
            }
            ExprKind::Match { scrutinee, arms } => {
                let source_is_multiline = self.source_text(expr.span).contains('\n');
                let all_arms_simple = arms.iter().all(|a| {
                    if a.guard.is_some() { return false; }
                    match &a.body.kind {
                        ExprKind::Block(stmts) => stmts.len() == 1 && matches!(stmts[0].kind, StmtKind::Expr(_)),
                        _ => true,
                    }
                });

                if !source_is_multiline && all_arms_simple && arms.len() <= 4 {
                    // Inline style: match x { 1 => "one", 2 => "two" }
                    self.emit("match ");
                    self.format_expr(scrutinee);
                    self.emit(" { ");
                    for (i, arm) in arms.iter().enumerate() {
                        if i > 0 {
                            self.emit(", ");
                        }
                        self.format_pattern(&arm.pattern);
                        self.emit(" => ");
                        // Unwrap single-expression blocks for inline display
                        if let ExprKind::Block(ref stmts) = arm.body.kind {
                            if stmts.len() == 1 {
                                if let StmtKind::Expr(ref inner) = stmts[0].kind {
                                    self.format_expr(inner);
                                } else {
                                    self.format_expr(&arm.body);
                                }
                            } else {
                                self.format_expr(&arm.body);
                            }
                        } else {
                            self.format_expr(&arm.body);
                        }
                    }
                    self.emit(" }");
                } else {
                    // Multi-line style: no commas
                    self.emit("match ");
                    self.format_expr(scrutinee);
                    self.emit(" {");
                    self.emit_newline();
                    self.indent += 1;
                    for arm in arms {
                        // An arm isn't a statement, so nothing was flushing the
                        // comments written among the arms — they stayed pending and
                        // came out below the closing brace, where a comment about
                        // one arm reads as a comment about the whole match (#805).
                        // An arm has no span of its own; its body's start is inside
                        // it and after anything written above it, which is all this
                        // test needs.
                        self.emit_standalone_comments_before(arm.body.span.start);
                        self.emit_indent();
                        self.format_pattern(&arm.pattern);
                        if let Some(ref guard) = arm.guard {
                            self.emit(" if ");
                            self.format_expr(guard);
                        }
                        self.emit(" => ");
                        self.format_match_arm_body(&arm.body);
                        self.try_emit_trailing_comment(arm.body.span.end);
                        self.emit_newline();
                    }
                    self.indent -= 1;
                    self.emit_indent();
                    self.emit("}");
                }
            }
            // `try` and `take` parse their operand at prefix strength, like
            // `!`, so a looser operand keeps its parentheses. Printed bare,
            // `try (f(x) catch _ => none)` came back as `try f(x) catch _ =>
            // none`, which is `(try f(x)) catch …` and propagates (#1635).
            ExprKind::Try { expr: inner } => {
                self.emit("try ");
                self.format_keyword_operand(inner);
            }
            ExprKind::Take { place } => {
                self.emit("take ");
                self.format_keyword_operand(place);
            }
            ExprKind::Catch { value, ref clause } => {
                // The body reads to the end of the expression, so a `catch`
                // anywhere inside another one keeps its parentheses.
                let need_parens = parent_prec.is_some();
                if need_parens {
                    self.emit("(");
                }
                self.format_expr_inner(value, Some(binding::COALESCE));
                self.emit(" catch ");
                self.emit(&clause.binder);
                self.emit(" => ");
                self.format_fallback_body(&clause.body, None);
                if need_parens {
                    self.emit(")");
                }
            }
            ExprKind::IsPresent { expr: inner, binding, .. } => {
                self.format_postfix_receiver(inner);
                self.emit("?");
                // OPT19: `x?` is a plain bool and narrows nothing, so the `as v`
                // is the only way into the payload. Dropping it left the branch
                // body reading a name that no longer existed (#805).
                if let Some(name) = binding {
                    self.emit(" as ");
                    self.emit(name);
                }
            }
            ExprKind::Unwrap { expr: inner, message, .. } => {
                self.format_postfix_receiver(inner);
                self.emit("!");
                if let Some(msg) = message {
                    self.emit(" ");
                    self.format_expr(msg);
                }
            }
            ExprKind::NullCoalesce { value, default } => {
                // `??` binds looser than arithmetic and tighter than comparison,
                // so `a ?? (b || c)` keeps its parentheses: without them it
                // reads back as `(a ?? b) || c`.
                let need_parens = parent_prec.is_some_and(|pp| binding::COALESCE < pp);
                if need_parens {
                    self.emit("(");
                }
                self.format_expr_inner(value, Some(binding::COALESCE));
                self.emit(" ?? ");
                self.format_fallback_body(default, Some(binding::COALESCE + 1));
                if need_parens {
                    self.emit(")");
                }
            }
            ExprKind::Range { start, end, inclusive } => {
                // A range in a postfix position needs its own parentheses:
                // `(1..10).rev()` is not `1..10.rev()`.
                let need_parens = parent_prec.is_some_and(|pp| RANGE_PREC < pp);
                if need_parens {
                    self.emit("(");
                }
                // The endpoints need nothing from us: `..` binds looser than every
                // binary operator, so the parser already reads `i + 1..n` as
                // `(i + 1)..n`. Passing RANGE_PREC down here added parentheses the
                // source never had and no one needs.
                if let Some(ref s) = start {
                    self.format_expr_inner(s, None);
                }
                if *inclusive {
                    self.emit("..=");
                } else {
                    self.emit("..");
                }
                if let Some(ref e) = end {
                    self.format_expr_inner(e, None);
                }
                if need_parens {
                    self.emit(")");
                }
            }
            ExprKind::StructLit { name, type_args, fields, spread, .. } => {
                // A dotted name with arguments is a variant naming its enum's
                // instantiation: the arguments go on the enum, `Slot<i64>.Pair`.
                match name.rsplit_once('.') {
                    Some((enum_path, variant)) if !type_args.is_empty() => {
                        self.emit(enum_path);
                        self.emit_type_args(type_args);
                        self.emit(".");
                        self.emit(variant);
                    }
                    _ => {
                        self.emit(name);
                        self.emit_type_args(type_args);
                    }
                }
                self.emit("(");
                for (i, field) in fields.iter().enumerate() {
                    if i > 0 {
                        self.emit(", ");
                    }
                    self.format_field_init(field);
                }
                if let Some(spread) = spread {
                    if !fields.is_empty() {
                        self.emit(", ");
                    }
                    self.emit("..");
                    self.format_expr(spread);
                }
                self.emit(")");
            }
            ExprKind::Array(elems) => {
                self.emit("[");
                for (i, elem) in elems.iter().enumerate() {
                    if i > 0 {
                        self.emit(", ");
                    }
                    self.format_expr(elem);
                }
                self.emit("]");
            }
            ExprKind::ArrayRepeat { value, count } => {
                self.emit("[");
                self.format_expr(value);
                self.emit("; ");
                self.format_expr(count);
                self.emit("]");
            }
            ExprKind::Tuple(elems) => {
                self.emit("(");
                for (i, elem) in elems.iter().enumerate() {
                    if i > 0 {
                        self.emit(", ");
                    }
                    self.format_expr(elem);
                }
                self.emit(")");
            }
            ExprKind::UsingBlock { name, args, body } => {
                self.emit("using ");
                self.emit(name);
                if !args.is_empty() {
                    self.emit("(");
                    for (i, arg) in args.iter().enumerate() {
                        if i > 0 {
                            self.emit(", ");
                        }
                        self.format_call_arg(arg);
                    }
                    self.emit(")");
                }
                self.emit(" {");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(body);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
            ExprKind::WithAs { bindings, body } => {
                self.emit("with ");
                for (i, binding) in bindings.iter().enumerate() {
                    if i > 0 {
                        self.emit(", ");
                    }
                    self.format_expr(&binding.source);
                    self.emit(" as ");
                    self.emit(&binding.name);
                }
                // A one-line body stays on its line, as a branch's does.
                // Always expanding it inside a one-line `spawn { … }` broke
                // idempotence: the spawn kept its line, the second pass saw
                // the expanded `with` and broke the spawn too.
                if self.fits_one_line(expr.span, body) {
                    self.emit(" { ");
                    self.format_stmt_inline(&body[0]);
                    self.emit(" }");
                } else {
                    self.emit(" {");
                    self.emit_newline();
                    self.indent += 1;
                    self.format_stmts(body);
                    self.indent -= 1;
                    self.emit_indent();
                    self.emit("}");
                }
            }
            ExprKind::Closure { params, ret_ty, body } => {
                self.emit("|");
                for (i, param) in params.iter().enumerate() {
                    if i > 0 {
                        self.emit(", ");
                    }
                    // The mode. Dropping it changed what the closure was
                    // allowed to do: `|mutate x: i64| { x = x + 100 }` came back
                    // as `|x: i64| { … }`, which is a write to a read-only
                    // parameter — a file that compiled before `rask fmt` and not
                    // after (#805's family, found via #843).
                    if param.is_take {
                        self.emit("take ");
                    } else if param.is_mutate {
                        self.emit("mutate ");
                    }
                    self.emit(&param.name);
                    if let Some(ref ty) = param.ty {
                        self.emit(": ");
                        // A type ending in an `or` error type can't sit
                        // bare before the closing `|`: the parser reads
                        // that `|` as a union bar. `|r: i64 or Error|` and
                        // `|f: func() -> i64 or Error|` need parentheses.
                        if ends_in_or(ty) {
                            self.emit(&format!("({})", ty.source()));
                        } else {
                            self.emit(&ty.source());
                        }
                    }
                }
                self.emit("|");
                if let Some(ref ty) = ret_ty {
                    self.emit(" -> ");
                    self.emit(&ty.source());
                }
                self.emit(" ");
                // A one-line body stays on its line, the same rule a branch
                // follows. Always expanding it broke idempotence: the literal
                // or call around `|n| { return n * 10 }` had already chosen
                // one line from the source, and the second pass saw the
                // expanded body and broke the literal too.
                match &body.kind {
                    ExprKind::Block(stmts) if self.fits_one_line(body.span, stmts) => {
                        self.emit("{ ");
                        self.format_stmt_inline(&stmts[0]);
                        self.emit(" }");
                    }
                    _ => self.format_expr(body),
                }
            }
            ExprKind::Spawn { receiver, args, body, .. } => {
                match receiver {
                    Some(r) => {
                        self.format_expr(r);
                        self.emit(".spawn");
                    }
                    None => self.emit("spawn"),
                }
                if !args.is_empty() {
                    self.emit_list(args, |a| a.expr.span, |me, a| me.format_call_arg(a));
                }
                // The parser wraps the block in a closure node; only the
                // block is source. Laid out the way a closure's block body is.
                let block = match &body.kind {
                    ExprKind::Closure { body: block, .. } => block,
                    _ => body,
                };
                self.emit(" ");
                match &block.kind {
                    ExprKind::Block(stmts) if self.fits_one_line(block.span, stmts) => {
                        self.emit("{ ");
                        self.format_stmt_inline(&stmts[0]);
                        self.emit(" }");
                    }
                    _ => self.format_expr(block),
                }
            }
            ExprKind::Cast { expr: inner, ty } => {
                self.format_cast_operand(inner);
                self.emit(" as ");
                self.emit(&ty.source());
            }
            ExprKind::Convert { expr: inner, target, kind } => {
                // `.wrap<T>()` is postfix, so its receiver needs the same
                // parentheses a `.method()` receiver does.
                self.format_postfix_receiver(inner);
                self.emit(&format!(".{}<{}>()", kind.surface(), target));
            }
            ExprKind::Loop { label, body } => {
                if let Some(lbl) = label {
                    self.emit(lbl);
                    self.emit(": ");
                }
                self.emit("loop {");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(body);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
            ExprKind::Unsafe { body } => {
                // `unsafe expr` and `unsafe { expr }` parse to the same node, and
                // the printer only knew the braced form — so `unsafe
                // path.as_ptr()` grew braces, and inside a condition the result
                // read as `if unsafe { … } { … }`, two braces for one `if`. The
                // source says which was written (#805).
                if self.wrote_braces(expr.span) {
                    self.emit("unsafe {");
                    self.emit_newline();
                    self.indent += 1;
                    self.format_stmts(body);
                    self.indent -= 1;
                    self.emit_indent();
                    self.emit("}");
                } else {
                    self.emit("unsafe ");
                    self.format_unbraced_body(body);
                }
            }
            ExprKind::Comptime { body } => match body.as_slice() {
                [Stmt { kind: StmtKind::ComptimeIf(e), .. }] => {
                    self.emit("comptime ");
                    self.format_expr(e);
                }
                _ => {
                    self.emit("comptime {");
                    self.emit_newline();
                    self.indent += 1;
                    self.format_stmts(body);
                    self.indent -= 1;
                    self.emit_indent();
                    self.emit("}");
                }
            },
            ExprKind::Assert { condition, message } => {
                self.emit("assert ");
                self.format_expr(condition);
                if let Some(ref msg) = message {
                    self.emit(", ");
                    self.format_expr(msg);
                }
            }
            ExprKind::Check { condition, message } => {
                self.emit("check ");
                self.format_expr(condition);
                if let Some(ref msg) = message {
                    self.emit(", ");
                    self.format_expr(msg);
                }
            }
            ExprKind::Select { arms, is_priority } => {
                if *is_priority {
                    self.emit("select_priority {");
                } else {
                    self.emit("select {");
                }
                self.indent += 1;
                for arm in arms {
                    self.emit_newline();
                    match &arm.kind {
                        rask_ast::expr::SelectArmKind::Recv { channel, binding } => {
                            self.format_expr(channel);
                            self.emit(" -> ");
                            self.emit(binding);
                        }
                        rask_ast::expr::SelectArmKind::Send { channel, value } => {
                            self.format_expr(channel);
                            self.emit(" <- ");
                            self.format_expr(value);
                        }
                        rask_ast::expr::SelectArmKind::Default => {
                            self.emit("_");
                        }
                    }
                    self.emit(" => ");
                    self.format_expr(&arm.body);
                    self.emit(",");
                }
                self.indent -= 1;
                self.emit_newline();
                self.emit("}");
            }
        }
    }

    /// Whether the source for this node opened with a `{` — the braced form of
    /// `unsafe`/`comptime`, which parse to the same node as the braceless one.
    fn wrote_braces(&self, span: Span) -> bool {
        let text = self.source_text(span).trim_start();
        // The keyword comes first; look at what follows it.
        let after = text
            .strip_prefix("unsafe")
            .or_else(|| text.strip_prefix("comptime"))
            .unwrap_or(text);
        after.trim_start().starts_with('{')
    }

    /// The single expression a braceless `unsafe`/`comptime` wraps.
    fn format_unbraced_body(&mut self, body: &[Stmt]) {
        match body {
            [stmt] => self.format_stmt(stmt),
            // More than one statement can't have come from the braceless form;
            // print the block so nothing is lost.
            _ => {
                self.emit("{");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(body);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
        }
    }

    fn format_if_expr(
        &mut self,
        cond: &Expr,
        then_branch: &Expr,
        else_branch: &Option<Box<Expr>>,
    ) {
        self.emit("if ");
        self.format_expr(cond);
        self.format_branch(then_branch);

        if let Some(ref else_br) = else_branch {
            if matches!(else_br.kind, ExprKind::If { .. } | ExprKind::IfLet { .. }) {
                self.emit(" else ");
                self.format_expr(else_br);
            } else {
                self.emit(" else");
                self.format_branch(else_br);
            }
        }
    }

    /// One operand of a binary operator. Precedence alone isn't enough. The
    /// operators are left-associative, so the *right* operand needs parentheses
    /// at equal precedence too — `a - (b - c)` is not `a - b - c`. And Rask
    /// forbids chained comparison, so a comparison inside a comparison keeps its
    /// parentheses whichever side it lands on, even though it binds tighter.
    fn format_binary_operand(&mut self, operand: &Expr, prec: u8, op: &BinOp, is_right: bool) {
        if op.is_comparison() {
            if let ExprKind::Binary { op: inner, .. } = &operand.kind {
                // `&`, `|` and `^` bind tighter than comparison here, as in Go
                // and Rust, and the parentheses aren't needed. They stay
                // anyway: in C `crc & 128 != 0` is `crc & (128 != 0)`, and a
                // reader who knows that has to stop and check.
                let bitwise = matches!(inner, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor);
                if inner.is_comparison() || bitwise {
                    self.emit("(");
                    self.format_expr(operand);
                    self.emit(")");
                    return;
                }
            }
        }
        // An `is` test and `x? as v` bind tighter than `&&` and `||`, and a
        // chain of them is how a condition binds names (ctrl.flow/CF8):
        // `if a? as x && x > 0` reads back as written.
        let test = matches!(operand.kind, ExprKind::IsPattern { .. } | ExprKind::IsPresent { .. });
        if test && matches!(op, BinOp::And | BinOp::Or) {
            self.format_expr(operand);
            return;
        }
        // P5: a bitwise operator beside a different numeric one is an error
        // without them.
        let mixes = matches!(&operand.kind, ExprKind::Binary { op: inner, .. } if op.mixes_with(*inner));
        if mixes || Self::binary_operand_needs_parens(&operand.kind) {
            self.emit("(");
            self.format_expr(operand);
            self.emit(")");
            return;
        }
        let min = if is_right { prec + 1 } else { prec };
        self.format_expr_inner(operand, Some(min));
    }

    /// Forms that bind looser than any binary operator and aren't in the
    /// precedence table, so the numeric comparison can't speak for them.
    /// `(x catch _ => 0) == 0` came out as `x catch _ => 0 == 0`, which parses as
    /// `x catch _ => (0 == 0)` — a bool where a number belonged (#805).
    fn binary_operand_needs_parens(kind: &ExprKind) -> bool {
        // A `Cast` is *not* exempt, though since #817 that's for readability
        // rather than for correctness. `as` now binds tighter than every binary
        // operator (type.operators/P4), so the parens can't change the grouping —
        // but they make the grouping visible, and this is the one place in an
        // expression where getting it wrong is expensive. It cost
        // `sensor_processor` a factor of a hundred back when `as` sat between
        // `+ -` and `* / %`: `(base + noise) as f64 / 100.0` came out as
        // `base + noise as f64 / 100.0`, which was `base + ((noise as f64) /
        // 100.0)` and reported 2200.02 °C where the answer is 22.02 (#805).
        !matches!(
            kind,
            ExprKind::Binary { .. }
                | ExprKind::Unary { .. }
                | ExprKind::Convert { .. }
        ) && !Self::binds_tighter_than_postfix(kind)
    }

    /// Whether an expression can sit under a prefix operator unparenthesized:
    /// the postfix and primary forms, plus another prefix. `x?` is excluded even
    /// though it's postfix — `!x?` is forbidden outright (OPT17).
    /// A prefix operator binds tighter than every binary one, so a binary
    /// operand keeps its parentheses. Only `is` was handled, and `!(a < b)`
    /// came back out as `!a < b`: "expected `bool`, found `i64`" on the
    /// formatter's own output (#805).
    fn format_prefix_operand(&mut self, operand: &Expr) {
        let needs_parens = !Self::binds_tighter_than_prefix(&operand.kind);
        if needs_parens { self.emit("("); }
        // Only ask the operand for its own parentheses when this isn't already
        // emitting them, or `!(a < b)` prints `!((a < b))`.
        let inner_prec = if needs_parens { None } else { Some(POSTFIX_PREC) };
        self.format_expr_inner(operand, inner_prec);
        if needs_parens { self.emit(")"); }
    }

    /// The operand of `try` or `take`. Those parse it at prefix strength too,
    /// but their operands are often blocks, `with` and `comptime` forms that
    /// are primaries already, so only the forms that bind looser than a prefix
    /// get parentheses.
    fn format_keyword_operand(&mut self, operand: &Expr) {
        let needs_parens = matches!(
            operand.kind,
            ExprKind::Binary { .. }
                | ExprKind::IsPattern { .. }
                | ExprKind::Catch { .. }
                | ExprKind::NullCoalesce { .. }
                | ExprKind::Range { .. }
                | ExprKind::Cast { .. }
                | ExprKind::Closure { .. }
        );
        if needs_parens {
            self.emit("(");
            self.format_expr(operand);
            self.emit(")");
        } else {
            self.format_expr(operand);
        }
    }

    fn binds_tighter_than_prefix(kind: &ExprKind) -> bool {
        Self::binds_tighter_than_postfix(kind) || matches!(kind, ExprKind::Unary { .. })
    }

    /// `as` binds tighter than every binary operator and looser than prefix and
    /// postfix (type.operators/P4), so anything but a postfix or primary operand
    /// keeps its parentheses — a unary operand included, which is why `-a as f64`
    /// prints as `(-a) as f64`.
    ///
    /// They were dropped once, and `(base + noise) as f64 / 100.0` came out as
    /// `base + noise as f64 / 100.0` — which was `base + ((noise as f64) / 100.0)`,
    /// a different number. `sensor_processor` reported 2200.02 °C instead of
    /// 22.02 (#805).
    fn format_cast_operand(&mut self, inner: &Expr) {
        if Self::binds_tighter_than_postfix(&inner.kind) {
            self.format_expr(inner);
            return;
        }
        self.emit("(");
        self.format_expr(inner);
        self.emit(")");
    }

    /// A postfix `.`, `[`, `!` or `?` binds tighter than almost everything, so a
    /// receiver that binds looser needs its parentheses back. The printer dropped
    /// them, and `(time.Instant.now() - start).as_nanos()` came out as
    /// `time.Instant.now() - start.as_nanos()` — a different call on a different
    /// receiver (#805).
    fn format_postfix_receiver(&mut self, object: &Expr) {
        if Self::binds_tighter_than_postfix(&object.kind)
            && !Self::is_negative_literal(&object.kind)
        {
            self.format_expr(object);
            return;
        }
        self.emit("(");
        self.format_expr(object);
        self.emit(")");
    }

    /// A negative literal is one AST node and two tokens, and `.` binds tighter
    /// than the minus. Printing `(-7).to_string()` as `-7.to_string()` reads back
    /// as `-(7.to_string())` — negating a string — so the parentheses carry the
    /// whole meaning (#921). Only in a receiver position: everywhere else the
    /// minus is already where it belongs.
    fn is_negative_literal(kind: &ExprKind) -> bool {
        match kind {
            ExprKind::Int(n, _) => *n < 0,
            ExprKind::Float(f, _) => f.is_sign_negative(),
            _ => false,
        }
    }

    /// Primary and postfix forms, which can carry a `.` directly. Anything else
    /// — an operator, a cast, a block, a prefix form — gets parenthesized. `x?`
    /// is in the second group even though it's postfix: `x?.y` lexes as `?.`.
    fn binds_tighter_than_postfix(kind: &ExprKind) -> bool {
        matches!(
            kind,
            ExprKind::Int(..)
                | ExprKind::Float(..)
                | ExprKind::String(_)
                | ExprKind::Bytes(_)
                | ExprKind::EmbedFile { .. }
                | ExprKind::StringInterp(_)
                | ExprKind::Char(_)
                | ExprKind::Bool(_)
                | ExprKind::None
                | ExprKind::Ident(_)
                | ExprKind::GenericName { .. }
                | ExprKind::Type(_)
                | ExprKind::Call { .. }
                | ExprKind::MethodCall { .. }
                | ExprKind::Field { .. }
                | ExprKind::DynamicField { .. }
                | ExprKind::OptionalField { .. }
                | ExprKind::Index { .. }
                | ExprKind::StructLit { .. }
                | ExprKind::Array(_)
                | ExprKind::ArrayRepeat { .. }
                | ExprKind::Tuple(_)
                | ExprKind::Unwrap { .. }
                | ExprKind::Spawn { .. }
        )
    }

    fn format_branch(&mut self, expr: &Expr) {
        if let ExprKind::Block(ref stmts) = expr.kind {
            if stmts.is_empty() {
                self.emit(" {}");
            } else if self.fits_one_line(expr.span, stmts) {
                self.emit(" { ");
                self.format_stmt_inline(&stmts[0]);
                self.emit(" }");
            } else {
                self.emit(" {");
                self.emit_newline();
                self.indent += 1;
                self.format_stmts(stmts);
                self.indent -= 1;
                self.emit_indent();
                self.emit("}");
            }
        } else {
            self.emit(" ");
            self.format_expr(expr);
        }
    }

    /// The body of a `catch` arm or the right side of `??`. A bare `return`,
    /// `break` or `continue` there parses as a one-statement block with no
    /// braces, and prints back without them: `catch _ => return none` came out
    /// as a three-line block.
    fn format_fallback_body(&mut self, body: &Expr, parent_prec: Option<u8>) {
        if let ExprKind::Block(stmts) = &body.kind {
            if stmts.len() == 1 && !self.source_text(body.span).starts_with('{') {
                self.format_stmt(&stmts[0]);
                return;
            }
        }
        match parent_prec {
            Some(_) => self.format_expr_inner(body, parent_prec),
            None => self.format_expr(body),
        }
    }

    /// A one-statement block the source kept on one line stays on one line.
    /// Expanding them all is what made `fmt --check` red across the tree, and
    /// `if c { return 1 }` reads better as written than as three lines (#805).
    ///
    /// A comment anywhere in the block forces the expansion — a trailing comment
    /// has nowhere to go on a line that continues with `}`.
    fn fits_one_line(&self, span: Span, stmts: &[Stmt]) -> bool {
        stmts.len() == 1
            && !self.source_text(span).contains('\n')
            && !self.comments_within(span)
    }

    /// Whether any unconsumed comment starts inside `span`.
    fn comments_within(&self, span: Span) -> bool {
        self.comments
            .peek_next()
            .is_some_and(|c| c.span.start >= span.start && c.span.start < span.end)
    }

    /// One field of a struct literal.
    ///
    /// `Point { x, y }` is shorthand for `x: x, y: y` and the printer expanded
    /// it — the punning the parser has always accepted came back out long-form
    /// (#307). Both spellings mean the same thing, so the short one wins.
    fn format_field_init(&mut self, field: &FieldInit) {
        if let ExprKind::Ident(name) = &field.value.kind {
            if *name == field.name {
                self.emit(&field.name);
                return;
            }
        }
        self.emit(&field.name);
        self.emit(": ");
        self.format_expr(&field.value);
    }

    /// Format match arm body, detecting inline vs block form from source.
    fn format_match_arm_body(&mut self, body: &Expr) {
        if let ExprKind::Block(ref stmts) = body.kind {
            // Check if the source had braces (block form) or not (inline expression)
            let source_text = self.source_text(body.span).trim_start();
            if source_text.starts_with('{') {
                self.format_expr(body);
            } else if stmts.len() == 1 {
                self.format_stmt_inline(&stmts[0]);
            } else {
                self.format_expr(body);
            }
        } else {
            self.format_expr(body);
        }
    }

    // --- Patterns ---

    fn format_pattern(&mut self, pattern: &Pattern) {
        match &pattern.kind {
            PatternKind::Wildcard => self.emit("_"),
            PatternKind::Ident(name) => self.emit(name),
            PatternKind::Literal(expr) => self.format_expr(expr),
            PatternKind::Constructor { name, fields, .. } => {
                self.emit(name);
                if !fields.is_empty() {
                    self.emit("(");
                    for (i, f) in fields.iter().enumerate() {
                        if i > 0 {
                            self.emit(", ");
                        }
                        self.format_pattern(f);
                    }
                    self.emit(")");
                }
            }
            PatternKind::Struct { name, fields, rest, .. } => {
                self.emit(name);
                self.emit("(");
                for (i, (fname, _, fpat)) in fields.iter().enumerate() {
                    if i > 0 {
                        self.emit(", ");
                    }
                    self.emit(fname);
                    match &fpat.kind {
                        PatternKind::Ident(n) if n == fname => {}
                        // A rename binds; `inner: Inner.Good` tests the field.
                        PatternKind::Ident(n) if pattern_name_binds(n) => {
                            self.emit(" as ");
                            self.emit(n);
                        }
                        _ => {
                            self.emit(": ");
                            self.format_pattern(fpat);
                        }
                    }
                }
                if *rest {
                    if !fields.is_empty() {
                        self.emit(", ");
                    }
                    self.emit("..");
                }
                self.emit(")");
            }
            PatternKind::Tuple(elems) => {
                self.emit("(");
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.emit(", ");
                    }
                    self.format_pattern(e);
                }
                self.emit(")");
            }
            PatternKind::Or(alts) => {
                for (i, a) in alts.iter().enumerate() {
                    if i > 0 {
                        self.emit(" | ");
                    }
                    self.format_pattern(a);
                }
            }
            PatternKind::Range { start, end } => {
                self.format_expr(start);
                self.emit("..=");
                self.format_expr(end);
            }
            PatternKind::TypePat { ty, binding } => {
                self.emit(&ty.source());
                if let Some(name) = binding {
                    self.emit(" as ");
                    self.emit(name);
                }
            }
        }
    }
}

// --- Operator helpers ---

/// Tighter than every binary operator, so a binary expression in one of these
/// positions has to be parenthesised. There is no `Paren` node in the AST — the
/// printer reconstructs parentheses from precedence — so a position that forgets
/// to pass its binding power silently reassociates the expression (#896).
///
/// Binding powers are the parser's own (`BinOp::binding_power`,
/// `rask_ast::expr::binding`). This file kept a second table once, with `&`
/// looser than `<`, and `(a < b) & (c < d)` came back out as code that didn't
/// compile (#1559).
const POSTFIX_PREC: u8 = binding::PREFIX;
/// Looser than every binary operator, tighter than nothing: a range needs its own
/// parentheses in a postfix position — `(1..10).rev()` is not `1..10.rev()` — but
/// its endpoints never need any. Lower than the parser's range power on purpose:
/// a range under any operator keeps its parentheses, for the reader's sake.
const RANGE_PREC: u8 = 0;

fn unaryop_str(op: &UnaryOp) -> &'static str {
    match op {
        UnaryOp::Neg => "-",
        UnaryOp::Not => "!",
        UnaryOp::BitNot => "~",
        UnaryOp::Ref => "&",
        UnaryOp::Deref => "*",
        // Never reached: `Heap(expr)` prints as the call it is.
        UnaryOp::Heap => "Heap",
    }
}

/// Put a string back into source form.
///
/// A string *expression* is reprinted from its own span, so its escapes come
/// through untouched. A test or benchmark name is only a `String` on the
/// declaration — the lexer has already unescaped it — so printing it raw wrote
/// the characters themselves. A name containing `\u` came back out as a lone
/// `\u`, which isn't a valid escape, and the formatted file no longer parsed
/// (#850).
fn escape_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Whether the type's text ends with an `or` error type.
fn ends_in_or(ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::Result { .. } | TypeExpr::Union(_) => true,
        TypeExpr::Func { ret, .. } => ends_in_or(ret),
        _ => false,
    }
}

/// A name that can stand bare where a field is named.
fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_') && chars.all(|c| c.is_alphanumeric() || c == '_')
}
