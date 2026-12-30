// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Go-to-definition, find-references and rename, answered by `rask-navigate`
//! so the editor and `rask def`/`refs`/`rename` agree (tool.navigate).
//!
//! Each request checks the whole project holding the document, with the
//! unsaved text of every open document in place of the file on disk, so a
//! use in another file is found and the offsets match what the editor shows.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rask_ast::Span;
use rask_compiler::{check_file_with_sources, CfgConfig, CheckResult, CompilerConfig};
use rask_navigate::{Index, RenameError, RenameOptions, Target};
use tower_lsp::lsp_types::*;

use crate::convert::LineIndex;

/// The checked project and the symbols written under the cursor.
struct AtCursor {
    result: CheckResult,
    index: Index,
    entry: String,
    targets: Vec<Target>,
}

/// Check the project holding `uri` with `source` as its text and `open`'s
/// documents as theirs, and find what is written at `position`. `Err` says
/// why there's no answer.
fn at_cursor(uri: &Url, source: &str, open: &[(Url, String)], position: Position) -> Result<AtCursor, String> {
    let path = uri.to_file_path().map_err(|_| format!("{uri} isn't a file"))?;
    let canonical = |p: PathBuf| p.canonicalize().unwrap_or(p);
    let mut overlay: HashMap<PathBuf, String> = open
        .iter()
        .filter_map(|(u, text)| Some((canonical(u.to_file_path().ok()?), text.clone())))
        .collect();
    overlay.insert(canonical(path.clone()), source.to_string());
    let entry = path.to_string_lossy().into_owned();
    let out = check_file_with_sources(&entry, &config(), &overlay);
    let Some(result) = out.result else {
        return Err(format!("the project doesn't check: {}", first_error(&out)));
    };
    let index = Index::build(&result);
    let file = index.file_id(&path).ok_or_else(|| format!("{} isn't part of the project", path.display()))?;
    let offset = LineIndex::new(source).position_to_offset(source, position);
    let targets = index.symbols_at(file, offset);
    Ok(AtCursor { result, index, entry, targets })
}

fn config() -> CompilerConfig {
    CompilerConfig::new(CfgConfig::from_host(&rask_ast::Profile::debug(), vec![]))
}

fn location(result: &CheckResult, span: Span) -> Option<Location> {
    let (path, src) = result.source_files.get(span.file_id as usize)?;
    let uri = Url::from_file_path(path).ok()?;
    Some(Location { uri, range: LineIndex::new(src).span_to_range(src, span) })
}

pub fn goto_definition(uri: &Url, source: &str, open: &[(Url, String)], position: Position, root_uri: Option<&Url>) -> Option<GotoDefinitionResponse> {
    let at = at_cursor(uri, source, open, position).ok()?;
    // A shorthand names two symbols; the editor offers both.
    let mut found = Vec::new();
    for t in &at.targets {
        if let Some(item) = at.index.items.get(t) {
            found.extend(location(&at.result, item.def));
        } else if let Some(name) = at.index.externals.get(t) {
            found.extend(stdlib_location(name, root_uri));
        }
    }
    match found.len() {
        0 => None,
        1 => Some(GotoDefinitionResponse::Scalar(found.remove(0))),
        _ => Some(GotoDefinitionResponse::Array(found)),
    }
}

pub fn references(uri: &Url, source: &str, open: &[(Url, String)], position: Position, include_declaration: bool) -> Option<Vec<Location>> {
    let at = at_cursor(uri, source, open, position).ok()?;
    let mut family = Vec::new();
    for t in &at.targets {
        family.extend(at.index.family(*t));
    }
    let uses = at.index.uses_of(&family);
    Some(
        uses.into_iter()
            .filter(|o| include_declaration || !o.definition)
            .filter_map(|o| location(&at.result, o.span))
            .collect(),
    )
}

/// The edits renaming the symbol at `position` to `new_name`, or why it was
/// refused (NV14–NV18). Each changed file is replaced whole: the rename
/// works on file text and checks the result, so that is what it hands back.
pub fn rename(uri: &Url, source: &str, open: &[(Url, String)], position: Position, new_name: &str) -> Result<WorkspaceEdit, String> {
    let at = at_cursor(uri, source, open, position)?;
    let target = match at.targets.as_slice() {
        [t] => *t,
        [] => return Err("no symbol is written here".to_string()),
        ts => {
            let names: Vec<String> = ts.iter().map(|t| format!("`{}`", at.index.display(*t))).collect();
            return Err(format!(
                "this shorthand names {}; rename one where it is written alone",
                names.join(" and ")
            ));
        }
    };
    let renamed = rask_navigate::rename(&at.result, &at.index, target, new_name, &at.entry, &config(), RenameOptions::default())
        .map_err(|e| match e {
            RenameError::Refused(m) | RenameError::Bindings(m) => m,
            RenameError::Check(out) => {
                format!("renaming to `{new_name}` leaves the project failing to check: {}", first_error(&out))
            }
        })?;
    let mut changes = HashMap::new();
    for f in renamed.files {
        let Ok(file_uri) = Url::from_file_path(&f.path) else { continue };
        changes.insert(file_uri, vec![TextEdit::new(whole(&f.before), f.after)]);
    }
    Ok(WorkspaceEdit { changes: Some(changes), document_changes: None, change_annotations: None })
}

fn first_error<T>(out: &rask_compiler::PipelineOutput<T>) -> String {
    out.diagnostics.iter().find(|d| d.severity == rask_diagnostics::Severity::Error).map(|d| d.message.clone()).unwrap_or_default()
}

/// The range covering all of `text`.
fn whole(text: &str) -> Range {
    let index = LineIndex::new(text);
    Range::new(Position::new(0, 0), index.offset_to_position(text, text.len()))
}

/// A stdlib item's declaration in its stub file under the workspace root.
/// `name` is as `rask-navigate` prints it: `println`, `Vec`, `Vec.push`.
fn stdlib_location(name: &str, root_uri: Option<&Url>) -> Option<Location> {
    let reg = rask_stdlib::StubRegistry::load();
    let (source_file, span) = match name.rsplit_once('.') {
        Some((ty, method)) => {
            let m = reg.lookup_method(ty, method)?;
            (&m.source_file, m.span)
        }
        None => match reg.get_type(name) {
            Some(ts) => (&ts.source_file, ts.span),
            None => {
                let f = reg.functions().iter().find(|f| f.name == name)?;
                (&f.source_file, f.span)
            }
        },
    };
    let (start_line, start_col) = reg.offset_to_lsp_position(source_file, span.start)?;
    let (end_line, end_col) = reg.offset_to_lsp_position(source_file, span.end)?;
    let root = root_uri?.to_file_path().ok()?;
    let uri = Url::from_file_path(Path::new(&root).join(source_file)).ok()?;
    Some(Location {
        uri,
        range: Range::new(Position::new(start_line, start_col), Position::new(end_line, end_col)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The walker project from rask-cli's navigate tests, copied so a test
    /// can't write into the repo.
    fn walker(tag: &str) -> (PathBuf, String) {
        rask_manifest::install();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../rask-cli/tests/fixtures/navigate/walker");
        let dir = std::env::temp_dir().join(format!("rask_lsp_nav_{}_{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for entry in std::fs::read_dir(src).unwrap().flatten() {
            std::fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
        }
        let main = dir.join("main.rk");
        let source = std::fs::read_to_string(&main).unwrap();
        (main, source)
    }

    /// LSP positions are 0-based.
    fn at(line: u32, col: u32) -> Position {
        Position::new(line - 1, col - 1)
    }

    #[test]
    fn references_match_the_command() {
        let (main, source) = walker("refs");
        let uri = Url::from_file_path(&main).unwrap();
        // `w.step` on line 42: the field, with its declaration.
        let locs = references(&uri, &source, &[], at(42, 15), true).unwrap();
        let lines: Vec<u32> = locs.iter().map(|l| l.range.start.line + 1).collect();
        assert_eq!(lines, [5, 15, 26, 30, 42]);
        let without = references(&uri, &source, &[], at(42, 15), false).unwrap();
        assert_eq!(without.len(), 4);
    }

    #[test]
    fn unsaved_text_is_what_gets_navigated() {
        let (main, source) = walker("unsaved");
        let uri = Url::from_file_path(&main).unwrap();
        // Two lines added above everything, not saved.
        let edited = format!("\n\n{source}");
        let def = goto_definition(&uri, &edited, &[], at(44, 15), None).unwrap();
        let GotoDefinitionResponse::Scalar(loc) = def else { panic!("{def:?}") };
        assert_eq!(loc.range.start, at(7, 12));
    }

    #[test]
    fn a_shorthand_offers_both_definitions_and_refuses_rename() {
        let (main, source) = walker("shorthand");
        let uri = Url::from_file_path(&main).unwrap();
        let def = goto_definition(&uri, &source, &[], at(26, 19), None).unwrap();
        let GotoDefinitionResponse::Array(locs) = def else { panic!("{def:?}") };
        assert_eq!(locs.len(), 2);
        let err = rename(&uri, &source, &[], at(26, 19), "n").unwrap_err();
        assert!(err.contains("shorthand"), "{err}");
    }

    #[test]
    fn rename_replaces_each_changed_file() {
        let (main, source) = walker("rename");
        let uri = Url::from_file_path(&main).unwrap();
        let edit = rename(&uri, &source, &[], at(13, 19), "Stepper").unwrap();
        let edits = &edit.changes.unwrap()[&uri];
        assert_eq!(edits.len(), 1);
        assert!(edits[0].new_text.contains("Walker implements Stepper {"));
        assert!(rename(&uri, &source, &[], at(42, 15), "pos").unwrap_err().contains("failing to check"));
    }
    #[test]
    fn other_open_documents_count_with_their_unsaved_text() {
        let (main, source) = walker("open");
        let uri = Url::from_file_path(&main).unwrap();
        // On disk `extra.rk` doesn't use `make`; the editor's copy does.
        let extra = main.with_file_name("extra.rk");
        std::fs::write(&extra, "// SPDX-License-Identifier: (MIT OR Apache-2.0)\nfunc far() -> i32 {\n    return 0\n}\n").unwrap();
        let extra_uri = Url::from_file_path(&extra).unwrap();
        let unsaved = "// SPDX-License-Identifier: (MIT OR Apache-2.0)\nfunc far() -> i32 {\n    return make(1).step\n}\n";
        // On disk `fixed.rk` doesn't check; the editor's copy, which the
        // rename doesn't touch, does.
        let fixed = main.with_file_name("fixed.rk");
        std::fs::write(&fixed, "// SPDX-License-Identifier: (MIT OR Apache-2.0)\nfunc g() -> i32 {\n    return nope\n}\n").unwrap();
        let fixed_text = "// SPDX-License-Identifier: (MIT OR Apache-2.0)\nfunc g() -> i32 {\n    return 1\n}\n";
        let open = [
            (extra_uri.clone(), unsaved.to_string()),
            (Url::from_file_path(&fixed).unwrap(), fixed_text.to_string()),
        ];
        let locs = references(&uri, &source, &open, at(37, 13), false).unwrap();
        assert!(locs.iter().any(|l| l.uri == extra_uri && l.range.start == at(3, 12)), "{locs:?}");
        let edit = rename(&uri, &source, &open, at(37, 13), "build").unwrap();
        let edits = &edit.changes.unwrap()[&extra_uri];
        assert!(edits[0].new_text.contains("return build(1).step"), "{}", edits[0].new_text);
    }
}
