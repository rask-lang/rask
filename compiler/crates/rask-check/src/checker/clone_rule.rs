// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Whether `x.clone()` runs code the program wrote.
//!
//! Clone elision may replace a clone with a move only when nothing observable
//! is lost (comp.clone-elision CE3). A clone the compiler or the stdlib
//! supplies only duplicates storage; a `clone` the program wrote is a function
//! like any other, and dropping the call drops whatever it does.

use std::collections::HashSet;

use super::type_table::{TypeOwner, TypeTable};
use crate::{GenericArg, Type, TypeId};
use rask_types::{INSTANTIATION_LIMIT, INSTANTIATION_SIZE_LIMIT};
use rask_types::{MethodOrigin, TypeDef};

impl TypeTable {
    /// Does `.clone()` on a value of this type run a `clone` the program
    /// declared, on the value itself or on anything a derived clone reaches?
    ///
    /// A type the table can't place answers yes: the safe direction, since
    /// the answer only ever stops an optimisation.
    pub fn clone_runs_program_code(&self, ty: &Type) -> bool {
        self.clone_runs_program_code_in(ty, &mut Walk { seen: HashSet::new(), closures: false }, 0)
    }

    /// The same question for a clone that's about to be dropped: may it do
    /// anything a move wouldn't? A closure's clone runs the clone function
    /// of whatever it carries (mem.closures/CV2), which the type doesn't
    /// show, so here a closure anywhere inside answers yes. Clone elision
    /// asks this one; `clone_runs_program_code` asks which clone functions
    /// to build, and a closure's is the runtime's.
    pub fn clone_may_run_program_code(&self, ty: &Type) -> bool {
        self.clone_runs_program_code_in(ty, &mut Walk { seen: HashSet::new(), closures: true }, 0)
    }

    /// Can `.clone()` on this type be the runtime's one-pass copy
    /// (`copy_clone`) in place of the Rask body that clones each element?
    /// Only for the stdlib `Vec` and `Map`, and only where no element, key or
    /// value clone runs program code: then calling each one's clone would do
    /// exactly what the runtime's copy does.
    pub fn clones_by_runtime_copy(&self, ty: &Type) -> bool {
        let container = match ty {
            Type::Generic { base, .. } => {
                self.declared_by_stdlib(*base) && matches!(self.type_name(*base).as_str(), "Vec" | "Map")
            }
            Type::UnresolvedGeneric { name, .. } => matches!(name.as_str(), "Vec" | "Map"),
            _ => false,
        };
        container && !self.clone_runs_program_code(ty)
    }

    fn clone_runs_program_code_in(&self, ty: &Type, seen: &mut Walk, depth: usize) -> bool {
        let any = |tys: &mut dyn Iterator<Item = &Type>, seen: &mut Walk| {
            for t in tys {
                if self.clone_runs_program_code_in(t, seen, depth) {
                    return true;
                }
            }
            false
        };
        match ty {
            Type::Unit | Type::None | Type::Never | Type::Bool | Type::Char | Type::String | Type::Bytes
            | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64
            | Type::RawPtr(_) | Type::SimdVector { .. } | Type::Len(_) | Type::Error => false,
            Type::Fn { .. } => seen.closures,
            Type::Array { elem, .. } => self.clone_runs_program_code_in(elem, seen, depth),
            Type::Tuple(elems) => any(&mut elems.iter(), seen),
            Type::Result { ok, err } => any(&mut [ok.as_ref(), err.as_ref()].into_iter(), seen),
            Type::Union(members) => any(&mut members.iter(), seen),
            Type::Named(id) => self.def_clone_runs_program_code(ty, *id, &[], seen, depth),
            Type::Generic { base, args } => self.def_clone_runs_program_code(ty, *base, args, seen, depth),
            // A `Shared` clone hands back another reference to the same
            // cell: nothing inside is cloned, and its mode argument
            // (`Readers`, `Mutex`) isn't a value at all.
            Type::UnresolvedGeneric { name, .. } if name == "Shared" => false,
            // A stdlib container named but not entered in the table: its clone
            // is the runtime's, and what it holds decides the rest.
            Type::UnresolvedGeneric { args, .. } => {
                any(&mut args.iter().filter_map(type_arg), seen)
            }
            // A type parameter, an unsettled variable, a projection, an
            // interface object: nothing here says which `clone` runs.
            Type::UnresolvedNamed(_) | Type::Var(_) | Type::Assoc { .. }
            | Type::InterfaceObject { .. } => true,
        }
    }

    fn def_clone_runs_program_code(
        &self,
        ty: &Type,
        id: TypeId,
        args: &[GenericArg],
        seen: &mut Walk,
        depth: usize,
    ) -> bool {
        // The same instance reached again through its own fields adds nothing
        // new. Keyed by the whole type: `Vec<Pack>` inside `Vec<Wrap>` is a
        // different question. A type that grows at every level (`Vec<Grow<(T,
        // T)>>`) never repeats, and doubles each step, so it passes the size
        // limit long before the depth one. Past either, answer no: a clone
        // that ran program code down a chain without end would need an
        // instance of it per level, which no program can be compiled to. The
        // runtime's copy is the only clone such a type can have, and with
        // "yes" here monomorphization chased the chain until memory ran out.
        let nodes = std::cell::Cell::new(0usize);
        ty.contains(&|_| {
            nodes.set(nodes.get() + 1);
            false
        });
        if depth > INSTANTIATION_LIMIT || nodes.get() > INSTANTIATION_SIZE_LIMIT {
            return false;
        }
        if !seen.seen.insert(ty.clone()) {
            return false;
        }
        let depth = depth + 1;
        // A `clone` the program wrote for this instance, including one in a
        // narrowed block (`extend Bx<i64>`), which is stored under its own
        // name.
        if self.declared_by(id) != TypeOwner::Stdlib
            && crate::reflect::instance_method(self, ty, "clone")
                .is_some_and(|m| m.origin == MethodOrigin::Declared)
        {
            return true;
        }
        let Some(def) = self.get(id) else { return true };
        let (methods, type_params, parts): (&[rask_types::MethodSig], &[String], Vec<&Type>) = match def {
            TypeDef::Struct { methods, type_params, fields, .. } => {
                (methods, type_params, fields.iter().map(|(_, t)| t).collect())
            }
            TypeDef::Enum { methods, type_params, variants, .. } => {
                (methods, type_params, variants.iter().flat_map(|(_, f)| f.iter()).collect())
            }
            TypeDef::NominalAlias { methods, type_params, underlying, .. } => {
                (methods, type_params, vec![underlying])
            }
            TypeDef::Union { fields, .. } => (&[], &[], fields.iter().map(|(_, t)| t).collect()),
            TypeDef::Primitive { .. } => return false,
            TypeDef::Interface { .. } => return true,
        };
        let declared = methods
            .iter()
            .any(|m| m.name == "clone" && m.origin == MethodOrigin::Declared);
        if declared && self.declared_by(id) != TypeOwner::Stdlib {
            return true;
        }
        // A derived or structural clone clones each part; a stdlib clone
        // copies storage and clones what the type arguments put in it.
        let subst = Self::generic_field_subst(type_params, args);
        if declared {
            return args
                .iter()
                .filter_map(type_arg)
                .any(|t| self.clone_runs_program_code_in(t, seen, depth));
        }
        parts
            .into_iter()
            .any(|t| self.clone_runs_program_code_in(&Self::substitute_generic_field(t, &subst), seen, depth))
    }
}

/// Where a clone-runs-code walk has been, and whether a closure counts.
struct Walk {
    seen: HashSet<Type>,
    closures: bool,
}

fn type_arg(arg: &GenericArg) -> Option<&Type> {
    match arg {
        GenericArg::Type(t) => Some(t),
    }
}
