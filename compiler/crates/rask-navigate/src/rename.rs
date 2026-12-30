// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `rask rename` (tool.navigate/NV11–NV18): edit every written use of a
//! symbol, check the result in memory, and confirm each edited name still
//! means what it meant.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use rask_ast::Span;
use rask_compiler::{check_file_with_sources, CheckResult, CompilerConfig, PipelineOutput};

use crate::{is_ident, Index, Kind, Target};

#[derive(Default, Clone, Copy)]
pub struct RenameOptions {
    /// NV13: keep the old encoded key with `@rename("old")`.
    pub keep_wire: bool,
}

/// One file the rename changes.
pub struct FileEdit {
    pub path: PathBuf,
    pub before: String,
    pub after: String,
}

pub struct Renamed {
    pub files: Vec<FileEdit>,
    /// The renamed project, checked.
    pub result: CheckResult,
    /// Things the diff can't show, such as an encoded key changing (NV13).
    pub notes: Vec<String>,
    /// Some renamed symbol is public, so `rask.api` changes (NV12).
    pub public: bool,
}

pub enum RenameError {
    /// NV14–NV16: nothing was edited.
    Refused(String),
    /// NV17: the edited project doesn't check.
    Check(PipelineOutput<CheckResult>),
    /// NV18: a name now means something else.
    Bindings(String),
}

/// A replacement in one file, and where the renamed name and the name it
/// shares a shorthand with end up inside it.
struct Edit {
    file: u16,
    start: usize,
    end: usize,
    text: String,
    /// Where the renamed name sits within `text`.
    renamed_at: Option<std::ops::Range<usize>>,
    /// Where the other name of an expanded shorthand sits within `text`.
    other_at: Option<std::ops::Range<usize>>,
}

pub fn rename(
    result: &CheckResult,
    ix: &Index,
    target: Target,
    new: &str,
    entry: &str,
    config: &CompilerConfig,
    opts: RenameOptions,
) -> Result<Renamed, RenameError> {
    let refuse = |m: String| Err(RenameError::Refused(m));
    let Some(item) = ix.items.get(&target) else {
        return refuse(format!("`{}` is declared outside this project, so it can't be renamed here", ix.display(target)));
    };
    if !is_ident(new) || rask_ast::token::KEYWORDS.iter().any(|(_, k)| *k == new) {
        return refuse(format!("`{new}` is not a name: it must be an identifier and not a keyword"));
    }
    if item.name == new {
        return refuse(format!("`{}` is already named `{new}`", item.qualified()));
    }
    if let Some(g) = ix.group(target) {
        if g.external {
            return refuse(format!(
                "`{}` implements `{}.{}`, which is declared outside this project; renaming it would rename that too",
                item.qualified(),
                g.interface,
                g.method
            ));
        }
        if g.duck {
            return refuse(format!(
                "`{}.{}` belongs to a duck interface: the types that satisfy it aren't declared, so their methods can't be found",
                g.interface, g.method
            ));
        }
    }
    let family = ix.family(target);
    for t in &family {
        if let Some(span) = ix.unwritten.get(t) {
            let (line, _) = line_col(source(result, span.file_id), span.start);
            return refuse(format!(
                "`{}` is used at {}:{line} without its name being written there (an operator or a desugared call), so that use can't be edited",
                ix.display(*t),
                path_of(ix, span.file_id)
            ));
        }
        if !ix.items.contains_key(t) {
            return refuse(format!("`{}` is declared outside this project, so it can't be renamed here", ix.display(*t)));
        }
    }

    // ---- edits (NV11, NV13) ----
    let old = item.name.as_str();
    let uses = ix.uses_of(&family);
    let mut edits: Vec<Edit> = Vec::new();
    for o in &uses {
        let s = o.span;
        if edits.iter().any(|e| e.file == s.file_id && e.start == s.start) {
            continue;
        }
        let sharing = ix
            .occurrences
            .iter()
            .find(|x| x.span.file_id == s.file_id && x.span.start == s.start && x.span.end == s.end && !family.contains(&x.target));
        let edit = match sharing {
            None => Edit { file: s.file_id, start: s.start, end: s.end, text: new.to_string(), renamed_at: Some(0..new.len()), other_at: None },
            Some(other) => {
                let renaming_field = matches!(ix.items.get(&o.target).map(|i| i.kind), Some(Kind::Field));
                let other_is_field = matches!(ix.items.get(&other.target).map(|i| i.kind), Some(Kind::Field));
                // A shorthand that declares its binding is a pattern, spelled
                // `field as binding`; otherwise it's a literal or call,
                // `field: value`.
                let sep = if o.definition || other.definition { " as " } else { ": " };
                if renaming_field || !other_is_field {
                    // `Walker(step)` → `Walker(stride: step)` / `Walker(stride as step)`
                    Edit {
                        file: s.file_id,
                        start: s.start,
                        end: s.end,
                        text: format!("{new}{sep}{old}"),
                        renamed_at: Some(0..new.len()),
                        other_at: Some(new.len() + sep.len()..new.len() + sep.len() + old.len()),
                    }
                } else {
                    // `Walker(step)` → `Walker(step: n)` / `Walker(step as n)`
                    Edit {
                        file: s.file_id,
                        start: s.start,
                        end: s.end,
                        text: format!("{old}{sep}{new}"),
                        renamed_at: Some(old.len() + sep.len()..old.len() + sep.len() + new.len()),
                        other_at: Some(0..old.len()),
                    }
                }
            }
        };
        edits.push(edit);
    }

    let mut notes = Vec::new();
    for t in &family {
        let i = &ix.items[t];
        if !matches!(i.kind, Kind::Field | Kind::Variant) || !i.encoded_key {
            continue;
        }
        if opts.keep_wire {
            let src = source(result, i.def.file_id);
            let line_start = src[..i.def.start].rfind('\n').map_or(0, |n| n + 1);
            let indent: String = src[line_start..].chars().take_while(|c| *c == ' ' || *c == '\t').collect();
            edits.push(Edit {
                file: i.def.file_id,
                start: line_start,
                end: line_start,
                text: format!("{indent}@rename(\"{old}\")\n"),
                renamed_at: None,
                other_at: None,
            });
        } else {
            notes.push(format!(
                "`{}` is also its encoded key, so data encoded with `\"{old}\"` won't decode as `\"{new}\"`; `--keep-wire` keeps the old key",
                i.qualified()
            ));
        }
    }
    edits.sort_by_key(|e| (e.file, e.start, e.end));

    // ---- apply ----
    let mut by_file: HashMap<u16, Vec<&Edit>> = HashMap::new();
    for e in &edits {
        by_file.entry(e.file).or_default().push(e);
    }
    let mut files = Vec::new();
    // The re-check reads every file as the first check saw it (an editor's
    // unsaved text included), with the edited ones replaced.
    let mut in_memory: HashMap<PathBuf, String> = result
        .source_files
        .iter()
        .map(|(p, s)| (p.canonicalize().unwrap_or_else(|_| p.clone()), s.clone()))
        .collect();
    let mut file_ids: Vec<u16> = by_file.keys().copied().collect();
    file_ids.sort();
    for f in file_ids {
        let before = source(result, f).to_string();
        let mut after = String::with_capacity(before.len());
        let mut at = 0;
        for e in &by_file[&f] {
            after.push_str(&before[at..e.start]);
            after.push_str(&e.text);
            at = e.end;
        }
        after.push_str(&before[at..]);
        let path = ix.files[&f].clone();
        let key = path.canonicalize().unwrap_or_else(|_| path.clone());
        in_memory.insert(key, after.clone());
        files.push(FileEdit { path, before, after });
    }

    // ---- NV17 ----
    let out = check_file_with_sources(entry, config, &in_memory);
    if out.has_errors() || out.result.is_none() {
        return Err(RenameError::Check(out));
    }
    let new_result = out.result.unwrap();
    let new_ix = Index::build(&new_result);

    // ---- NV18 ----
    let shift = Shift { edits: &edits };
    let key = |ix: &Index, s: Span| (ix.files.get(&s.file_id).cloned(), s.start, s.end);
    let new_span_of_def = |t: Target| -> Span {
        let d = ix.items[&t].def;
        shift.renamed(d).unwrap_or_else(|| shift.span(d))
    };
    let target_at = |span: Span| -> Option<Target> {
        let want = key(ix, span);
        new_ix.occurrences.iter().find(|o| o.definition && key(&new_ix, o.span) == want).map(|o| o.target)
    };
    let mut new_family = Vec::new();
    for t in &family {
        match target_at(new_span_of_def(*t)) {
            Some(n) => new_family.push(n),
            None => return Err(RenameError::Bindings(format!("`{}` can't be found after the rename", ix.display(*t)))),
        }
    }
    let expected: BTreeSet<_> =
        uses.iter().map(|o| key(ix, shift.renamed(o.span).unwrap_or_else(|| shift.span(o.span)))).collect();
    let actual: BTreeSet<_> = new_ix.uses_of(&new_family).iter().map(|o| key(&new_ix, o.span)).collect();
    if let Some(k) = expected.symmetric_difference(&actual).next() {
        let gained = actual.contains(k);
        let (path, start, _) = k;
        let src = path.as_ref().and_then(|p| new_result.source_files.iter().find(|(q, _)| q == p)).map(|(_, s)| s.as_str()).unwrap_or("");
        let (line, col) = line_col(src, *start);
        let path = path.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        return Err(RenameError::Bindings(if gained {
            format!("{path}:{line}:{col} names something else now, and would refer to the renamed `{new}` (it shadows or is shadowed)")
        } else {
            format!("{path}:{line}:{col} no longer refers to the renamed `{new}` (another `{new}` is in scope there)")
        }));
    }
    // The other half of an expanded shorthand still names what it named.
    for o in &ix.occurrences {
        if family.contains(&o.target) {
            continue;
        }
        let Some(new_span) = shift.other(o.span) else { continue };
        let Some(def) = ix.items.get(&o.target).map(|i| i.def) else { continue };
        let want_def = key(ix, shift.other(def).unwrap_or_else(|| shift.span(def)));
        let ok = new_ix.occurrences.iter().any(|n| {
            key(&new_ix, n.span) == key(ix, new_span)
                && new_ix.items.get(&n.target).is_some_and(|i| key(&new_ix, i.def) == want_def)
        });
        if !ok {
            let (line, col) = line_col(source(result, o.span.file_id), o.span.start);
            return Err(RenameError::Bindings(format!(
                "{}:{line}:{col}: `{}` no longer refers to what it did",
                path_of(ix, o.span.file_id),
                ix.display(o.target)
            )));
        }
    }

    let public = family.iter().any(|t| ix.items[t].is_pub);
    Ok(Renamed { files, result: new_result, notes, public })
}

/// Where an offset in the old source lands in the new.
struct Shift<'a> {
    edits: &'a [Edit],
}

impl Shift<'_> {
    fn pos(&self, file: u16, pos: usize) -> usize {
        let mut out = pos as isize;
        for e in self.edits.iter().filter(|e| e.file == file && e.end <= pos) {
            out += e.text.len() as isize - (e.end - e.start) as isize;
        }
        out as usize
    }

    fn span(&self, s: Span) -> Span {
        Span { start: self.pos(s.file_id, s.start), end: self.pos(s.file_id, s.end), ..s }
    }

    fn edit_at(&self, s: Span) -> Option<&Edit> {
        self.edits.iter().find(|e| e.file == s.file_id && e.start == s.start && e.end == s.end && e.end > e.start)
    }

    /// The renamed name written where `s` was edited.
    fn renamed(&self, s: Span) -> Option<Span> {
        let e = self.edit_at(s)?;
        self.within(s, e, e.renamed_at.clone()?)
    }

    /// The other name of a shorthand expanded at `s`.
    fn other(&self, s: Span) -> Option<Span> {
        let e = self.edit_at(s)?;
        self.within(s, e, e.other_at.clone()?)
    }

    fn within(&self, s: Span, e: &Edit, r: std::ops::Range<usize>) -> Option<Span> {
        let base = self.pos(s.file_id, e.start);
        Some(Span { start: base + r.start, end: base + r.end, ..s })
    }
}

fn source(result: &CheckResult, file: u16) -> &str {
    result.source_files.get(file as usize).map_or("", |(_, s)| s.as_str())
}

fn path_of(ix: &Index, file: u16) -> String {
    ix.files.get(&file).map(|p| p.display().to_string()).unwrap_or_default()
}

/// 1-based line and column (in characters) of a byte offset.
pub fn line_col(src: &str, offset: usize) -> (usize, usize) {
    let before = &src[..offset.min(src.len())];
    let line = before.matches('\n').count() + 1;
    let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    (line, col)
}
