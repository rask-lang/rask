// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Which file a `Span` came from.
//!
//! `Span` has carried a `file_id` for a long time and the parser fills it in per
//! file, but nothing on the rendering side could read it — the formatter took a
//! single source string, so every span in a package was resolved against
//! whichever file the caller happened to pass. Real errors landed on the wrong
//! file at impossible columns, and fixes aimed at span *propagation* never
//! changed the output because propagation was already correct.
//!
//! This is the missing half: the lookup a `file_id` resolves through.
//!
//! Ids must be assigned the same way the parser assigns them — see
//! `SourceMap::push`.
//!
//! The back half reads it too: a panic, an error's origin and the debug line
//! table all say where a span is, and a package is several files.

use crate::{LineMap, Span};

/// One source file: its display name, its text, and the line index for it.
#[derive(Clone)]
pub struct SourceFile {
    pub name: String,
    pub text: String,
    pub line_map: LineMap,
}

/// `file_id` → source, indexed positionally.
#[derive(Default, Clone)]
pub struct SourceMap {
    files: Vec<SourceFile>,
}

impl SourceMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a file and return the id it was given.
    ///
    /// Ids are positional, so files must be pushed in exactly the order the
    /// parser numbered them. In particular the parser advances its counter only
    /// for files that lex *and* parse, so a file that failed either step must be
    /// skipped here too — pushing it anyway shifts every later id by one and
    /// silently mis-attributes the rest of the package.
    pub fn push(&mut self, name: impl Into<String>, text: impl Into<String>) -> u16 {
        let text = text.into();
        let line_map = LineMap::new(&text);
        self.files.push(SourceFile { name: name.into(), text, line_map });
        (self.files.len() - 1) as u16
    }

    /// Register a file at a specific id, growing the table if needed.
    ///
    /// The stdlib's stubs are parsed separately from the user's package, so
    /// their ids can't come from the same running counter. They take a reserved
    /// range instead (`rask_stdlib::STDLIB_FILE_ID_BASE`), and this is how a
    /// sparse table gets filled.
    pub fn insert_at(&mut self, file_id: u16, name: impl Into<String>, text: impl Into<String>) {
        let idx = file_id as usize;
        while self.files.len() <= idx {
            self.files.push(SourceFile {
                name: String::new(),
                text: String::new(),
                line_map: LineMap::new(""),
            });
        }
        let text = text.into();
        let line_map = LineMap::new(&text);
        self.files[idx] = SourceFile { name: name.into(), text, line_map };
    }

    /// The file for an id, or `None` when the id was never registered — which
    /// includes the placeholder rows `insert_at` leaves behind.
    pub fn get(&self, file_id: u16) -> Option<&SourceFile> {
        self.files
            .get(file_id as usize)
            .filter(|f| !f.name.is_empty())
    }

    /// Where a span starts: its file's name, line and column (1-based).
    /// `None` for a file this map doesn't hold, such as the stdlib's.
    pub fn locate(&self, span: Span) -> Option<(&str, u32, u32)> {
        let file = self.get(span.file_id)?;
        let (line, col) = file.line_map.offset_to_line_col(&file.text, span.start);
        Some((file.name.as_str(), line, col))
    }

    /// The registered files with their ids, in id order.
    pub fn files(&self) -> impl Iterator<Item = (u16, &SourceFile)> {
        self.files.iter().enumerate().filter(|(_, f)| !f.name.is_empty()).map(|(i, f)| (i as u16, f))
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }
}
