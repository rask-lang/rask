// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Which values are copied rather than moved: one rule, read by the ownership
//! pass for moves and by the checker for a `T: Copy` bound.

use crate::{Type, TypeTable};

/// What the Copy rule says about a type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyVerdict {
    Copy,
    Move,
    /// The type isn't settled enough to say: an inference variable, a name
    /// nothing resolved, a type parameter without a `Copy` bound.
    Unknown,
}

impl CopyVerdict {
    /// A compound is Copy when every part is; one part that moves is enough
    /// to move it.
    fn all(parts: impl IntoIterator<Item = CopyVerdict>) -> CopyVerdict {
        let mut out = CopyVerdict::Copy;
        for part in parts {
            match part {
                CopyVerdict::Move => return CopyVerdict::Move,
                CopyVerdict::Unknown => out = CopyVerdict::Unknown,
                CopyVerdict::Copy => {}
            }
        }
        out
    }

    /// All-Copy parts still move once the whole is wider than 16 bytes.
    fn within(self, size: usize) -> CopyVerdict {
        if self == CopyVerdict::Copy && size > 16 { CopyVerdict::Move } else { self }
    }

    /// `within`, for a type whose size may hang on a parameter of the body
    /// it is written in. There it leaves the size alone: `Pair<T>` fits at
    /// `Pair<i32>` and not at `Pair<i128>`, so only an instance knows, and
    /// the body is checked again once per type it's called with
    /// (mem.value/CP5). A `@copies` declaration too big at every argument
    /// was refused where it was declared (CP3), so nothing that copies here
    /// moves at every instance.
    fn within_unless_param(self, size: impl FnOnce() -> usize, sized_by_param: bool) -> CopyVerdict {
        if sized_by_param { self } else { self.within(size()) }
    }
}

/// How a verdict treats what it can't see and what's large.
#[derive(Clone, Copy)]
struct Rule {
    /// A type parameter without a `Copy` bound moves (type.generics/G1a),
    /// rather than staying unknown for a per-instance check.
    params_move: bool,
    /// A `@copies` type over 16 bytes moves (mem.value/CP3).
    capped: bool,
}

impl TypeTable {
    /// Map a generic struct/enum's own type parameter names to the concrete
    /// types plugged in at this instantiation (`Wrapping<u32>`'s `T` -> `u32`).
    /// Const-generic args have nothing to bind to a type parameter and are
    /// skipped.
    pub fn generic_field_subst(type_params: &[String], args: &[crate::GenericArg]) -> std::collections::HashMap<String, Type> {
        type_params.iter().zip(args.iter()).filter_map(|(name, arg)| match arg {
            crate::GenericArg::Type(t) => Some((name.clone(), (**t).clone())),
        }).collect()
    }

    /// Replace a struct/enum field's type parameter with the concrete type
    /// from `subst`, through the compound shapes a field can have.
    pub fn substitute_generic_field(ty: &Type, subst: &std::collections::HashMap<String, Type>) -> Type {
        match ty {
            Type::UnresolvedNamed(name) => subst.get(name).cloned().unwrap_or_else(|| ty.clone()),
            Type::Array { elem, len } => Type::Array {
                elem: Box::new(Self::substitute_generic_field(elem, subst)),
                len: len.map(|t| Self::substitute_generic_field(t, subst)),
            },
            Type::SimdVector { elem, lanes: len } => Type::SimdVector {
                elem: Box::new(Self::substitute_generic_field(elem, subst)),
                lanes: len.map(|t| Self::substitute_generic_field(t, subst)),
            },
            Type::Tuple(elems) => Type::Tuple(elems.iter().map(|e| Self::substitute_generic_field(e, subst)).collect()),
            ty if ty.is_option() => Type::option(Self::substitute_generic_field(ty.as_option().unwrap(), subst)),
            Type::Generic { base, args } => Type::Generic {
                base: *base,
                args: args.iter().map(|a| match a {
                    crate::GenericArg::Type(t) => crate::GenericArg::Type(Box::new(Self::substitute_generic_field(t, subst))),
                }).collect(),
            },
            _ => ty.clone(),
        }
    }

    /// Is a value of this type copied rather than moved (mem.value/VS1)?
    pub fn is_copy(&self, ty: &Type) -> bool {
        self.is_copy_with(ty, &rask_layout::no_params, &|_| false)
    }

    /// `is_copy` while checking, where the scope says which names are type
    /// parameters.
    pub fn is_copy_in_scope(&self, ty: &Type) -> bool {
        self.is_copy_with(ty, &|n| self.is_type_param_in_scope(n), &|_| false)
    }

    /// `is_copy`, with a say for type parameters: inside a generic body the
    /// caller knows which of its names are bounded by `Copy`.
    ///
    /// A type the rule can't place counts as a move: the safe direction for
    /// a move analysis.
    pub fn is_copy_with(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
    ) -> bool {
        self.copy_verdict_with(ty, is_param, param_is_copy) == CopyVerdict::Copy
    }

    /// The Copy rule, with "couldn't tell" kept apart from "moves". A check
    /// that rejects a program asks for `Move`: rejecting on an inference
    /// variable or a name nothing resolved would reject on a guess.
    pub fn copy_verdict_with(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
    ) -> CopyVerdict {
        self.copy_verdict_for(ty, is_param, param_is_copy, false)
    }

    /// `copy_verdict_with` for a check that holds a generic body to what
    /// `type.generics/G1a` says: a type parameter without a `Copy` bound is
    /// assumed to move, because the body is written for every `T` and one of
    /// them is a `Vec`. Plain `copy_verdict_with` leaves such a `T` unknown,
    /// which is right where the checker asks again per instantiation and
    /// wrong where nothing does (`let old = v[0]` on a `Vec<T>`, #1865).
    pub fn copy_verdict_params_move(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
    ) -> CopyVerdict {
        self.copy_verdict_for(ty, is_param, param_is_copy, true)
    }

    /// Is `ty` plain data (mem.value/VS5d)? A type that copies, or a tuple,
    /// fixed array or optional of plain data, or a `Lanes` of any width. It
    /// is what a `@copies` type may hold (CP2) and what `[x; n]` may repeat
    /// (VS11). A type parameter without a `Copy` bound is unknown, as for
    /// `copy_verdict_with`.
    pub fn plain_verdict_with(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
    ) -> CopyVerdict {
        self.plain_verdict_for(ty, is_param, param_is_copy, false)
    }

    /// `plain_verdict_with`, where a type parameter without a `Copy` bound
    /// moves (type.generics/G1a), as for `copy_verdict_params_move`.
    pub fn plain_verdict_params_move(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
    ) -> CopyVerdict {
        self.plain_verdict_for(ty, is_param, param_is_copy, true)
    }

    /// What `[x; n]` may repeat (mem.value/VS11): plain data, except that a
    /// `@copies` type is judged by its fields alone, at any size. The 16-byte
    /// cap keeps a hidden copy cheap; the n copies a repeat makes are written
    /// out, so it doesn't apply there. A type parameter without a `Copy`
    /// bound moves, as for `plain_verdict_params_move`.
    pub fn repeatable_verdict(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
    ) -> CopyVerdict {
        self.plain_verdict_by(ty, is_param, param_is_copy, Rule { params_move: true, capped: false })
    }

    fn plain_verdict_for(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
        params_move: bool,
    ) -> CopyVerdict {
        self.plain_verdict_by(ty, is_param, param_is_copy, Rule { params_move, capped: true })
    }

    fn copy_verdict_for(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
        params_move: bool,
    ) -> CopyVerdict {
        self.copy_verdict_by(ty, is_param, param_is_copy, Rule { params_move, capped: true })
    }

    fn plain_verdict_by(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
        rule: Rule,
    ) -> CopyVerdict {
        let plain = |t: &Type| self.plain_verdict_by(t, is_param, param_is_copy, rule);
        match ty {
            Type::Tuple(elems) => CopyVerdict::all(elems.iter().map(plain)),
            Type::Array { elem, .. } => plain(elem),
            ty if ty.is_option() => plain(ty.as_option().unwrap()),
            Type::SimdVector { .. } => CopyVerdict::Copy,
            _ => self.copy_verdict_by(ty, is_param, param_is_copy, rule),
        }
    }

    fn copy_verdict_by(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
        rule: Rule,
    ) -> CopyVerdict {
        use CopyVerdict::{Copy, Move, Unknown};
        // L1: a linear value is never Copy, whatever its size or its fields.
        // `@resource struct Conn { id: i64 }` is eight bytes of Copy field, so
        // this said Copy — and `consume_arg` skips a Copy argument, so passing a
        // connection to a `take` parameter consumed nothing and the caller was
        // then told it had leaked the value it had just handed away.
        if self.is_linear_value(ty) {
            return Move;
        }
        // A sequence is the closure that drives it (type.sequence/SEQ36), and
        // a closure moves (mem.closures/CV1). Read as an empty struct it was a
        // zero-byte Copy, so a `map` over a `walk()` held a copy of the walk
        // that owned nothing and kept nothing the walk pointed at alive.
        if self.is_lang(ty, rask_types::LangItem::Sequence) || self.is_lang(ty, rask_types::LangItem::SequenceMut) {
            return Move;
        }
        // A `Shared` is a counted reference to its box: a second copy is a
        // reference the count never took, so `[sh; 2]` released one box
        // twice. Its declaration has no fields for the rule below to read.
        if self.shared_args(ty).is_some() {
            return Move;
        }
        // A type that contains itself was rejected for having no size, so
        // its fields hold a name that never settles; there is nothing to
        // measure (#1973).
        if let Type::Named(id) | Type::Generic { base: id, .. } = ty {
            if self.sizeless.contains(id) {
                return Move;
            }
        }
        let verdict = |t: &Type| self.copy_verdict_by(t, is_param, param_is_copy, rule);
        let plain = |t: &Type| self.plain_verdict_by(t, is_param, param_is_copy, rule);
        // An uncapped rule measures nothing: every size fits.
        let size = || if rule.capped { self.copy_size(ty, is_param) } else { 0 };
        let sized_by_param = ty.mentions_type_param(is_param);
        match ty {
            Type::Unit | Type::None | Type::Bool | Type::Char => Copy,
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize => Copy,
            Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize => Copy,
            Type::F32 | Type::F64 => Copy,
            Type::Never => Copy,
            // A length, standing as a type argument; never a value.
            Type::Len(_) => Copy,

            // String is Copy (immutable, refcounted, 16 bytes — std.strings/S1)
            Type::String => Copy,
            // So is bytes, for the same reasons (std.bytes/BY1)
            Type::Bytes => Copy,

            // VS5c: a tuple or a fixed array has no declaration to say it
            // copies, so it moves, whatever it holds.
            Type::Array { .. } | Type::Tuple(_) => Move,
            // type.arrays/AR3: two words pointing at elements someone else
            // owns. Copying one copies no element and frees nothing.
            Type::ArrayView(_) => Copy,
            // VS5b: `T?` is `T` or nothing, so it copies exactly when `T`
            // does, with no size test: `string?` copies at 24 bytes.
            ty if ty.is_option() => verdict(ty.as_option().unwrap()),

            // Result: NOT Copy (usually contains error info)
            Type::Result { .. } => Move,

            // Union: NOT Copy (error union types)
            Type::Union(_) => Move,

            // A non-generic runtime handle (`Random`, `File`, ...) declares no
            // fields, so the field rule below would call it a zero-byte Copy
            // and two names would free one block.
            Type::Named(type_id) if self.is_handle(*type_id) => Move,

            // VS5: a struct or a data-carrying enum copies only when declared
            // `@copies`, and then only if its fields are plain data within 16
            // bytes. The declaration check (CP4) rejects a non-generic one
            // that isn't, so here that test only decides generic
            // instantiations (CP5).
            Type::Named(type_id) => match self.get(*type_id) {
                None => Unknown,
                Some(rask_types::TypeDef::Struct { fields, copies, .. }) => {
                    if !*copies {
                        return Move;
                    }
                    CopyVerdict::all(fields.iter().map(|(_, t)| plain(t))).within(size())
                }
                Some(rask_types::TypeDef::Enum { variants, copies, .. }) => {
                    // VS5a: a set of names is a number.
                    if variants.iter().all(|(_, data)| data.is_empty()) {
                        return Copy;
                    }
                    if !*copies {
                        return Move;
                    }
                    CopyVerdict::all(variants.iter().flat_map(|(_, data)| data.iter().map(plain))).within(size())
                }
                // A primitive is always Copy; it never reaches here as a
                // `Named` anyway.
                Some(rask_types::TypeDef::Primitive { .. }) => Copy,
                Some(rask_types::TypeDef::Interface { .. }) => Move,
                // VS1: a union has no `@copies` to take.
                Some(rask_types::TypeDef::Union { .. }) => Move,
                Some(rask_types::TypeDef::NominalAlias { underlying, .. }) => verdict(underlying),
            },

            // A `Link` is Copy: a machine word naming a node,
            // whose whole point is to be duplicated freely (mem.racks). For
            // `Link<T>` the rack spec says so from the other side — RK5 has
            // using one after its node is deleted reported "as a use after free
            // rather than as a move", which only reads as a rule if links copy.
            // Without it, `v.push(link)` consumed the name and a later
            // `rack.delete(link)` drew a bogus use-after-move.
            //
            // Every other runtime handle (Vec, Map, Rack, ...) has no fields
            // visible to the type system — its storage is the runtime's — so
            // field-based inference can't see it, and it moves.
            //
            // A `@copies` generic struct (`struct Wrapping<T> { value: T }`)
            // copies at an instantiation whose fields are plain data within
            // 16 bytes, and moves at one that isn't (mem.value/CP5).
            Type::Generic { base, args } => {
                if self.is_handle(*base) {
                    return if self.type_name(*base) == "Link" { Copy } else { Move };
                }
                match self.get(*base) {
                    None => Unknown,
                    Some(rask_types::TypeDef::Struct { type_params, fields, copies, .. }) => {
                        if !*copies {
                            return Move;
                        }
                        let subst = Self::generic_field_subst(type_params, args);
                        CopyVerdict::all(fields.iter().map(|(_, t)| plain(&Self::substitute_generic_field(t, &subst))))
                            .within_unless_param(size, sized_by_param)
                    }
                    Some(rask_types::TypeDef::Enum { type_params, variants, copies, .. }) => {
                        if variants.iter().all(|(_, data)| data.is_empty()) {
                            return Copy;
                        }
                        if !*copies {
                            return Move;
                        }
                        let subst = Self::generic_field_subst(type_params, args);
                        CopyVerdict::all(variants.iter().flat_map(|(_, data)| {
                            data.iter().map(|t| plain(&Self::substitute_generic_field(t, &subst)))
                        }))
                        .within_unless_param(size, sized_by_param)
                    }
                    Some(rask_types::TypeDef::Primitive { .. }) => Copy,
                    Some(rask_types::TypeDef::Interface { .. }) => Move,
                    // Unions aren't generic (no type_params to substitute) —
                    // reaching this arm through a `Type::Generic` would mean
                    // a union name got parsed with type arguments, which
                    // shouldn't happen.
                    Some(rask_types::TypeDef::Union { .. }) => Move,
                    Some(rask_types::TypeDef::NominalAlias { type_params, underlying, .. }) => {
                        let subst = Self::generic_field_subst(type_params, args);
                        verdict(&Self::substitute_generic_field(underlying, &subst))
                    }
                }
            }

            // A function value owns its environment (mem.value/VS3.2).
            Type::Fn { .. } => Move,

            // An inference variable that never settled.
            Type::Var(_) => Unknown,

            // AT6: a projection is read off a conformance during type
            // checking, so one reaching here never resolved.
            Type::Assoc { .. } => Unknown,

            // Raw pointers are always Copy (just an address)
            Type::RawPtr(_) => Copy,

            // A block has one owner, who frees it (mem.shared-rack-heap).
            Type::Heap(_) => Move,

            // A `Lanes<T, N>` copies at 16 bytes or less (type.simd/T6). A
            // lane type or count that is a parameter of the generic body is
            // each instance's to size, as for a `@copies` generic.
            Type::SimdVector { .. } => Copy.within_unless_param(size, sized_by_param),

            // An unresolved `Link` is still a `Link`, however it was spelled.
            // The channel ends stay unresolved by name (`Sender<T>`), and each
            // copy of one would be a reference the count never took.
            Type::UnresolvedGeneric { name, .. } => {
                if name.as_str() == "Link" {
                    Copy
                } else if self.resolve_name(name).is_some_and(|id| self.is_handle(id)) {
                    Move
                } else {
                    Unknown
                }
            }
            // A type parameter is Copy where its bound says so (`T: Copy`);
            // the caller knows which names those are. Without the bound it
            // may still be Copy at some instantiation, unless the caller
            // asked for G1a's reading, where it moves. A name nobody says is
            // a parameter nothing resolved, and that stays unknown.
            Type::UnresolvedNamed(name) => {
                if param_is_copy(name) {
                    Copy
                } else if rule.params_move && is_param(name) {
                    Move
                } else {
                    Unknown
                }
            }

            // Interface objects: never Copy (TR11 — owns heap data)
            Type::InterfaceObject { .. } => Move,

            // Error: don't report more errors
            Type::Error => Copy,
        }
    }
}

impl TypeTable {
    /// Is a value of `ty` bytes with nothing behind them to release or
    /// consume? Then a store over one loses nothing, and a raw byte copy of
    /// one is a whole value (mem.unsafe/PT9). Not the Copy rule: a `string`
    /// copies by taking a count, and a store over one drops none.
    ///
    /// `None` when the type isn't settled enough to say. A type parameter
    /// counts as holding something: the body is written for every `T`, and
    /// one of them is a `Vec`.
    pub fn holds_nothing(&self, ty: &Type, is_param: rask_layout::IsParam) -> Option<bool> {
        self.holds_nothing_at(ty, is_param, 0)
    }

    fn holds_nothing_at(&self, ty: &Type, is_param: rask_layout::IsParam, depth: u32) -> Option<bool> {
        // Deeper than any real nesting; a recursive type goes through a `Heap`.
        if depth > 32 {
            return Some(false);
        }
        if self.is_linear_value(ty) {
            return Some(false);
        }
        let all = |parts: &mut dyn Iterator<Item = Type>| -> Option<bool> {
            let mut out = Some(true);
            for t in parts {
                match self.holds_nothing_at(&t, is_param, depth + 1) {
                    Some(false) => return Some(false),
                    None => out = None,
                    Some(true) => {}
                }
            }
            out
        };
        match ty {
            Type::Unit | Type::None | Type::Never | Type::Bool | Type::Char | Type::Len(_) => Some(true),
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize => Some(true),
            Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize => Some(true),
            Type::F32 | Type::F64 | Type::RawPtr(_) | Type::SimdVector { .. } => Some(true),
            Type::Var(_) | Type::Error => None,
            Type::UnresolvedNamed(name) if is_param(name) => Some(false),
            Type::Tuple(parts) => all(&mut parts.iter().cloned()),
            Type::Array { elem, .. } => self.holds_nothing_at(elem, is_param, depth + 1),
            t if t.is_option() => self.holds_nothing_at(t.as_option().unwrap(), is_param, depth + 1),
            Type::Named(id) => match self.get(*id) {
                _ if self.is_handle(*id) => Some(false),
                Some(rask_types::TypeDef::Struct { fields, .. }) => all(&mut fields.iter().map(|(_, t)| t.clone())),
                Some(rask_types::TypeDef::Enum { variants, .. }) => {
                    all(&mut variants.iter().flat_map(|(_, data)| data.iter().cloned()))
                }
                Some(rask_types::TypeDef::Union { .. }) | Some(rask_types::TypeDef::Primitive { .. }) => Some(true),
                Some(rask_types::TypeDef::NominalAlias { underlying, .. }) => {
                    self.holds_nothing_at(underlying, is_param, depth + 1)
                }
                Some(rask_types::TypeDef::Interface { .. }) => Some(false),
                None => None,
            },
            Type::Generic { base, args } => {
                // `Sequence<T>` is declared as an empty struct, but its value
                // is the closure that drives it, environment and all.
                if [self.stdlib_type("Sequence"), self.stdlib_type("SequenceMut")].contains(&Some(*base)) {
                    return Some(false);
                }
                if self.is_handle(*base) {
                    // A link names a node and owns nothing; every other
                    // handle owns its storage.
                    return Some(self.type_name(*base) == "Link");
                }
                match self.get(*base) {
                    Some(rask_types::TypeDef::Struct { type_params, fields, .. }) => {
                        let subst = Self::generic_field_subst(type_params, args);
                        all(&mut fields.iter().map(|(_, t)| Self::substitute_generic_field(t, &subst)))
                    }
                    Some(rask_types::TypeDef::Enum { type_params, variants, .. }) => {
                        let subst = Self::generic_field_subst(type_params, args);
                        all(&mut variants
                            .iter()
                            .flat_map(|(_, data)| data.iter().map(|t| Self::substitute_generic_field(t, &subst))))
                    }
                    Some(rask_types::TypeDef::NominalAlias { type_params, underlying, .. }) => {
                        let subst = Self::generic_field_subst(type_params, args);
                        self.holds_nothing_at(&Self::substitute_generic_field(underlying, &subst), is_param, depth + 1)
                    }
                    Some(rask_types::TypeDef::Primitive { .. }) => Some(true),
                    Some(_) => Some(false),
                    None => None,
                }
            }
            // A string's buffer, a closure's environment, a result's error,
            // an `any` box: all something to release.
            _ => Some(false),
        }
    }
}

/// Why a type moves rather than copies, for the message that says so.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MoveCause {
    /// A struct or data-carrying enum without `@copies` (mem.value/VS5).
    /// `fits` is its size when `@copies` would be accepted: every field
    /// plain data, 16 bytes at most.
    NotDeclaredCopies { type_name: String, fits: Option<usize> },
    /// Plain data, wider than the 16 bytes a copying type may be: a struct
    /// that can't be `@copies`, a `@copies` generic at a big argument, a
    /// wide `Lanes`.
    SizeExceedsThreshold { type_name: String, size: usize },
    /// The move a generic body makes of a value only at this instance: the
    /// body as written copies it (`Pair<T>`, `Lanes<T, N>`), and the type the
    /// call supplies doesn't fit 16 bytes (mem.value/CP5). The ownership
    /// check reports it at that call. Holds the instance's own reason.
    AtInstance(Box<MoveCause>),
    /// A tuple always moves (VS5c). `fits` says a `@copies` struct with
    /// these field types would copy; `parts` names them for the suggestion.
    Tuple { type_name: String, parts: Vec<String>, fits: bool },
    /// A fixed array always moves (VS5c). `fits` as for `Tuple`.
    Array { type_name: String, fits: bool },
    /// A part owns heap memory (`Vec`, `Map`, a moving field of a `@copies`
    /// generic at this instantiation).
    OwnsHeapMemory { type_name: String },
    /// A linear value: consumed exactly once (mem.linear/L1).
    Resource { type_name: String },
    /// A `Heap<T>` box: consuming it frees the block (mem.heap).
    HeapBox,
    /// Nothing to blame: a type parameter, a type not settled enough to say.
    Unknown,
}

impl TypeTable {
    /// Which part of the copy rule makes `ty` move. `is_param` and
    /// `param_is_copy` are as for `copy_verdict_with`.
    pub fn move_cause(
        &self,
        ty: &Type,
        is_param: rask_layout::IsParam,
        param_is_copy: &dyn Fn(&str) -> bool,
    ) -> MoveCause {
        let type_name = format!("{}", self.display_type_names(ty));
        // Before anything else: a resource moves because it's linear, and
        // blaming a missing `@copies` suggested `.clone()` on a value that
        // has none.
        if ty.heap_payload().is_some() {
            return MoveCause::HeapBox;
        }
        if self.is_linear_value(ty) {
            return MoveCause::Resource { type_name };
        }
        // A type the rule can't place has nothing to blame.
        if self.copy_verdict_with(ty, is_param, param_is_copy) != CopyVerdict::Move {
            return MoveCause::Unknown;
        }
        let plain = |t: &Type| self.plain_verdict_with(t, is_param, param_is_copy) == CopyVerdict::Copy;
        // Sized only once every part is plain data: a type holding a `Vec`
        // moves whatever its size, and sizing a generic body's type warns.
        let size = || self.copy_size(ty, is_param);
        let (base, args) = match ty {
            Type::Named(id) => (*id, &[][..]),
            Type::Generic { base, args } => (*base, &args[..]),
            Type::Tuple(parts) => {
                return MoveCause::Tuple {
                    type_name,
                    parts: parts.iter().map(|p| format!("{}", self.display_type_names(p))).collect(),
                    fits: parts.iter().all(plain) && size() <= 16,
                }
            }
            Type::Array { elem, .. } => return MoveCause::Array { type_name, fits: plain(elem) && size() <= 16 },
            ty if ty.is_option() => return self.move_cause(ty.as_option().unwrap(), is_param, param_is_copy),
            Type::SimdVector { .. } => return MoveCause::SizeExceedsThreshold { type_name, size: size() },
            _ => return MoveCause::Unknown,
        };
        // The compiler-provided generics have no fields to blame.
        if self.is_handle(base) {
            return if matches!(self.type_name(base).as_str(), "Vec" | "Map") {
                MoveCause::OwnsHeapMemory { type_name }
            } else {
                MoveCause::Unknown
            };
        }
        let (type_params, field_types, copies): (&[_], Vec<&Type>, bool) = match self.get(base) {
            Some(rask_types::TypeDef::Struct { type_params, fields, copies, .. }) => {
                (type_params.as_slice(), fields.iter().map(|(_, t)| t).collect(), *copies)
            }
            Some(rask_types::TypeDef::Enum { type_params, variants, copies, .. }) => {
                (type_params.as_slice(), variants.iter().flat_map(|(_, data)| data.iter()).collect(), *copies)
            }
            _ => return MoveCause::Unknown,
        };
        let subst = Self::generic_field_subst(type_params, args);
        let all_plain = field_types.iter().all(|t| plain(&Self::substitute_generic_field(t, &subst)));
        if !all_plain {
            return if copies {
                MoveCause::OwnsHeapMemory { type_name }
            } else {
                MoveCause::NotDeclaredCopies { type_name, fits: None }
            };
        }
        let size = size();
        match (copies, size <= 16) {
            (_, false) => MoveCause::SizeExceedsThreshold { type_name, size },
            (false, true) => MoveCause::NotDeclaredCopies { type_name, fits: Some(size) },
            // A `@copies` type of plain data within the cap copies.
            (true, true) => MoveCause::Unknown,
        }
    }
}

impl MoveCause {
    /// The note and help a move error carries, for the value named `name`
    /// (mem.value, Error Messages). `None` when the cause has its own
    /// wording at each site (`Resource`, `HeapBox`, `Unknown`).
    pub fn note_and_help(&self, name: &str) -> Option<(String, String)> {
        let clone = format!("add `{name}.clone()` if you need an independent copy");
        Some(match self {
            MoveCause::AtInstance(cause) => return cause.note_and_help(name),
            MoveCause::NotDeclaredCopies { type_name, fits: Some(size) } => (
                format!("`{type_name}` moves: its declaration has no `@copies`"),
                format!(
                    "declare `{type_name}` as `@copies` ({size} bytes, every field copies), or add `{name}.clone()` here"
                ),
            ),
            MoveCause::NotDeclaredCopies { type_name, fits: None } => {
                (format!("`{type_name}` moves: its declaration has no `@copies`"), clone)
            }
            MoveCause::SizeExceedsThreshold { type_name, size } => (
                format!(
                    "`{type_name}` moves: it is {size} bytes, and only a type of 16 bytes or less can be `@copies`"
                ),
                clone,
            ),
            MoveCause::Tuple { type_name, parts, fits } => (
                format!("`{type_name}` moves: a tuple always does"),
                if *fits {
                    let what = if parts.len() == 2 { "the pair" } else { "it" };
                    format!(
                        "add `{name}.clone()` here, or give {what} a name: a `@copies` struct with {}",
                        field_list(parts)
                    )
                } else {
                    clone
                },
            ),
            MoveCause::Array { type_name, fits } => (
                format!("`{type_name}` moves: a fixed array always does"),
                if *fits {
                    format!("add `{name}.clone()` here, or give it a name: a `@copies` struct holding the `{type_name}`")
                } else {
                    clone
                },
            ),
            MoveCause::OwnsHeapMemory { type_name } => (format!("`{type_name}` moves: it owns heap memory"), clone),
            MoveCause::Resource { .. } | MoveCause::HeapBox | MoveCause::Unknown => return None,
        })
    }
}

/// "two `i32` fields", or "fields of type `i32`, `bool`".
fn field_list(parts: &[String]) -> String {
    const COUNTS: [&str; 7] = ["", "one", "two", "three", "four", "five", "six"];
    match parts.first() {
        Some(first) if parts.iter().all(|p| p == first) && parts.len() < COUNTS.len() => {
            let plural = if parts.len() == 1 { "" } else { "s" };
            format!("{} `{first}` field{plural}", COUNTS[parts.len()])
        }
        _ => {
            let names: Vec<String> = parts.iter().map(|p| format!("`{p}`")).collect();
            format!("fields of type {}", names.join(", "))
        }
    }
}
