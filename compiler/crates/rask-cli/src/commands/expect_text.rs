// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The runner's half of `expect_text` (std.testing/T21–T23): showing a
//! mismatch as removed and added lines, failing an unwritten call the run
//! never reached, and `rask test --update` writing the actual text into the
//! source.
//!
//! The test binary reports each kept text as a record after its test's
//! result, naming the call by its site (`rask_mir::expect_text_site`). The
//! sites come from the AST the binary was built from, so a record maps back
//! to the call and its literal without reading source text again.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use colored::Colorize;
use rask_compiler::runners::ExpectTextSite;

use crate::output;

/// A text the binary kept: a mismatch, or an unwritten call it reached.
#[derive(Debug, Clone)]
pub struct Text {
    pub site: i64,
    /// The test called `expect_fail()`, so its texts aren't written (T23).
    pub expects_fail: bool,
    pub text: String,
}

/// Whether a record is a kept text rather than a test's result.
pub fn is_text_record(record: &str) -> bool {
    record.starts_with("{\"expect_text\":")
}

/// A record the binary writes for a kept text, read back. `None` for any
/// other record.
pub fn parse_text_record(record: &str) -> Option<Text> {
    if !is_text_record(record) {
        return None;
    }
    let site = super::run::parse_json_i64(record, "expect_text")?;
    let raw = super::run::parse_json_str(record, "text")?;
    Some(Text {
        site,
        expects_fail: record.contains("\"expects_fail\":true"),
        text: unescape(raw),
    })
}

/// JSON string unescaping with `\u` escapes, which the runtime writes for
/// control characters so every byte of a text survives.
fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    Some(ch) => out.push(ch),
                    None => {
                        out.push_str("\\u");
                        out.push_str(&hex);
                    }
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// The `expect_text` calls a test binary was built with, and the sources
/// they're in, indexed by file id.
#[derive(Default)]
pub struct Sites {
    pub sites: Vec<ExpectTextSite>,
    pub files: Vec<(PathBuf, String)>,
}

impl Sites {
    pub fn new(sites: Vec<ExpectTextSite>, files: Vec<(PathBuf, String)>) -> Self {
        Sites { sites, files }
    }

    fn site(&self, id: i64) -> Option<&ExpectTextSite> {
        self.sites.iter().find(|s| s.id == id)
    }

    /// `file:line` of a call, for messages.
    pub fn place(&self, site: &ExpectTextSite) -> String {
        match self.files.get(site.call.file_id as usize) {
            Some((path, src)) => {
                let line = rask_ast::LineMap::new(src).line_of(site.call.start);
                format!("{}:{line}", path.display())
            }
            None => "?".to_string(),
        }
    }

    /// Unwritten calls no record came back for: the run never reached them,
    /// and an unwritten call fails whether reached or not (T22).
    pub fn unreached_unwritten(&self, texts: &[Text]) -> Vec<&ExpectTextSite> {
        let seen: HashSet<i64> = texts.iter().map(|t| t.site).collect();
        self.sites.iter().filter(|s| s.expected.is_none() && !seen.contains(&s.id)).collect()
    }

    /// A kept text under its failed test: where the call is, then the
    /// expected and actual text as removed and added lines.
    pub fn print_mismatch(&self, text: &Text) {
        let Some(site) = self.site(text.site) else { return };
        let expected = site.expected.as_ref().map(|(_, t)| t.as_str());
        // The test's error already says what went wrong; this says where.
        println!("      {} {}", "at".dimmed(), output::file_path(&self.place(site)));
        for line in line_diff(expected.unwrap_or(""), &text.text, expected.is_some()) {
            println!("        {line}");
        }
    }

    /// Write each text into its call (T23). Returns the report, one line
    /// each, and whether every file that had a text to take was written.
    /// What isn't written is said: an unwritten call the run never reached
    /// (which fails its test anyway), and a text from a test that expects to
    /// fail.
    pub fn update(&self, texts: &[Text]) -> (Vec<String>, bool) {
        let mut lines = Vec::new();
        let mut ok = true;
        let mut by_file: HashMap<u16, Vec<(&ExpectTextSite, &str)>> = HashMap::new();
        for text in texts {
            let Some(site) = self.site(text.site) else { continue };
            if text.expects_fail {
                lines.push(format!(
                    "  {} {} {}",
                    "left alone".yellow(),
                    output::file_path(&self.place(site)),
                    "(its test calls expect_fail())".dimmed(),
                ));
                continue;
            }
            by_file.entry(site.call.file_id).or_default().push((site, &text.text));
        }
        for site in self.unreached_unwritten(texts) {
            lines.push(format!(
                "  {} {} {}",
                "left alone".yellow(),
                output::file_path(&self.place(site)),
                "(not written, and the run never reached it)".dimmed(),
            ));
        }

        let mut files: Vec<_> = by_file.into_iter().collect();
        files.sort_by_key(|(id, _)| *id);
        for (file_id, mut edits) in files {
            let Some((path, src)) = self.files.get(file_id as usize) else { continue };
            let shown = path.display().to_string();
            // A file changed since the build would take the text at the
            // wrong offsets.
            if std::fs::read_to_string(path).ok().as_ref() != Some(src) {
                lines.push(format!(
                    "{}: {} changed while the tests ran; not updating it",
                    output::error_label(),
                    output::file_path(&shown),
                ));
                ok = false;
                continue;
            }
            edits.sort_by_key(|(site, _)| site.call.start);
            let mut out = src.clone();
            for (site, text) in edits.iter().rev() {
                let (at, end, written) = insertion(src, site, text);
                out.replace_range(at..end, &written);
            }
            if let Err(e) = std::fs::write(path, out) {
                lines.push(format!("{}: writing {shown}: {e}", output::error_label()));
                ok = false;
                continue;
            }
            for (site, text) in &edits {
                lines.push(format!("  {} {}", "updated".green(), output::file_path(&self.place(site))));
                let old = &src[site.call.start..site.call.end];
                let (at, end, written) = insertion(src, site, text);
                let mut new = old.to_string();
                new.replace_range(at - site.call.start..end - site.call.start, &written);
                for line in line_diff(old, &new, true) {
                    lines.push(format!("      {line}"));
                }
            }
        }
        (lines, ok)
    }
}

/// Where the text goes in `src` and what's written there: the range the
/// written literal covers, or for an unwritten call an empty range before its
/// closing `)`.
fn insertion(src: &str, site: &ExpectTextSite, text: &str) -> (usize, usize, String) {
    let literal = quote(text);
    if let Some((span, _)) = &site.expected {
        return (span.start, span.end, literal);
    }
    let call = &src[site.call.start..site.call.end];
    let close = site.call.start + call.rfind(')').unwrap_or(call.len());
    let before = src[site.call.start..close].trim_end();
    let written = if before.ends_with(',') { format!(" {literal}") } else { format!(", {literal}") };
    let at = site.call.start + before.len();
    (at, at, written)
}

/// The literal that reads back as exactly `text` (T23): `"…"` for one line
/// with nothing a plain string would read as an escape or a hole, otherwise
/// a raw string with more `#` than any run of `"#…` in the text.
pub fn quote(text: &str) -> String {
    if text.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return escaped(text);
    }
    if !text.contains(['"', '{', '}', '\\', '\n']) {
        return format!("\"{text}\"");
    }
    let mut hashes = 1;
    while text.contains(&format!("\"{}", "#".repeat(hashes))) {
        hashes += 1;
    }
    let h = "#".repeat(hashes);
    format!("r{h}\"{text}\"{h}")
}

/// `text` as a plain literal with every special character escaped: used when
/// the text holds a control character a raw literal would put in the source
/// as an invisible byte.
fn escaped(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            '"' | '\\' | '{' | '}' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Lines of `old` and `new` as a unified diff: kept lines with two spaces,
/// removed with `-`, added with `+`. With `show_old` false there is nothing
/// to remove: every line of `new` is added.
fn line_diff(old: &str, new: &str, show_old: bool) -> Vec<String> {
    let a: Vec<&str> = if show_old { old.split('\n').collect() } else { Vec::new() };
    let b: Vec<&str> = new.split('\n').collect();
    // Longest common subsequence over lines; texts here are a screenful.
    let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            out.push(format!("  {}", a[i]).dimmed().to_string());
            i += 1;
            j += 1;
        } else if i < a.len() && (j == b.len() || lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push(format!("- {}", a[i]).red().to_string());
            i += 1;
        } else {
            out.push(format!("+ {}", b[j]).green().to_string());
            j += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_takes_plain_quotes() {
        assert_eq!(quote("ok: 3 items"), "\"ok: 3 items\"");
        assert_eq!(quote(""), "\"\"");
    }

    #[test]
    fn quotes_braces_backslashes_and_lines_take_a_raw_string_it_cannot_close() {
        assert_eq!(quote("a {b}"), "r#\"a {b}\"#");
        assert_eq!(quote("x\ny"), "r#\"x\ny\"#");
        assert_eq!(quote("say \"#hi\""), "r##\"say \"#hi\"\"##");
        assert_eq!(quote("c:\\dir"), "r#\"c:\\dir\"#");
    }

    #[test]
    fn a_control_character_takes_an_escaped_string() {
        assert_eq!(quote("a\rb {c}\n\u{1}"), "\"a\\rb \\{c\\}\\n\\u{1}\"");
        assert_eq!(quote("tab\there"), "\"tab\there\"");
    }

    #[test]
    fn a_text_record_reads_back_every_byte() {
        let t = parse_text_record(r#"{"expect_text":4294967301,"expects_fail":false,"text":"a\n\u0001\"b\""}"#).unwrap();
        assert_eq!(t.site, (1 << 32) | 5);
        assert!(!t.expects_fail);
        assert_eq!(t.text, "a\n\u{1}\"b\"");
        assert!(parse_text_record(r#"{"name":"x","passed":true}"#).is_none());
    }
}
