// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! What each closure literal captures, and whether it carries its captures or
//! points at them (mem.closures/CM1–CM3, conc.async/S5, mem.ownership/T2).
//!
//! A closure that outlives the frame that built it has to carry its captures;
//! one that doesn't points at them. It outlives the frame when it is handed
//! to a `take` parameter, returned, stored in a struct or through a field or
//! an index, or is the body of a task the frame doesn't join where it spawned
//! it. Lowering and the interpreter read these facts to build the closure.
//!
//! A capture is a name the body reads whose binding sits outside the closure:
//! the resolver records which symbols a closure declares (`body_locals`), so
//! anything else local it reads came from around it.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use rask_ast::decl::Decl;
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::ty::ParamMode;
use rask_ast::visit::{self, visit_body, Visit};
use rask_ast::NodeId;
use rask_resolve::{SymbolId, SymbolKind};
use rask_types::{Type, TypeDef, TypeId};

use crate::bodies::Body;
use crate::{CopyVerdict, TypedProgram};

/// The closure facts lowering, mono and the interpreter read.
#[derive(Default)]
pub struct Closures {
    /// Closures that outlive their frame, so they carry their captures.
    pub escaping: HashSet<NodeId>,
    /// Each closure's captures by name, with the body's first read of each,
    /// in the order the body first reads them. A carrying closure holds these
    /// and nothing else, and its clone copies these (mem.closures/CV2).
    pub captures: HashMap<NodeId, Vec<(String, NodeId)>>,
    /// For a carrying closure or a task, the captures that are borrowed or
    /// `mutate` parameters of an enclosing frame: held without being owned,
    /// so never freed through the closure (CM3).
    pub lent: HashMap<NodeId, Vec<String>>,
    /// The captures a carrying closure takes out of its frame: the ones that
    /// don't copy and aren't lent. The frame no longer owns them. Each with
    /// its first read in the closure's body, which has its type.
    pub moved: HashMap<NodeId, Vec<(String, NodeId)>>,
    /// `moved`, by symbol: an ensure stands down for the capture it cleans
    /// up, not for another binding spelled the same.
    pub moved_symbols: HashMap<NodeId, Vec<SymbolId>>,
    /// Closures that capture a link or a `Local` box, so they may not reach
    /// another task (T2, conc.sync/SH7).
    pub task_bound: HashSet<NodeId>,
    /// Closures in a generic body whose captures mention a type parameter,
    /// with each such capture's name and type: whether one may cross to
    /// another task is decided per instance.
    pub generic: HashMap<NodeId, Vec<(String, Type)>>,
}

/// The closure facts for every closure literal in `bodies`. `moving_reads`,
/// `consumed` (the places given away, by the name at their root),
/// `payloads` (the names whose payload is handed on) and `ensure_subjects` (each ensure's subject, by symbol) say what a task's
/// block gives away, which decides whether a task joined where it was
/// spawned borrows its frame.
pub fn find(
    typed: &TypedProgram,
    moving_reads: &HashSet<NodeId>,
    consumed: &crate::moving_reads::Consumed,
    payloads: &crate::moving_reads::Payloads,
    ensure_subjects: &HashMap<NodeId, SymbolId>,
    bodies: &[&[Decl]],
) -> Closures {
    let mut out = Closures::default();
    for decls in bodies {
        for body in crate::bodies::bodies(decls, typed) {
            Frame::run(typed, moving_reads, consumed, payloads, ensure_subjects, &body, &mut out);
        }
    }
    out
}

/// One capture: the name, its outer symbol, and the body's first read of it.
struct Capture<'a> {
    name: String,
    symbol: SymbolId,
    first: &'a Expr,
}

struct Frame<'a, 'b> {
    typed: &'a TypedProgram,
    moving_reads: &'b HashSet<NodeId>,
    consumed: &'b crate::moving_reads::Consumed,
    payloads: &'b crate::moving_reads::Payloads,
    ensure_subjects: &'b HashMap<NodeId, SymbolId>,
    body: &'b Body<'a>,
}

impl<'a, 'b> Frame<'a, 'b> {
    fn run(
        typed: &'a TypedProgram,
        moving_reads: &'b HashSet<NodeId>,
        consumed: &'b crate::moving_reads::Consumed,
    payloads: &'b crate::moving_reads::Payloads,
        ensure_subjects: &'b HashMap<NodeId, SymbolId>,
        body: &'b Body<'a>,
        out: &mut Closures,
    ) {
        let frame = Frame { typed, moving_reads, consumed, payloads, ensure_subjects, body };
        let literals = frame.literals();
        let captures: HashMap<NodeId, Vec<Capture<'a>>> =
            literals.iter().map(|c| (c.id, frame.captures_of(c))).collect();
        let places: HashSet<String> = body
            .func
            .map(|f| f.params.iter().filter(|p| p.is_mutate).map(|p| p.name.clone()).collect())
            .unwrap_or_default();

        // conc.async/B1: a task joined where it was spawned borrows its
        // frame, unless its block gives away something it names. Whether it
        // does depends on what the closures inside it carry, which depends
        // on which tasks borrow, so this runs until no more tasks carry.
        // Each round only takes tasks away, so it ends.
        let mut borrowing = frame.joined_tasks();
        let (escapes, moved) = loop {
            let mut walk = Escapes {
                frame: &frame,
                borrowing: &borrowing,
                places: places.clone(),
                writes_capture: HashSet::new(),
                escaping: HashSet::new(),
                task_bodies: HashSet::new(),
            };
            walk.stmts(body.stmts, &mut HashMap::new());
            let moved = frame.moved(&captures, &walk.escaping);
            let carrying: Vec<NodeId> = borrowing
                .iter()
                .filter(|(_, b)| frame.gives_away(b, &captures[&b.id], &moved))
                .map(|(s, _)| *s)
                .collect();
            if carrying.is_empty() {
                break (walk, moved);
            }
            for s in carrying {
                borrowing.remove(&s);
            }
        };

        for c in &literals {
            let caps = &captures[&c.id];
            out.captures.insert(c.id, caps.iter().map(|k| (k.name.clone(), k.first.id)).collect());
            let carries = escapes.escaping.contains(&c.id);
            if carries || escapes.task_bodies.contains(&c.id) {
                let lent: Vec<String> =
                    caps.iter().filter(|k| frame.lent(k.symbol)).map(|k| k.name.clone()).collect();
                if !lent.is_empty() {
                    out.lent.insert(c.id, lent);
                }
            }
            frame.task_crossing(c.id, caps, out);
        }
        out.escaping.extend(escapes.escaping);
        for (id, caps) in moved {
            out.moved.insert(id, caps.iter().map(|(n, _, first)| (n.clone(), *first)).collect());
            out.moved_symbols.insert(id, caps.into_iter().map(|(_, s, _)| s).collect());
        }
    }

    /// Every closure literal in the body, task blocks' included.
    fn literals(&self) -> Vec<&'a Expr> {
        let mut out = Vec::new();
        visit::walk_body(self.body.stmts, &mut |e| {
            if matches!(e.kind, ExprKind::Closure { .. }) {
                out.push(e);
            }
        });
        out
    }

    /// The symbols a closure declares, its parameters among them.
    fn own(&self, closure: &Expr) -> Range<u32> {
        self.typed.body_locals.get(&closure.id).cloned().unwrap_or(0..0)
    }

    /// The local symbol `e` reads, when it is an identifier naming one.
    fn local(&self, e: &Expr) -> Option<SymbolId> {
        if !matches!(e.kind, ExprKind::Ident(_)) {
            return None;
        }
        let s = *self.typed.resolutions.get(&e.id)?;
        let sym = self.typed.symbols.get(s)?;
        matches!(sym.kind, SymbolKind::Variable { .. } | SymbolKind::Parameter { .. }).then_some(s)
    }

    fn captures_of(&self, closure: &'a Expr) -> Vec<Capture<'a>> {
        let ExprKind::Closure { body, .. } = &closure.kind else { return Vec::new() };
        let own = self.own(closure);
        let mut out: Vec<Capture<'a>> = Vec::new();
        visit::walk_expr(body, &mut |e| {
            let (ExprKind::Ident(name), Some(s)) = (&e.kind, self.local(e)) else { return };
            if !own.contains(&s.0) && !out.iter().any(|c| c.symbol == s) {
                out.push(Capture { name: name.clone(), symbol: s, first: e });
            }
        });
        out
    }

    /// A borrowed or `mutate` parameter: the caller's, still there when the
    /// call returns.
    fn lent(&self, s: SymbolId) -> bool {
        matches!(
            self.typed.symbols.get(s).map(|s| &s.kind),
            Some(SymbolKind::Parameter { is_take: false, .. })
        )
    }

    /// Whether a capture of this type copies. A link counts: it is a
    /// pointer, and carrying one copies the pointer.
    fn copies(&self, ty: &Type) -> bool {
        let b = self.body;
        self.typed.types.copy_verdict_with(ty, &|n| b.is_param(n), &|n| b.is_copy_param(n)) == CopyVerdict::Copy
            || is_link(self.typed, ty)
    }

    /// Whether a value of this type can hold a closure: a function type
    /// somewhere in it, in a declared field or variant or behind an alias, a
    /// sequence, or something the type alone doesn't settle (a type variable, an
    /// interface, an interface object). A field typed by a type parameter is
    /// left to the arguments, which `contains` walks anyway.
    fn may_hold_closure(&self, ty: &Type, seen: &mut HashSet<TypeId>) -> bool {
        let types = &self.typed.types;
        ty.contains(&|t| match t {
            Type::Fn { .. } | Type::Var(_) | Type::Assoc { .. } | Type::InterfaceObject { .. } => true,
            // A sequence's adapters hold their callbacks, behind no field.
            _ => types.is_lang(t, rask_types::LangItem::Sequence) || types.is_lang(t, rask_types::LangItem::SequenceMut),
        }) || {
            let ids = std::cell::RefCell::new(Vec::new());
            ty.contains(&|t| {
                if let Type::Named(id) | Type::Generic { base: id, .. } = t {
                    ids.borrow_mut().push(*id);
                }
                false
            });
            ids.into_inner().into_iter().any(|id| {
                seen.insert(id)
                    && match self.typed.types.get(id) {
                        Some(TypeDef::Struct { fields, .. } | TypeDef::Union { fields, .. }) => {
                            fields.iter().any(|(_, f)| self.may_hold_closure(f, seen))
                        }
                        Some(TypeDef::Enum { variants, .. }) => {
                            variants.iter().flat_map(|(_, v)| v).any(|f| self.may_hold_closure(f, seen))
                        }
                        // `type Sizer = func() -> usize` is the function type
                        // it names.
                        Some(TypeDef::NominalAlias { underlying, .. }) => self.may_hold_closure(underlying, seen),
                        Some(TypeDef::Primitive { .. }) => false,
                        _ => true,
                    }
            })
        }
    }

    /// CM2: the captures a carrying closure moves into its environment.
    fn moved(
        &self,
        captures: &HashMap<NodeId, Vec<Capture<'a>>>,
        escaping: &HashSet<NodeId>,
    ) -> HashMap<NodeId, Vec<(String, SymbolId, NodeId)>> {
        let mut out = HashMap::new();
        for (id, caps) in captures {
            if !escaping.contains(id) {
                continue;
            }
            let moved: Vec<(String, SymbolId, NodeId)> = caps
                .iter()
                .filter(|k| !self.lent(k.symbol))
                .filter(|k| !self.typed.node_types.get(&k.first.id).is_some_and(|t| self.copies(t)))
                .map(|k| (k.name.clone(), k.symbol, k.first.id))
                .collect();
            if !moved.is_empty() {
                out.insert(*id, moved);
            }
        }
        out
    }

    /// Tasks spawned and joined in the same statement list, by `Spawn` node,
    /// with their bodies.
    fn joined_tasks(&self) -> HashMap<NodeId, &'a Expr> {
        struct Lists<'a>(HashMap<NodeId, &'a Expr>);
        impl<'a> Visit<'a> for Lists<'a> {
            fn expr(&mut self, _: &'a Expr) -> bool {
                true
            }
            fn list(&mut self, stmts: &'a [Stmt], _: bool) {
                for w in rask_ast::tasks::windows(stmts) {
                    self.0.insert(w.spawn.id, w.body);
                }
            }
        }
        let mut lists = Lists(HashMap::new());
        lists.list(self.body.stmts, false);
        visit_body(self.body.stmts, &mut lists);
        lists.0
    }

    /// Whether a task's block gives away something it names: hands it to a
    /// new owner, discards it, cleans it up in an `ensure`, lets a closure
    /// carry it off, or hands it back as the task's value.
    fn gives_away(
        &self,
        task: &'a Expr,
        caps: &[Capture<'a>],
        moved: &HashMap<NodeId, Vec<(String, SymbolId, NodeId)>>,
    ) -> bool {
        let mut symbols: HashSet<SymbolId> = caps.iter().map(|c| c.symbol).collect();
        let ExprKind::Closure { body, .. } = &task.kind else { return false };

        // By symbol: an inner `let v` spelled like a capture is the task's own.
        struct Gives<'c> {
            subjects: &'c HashMap<NodeId, SymbolId>,
            statements: &'c HashMap<NodeId, SymbolId>,
            moved: &'c HashMap<NodeId, Vec<(String, SymbolId, NodeId)>>,
            task: NodeId,
            symbols: &'c HashSet<SymbolId>,
            own: Range<u32>,
            found: bool,
        }
        impl<'a> Visit<'a> for Gives<'_> {
            fn expr(&mut self, e: &'a Expr) -> bool {
                if e.id != self.task && matches!(e.kind, ExprKind::Closure { .. }) {
                    if self.moved.get(&e.id).is_some_and(|m| m.iter().any(|(_, s, _)| self.symbols.contains(s))) {
                        self.found = true;
                    }
                }
                !self.found
            }
            fn stmt(&mut self, s: &'a Stmt) -> bool {
                // `discard v` names `v` in a statement, not an expression,
                // so `captures_of` never lists it: any variable it spends
                // that the block didn't bind is the frame's.
                let given = match &s.kind {
                    StmtKind::Discard { .. } => self.statements.get(&s.id).filter(|g| !self.own.contains(&g.0)),
                    StmtKind::Ensure { .. } => self.subjects.get(&s.id).filter(|g| self.symbols.contains(g)),
                    _ => None,
                };
                if given.is_some() {
                    self.found = true;
                }
                !self.found
            }
        }
        let mut gives = Gives {
            subjects: self.ensure_subjects,
            statements: &self.typed.statement_symbols,
            moved,
            task: task.id,
            symbols: &symbols,
            own: self.own(task),
            found: false,
        };
        visit::visit_expr(task, &mut gives);
        if gives.found {
            return true;
        }
        let named_payloads = self.bound_parts(body, &mut symbols);
        let mut taken = false;
        visit::walk_expr(body, &mut |e| {
            // `eat(o!)`, `eat(o ?? fallback)`: the payload is part of `o`.
            // `let x = o!` isn't: `x` is the payload under another name,
            // taken only if `x` is (as the MIR check reads it).
            if self.payloads.contains(&e.id)
                && !named_payloads.contains(&e.id)
                && self.local(e).is_some_and(|s| symbols.contains(&s))
            {
                taken = true;
            }
            // The capture, or a part of it: `q.push(b.items)` takes `b`'s
            // `items`, and a task that leaves the rest of `b` behind has
            // still taken `b` from its frame (#2265).
            if self.consumed.contains_key(&e.id) && self.local(e).is_some_and(|s| symbols.contains(&s)) {
                taken = true;
            }
            // `other => keep(other)` takes the scrutinee in its arm.
            if let ExprKind::Match { scrutinee, arms } = &e.kind {
                if arms.iter().any(|a| self.moving_reads.contains(&a.pattern.id))
                    && self.local(scrutinee).is_some_and(|s| symbols.contains(&s))
                {
                    taken = true;
                }
            }
        });
        taken || self.hands_back(body, &symbols)
    }

    /// Adds to `symbols` the names a pattern binds from one of them: `b` in
    /// `if o? as b`, `x` in `match p { Pair(x, _) => … }`, and `x` in
    /// `let x = o!` or `let x = o ?? d`. Handing `b` on hands on part of
    /// `o`. Returns the `o` of each such `let`, whose payload read alone
    /// hands nothing on.
    fn bound_parts(&self, body: &'a Expr, symbols: &mut HashSet<SymbolId>) -> HashSet<NodeId> {
        struct Bound<'f, 'a, 'b> {
            frame: &'f Frame<'a, 'b>,
            symbols: &'f mut HashSet<SymbolId>,
            named: HashSet<NodeId>,
            grew: bool,
        }
        impl<'a> Bound<'_, '_, '_> {
            /// `binder` is the pattern, or the `o? as b` test.
            fn bind(&mut self, from: &Expr, binder: NodeId) {
                let mut root = from;
                loop {
                    match &root.kind {
                        ExprKind::Field { object, .. } => root = object,
                        ExprKind::Unwrap { expr, .. } => root = expr,
                        _ => break,
                    }
                }
                if !self.frame.local(root).is_some_and(|s| self.symbols.contains(&s)) {
                    return;
                }
                let Some(range) = self.frame.typed.pattern_bindings.get(&binder) else { return };
                for s in range.clone() {
                    self.grew |= self.symbols.insert(SymbolId(s));
                }
            }
        }
        impl<'a> Visit<'a> for Bound<'_, '_, '_> {
            fn expr(&mut self, e: &'a Expr) -> bool {
                match &e.kind {
                    ExprKind::IfLet { expr, pattern, .. } | ExprKind::IsPattern { expr, pattern } => {
                        self.bind(expr, pattern.id)
                    }
                    ExprKind::IsPresent { expr, binding: Some(_), .. } => self.bind(expr, e.id),
                    ExprKind::Match { scrutinee, arms } => arms.iter().for_each(|a| self.bind(scrutinee, a.pattern.id)),
                    _ => {}
                }
                true
            }
            fn stmt(&mut self, s: &'a Stmt) -> bool {
                match &s.kind {
                    StmtKind::LetPattern { pattern, init, .. } => self.bind(init, pattern.id),
                    // Not `mut x = o!`: a writable copy, which hands it on.
                    StmtKind::Let { init, .. } => {
                        let (ExprKind::Unwrap { expr: inner, .. } | ExprKind::NullCoalesce { value: inner, .. }) =
                            &init.kind
                        else {
                            return true;
                        };
                        let mut root = &**inner;
                        while let ExprKind::Field { object, .. } = &root.kind {
                            root = object;
                        }
                        if !self.frame.local(root).is_some_and(|r| self.symbols.contains(&r)) {
                            return true;
                        }
                        self.named.insert(root.id);
                        if let Some(x) = self.frame.typed.statement_symbols.get(&s.id) {
                            self.grew |= self.symbols.insert(*x);
                        }
                    }
                    _ => {}
                }
                true
            }
        }
        // A binding from a binding (`if o? as b { if b.next? as c … }`)
        // shows up once the outer one is in.
        let mut named = HashSet::new();
        loop {
            let mut bound = Bound { frame: self, symbols, named, grew: false };
            visit::visit_expr(body, &mut bound);
            named = bound.named;
            if !bound.grew {
                return named;
            }
        }
    }

    /// The block's value, or a `return`'s, is a capture or a field path
    /// under one that doesn't copy: it leaves with the task's result.
    fn hands_back(&self, body: &Expr, symbols: &HashSet<SymbolId>) -> bool {
        struct Returns<'a>(Vec<&'a Expr>);
        impl<'a> Visit<'a> for Returns<'a> {
            fn expr(&mut self, e: &'a Expr) -> bool {
                !matches!(e.kind, ExprKind::Closure { .. })
            }
            fn stmt(&mut self, s: &'a Stmt) -> bool {
                if let StmtKind::Return(Some(v)) = &s.kind {
                    self.0.push(v);
                }
                true
            }
        }
        let mut values = Returns(Vec::new());
        visit::visit_expr(body, &mut values);
        let tail = match &body.kind {
            ExprKind::Block(stmts) => match stmts.last() {
                Some(Stmt { kind: StmtKind::Expr(v), .. }) => Some(v),
                _ => None,
            },
            _ => Some(body),
        };
        values.0.extend(tail);
        values.0.into_iter().any(|v| self.hands_on_capture(v, symbols))
    }

    fn hands_on_capture(&self, value: &Expr, symbols: &HashSet<SymbolId>) -> bool {
        if !matches!(value.kind, ExprKind::Ident(_) | ExprKind::Field { .. }) {
            return false;
        }
        if self.typed.node_types.get(&value.id).is_none_or(|t| self.copies(t)) {
            return false;
        }
        let mut root = value;
        while let ExprKind::Field { object, .. } = &root.kind {
            root = object;
        }
        self.local(root).is_some_and(|s| symbols.contains(&s))
    }

    /// T2/SH7: what a closure takes with it, asked whether it may reach
    /// another task. A capture whose type mentions a type parameter is
    /// task-bound in some instances and not others, so it's recorded for
    /// whoever sees the concrete type.
    fn task_crossing(&self, id: NodeId, caps: &[Capture<'a>], out: &mut Closures) {
        let mut generic: Vec<(String, Type)> = Vec::new();
        for k in caps {
            let Some(ty) = self.typed.node_types.get(&k.first.id) else { continue };
            if self.typed.types.task_bound(ty).is_some() {
                out.task_bound.insert(id);
                return;
            }
            if ty.mentions_type_param(&|n| self.body.is_param(n))
                && !generic.iter().any(|(n, t)| *n == k.name && t == ty)
            {
                generic.push((k.name.clone(), ty.clone()));
            }
        }
        if !generic.is_empty() {
            out.generic.insert(id, generic);
        }
    }
}

/// `Link<T>` or `Link<T>?`.
fn is_link(typed: &TypedProgram, ty: &Type) -> bool {
    if let Some(inner) = ty.as_option() {
        return is_link(typed, inner);
    }
    match ty {
        Type::UnresolvedGeneric { name, .. } => name == "Link",
        Type::Generic { base, .. } => typed.types.type_name(*base) == "Link",
        _ => false,
    }
}

/// Which closures outlive their frame, walked in statement order: what a
/// name holds is decided by the last `let` or assignment before the read.
struct Escapes<'f, 'a, 'b> {
    frame: &'f Frame<'a, 'b>,
    /// Tasks that borrow their frame, by `Spawn` node.
    borrowing: &'f HashMap<NodeId, &'a Expr>,
    /// Names for storage outside the frame: `mutate` parameters and `with`
    /// bindings. Assigning a closure to one stores it.
    places: HashSet<String>,
    /// Closures whose body assigns to a capture (MC4).
    writes_capture: HashSet<NodeId>,
    escaping: HashSet<NodeId>,
    /// Bodies of tasks that carry their captures.
    task_bodies: HashSet<NodeId>,
}

/// The closures each variable may hold, as of the statement being walked.
/// By symbol: an inner `let f = 5` doesn't hide the outer closure `f`.
type Named = HashMap<SymbolId, Vec<NodeId>>;

impl Escapes<'_, '_, '_> {
    fn stmts(&mut self, body: &[Stmt], named: &mut Named) {
        for stmt in body {
            self.stmt(stmt, named);
        }
    }

    fn rebind(&self, symbol: Option<SymbolId>, value: &Expr, named: &mut Named) {
        let Some(symbol) = symbol else { return };
        let carried = self.closure_ids_of(value, named);
        if carried.is_empty() {
            named.remove(&symbol);
        } else {
            named.insert(symbol, carried);
        }
    }

    fn symbol(&self, e: &Expr) -> Option<SymbolId> {
        self.frame.typed.resolutions.get(&e.id).copied()
    }

    fn stmt(&mut self, stmt: &Stmt, named: &mut Named) {
        match &stmt.kind {
            StmtKind::Let { name, init, .. } | StmtKind::Mut { name, init, .. } => {
                self.places.remove(name);
                self.expr(init, named);
                self.rebind(self.frame.typed.statement_symbols.get(&stmt.id).copied(), init, named);
            }
            StmtKind::Assign { target, value, .. } => {
                self.expr(value, named);
                self.expr(target, named);
                // Through a field or an index the closure lands in something
                // that outlives the assignment; a plain name is a rebind,
                // unless it names storage outside the frame.
                match &target.kind {
                    ExprKind::Ident(name) if !self.places.contains(name) => self.rebind(self.symbol(target), value, named),
                    _ => self.mark(value, named),
                }
            }
            StmtKind::Return(Some(e)) | StmtKind::Break { value: Some(e), .. } => {
                self.expr(e, named);
                self.mark(e, named);
            }
            // A field of the struct literal being built: the value lands in it.
            StmtKind::NamedArg { name, value } => {
                self.expr(name, named);
                self.expr(value, named);
                self.mark(value, named);
            }
            StmtKind::Expr(e) | StmtKind::ComptimeIf(e) => self.expr(e, named),
            StmtKind::LetTuple { init, .. } | StmtKind::MutTuple { init, .. } => self.expr(init, named),
            StmtKind::LetPattern { init, else_branch, .. } => {
                self.expr(init, named);
                if let Some(e) = else_branch {
                    self.expr(e, named);
                }
            }
            StmtKind::While { cond, body, .. } => {
                self.expr(cond, named);
                self.stmts(body, named);
            }
            StmtKind::WhileLet { expr, body, .. } => {
                self.expr(expr, named);
                self.stmts(body, named);
            }
            StmtKind::For { iter, body, .. } | StmtKind::ComptimeFor { iter, body, .. } => {
                self.expr(iter, named);
                self.stmts(body, named);
            }
            StmtKind::Loop { body, .. } | StmtKind::Comptime(body) => self.stmts(body, named),
            StmtKind::Ensure { body, catch_handler } => {
                self.stmts(body, named);
                if let Some((_, handler)) = catch_handler {
                    self.stmts(handler, named);
                }
            }
            StmtKind::Return(None)
            | StmtKind::Break { value: None, .. }
            | StmtKind::Continue(_)
            | StmtKind::Discard { .. } => {}
        }
    }

    fn takes(&self, call: NodeId, i: usize) -> bool {
        self.frame.typed.call_modes.get(&call).and_then(|m| m.params.get(i)) == Some(&ParamMode::Take)
    }

    fn expr(&mut self, expr: &Expr, named: &mut Named) {
        visit::walk_expr_pruned(expr, &mut |e| match &e.kind {
            ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => {
                for (i, arg) in args.iter().enumerate() {
                    if self.takes(e.id, i) {
                        self.mark(&arg.expr, named);
                    }
                }
                true
            }
            ExprKind::StructLit { fields, .. } => {
                for field in fields {
                    self.mark(&field.value, named);
                }
                true
            }
            // Workaround for #3260: lowering copies a closure stored into an
            // array or tuple to the heap with copies of its captures, as it
            // does a struct literal's field. Pointing, `Vec.from([bump])`
            // then wrote to the copy and `h.w` stayed 0 (#3141). Marked
            // carrying, the captures move and a later use is refused instead.
            // CM1 says a literal kept in the frame points; this goes once
            // lowering lets it.
            ExprKind::Array(items) | ExprKind::Tuple(items) => {
                for item in items {
                    self.mark(item, named);
                }
                true
            }
            ExprKind::ArrayRepeat { value, .. } => {
                self.mark(value, named);
                true
            }
            // Statement order decides what a name stands for, and the
            // expression walk has none, so the statement walker takes these.
            ExprKind::Block(body)
            | ExprKind::Unsafe { body }
            | ExprKind::Comptime { body }
            | ExprKind::Loop { body, .. } => {
                self.stmts(body, named);
                false
            }
            ExprKind::UsingBlock { args, body, .. } => {
                for a in args {
                    self.expr(&a.expr, named);
                }
                self.stmts(body, named);
                false
            }
            ExprKind::WithAs { bindings, body } => {
                for b in bindings {
                    self.expr(&b.source, named);
                }
                let saved = self.places.clone();
                self.places.extend(bindings.iter().map(|b| b.name.clone()));
                self.stmts(body, named);
                self.places = saved;
                false
            }
            // A task joined in this block before anything else touches its
            // handle can't outlive the frame, so it points at what it names
            // like a closure that stays (conc.async/S5).
            ExprKind::Spawn { body, .. } if self.borrowing.contains_key(&e.id) => {
                self.expr(body, named);
                false
            }
            // Any other task keeps its body, so the body outlives this frame
            // and carries what it captures. A closure value the block names
            // goes into the task with it: pointing, it would write into this
            // frame from another task.
            ExprKind::Spawn { body, .. } => {
                self.escaping.insert(body.id);
                self.task_bodies.insert(body.id);
                visit::walk_expr(body, &mut |x| {
                    if let Some(ids) = self.symbol(x).and_then(|s| named.get(&s)) {
                        self.escaping.extend(ids.iter().copied());
                    }
                });
                true
            }
            // A closure body is its own frame. What it stores or returns
            // escapes *its* frame, and the names out here mean nothing in it.
            ExprKind::Closure { body, .. } => {
                if self.assigns_capture(e, body) {
                    self.writes_capture.insert(e.id);
                }
                let mut inner = HashMap::new();
                self.expr(body, &mut inner);
                // The body's value leaves it the way a `return` does: a
                // closure that ends `{ let f = || …; f }` hands `f` out.
                match &body.kind {
                    ExprKind::Block(stmts) => {
                        if let Some(Stmt { kind: StmtKind::Expr(v), .. }) = stmts.last() {
                            self.mark(v, &inner);
                        }
                    }
                    _ => self.mark(body, &inner),
                }
                false
            }
            _ => true,
        });
    }

    /// Whether a closure body assigns to a name bound outside it: a write
    /// the enclosing frame is promised to see (MC4).
    fn assigns_capture(&self, closure: &Expr, body: &Expr) -> bool {
        let own = self.frame.own(closure);
        let mut found = false;
        struct Assigns<'c, 'a, 'b> {
            frame: &'c Frame<'a, 'b>,
            own: &'c Range<u32>,
            found: &'c mut bool,
        }
        impl<'x> Visit<'x> for Assigns<'_, '_, '_> {
            fn expr(&mut self, _: &'x Expr) -> bool {
                true
            }
            fn stmt(&mut self, s: &'x Stmt) -> bool {
                if let StmtKind::Assign { target, .. } = &s.kind {
                    let mut root = target;
                    loop {
                        match &root.kind {
                            ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => root = object,
                            _ => break,
                        }
                    }
                    if self.frame.local(root).is_some_and(|sym| !self.own.contains(&sym.0)) {
                        *self.found = true;
                    }
                }
                true
            }
        }
        visit::visit_expr(
            body,
            &mut Assigns { frame: self.frame, own: &own, found: &mut found },
        );
        found
    }

    /// The closure literals an expression may be carrying: written there,
    /// bound to a name that holds one, or handed to a call whose result
    /// carries it.
    ///
    /// That last one is `return v.filter(|m| m > want)`: `filter` borrows its
    /// closure, and the closure reaches the caller through the `Sequence` it
    /// answers. A call that answers something unrelated but not copyable gets
    /// caught in this net too, which only carries what could have been
    /// pointed at, except for a closure that writes a capture: carrying would drop the
    /// write-back MC4 promises, so those are left alone.
    fn closure_ids_of(&self, expr: &Expr, named: &Named) -> Vec<NodeId> {
        match &expr.kind {
            ExprKind::Closure { .. } => vec![expr.id],
            ExprKind::Ident(_) => self.symbol(expr).and_then(|s| named.get(&s)).cloned().unwrap_or_default(),
            // A block, `if` or `match` is worth its last value: `{ let g =
            // || …; g }` carries `g`'s closure out (#2187). The block's own
            // lets are bound first, so `[{ let g = || …; g }]` finds `g`
            // even when asked before the walk has reached inside.
            ExprKind::Block(stmts) | ExprKind::Unsafe { body: stmts } => match stmts.split_last() {
                Some((Stmt { kind: StmtKind::Expr(v), .. }, rest)) => {
                    let mut inner = named.clone();
                    for s in rest {
                        match &s.kind {
                            StmtKind::Let { init, .. } | StmtKind::Mut { init, .. } => {
                                self.rebind(self.frame.typed.statement_symbols.get(&s.id).copied(), init, &mut inner)
                            }
                            StmtKind::Assign { target, value, .. } if matches!(target.kind, ExprKind::Ident(_)) => {
                                self.rebind(self.symbol(target), value, &mut inner)
                            }
                            _ => {}
                        }
                    }
                    self.closure_ids_of(v, &inner)
                }
                _ => Vec::new(),
            },
            ExprKind::If { then_branch, else_branch, .. } | ExprKind::IfLet { then_branch, else_branch, .. } => {
                let mut ids = self.closure_ids_of(then_branch, named);
                if let Some(e) = else_branch {
                    ids.extend(self.closure_ids_of(e, named));
                }
                ids
            }
            ExprKind::Match { arms, .. } => arms.iter().flat_map(|a| self.closure_ids_of(&a.body, named)).collect(),
            // A result that can't hold a closure passes none on: a copyable
            // one can't (closures move), so `return apply(|x| size(b), 1)`
            // answering `i64` carries nothing (#2744), and neither does a
            // `Vec<i64>`, so `(keep(v, |x| x < tags.len()), 1)` leaves `tags`
            // where it was.
            ExprKind::Call { .. } | ExprKind::MethodCall { .. }
                if self.frame.typed.node_types.get(&expr.id).is_some_and(|t| {
                    self.frame.copies(t) || !self.frame.may_hold_closure(t, &mut HashSet::new())
                }) =>
            {
                Vec::new()
            }
            ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => args
                .iter()
                .flat_map(|a| self.closure_ids_of(&a.expr, named))
                .filter(|id| !self.writes_capture.contains(id))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn mark(&mut self, expr: &Expr, named: &Named) {
        let ids = self.closure_ids_of(expr, named);
        self.escaping.extend(ids);
    }
}
