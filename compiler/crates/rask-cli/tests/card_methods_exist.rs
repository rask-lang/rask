// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Every method LANGUAGE_CARD.md lists for `string`, `bytes`, `Vec` and `Map`
//! exists on that type.
//!
//! The card is what an agent writes Rask from. `substring` and `replacen` were
//! removed from `string` and stayed on the card's list; the three-run
//! agentbench sweep lost six first attempts to them. The snippet-parse gate
//! can't see this: a method list is prose, not code.

use std::path::Path;

/// The backticked names in the paragraph headed `**`<ty>`**`, minus those the
/// card marks as wrong (`not `x``) and type-argument examples like `parse<T>`.
fn listed_methods(card: &str, header: &str) -> Vec<String> {
    let start = card.find(header).unwrap_or_else(|| panic!("card has no {header} paragraph"));
    let para = &card[start + header.len()..];
    let para = &para[..para.find("\n\n").unwrap_or(para.len())];
    // The list ends where the explanation starts: `Map`'s goes on to say
    // "`Vec` and `string` say `contains`".
    let para = &para[..para.find(" — ").unwrap_or(para.len())];
    let mut out = Vec::new();
    let mut rest = para;
    let mut prev = "";
    while let Some(open) = rest.find('`') {
        let before = &rest[..open];
        let Some(close) = rest[open + 1..].find('`') else { break };
        let tok = &rest[open + 1..open + 1 + close];
        rest = &rest[open + 1 + close + 1..];
        let negated = before.trim_end().ends_with("not") || prev.ends_with("not");
        prev = before;
        let name = tok.split('<').next().unwrap_or(tok);
        if !negated && !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
            out.push(name.to_string());
        }
    }
    out
}

#[test]
fn card_method_lists_name_real_methods() {
    let card_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../LANGUAGE_CARD.md");
    let card = std::fs::read_to_string(&card_path).expect("read LANGUAGE_CARD.md");
    let mut missing = Vec::new();
    for (header, ty) in [
        ("**`string`** —", "string"),
        ("**`bytes`** —", "bytes"),
        ("**`Vec<T>`** —", "Vec"),
        ("**`Map<K,V>`** —", "Map"),
    ] {
        let have = rask_stdlib::registry::type_method_names(ty);
        for name in listed_methods(&card, header) {
            if !have.contains(&name.as_str()) {
                missing.push(format!("{ty}.{name}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "LANGUAGE_CARD.md lists methods the stdlib doesn't have: {}",
        missing.join(", ")
    );
}
