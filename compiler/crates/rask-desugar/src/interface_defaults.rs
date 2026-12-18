// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! TD2: an interface method with a body is inherited by every conformer that doesn't
//! write its own.
//!
//! The copy is injected into the `extend` block as an ordinary method, which is
//! what makes the rest of the compiler need no changes: the checker sees the
//! method really is there (so the conformance check passes and `p.hello()`
//! resolves), and mono, MIR and the interpreter each get a body with `Self`
//! already bound to the concrete type. `self.name()` inside the default resolves
//! against that type, which is the whole point of a copy per conformer rather
//! than one shared function.

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::rewrite::{self, Rewrite};
use rask_ast::ty::TypeExpr;
use std::collections::{HashMap, HashSet};

/// Injected method positions, keyed by declaration index. The caller gives these
/// bodies fresh NodeIds — a clone carries the interface's own ids, and `node_types`
/// is keyed by id, so two conformers would overwrite each other's inferred
/// types.
pub(crate) type Injected = HashMap<usize, HashSet<usize>>;

pub(crate) fn inject(decls: &mut [Decl]) -> Injected {
    // Interface name → (super-interfaces as written, methods that came with a body).
    let mut interfaces: HashMap<String, (Vec<TypeExpr>, Vec<FnDecl>)> = HashMap::new();
    // Interface name → its type parameters (GT1), bound per conformance.
    let mut params: HashMap<String, Vec<String>> = HashMap::new();
    for decl in decls.iter() {
        if let DeclKind::Interface(t) = &decl.kind {
            // A `duck interface` is satisfied by shape, so there's no `extend` block
            // to put a copy in.
            if t.is_duck {
                continue;
            }
            let defaults: Vec<FnDecl> = t
                .methods
                .iter()
                .filter(|m| !m.body.is_empty())
                .cloned()
                .collect();
            let supers = t.super_interfaces.clone();
            params.insert(t.name.to_string(), t.type_params.iter().map(|p| p.name.clone()).collect());
            interfaces.insert(t.name.to_string(), (supers, defaults));
        }
    }
    if interfaces.values().all(|(_, d)| d.is_empty()) {
        return Injected::new();
    }

    // Every method name each type already has, from anywhere: its own
    // declaration and every `extend` block on it. A default is only inherited
    // where the type says nothing — and "says nothing" has to mean across the
    // whole type, not just the block that names the interface.
    let mut owned: HashMap<String, HashSet<String>> = HashMap::new();
    for decl in decls.iter() {
        let (ty, methods) = match &decl.kind {
            DeclKind::Struct(s) => (s.name.to_string(), &s.methods),
            DeclKind::Enum(e) => (e.name.to_string(), &e.methods),
            DeclKind::Impl(i) => (i.target_ty.name().unwrap_or_default(), &i.methods),
            _ => continue,
        };
        let entry = owned.entry(ty).or_default();
        for m in methods {
            entry.insert(m.name.clone());
        }
    }

    let mut injected = Injected::new();
    for (decl_index, decl) in decls.iter_mut().enumerate() {
        let DeclKind::Impl(block) = &mut decl.kind else { continue };
        if block.interface.is_none() {
            continue;
        }
        let target = block.target_ty.name().unwrap_or_default();

        // The header's interfaces and everything above them: a default declared two
        // levels up is still part of what this block promises. Each comes with its
        // parameters bound: `Report implements Render<Html>` binds `Render`'s `F` to
        // `Html` in every default copied from it, and a super-interface's arguments
        // are read with the sub-interface's bindings applied.
        let mut claimed: Vec<(String, HashMap<String, TypeExpr>)> = Vec::new();
        let mut queue: Vec<TypeExpr> = block.interface.iter().cloned().collect();
        while let Some(applied) = queue.pop() {
            let Some(name) = applied.name() else { continue };
            if claimed.iter().any(|(n, _)| *n == name) {
                continue;
            }
            let bindings: HashMap<String, TypeExpr> = params
                .get(&name)
                .map(|names| names.iter().cloned().zip(applied.args().iter().cloned()).collect())
                .unwrap_or_default();
            if let Some((supers, _)) = interfaces.get(&name) {
                queue.extend(supers.iter().map(|s| s.substitute(&|n| bindings.get(n).cloned())));
            }
            claimed.push((name, bindings));
        }

        for (interface_name, bindings) in &claimed {
            let Some((_, defaults)) = interfaces.get(interface_name) else { continue };
            for method in defaults {
                let taken = owned.get(&target).is_some_and(|s| s.contains(&method.name));
                if taken {
                    continue;
                }
                owned.entry(target.clone()).or_default().insert(method.name.clone());
                injected
                    .entry(decl_index)
                    .or_default()
                    .insert(block.methods.len());
                let mut copy = method.clone();
                if !bindings.is_empty() {
                    rewrite::rewrite_fn(&mut copy, &mut BindParams(bindings));
                }
                block.methods.push(copy);
            }
        }
    }
    injected
}

/// The interface's type parameters, written as the conformance's arguments.
struct BindParams<'a>(&'a HashMap<String, TypeExpr>);

impl Rewrite for BindParams<'_> {
    fn ty(&mut self, t: &mut TypeExpr) {
        *t = t.substitute(&|n| self.0.get(n).cloned());
    }
}
