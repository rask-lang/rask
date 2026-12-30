// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Every name `@allow(...)` and `@warn(...)` accept.
//!
//! Two sets of names meet in one annotation: compiler warnings, matched in the
//! type checker, and lint rule ids, matched in `rask-lint`. Neither crate can
//! see the other's list, so a misspelled name matched nothing and the warning
//! fired as if the annotation weren't there — indistinguishable from one you
//! suppressed correctly that later stopped firing for its own reasons (#1085).
//!
//! The names live here, below both, and each side checks its half against this
//! list in a test so the two can't drift apart.

/// Compiler warnings that can be suppressed at a declaration.
pub const WARNINGS: &[&str] = &["blocking_loop", "torn_lock_update", "unreachable_code", "unused_variable"];

/// Compiler warnings that are off until `--warn <name>` turns them on
/// (tool.warnings, opt-in warnings). None is turned on from an attribute yet,
/// so `@warn(...)` has no names it accepts.
pub const OPT_IN_WARNINGS: &[&str] = &["blocking_print"];

/// Lint rule ids. Must match `rask_lint`'s registry exactly — a rule with no id
/// here can't be suppressed, and an id with no rule suppresses nothing.
pub const LINT_RULES: &[&str] = &[
    "naming/from",
    "naming/into",
    "naming/as",
    "naming/to",
    "naming/is",
    "naming/with",
    "naming/try",
    "naming/or_suffix",
    "idiom/unwrap-production",
    "idiom/missing-ensure",
    "idiom/large-unsafe-block",
    "idiom/duck-interface",
    "idiom/equality-absent-check",
    "idiom/match-on-optional",
    "idiom/mod-for-index",
    "idiom/inferred-signature",
    "style/snake-case-func",
    "style/pascal-case-type",
    "style/public-return-type",
];

/// Is this a name `@allow` can act on?
pub fn is_known(name: &str) -> bool {
    let name = name.trim();
    WARNINGS.contains(&name) || LINT_RULES.contains(&name)
}

/// Every accepted name, warnings first.
pub fn all() -> impl Iterator<Item = &'static str> {
    WARNINGS.iter().copied().chain(LINT_RULES.iter().copied())
}

/// Is this a name `--warn` can turn on?
pub fn is_known_opt_in(name: &str) -> bool {
    OPT_IN_WARNINGS.contains(&name.trim())
}

/// The closest accepted `@allow` name, when one is close enough to be worth showing.
pub fn nearest(name: &str) -> Option<&'static str> {
    nearest_in(name, all())
}

/// The closest accepted `--warn` name.
pub fn nearest_opt_in(name: &str) -> Option<&'static str> {
    nearest_in(name, OPT_IN_WARNINGS.iter().copied())
}

fn nearest_in(name: &str, candidates: impl Iterator<Item = &'static str>) -> Option<&'static str> {
    let name = name.trim();
    // A third of the length, so a short name tolerates one typo and a long rule
    // id tolerates a few — a fixed budget either misses `naming/or_sufix` or
    // suggests `naming/to` for `xyz`.
    let budget = (name.len() / 3).max(1);
    candidates
        .map(|candidate| (edit_distance(name, candidate), candidate))
        .filter(|(d, _)| *d <= budget)
        .min_by_key(|(d, _)| *d)
        .map(|(_, candidate)| candidate)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut row = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            row[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(row[j] + 1);
        }
        std::mem::swap(&mut prev, &mut row);
    }
    prev[b.len()]
}

/// The name inside `@allow(...)`.
pub fn allowed_name(attr: &crate::attr::Attr) -> Option<&str> {
    if !attr.is("allow") {
        return None;
    }
    attr.positional()?.rule_name()
}

/// The name inside `@warn(...)`.
pub fn warned_name(attr: &crate::attr::Attr) -> Option<&str> {
    if !attr.is("warn") {
        return None;
    }
    attr.positional()?.rule_name()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typo_finds_its_name() {
        assert_eq!(nearest("torn_lock_updat"), Some("torn_lock_update"));
        assert_eq!(nearest("style/snake-case-fun"), Some("style/snake-case-func"));
    }

    #[test]
    fn nothing_close_suggests_nothing() {
        assert_eq!(nearest("completely_unrelated"), None);
    }

    #[test]
    fn names_are_unique() {
        let mut seen: Vec<&str> = all().collect();
        let before = seen.len();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), before, "a name is listed twice");
    }

    #[test]
    fn only_allow_names_a_rule() {
        use crate::attr::{Attr, AttrArg};
        let arg = AttrArg { label: None, value: crate::attr::AttrValue::RuleName("naming/as".to_string()) };
        assert_eq!(allowed_name(&Attr::synthetic("allow", Some(vec![arg.clone()]))), Some("naming/as"));
        assert_eq!(allowed_name(&Attr::synthetic("resource", None)), None);
        assert_eq!(allowed_name(&Attr::synthetic("deny", Some(vec![arg]))), None);
    }
}
