// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The sections of `rask annotate --diff` that aren't about one line
//! (tool.annotate/DS1–DS6): the public API, added panic sites, added unsafe
//! operations, a package's first use of the disk, the network, a subprocess
//! or C, and claims edited alongside the code they check.
//!
//! Each revision gets a `Facts` from its check; the diff compares two.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::{LineMap, Span};
use rask_compiler::CheckResult;

/// A site's source text is cut to this many characters.
const TEXT_WIDTH: usize = 60;

/// What one revision says, per section.
#[derive(Default)]
pub struct Facts {
    /// The package's API file text; `None` for a loose file.
    pub api: Option<String>,
    pub panics: Vec<Site>,
    pub unsafe_ops: Vec<Site>,
    /// By package and kind (`disk`, `network`, `process`, `c`), the first
    /// use in file order.
    pub reach: BTreeMap<(String, &'static str), Site>,
}

/// One reported place. `kind` is the panic kind, the unsafe category or
/// the reach kind; `function` is empty where there is none.
#[derive(Clone)]
pub struct Site {
    pub file: String,
    pub line: u32,
    pub function: String,
    pub kind: &'static str,
    /// The source, cut for the report.
    pub text: String,
    /// The whole source with its whitespace collapsed: two revisions'
    /// sites are matched on it and `kind`.
    whole: String,
}

impl Site {
    fn new(file: String, line: u32, function: String, kind: &'static str, source: &str, span: Span) -> Site {
        let whole = source.get(span.start..span.end).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
        Site { file, line, function, kind, text: cut(&whole), whole }
    }
}

/// A test file's code runs only under `rask test`.
fn is_test_file(name: &str) -> bool {
    name.ends_with("_test.rk")
}

impl Facts {
    /// `shown` names a checked file the way the report does, or `None` for
    /// one outside the annotated path. The reach section looks at every file
    /// of the package, so it uses `name` for those.
    pub fn of(result: &CheckResult, shown: &dyn Fn(u16) -> Option<String>, name: &dyn Fn(u16) -> String) -> Facts {
        let mut facts = Facts { api: super::api_file::expected(result).map(|(_, text)| text), ..Facts::default() };
        let lines: Vec<LineMap> = result.source_files.iter().map(|(_, s)| LineMap::new(s)).collect();
        let source = |file: u16| result.source_files.get(file as usize).map(|(_, s)| s.as_str()).unwrap_or("");
        let functions = rask_annotate::functions(&result.decls);

        for (fname, f) in &functions {
            let Some(file) = shown(f.span.file_id).filter(|f| !is_test_file(f)) else { continue };
            let lm = &lines[f.span.file_id as usize];
            rask_ast::visit::walk_body(&f.body, &mut |e: &Expr| {
                let (at, kind) = match &e.kind {
                    ExprKind::Unwrap { bang, .. } => (*bang, "force"),
                    ExprKind::Call { func, .. } => match &func.kind {
                        ExprKind::Ident(n) if n == "panic" => (e.span, "panic"),
                        ExprKind::Ident(n) if n == "todo" => (e.span, "todo"),
                        ExprKind::Ident(n) if n == "unreachable" => (e.span, "unreachable"),
                        _ => return,
                    },
                    _ => return,
                };
                facts.panics.push(Site::new(file.clone(), lm.line_of(at.start), fname.clone(), kind, source(e.span.file_id), e.span));
            });
        }

        for (span, cat) in &result.typed.unsafe_ops {
            let Some(file) = shown(span.file_id).filter(|f| !is_test_file(f)) else { continue };
            facts.unsafe_ops.push(Site::new(
                file,
                lines[span.file_id as usize].line_of(span.start),
                enclosing(&functions, *span).unwrap_or_default(),
                super::analysis::category_word(*cat),
                source(span.file_id),
                *span,
            ));
        }

        let package_of: HashMap<u16, String> = result
            .local_packages
            .iter()
            .flat_map(|p| p.file_ids.iter().map(move |&id| (id, p.path.join("."))))
            .collect();
        let local = |file: u16| {
            if is_test_file(&name(file)) {
                return None;
            }
            package_of.get(&file).cloned().or_else(|| result.local_packages.is_empty().then(String::new))
        };
        let mut uses: Vec<(String, u32, String, &'static str, Span)> = Vec::new();
        let mut used = |span: Span, package: String, kind: &'static str| {
            uses.push((name(span.file_id), lines[span.file_id as usize].line_of(span.start), package, kind, span));
        };
        for d in &result.decls {
            let Some(package) = local(d.span.file_id) else { continue };
            if let Some(kind) = reach_kind(d, result) {
                used(d.span, package, kind);
            }
        }
        // A subprocess is the one reach an import doesn't show: `os` is
        // mostly the environment and arguments, so the use is the mark.
        if !is_project_package(result, "os") {
            let os_names = os_names(&result.decls);
            for (_, f) in &functions {
                let Some(package) = local(f.span.file_id) else { continue };
                let Some(names) = os_names.get(&f.span.file_id) else { continue };
                rask_ast::visit::walk_body(&f.body, &mut |e: &Expr| {
                    let command = match &e.kind {
                        ExprKind::Field { object, field, .. } => {
                            field == "Command"
                                && matches!(&object.kind, ExprKind::Ident(n) if names.module.contains(n))
                        }
                        ExprKind::Ident(n) => names.glob && n == "Command",
                        _ => false,
                    };
                    if command {
                        used(e.span, package.clone(), "process");
                    }
                });
            }
        }
        uses.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        for (file, line, package, kind, span) in uses {
            let site = Site::new(file, line, String::new(), kind, source(span.file_id), span);
            facts.reach.entry((package, kind)).or_insert(site);
        }
        facts
    }
}

/// Which of the disk, the network, a subprocess or C a declaration
/// reaches (DS4).
fn reach_kind(d: &Decl, result: &CheckResult) -> Option<&'static str> {
    match &d.kind {
        DeclKind::Extern(_) | DeclKind::CImport(_) => Some("c"),
        DeclKind::Import(i) if !i.implicit => {
            let mut path = i.path.iter().map(String::as_str);
            let head = match path.next()? {
                "std" => path.next()?,
                head => head,
            };
            if is_project_package(result, head) {
                return None;
            }
            match (head, path.next()) {
                ("fs", _) => Some("disk"),
                ("net" | "http", _) => Some("network"),
                ("os", Some("Command")) => Some("process"),
                _ => None,
            }
        }
        _ => None,
    }
}

/// How a file can name `os.Command` without importing it by name.
#[derive(Default)]
struct OsNames {
    /// What `os` is called there: `import os`, `import std.os`, `import os as o`.
    module: Vec<String>,
    /// `import os.*` binds `Command` itself.
    glob: bool,
}

fn os_names(decls: &[Decl]) -> HashMap<u16, OsNames> {
    let mut by_file: HashMap<u16, OsNames> = HashMap::new();
    for d in decls {
        let DeclKind::Import(i) = &d.kind else { continue };
        let path: Vec<&str> = i.path.iter().map(String::as_str).collect();
        let path = match path.as_slice() {
            ["std", rest @ ..] => rest,
            all => all,
        };
        if path != ["os"] {
            continue;
        }
        let names = by_file.entry(d.span.file_id).or_default();
        if i.is_glob {
            names.glob = true;
        } else {
            names.module.push(i.alias.clone().unwrap_or_else(|| "os".to_string()));
        }
    }
    by_file
}

/// A project package of that name isn't the stdlib module.
fn is_project_package(result: &CheckResult, name: &str) -> bool {
    result.local_packages.iter().any(|p| p.path.last().is_some_and(|n| n == name))
}

/// The innermost function whose body holds `span`.
fn enclosing(functions: &[(String, &FnDecl)], span: Span) -> Option<String> {
    functions
        .iter()
        .filter(|(_, f)| f.span.file_id == span.file_id && f.span.start <= span.start && span.end <= f.span.end)
        .min_by_key(|(_, f)| f.span.end - f.span.start)
        .map(|(n, _)| n.clone())
}

/// `text` cut to `TEXT_WIDTH` characters.
fn cut(text: &str) -> String {
    if text.chars().count() <= TEXT_WIDTH {
        return text.to_string();
    }
    let head: String = text.chars().take(TEXT_WIDTH - 1).collect();
    format!("{head}…")
}

// ── Claims (DS5) ───────────────────────────────────────────────────────

/// What in a package's claims a change can weaken.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Held {
    Claim,
    /// A function in a claims source that isn't a claim: a generator or a
    /// shared check the claims call (type.claims/CL3).
    Helper,
    /// A `[claims]` entry given by `git`: a new `rev` or `branch` swaps
    /// every claim in it.
    Source,
}

impl Held {
    pub fn name(self) -> &'static str {
        match self {
            Held::Claim => "claim",
            Held::Helper => "helper",
            Held::Source => "source",
        }
    }
}

/// A claim, helper or git source as one revision has it.
pub struct Claim {
    /// Relative to the repository root.
    pub file: String,
    pub name: String,
    pub line: u32,
    pub held: Held,
    pub text: String,
    /// The package directory whose claims sources hold it, relative to the
    /// repository root.
    pub package: PathBuf,
}

/// What the packages at `packages` (directories relative to `base`) hold
/// in their claims: the functions of `claims.rk` and of `[claims]` entries
/// given by `path`, and the `[claims]` entries given by `git`. A file that
/// doesn't parse gives what it can.
pub fn claims_at(base: &Path, packages: &[PathBuf]) -> Vec<Claim> {
    let mut out = Vec::new();
    for package in packages {
        let dir = base.join(package);
        let mut files = vec![dir.join(rask_resolve::package::CLAIMS_FILE)];
        let manifest = dir.join("rask.toml");
        if let Ok(decl) = rask_manifest::load(&manifest) {
            let toml = std::fs::read_to_string(&manifest).unwrap_or_default();
            for c in &decl.claims {
                if let Some(path) = &c.path {
                    let at = dir.join(path);
                    if at.is_dir() {
                        files.extend(crate::collect_rk_files(&at).into_iter().map(PathBuf::from));
                    } else {
                        files.push(at);
                    }
                } else if let Some(git) = &c.git {
                    let pin = c.rev.as_deref().or(c.branch.as_deref()).unwrap_or("");
                    let quoted = format!("\"{}\"", c.name);
                    let line = toml.lines().position(|l| l.contains(&quoted)).map_or(0, |i| i as u32 + 1);
                    out.push(Claim {
                        file: relative(&manifest, base),
                        name: c.name.clone(),
                        line,
                        held: Held::Source,
                        text: format!("{git} {pin}"),
                        package: package.clone(),
                    });
                }
            }
        }
        for path in files {
            let Ok(src) = std::fs::read_to_string(&path) else { continue };
            let file = relative(&path, base);
            let lm = LineMap::new(&src);
            for (name, span, is_claim) in super::claims::declared_functions(&src) {
                out.push(Claim {
                    file: file.clone(),
                    name,
                    line: lm.line_of(span.start),
                    held: if is_claim { Held::Claim } else { Held::Helper },
                    text: src.get(span.start..span.end).unwrap_or("").to_string(),
                    package: package.clone(),
                });
            }
        }
    }
    out
}

fn relative(path: &Path, base: &Path) -> String {
    let base = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    path.strip_prefix(&base).unwrap_or(&path).to_string_lossy().replace('\\', "/")
}

// ── The comparison ─────────────────────────────────────────────────────

/// The sections of one diff.
#[derive(Default)]
pub struct Sections {
    /// `('-', line)` / `('+', line)` as `rask check` reports a stale API.
    pub api: Vec<(char, String)>,
    pub panics: Vec<Site>,
    pub unsafe_ops: Vec<Site>,
    /// With the package in `function`.
    pub reach: Vec<Site>,
    /// With `edited` or `removed`.
    pub claims: Vec<(Claim, &'static str)>,
}

impl Sections {
    pub fn is_empty(&self) -> bool {
        self.api.is_empty() && self.panics.is_empty() && self.unsafe_ops.is_empty() && self.reach.is_empty() && self.claims.is_empty()
    }
}

/// Compare. `then` is `None` when `<rev>` didn't check (DS6). `added` holds
/// the `(file, line)` a hunk adds; `code` the package directories whose
/// code a hunk edits.
pub fn compare(
    now: &Facts,
    then: Option<&Facts>,
    added: &BTreeSet<(String, u32)>,
    claims_now: Vec<Claim>,
    claims_then: Vec<Claim>,
    code: &BTreeSet<PathBuf>,
) -> Sections {
    let mut out = Sections {
        panics: new_sites(&now.panics, then.map(|t| t.panics.as_slice()), added),
        unsafe_ops: new_sites(&now.unsafe_ops, then.map(|t| t.unsafe_ops.as_slice()), added),
        ..Sections::default()
    };
    if let Some(then) = then {
        if let (Some(a), Some(b)) = (then.api.as_deref().or(Some("")), now.api.as_deref()) {
            out.api = rask_describe::api_file::diff(a, b);
        }
        for ((package, kind), site) in &now.reach {
            if !then.reach.contains_key(&(package.clone(), kind)) {
                out.reach.push(Site { function: package.clone(), ..site.clone() });
            }
        }
    }
    let mut now_by: HashMap<(PathBuf, Held, String), Claim> =
        claims_now.into_iter().map(|c| ((c.package.clone(), c.held, c.name.clone()), c)).collect();
    for old in claims_then {
        if !code.contains(&old.package) {
            continue;
        }
        match now_by.remove(&(old.package.clone(), old.held, old.name.clone())) {
            None => out.claims.push((old, "removed")),
            Some(new) if new.text != old.text => out.claims.push((new, "edited")),
            Some(_) => {}
        }
    }
    out.claims.sort_by(|(a, _), (b, _)| (&a.file, a.line, &a.name).cmp(&(&b.file, b.line, &b.name)));
    out
}

/// The sites of `now` that `then` doesn't have (DS2, DS3). Sites match on
/// kind and source text, wherever they are, so a moved, re-indented or
/// renamed function brings no new ones. Of several alike, the ones on added
/// lines are the new ones. Without `then`, every site on an added line is.
fn new_sites(now: &[Site], then: Option<&[Site]>, added: &BTreeSet<(String, u32)>) -> Vec<Site> {
    let is_added = |s: &Site| added.contains(&(s.file.clone(), s.line));
    let Some(then) = then else {
        return now.iter().filter(|s| is_added(s)).cloned().collect();
    };
    let mut left: HashMap<(&str, &str), usize> = HashMap::new();
    for s in then {
        *left.entry((s.kind, s.whole.as_str())).or_default() += 1;
    }
    let mut out = Vec::new();
    for on_added in [false, true] {
        for s in now.iter().filter(|s| is_added(s) == on_added) {
            match left.get_mut(&(s.kind, s.whole.as_str())) {
                Some(n) if *n > 0 => *n -= 1,
                _ => out.push(s.clone()),
            }
        }
    }
    out.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    out
}

/// The report text of the sections, a blank line between two.
pub fn render(s: &Sections, compared: bool) -> String {
    let mut out = String::new();
    let mut section = |title: &str, rows: Vec<String>| {
        if rows.is_empty() {
            return;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("{title}\n"));
        for r in rows {
            out.push_str(&format!("  {r}\n"));
        }
    };
    section("api: public API changed", s.api.iter().map(|(sign, l)| format!("{sign} {l}")).collect());
    section(
        "panics: added sites that end the task",
        s.panics.iter().map(|p| format!("{}:{}  {} — {}", p.file, p.line, p.function, p.text)).collect(),
    );
    section(
        "unsafe: added unsafe operations",
        s.unsafe_ops
            .iter()
            .map(|u| match u.function.is_empty() {
                true => format!("{}:{}  {} — {}", u.file, u.line, u.kind, u.text),
                false => format!("{}:{}  {} — {}: {}", u.file, u.line, u.function, u.kind, u.text),
            })
            .collect(),
    );
    if compared {
        section(
            "reach: the package's first use of the disk, the network, a subprocess or C",
            s.reach.iter().map(|r| format!("{}:{}  {} — {}", r.file, r.line, reach_word(r.kind), r.text)).collect(),
        );
    }
    section(
        "claims: edited in the same change as the code they check",
        s.claims
            .iter()
            .map(|(c, change)| {
                let what = match c.held {
                    Held::Claim => c.name.clone(),
                    Held::Helper => format!("helper {}", c.name),
                    Held::Source => format!("claims source {}", c.name),
                };
                format!("{}:{}  {what} — {change}", c.file, c.line)
            })
            .collect(),
    );
    out
}

fn reach_word(kind: &str) -> &str {
    match kind {
        "c" => "C",
        other => other,
    }
}

/// The JSON records (JS4), keyed by section.
pub fn json(s: &Sections) -> Vec<(&'static str, serde_json::Value)> {
    use serde_json::json;
    let api: Vec<_> = s
        .api
        .iter()
        .map(|(sign, text)| json!({"change": if *sign == '-' { "removed" } else { "added" }, "text": text}))
        .collect();
    let panics: Vec<_> = s
        .panics
        .iter()
        .map(|p| json!({"file": p.file, "line": p.line, "function": p.function, "kind": p.kind, "text": p.text}))
        .collect();
    let unsafe_ops: Vec<_> = s
        .unsafe_ops
        .iter()
        .map(|u| json!({"file": u.file, "line": u.line, "function": u.function, "category": u.kind, "text": u.text}))
        .collect();
    let reach: Vec<_> = s
        .reach
        .iter()
        .map(|r| json!({"file": r.file, "line": r.line, "package": r.function, "kind": r.kind, "text": r.text}))
        .collect();
    let claims: Vec<_> = s
        .claims
        .iter()
        .map(|(c, change)| json!({"file": c.file, "line": c.line, "kind": c.held.name(), "name": c.name, "change": change}))
        .collect();
    vec![
        ("api", api.into()),
        ("panics", panics.into()),
        ("unsafe", unsafe_ops.into()),
        ("reach", reach.into()),
        ("claims", claims.into()),
    ]
}
