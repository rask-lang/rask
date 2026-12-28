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
use rask_ast::package::Packages;
use rask_ast::rewrite::{self, Rewrite};
use rask_ast::ty::TypeExpr;
use std::collections::{HashMap, HashSet};

use crate::scope::{Key, Owner, Scope};

/// Injected method positions, keyed by declaration index. The caller gives these
/// bodies fresh NodeIds — a clone carries the interface's own ids, and `node_types`
/// is keyed by id, so two conformers would overwrite each other's inferred
/// types.
pub(crate) type Injected = HashMap<usize, HashSet<usize>>;

/// Copy each interface default into the conformers that lack it. `stdlib`
/// holds the stdlib's interfaces, for a program type conforming to one
/// (`Bytes implements io.Reader`). Such a copy keeps the stdlib's spans,
/// which is how resolve and the checker know to read its body under the
/// stdlib's names: it says `IoError` and calls io.rk's private helpers, and
/// the program may have neither in scope (#1624).
///
/// Interfaces and conformers are looked up through `packages`: two packages
/// may each declare a `Shape` with its own defaults, and a conformance takes
/// the one its package's code means.
pub(crate) fn inject(decls: &mut [Decl], stdlib: &[Decl], packages: &Packages) -> Injected {
    let scope = Scope::new(decls, packages);
    let mut interfaces: HashMap<Key, Interface> = HashMap::new();
    for (decl, from_stdlib) in decls.iter().map(|d| (d, false)).chain(stdlib.iter().map(|d| (d, true))) {
        let DeclKind::Interface(t) = &decl.kind else { continue };
        // A `duck interface` is satisfied by shape, so there's no `extend` block
        // to put a copy in.
        if t.is_duck {
            continue;
        }
        interfaces.insert(
            scope.key(decl, from_stdlib, &t.name),
            Interface {
                supers: t.super_interfaces.clone(),
                defaults: t.methods.iter().filter(|m| !m.body.is_empty()).cloned().collect(),
                params: t.type_params.iter().map(|p| p.name.clone()).collect(),
            },
        );
    }
    if interfaces.values().all(|i| i.defaults.is_empty()) {
        return Injected::new();
    }
    // The interface a name means, read where it was written: in a package's
    // code (its own, then what it imports, then the stdlib's), or in a stdlib
    // interface's header, where io.rk's bare `Reader` is the stdlib's.
    let find = |from: Owner, name: &str| -> Option<Key> {
        let path: Vec<String> = name.split('.').map(str::to_string).collect();
        match from {
            Owner::Stdlib => {
                let key = (Owner::Stdlib, path.last()?.clone());
                interfaces.contains_key(&key).then_some(key)
            }
            Owner::Program(at) => scope.type_at(at, &path, path.len() - 1, |k| interfaces.contains_key(k)),
        }
    };

    // The program's own structs and enums, so a conformance block finds the
    // type it extends.
    let types: HashSet<Key> = decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Struct(s) => Some(scope.key(d, false, &s.name)),
            DeclKind::Enum(e) => Some(scope.key(d, false, &e.name)),
            _ => None,
        })
        .collect();
    let type_of = |decl: &Decl, written: &str| -> Key {
        let at = packages.at(decl.span);
        let path: Vec<String> = written.split('.').map(str::to_string).collect();
        scope
            .type_at(at, &path, path.len() - 1, |k| types.contains(k))
            .unwrap_or_else(|| scope.key(decl, false, written))
    };

    // Every method each type already has, and where: its own declaration or
    // an `extend` block (`None`, which covers every conformance), or the block
    // conforming to an interface (`Some(header)`). A default is inherited only
    // where the type says nothing, across the whole type, not just the block
    // naming the interface. One exception: `Render<Html>` and `Render<Text>`
    // are two conformances, each with its own `render` and so its own copy of
    // a default (type.generics/GT7, #1759).
    let mut owned: HashMap<(Key, String), Vec<Option<TypeExpr>>> = HashMap::new();
    for decl in decls.iter() {
        let (ty, methods, header) = match &decl.kind {
            DeclKind::Struct(s) => (scope.key(decl, false, &s.name), &s.methods, None),
            DeclKind::Enum(e) => (scope.key(decl, false, &e.name), &e.methods, None),
            DeclKind::Impl(i) => (type_of(decl, &i.target_ty.name().unwrap_or_default()), &i.methods, i.interface.clone()),
            _ => continue,
        };
        for m in methods {
            owned.entry((ty.clone(), m.name.clone())).or_default().push(header.clone());
        }
    }
    // Taken unless every block that has it conforms to the same interface as
    // `header` at other arguments.
    let taken = |owned: &HashMap<(Key, String), Vec<Option<TypeExpr>>>, ty: &Key, method: &str, header: &Option<TypeExpr>| {
        owned.get(&(ty.clone(), method.to_string())).is_some_and(|sites| {
            sites.iter().any(|site| match (site, header) {
                (Some(site), Some(header)) => site.name() != header.name() || site.args() == header.args(),
                _ => true,
            })
        })
    };

    let mut injected = Injected::new();
    for (decl_index, decl) in decls.iter_mut().enumerate() {
        let target = match &decl.kind {
            DeclKind::Impl(block) if block.interface.is_some() => {
                type_of(decl, &block.target_ty.name().unwrap_or_default())
            }
            _ => continue,
        };
        let at = packages.at(decl.span);
        let DeclKind::Impl(block) = &mut decl.kind else { continue };

        // The header's interfaces and everything above them: a default declared two
        // levels up is still part of what this block promises. Each comes with its
        // parameters bound: `Report implements Render<Html>` binds `Render`'s `F` to
        // `Html` in every default copied from it, and a super-interface's arguments
        // are read with the sub-interface's bindings applied. A super-interface's
        // name is read where its interface was declared.
        let mut claimed: Vec<(Key, HashMap<String, TypeExpr>)> = Vec::new();
        let mut queue: Vec<(TypeExpr, Owner)> = block.interface.iter().map(|t| (t.clone(), Owner::Program(at))).collect();
        while let Some((applied, from)) = queue.pop() {
            let Some(name) = applied.name() else { continue };
            let Some(key) = find(from, &name) else { continue };
            if claimed.iter().any(|(k, _)| *k == key) {
                continue;
            }
            let interface = &interfaces[&key];
            let bindings: HashMap<String, TypeExpr> =
                interface.params.iter().cloned().zip(applied.args().iter().cloned()).collect();
            queue.extend(interface.supers.iter().map(|s| (s.substitute(&|n| bindings.get(n).cloned()), key.0)));
            claimed.push((key, bindings));
        }

        for (key, bindings) in &claimed {
            for method in &interfaces[key].defaults {
                if taken(&owned, &target, &method.name, &block.interface) {
                    continue;
                }
                owned.entry((target.clone(), method.name.clone())).or_default().push(block.interface.clone());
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

/// An interface's super-interfaces as written, the methods that came with a
/// body, and its type parameters (GT1), bound per conformance.
struct Interface {
    supers: Vec<TypeExpr>,
    defaults: Vec<FnDecl>,
    params: Vec<String>,
}

/// The interface's type parameters, written as the conformance's arguments.
struct BindParams<'a>(&'a HashMap<String, TypeExpr>);

impl Rewrite for BindParams<'_> {
    fn ty(&mut self, t: &mut TypeExpr) {
        *t = t.substitute(&|n| self.0.get(n).cloned());
    }
}
