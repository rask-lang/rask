// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Which parts of its parameters a function may write over.
//!
//! `field_reuses` needs to know when a statement between a field's move and
//! its refill writes the field: `let old = self.log; self.reset(); self.log =
//! fresh` only pairs the read with the refill if `reset` leaves `log` alone.
//! Most calls touch little, so the answer comes from the bodies, worked out to
//! a fixed point over the calls between them.
//!
//! A path is relative to the parameter: `["log"]` for `self.log = …`, `[]`
//! for the whole parameter. A call to something with no body here is taken to
//! replace each argument it's given a `mutate` marker for, and its receiver
//! unless it's a stdlib container: `v.push` grows a vector and replaces no
//! handle. Being wrong that way can only pair less, never pair a field that
//! was written over.

use std::collections::{HashMap, HashSet};

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{ArgMode, CallArg, Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::visit::{self, Visit};
use rask_types::{Type, TypeDef};

use crate::TypedProgram;

/// A field path under a parameter.
pub(crate) type Path = Vec<String>;

/// The step into an element of a `Vec` or `Map`, in a path: `boxes.[].names`
/// is the `names` of any element of `boxes`. Which element isn't known, so a
/// write to one counts as a write to all.
pub(crate) const ELEM: &str = "[]";

/// Per parameter in declaration order: its name and the paths written.
type Summary = Vec<(String, Vec<Path>)>;

/// A free function by name, a method by the type it's declared on and its
/// name.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Key {
    Fn(String),
    Method(String, String),
}

/// The longest path kept. A method that recurses through a field of its own
/// type (`self.next.clear()`) would grow its paths every round; a shorter path
/// covers everything under it, so cutting one short only pairs less.
const MAX_PATH: usize = 8;

/// The most paths kept for one parameter. Derived methods touch every field,
/// and a caller's summary takes its callee's paths with a prefix, so a struct
/// seven levels deep and four fields wide would list 4^7 of them. Past this
/// many, paths collapse to their first field, then to the whole parameter.
const MAX_PATHS: usize = 32;

pub(crate) struct Writes<'t> {
    typed: &'t TypedProgram,
    summaries: HashMap<Key, Summary>,
    /// Methods declared without a Rask body: what one of these does to its
    /// receiver isn't known, so a call through an interface that may reach
    /// one writes it whole.
    bodyless_methods: HashSet<String>,
}

impl<'t> Writes<'t> {
    /// Summaries for every function and method in `groups`.
    pub(crate) fn infer(typed: &'t TypedProgram, groups: &[&[Decl]]) -> Self {
        let mut w = Writes { typed, summaries: HashMap::new(), bodyless_methods: HashSet::new() };
        let mut bodies: Vec<(Key, &FnDecl)> = Vec::new();
        for decls in groups {
            for decl in decls.iter() {
                // A declaration whose body lives in the backend (`@native`,
                // `@builtin`) has none to read: it stays unknown, which
                // writes whole. An empty `{}` there isn't "does nothing".
                match &decl.kind {
                    DeclKind::Fn(f) if !f.body_lives_elsewhere() => bodies.push((Key::Fn(f.name.clone()), f)),
                    DeclKind::Impl(i) => {
                        let ty = i.target_ty.name().unwrap_or_default();
                        for m in &i.methods {
                            if m.body_lives_elsewhere() {
                                w.bodyless_methods.insert(m.name.clone());
                            } else {
                                bodies.push((Key::Method(ty.clone(), m.name.clone()), m));
                            }
                        }
                    }
                    DeclKind::Struct(st) => {
                        for m in st.methods.iter().filter(|m| !m.body_lives_elsewhere()) {
                            bodies.push((Key::Method(st.name.clone(), m.name.clone()), m));
                        }
                    }
                    DeclKind::Enum(en) => {
                        for m in en.methods.iter().filter(|m| !m.body_lives_elsewhere()) {
                            bodies.push((Key::Method(en.name.clone(), m.name.clone()), m));
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut by_key: HashMap<Key, Vec<usize>> = HashMap::new();
        for (i, (key, _)) in bodies.iter().enumerate() {
            by_key.entry(key.clone()).or_default().push(i);
        }
        // Who calls whom: body `i` calls the bodies in `edges[i]`.
        let edges: Vec<Vec<usize>> = bodies
            .iter()
            .map(|(_, f)| {
                let mut to: Vec<usize> =
                    w.callees(&f.body).iter().flat_map(|k| by_key.get(k).into_iter().flatten().copied()).collect();
                to.sort_unstable();
                to.dedup();
                to
            })
            .collect();
        // Every declared function starts out writing nothing, so recursion
        // climbs from there: `ping` and `pong` calling each other end with
        // what they really do, not with "everything" for want of an answer.
        for (key, f) in &bodies {
            w.summaries
                .entry(key.clone())
                .or_insert_with(|| f.params.iter().map(|p| (p.name.clone(), Vec::new())).collect());
        }
        // Callees before callers, a strongly connected group at a time, so a
        // body is worked out once its callees are settled. Only a group of
        // functions calling each other needs more than one pass. Working all
        // bodies at once instead pushed a chain's fields up it one round at a
        // time, cubic in its length.
        let mut results: Vec<Option<Summary>> = vec![None; bodies.len()];
        for group in strongly_connected(&edges) {
            let recursive = group.len() > 1 || edges[group[0]].contains(&group[0]);
            loop {
                let mut changed = false;
                for &i in &group {
                    let (key, f) = &bodies[i];
                    let found: Summary = f
                        .params
                        .iter()
                        .map(|p| {
                            // A parameter the function only borrows can't be
                            // written through it.
                            let writes = if p.is_mutate || p.is_deleting { w.body_writes(&p.name, &f.body) } else { Vec::new() };
                            (p.name.clone(), writes)
                        })
                        .collect();
                    if results[i].as_ref() == Some(&found) {
                        continue;
                    }
                    results[i] = Some(found);
                    let merged = merge(by_key[key].iter().filter_map(|j| results[*j].as_ref()));
                    if w.summaries.get(key) != Some(&merged) {
                        w.summaries.insert(key.clone(), merged);
                        changed = true;
                    }
                }
                if !changed || !recursive {
                    break;
                }
            }
        }
        w
    }

    /// The keys the calls in `body` can reach.
    fn callees(&self, body: &[Stmt]) -> Vec<Key> {
        let mut out = Vec::new();
        visit::walk_body(body, &mut |e| match &e.kind {
            ExprKind::Call { func, .. } => out.extend(self.fn_key(func)),
            ExprKind::MethodCall { object, method, .. } => {
                if let Some(ty) = self.receiver_type_name(object) {
                    out.push(Key::Method(ty, method.clone()));
                }
            }
            _ => {}
        });
        out
    }

    /// The function a call's callee names, when it names a declared one. A
    /// local or a parameter of the same name is a closure, not that function.
    fn fn_key(&self, func: &Expr) -> Option<Key> {
        let ExprKind::Ident(name) = &func.kind else { return None };
        let sym = self.typed.resolutions.get(&func.id)?;
        let is_fn = self
            .typed
            .symbols
            .get(*sym)
            .is_some_and(|s| matches!(s.kind, rask_resolve::SymbolKind::Function { .. }));
        is_fn.then(|| Key::Fn(name.clone()))
    }

    /// The name of the type a method call's receiver is declared as.
    fn receiver_type_name(&self, object: &Expr) -> Option<String> {
        let id = match self.typed.node_types.get(&object.id)? {
            Type::Named(id) => *id,
            Type::Generic { base, .. } => *base,
            Type::UnresolvedNamed(name) => return Some(name.to_string()),
            Type::UnresolvedGeneric { name, .. } => return Some(name.clone()),
            _ => return None,
        };
        match self.typed.types.get(id)? {
            TypeDef::Struct { name, .. }
            | TypeDef::Enum { name, .. }
            | TypeDef::Interface { name, .. }
            | TypeDef::Union { name, .. }
            | TypeDef::NominalAlias { name, .. }
            | TypeDef::Primitive { name, .. } => Some(name.to_string()),
        }
    }

    /// What `body` may write under `param`.
    ///
    /// A name shadowed by a local of the same name reads as the parameter
    /// here, which can only pair less. A closure in the body counts as the
    /// body: what it writes, the function does when it calls it.
    fn body_writes(&self, param: &str, body: &[Stmt]) -> Vec<Path> {
        struct Walk<'c, 't> {
            writes: &'c Writes<'t>,
            param: &'c str,
            out: Vec<Path>,
            /// The items of the `for mutate` loops being walked, each as the
            /// element path under the parameter it stands for.
            items: Vec<(String, Path)>,
        }
        impl Walk<'_, '_> {
            /// `place` and `under` as a path under the parameter, if it's one.
            /// A write goes through elements (`self.boxes[i].names`) and
            /// through a loop's item, which is an element of what it walks.
            fn path(&self, place: &Expr, under: &[String], elements: bool) -> Option<Path> {
                let (root, mut path) = self.writes.place_of(place, elements)?;
                if root != self.param {
                    let (_, mut through) =
                        self.items.iter().rev().find(|(n, _)| *n == root).filter(|_| elements)?.clone();
                    through.extend(path);
                    path = through;
                }
                path.extend(under.iter().cloned());
                path.truncate(MAX_PATH);
                Some(path)
            }
        }
        impl<'e> Visit<'e> for Walk<'_, '_> {
            fn expr(&mut self, e: &'e Expr) -> bool {
                match &e.kind {
                    ExprKind::Call { .. } | ExprKind::MethodCall { .. } => {
                        for (place, under) in self.writes.call_writes(e) {
                            if let Some(p) = self.path(place, &under, true) {
                                self.out.push(p);
                            }
                        }
                        true
                    }
                    // `take p.f` reads the field out and leaves it empty.
                    ExprKind::Take { place } => match self.path(place, &[], false) {
                        Some(p) => {
                            self.out.push(p);
                            false
                        }
                        None => true,
                    },
                    _ => true,
                }
            }
            fn stmt(&mut self, s: &'e Stmt) -> bool {
                match &s.kind {
                    StmtKind::For { binding, mutate: true, iter, body, .. } => {
                        visit::visit_expr(iter, self);
                        let source = match &iter.kind {
                            ExprKind::MethodCall { object, .. } => object,
                            _ => iter,
                        };
                        let mark = self.items.len();
                        if let Some(mut walked) = self.path(source, &[], true) {
                            walked.push(ELEM.to_string());
                            for name in binding.names() {
                                self.items.push((name.to_string(), walked.clone()));
                            }
                        }
                        visit::visit_body(body, self);
                        self.items.truncate(mark);
                        false
                    }
                    StmtKind::Assign { target, .. } => {
                        if let Some(p) = self.path(target, &[], true) {
                            self.out.push(p);
                        }
                        true
                    }
                    _ => true,
                }
            }
        }
        let mut w = Walk { writes: self, param, out: Vec::new(), items: Vec::new() };
        visit::visit_body(body, &mut w);
        minimal(w.out)
    }

    /// What a call may write over: each place it's handed to write through,
    /// with a path under that place the callee replaces. An empty path is the
    /// whole place.
    pub(crate) fn call_writes<'e>(&self, e: &'e Expr) -> Vec<(&'e Expr, Path)> {
        // Unknown callee: an argument is replaced whole when it's marked to
        // be written through.
        let marked = |a: &CallArg| matches!(a.mode, ArgMode::Mutate | ArgMode::Deleting);
        let mut out: Vec<(&'e Expr, Path)> = Vec::new();
        let mut each = |place: &'e Expr, paths: &[Path]| out.extend(paths.iter().map(|p| (place, p.clone())));
        match &e.kind {
            ExprKind::Call { func, args } => {
                let known = self.fn_key(func).and_then(|k| self.summaries.get(&k));
                for (i, a) in args.iter().enumerate() {
                    match known.and_then(|params| params.get(i)) {
                        Some((_, paths)) => each(&a.expr, paths),
                        None if marked(a) => each(&a.expr, &[Vec::new()]),
                        None => {}
                    }
                }
            }
            ExprKind::MethodCall { object, method, args, .. } => {
                let known = self
                    .receiver_type_name(object)
                    .and_then(|ty| self.summaries.get(&Key::Method(ty, method.clone())));
                let summarised = |each: &mut dyn FnMut(&'e Expr, &[Path]), params: &Summary| {
                    let mut rest = params.iter().peekable();
                    if let Some((_, paths)) = rest.next_if(|(name, _)| name == "self") {
                        each(object, paths);
                    }
                    for (a, (_, paths)) in args.iter().zip(rest) {
                        each(&a.expr, paths);
                    }
                };
                match known {
                    Some(params) => summarised(&mut each, params),
                    None if self.is_container_receiver(object) => {
                        // A stdlib container's own method grows or empties it
                        // and replaces no handle. One that removes elements,
                        // frees them or hands one out (`replace`, `Map.insert`
                        // over a present key) takes away what's inside it.
                        let effect = self.typed.declared_effects(e.id);
                        if effect.shrinks || effect.drops_elements || effect.moves_out {
                            each(object, &[vec![ELEM.to_string()]]);
                        }
                        for a in args.iter().filter(|a| marked(a)) {
                            each(&a.expr, &[Vec::new()]);
                        }
                    }
                    // A type parameter's or an interface's method comes from
                    // an interface, so when none declares `method` as
                    // `mutate self`, the call can't write its receiver.
                    None if !self.some_interface_mutates(method) => {
                        for a in args.iter().filter(|a| marked(a)) {
                            each(&a.expr, &[Vec::new()]);
                        }
                    }
                    // Not one body: a type parameter or an interface, where
                    // any implementation of `method` could run. What all the
                    // ones with a body here do, together, unless one of that
                    // name has no body here, which counts as whole.
                    None => match self.any_method_named(method) {
                        Some(params) => summarised(&mut each, &params),
                        None => {
                            each(object, &[Vec::new()]);
                            for a in args.iter().filter(|a| marked(a)) {
                                each(&a.expr, &[Vec::new()]);
                            }
                        }
                    },
                }
            }
            _ => {}
        }
        out
    }

    /// Whether any interface declares `method` with `mutate self`.
    fn some_interface_mutates(&self, method: &str) -> bool {
        self.typed.types.iter().any(|def| match def {
            TypeDef::Interface { methods, .. } => methods
                .iter()
                .any(|m| m.name == method && matches!(m.self_param, rask_types::SelfParam::Mutate)),
            _ => false,
        })
    }

    /// Every summarised method called `method`, merged, when each one of that
    /// name has a body here.
    fn any_method_named(&self, method: &str) -> Option<Summary> {
        if self.bodyless_methods.contains(method) {
            return None;
        }
        let all: Vec<&Summary> = self
            .summaries
            .iter()
            .filter(|(k, _)| matches!(k, Key::Method(_, m) if m == method))
            .map(|(_, v)| v)
            .collect();
        if all.is_empty() {
            return None;
        }
        Some(merge(all.into_iter()))
    }

    /// The place a write through `e` lands in, as a root and a field path.
    /// It sees through `!` (`self.opt!.wipe()` writes `opt`) and into a
    /// fixed-size array, whose elements are its own storage: `self.slots[0]
    /// = …` writes `slots`. With `elements`, also through an index into a
    /// `Vec` or `Map`, as a step `ELEM`: a write through one can land in any
    /// element, so it is a write to the field of all of them.
    pub(crate) fn place_of(&self, e: &Expr, elements: bool) -> Option<(String, Path)> {
        match &e.kind {
            ExprKind::Ident(name) => Some((name.clone(), Vec::new())),
            ExprKind::Field { object, field, .. } | ExprKind::OptionalField { object, field, .. } => {
                let (root, mut path) = self.place_of(object, elements)?;
                path.push(field.clone());
                Some((root, path))
            }
            ExprKind::Unwrap { expr, .. } => self.place_of(expr, elements),
            ExprKind::Index { object, .. } => {
                let (root, mut path) = self.place_of(object, elements)?;
                if matches!(self.typed.node_types.get(&object.id), Some(Type::Array { .. })) {
                    return Some((root, path));
                }
                if !elements {
                    return None;
                }
                path.push(ELEM.to_string());
                Some((root, path))
            }
            _ => None,
        }
    }

    /// A stdlib container, whose own methods change what it holds without
    /// replacing its handle.
    fn is_container_receiver(&self, object: &Expr) -> bool {
        let name = match self.typed.node_types.get(&object.id) {
            Some(Type::Generic { base, .. }) => self.typed.types.type_name(*base),
            Some(Type::UnresolvedGeneric { name, .. }) => name.clone(),
            _ => return false,
        };
        matches!(name.as_str(), "Vec" | "Map" | "Set" | "Rack")
    }
}

/// The answers of every declaration under one key, merged. Different shapes
/// can't be merged by position, so then every parameter counts as written
/// whole.
fn merge<'r>(mut results: impl Iterator<Item = &'r Summary>) -> Summary {
    let Some(first) = results.next() else { return Vec::new() };
    let mut out = first.clone();
    for r in results {
        if r.len() != out.len() {
            let longer = if r.len() > out.len() { r.clone() } else { out };
            return longer.into_iter().map(|(name, _)| (name, vec![Vec::new()])).collect();
        }
        for ((_, a), (_, b)) in out.iter_mut().zip(r) {
            *a = minimal(a.iter().chain(b).cloned().collect());
        }
    }
    out
}

/// Keep only the shortest paths: replacing `log` covers `log.inner`.
fn minimal(mut paths: Vec<Path>) -> Vec<Path> {
    paths.sort_by_key(|p| p.len());
    let mut kept: HashSet<Path> = HashSet::new();
    let mut out: Vec<Path> = Vec::new();
    for p in paths {
        if (0..=p.len()).any(|n| kept.contains(&p[..n])) {
            continue;
        }
        kept.insert(p.clone());
        out.push(p);
    }
    if out.len() > MAX_PATHS {
        let mut firsts: Vec<Path> = out.iter().map(|p| p.iter().take(1).cloned().collect()).collect();
        firsts.sort();
        firsts.dedup();
        out = if firsts.iter().any(|p| p.is_empty()) || firsts.len() > MAX_PATHS { vec![Vec::new()] } else { firsts };
    }
    out.sort();
    out
}

/// Tarjan's strongly connected components of a call graph, callees' groups
/// before their callers'. Iterative, so a long call chain can't run the
/// compiler's own stack out.
fn strongly_connected(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = edges.len();
    let mut index: Vec<Option<usize>> = vec![None; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut next = 0usize;
    let mut out: Vec<Vec<usize>> = Vec::new();
    for root in 0..n {
        if index[root].is_some() {
            continue;
        }
        // (node, how many of its edges have been followed)
        let mut frames: Vec<(usize, usize)> = vec![(root, 0)];
        index[root] = Some(next);
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(&(v, at)) = frames.last() {
            if let Some(&w) = edges[v].get(at) {
                if let Some(top) = frames.last_mut() {
                    top.1 += 1;
                }
                match index[w] {
                    None => {
                        index[w] = Some(next);
                        low[w] = next;
                        next += 1;
                        stack.push(w);
                        on_stack[w] = true;
                        frames.push((w, 0));
                    }
                    Some(iw) if on_stack[w] => low[v] = low[v].min(iw),
                    Some(_) => {}
                }
                continue;
            }
            frames.pop();
            if let Some(&(parent, _)) = frames.last() {
                low[parent] = low[parent].min(low[v]);
            }
            if Some(low[v]) == index[v] {
                let mut group = Vec::new();
                while let Some(w) = stack.pop() {
                    on_stack[w] = false;
                    group.push(w);
                    if w == v {
                        break;
                    }
                }
                out.push(group);
            }
        }
    }
    out
}
