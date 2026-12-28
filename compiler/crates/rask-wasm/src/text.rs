// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! What the playground shows, as text: HTML escaping, diagnostics' colours,
//! and the test and benchmark reports read from a run's output.

/// Make one character safe to put in HTML.
///
/// Everything that did *not* come from this crate has to be escaped on the way
/// out, or a `Vec<i32>` in a message becomes an element and a `<script>` in
/// one becomes a script. The program's code travels in a shared URL, so that
/// is someone else's page, not only your own.
fn push_escaped(out: &mut String, ch: char) {
    match ch {
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '&' => out.push_str("&amp;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        _ => out.push(ch),
    }
}

/// Escape a whole string for `innerHTML`.
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        push_escaped(&mut out, ch);
    }
    out
}

/// Turn the compiler's ANSI colours into spans, escaping everything else.
///
/// The codes below are the ones `DiagnosticFormatter` actually writes, read off
/// its output rather than guessed: `1;31` errors, `1` the message, `34`/`1;34`
/// the gutter and line numbers, `36`/`1;36` the `=` markers and `why`, `1;32`
/// the `fix` label, `2` the `===` rules. An unmapped code is dropped silently
/// and its text comes out in the block's own colour, so a formatter that starts
/// using a new one needs a line here too.
pub fn ansi_to_html(s: &str) -> String {
    let mut result = String::with_capacity(s.len() * 2);
    let mut chars = s.chars().peekable();
    let mut open_span = false;

    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            let mut code = String::new();
            while let Some(&peek) = chars.peek() {
                chars.next();
                if peek.is_ascii_alphabetic() {
                    break;
                }
                code.push(peek);
            }
            if open_span {
                result.push_str("</span>");
                open_span = false;
            }
            let class = match code.as_str() {
                "31" | "1;31" | "31;1" | "0;31" => Some("error"),
                "34" | "1;34" | "34;1" | "0;34" => Some("info"),
                "36" | "1;36" | "36;1" | "0;36" => Some("help"),
                "33" | "1;33" | "33;1" | "0;33" => Some("warning"),
                "32" | "1;32" | "32;1" | "0;32" => Some("fix"),
                "2" | "02" => Some("dim"),
                "1" | "01" => Some("bold"),
                _ => None,
            };
            if let Some(class_name) = class {
                result.push_str(&format!("<span class=\"diag-{}\">", class_name));
                open_span = true;
            }
        } else {
            push_escaped(&mut result, ch);
        }
    }
    if open_span {
        result.push_str("</span>");
    }
    result
}

/// A test run's report, escaped for `innerHTML`.
pub struct TestReport {
    pub text: String,
    pub failed: bool,
}

/// Read a test runner's output: records start with `mark` (see
/// `runtime/test.c`), and anything else is what the running test printed,
/// shown under that test. `comptime` are the `comptime test`s, which ran while
/// compiling; a failing one is a compile error, so these all passed.
/// `expected` is how many runtime tests the runner was built with, and
/// `status` how the run ended.
pub fn test_report(output: &str, mark: &str, comptime: &[String], expected: usize, status: i32) -> TestReport {
    let mut text = String::new();
    let mut failed = 0;
    let mut reported = 0;
    for name in comptime {
        text.push_str(&format!("pass  {}  (comptime)\n", escape_html(name)));
    }
    let mut pending: Vec<&str> = Vec::new();
    for line in output.lines() {
        let (printed, record) = match line.find(mark) {
            Some(at) => (&line[..at], Some(&line[at + mark.len()..])),
            None => (line, None),
        };
        if record.is_none() || !printed.is_empty() {
            pending.push(printed);
        }
        let Some(record) = record else { continue };
        let Ok(record) = serde_json::from_str::<serde_json::Value>(record.trim()) else {
            continue;
        };
        reported += 1;
        let name = escape_html(record["name"].as_str().unwrap_or("?"));
        if let Some(reason) = record["skipped"].as_str() {
            text.push_str(&format!("skip  {name}  ({})\n", escape_html(reason)));
        } else if record["passed"].as_bool() == Some(true) {
            text.push_str(&format!("pass  {name}\n"));
        } else {
            failed += 1;
            text.push_str(&format!("FAIL  {name}\n"));
            if let Some(e) = record["error"].as_str() {
                for l in e.lines() {
                    text.push_str(&format!("        {}\n", escape_html(l)));
                }
            }
        }
        for l in pending.drain(..) {
            text.push_str(&format!("        {}\n", escape_html(l)));
        }
    }
    let total = reported + comptime.len();
    if total > 0 {
        text.push_str(&format!("\n{} of {} passed\n", total - failed, total));
    }
    // A run that stopped early took the rest of the tests with it; what it
    // printed on the way out (a panic message) is the only clue to why.
    let truncated = reported < expected;
    if truncated {
        for l in pending.drain(..) {
            text.push_str(&format!("{}\n", escape_html(l)));
        }
        text.push_str(&format!(
            "\nThe run stopped after {reported} of {expected} tests, exiting with code {status}.\n"
        ));
    } else if status != 0 && status != LEAK_EXIT {
        text.push_str(&format!("\nThe run exited with code {status}.\n"));
    }
    TestReport { text, failed: failed > 0 || truncated || (status != 0 && status != LEAK_EXIT) }
}

/// The exit status a test runner gives when every test passed but something
/// leaked; the leak report itself is in the output. Same as `rask test`.
const LEAK_EXIT: i32 = 97;

/// Read a benchmark runner's output: one JSON line per benchmark (see
/// `runtime/bench.c`), anything else is what the bodies printed.
pub fn bench_report(output: &str, status: i32) -> TestReport {
    let mut text = String::from(
        "\nBenchmarks. The browser's clock is coarse, so short bodies read as \
         0 or as a multiple of its tick; `rask benchmark` measures properly.\n",
    );
    for line in output.lines() {
        let record = serde_json::from_str::<serde_json::Value>(line.trim())
            .ok()
            .filter(|r| r["iterations"].is_number());
        match record {
            Some(r) => text.push_str(&format!(
                "bench {}  mean {}  min {}  ({} runs)\n",
                escape_html(r["name"].as_str().unwrap_or("?")),
                duration(r["mean_ns"].as_i64().unwrap_or(0)),
                duration(r["min_ns"].as_i64().unwrap_or(0)),
                r["iterations"].as_i64().unwrap_or(0),
            )),
            None => text.push_str(&format!("        {}\n", escape_html(line))),
        }
    }
    let failed = status != 0;
    if failed {
        text.push_str(&format!("\nThe benchmark run exited with code {status}.\n"));
    }
    TestReport { text, failed }
}

fn duration(ns: i64) -> String {
    match ns {
        n if n < 10_000 => format!("{n} ns"),
        n if n < 10_000_000 => format!("{:.1} µs", n as f64 / 1e3),
        n => format!("{:.1} ms", n as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARK: &str = "\x1erask-test-0:";

    #[test]
    fn output_goes_under_its_test_and_names_are_escaped() {
        let out = format!(
            "hello <b>\n{MARK}{{\"name\":\"Vec<i32>\",\"passed\":true,\"duration_ns\":0}}\n\
             {MARK}{{\"name\":\"two\",\"passed\":false,\"duration_ns\":0,\"error\":\"boom\"}}\n"
        );
        let r = test_report(&out, MARK, &[], 2, 1);
        assert!(r.failed);
        assert_eq!(
            r.text,
            "pass  Vec&lt;i32&gt;\n        hello &lt;b&gt;\nFAIL  two\n        boom\n\n1 of 2 passed\n\nThe run exited with code 1.\n"
        );
    }

    #[test]
    fn a_run_that_died_says_how_far_it_got() {
        let out = format!("{MARK}{{\"name\":\"one\",\"passed\":true,\"duration_ns\":0}}\npanic: x\n");
        let r = test_report(&out, MARK, &[], 3, 101);
        assert!(r.failed);
        assert!(r.text.contains("panic: x\n\nThe run stopped after 1 of 3 tests, exiting with code 101."));
    }

    #[test]
    fn a_leak_is_not_a_failure() {
        let out = format!("{MARK}{{\"name\":\"one\",\"passed\":true,\"duration_ns\":0}}\n");
        assert!(!test_report(&out, MARK, &[], 1, LEAK_EXIT).failed);
    }

    #[test]
    fn ansi_colours_become_spans() {
        assert_eq!(ansi_to_html("\x1b[1;31merror\x1b[0m: <x>"), "<span class=\"diag-error\">error</span>: &lt;x&gt;");
    }
}
