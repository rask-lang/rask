// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `rask lint` (tool.lint).
//!
//! The syntactic rules read one file at a time. `idiom/inferred-signature`
//! (I4) needs the checker's copies, so each package (or loose file) under
//! the path is checked once and its findings join the file's report, where
//! `@allow` applies to them like any rule's. `--fix` writes the signatures
//! (FX1–FX4); `--strict` fails on warnings too (RS3).

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use colored::Colorize;
use rask_annotate::harden::{self, Edit, Hardening, Plan, Written};
use rask_compiler::CheckResult;

use crate::{collect_rk_files, output, Format};

const RULE: &str = rask_ast::allow_names::LintRule::IdiomInferredSignature.id();

pub struct LintArgs {
    pub path: String,
    pub format: Format,
    pub rules: Vec<String>,
    pub excludes: Vec<String>,
    pub fix: bool,
    pub strict: bool,
}

pub fn cmd_lint(args: LintArgs) {
    let p = Path::new(&args.path);
    let files: Vec<String> = if p.is_dir() { collect_rk_files(p) } else { vec![args.path.clone()] };
    if files.is_empty() {
        eprintln!("{}: no .rk files found in {}", output::error_label(), output::file_path(&args.path));
        process::exit(1);
    }
    let opts = || rask_lint::LintOpts { rules: args.rules.clone(), excludes: args.excludes.clone() };
    let semantic_on = rask_lint::rule_enabled(RULE, &opts());
    let human = args.format == Format::Human;

    let mut found: HashMap<PathBuf, Vec<rask_lint::LintDiagnostic>> = HashMap::new();
    let mut fixed = 0;
    let mut unchecked = 0;
    if semantic_on {
        let units = units(&files);
        let mut why_not: HashMap<(PathBuf, usize), String> = HashMap::new();
        if args.fix {
            for unit in &units {
                // Rounds until one writes nothing: a helper that passes its
                // parameters on gets its bound once its callee has one.
                // A unit that doesn't check is reported once, below.
                // Only the last round's reasons hold: offsets move as text is written.
                let mut last_why_not = HashMap::new();
                while let Some(checked) = check(unit) {
                    let outcome = fix_unit(unit, &checked, &files);
                    fixed += outcome.fixed;
                    last_why_not = outcome.why_not;
                    if outcome.fixed == 0 {
                        break;
                    }
                }
                why_not.extend(last_why_not);
            }
        }
        for (unit, result) in units.iter().zip(findings_all(&units, &files, &why_not)) {
            let Some(result) = result else {
                skipped(unit, human);
                unchecked += 1;
                continue;
            };
            for (file, d) in result {
                found.entry(file).or_default().push(d);
            }
        }
    }

    let mut total_errors = 0;
    let mut total_warnings = 0;
    let mut undecided = 0;
    for file in &files {
        let source = match fs::read_to_string(file) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{}: reading {}: {}", output::error_label(), output::file_path(file), e);
                continue;
            }
        };
        let semantic = found.remove(&canonical(Path::new(file))).unwrap_or_default();
        let report = rask_lint::lint_with(&source, file, opts(), semantic);
        total_errors += report.error_count;
        total_warnings += report.warning_count;
        undecided += report.diagnostics.iter().filter(|d| d.rule == RULE).count();
        match args.format {
            Format::Human => {
                for d in &report.diagnostics {
                    print_human(file, d);
                }
            }
            Format::Json => println!("{}", rask_lint::lint_json(&report)),
        }
    }

    if human {
        if args.fix {
            eprintln!("{fixed} fixed, {undecided} need{} a decision", if undecided == 1 { "s" } else { "" });
        }
        // A unit that doesn't type-check (a book page showing an error, a
        // file that needs a package from elsewhere) is said on the summary
        // line, so "no issues" never claims the rule looked at it.
        let skipped = if unchecked > 0 {
            format!(" ({unchecked} unit(s) didn't check, so `{RULE}` skipped them)")
        } else {
            String::new()
        };
        if total_errors == 0 && total_warnings == 0 {
            println!("{} No lint issues found{skipped}", output::status_pass());
        } else {
            eprintln!("{} {} error(s), {} warning(s){skipped}", output::status_fail(), total_errors, total_warnings);
        }
    }
    // Under --strict a unit the rule couldn't see fails the run: its
    // sketches weren't looked at.
    if total_errors > 0 || args.strict && (total_warnings > 0 || unchecked > 0) {
        process::exit(1);
    }
}

fn print_human(file: &str, d: &rask_lint::LintDiagnostic) {
    let severity = match d.severity {
        rask_lint::Severity::Error => "error".red().bold().to_string(),
        rask_lint::Severity::Warning => "warning".yellow().bold().to_string(),
    };
    eprintln!("{}[{}]: {}", severity, d.rule.dimmed(), d.message);
    eprintln!("  {} {}:{}", "-->".cyan(), output::file_path(file), d.location.line);
    eprintln!("   |");
    eprintln!(" {} | {}", d.location.line, d.location.source_line);
    eprintln!("   |");
    eprintln!("   = {}: {}", "fix".green().bold(), d.fix);
    eprintln!();
}

fn skipped(unit: &Path, human: bool) {
    if human {
        eprintln!(
            "{}: {} doesn't check, so `{RULE}` can't see its copies; `rask check` it first",
            "note".cyan().bold(),
            output::file_path(&unit.to_string_lossy())
        );
    }
}

/// What one check sees: a package root for files in a package, else the
/// loose file with its companion test file. A module with a `_test.rk`
/// beside it is checked through the test file, which takes the module in
/// too, so each finding comes from one check.
fn units(files: &[String]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for f in files {
        let unit = rask_compiler::find_project_root_from(f).unwrap_or_else(|| companion_test(Path::new(f)));
        if !out.contains(&unit) {
            out.push(unit);
        }
    }
    out
}

/// `foo_test.rk` for `foo.rk` when it exists, else the file itself.
fn companion_test(file: &Path) -> PathBuf {
    let test = file.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.ends_with("_test"))
        .map(|s| file.with_file_name(format!("{s}_test.rk")));
    match test {
        Some(t) if t.is_file() => t,
        _ => file.to_path_buf(),
    }
}

/// Each unit's findings, in order; None for a unit that doesn't check.
/// Units are independent, so they're checked on worker threads: a directory
/// of loose files is one check each.
fn findings_all(
    units: &[PathBuf],
    files: &[String],
    why_not: &HashMap<(PathBuf, usize), String>,
) -> Vec<Option<Vec<(PathBuf, rask_lint::LintDiagnostic)>>> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Vec<(PathBuf, rask_lint::LintDiagnostic)>>>> = Mutex::new((0..units.len()).map(|_| None).collect());
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(units.len());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            std::thread::Builder::new()
                // The checker recurses with the program; the default 2 MiB
                // thread stack is smaller than the main thread's.
                .stack_size(64 << 20)
                .spawn_scoped(scope, || loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(unit) = units.get(i) else { break };
                    let found = check(unit).map(|checked| findings(&checked, files, why_not));
                    results.lock().unwrap()[i] = found;
                })
                .expect("spawn lint worker");
        }
    });
    results.into_inner().unwrap()
}

fn check(unit: &Path) -> Option<CheckResult> {
    check_reporting(unit, &HashMap::new()).ok()
}

/// The unit's check result, or the first error it stops on. `overlay`
/// holds text to read in place of files on disk, by canonical path.
fn check_reporting(unit: &Path, overlay: &HashMap<PathBuf, String>) -> Result<CheckResult, String> {
    let config = crate::compiler_config(rask_compiler::CfgConfig::from_host(&rask_ast::Profile::debug(), vec![]));
    let out = rask_compiler::check_file_with_sources(&unit.to_string_lossy(), &config, overlay);
    let first_error = out.diagnostics.iter()
        .find(|d| matches!(d.severity, rask_diagnostics::Severity::Error))
        .map(|d| d.message.clone());
    match (out.result, first_error) {
        (Some(r), None) => Ok(r),
        (_, Some(e)) => Err(e),
        (None, None) => Err("the check stopped without saying why".to_string()),
    }
}

fn canonical(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Whether the file a finding is in was asked about, and its path.
fn asked(result: &CheckResult, file_id: u16, files: &[String]) -> Option<(PathBuf, String)> {
    let (path, source) = result.source_files.get(file_id as usize)?;
    let full = canonical(path);
    files.iter().any(|f| canonical(Path::new(f)) == full).then(|| (full, source.clone()))
}

/// I4's findings in the files asked about, minus those an `@allow` covers.
/// `why_not` holds why `--fix` left one alone, by file and offset.
fn findings(
    result: &CheckResult,
    files: &[String],
    why_not: &HashMap<(PathBuf, usize), String>,
) -> Vec<(PathBuf, rask_lint::LintDiagnostic)> {
    let mut out = Vec::new();
    for h in harden::harden(&result.decls, &result.typed) {
        let Some((path, source)) = asked(result, h.sig.span.file_id, files) else { continue };
        let at = h.sig.span.start;
        if rask_lint::is_allowed(&source, RULE, at) {
            continue;
        }
        let shown = rask_annotate::render_signature(&h.sig, &result.typed);
        let (message, fix) = match (&h.plan, why_not.get(&(path.clone(), at))) {
            (_, Some(why)) => (format!("`{}` needs a decision: {why}", h.sig.name), shown),
            (Plan::Decide(why), None) => (format!("`{}` needs a decision: {why}", h.sig.name), shown),
            (Plan::Write { tiers, generic }, None) => {
                let first = &tiers[0][0].header;
                let fix = if *generic {
                    format!("write `{first}`, or run `rask lint --fix`, which picks the bound that checks")
                } else {
                    format!("write `{first}`, or run `rask lint --fix`")
                };
                (format!("`{}` relies on an inferred signature ({shown})", h.sig.name), fix)
            }
        };
        out.push((path, rask_lint::LintDiagnostic::at(rask_ast::allow_names::LintRule::IdiomInferredSignature, rask_lint::Severity::Warning, message, fix, &source, at)));
    }
    out
}

/// The package's functions that rely on an inferred signature and aren't
/// `@allow`'d, as `(path, line, source line)`, for publish (`struct.build/PB9`).
/// None when the package doesn't check; publish's own build reports that.
pub fn inferred_signatures(root: &Path) -> Vec<(PathBuf, usize, String)> {
    let Some(result) = check(root) else { return Vec::new() };
    let mut out = Vec::new();
    for h in harden::harden(&result.decls, &result.typed) {
        let Some((path, source)) = result.source_files.get(h.sig.span.file_id as usize) else { continue };
        let at = h.sig.span.start;
        if rask_lint::is_allowed(source, RULE, at) {
            continue;
        }
        let line = source[..at].matches('\n').count() + 1;
        let start = source[..at].rfind('\n').map_or(0, |i| i + 1);
        let text = source[start..].lines().next().unwrap_or("").trim().to_string();
        out.push((path.clone(), line, text));
    }
    out.sort();
    out
}

struct FixOutcome {
    fixed: usize,
    /// Why a signature that had a plan wasn't written, by file and its
    /// offset after the fixes.
    why_not: HashMap<(PathBuf, usize), String>,
}

/// One function and the way of writing it that was picked.
#[derive(Clone, Copy)]
struct Chosen<'a> {
    h: &'a Hardening,
    way: &'a Written,
}

/// A rewritten file: its path, new text, and each edit's start with how
/// much it grew the text.
struct Rewritten {
    path: PathBuf,
    text: String,
    growth: Vec<(usize, isize)>,
}

/// The files `--fix` touches, as they were. A candidate is checked from
/// memory; nothing on disk changes until the final write.
struct Originals {
    files: HashMap<u16, (PathBuf, String)>,
}

impl Originals {
    fn try_check(&self, unit: &Path, chosen: &[Chosen], result: &CheckResult) -> Result<(), String> {
        let overlay = rewrite(chosen, result, &self.files)?
            .into_values()
            .map(|r| (r.path, r.text))
            .collect();
        check_reporting(unit, &overlay).map(|_| ())
    }
}

/// FX4: write every signature that keeps the unit checking, and none that
/// doesn't. A generic's bounds are tried least demanding first; the first
/// group with exactly one that checks wins.
fn fix_unit(unit: &Path, result: &CheckResult, files: &[String]) -> FixOutcome {
    let hardenings: Vec<Hardening> = harden::harden(&result.decls, &result.typed)
        .into_iter()
        .filter(|h| matches!(h.plan, Plan::Write { .. }))
        .filter(|h| match asked(result, h.sig.span.file_id, files) {
            Some((_, source)) => !rask_lint::is_allowed(&source, RULE, h.sig.span.start),
            None => false,
        })
        .collect();
    let mut outcome = FixOutcome { fixed: 0, why_not: HashMap::new() };
    if hardenings.is_empty() {
        return outcome;
    }
    let originals = Originals {
        files: hardenings.iter()
            .map(|h| h.sig.span.file_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|id| result.source_files.get(id as usize).map(|(p, s)| (id, (canonical(p), s.clone()))))
            .collect(),
    };
    let only_way = |h: &Hardening| matches!(&h.plan, Plan::Write { tiers, .. } if tiers.len() == 1 && tiers[0].len() == 1);

    // Every function with a single answer at once; most units stop here.
    let all: Vec<Chosen> = hardenings.iter().filter_map(|h| match &h.plan {
        Plan::Write { tiers, .. } => Some(Chosen { h, way: &tiers[0][0] }),
        Plan::Decide(_) => None,
    }).collect();
    let mut kept: Vec<Chosen> = Vec::new();
    let mut left: Vec<(&Hardening, String)> = Vec::new();
    if hardenings.iter().all(only_way) && originals.try_check(unit, &all, result).is_ok() {
        kept = all;
    } else {
        for h in &hardenings {
            let Plan::Write { tiers, .. } = &h.plan else { continue };
            let mut why = None;
            let mut chosen = None;
            for tier in tiers {
                let mut passing = Vec::new();
                for way in tier {
                    let mut trial = kept.clone();
                    trial.push(Chosen { h, way });
                    match originals.try_check(unit, &trial, result) {
                        Ok(()) => passing.push(way),
                        Err(e) => {
                            why.get_or_insert(e);
                        }
                    }
                }
                match passing.as_slice() {
                    [] => continue,
                    [one] => chosen = Some(*one),
                    several => {
                        let headers: Vec<String> = several.iter().map(|w| format!("`{}`", w.header)).collect();
                        why = Some(format!("{} all check; pick one", headers.join(" and ")));
                    }
                }
                break;
            }
            match chosen {
                Some(way) => kept.push(Chosen { h, way }),
                None => {
                    let why = why.unwrap_or_else(|| "no way of writing it checks".to_string());
                    let why = if why.ends_with("pick one") {
                        why
                    } else if only_way(h) {
                        format!("written out, its signature doesn't check: {why}")
                    } else {
                        let bounds = tiers.iter().flatten().map(|w| format!("`{}`", w.header)).collect::<Vec<_>>();
                        format!("none of {} checks: {why}", bounds.join(", "))
                    };
                    left.push((h, why));
                }
            }
        }
    }

    // Write what was kept, and say so.
    let texts = match rewrite(&kept, result, &originals.files) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{}: {e}", output::error_label());
            return outcome;
        }
    };
    for r in texts.values() {
        if let Err(e) = fs::write(&r.path, &r.text) {
            eprintln!("{}: writing {}: {}", output::error_label(), r.path.display(), e);
        }
    }
    // On stderr, so `--json` keeps stdout to the report. The line is in the
    // written text, past any import added above it.
    for c in &kept {
        let id = c.h.sig.span.file_id;
        let Some((path, source)) = result.source_files.get(id as usize) else { continue };
        let at = c.h.sig.span.start.min(source.len());
        let line = match texts.get(&id) {
            Some(r) => {
                let moved: isize = r.growth.iter().filter(|(s, _)| *s < at).map(|(_, g)| g).sum();
                let at = ((at as isize + moved) as usize).min(r.text.len());
                r.text[..at].matches('\n').count() + 1
            }
            None => source[..at].matches('\n').count() + 1,
        };
        eprintln!("{} {}:{}  {}", "fixed".green(), path.display(), line, c.way.header);
        outcome.fixed += 1;
    }
    for (h, why) in left {
        let id = h.sig.span.file_id;
        let Some((path, _)) = result.source_files.get(id as usize) else { continue };
        let at = h.sig.span.start;
        let moved: isize = texts.get(&id).map_or(0, |r| r.growth.iter().filter(|(s, _)| *s <= at).map(|(_, g)| g).sum());
        outcome.why_not.insert((canonical(path), (at as isize + moved) as usize), why);
    }
    outcome
}

/// The chosen ways applied to the original texts, each file's imports
/// added once. An edit whose text isn't where it says is refused, which
/// means the source changed under the check.
fn rewrite(
    chosen: &[Chosen],
    result: &CheckResult,
    originals: &HashMap<u16, (PathBuf, String)>,
) -> Result<HashMap<u16, Rewritten>, String> {
    let mut edits: HashMap<u16, Vec<Edit>> = HashMap::new();
    let mut imports: HashMap<u16, BTreeSet<String>> = HashMap::new();
    for c in chosen {
        let id = c.h.sig.span.file_id;
        edits.entry(id).or_default().extend(c.way.edits.iter().cloned());
        imports.entry(id).or_default().extend(c.way.imports.iter().cloned());
    }
    let mut out = HashMap::new();
    for (id, mut list) in edits {
        let (path, source) = originals.get(&id).ok_or_else(|| format!("file {id} wasn't read"))?;
        if let Some(e) = harden::import_edit(&imports[&id], id, &result.decls, source) {
            list.push(e);
        }
        list.dedup();
        // Last first, so earlier offsets still hold; at one offset, in the
        // order given.
        let mut order: Vec<usize> = (0..list.len()).collect();
        order.sort_by(|a, b| list[*b].start.cmp(&list[*a].start).then(b.cmp(a)));
        let mut text = source.clone();
        let mut growth = Vec::new();
        for i in order {
            let e = &list[i];
            if text.get(e.start..e.start + e.old.len()) != Some(e.old.as_str()) {
                return Err(format!("{} changed while it was being fixed", path.display()));
            }
            text.replace_range(e.start..e.start + e.old.len(), &e.new);
            growth.push((e.start, e.new.len() as isize - e.old.len() as isize));
        }
        out.insert(id, Rewritten { path: path.clone(), text, growth });
    }
    Ok(out)
}
