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
    /// Does `.clone()` on a value of this type run code the program wrote:
    /// a `clone` it declared, on the value itself or on anything a derived
    /// clone reaches?
    ///
    /// A closure anywhere inside answers yes. Its clone runs the clone
    /// function of whatever it carries (mem.closures/CV2), which the type
    /// doesn't show. That also sends a container of closures through the
    /// compiled clone that copies one element at a time, where a panic in
    /// one gives back the ones already copied; the runtime's one-pass copy
    /// leaked them.
    ///
    /// A type the table can't place answers yes: the safe direction, since
    /// the answer only ever stops an optimisation.
    pub fn clone_runs_program_code(&self, ty: &Type) -> bool {
        self.clone_runs_program_code_in(ty, &mut HashSet::new(), 0)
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

    /// The type whose clone `.clone()` on this one runs. A newtype has no
    /// layout of its own, so one that doesn't write its own `clone` clones as
    /// what it wraps: `type Cb = func() -> i64` clones as the closure, and
    /// `type Cbs = Vec<func() -> i64>` as that `Vec`. Anything else is itself.
    pub fn clone_as(&self, ty: &Type) -> Type {
        let mut ty = ty.clone();
        // A newtype over a newtype peels again; the checker refused cycles,
        // and the bound keeps a missed one from spinning.
        for _ in 0..8 {
            let (id, args) = match &ty {
                Type::Named(id) => (*id, &[][..]),
                Type::Generic { base, args } => (*base, &args[..]),
                _ => break,
            };
            let Some(TypeDef::NominalAlias { type_params, underlying, .. }) = self.get(id) else { break };
            if crate::reflect::instance_method(self, &ty, "clone")
                .is_some_and(|m| m.origin == MethodOrigin::Declared)
            {
                break;
            }
            let subst = Self::generic_field_subst(type_params, args);
            ty = Self::substitute_generic_field(underlying, &subst);
        }
        ty
    }

    fn clone_runs_program_code_in(&self, ty: &Type, seen: &mut HashSet<Type>, depth: usize) -> bool {
        let any = |tys: &mut dyn Iterator<Item = &Type>, seen: &mut HashSet<Type>| {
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
            | Type::RawPtr(_) | Type::ArrayView(_) | Type::SimdVector { .. } | Type::Len(_) | Type::Error => false,
            Type::Fn { .. } => true,
            Type::Array { elem, .. } => self.clone_runs_program_code_in(elem, seen, depth),
            // A new block holding a clone of the payload.
            Type::Heap(inner) => self.clone_runs_program_code_in(inner, seen, depth),
            Type::Tuple(elems) => any(&mut elems.iter(), seen),
            Type::Result { ok, err } => any(&mut [ok.as_ref(), err.as_ref()].into_iter(), seen),
            Type::Union(members) => any(&mut members.iter(), seen),
            // A `Shared` clone hands back another reference to the same
            // cell: nothing inside is cloned, and its mode argument
            // (`Readers`, `Mutex`) isn't a value at all.
            Type::Named(id) | Type::Generic { base: id, .. } if self.is_shared_id(*id) => false,
            Type::Named(id) => self.def_clone_runs_program_code(ty, *id, &[], seen, depth),
            Type::Generic { base, args } => self.def_clone_runs_program_code(ty, *base, args, seen, depth),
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
        seen: &mut HashSet<Type>,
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
        if !seen.insert(ty.clone()) {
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

fn type_arg(arg: &GenericArg) -> Option<&Type> {
    match arg {
        GenericArg::Type(t) => Some(t),
    }
}
