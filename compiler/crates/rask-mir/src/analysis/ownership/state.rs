// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! What each name stands for at one point, and which values are ours there.
//!
//! `bind` is private so every write goes through `set_binds` or `edit_binds`,
//! which keep `named` in step with it. The questions asked per statement
//! ("who holds this value", "does any live name need it") read `named`
//! instead of walking every name: walking them made a function with N live
//! strings take N×N steps per statement (#2982).

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::{Bind, GuardKey, Shared, Value};
use crate::LocalId;

#[derive(Clone, Debug, Default)]
pub(super) struct State {
    /// Each name's set is shared too, so a copy that changes one name's set
    /// doesn't copy the others'.
    bind: Shared<LocalId, Rc<BTreeSet<Bind>>>,
    /// The names whose set mentions each value, in any way.
    named: Shared<Value, Rc<BTreeSet<LocalId>>>,
    pub(super) own: Shared<Value, bool>,
    /// Owned values that are ours only where a runtime flag says so.
    pub(super) guard: Shared<Value, GuardKey>,
}

/// `named` follows from `bind`, so it takes no part in comparing states.
impl PartialEq for State {
    fn eq(&self, other: &Self) -> bool {
        self.bind == other.bind && self.own == other.own && self.guard == other.guard
    }
}

impl State {
    pub(super) fn binds(&self, name: LocalId) -> BTreeSet<Bind> {
        (*self.shared_binds(name)).clone()
    }

    /// `binds`, without copying the set.
    pub(super) fn shared_binds(&self, name: LocalId) -> Rc<BTreeSet<Bind>> {
        self.bind.get(&name).cloned().unwrap_or_else(|| Rc::new(BTreeSet::from([Bind::Other])))
    }

    /// `name` has been bound here, as opposed to standing for `Other` because
    /// nothing bound it.
    pub(super) fn is_bound(&self, name: LocalId) -> bool {
        self.bind.contains_key(&name)
    }

    /// Every bound name and its set, in name order.
    pub(super) fn bindings(&self) -> impl Iterator<Item = (LocalId, &Rc<BTreeSet<Bind>>)> {
        self.bind.iter().map(|(n, s)| (*n, s))
    }

    /// The names bound differently here and in `other`.
    pub(super) fn bound_differently<'a>(&'a self, other: &'a State) -> impl Iterator<Item = LocalId> + 'a {
        self.bind.diff(&other.bind).map(|d| *super::diff_key(d))
    }

    /// The names whose set mentions `v`, in name order.
    pub(super) fn naming(&self, v: Value) -> impl Iterator<Item = LocalId> + '_ {
        self.named.get(&v).into_iter().flat_map(|ns| ns.iter().copied())
    }

    /// The names whose set has `b` in it.
    pub(super) fn naming_as(&self, b: Bind) -> impl Iterator<Item = LocalId> + '_ {
        let v = b.value();
        v.into_iter()
            .flat_map(|v| self.naming(v))
            .filter(move |n| self.bind.get(n).is_some_and(|s| s.contains(&b)))
    }

    pub(super) fn set_binds(&mut self, name: LocalId, set: Rc<BTreeSet<Bind>>) {
        let old = self.bind.insert(name, set.clone());
        if old.as_ref().is_some_and(|o| Rc::ptr_eq(o, &set)) {
            return;
        }
        let was: BTreeSet<Value> = old.iter().flat_map(|s| s.iter()).filter_map(|b| b.value()).collect();
        let now: BTreeSet<Value> = set.iter().filter_map(|b| b.value()).collect();
        for v in was.difference(&now) {
            let Some(ns) = self.named.get_mut(v) else { continue };
            Rc::make_mut(ns).remove(&name);
            if ns.is_empty() {
                self.named.remove(v);
            }
        }
        for v in now.difference(&was) {
            Rc::make_mut(self.named.entry(*v).or_default()).insert(name);
        }
    }

    /// Change `name`'s set in place; an unbound name starts from an empty one.
    pub(super) fn edit_binds(&mut self, name: LocalId, f: impl FnOnce(&mut BTreeSet<Bind>)) {
        let mut set = self.bind.get(&name).map(|s| (**s).clone()).unwrap_or_default();
        f(&mut set);
        self.set_binds(name, Rc::new(set));
    }

    /// Every value whose ownership, flag or set of names differs here from
    /// `before`. Costs about the number of differences when `self` was copied
    /// from `before`, since the maps share what neither side changed.
    pub(super) fn changed_since(&self, before: &State) -> BTreeSet<Value> {
        use imbl::ordmap::DiffItem;
        let mut out: BTreeSet<Value> = before.own.diff(&self.own).map(|d| *super::diff_key(d)).collect();
        out.extend(before.guard.diff(&self.guard).map(|d| *super::diff_key(d)));
        for d in before.bind.diff(&self.bind) {
            let sets: [Option<&Rc<BTreeSet<Bind>>>; 2] = match d {
                DiffItem::Add(_, s) | DiffItem::Remove(_, s) => [Some(s), None],
                DiffItem::Update { old: (_, a), new: (_, b) } => [Some(a), Some(b)],
            };
            out.extend(sets.into_iter().flatten().flat_map(|s| s.iter()).filter_map(|b| b.value()));
        }
        out
    }

    pub(super) fn owned(&self, v: Value) -> bool {
        self.own.get(&v).copied().unwrap_or(false)
    }

    /// Some name in `live` might hold `v`.
    pub(super) fn needed(&self, v: Value, live: &BTreeSet<LocalId>) -> bool {
        self.naming(v).any(|n| live.contains(&n))
    }

    pub(super) fn mentions(&self, name: LocalId, v: Value) -> bool {
        self.named.get(&v).is_some_and(|ns| ns.contains(&name))
    }

    /// The names that certainly hold `v`, in name order.
    pub(super) fn holders(&self, v: Value) -> Vec<LocalId> {
        self.naming(v).filter(|n| self.holds(*n) == Some(v)).collect()
    }

    /// `holders` of each value in `vs`.
    pub(super) fn held(&self, vs: impl IntoIterator<Item = Value>) -> BTreeMap<Value, Vec<LocalId>> {
        vs.into_iter().map(|v| (v, self.holders(v))).collect()
    }

    /// The value `name` certainly holds: `name` is one of its `holders`.
    pub(super) fn holds(&self, name: LocalId) -> Option<Value> {
        self.bind.get(&name).and_then(|s| held_by(s))
    }

    /// Every value some name certainly holds.
    pub(super) fn held_values(&self) -> BTreeSet<Value> {
        self.named.keys().copied().filter(|v| !self.holders(*v).is_empty()).collect()
    }
}

/// The value a name bound to `set` certainly holds: exactly one value of its
/// own, and no view of that same value.
fn held_by(set: &BTreeSet<Bind>) -> Option<Value> {
    let mut not_views = set.iter().filter(|b| !matches!(b, Bind::View(_)));
    match (not_views.next(), not_views.next()) {
        (Some(Bind::Own(v)), None) if !set.contains(&Bind::View(*v)) => Some(*v),
        _ => None,
    }
}
