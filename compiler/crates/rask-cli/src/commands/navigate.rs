// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `rask def`, `refs`, `outline` and `rename` (tool.navigate): the language
//! server's navigation as commands, answered by `rask-navigate`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::Span;
use rask_compiler::CheckResult;
use rask_navigate::{line_col, Index, Lookup, Occurrence, RenameError, RenameOptions, Target};
use serde_json::{json, Value};

use crate::{output, Format};

/// A loaded project and the symbol a command was given.
struct Loaded {
    result: CheckResult,
    index: Index,
    /// What was checked, for rename's re-check.
    entry: String,
}

/// NV4: the project holding `path`, or the file a position names.
fn load(symbol: &str, path: Option<&str>, format: Format) -> Loaded {
    let entry = match (path, parse_position(symbol)) {
        (Some(p), _) => p.to_string(),
        (None, Some((file, _, _))) => file,
        (None, None) => ".".to_string(),
    };
    let result = check(&entry, format);
    let index = Index::build(&result);
    Loaded { result, index, entry }
}

/// Check the project. Its diagnostics go to stderr in either format, so
/// `--json` stdout stays the one answer object; a project that doesn't check
/// answers with the error object.
fn check(entry: &str, format: Format) -> rask_compiler::CheckResult {
    let (output, sources) = crate::check_with_sources(entry);
    crate::display_pipeline_output(&output, &sources, Format::Human);
    match output.result {
        Some(result) if !output.has_errors() => result,
        _ => {
            let first = output
                .diagnostics
                .iter()
                .find(|d| matches!(d.severity, rask_diagnostics::Severity::Error))
                .map(|d| d.message.clone())
                .unwrap_or_else(|| "unknown error".to_string());
            fail(format, &format!("the project doesn't check: {first}"), &[])
        }
    }
}

/// `src/parser.rk:42:9`
fn parse_position(s: &str) -> Option<(String, usize, usize)> {
    let mut parts = s.rsplitn(3, ':');
    let col: usize = parts.next()?.parse().ok()?;
    let line: usize = parts.next()?.parse().ok()?;
    let file = parts.next()?;
    (line > 0 && col > 0 && !file.is_empty()).then(|| (file.to_string(), line, col))
}

/// NV1–NV3: the one target `symbol` names, or exit 1 saying why not.
fn resolve(l: &Loaded, symbol: &str, format: Format) -> Target {
    let found = match parse_position(symbol) {
        Some((file, line, col)) => at_position(l, &file, line, col),
        None => l.index.lookup(symbol),
    };
    match found {
        Lookup::Found(t) => t,
        Lookup::NotFound(msg) => fail(format, &msg, &[]),
        Lookup::Ambiguous(ts) => {
            let matches: Vec<(String, Option<Span>)> =
                ts.iter().map(|t| (l.index.display(*t), l.index.items.get(t).map(|i| i.def))).collect();
            let msg = if parse_position(symbol).is_some() {
                // A shorthand: `Walker(step)` writes field and value at once.
                format!("`{symbol}` is a shorthand naming {} symbols; name one by its name or by another place it's written", ts.len())
            } else {
                format!("`{symbol}` names {} symbols; name one by its position (file:line:col)", ts.len())
            };
            fail_ambiguous(l, format, &msg, &matches)
        }
    }
}

fn at_position(l: &Loaded, file: &str, line: usize, col: usize) -> Lookup {
    let Some(fid) = l.index.file_id(Path::new(file)) else {
        return Lookup::NotFound(format!("{file} isn't part of this project"));
    };
    let src = source(&l.result, fid);
    let Some(range) = line_range(src, line) else {
        return Lookup::NotFound(format!("{file} has no line {line}"));
    };
    let offset = src[range.clone()].char_indices().nth(col - 1).map_or(range.end, |(i, _)| range.start + i);
    let targets = l.index.symbols_at(fid, offset);
    match targets.len() {
        1 => Lookup::Found(targets[0]),
        0 => {
            let hint = match l.index.nearest_on_line(fid, range, offset) {
                Some(o) => {
                    let (_, c) = line_col(src, o.span.start);
                    format!("; the nearest is `{}` at {file}:{line}:{c}", l.index.display(o.target))
                }
                None => String::new(),
            };
            Lookup::NotFound(format!("no symbol is written at {file}:{line}:{col}{hint}"))
        }
        _ => Lookup::Ambiguous(targets),
    }
}

// ---- def (NV6) ----

pub fn cmd_def(symbol: &str, path: Option<&str>, format: Format) {
    let l = load(symbol, path, format);
    let t = resolve(&l, symbol, format);
    let name = l.index.display(t);
    let Some(item) = l.index.items.get(&t) else {
        match format {
            Format::Json => println!("{}", json!({ "version": 1, "symbol": name, "external": true })),
            Format::Human => println!("`{name}` is declared outside this project, in the stdlib or a dependency"),
        }
        return;
    };
    let src = source(&l.result, item.decl.file_id);
    let start = src[..item.decl.start].rfind('\n').map_or(0, |n| n + 1);
    let end = src[item.decl.end..].find('\n').map_or(src.len(), |n| item.decl.end + n);
    let lines: Vec<&str> = src[start..end].lines().collect();
    let mut text = lines.iter().take(20).copied().collect::<Vec<_>>().join("\n");
    if lines.len() > 20 {
        text.push_str("\n…");
    }
    match format {
        Format::Json => {
            let mut v = position(&l, item.def);
            v["version"] = json!(1);
            v["symbol"] = json!(name);
            v["kind"] = json!(item.kind.word());
            v["doc"] = json!(item.doc);
            v["declaration"] = json!(text);
            println!("{v}");
        }
        Format::Human => {
            println!("{}", output::file_path(&location(&l, item.def)));
            if let Some(doc) = &item.doc {
                for line in doc.lines() {
                    println!("/// {line}");
                }
            }
            println!("{text}");
        }
    }
}

// ---- refs (NV7, NV8) ----

pub fn cmd_refs(symbol: &str, path: Option<&str>, format: Format) {
    let l = load(symbol, path, format);
    let t = resolve(&l, symbol, format);
    let family = l.index.family(t);
    let mut uses = l.index.uses_of(&family);
    // NV7: the asked symbol's declaration first, the rest in position order.
    uses.sort_by_key(|o| !(o.definition && o.target == t));
    let via = |o: &Occurrence| -> Option<String> {
        if o.target == t {
            return None;
        }
        l.index.group(t)?.members.iter().find(|(m, _)| *m == o.target).map(|(_, owner)| owner.clone())
    };
    match format {
        Format::Json => {
            let uses: Vec<Value> = uses
                .iter()
                .map(|o| {
                    let mut v = position(&l, o.span);
                    v["definition"] = json!(o.definition);
                    v["in_test"] = json!(l.index.in_test(o.span));
                    v["via"] = json!(via(o));
                    v
                })
                .collect();
            println!("{}", json!({ "version": 1, "symbol": l.index.display(t), "uses": uses }));
        }
        Format::Human => {
            if uses.is_empty() {
                println!("`{}` is never written in this project", l.index.display(t));
            }
            for o in uses {
                let mut line = format!("{}  {}", output::file_path(&location(&l, o.span)), line_text(&l, o.span).trim());
                if let Some(v) = via(o) {
                    line.push_str(&format!("  [via {v}]"));
                }
                if l.index.in_test(o.span) {
                    line.push_str("  [test]");
                }
                println!("{line}");
            }
        }
    }
}

// ---- outline (NV9) ----

pub fn cmd_outline(file: &str, format: Format) {
    let result = check(file, format);
    let index = Index::build(&result);
    let Some(fid) = index.file_id(Path::new(file)) else {
        fail(format, &format!("{file} is not a Rask source file of this project"), &[])
    };
    let src = source(&result, fid);
    let entry = |line_at: usize, kind: &str, name: &str| {
        let (line, _) = line_col(src, line_at);
        let text = line_range(src, line).map_or("", |r| src[r].trim());
        (line, kind.to_string(), name.to_string(), text.to_string())
    };
    let mut items: Vec<((usize, String, String, String), Vec<(usize, String, String, String)>)> = Vec::new();
    // Only the methods written in the block, not copied defaults or
    // generated ones.
    let methods = |ms: &[FnDecl], block: Span| -> Vec<_> {
        ms.iter()
            .filter_map(|m| m.header.as_ref().filter(|h| rask_navigate::written_in(h.name, block)).map(|h| entry(h.name.start, "func", &m.name)))
            .collect()
    };
    let decls: Vec<&Decl> =
        rask_navigate::project_decls(&result, &index.files).into_iter().filter(|d| d.span.file_id == fid).collect();
    for d in decls {
        let row = match &d.kind {
            DeclKind::Fn(f) => (entry(f.header.as_ref().map_or(d.span.start, |h| h.name.start), "func", &f.name), Vec::new()),
            DeclKind::Struct(s) => (entry(s.name_span.start, "struct", &s.name), methods(&s.methods, d.span)),
            DeclKind::Enum(e) => (entry(e.name_span.start, "enum", &e.name), methods(&e.methods, d.span)),
            DeclKind::Union(u) => (entry(u.name_span.start, "union", &u.name), Vec::new()),
            DeclKind::Interface(i) => (entry(i.name_span.start, "interface", &i.name), methods(&i.methods, d.span)),
            DeclKind::Impl(i) => {
                let kind = if i.interface.is_some() { "implements" } else { "extend" };
                (entry(d.span.start, kind, &i.target_ty.to_string()), methods(&i.methods, d.span))
            }
            DeclKind::Const(c) => (entry(c.name_span.start, "const", &c.name), Vec::new()),
            DeclKind::TypeAlias(a) => (entry(a.name_span.start, "type", &a.name), Vec::new()),
            DeclKind::Test(t) => (entry(d.span.start, "test", &t.name), Vec::new()),
            DeclKind::Benchmark(b) => (entry(d.span.start, "benchmark", &b.name), Vec::new()),
            DeclKind::Extern(_) => (entry(d.span.start, "extern", ""), Vec::new()),
            DeclKind::Import(_) | DeclKind::Export(_) | DeclKind::CImport(_) | DeclKind::Annotation(_) => continue,
        };
        items.push(row);
    }
    items.sort_by_key(|(row, _)| row.0);
    match format {
        Format::Json => {
            let row = |(line, kind, name, text): &(usize, String, String, String)| {
                json!({ "line": line, "kind": kind, "name": name, "text": text })
            };
            let items: Vec<Value> = items
                .iter()
                .map(|(r, children)| {
                    let mut v = row(r);
                    v["methods"] = Value::Array(children.iter().map(row).collect());
                    v
                })
                .collect();
            println!("{}", json!({ "version": 1, "file": display_path(&index.files[&fid]), "items": items }));
        }
        Format::Human => {
            let width = items.iter().flat_map(|(r, c)| std::iter::once(r).chain(c)).map(|r| r.0.to_string().len()).max().unwrap_or(1);
            for (r, children) in &items {
                println!("{:>width$}  {}", r.0, r.3);
                for c in children {
                    println!("{:>width$}      {}", c.0, c.3);
                }
            }
        }
    }
}

// ---- rename (NV11–NV18) ----

pub fn cmd_rename(symbol: &str, new: &str, path: Option<&str>, write: bool, keep_wire: bool, format: Format) {
    let l = load(symbol, path, format);
    let t = resolve(&l, symbol, format);
    let config = crate::compiler_config(l.result.cfg.clone());
    let renamed = match rask_navigate::rename(&l.result, &l.index, t, new, &l.entry, &config, RenameOptions { keep_wire }) {
        Ok(r) => r,
        Err(RenameError::Refused(msg)) | Err(RenameError::Bindings(msg)) => fail(format, &msg, &[]),
        Err(RenameError::Check(out)) => {
            crate::display_pipeline_output(&out, &out.source_files, format);
            fail(format, &format!("renaming `{}` to `{new}` leaves the project failing to check, so nothing was changed", l.index.display(t)), &[])
        }
    };
    let mut changes: Vec<(PathBuf, String, String)> =
        renamed.files.iter().map(|f| (f.path.clone(), f.before.clone(), f.after.clone())).collect();
    // NV12
    if renamed.public {
        if let Some((api, text)) = super::api_file::expected(&renamed.result) {
            if let Ok(kept) = fs::read_to_string(&api) {
                if kept != text {
                    changes.push((api, kept, text));
                }
            }
        }
    }
    for note in &renamed.notes {
        eprintln!("note: {note}");
    }
    if write {
        for (path, _, after) in &changes {
            if let Err(e) = fs::write(path, after) {
                eprintln!("{}: writing {}: {e}", output::error_label(), output::file_path(&path.to_string_lossy()));
                process::exit(1);
            }
        }
        println!("{} renamed `{}` to `{new}` in {} file(s)", output::status_pass(), l.index.display(t), changes.len());
        return;
    }
    for (path, before, after) in &changes {
        print!("{}", unified_diff(&display_path(path), before, after));
    }
}

// ---- output ----

fn source(result: &CheckResult, file: u16) -> &str {
    result.source_files.get(file as usize).map_or("", |(_, s)| s.as_str())
}

/// Byte range of 1-based `line`, without its newline.
fn line_range(src: &str, line: usize) -> Option<std::ops::Range<usize>> {
    let mut start = 0;
    for _ in 1..line {
        start += src[start..].find('\n')? + 1;
    }
    let end = src[start..].find('\n').map_or(src.len(), |n| start + n);
    Some(start..end)
}

fn line_text<'a>(l: &'a Loaded, span: Span) -> &'a str {
    let src = source(&l.result, span.file_id);
    let (line, _) = line_col(src, span.start);
    line_range(src, line).map_or("", |r| &src[r])
}

/// The path as the user would type it: relative to the current directory
/// when it's under it.
fn display_path(path: &Path) -> String {
    let cwd = std::env::current_dir().ok().and_then(|c| c.canonicalize().ok());
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    match cwd.as_deref().and_then(|c| abs.strip_prefix(c).ok()) {
        Some(rel) => rel.to_string_lossy().into_owned(),
        None => path.to_string_lossy().into_owned(),
    }
}

fn file_of(l: &Loaded, span: Span) -> String {
    l.index.files.get(&span.file_id).map(|p| display_path(p)).unwrap_or_default()
}

fn location(l: &Loaded, span: Span) -> String {
    let (line, col) = line_col(source(&l.result, span.file_id), span.start);
    format!("{}:{line}:{col}", file_of(l, span))
}

/// NV10's position object.
fn position(l: &Loaded, span: Span) -> Value {
    let src = source(&l.result, span.file_id);
    let (line, col) = line_col(src, span.start);
    let (_, end_col) = line_col(src, span.end);
    json!({
        "file": file_of(l, span),
        "line": line,
        "column": col,
        "end_column": end_col,
        "source_line": line_text(l, span),
    })
}

fn fail(format: Format, msg: &str, matches: &[Value]) -> ! {
    match format {
        Format::Json => println!("{}", json!({ "version": 1, "error": msg, "matches": matches })),
        Format::Human => eprintln!("{}: {msg}", output::error_label()),
    }
    process::exit(1)
}

fn fail_ambiguous(l: &Loaded, format: Format, msg: &str, matches: &[(String, Option<Span>)]) -> ! {
    match format {
        Format::Json => {
            let ms: Vec<Value> = matches
                .iter()
                .map(|(name, span)| {
                    let mut v = span.map_or(json!({}), |s| position(l, s));
                    v["symbol"] = json!(name);
                    v
                })
                .collect();
            fail(format, msg, &ms)
        }
        Format::Human => {
            eprintln!("{}: {msg}", output::error_label());
            for (name, span) in matches {
                let at = span.map_or_else(|| "outside this project".to_string(), |s| location(l, s));
                eprintln!("  {name}  {at}");
            }
            process::exit(1)
        }
    }
}

/// A unified diff with three lines of context, from a line-level Myers diff.
fn unified_diff(path: &str, before: &str, after: &str) -> String {
    let a: Vec<&str> = before.split_inclusive('\n').collect();
    let b: Vec<&str> = after.split_inclusive('\n').collect();
    let ops = myers(&a, &b);
    // Each op: (kind, a index, b index). ' ' keep, '-' delete, '+' insert.
    let mut out = format!("--- a/{path}\n+++ b/{path}\n");
    let changed: Vec<usize> = ops.iter().enumerate().filter(|(_, o)| o.0 != ' ').map(|(i, _)| i).collect();
    let mut i = 0;
    while i < changed.len() {
        let first = changed[i];
        let mut last = first;
        while i + 1 < changed.len() && changed[i + 1] <= last + 7 {
            i += 1;
            last = changed[i];
        }
        i += 1;
        let lo = first.saturating_sub(3);
        let hi = (last + 4).min(ops.len());
        let hunk = &ops[lo..hi];
        let a_start = hunk.first().map_or(0, |o| o.1);
        let b_start = hunk.first().map_or(0, |o| o.2);
        let a_len = hunk.iter().filter(|o| o.0 != '+').count();
        let b_len = hunk.iter().filter(|o| o.0 != '-').count();
        out.push_str(&format!("@@ -{},{a_len} +{},{b_len} @@\n", a_start + 1, b_start + 1));
        for (kind, ai, bi) in hunk {
            let text = if *kind == '+' { b[*bi] } else { a[*ai] };
            out.push(*kind);
            out.push_str(text);
            if !text.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    out
}

/// The edit script turning `a` into `b`: (op, index in a, index in b), where
/// an insert carries the a index it comes before.
fn myers(a: &[&str], b: &[&str]) -> Vec<(char, usize, usize)> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = (n + m) as usize;
    let off = max as isize;
    let mut v = vec![0isize; 2 * max + 2];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    'search: for d in 0..=max as isize {
        trace.push(v.clone());
        let mut k = -d;
        while k <= d {
            let idx = (k + off) as usize;
            let mut x = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) { v[idx + 1] } else { v[idx - 1] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x >= n && y >= m {
                trace.push(v.clone());
                break 'search;
            }
            k += 2;
        }
    }
    // Walk back from the end.
    let mut ops = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (1..trace.len() - 1).rev() {
        let v = &trace[d];
        let d = d as isize;
        let k = x - y;
        let prev_k = if k == -d || (k != d && v[(k - 1 + off) as usize] < v[(k + 1 + off) as usize]) { k + 1 } else { k - 1 };
        let prev_x = v[(prev_k + off) as usize];
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            ops.push((' ', x as usize, y as usize));
        }
        if x == prev_x {
            y -= 1;
            ops.push(('+', x as usize, y as usize));
        } else {
            x -= 1;
            ops.push(('-', x as usize, y as usize));
        }
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        ops.push((' ', x as usize, y as usize));
    }
    ops.reverse();
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_shows_the_changed_line_with_context() {
        let d = unified_diff("f.rk", "a\nb\nc\n", "a\nB\nc\n");
        assert_eq!(d, "--- a/f.rk\n+++ b/f.rk\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n");
    }

    #[test]
    fn an_inserted_line_is_one_plus() {
        let d = unified_diff("f.rk", "x\ny\n", "x\n@rename\ny\n");
        assert_eq!(d, "--- a/f.rk\n+++ b/f.rk\n@@ -1,2 +1,3 @@\n x\n+@rename\n y\n");
    }

    #[test]
    fn positions_parse_from_the_right() {
        assert_eq!(parse_position("src/a.rk:4:9"), Some(("src/a.rk".to_string(), 4, 9)));
        assert_eq!(parse_position("Parser.next"), None);
    }
}
