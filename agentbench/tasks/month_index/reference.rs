// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::{BTreeSet, HashMap, HashSet};

/// Lowercased runs of ASCII letters and digits.
fn words(text: &str) -> Vec<String> {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn solve(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let sep = lines.iter().position(|l| *l == "---").unwrap_or(0);

    // index maps a word to the set of documents containing it.
    let mut index: HashMap<String, HashSet<&str>> = HashMap::new();
    for line in lines[..sep].iter().filter(|l| !l.trim().is_empty()) {
        let (id, text) = line.split_once(':').unwrap_or((line, ""));
        let id = id.trim();
        for w in words(text) {
            index.entry(w).or_default().insert(id);
        }
    }

    let mut out = Vec::new();
    for q in lines[sep + 1..].iter().filter(|l| !l.trim().is_empty()) {
        let mut matches: BTreeSet<&str> = BTreeSet::new();
        for alt in q.split('|') {
            let terms: Vec<String> = alt.split_whitespace().map(|t| t.to_ascii_lowercase()).collect();
            let Some((first, rest)) = terms.split_first() else {
                continue;
            };
            let Some(docs) = index.get(first) else {
                continue;
            };
            matches.extend(docs.iter().filter(|id| {
                rest.iter().all(|t| index.get(t).is_some_and(|d| d.contains(*id)))
            }));
        }
        if matches.is_empty() {
            out.push("none".to_string());
        } else {
            out.push(matches.into_iter().collect::<Vec<_>>().join(" "));
        }
    }
    out.join("\n")
}
