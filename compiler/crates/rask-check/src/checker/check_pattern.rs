// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Pattern type checking.

use std::collections::HashMap;

use rask_ast::expr::{Expr, ExprKind, Pattern, PatternKind};
use rask_ast::Span;

use super::errors::TypeError;
use super::inference::TypeConstraint;
use super::parse_type::resolve_type_expr;
use rask_ast::ty::TypeExpr;
use rask_types::TypeDef;
use super::type_table::{TypeTable, WrittenType};
use super::TypeChecker;

use rask_types::{GenericArg, Type};

/// Recursively resolve `UnresolvedNamed` and `UnresolvedGeneric` to `Named`
/// and `Generic` where the type table knows the name. Matches `resolve_named`
/// but walks into `Option`, `Result`, `Generic`, `Tuple`, `Array`,
/// `Fn`, and `Union` so two types built from different sources compare equal.
pub(super) fn normalize_type(ty: &Type, types: &TypeTable) -> Type {
    match ty {
        // A type parameter in scope stays one, even when a type shares its
        // name: `Duration` in `extend Either<Duration, Output>`.
        Type::UnresolvedNamed(name) if types.is_type_param_in_scope(name) => ty.clone(),
        Type::UnresolvedNamed(name) => {
            if let Some(id) = types.get_type_id(name) {
                return Type::Named(id);
            }
            ty.clone()
        }
        Type::UnresolvedGeneric { name, args } => {
            let normalized_args: Vec<GenericArg> = args
                .iter()
                .map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(Box::new(normalize_type(t, types))),
                })
                .collect();
            if let Some(id) = types.get_type_id(name) {
                Type::Generic { base: id, args: normalized_args }
            } else {
                Type::UnresolvedGeneric { name: name.clone(), args: normalized_args }
            }
        }
        Type::Result { ok, err } if **err == Type::None => {
            Type::option(normalize_type(ok, types))
        }
        Type::Result { ok, err } => Type::Result {
            ok: Box::new(normalize_type(ok, types)),
            err: Box::new(normalize_type(err, types)),
        },
        Type::Generic { base, args } => Type::Generic {
            base: *base,
            args: args.iter().map(|a| match a {
                GenericArg::Type(t) => GenericArg::Type(Box::new(normalize_type(t, types))),
            }).collect(),
        },
        Type::Heap(inner) => Type::Heap(Box::new(normalize_type(inner, types))),
        Type::Tuple(elems) => Type::Tuple(elems.iter().map(|e| normalize_type(e, types)).collect()),
        Type::Array { elem, len } => Type::Array {
            elem: Box::new(normalize_type(elem, types)),
            len: len.map(|t| normalize_type(t, types)),
        },
        Type::SimdVector { elem, lanes: len } => Type::SimdVector {
            elem: Box::new(normalize_type(elem, types)),
            lanes: len.map(|t| normalize_type(t, types)),
        },
        Type::Fn { params, ret } => Type::Fn {
            params: params.iter().map(|p| p.map(|p| normalize_type(p, types))).collect(),
            ret: Box::new(normalize_type(ret, types)),
        },
        Type::Union(variants) => Type::Union(variants.iter().map(|v| normalize_type(v, types)).collect()),
        t @ Type::InterfaceObject { .. } => t.map_interface_args(|a| normalize_type(a, types)),
        _ => ty.clone(),
    }
}

/// The leaf types a two-branch value can actually hold, normalized and with
/// the outermost error last. `T?` gives `[T, none]`; a flat `T? or E` gives
/// `[T, none, E]`, because the layers stay distinct (OPT30) and each one is
/// separately matchable.
pub(super) fn two_branch_leaves(
    ctx: &super::inference::InferenceContext,
    types: &TypeTable,
    ty: &Type,
) -> Vec<Type> {
    let resolved = ctx.apply(ty);
    let Type::Result { ok, err } = &resolved else {
        return vec![normalize_type(&resolved, types)];
    };
    let mut leaves = two_branch_leaves(ctx, types, ok);
    match normalize_type(&ctx.apply(err), types) {
        Type::Union(variants) => leaves.extend(variants),
        other => leaves.push(other),
    }
    leaves
}

/// Resolve a written type, or UnresolvedNamed when it names nothing known.
fn resolve_type_name(ty: &TypeExpr, types: &TypeTable) -> Type {
    resolve_type_expr(ty, types).unwrap_or_else(|_| Type::UnresolvedNamed(ty.to_string()))
}

impl TypeChecker {
    /// Which of `branches` a written type names, compared as resolved types:
    /// `usize` names a `u64` branch on a 64-bit target. A generic branch
    /// written without its arguments (`CasFailed` for `CasFailed<i64>`) counts
    /// when exactly one branch has that head. `None` when the name isn't a
    /// known type, or names none of them.
    pub(super) fn branch_named(&self, ty: &TypeExpr, branches: &[Type]) -> Option<usize> {
        let named = resolve_type_name(ty, &self.types);
        if let Type::UnresolvedNamed(n) = &named {
            // A type parameter names no type in the table, but it does name
            // a branch: inside `func f<T, E>(v: T or E)` the arm `T as x` is
            // the `T` side. Without this a generic body couldn't match a
            // `T or E` exhaustively at all (#1439).
            let is_param = self.types.is_type_param_in_scope(n);
            return if is_param { branches.iter().position(|b| *b == named) } else { None };
        }
        let named = normalize_type(&named, &self.types);
        if let Some(i) = branches.iter().position(|b| *b == named) {
            return Some(i);
        }
        let mut heads = branches
            .iter()
            .enumerate()
            .filter(|(_, b)| self.same_type_head(b, &named))
            .map(|(i, _)| i);
        match (heads.next(), heads.next()) {
            (Some(i), None) => Some(i),
            _ => None,
        }
    }

    // ------------------------------------------------------------------------
    // Pattern Checking
    // ------------------------------------------------------------------------

    /// When `ty_name` is `Enum.Variant` and `Enum` is one of the scrutinee's
    /// branches (its error side, a member of a union error side, or its success
    /// side), the enum, the variant, and the type that variant's payload binds to.
    ///
    /// One field binds that field's type; several bind a tuple; none binds unit,
    /// which is what a binder on a fieldless variant deserves — there's nothing
    /// behind it to name.
    ///
    /// A union error side is handled too: `is ParseError.Syntax` on a
    /// `T or (ParseError | DivError)` finds the variant in whichever member
    /// declares it.
    pub(super) fn branch_variant_payload(
        &self,
        resolved: &Type,
        ty: &TypeExpr,
    ) -> Option<(rask_types::TypeId, String, Type)> {
        let Type::Result { ok, err } = resolved else { return None };
        let TypeExpr::Named { path, args, .. } = ty else { return None };
        let ([enum_name, variant_name], true) = (path.as_slice(), args.is_empty()) else {
            return None;
        };
        let err_applied = self.ctx.apply(err);
        let mut candidates: Vec<Type> = match err_applied {
            Type::Union(members) => members,
            other => vec![other],
        };
        // The success side's enum answers the same way: `Shape.Label as l` on
        // a `Shape or Bad` (#1850).
        candidates.push(self.ctx.apply(ok));
        for candidate in candidates {
            // A generic error enum (`GrowError<i64>`) is matched by its base;
            // its arguments say what the variant's payload holds (#1850).
            let (id, args) = match self.ctx.apply(&candidate) {
                Type::Named(id) => (id, Vec::new()),
                Type::Generic { base, args } => (
                    base,
                    args.iter()
                        .map(|a| match a {
                            GenericArg::Type(t) => (**t).clone(),
                        })
                        .collect::<Vec<_>>(),
                ),
                _ => continue,
            };
            if self.types.written_type_name(id) != enum_name.as_str() {
                continue;
            }
            let Some(TypeDef::Enum { variants, type_params, .. }) = self.types.get(id) else { continue };
            let fields = variants
                .iter()
                .find(|(v, _)| v == variant_name)
                .map(|(_, f)| f.clone())?;
            let fields: Vec<Type> = if type_params.is_empty() || type_params.len() != args.len() {
                fields
            } else {
                let subst: HashMap<&str, Type> =
                    type_params.iter().map(String::as_str).zip(args.iter().cloned()).collect();
                fields.iter().map(|t| Self::substitute_type_params(t, &subst)).collect()
            };
            let payload = match fields.len() {
                0 => Type::Unit,
                1 => fields[0].clone(),
                _ => Type::Tuple(fields),
            };
            return Some((id, variant_name.clone(), payload));
        }
        None
    }

    /// Spell a variant pattern's name as `Enum.Variant`.
    ///
    /// An already-qualified name is left alone. A bare one is looked up in the
    /// scrutinee's own enum, which is the only thing that can say which enum a
    /// bare `Completed { at }` belongs to; on a `T or E` or `T?`, in the one
    /// branch enum that has it.
    fn qualify_variant_name(&mut self, name: &str, scrutinee_ty: &Type) -> (String, Option<rask_types::TypeId>) {
        if name.contains('.') {
            return (name.to_string(), None);
        }
        let resolved = normalize_type(&self.ctx.apply(scrutinee_ty), &self.types);
        let id = match resolved {
            Type::Named(id) => id,
            Type::Generic { base, .. } => base,
            Type::Result { .. } => {
                return match self.branch_variants(name, &resolved).as_slice() {
                    [(qualified, _, id)] => (qualified.clone(), Some(*id)),
                    _ => (name.to_string(), None),
                };
            }
            _ => return (name.to_string(), None),
        };
        let Some(TypeDef::Enum { variants, .. }) = self.types.get(id) else {
            return (name.to_string(), None);
        };
        if !variants.iter().any(|(v, _)| v == name) {
            return (name.to_string(), None);
        }
        (format!("{}.{}", self.types.type_name(id), name), Some(id))
    }

    /// `Pair(a, b)` on a `Pair` value, where some enum also has a `Pair`
    /// variant: the struct's fields, by shorthand. The desugarer couldn't
    /// tell which `Pair` the pattern means and left it for the matched type
    /// to say. `None` when the value isn't that struct.
    fn check_struct_shorthand(
        &mut self,
        pattern: rask_ast::NodeId,
        name: &str,
        as_type: Option<&str>,
        fields: &[Pattern],
        scrutinee_ty: &Type,
        span: Span,
    ) -> Option<Vec<(String, Type)>> {
        if name.contains('.') {
            return None;
        }
        let (id, args) = match normalize_type(&self.ctx.apply(scrutinee_ty), &self.types) {
            Type::Named(id) => (id, Vec::new()),
            Type::Generic { base, args } => (
                base,
                args.iter()
                    .filter_map(|a| match a {
                        GenericArg::Type(t) => Some((**t).clone()),
                    })
                    .collect::<Vec<_>>(),
            ),
            _ => return None,
        };
        let Some(TypeDef::Struct { name: struct_name, fields: declared, type_params, .. }) = self.types.get(id) else {
            return None;
        };
        if struct_name != as_type.unwrap_or(name) {
            return None;
        }
        // A generic struct's fields are written in its parameters; the
        // scrutinee's arguments say what they hold here.
        let declared: Vec<(String, Type)> = if type_params.is_empty() || type_params.len() != args.len() {
            declared.clone()
        } else {
            let subst: HashMap<&str, Type> =
                type_params.iter().map(String::as_str).zip(args.iter().cloned()).collect();
            declared
                .iter()
                .map(|(f, t)| (f.clone(), Self::substitute_type_params(t, &subst)))
                .collect()
        };
        let mut bindings = Vec::new();
        for field in fields {
            // A bare `x` binds field `x`; `x as px` binds it as `px`.
            let (field_name, bound) = match (&field.kind, field.as_field_rename()) {
                (PatternKind::Ident(n), _) => (n.as_str(), n.as_str()),
                (_, Some((field, _, bound, _))) => (field, bound),
                _ => {
                    self.errors.push(TypeError::StructPatternByPosition {
                        name: name.to_string(),
                        fields: declared.iter().map(|(f, _)| f.clone()).collect(),
                        span,
                    });
                    return Some(bindings);
                }
            };
            match declared.iter().find(|(f, _)| f == field_name) {
                Some((_, ty)) => {
                    self.pattern_targets.insert(field.id, rask_types::PatternTarget::Binding);
                    bindings.push((bound.to_string(), ty.clone()));
                }
                None => self.errors.push(TypeError::NoSuchField {
                    ty: Type::Named(id),
                    field: field_name.to_string(),
                    span,
                }),
            }
        }
        self.struct_shorthand_patterns.insert(pattern);
        Some(bindings)
    }

    /// `Circle(r)` on a `Circle or Fail`: a struct's pattern takes a struct
    /// apart, and the value is a choice between branches, so the branch has
    /// to be tested first (`s is Circle as c`, then `c.r`). Reported here,
    /// with the fields bound as errors so the arm body doesn't fail on top.
    /// `None` when the value isn't a `T or E` with that struct as a branch,
    /// or when a branch enum has a variant of that name, which the variant
    /// pattern reaches through the branch (`type.unions`, variant patterns).
    fn struct_pattern_on_branch(
        &mut self,
        pattern: &Pattern,
        name: &str,
        scrutinee_ty: &Type,
        span: Span,
    ) -> Option<Vec<(String, Type)>> {
        if name.contains('.') {
            return None;
        }
        let resolved = self.ctx.apply(scrutinee_ty);
        if !matches!(resolved, Type::Result { .. }) {
            return None;
        }
        if !self.branch_variants(name, &resolved).is_empty() {
            return None;
        }
        let leaves = two_branch_leaves(&self.ctx, &self.types, &resolved);
        let is_struct = |id: &rask_types::TypeId, this: &Self| {
            matches!(this.types.get(*id), Some(TypeDef::Struct { name: n, .. }) if n == name)
        };
        let names_branch = leaves.iter().any(|l| match l {
            Type::Named(id) | Type::Generic { base: id, .. } => is_struct(id, self),
            _ => false,
        });
        if !names_branch {
            return None;
        }
        // The fix reads fields off the bound value, so it names the fields
        // the pattern took apart, not what it renamed them to: `Circle(r as x)`
        // reads `c.r`.
        let fields = match &pattern.kind {
            PatternKind::Constructor { fields, .. } => fields
                .iter()
                .filter_map(|f| match &f.kind {
                    PatternKind::Ident(n) => Some(n.clone()),
                    _ => f.as_field_rename().map(|(field, ..)| field.to_string()),
                })
                .collect(),
            PatternKind::Struct { fields, .. } => fields.iter().map(|(f, _, _)| f.clone()).collect(),
            _ => Vec::new(),
        };
        let bound: Vec<String> = pattern.bound_names().into_iter().map(str::to_string).collect();
        self.misshapen_patterns.insert(pattern.id);
        self.errors.push(TypeError::StructPatternOnBranch {
            name: name.to_string(),
            scrutinee: resolved,
            fields,
            span: if pattern.span.end > pattern.span.start { pattern.span } else { span },
        });
        Some(bound.into_iter().map(|b| (b, Type::Error)).collect())
    }

    /// `Cash(amount: i32)` where `amount` is an `i32`: a type pattern on a field
    /// of exactly that type. It always matches and binds nothing, and it is
    /// what a learner writes meaning a type annotation. Reported once, and the
    /// field is bound under its own name so the arm body doesn't fail on top.
    ///
    /// A field whose type is a union or optional holding the type is a real
    /// test (ER27 per field), and a type the field can't hold is the ordinary
    /// type-test error from `check_pattern`.
    fn field_pattern_exact_type(
        &mut self,
        pattern: &str,
        field: &str,
        sub_pattern: &Pattern,
        field_ty: &Type,
        span: Span,
    ) -> Option<Vec<(String, Type)>> {
        let PatternKind::Ident(ty) = &sub_pattern.kind else { return None };
        if ty == field || ty.contains('.') {
            return None;
        }
        let candidate = normalize_type(&self.pattern_type_name(ty)?, &self.types);
        let field_ty_applied = normalize_type(&self.ctx.apply(field_ty), &self.types);
        if candidate != field_ty_applied {
            return None;
        }
        let at = if sub_pattern.span == Span::new(0, 0) { span } else { sub_pattern.span };
        self.errors.push(TypeError::FieldPatternExactType {
            pattern: pattern.to_string(),
            field: field.to_string(),
            ty: ty.clone(),
            span: at,
        });
        self.pattern_targets.insert(sub_pattern.id, rask_types::PatternTarget::Binding);
        Some(vec![(field.to_string(), field_ty.clone())])
    }

    /// `name` as a variant of the enum the scrutinee already is, qualified,
    /// with how many payload fields it carries. `None` when the scrutinee
    /// isn't known to be that enum: a bare name is then a binding, and a
    /// qualified one is checked as a constructor.
    pub(super) fn variant_of_scrutinee(&mut self, name: &str, scrutinee_ty: &Type) -> Option<(String, usize, rask_types::TypeId)> {
        // A box is what it holds to a pattern (mem.heap/HP5), the same as in
        // `check_constructor_pattern`: `List.Cons` against a `Heap<List>`.
        // An optional is what it holds here too: `Shape.Circle` on a
        // `Shape?` is a tag test of the enum inside, which
        // `check_constructor_pattern` reaches by unwrapping the option. Not
        // peeled, the qualified name fell through to a constructor with no
        // arguments, "expected 1 argument, found 0".
        let mut resolved = self.ctx.apply(scrutinee_ty);
        while let Some(inner) = resolved.as_option() {
            resolved = self.ctx.apply(inner);
        }
        let resolved = normalize_type(resolved.peel_heap(), &self.types);
        let id = match resolved {
            Type::Named(id) => id,
            Type::Generic { base, .. } => base,
            _ => return None,
        };
        let variant = name.rsplit('.').next()?;
        let TypeDef::Enum { variants, .. } = self.types.get(id)? else { return None };
        let arity = variants.iter().find(|(v, _)| v == variant)?.1.len();
        if name.contains('.') {
            // A written qualifier has to name the scrutinee's own enum.
            let (enum_id, _) = self.enum_id_from_pattern_name(name)?;
            return (enum_id == id).then(|| (name.to_string(), arity, id));
        }
        // A bare name is looked up in the scrutinee's enum itself. Going
        // through the enum's name found a program's own `IoError` in place of
        // `io.IoError`, and the variant turned into a catch-all binding.
        Some((format!("{}.{}", self.types.type_name(id), variant), arity, id))
    }

    /// Each branch enum of a two-branch value that has a variant `name`, as
    /// the qualified variant and its payload count.
    fn branch_variants(&mut self, name: &str, resolved: &Type) -> Vec<(String, usize, rask_types::TypeId)> {
        let mut found: Vec<(String, usize, rask_types::TypeId)> = Vec::new();
        for leaf in two_branch_leaves(&self.ctx, &self.types, resolved) {
            let (Type::Named(id) | Type::Generic { base: id, .. }) = leaf else { continue };
            let Some(TypeDef::Enum { variants, .. }) = self.types.get(id) else { continue };
            let Some((_, payload)) = variants.iter().find(|(v, _)| v == name) else { continue };
            let qualified = format!("{}.{name}", self.types.type_name(id));
            if !found.iter().any(|(q, _, _)| *q == qualified) {
                found.push((qualified, payload.len(), id));
            }
        }
        found
    }

    /// Whether bare `name` is a type that is one of the value's branches, so
    /// `r is Name` picks that branch. A type of the same name that isn't a
    /// branch leaves `Name` free to be a branch enum's variant: next to
    /// `struct Circle`, `Circle(r)` on a `Shape or Fail` is `Shape.Circle(r)`.
    fn names_branch_type(&mut self, name: &str, resolved: &Type) -> bool {
        let Some(candidate) = self.pattern_type_name(name) else { return false };
        let candidate = normalize_type(&candidate, &self.types);
        let branches = two_branch_leaves(&self.ctx, &self.types, resolved);
        // A generic error written without its arguments (`r is TrySendError`)
        // names the one branch with that head, as the `as` form does.
        branches.contains(&candidate)
            || branches.iter().filter(|b| self.same_type_head(b, &candidate)).count() == 1
    }

    /// `MAX => …`: the value has the constant's type, and that type is one a
    /// literal could have, so "equal to it" means what it does for a literal
    /// (type.enums/PM9). A struct constant would need the type's own `eq`,
    /// which a guard spells out.
    fn check_constant_pattern(&mut self, pattern: &Pattern, name: &str, const_ty: Type, scrutinee_ty: &Type, span: Span) {
        let at = if pattern.span.end > pattern.span.start { pattern.span } else { span };
        self.ctx.add_constraint(TypeConstraint::Equal(scrutinee_ty.clone(), const_ty.clone(), at));
        let applied = self.ctx.apply(&const_ty);
        match self.constant_pattern_allowed(&applied) {
            Some(false) => {
                self.errors.push(TypeError::ConstantPatternType { name: name.to_string(), ty: applied, span: at });
                return;
            }
            // An unannotated constant whose type isn't solved yet is judged
            // once it is.
            None => self.pending_constant_patterns.push((name.to_string(), const_ty, at)),
            Some(true) => {}
        }
        self.pattern_targets.insert(pattern.id, rask_types::PatternTarget::Constant);
    }

    /// Whether a constant of `ty` can stand in a pattern: a number, char, bool
    /// or string, or a nominal type over one that keeps its `Equal`, whose
    /// equality is the underlying value's (type-aliases T12). `None` while
    /// the type is still unsolved.
    pub(super) fn constant_pattern_allowed(&self, ty: &Type) -> Option<bool> {
        match normalize_type(ty, &self.types) {
            Type::String
            | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64 | Type::Bool | Type::Char | Type::Error => Some(true),
            Type::Var(_) => None,
            Type::Named(id) => match self.types.get(id) {
                Some(TypeDef::NominalAlias { underlying, with_interfaces, type_params, .. })
                    if type_params.is_empty()
                        && with_interfaces.iter().any(|i| i.bare_name() == Some("Equal")) =>
                {
                    let underlying = underlying.clone();
                    self.constant_pattern_allowed(&underlying)
                }
                _ => Some(false),
            },
            _ => Some(false),
        }
    }

    /// The type of the module constant the pattern at `node` resolved to.
    fn package_constant_type(&self, node: rask_ast::NodeId) -> Option<Type> {
        let sym = self.resolved.symbols.get(*self.resolved.resolutions.get(&node)?)?;
        let rask_resolve::SymbolKind::Constant { decl: Some(decl) } = sym.kind else { return None };
        self.const_types.get(&decl).cloned()
    }

    /// The value of the module constant the name at `node` resolved to,
    /// when its initializer settled one.
    pub(super) fn const_value_at(&self, node: rask_ast::NodeId) -> Option<&rask_ast::expr::Literal> {
        let sym = self.resolved.symbols.get(*self.resolved.resolutions.get(&node)?)?;
        let rask_resolve::SymbolKind::Constant { decl: Some(decl) } = sym.kind else { return None };
        self.const_values.get(&decl)
    }

    /// A module constant's value, when its initializer settles it here: a
    /// literal, `u8.MAX`, a nominal type's constructor around one of those
    /// (`Port(80)`), or another constant already known.
    pub(super) fn constant_initializer_value(&self, init: &Expr) -> Option<rask_ast::expr::Literal> {
        if let Some(lit) = init.as_literal() {
            return Some(lit);
        }
        match &init.kind {
            ExprKind::Ident(_) => self.const_value_at(init.id).cloned(),
            ExprKind::Field { object, field, .. } => match &object.kind {
                ExprKind::Ident(ty) => self.types.target().numeric_constant(ty, field),
                _ => None,
            },
            ExprKind::Call { func, args } if args.len() == 1 => {
                let ExprKind::Ident(callee) = &func.kind else { return None };
                let id = self.types.get_type_id(callee)?;
                match self.types.get(id) {
                    Some(TypeDef::NominalAlias { .. }) => self.constant_initializer_value(&args[0].expr),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// E0223: `name` is capitalised but names no variant of the value's enum
    /// and no type.
    fn report_unknown_pattern_name(&mut self, name: &str, resolved: &Type, span: Span) {
        let enum_def = match normalize_type(resolved.peel_heap(), &self.types) {
            Type::Named(id) | Type::Generic { base: id, .. } => match self.types.get(id) {
                Some(TypeDef::Enum { variants, .. }) => Some((
                    self.types.written_type_name(id),
                    variants.iter().map(|(v, _)| v.clone()).collect::<Vec<_>>(),
                )),
                _ => None,
            },
            _ => None,
        };
        let (enum_name, variants) = match enum_def {
            Some((n, v)) => (Some(n), v),
            None => (None, Vec::new()),
        };
        let candidates: Vec<&str> = variants.iter().map(String::as_str).collect();
        let suggestion = rask_diagnostics::suggestions::closest(name, candidates.iter().copied());
        let qualified: Vec<String> = match resolved {
            Type::Result { .. } => self
                .branch_variants(name, resolved)
                .into_iter()
                .map(|(_, _, id)| format!("{}.{name}", self.types.written_type_name(id)))
                .collect(),
            _ => Vec::new(),
        };
        self.errors.push(TypeError::PatternNameNotVariant {
            name: name.to_string(),
            enum_name,
            variants,
            suggestion,
            qualified,
            span,
        });
    }

    /// The type a bare pattern name stands for, when it names one.
    ///
    /// A module's namespace struct (`struct time { }`, which `time.sleep`
    /// hangs off) is not one: nothing has that type, and a binding a program
    /// calls `time` would otherwise turn into a type test against it.
    pub(super) fn pattern_type_name(&self, name: &str) -> Option<Type> {
        let ty = resolve_type_name(&TypeExpr::named(name), &self.types);
        match &ty {
            Type::UnresolvedNamed(_) => None,
            Type::Named(_) if rask_stdlib::modules::is_module(name) => None,
            _ => Some(ty),
        }
    }

    /// The type an `is` pattern tests for, written with or without `as`:
    /// `x is Point as p`, `x is Point`, `x is none`. `None` for a variant, a
    /// destructure, or a name that isn't a type.
    pub(super) fn tested_type(&mut self, pattern: &Pattern, scrutinee_ty: &Type) -> Option<TypeExpr> {
        match &pattern.kind {
            PatternKind::TypePat { ty, .. } => Some(ty.clone()),
            PatternKind::Ident(name) if !name.contains('.') => {
                if self.variant_of_scrutinee(name, scrutinee_ty).is_some() {
                    return None;
                }
                self.pattern_type_name(name)?;
                Some(TypeExpr::named(name.as_str()))
            }
            _ => None,
        }
    }

    /// The names a pattern binds and their types. A pattern that fails to
    /// check still binds its names, as errors: left unbound, each use of one
    /// gets a type nothing settles, and is reported a second time as an open
    /// type (`if maybe is some(f) { f(1) }`).
    pub(super) fn check_pattern(&mut self, pattern: &Pattern, scrutinee_ty: &Type, span: Span) -> Vec<(String, Type)> {
        let errors_before = self.errors.len();
        let mut bindings = self.check_pattern_shape(pattern, scrutinee_ty, span);
        if self.errors.len() > errors_before {
            for name in rask_ast::stmt::pattern_binding_names(pattern) {
                if !bindings.iter().any(|(n, _)| *n == name) && !name.starts_with(|c: char| c.is_ascii_uppercase()) {
                    bindings.push((name, Type::Error));
                }
            }
        }
        bindings
    }

    fn check_pattern_shape(&mut self, pattern: &Pattern, scrutinee_ty: &Type, span: Span) -> Vec<(String, Type)> {
        // A pattern that may name a variant is read against the scrutinee's
        // enum, and the scrutinee may only be open because a call's result
        // hasn't been settled yet: `m.get(k)? as v` gives `v` the payload of a
        // `get` that resolves with the statement's other constraints. Read
        // against the open type, a bare `Arr(entries)` names no enum, so
        // `entries` got a fresh variable nothing ever tied back, and native
        // couldn't lower a `for` over it (#1427). Settle what's pending first.
        if matches!(&pattern.kind, PatternKind::Ident(_) | PatternKind::Constructor { .. } | PatternKind::Struct { .. })
            && matches!(self.ctx.apply(scrutinee_ty), Type::Var(_))
        {
            self.solve_constraints();
        }
        // A pattern's errors point at the pattern; the caller's span (the
        // whole `match`) only stands in for one the compiler wrote.
        let span = if pattern.span.end > pattern.span.start { pattern.span } else { span };
        if self.reject_unexported_pattern_type(pattern, span) {
            return vec![];
        }
        match &pattern.kind {
            PatternKind::Wildcard => vec![],

            PatternKind::Ident(name) => {
                // A variant of the scrutinee's own enum, written bare or
                // qualified, is a tag test whatever the variant carries:
                // `c is Del`, `c is Cmd.Del`. It binds nothing; a payload is
                // named by writing it, `c is Del(at)`. The qualified form was
                // checked as a constructor with no arguments, so a variant
                // with a payload failed "expected 1 argument, found 0", and
                // the bare one bound a variable named after the variant
                // (#1401).
                if let Some((qualified, arity, enum_id)) = self.variant_of_scrutinee(name, scrutinee_ty) {
                    // Stand-ins for the payload a tag test doesn't name; never
                    // stored, so they need no id of their own.
                    let fields = vec![Pattern::new(rask_ast::NodeId::DUMMY, PatternKind::Wildcard, Span::new(0, 0)); arity];
                    return self.check_constructor_pattern(pattern.id, &qualified, Some(enum_id), &fields, scrutinee_ty, span);
                }
                // `u8.MAX` is a number and compares like one (type.enums/PM9).
                if let Some(const_ty) = name
                    .split_once('.')
                    .and_then(|(ty, field)| self.primitive_type_constant(ty, field))
                {
                    self.check_constant_pattern(pattern, name, const_ty, scrutinee_ty, span);
                    return vec![];
                }
                // Another package's constant, `libpkg.LIMIT => …`, compares
                // like a bare one.
                if name.contains('.') {
                    if let Some(const_ty) = self.package_constant_type(pattern.id) {
                        self.check_constant_pattern(pattern, name, const_ty, scrutinee_ty, span);
                        return vec![];
                    }
                }
                // Qualified enum variant (e.g., "Status.Active") — match, don't bind
                if name.contains('.') {
                    return self.check_constructor_pattern(pattern.id, name, None, &[], scrutinee_ty, span);
                }
                // OPT2/ER2: reject `Ok`/`Err`/`Some`/`None` when the scrutinee
                // is Result/Option. Allow them as user-enum variant names
                // (e.g. `enum GrepResult { Ok(i32), Err(string) }`).
                if matches!(name.as_str(), "Ok" | "Err" | "Some" | "None") {
                    let applied = self.ctx.apply(scrutinee_ty);
                    if matches!(applied, Type::Result { .. }) {
                        self.errors.push(TypeError::LegacyWrapperPattern {
                            name: name.clone(),
                            with_binding: false,
                            span,
                        });
                        return vec![];
                    }
                }
                // A bare variant of a branch's enum: `o is Idle` on a `State?`,
                // `r is Gone` on a `State or Fail`. It's found among the enums
                // the value can hold, as `Busy(k)` is, so whether the variant
                // carries a payload doesn't decide whether the bare name works.
                // Two branches with the variant need the enum written; that's
                // reported below. A type of the same name only wins when it is
                // a branch itself.
                if !name.contains('.') {
                    let applied = self.ctx.apply(scrutinee_ty);
                    if matches!(applied, Type::Result { .. }) && !self.names_branch_type(name, &applied) {
                        let found = self.branch_variants(name, &applied);
                        if let [(qualified, arity, enum_id)] = found.as_slice() {
                            let fields = vec![Pattern::new(rask_ast::NodeId::DUMMY, PatternKind::Wildcard, Span::new(0, 0)); *arity];
                            let (qualified, enum_id) = (qualified.clone(), *enum_id);
                            return self.check_constructor_pattern(pattern.id, &qualified, Some(enum_id), &fields, scrutinee_ty, span);
                        }
                    }
                }
                // ER27: a bare `Type` against a two-branch scrutinee is a type
                // pattern, not a binding. A name that resolves to a real type
                // has to be one of the branches — otherwise the test can never
                // be true, and falling through to a binding hid that: `r is
                // i32` on a `void or DivError` type-checked, then the two
                // backends disagreed about the answer.
                let resolved = self.ctx.apply(scrutinee_ty);
                if let Type::Result { .. } = &resolved {
                    if let Some(candidate) = self.pattern_type_name(name) {
                        self.type_test_patterns.insert(pattern.id, name.clone());
                        let candidate = normalize_type(&candidate, &self.types);
                        self.pending_pattern_sides.push((pattern.id, scrutinee_ty.clone(), candidate.clone()));
                        if self.names_branch_type(name, &resolved) {
                            return vec![];
                        }
                        // A branch that hasn't resolved yet can't be compared
                        // against; the deferred check settles it later.
                        let branches = two_branch_leaves(&self.ctx, &self.types, &resolved);
                        if branches.iter().any(|b| super::unify::open_branch_could_be(b, &candidate)) {
                            self.ctx.add_constraint(TypeConstraint::TypePatternMatches {
                                scrutinee: scrutinee_ty.clone(),
                                narrow_ty: candidate,
                                bound: None,
                                ty_name: name.clone(),
                                span,
                            });
                            return vec![];
                        }
                        self.errors.push(TypeError::TypePatternNotResult {
                            ty_name: name.clone(),
                            found: resolved,
                            span,
                        });
                        return vec![];
                    }
                }
                // The same name against a plain value. A type test picks one
                // of a value's branches (ER23), and a plain value has one, so
                // `v is JsonValue` on a `JsonValue` is decided by the source —
                // the `as` form already says so (E0398). As a binding it was
                // true on the interpreter and false natively (#1352).
                //
                // A variant of the scrutinee's own enum is a variant test, even
                // when a type shares its name.
                if !matches!(resolved, Type::Error)
                    && self.qualify_variant_name(name, scrutinee_ty).1.is_none()
                    && !name.contains('.')
                {
                    if let Some(candidate) = self.pattern_type_name(name) {
                        self.type_test_patterns.insert(pattern.id, name.clone());
                        if matches!(resolved, Type::Var(_)) {
                            self.ctx.add_constraint(TypeConstraint::TypePatternMatches {
                                scrutinee: scrutinee_ty.clone(),
                                narrow_ty: normalize_type(&candidate, &self.types),
                                bound: None,
                                ty_name: name.clone(),
                                span,
                            });
                        } else {
                            self.errors.push(TypeError::TypePatternNotResult {
                                ty_name: name.clone(),
                                found: resolved,
                                span,
                            });
                        }
                        return vec![];
                    }
                }
                // A module constant compares: `MAX_RETRIES => …` matches a
                // value equal to it, the way `3 => …` would (type.enums/PM9).
                // Capitals never bind, so only a capitalised name can be one,
                // and a lowercase constant name still binds.
                if !rask_ast::expr::pattern_name_binds(name)
                    && matches!(self.lookup_binding_kind(name), Some(super::BindingKind::ModuleConst))
                {
                    if let Some(const_ty) = self.lookup_local(name) {
                        self.check_constant_pattern(pattern, name, const_ty, scrutinee_ty, span);
                        return vec![];
                    }
                }
                // A capitalised name tests a variant or a type and never
                // binds (type.enums/PM8). Binding it caught everything: a
                // misspelled `Circel` arm swallowed every shape the arms above
                // missed, and `let Job(mode: Fast, n) = j else { … }` never
                // took its else.
                if name.starts_with(|c: char| c.is_ascii_uppercase()) && !matches!(resolved, Type::Error) {
                    let at = if pattern.span.end > pattern.span.start { pattern.span } else { span };
                    self.report_unknown_pattern_name(name, &resolved, at);
                    return vec![];
                }
                self.pattern_targets.insert(pattern.id, rask_types::PatternTarget::Binding);
                vec![(name.clone(), scrutinee_ty.clone())]
            }

            PatternKind::Literal(expr) => {
                self.pattern_literals.insert(expr.id);
                let lit_ty = self.infer_expr(expr);
                // A boxed value matches on its payload (HP5).
                let scrutinee_ty = self.ctx.apply(scrutinee_ty).peel_heap().clone();
                self.ctx.add_constraint(TypeConstraint::Equal(
                    scrutinee_ty,
                    lit_ty,
                    span,
                ));
                vec![]
            }

            PatternKind::Constructor { name, fields, as_type, .. } => {
                // OPT2/ER2: reject `Ok(v)` / `Err(e)` / `Some(v)` / `None(..)`
                // when the scrutinee is Result/Option. User enums with these
                // variant names (e.g. simple_grep.rk's `GrepResult`) are fine.
                if matches!(name.as_str(), "Ok" | "Err" | "Some" | "None") {
                    let applied = self.ctx.apply(scrutinee_ty);
                    if matches!(applied, Type::Result { .. }) {
                        self.errors.push(TypeError::LegacyWrapperPattern {
                            name: name.clone(),
                            with_binding: !fields.is_empty(),
                            span,
                        });
                        return vec![];
                    }
                }
                if let Some(bindings) = self.check_struct_shorthand(pattern.id, name, as_type.as_deref(), fields, scrutinee_ty, span) {
                    return bindings;
                }
                if let Some(bindings) = self.struct_pattern_on_branch(pattern, as_type.as_deref().unwrap_or(name), scrutinee_ty, span) {
                    return bindings;
                }
                self.check_constructor_pattern(pattern.id, name, None, fields, scrutinee_ty, span)
            }

            PatternKind::Struct { name, fields, name_span, .. } => {
                // A struct-shaped *enum variant* — `Outer.Named { code, kind }`.
                // The name isn't a type, so the struct lookup below missed it and
                // every field got a fresh variable: `kind` had no type at all,
                // and `let x: i64 = kind` type-checked (#809).
                //
                // The arm can leave the enum off — `match s { Completed { at } =>
                // … }` — and then there was no name to look up either, so the
                // fields went back to fresh variables and `at` had no type
                // (#1026). The scrutinee says which enum it is; ask it.
                if let Some(bindings) = self.struct_pattern_on_branch(pattern, name, scrutinee_ty, span) {
                    return bindings;
                }
                let (qualified, known) = self.qualify_variant_name(name, scrutinee_ty);
                let named = self.named_enum(&qualified, known);
                let variant = qualified.rsplit('.').next().unwrap_or(&qualified).to_string();
                let variant_fields = named
                    .as_ref()
                    .and_then(|(enum_id, _)| self.types.struct_variant_fields(*enum_id, &variant));
                if let Some(variant_fields) = variant_fields {
                    let name = &qualified;
                    if let Some((enum_id, _)) = &named {
                        self.pattern_targets
                            .insert(pattern.id, rask_types::PatternTarget::Variant { enum_id: *enum_id, variant });
                    }
                    // A generic enum's fields are written in its parameters;
                    // `Slot.Pair { left, right }` on a `Slot<i64>` binds `i64`s,
                    // not `T`s (#1473).
                    let subst_args = named.map(|(id, params)| {
                        let args = self.pattern_enum_args(id, params.len(), scrutinee_ty);
                        (params, args)
                    });
                    let mut bindings = vec![];
                    for (field_name, _, field_pattern) in fields {
                        let field_ty = match variant_fields.iter().find(|(n, _)| n == field_name) {
                            Some((_, ty)) => match &subst_args {
                                Some((params, args)) if !params.is_empty() => {
                                    let subst: HashMap<&str, Type> = params
                                        .iter()
                                        .map(|p| p.as_str())
                                        .zip(args.iter().cloned())
                                        .collect();
                                    Self::substitute_type_params(ty, &subst)
                                }
                                _ => ty.clone(),
                            },
                            None => {
                                self.errors.push(TypeError::NoSuchField {
                                    ty: scrutinee_ty.clone(),
                                    field: field_name.clone(),
                                    span,
                                });
                                Type::Error
                            }
                        };
                        if let Some(bound) = self.field_pattern_exact_type(name, field_name, field_pattern, &field_ty, span) {
                            bindings.extend(bound);
                            continue;
                        }
                        bindings.extend(self.check_pattern(field_pattern, &field_ty, span));
                    }
                    return bindings;
                }
                // Look up the struct type
                if let Some(type_id) = self.types.get_type_id(name) {
                    self.types.note_written(rask_ast::WrittenAt(*name_span), WrittenType::Decl(type_id));
                    // A generic struct is `Generic { base, args }`, its
                    // arguments the scrutinee's own when it says them. A bare
                    // `Named` constraint made `Pair(first: "a", second)` against
                    // a `Pair<string>` a mismatch of `Pair<string>` with `Pair`.
                    let type_params = match self.types.get(type_id) {
                        Some(TypeDef::Struct { type_params, .. }) => type_params.clone(),
                        _ => Vec::new(),
                    };
                    let struct_args = if type_params.is_empty() {
                        Vec::new()
                    } else {
                        self.pattern_enum_args(type_id, type_params.len(), scrutinee_ty)
                    };
                    let struct_ty = if type_params.is_empty() {
                        Type::Named(type_id)
                    } else {
                        Type::Generic {
                            base: type_id,
                            args: struct_args.iter().cloned().map(|t| GenericArg::Type(Box::new(t))).collect(),
                        }
                    };
                    // Constrain scrutinee to be this struct type. A box is
                    // what it holds to a pattern (mem.heap/HP5), every layer.
                    self.ctx.add_constraint(TypeConstraint::Equal(
                        self.ctx.apply(scrutinee_ty).peel_heap().clone(),
                        struct_ty,
                        span,
                    ));
                    // Check each field pattern
                    let struct_fields = match self.types.get(type_id) {
                        Some(TypeDef::Struct { fields, .. }) => {
                            let fields: Vec<(String, Type)> = if type_params.is_empty() {
                                fields.clone()
                            } else {
                                let subst: HashMap<&str, Type> = type_params
                                    .iter()
                                    .map(String::as_str)
                                    .zip(struct_args.iter().cloned())
                                    .collect();
                                fields
                                    .iter()
                                    .map(|(f, t)| (f.clone(), Self::substitute_type_params(t, &subst)))
                                    .collect()
                            };
                            Some(fields)
                        }
                        _ => None,
                    };
                    // SV4: a field this code may not name is reached by
                    // `..`. `let Acct(bal, name) = a` read the private
                    // balance anywhere.
                    let inside = self.inside_type();
                    for (field_name, _, _) in fields {
                        if let Some(e) = self.field_not_visible(type_id, field_name, inside, span) {
                            self.errors.push(e);
                        }
                    }
                    let mut bindings = vec![];
                    if let Some(struct_fields) = struct_fields {
                        for (field_name, _, field_pattern) in fields {
                            let field_ty = struct_fields
                                .iter()
                                .find(|(n, _)| n == field_name)
                                .map(|(_, t)| t.clone())
                                .unwrap_or_else(|| {
                                    self.errors.push(TypeError::NoSuchField {
                                        ty: Type::Named(type_id),
                                        field: field_name.clone(),
                                        span,
                                    });
                                    Type::Error
                                });
                            if let Some(bound) = self.field_pattern_exact_type(name, field_name, field_pattern, &field_ty, span) {
                                bindings.extend(bound);
                                continue;
                            }
                            bindings.extend(self.check_pattern(field_pattern, &field_ty, span));
                        }
                    }
                    bindings
                } else {
                    let mut bindings = vec![];
                    for (_, _, field_pattern) in fields {
                        let fresh = self.ctx.fresh_var();
                        bindings.extend(self.check_pattern(field_pattern, &fresh, span));
                    }
                    bindings
                }
            }

            PatternKind::Tuple(patterns) => {
                // Use the scrutinee's own element types when it already has
                // them. Fresh variables plus an `Equal` constraint says the same
                // thing, but the constraint isn't solved until later, so the
                // sub-patterns were checked against variables that were still
                // empty — `(Value.Int(x), Value.Int(y))` matched on a known
                // `(Value, Value)` couldn't see either element was a `Value`, and
                // every binding in the arm came out untyped.
                // A boxed tuple destructures through the box (HP5).
                let resolved = self.ctx.apply(scrutinee_ty).peel_heap().clone();
                let scrutinee_ty = &resolved;
                let elem_types: Vec<_> = match &resolved {
                    Type::Tuple(elems) if elems.len() == patterns.len() => elems.clone(),
                    _ => patterns.iter().map(|_| self.ctx.fresh_var()).collect(),
                };
                self.ctx.add_constraint(TypeConstraint::Equal(
                    scrutinee_ty.clone(),
                    Type::Tuple(elem_types.clone()),
                    span,
                ));
                let mut bindings = vec![];
                for (pat, elem_ty) in patterns.iter().zip(elem_types.iter()) {
                    bindings.extend(self.check_pattern(pat, elem_ty, span));
                }
                bindings
            }

            PatternKind::Range { start, end } => {
                // Both bounds must match the scrutinee type. The parser guarantees
                // they're char or int literals of matching kind, so we just unify.
                let start_ty = self.infer_expr(start);
                let end_ty = self.infer_expr(end);
                let scrutinee_ty = &self.ctx.apply(scrutinee_ty).peel_heap().clone();
                self.ctx.add_constraint(TypeConstraint::Equal(
                    scrutinee_ty.clone(),
                    start_ty,
                    span,
                ));
                self.ctx.add_constraint(TypeConstraint::Equal(
                    scrutinee_ty.clone(),
                    end_ty,
                    span,
                ));
                // A range written high to low matches nothing, so its arm
                // could never run.
                if let (Some(lo), Some(hi)) = (range_bound(start), range_bound(end)) {
                    if lo > hi {
                        self.errors.push(TypeError::EmptyRangePattern {
                            start: range_bound_text(start),
                            end: range_bound_text(end),
                            span: rask_ast::Span { end: end.span.end, ..start.span },
                        });
                    }
                }
                vec![]
            }

            // ER23/ER27: `TypeName [as binding]` type pattern.
            // In match arms, matches either the T (ok) or E (err) branch of a
            // Result by type. In `if r is E as e`, typically the err side.
            // Union `E = A | B | ...`: accept if TypeName is a union component.
            PatternKind::TypePat { ty, binding } => {
                if self.resolve_written(ty, span).is_none() {
                    return binding.iter().map(|name| (name.clone(), Type::Error)).collect();
                }
                let narrow_ty = normalize_type(&resolve_type_name(ty, &self.types), &self.types);
                // A number literal's variable is a number: `x is none` on
                // `let x = 5` can't be true.
                let resolved = self.settle_number(scrutinee_ty);
                // ER23 at variant granularity. `match` already dispatches on one
                // variant of a `T or E` — `error-types.md` shows exactly that with
                // `IoError.NotFound(p)` arms, and ER30 makes covering every
                // variant of E the exhaustiveness rule. So `is MyErr.Worse as w`
                // is the same question, and the binder takes the *variant's*
                // payload rather than the whole error.
                //
                // Without this, `MyErr.Worse` was compared against the scrutinee's
                // own branches (`i64`, `MyErr`), never matched one, and reported
                // "`MyErr.Worse` is not a branch of `i64 or MyErr` — this test can
                // never be true". The bare `is MyErr.Worse` next to it proved that
                // wrong: it parses as a constructor pattern and never reached this
                // check at all (#766).
                //
                // The scrutinee may still be open because a call's result
                // hasn't settled: `Bad.Code as c` on `obj.get()` then found no
                // error side and was rejected as never true (#1850). Settle
                // pending constraints and look again, for the variant reading
                // only: a type read keeps deferring on the open type, which is
                // what tells a flat `T? or E`'s branches apart.
                let variant_hit = match self.branch_variant_payload(&resolved, ty) {
                    None if matches!(resolved, Type::Var(_))
                        && matches!(ty, TypeExpr::Named { path, args, .. } if path.len() == 2 && args.is_empty()) =>
                    {
                        self.solve_constraints();
                        let settled = self.settle_number(scrutinee_ty);
                        self.branch_variant_payload(&settled, ty)
                    }
                    hit => hit,
                };
                if let Some((enum_id, variant, payload)) = variant_hit {
                    // A variant of the error side's enum, or of one member of
                    // a union error side: lowering finds which from the enum.
                    self.pattern_targets
                        .insert(pattern.id, rask_types::PatternTarget::Variant { enum_id, variant });
                    return match binding {
                        Some(name) => vec![(name.clone(), payload)],
                        None => vec![],
                    };
                }
                self.pending_pattern_sides.push((pattern.id, scrutinee_ty.clone(), narrow_ty.clone()));
                // A generic type named bare (`Slot as s`) means the branch
                // with that head, arguments and all, so when the check is
                // deferred the binding is a variable it settles to that
                // branch. Any other name is the binding's type as written.
                let bare_generic = match &narrow_ty {
                    Type::Named(id) => self.types.get(*id).is_some_and(|d| !d.type_params().is_empty()),
                    Type::UnresolvedNamed(n) => self
                        .types
                        .get_type_id(n)
                        .and_then(|id| self.types.get(id))
                        .is_some_and(|d| !d.type_params().is_empty()),
                    _ => false,
                };
                let mut bound: Option<Type> = None;
                match &resolved {
                    Type::Result { .. } => {
                        // Every branch the scrutinee could hold — a flat
                        // `T? or E` offers `T`, `none` and `E` (OPT30).
                        let branches = two_branch_leaves(&mut self.ctx, &self.types, &resolved);
                        // A generic branch named without its arguments —
                        // `CasFailed` against a `CasFailed<i64>` branch, which
                        // is how mem.atomics writes it. Bind the pattern to
                        // the whole branch so a field read on it resolves.
                        if !branches.contains(&narrow_ty) {
                            let heads: Vec<Type> = branches
                                .iter()
                                .filter(|b| self.same_type_head(b, &narrow_ty))
                                .cloned()
                                .collect();
                            if heads.len() == 1 {
                                return match binding {
                                    Some(name) => vec![(name.clone(), heads[0].clone())],
                                    None => vec![],
                                };
                            }
                        }
                        // A branch that hasn't resolved yet can't be compared
                        // against. Defer — by then it's either a match or a
                        // real error, and the message can name the type. A
                        // branch only partly open, `Vec<?T>`, counts when it
                        // could still become the pattern's type (#2719).
                        if !branches.contains(&narrow_ty)
                            && branches.iter().any(|b| super::unify::open_branch_could_be(b, &narrow_ty))
                        {
                            bound = binding.as_ref().filter(|_| bare_generic).map(|_| self.ctx.fresh_var());
                            self.ctx.add_constraint(TypeConstraint::TypePatternMatches {
                                scrutinee: scrutinee_ty.clone(),
                                narrow_ty: narrow_ty.clone(),
                                bound: bound.clone(),
                                ty_name: ty.to_string(),
                                span,
                            });
                        } else if !branches.contains(&narrow_ty) {
                            self.errors.push(TypeError::TypePatternNotResult {
                                ty_name: ty.to_string(),
                                found: resolved,
                                span,
                            });
                        }
                    }
                    Type::Var(_) => {
                        // Defer the ok-vs-err decision until the scrutinee
                        // resolves (e.g. a method-call return type finishes
                        // unifying). Pinning narrow_ty to err here would
                        // wrongly unify ok == narrow_ty when narrow_ty is
                        // actually the ok-branch type.
                        bound = binding.as_ref().filter(|_| bare_generic).map(|_| self.ctx.fresh_var());
                        self.ctx.add_constraint(TypeConstraint::TypePatternMatches {
                            scrutinee: scrutinee_ty.clone(),
                            narrow_ty: narrow_ty.clone(),
                            bound: bound.clone(),
                            ty_name: ty.to_string(),
                            span,
                        });
                    }
                    _ => {
                        self.errors.push(TypeError::TypePatternNotResult {
                            ty_name: ty.to_string(),
                            found: resolved,
                            span,
                        });
                    }
                }
                if let Some(name) = binding {
                    vec![(name.clone(), bound.unwrap_or(narrow_ty))]
                } else {
                    vec![]
                }
            }

            PatternKind::Or(alternatives) => {
                if let Some(first) = alternatives.first() {
                    let bindings = self.check_pattern(first, scrutinee_ty, span);
                    let expected_names: Vec<&str> = bindings.iter()
                        .map(|(n, _)| n.as_str())
                        .collect();
                    for alt in &alternatives[1..] {
                        let alt_bindings = self.check_pattern(alt, scrutinee_ty, span);
                        // Verify all alternatives bind the same names
                        let alt_names: Vec<&str> = alt_bindings.iter()
                            .map(|(n, _)| n.as_str())
                            .collect();
                        if alt_names != expected_names {
                            self.errors.push(TypeError::GenericError(
                                format!(
                                    "or-pattern alternatives must bind the same variables \
                                     (first binds {:?}, alternative binds {:?})",
                                    expected_names, alt_names,
                                ),
                                span,
                            ));
                        }
                        // Unify binding types across alternatives
                        for ((_, first_ty), (_, alt_ty)) in bindings.iter().zip(alt_bindings.iter()) {
                            self.ctx.add_constraint(TypeConstraint::Equal(
                                first_ty.clone(),
                                alt_ty.clone(),
                                span,
                            ));
                        }
                    }
                    bindings
                } else {
                    vec![]
                }
            }
        }
    }

    /// Which side of `scrutinee`, a `T or E`, the type `named` is: the error
    /// side (`true`) or the success side, and the index of the member it
    /// names when the error side is a union. A success side that is a
    /// `T or E` of its own is searched too, and the answer says where in it
    /// (`inside`). `None` when it is neither, which the check has already
    /// reported.
    pub(super) fn pattern_side(&mut self, scrutinee: &Type, named: &Type) -> Option<rask_types::PatternTarget> {
        use rask_types::PatternTarget::Side;
        let resolved = self.ctx.apply(scrutinee);
        let Type::Result { ok, err } = &resolved else { return None };
        let named = normalize_type(&self.ctx.apply(named), &self.types);
        // `none` is the absent side of an optional.
        if named == Type::None {
            return Some(Side { err: true, member: None, inside: None });
        }
        let ok_leaves = two_branch_leaves(&mut self.ctx, &self.types, ok);
        let names = |this: &Self, l: &Type| *l == named || this.same_type_head(l, &named);
        if ok_leaves.iter().any(|l| names(self, l)) {
            // `T? or E` keeps its two layers apart in MIR and numbers their
            // leaves itself; only a success side that is a result goes down.
            let ok_applied = self.ctx.apply(ok);
            let inside = match &ok_applied {
                Type::Result { .. } if ok_applied.as_option().is_none() => {
                    self.pattern_side(&ok_applied, &named).map(Box::new)
                }
                _ => None,
            };
            return Some(Side { err: false, member: None, inside });
        }
        // The member index counts in canonical order, which is how MIR lays
        // a union out whatever order a substitution left this one in.
        let err = match normalize_type(&self.ctx.apply(err), &self.types) {
            Type::Union(members) => Type::union_named(members, |id| Some(self.types.type_name(id))),
            other => other,
        };
        match err {
            Type::Union(members) => {
                let member = members.iter().position(|l| names(self, l))?;
                Some(Side { err: true, member: Some(member), inside: None })
            }
            other => names(self, &other).then_some(Side { err: true, member: None, inside: None }),
        }
    }

    /// The enum a qualified pattern names, with its declared type parameters.
    ///
    /// `List.Cons(head, rest)` says `List` outright; nothing else has to be
    /// known for that. Returns `None` for a bare variant name or a prefix that
    /// isn't an enum.
    fn enum_id_from_pattern_name(
        &self,
        name: &str,
    ) -> Option<(rask_types::TypeId, Vec<String>)> {
        self.named_enum(name, None)
    }

    /// `io.Mood.Happy` where `io` exports no `Mood`, or a package has none. Without this the module
    /// was taken as a spelling the variant lookup could skip, so the pattern
    /// matched the program's own `Mood`, and `json.IoError.BrokenPipe` matched
    /// `io`'s.
    fn reject_unexported_pattern_type(&mut self, pattern: &Pattern, span: Span) -> bool {
        let (PatternKind::Ident(name) | PatternKind::Constructor { name, .. } | PatternKind::Struct { name, .. }) =
            &pattern.kind
        else {
            return false;
        };
        let mut segments = name.split('.');
        let (Some(head), Some(ty), Some(_)) = (segments.next(), segments.next(), segments.next()) else {
            return false;
        };
        let available = if let Some(module) = self.types.imported_module(head) {
            if rask_stdlib::modules::exports_type(module, ty) {
                return false;
            }
            super::check_expr::module_members(module)
        } else if self.types.names_package(head) {
            // `libpkg.Mood.Sad` the same way, for a package with no `Mood`.
            if self.types.get_type_id(&format!("{head}.{ty}")).is_some() {
                return false;
            }
            Vec::new()
        } else {
            return false;
        };
        self.errors.push(TypeError::NoSuchModuleMember {
            module: head.to_string(),
            member: ty.to_string(),
            available,
            span,
        });
        true
    }

    /// The enum a qualified pattern names: `known` when the checker wrote the
    /// qualifier itself from the scrutinee's type, otherwise the written
    /// qualifier looked up where the pattern was written. A qualifier the
    /// checker spelled can't be looked up again: the stdlib's `IoError`
    /// prints the same as a program's own, and the lookup finds the program's.
    fn named_enum(
        &self,
        name: &str,
        known: Option<rask_types::TypeId>,
    ) -> Option<(rask_types::TypeId, Vec<String>)> {
        let (enum_name, variant) = name.rsplit_once('.')?;
        let id = match known {
            Some(id) => id,
            None => self.types.get_type_id(enum_name)?,
        };
        let TypeDef::Enum { variants, type_params, .. } = self.types.get(id)? else {
            return None;
        };
        if !variants.iter().any(|(v, _)| v == variant) {
            return None;
        }
        Some((id, type_params.clone()))
    }

    /// Report a pattern that names a variant `scrutinee` can't be. `type_id`
    /// is the type the pattern is read against: the scrutinee's own, or the
    /// enum the pattern names when the scrutinee is still open or a `T or E`.
    /// `named` is the enum the checker already qualified the name with.
    ///
    /// Unchecked, `Size.Big` against a `Color` and `Color.Blue` both fell
    /// through to binding fresh variables, and exhaustiveness counted the
    /// qualified name as a catch-all: `match c { Color.Red => … }` compiled
    /// and native produced no value for a `Green`.
    fn reject_foreign_variant(
        &mut self,
        name: &str,
        named: Option<rask_types::TypeId>,
        type_id: rask_types::TypeId,
        scrutinee: &Type,
        span: Span,
    ) -> bool {
        // Read against an open scrutinee or one branch of a result, the type
        // came from the pattern itself and can't disagree with it.
        if !matches!(scrutinee, Type::Named(_) | Type::Generic { .. }) {
            return false;
        }
        let variant = name.rsplit('.').next().unwrap_or(name);
        let (variants, is_enum) = match self.types.get(type_id) {
            Some(TypeDef::Enum { variants, .. }) => {
                (variants.iter().map(|(v, _)| v.clone()).collect::<Vec<_>>(), true)
            }
            Some(TypeDef::Struct { .. }) => (Vec::new(), false),
            _ => return false,
        };
        let declared = is_enum && variants.iter().any(|v| v == variant);
        // The qualifier, when it resolves, has to be the scrutinee's enum:
        // `Size.Big` names `Size` even when `Color` happens to have a `Big`,
        // and a program's `Color.Red` isn't a `terminal.Color.Red`. It
        // resolves where the pattern was written: a stdlib body is checked
        // under the stdlib's names. One that doesn't resolve (a module path)
        // is left to the variant lookup.
        let qualifier = named.or_else(|| name.rsplit_once('.').and_then(|(q, _)| self.types.get_type_id(q)));
        let qualifier_matches = qualifier.is_none_or(|id| id == type_id);
        // The qualifier is another type that prints like the scrutinee's:
        // the program's `Color` against the stdlib's.
        let namesake = qualifier
            .filter(|&id| {
                id != type_id
                    && self.types.written_type_name(id) == self.types.written_type_name(type_id)
            })
            .map(|id| self.types.shown_name(id));
        // A struct read by a bare name is a destructure, not a variant.
        if !is_enum && !name.contains('.') {
            return false;
        }
        if declared && qualifier_matches {
            return false;
        }
        self.errors.push(TypeError::PatternVariantMismatch {
            pattern: name.to_string(),
            scrutinee: self.ctx.apply(scrutinee),
            variants,
            namesake,
            span,
        });
        true
    }

    /// What enum `id`'s parameters are bound to in `scrutinee_ty`: its own
    /// arguments, or those of the branch that is this enum when the scrutinee
    /// is a `T or E`. A fresh variable per parameter when it says nothing.
    fn pattern_enum_args(&mut self, id: rask_types::TypeId, arity: usize, scrutinee_ty: &Type) -> Vec<Type> {
        let type_args = |args: &[GenericArg]| -> Vec<Type> {
            args.iter()
                .filter_map(|a| match a {
                    GenericArg::Type(t) => Some((**t).clone()),
                })
                .collect()
        };
        let resolved = normalize_type(&self.ctx.apply(scrutinee_ty), &self.types);
        let found = match &resolved {
            Type::Generic { base, args } if *base == id => Some(type_args(args)),
            Type::Result { .. } => two_branch_leaves(&mut self.ctx, &self.types, &resolved)
                .iter()
                .find_map(|leaf| match leaf {
                    Type::Generic { base, args } if *base == id => Some(type_args(args)),
                    _ => None,
                }),
            _ => None,
        };
        match found {
            Some(args) if args.len() == arity => args,
            _ => (0..arity).map(|_| self.ctx.fresh_var()).collect(),
        }
    }

    pub(super) fn check_constructor_pattern(
        &mut self,
        pat_id: rask_ast::NodeId,
        name: &str,
        enum_id: Option<rask_types::TypeId>,
        fields: &[Pattern],
        scrutinee_ty: &Type,
        span: Span,
    ) -> Vec<(String, Type)> {
        let resolved_scrutinee = self.ctx.apply(scrutinee_ty);

        match name {
            "Ok" => {
                match &resolved_scrutinee {
                    Type::Result { ok, .. } => {
                        if fields.len() == 1 {
                            return self.check_pattern(&fields[0], ok, span);
                        }
                        // Bare `Ok` (no fields): return inner type for guard unwrapping
                        if fields.is_empty() {
                            return vec![("".to_string(), *ok.clone())];
                        }
                    }
                    Type::Var(_) => {
                        let ok_ty = self.ctx.fresh_var();
                        let err_ty = self.ctx.fresh_var();
                        self.ctx.add_constraint(TypeConstraint::Equal(
                            scrutinee_ty.clone(),
                            Type::Result {
                                ok: Box::new(ok_ty.clone()),
                                err: Box::new(err_ty),
                            },
                            span,
                        ));
                        if fields.len() == 1 {
                            return self.check_pattern(&fields[0], &ok_ty, span);
                        }
                        // Bare `Ok`: return fresh inner type for guard unwrapping
                        if fields.is_empty() {
                            return vec![("".to_string(), ok_ty)];
                        }
                    }
                    _ => {}
                }
            }
            "Err" => {
                match &resolved_scrutinee {
                    Type::Result { err, .. } => {
                        if fields.len() == 1 {
                            return self.check_pattern(&fields[0], err, span);
                        }
                        if fields.is_empty() {
                            return vec![("".to_string(), *err.clone())];
                        }
                    }
                    Type::Var(_) => {
                        let ok_ty = self.ctx.fresh_var();
                        let err_ty = self.ctx.fresh_var();
                        self.ctx.add_constraint(TypeConstraint::Equal(
                            scrutinee_ty.clone(),
                            Type::Result {
                                ok: Box::new(ok_ty),
                                err: Box::new(err_ty.clone()),
                            },
                            span,
                        ));
                        if fields.len() == 1 {
                            return self.check_pattern(&fields[0], &err_ty, span);
                        }
                        if fields.is_empty() {
                            return vec![("".to_string(), err_ty)];
                        }
                    }
                    _ => {}
                }
            }
            "Some" => {
                match resolved_scrutinee.as_option() {
                    Some(inner) => {
                        let inner = inner.clone();
                        if fields.len() == 1 {
                            return self.check_pattern(&fields[0], &inner, span);
                        }
                        if fields.is_empty() {
                            return vec![("".to_string(), inner)];
                        }
                    }
                    None if matches!(resolved_scrutinee, Type::Var(_)) => {
                        let inner_ty = self.ctx.fresh_var();
                        self.ctx.add_constraint(TypeConstraint::Equal(
                            scrutinee_ty.clone(),
                            Type::option(inner_ty.clone()),
                            span,
                        ));
                        if fields.len() == 1 {
                            return self.check_pattern(&fields[0], &inner_ty, span);
                        }
                        if fields.is_empty() {
                            return vec![("".to_string(), inner_ty)];
                        }
                    }
                    _ => {}
                }
            }
            "None" => {
                if fields.is_empty() {
                    // Constrain scrutinee to Option unless already known to be one.
                    // Var types need the constraint too — otherwise a standalone
                    // None arm won't propagate the Option requirement.
                    if !resolved_scrutinee.is_option() {
                        let inner_ty = self.ctx.fresh_var();
                        self.ctx.add_constraint(TypeConstraint::Equal(
                            scrutinee_ty.clone(),
                            Type::option(inner_ty),
                            span,
                        ));
                    }
                    return vec![];
                }
            }
            _ => {}
        }

        // A variant of the enum a `T?` holds, `State.Busy(k)` or a bare
        // `Busy(k)` on a `State?`, is checked against the value inside: the
        // test is present, then the variant, and the payload binds at the
        // enum's field types. Left on the option, the payload bound to a
        // variable nothing solved, and native read the option's tag as the
        // enum's (#2114).
        if let Some(inner) = resolved_scrutinee.as_option() {
            let inner = self.ctx.apply(inner);
            let (qualified, inner_enum) = self.qualify_variant_name(name, &inner);
            let holds = match (self.named_enum(&qualified, inner_enum), normalize_type(&inner, &self.types)) {
                (Some((id, _)), Type::Named(b) | Type::Generic { base: b, .. }) => id == b,
                _ => false,
            };
            if holds {
                return self.check_constructor_pattern(pat_id, &qualified, inner_enum, fields, &inner, span);
            }
        }

        // A bare variant against a `T or E` or `T?` names a variant of one of
        // the enums the value can hold (PM8): `Code(c)` on a `State or Fail`
        // is `Fail.Code(c)`. Without this the payload bound to a variable
        // nothing solved, and native couldn't lower a use of it. A struct of
        // the same name doesn't hide the variant unless the struct is a branch.
        if !name.contains('.')
            && matches!(resolved_scrutinee, Type::Result { .. })
            && !self.names_branch_type(name, &resolved_scrutinee)
        {
            let found = self.branch_variants(name, &resolved_scrutinee);
            if let [(qualified, _, branch_enum)] = found.as_slice() {
                let (qualified, branch_enum) = (qualified.clone(), *branch_enum);
                return self.check_constructor_pattern(pat_id, &qualified, Some(branch_enum), fields, scrutinee_ty, span);
            }
            if found.is_empty() && self.pattern_type_name(name).is_some() {
                self.errors.push(TypeError::TypePatternNotResult {
                    ty_name: name.to_string(),
                    found: resolved_scrutinee,
                    span,
                });
            } else {
                self.report_unknown_pattern_name(name, &resolved_scrutinee, span);
            }
            return vec![];
        }

        // Qualified `Enum.Variant` patterns: the variant lookup needs the
        // bare variant name, not the enum-qualified path.
        let variant_lookup_name = name.rsplit('.').next().unwrap_or(name);

        // `Holder<i64>` reaches here as `Generic`, not `Named`, so read the base
        // id out of either and remember what its parameters were bound to. Only
        // `Named` used to be handled: matching a generic enum fell through to the
        // fresh-variable path below, and `Holder.Full(v)` bound `v` to a variable
        // nothing ever solved. The value came out right anyway because MIR's
        // fallback guesses a machine word, which is what an `i64` payload is —
        // a `string` or `f64` payload in the same position would not have been.
        // A box is what it holds to a pattern (mem.heap/HP5): `List.Cons(x, _)`
        // against a `Heap<List>` matches the `List`. `Heap` is never a
        // registered type — `parse_type` always leaves it spelled — so it has
        // to come off before the enum is looked up, or the lookup finds no
        // enum and every field binds to a variable nothing solves (#1026).
        let resolved_scrutinee =
            normalize_type(resolved_scrutinee.peel_heap(), &self.types);
        // `Other.Boom` against a `T or E`: a variant of the enum that is one
        // of the scrutinee's branches, a member of a union error side
        // included. Filed whether or not it binds a payload.
        if matches!(resolved_scrutinee, Type::Result { .. }) {
            if let Some((id, _)) = self.named_enum(name, enum_id) {
                let leaves = two_branch_leaves(&mut self.ctx, &self.types, &resolved_scrutinee);
                let is_branch = leaves
                    .iter()
                    .any(|leaf| matches!(leaf, Type::Named(b) | Type::Generic { base: b, .. } if *b == id));
                if is_branch {
                    self.pattern_targets.insert(
                        pat_id,
                        rask_types::PatternTarget::Variant { enum_id: id, variant: variant_lookup_name.to_string() },
                    );
                }
            }
        }
        let (base_id, type_args) = match &resolved_scrutinee {
            Type::Named(id) => (Some(*id), Vec::new()),
            Type::Generic { base, args } => (
                Some(*base),
                args.iter()
                    .filter_map(|a| match a {
                        GenericArg::Type(t) => Some((**t).clone()),
                    })
                    .collect(),
            ),
            // The scrutinee hasn't been worked out yet — a value returned by a
            // channel receive, or bound by an enclosing pattern that was in the
            // same state. A qualified pattern names its own enum, though, so the
            // payload types are readable from that alone, instead of binding
            // every field to a fresh variable nothing ever solves (#1026).
            //
            // The scrutinee is *not* pinned to that enum. It may well be a
            // `void or GrowError<i32>` and the arm matching only its error side,
            // and saying the whole thing is a `GrowError` rejects the match.
            Type::Var(_) => match self.named_enum(name, enum_id) {
                Some((id, params)) => (
                    Some(id),
                    params.iter().map(|_| self.ctx.fresh_var()).collect(),
                ),
                None => (None, Vec::new()),
            },
            // `MyErr.Bad(m)` against an `i64 or MyErr`: the pattern is about
            // one branch, so its payload types come from that branch. It fell
            // to the fresh-variable path, and native couldn't resolve a method
            // call on `m`. A bare `r is MyErr.Worse` binds nothing and is a
            // tag test, whatever the variant carries.
            Type::Result { .. } => match self.named_enum(name, enum_id) {
                Some((id, params)) => {
                    let leaves = two_branch_leaves(&mut self.ctx, &self.types, &resolved_scrutinee);
                    let args = leaves.iter().find_map(|leaf| match leaf {
                        Type::Named(b) if *b == id => Some(Vec::new()),
                        Type::Generic { base, args } if *base == id => Some(
                            args.iter()
                                .filter_map(|a| match a {
                                    GenericArg::Type(t) => Some((**t).clone()),
                                })
                                .collect(),
                        ),
                        _ => None,
                    });
                    // No branch is this enum, and none is still open to
                    // become it, so the arm can never match. Unreported, it
                    // reached lowering as an internal error.
                    if args.is_none() && !leaves.iter().any(|l| matches!(l, Type::Var(_))) {
                        self.errors.push(TypeError::TypePatternNotResult {
                            ty_name: self.types.shown_name(id),
                            found: resolved_scrutinee.clone(),
                            span,
                        });
                        return vec![];
                    }
                    if fields.is_empty() {
                        (None, Vec::new())
                    } else {
                        let args = args.unwrap_or_else(|| params.iter().map(|_| self.ctx.fresh_var()).collect());
                        (Some(id), args)
                    }
                }
                None => (None, Vec::new()),
            },
            _ => (None, Vec::new()),
        };

        if let Some(type_id) = base_id {
            if self.reject_foreign_variant(name, enum_id, type_id, &resolved_scrutinee, span) {
                return vec![];
            }
            let found = self.types.get(type_id).and_then(|def| {
                if let TypeDef::Enum { variants, type_params, .. } = def {
                    variants.iter()
                        .find(|(n, _)| n == variant_lookup_name)
                        .map(|(_, f)| (f.clone(), type_params.clone()))
                } else {
                    None
                }
            });

            if let Some((variant_field_types, type_params)) = found {
                self.pattern_targets.insert(
                    pat_id,
                    rask_types::PatternTarget::Variant { enum_id: type_id, variant: variant_lookup_name.to_string() },
                );
                if fields.len() != variant_field_types.len() {
                    self.errors.push(TypeError::ArityMismatch {
                        expected: variant_field_types.len(),
                        found: fields.len(),
                        span,
                    });
                    return vec![];
                }
                let subst: HashMap<&str, Type> = type_params
                    .iter()
                    .map(|p| p.as_str())
                    .zip(type_args.iter().cloned())
                    .collect();
                let mut bindings = vec![];
                for (pat, field_ty) in fields.iter().zip(variant_field_types.iter()) {
                    let field_ty = if subst.is_empty() {
                        field_ty.clone()
                    } else {
                        Self::substitute_type_params(field_ty, &subst)
                    };
                    bindings.extend(self.check_pattern(pat, &field_ty, span));
                }
                return bindings;
            }
        }

        // `n is bogus(x)` on an `i64`, `p is some(v)` on an `i64?`: the name
        // is no variant of anything, and the value's type is known. It used
        // to bind `x` to a variable nothing solved, and the backends disagreed
        // on whether the test held.
        let settled = self.settle_number(&resolved_scrutinee);
        let payload_ty = if self.named_enum(name, enum_id).is_none()
            && !settled.contains(&|t| {
                matches!(t, Type::Var(_) | Type::Error | Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. })
            })
        {
            self.errors.push(TypeError::PatternVariantMismatch {
                pattern: name.to_string(),
                scrutinee: settled,
                variants: Vec::new(),
                namesake: None,
                span,
            });
            Some(Type::Error)
        } else {
            None
        };

        let mut bindings = vec![];
        for pat in fields {
            let ty = payload_ty.clone().unwrap_or_else(|| self.ctx.fresh_var());
            bindings.extend(self.check_pattern(pat, &ty, span));
        }
        bindings
    }
}

/// A range pattern bound's value: an integer or char literal, maybe negated.
fn range_bound(e: &rask_ast::expr::Expr) -> Option<i128> {
    use rask_ast::expr::{ExprKind, UnaryOp};
    match &e.kind {
        ExprKind::Int(n, _) => Some(*n),
        ExprKind::Char(c) => Some(*c as i128),
        ExprKind::Unary { op: UnaryOp::Neg, operand } => range_bound(operand).and_then(i128::checked_neg),
        ExprKind::MethodCall { object, method, args, .. } if method == "neg" && args.is_empty() => {
            range_bound(object).and_then(i128::checked_neg)
        }
        _ => None,
    }
}

fn range_bound_text(e: &rask_ast::expr::Expr) -> String {
    match &e.kind {
        rask_ast::expr::ExprKind::Char(c) => format!("{c:?}"),
        _ => range_bound(e).map(|n| n.to_string()).unwrap_or_default(),
    }
}
