// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Every name `@allow(...)` and `@warn(...)` accept.
//!
//! Two sets of names meet in one annotation: compiler warnings, matched in the
//! type checker, and lint rule ids, matched in `rask-lint`. Neither crate can
//! see the other's list, so a misspelled name matched nothing and the warning
//! fired as if the annotation weren't there — indistinguishable from one you
//! suppressed correctly that later stopped firing for its own reasons (#1085).
//!
//! The names live here, below both. Compiler warnings are a list; lint rules
//! are the `LintRule` enum, which `rask_lint` matches on to find each check.

/// Compiler warnings that can be suppressed at a declaration.
pub const WARNINGS: &[&str] = &["blocking_loop", "torn_lock_update", "unreachable_code", "unused_variable"];

/// Compiler warnings that are off until `--warn <name>` turns them on
/// (tool.warnings, opt-in warnings). None is turned on from an attribute yet,
/// so `@warn(...)` has no names it accepts.
pub const OPT_IN_WARNINGS: &[&str] = &["blocking_print"];

/// Declares the lint rules once: the enum, its `ALL` list and each rule's id.
macro_rules! lint_rules {
    ($($rule:ident => $id:literal,)*) => {
        /// A lint rule `rask lint` runs. `rask_lint` maps each one to its check
        /// with an exhaustive match, so a rule here without a check doesn't
        /// compile, and its id is the name `@allow` accepts.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum LintRule { $($rule,)* }

        impl LintRule {
            pub const ALL: &'static [LintRule] = &[$(LintRule::$rule,)*];

            /// The id `--rule`, `@allow` and the report use.
            pub const fn id(self) -> &'static str {
                match self { $(LintRule::$rule => $id,)* }
            }
        }
    };
}

lint_rules! {
    NamingFrom => "naming/from",
    NamingInto => "naming/into",
    NamingAs => "naming/as",
    NamingTo => "naming/to",
    NamingIs => "naming/is",
    NamingWith => "naming/with",
    NamingTry => "naming/try",
    NamingOrSuffix => "naming/or_suffix",
    IdiomUnwrapProduction => "idiom/unwrap-production",
    IdiomMissingEnsure => "idiom/missing-ensure",
    IdiomLargeUnsafeBlock => "idiom/large-unsafe-block",
    IdiomDuckInterface => "idiom/duck-interface",
    IdiomEqualityAbsentCheck => "idiom/equality-absent-check",
    IdiomMatchOnOptional => "idiom/match-on-optional",
    IdiomModForIndex => "idiom/mod-for-index",
    IdiomInferredSignature => "idiom/inferred-signature",
    StyleSnakeCaseFunc => "style/snake-case-func",
    StylePascalCaseType => "style/pascal-case-type",
    StylePublicReturnType => "style/public-return-type",
}

fn lint_rule_ids() -> impl Iterator<Item = &'static str> {
    LintRule::ALL.iter().map(|rule| rule.id())
}

/// Is this a name `@allow` can act on?
pub fn is_known(name: &str) -> bool {
    let name = name.trim();
    WARNINGS.contains(&name) || lint_rule_ids().any(|id| id == name)
}

/// Every accepted name, warnings first.
pub fn all() -> impl Iterator<Item = &'static str> {
    WARNINGS.iter().copied().chain(lint_rule_ids())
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
