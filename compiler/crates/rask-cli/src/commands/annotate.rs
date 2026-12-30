// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `rask annotate`: what the compiler knows and the source doesn't say, beside
//! the source or a diff (tool.annotate).
//!
//! The labels come from `rask-annotate`, the layer the LSP's inlay hints use
//! too. This file only lays them out: a line-numbered report (AN2), a diff
//! against a git revision with the drift section (DF1, DF2), or JSON (JS1).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::{self, Command};

use rask_annotate::{Annotation, Kind, Tier};
use rask_compiler::CheckResult;

use super::annotate_sections::{self as sections, Claim};

use crate::{output, Format};

/// Source text is padded to this many characters before the labels.
const GUTTER: usize = 44;

pub struct Options {
    /// `--diff <rev>`: annotate the change against this revision.
    pub diff: Option<String>,
    /// `--all`: the full tier as well as the review tier.
    pub all: bool,
}

pub fn cmd_annotate(path: &str, opts: Options, format: Format) {
    if !Path::new(path).exists() {
        eprintln!("{}: {} doesn't exist", output::error_label(), output::file_path(path));
        process::exit(1);
    }
    // Diagnostics go to stderr as text even with `--json`: stdout holds the
    // annotation document and nothing else.
    let result = match crate::run_check(path, Format::Human) {
        Ok(result) => result,
        Err(errors) => {
            eprintln!(
                "{}: can't annotate {}: {errors} error{} above. Annotations come from the type, ownership and effect passes, so the code has to check first",
                output::error_label(),
                output::file_path(path),
                if errors == 1 { "" } else { "s" },
            );
            process::exit(1);
        }
    };
    match &opts.diff {
        None => {
            let snap = Snapshot::of(&result, path, None, opts.all);
            if format == Format::Json {
                println!("{}", json(&snap, &[], None));
            } else {
                print!("{}", render_files(&snap));
            }
        }
        Some(rev) => annotate_diff(path, rev, &result, &opts, format),
    }
}

/// One revision's labels, by file.
struct Snapshot {
    files: Vec<FileView>,
    /// `--all`: print the full tier too. Every label is kept either way,
    /// since a `[pure]` that changed is a change worth showing.
    all: bool,
    /// Every function's effect label in the checked program, outside the
    /// shown files too: a change can come through a callee anywhere.
    effects: HashMap<String, String>,
    /// What the report sections compare (DS1–DS4).
    sections: sections::Facts,
}

struct FileView {
    /// As shown: relative to the repository root in diff mode, as the
    /// checker was given it otherwise.
    shown: String,
    source: String,
    /// Each label with its 1-based line, in the order `rask_annotate` sorts.
    labels: Vec<(u32, Annotation)>,
}

impl Snapshot {
    /// The labels of every file under `path`. `root` makes file names
    /// relative to it.
    fn of(result: &CheckResult, path: &str, root: Option<&Path>, all: bool) -> Snapshot {
        let under = canonical(Path::new(path));
        let labels = rask_annotate::annotate(&result.decls, &result.typed, &result.effects, &result.pausing_calls);
        let mut by_file: HashMap<u16, Vec<Annotation>> = HashMap::new();
        for a in labels {
            by_file.entry(a.span.file_id).or_default().push(a);
        }
        let name = |file: &Path| -> String {
            let full = canonical(file);
            let shown = match root {
                Some(r) => full.strip_prefix(r).map(|p| p.to_path_buf()).unwrap_or(full),
                None => file.to_path_buf(),
            };
            shown.to_string_lossy().replace('\\', "/")
        };
        let is_shown = |file: &Path| {
            let full = canonical(file);
            full.starts_with(&under) && full.extension().is_some_and(|e| e == "rk")
        };
        let mut files = Vec::new();
        for (id, (file, source)) in result.source_files.iter().enumerate() {
            if !is_shown(file) {
                continue;
            }
            let lines = rask_ast::LineMap::new(source);
            let labels = by_file
                .remove(&(id as u16))
                .unwrap_or_default()
                .into_iter()
                .map(|a| (lines.line_of(a.span.start), a))
                .collect();
            files.push(FileView { shown: name(file), source: source.clone(), labels });
        }
        files.sort_by(|a, b| a.shown.cmp(&b.shown));
        let effects = result.effects.iter().map(|(k, e)| (k.clone(), e.label())).collect();
        let path_of = |id: u16| result.source_files.get(id as usize).map(|(p, _)| p.as_path());
        let sections = sections::Facts::of(
            result,
            &|id| path_of(id).filter(|p| is_shown(p)).map(name),
            &|id| path_of(id).map(name).unwrap_or_default(),
        );
        Snapshot { files, all, effects, sections }
    }

    /// What each function's line says, per kind that can drift: by file
    /// and function, the lines the function spans and the text.
    fn facts(&self) -> Facts {
        let mut out = BTreeMap::new();
        for f in &self.files {
            let lines = rask_ast::LineMap::new(&f.source);
            for (line, a) in &f.labels {
                if matches!(a.kind, Kind::Effects | Kind::InferredSignature) {
                    let fact = Fact { line: *line, end: lines.line_of(a.span.end), text: drift_text(a) };
                    out.insert((f.shown.clone(), a.function.clone(), a.kind), fact);
                }
            }
        }
        out
    }
}

/// A function-level label at one revision.
struct Fact {
    /// The `func` line.
    line: u32,
    /// The function's last line.
    end: u32,
    text: String,
}

/// By file, function and kind.
type Facts = BTreeMap<(String, String, Kind), Fact>;

/// The part of a label that changes: a signature without its name.
fn drift_text(a: &Annotation) -> String {
    match (a.kind, a.text.split_once(": ")) {
        (Kind::InferredSignature, Some((_, copies))) => copies.to_string(),
        _ => a.text.clone(),
    }
}


fn render_files(snap: &Snapshot) -> String {
    let mut out = String::new();
    for (i, f) in snap.files.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&f.shown);
        out.push('\n');
        let mut on_line: BTreeMap<u32, Vec<&Annotation>> = BTreeMap::new();
        for (line, a) in &f.labels {
            on_line.entry(*line).or_default().push(a);
        }
        for (n, text) in f.source.lines().enumerate() {
            let n = n as u32 + 1;
            let labels: Vec<String> = on_line
                .get(&n)
                .into_iter()
                .flatten()
                .filter(|a| snap.all || a.tier == Tier::Review)
                .map(|a| a.text.clone())
                .collect();
            line(&mut out, &format!("{n:>4}"), text, &labels);
        }
    }
    out
}

/// One report line: `  12 | source      « a · b`. Labels that don't fit
/// beside the source go on a line of their own under it.
fn line(out: &mut String, number: &str, text: &str, labels: &[String]) {
    let text = text.replace('\t', "    ");
    let text = text.trim_end();
    if labels.is_empty() {
        out.push_str(&format!("{number} | {text}").trim_end().to_string());
        out.push('\n');
        return;
    }
    let joined = labels.join(" · ");
    let width = text.chars().count();
    if width < GUTTER {
        out.push_str(&format!("{number} | {text}{} « {joined}\n", " ".repeat(GUTTER - width)));
    } else {
        out.push_str(&format!("{number} | {text}\n"));
        out.push_str(&format!("{} | {} « {joined}\n", " ".repeat(number.chars().count()), " ".repeat(GUTTER)));
    }
}

// ── Diff mode ──────────────────────────────────────────────────────────

struct Drift {
    file: String,
    line: u32,
    function: String,
    kind: Kind,
    before: String,
    after: String,
    via: Vec<String>,
}

fn annotate_diff(path: &str, rev: &str, result: &CheckResult, opts: &Options, format: Format) {
    let root = repo_root(path);
    let target = canonical(Path::new(path));
    let rel = target.strip_prefix(&root).unwrap_or(Path::new("")).to_path_buf();
    let now = Snapshot::of(result, path, Some(&root), opts.all);
    // Package directories relative to the repository root, deepest first so
    // a file belongs to the package nearest it.
    let mut packages: Vec<PathBuf> =
        result.local_packages.iter().map(|p| canonical(&p.root_dir).strip_prefix(&root).map(Path::to_path_buf).unwrap_or_default()).collect();
    packages.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    packages.dedup();

    let (checked, claims_then) = check_at(rev, &root, &rel, &packages);
    let empty = || Snapshot { files: Vec::new(), all: true, effects: HashMap::new(), sections: sections::Facts::default() };
    let (before, skipped) = match checked {
        Ok(Some(snap)) => (snap, None),
        Ok(None) => (empty(), None),
        Err(why) => (empty(), Some(why)),
    };
    let hunks = git_diff(&root, rev, &rel);
    let claims_now = sections::claims_at(&root, &packages);
    let claim_files: BTreeSet<String> = claims_now.iter().chain(&claims_then).map(|c| c.file.clone()).collect();
    let code: BTreeSet<PathBuf> = hunks
        .iter()
        .filter(|h| h.file.ends_with(".rk") && !claim_files.contains(&h.file))
        .filter_map(|h| packages.iter().find(|p| Path::new(&h.file).starts_with(p)).cloned())
        .collect();
    let added: BTreeSet<(String, u32)> =
        hunks.iter().flat_map(|h| h.lines.iter().filter(|l| l.sign == '+').filter_map(|l| Some((h.file.clone(), l.new?)))).collect();
    let report = sections::compare(&now.sections, skipped.is_none().then_some(&before.sections), &added, claims_now, claims_then, &code);
    let then = before.facts();
    let now_facts = now.facts();

    // A function the diff edits shows its change at the hunk; only one
    // whose body no hunk touches is drift (DF2).
    let edited = |file: &str, fact: &Fact| {
        hunks.iter().any(|h| h.file == file && h.touched.iter().any(|t| (fact.line..=fact.end).contains(t)))
    };

    let mut drift = Vec::new();
    if skipped.is_none() {
        // A callee's effect label at both revisions, for saying which call
        // a change came through.
        let (fx_then, fx_now) = (&before.effects, &now.effects);
        for ((file, function, kind), fact) in &now_facts {
            let Some(Fact { text: before, .. }) = then.get(&(file.clone(), function.clone(), *kind)) else { continue };
            let after = &fact.text;
            if before == after || edited(file, fact) {
                continue;
            }
            let mut via: Vec<String> = Vec::new();
            if *kind == Kind::Effects {
                let callees = result.effect_calls.get(function).into_iter().flatten();
                via = callees
                    .filter(|c| fx_now.contains_key(*c) && fx_then.get(*c) != fx_now.get(*c))
                    .cloned()
                    .collect();
                via.sort();
            }
            drift.push(Drift {
                file: file.clone(),
                line: fact.line,
                function: function.clone(),
                kind: *kind,
                before: before.clone(),
                after: after.clone(),
                via,
            });
        }
    }

    if format == Format::Json {
        println!("{}", json(&now, &drift, Some((&report, skipped.is_none()))));
        return;
    }

    let mut out = String::new();
    let by_file: HashMap<&str, &FileView> = now.files.iter().map(|f| (f.shown.as_str(), f)).collect();
    for h in &hunks {
        // A function this hunk edits whose `func` line the hunk doesn't
        // show: its change goes on the header (DF1).
        let shown: BTreeSet<u32> = h.lines.iter().filter_map(|l| l.new).collect();
        let changes: Vec<String> = now_facts
            .iter()
            .filter(|((file, _, _), fact)| {
                *file == h.file && !shown.contains(&fact.line) && h.touched.iter().any(|t| (fact.line..=fact.end).contains(t))
            })
            .filter_map(|((file, function, kind), fact)| {
                let before = &then.get(&(file.clone(), function.clone(), *kind))?.text;
                (before != &fact.text).then(|| format!("{function}: {before} → {}", fact.text))
            })
            .collect();
        let head = format!("{} {}", h.file, h.header);
        match changes.is_empty() {
            true => out.push_str(&format!("{head}\n")),
            false => out.push_str(&format!("{head}{} « {}\n", " ".repeat(GUTTER.saturating_sub(head.chars().count()) + 7), changes.join(" · "))),
        }
        let view = by_file.get(h.file.as_str());
        for l in &h.lines {
            let (number, labels) = match (l.old, l.new, l.sign) {
                (Some(o), None, _) => (format!(" -{o:<3}"), Vec::new()),
                (_, Some(n), sign) => {
                    let marker = if sign == '+' { format!(" +{n:<3}") } else { format!("  {n:<3}") };
                    let labels = view.map(|v| diff_labels(v, n, &then, opts.all)).unwrap_or_default();
                    (marker, labels)
                }
                _ => continue,
            };
            line(&mut out, &number, &l.text, &labels);
        }
        out.push('\n');
    }
    if let Some(why) = &skipped {
        out.push_str(&format!("drift, api, reach: not computed: {why}\n"));
    } else if !drift.is_empty() {
        out.push_str("drift: unchanged lines whose meaning changed\n");
        for d in &drift {
            let via = if d.via.is_empty() { String::new() } else { format!("  (via {})", d.via.join(", ")) };
            out.push_str(&format!("  {}:{}  {} — {} → {}{via}\n", d.file, d.line, d.function, d.before, d.after));
        }
    }
    let rendered = sections::render(&report, skipped.is_none());
    if !rendered.is_empty() && (skipped.is_some() || !drift.is_empty()) {
        out.push('\n');
    }
    out.push_str(&rendered);
    if hunks.is_empty() && drift.is_empty() && report.is_empty() && skipped.is_none() {
        out.push_str(&format!("no changes against {rev}\n"));
    }
    print!("{out}");
}

/// The labels on a line of the new revision. A function whose effects or
/// copies changed shows `before → after`.
fn diff_labels(view: &FileView, n: u32, then: &Facts, all: bool) -> Vec<String> {
    let mut out = Vec::new();
    for (line, a) in &view.labels {
        if *line != n {
            continue;
        }
        let before = matches!(a.kind, Kind::Effects | Kind::InferredSignature)
            .then(|| then.get(&(view.shown.clone(), a.function.clone(), a.kind)))
            .flatten()
            .map(|f| f.text.clone());
        match before {
            Some(b) if b != drift_text(a) => out.push(format!("{b} → {}", drift_text(a))),
            _ if all || a.tier == Tier::Review => out.push(a.text.clone()),
            _ => {}
        }
    }
    out
}

fn repo_root(path: &str) -> PathBuf {
    let dir = canonical(Path::new(path));
    let dir = if dir.is_dir() { dir } else { dir.parent().map(Path::to_path_buf).unwrap_or(dir) };
    let out = Command::new("git").arg("-C").arg(&dir).args(["rev-parse", "--show-toplevel"]).output();
    match out {
        Ok(o) if o.status.success() => canonical(Path::new(String::from_utf8_lossy(&o.stdout).trim())),
        _ => {
            eprintln!("{}: `--diff` needs {} to be inside a git repository", output::error_label(), output::file_path(path));
            process::exit(1);
        }
    }
}

/// Check the same path as it was at `rev`. `Ok(None)` when it didn't exist
/// there; `Err` when it didn't check, which leaves nothing to compare with.
/// The claims of `packages` at `rev` come back either way: they're parsed,
/// not checked (DS6).
fn check_at(rev: &str, root: &Path, rel: &Path, packages: &[PathBuf]) -> (Result<Option<Snapshot>, String>, Vec<Claim>) {
    let mut claims = Vec::new();
    let checked = check_tree_at(rev, root, rel, &mut |tree| claims = sections::claims_at(tree, packages));
    (checked, claims)
}

/// Extract the tree at `rev`, hand it to `visit`, then check `rel` in it.
fn check_tree_at(rev: &str, root: &Path, rel: &Path, visit: &mut dyn FnMut(&Path)) -> Result<Option<Snapshot>, String> {
    let verify = Command::new("git").arg("-C").arg(root).args(["rev-parse", "--verify", "--quiet"]).arg(format!("{rev}^{{commit}}")).output();
    if !verify.is_ok_and(|o| o.status.success()) {
        eprintln!("{}: `{rev}` isn't a git revision", output::error_label());
        process::exit(1);
    }
    let tmp = std::env::temp_dir().join(format!("rask-annotate-{}", process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| format!("can't make {}: {e}", tmp.display()))?;
    // The whole tree comes out: the target is checked with its package, and
    // the package can import sibling directories and path dependencies.
    let tar = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["archive", "--format=tar", rev])
        .output()
        .map_err(|e| format!("git archive: {e}"))?;
    if !tar.status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Ok(None);
    }
    let mut untar = Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(&tmp)
        .stdin(process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("tar: {e}"))?;
    {
        use std::io::Write;
        let stdin = untar.stdin.as_mut().ok_or("tar: no stdin")?;
        stdin.write_all(&tar.stdout).map_err(|e| format!("tar: {e}"))?;
    }
    let _ = untar.wait();
    visit(&tmp);
    let old = tmp.join(rel);
    let outcome = if !old.exists() {
        Ok(None)
    } else {
        let config = crate::compiler_config(rask_compiler::CfgConfig::from_host(&rask_ast::Profile::debug(), vec![]));
        let checked = rask_compiler::check_file(&old.to_string_lossy(), &config);
        match checked.result {
            Some(r) if !checked.has_errors() => {
                let tmp_root = canonical(&tmp);
                Ok(Some(Snapshot::of(&r, &old.to_string_lossy(), Some(&tmp_root), true)))
            }
            _ => Err(format!("the code at {rev} doesn't check")),
        }
    };
    let _ = std::fs::remove_dir_all(&tmp);
    outcome
}

struct Hunk {
    file: String,
    header: String,
    lines: Vec<DiffLine>,
    /// New-revision lines a `+` or `-` sits at.
    touched: Vec<u32>,
}

struct DiffLine {
    sign: char,
    old: Option<u32>,
    new: Option<u32>,
    text: String,
}

fn git_diff(root: &Path, rev: &str, rel: &Path) -> Vec<Hunk> {
    let mut cmd = Command::new("git");
    // Unquoted paths: `café.rk` stays `café.rk`, not `"caf\303\251.rk"`.
    cmd.arg("-C").arg(root).args(["-c", "core.quotePath=false", "diff", "--no-color", "--no-ext-diff", "-U3", rev, "--"]);
    cmd.arg(if rel.as_os_str().is_empty() { Path::new(".") } else { rel });
    let Ok(out) = cmd.output() else { return Vec::new() };
    parse_diff(&String::from_utf8_lossy(&out.stdout))
}

/// Unified diff text to hunks, `.rk` files only.
fn parse_diff(text: &str) -> Vec<Hunk> {
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut file: Option<String> = None;
    let (mut old, mut new) = (0u32, 0u32);
    for l in text.lines() {
        if let Some(p) = l.strip_prefix("+++ ") {
            // A path with a space in it ends in a tab.
            let p = p.strip_suffix('\t').unwrap_or(p);
            file = p.strip_prefix("b/").map(str::to_string).filter(|f| f.ends_with(".rk"));
            continue;
        }
        if l.starts_with("--- ") || l.starts_with("diff ") || l.starts_with("index ") {
            continue;
        }
        if let Some(rest) = l.strip_prefix("@@ ") {
            let Some(f) = &file else { continue };
            let Some(end) = rest.find(" @@") else { continue };
            let ranges = &rest[..end];
            let start = |s: &str| s.split(',').next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
            let mut parts = ranges.split(' ');
            old = parts.next().map(|p| start(&p[1..])).unwrap_or(0);
            new = parts.next().map(|p| start(&p[1..])).unwrap_or(0);
            hunks.push(Hunk { file: f.clone(), header: format!("@@ {ranges} @@"), lines: Vec::new(), touched: Vec::new() });
            continue;
        }
        let Some(h) = hunks.last_mut() else { continue };
        if file.is_none() {
            continue;
        }
        let (sign, body) = match l.chars().next() {
            Some(c @ ('+' | '-' | ' ')) => (c, &l[1..]),
            _ => continue,
        };
        let (o, n) = match sign {
            '+' => (None, Some(new)),
            '-' => (Some(old), None),
            _ => (Some(old), Some(new)),
        };
        // A removed line sits just before the line now at `new`.
        if sign != ' ' {
            h.touched.push(new);
        }
        if o.is_some() {
            old += 1;
        }
        if n.is_some() {
            new += 1;
        }
        h.lines.push(DiffLine { sign, old: o, new: n, text: body.to_string() });
    }
    hunks
}

fn canonical(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

// ── JSON (JS1–JS3) ─────────────────────────────────────────────────────

/// `diff` holds the report sections and whether `<rev>` checked, with
/// `--diff` only.
fn json(snap: &Snapshot, drift: &[Drift], diff: Option<(&sections::Sections, bool)>) -> String {
    use serde_json::{json, Value};
    let files: Vec<Value> = snap
        .files
        .iter()
        .map(|f| {
            let annotations: Vec<Value> = f
                .labels
                .iter()
                .filter(|(_, a)| snap.all || a.tier == Tier::Review)
                .map(|(line, a)| {
                    json!({
                        "line": line,
                        "span": [a.span.start, a.span.end],
                        "kind": a.kind.name(),
                        "text": a.text,
                        "tier": a.tier.name(),
                    })
                })
                .collect();
            json!({ "file": f.shown, "annotations": annotations })
        })
        .collect();
    let mut doc = serde_json::Map::new();
    doc.insert("version".into(), json!(1));
    doc.insert("files".into(), Value::Array(files));
    {
        let records: Vec<Value> = drift
            .iter()
            .map(|d| {
                json!({
                    "file": d.file,
                    "line": d.line,
                    "function": d.function,
                    "kind": d.kind.name(),
                    "before": d.before,
                    "after": d.after,
                    "via": d.via,
                })
            })
            .collect();
        doc.insert("drift".into(), Value::Array(records));
    }
    if let Some((report, compared)) = diff {
        for (key, records) in sections::json(report) {
            doc.insert(key.into(), records);
        }
        doc.insert("compared".into(), json!(compared));
    }
    serde_json::to_string_pretty(&Value::Object(doc)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hunks_with_line_numbers() {
        let text = "diff --git a/src/a.rk b/src/a.rk\n--- a/src/a.rk\n+++ b/src/a.rk\n@@ -1,3 +1,4 @@\n func f() {\n-    old()\n+    new()\n+    more()\n }\n";
        let hunks = parse_diff(text);
        assert_eq!(hunks.len(), 1);
        let h = &hunks[0];
        assert_eq!(h.file, "src/a.rk");
        let nums: Vec<(char, Option<u32>, Option<u32>)> = h.lines.iter().map(|l| (l.sign, l.old, l.new)).collect();
        assert_eq!(
            nums,
            vec![(' ', Some(1), Some(1)), ('-', Some(2), None), ('+', None, Some(2)), ('+', None, Some(3)), (' ', Some(3), Some(4))]
        );
    }

    #[test]
    fn labels_that_do_not_fit_go_under_the_line() {
        let mut out = String::new();
        line(&mut out, "   1", "short", &["[blocks]".into()]);
        line(&mut out, "   2", &"x".repeat(50), &["moves a".into(), "[blocks]".into()]);
        assert_eq!(
            out,
            format!(
                "   1 | short{} « [blocks]\n   2 | {}\n     | {} « moves a · [blocks]\n",
                " ".repeat(GUTTER - 5),
                "x".repeat(50),
                " ".repeat(GUTTER)
            )
        );
    }
}
