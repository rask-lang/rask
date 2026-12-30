// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Inlay hints: inferred types after `let x` / `mut x`, and the labels
//! `rask annotate` prints (moves at calls, closure captures, inferred
//! signatures, effects), from the same `rask-annotate` layer (tool.annotate/AN3).
//!
//! The editor renders these as ghosted text so you can see what the
//! compiler inferred without littering the source with annotations.

use tower_lsp::lsp_types::*;

use rask_ast::decl::{DeclKind, FnDecl};
use rask_ast::stmt::{Stmt, StmtKind};

use crate::backend::CompilationResult;
use crate::type_format::TypeFormatter;

pub fn inlay_hints(cached: &CompilationResult, range: Range) -> Vec<InlayHint> {
    let mut out = Vec::new();
    let formatter = TypeFormatter::new(&cached.typed.types);
    let range_start = cached.line_index.position_to_offset(&cached.source, range.start);
    let range_end = cached.line_index.position_to_offset(&cached.source, range.end);

    // Only iterate current-file decls — sibling byte offsets would collide.
    for decl in &cached.decls[..cached.current_file_decl_count] {
        match &decl.kind {
            DeclKind::Fn(f) => visit_fn(f, cached, &formatter, &mut out, range_start, range_end),
            DeclKind::Impl(i) => {
                for m in &i.methods {
                    visit_fn(m, cached, &formatter, &mut out, range_start, range_end);
                }
            }
            DeclKind::Test(t) => {
                for stmt in &t.body {
                    visit_stmt(stmt, cached, &formatter, &mut out, range_start, range_end);
                }
            }
            _ => {}
        }
    }
    annotation_hints(cached, &mut out, range_start, range_end);
    out
}

/// A label on a function goes at the end of its `func` line; one inside a
/// body goes after the code it is about.
fn annotation_hints(cached: &CompilationResult, out: &mut Vec<InlayHint>, lo: usize, hi: usize) {
    use rask_annotate::Kind;
    for a in &cached.annotations {
        let at = match a.kind {
            Kind::InferredSignature | Kind::Effects => {
                let header = &cached.source[a.span.start..a.span.end.min(cached.source.len())];
                a.span.start + header.find('\n').unwrap_or(header.len())
            }
            Kind::ParamMode | Kind::Captures | Kind::MatchMode | Kind::Pause => a.span.end,
        };
        if at < lo || at > hi {
            continue;
        }
        out.push(InlayHint {
            position: cached.line_index.offset_to_position(&cached.source, at),
            label: InlayHintLabel::String(a.text.clone()),
            kind: None,
            text_edits: None,
            tooltip: None,
            padding_left: Some(true),
            padding_right: None,
            data: None,
        });
    }
}

fn visit_fn(
    f: &FnDecl,
    cached: &CompilationResult,
    formatter: &TypeFormatter,
    out: &mut Vec<InlayHint>,
    lo: usize,
    hi: usize,
) {
    for stmt in &f.body {
        visit_stmt(stmt, cached, formatter, out, lo, hi);
    }
}

fn visit_stmt(
    stmt: &Stmt,
    cached: &CompilationResult,
    formatter: &TypeFormatter,
    out: &mut Vec<InlayHint>,
    lo: usize,
    hi: usize,
) {
    match &stmt.kind {
        StmtKind::Mut { name_span, ty: None, .. } | StmtKind::Let { name_span, ty: None, .. } => {
            if name_span.start < lo || name_span.end > hi {
                return;
            }
            if let Some(ty) = cached.typed.span_types.get(&(name_span.start, name_span.end, 0)) {
                let label = format!(": {}", formatter.format(ty));
                let pos = cached.line_index.offset_to_position(&cached.source, name_span.end);
                out.push(InlayHint {
                    position: pos,
                    label: InlayHintLabel::String(label),
                    kind: Some(InlayHintKind::TYPE),
                    text_edits: None,
                    tooltip: None,
                    padding_left: None,
                    padding_right: Some(true),
                    data: None,
                });
            }
        }
        StmtKind::While { body, .. }
        | StmtKind::WhileLet { body, .. }
        | StmtKind::Loop { body, .. }
        | StmtKind::For { body, .. } => {
            for s in body {
                visit_stmt(s, cached, formatter, out, lo, hi);
            }
        }
        StmtKind::Ensure { body, catch_handler } => {
            for s in body {
                visit_stmt(s, cached, formatter, out, lo, hi);
            }
            if let Some((_, handler)) = catch_handler {
                for s in handler {
                    visit_stmt(s, cached, formatter, out, lo, hi);
                }
            }
        }
        StmtKind::Comptime(body) | StmtKind::ComptimeFor { body, .. } => {
            for s in body {
                visit_stmt(s, cached, formatter, out, lo, hi);
            }
        }
        _ => {}
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// The editor shows the labels `rask annotate` prints, where it prints them.
    #[test]
    fn the_editor_shows_the_annotate_labels() {
        let source = "func keep(take v: Vec<i32>) -> usize {\n    return v.len()\n}\n\nfunc count(x) {\n    return x.len()\n}\n\nfunc main() {\n    let v: Vec<i32> = [1]\n    let n = keep(v) + count(\"ab\")\n    println(\"{n}\")\n}\n";
        let uri = Url::parse("file:///tmp/rask_lsp_test/hints.rk").unwrap();
        let cached = crate::backend::run_pipeline(&uri, source, 1).result.expect("checks");
        let all = Range { start: Position::new(0, 0), end: Position::new(100, 0) };
        let hints: Vec<(u32, u32, String)> = inlay_hints(&cached, all)
            .into_iter()
            .filter_map(|h| match h.label {
                InlayHintLabel::String(s) if h.kind.is_none() => Some((h.position.line, h.position.character, s)),
                _ => None,
            })
            .collect();
        assert!(hints.contains(&(4, 15, "count: (string) -> usize".to_string())), "{hints:?}");
        assert!(hints.contains(&(8, 13, "[blocks]".to_string())), "{hints:?}");
        assert!(hints.iter().any(|(l, _, s)| *l == 10 && s == "moves v"), "{hints:?}");
    }
}
