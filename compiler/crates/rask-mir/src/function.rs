// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! MIR function representation - control-flow graph of basic blocks.

use crate::{MirStmt, MirTerminator, MirType};

/// A value read in place that isn't Copy: storage something else still
/// holds, as the program wrote the read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct View {
    /// `src.items`, `rows[…]`, `m.get(…)`.
    pub path: String,
    /// `src`, `rows`: the variable that holds it.
    pub root: String,
    /// The value's type, for messages.
    pub ty: String,
    /// The read.
    pub at: rask_ast::Span,
    /// `let tmp = src.items`: the name and where it was bound.
    pub bound: Option<(String, rask_ast::Span)>,
    /// Bound with `mut`.
    pub mutable: bool,
    pub kind: ViewKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ViewKind {
    /// A struct's field (mem.borrowing/S1).
    Field,
    /// An element a container lends (`rows[i]`, `m.get(k)`, mem.borrowing/S3).
    /// `holder` is the container as written, `lender` its type, for messages.
    Element { holder: String, lender: String },
}

/// `let found = with rows[0] as r { r.tags.get(0) }`: the local the block's
/// value lands in, the bindings it outlives, and the value as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithValue {
    pub value: LocalId,
    pub bindings: Vec<String>,
    pub at: rask_ast::Span,
}

/// What holds a place inside a collection's buffer for a stretch of code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoldForm {
    /// `with v[i] as x { ... }`
    With,
    /// `for x in v { ... }`
    For,
    /// `for mutate x in v { ... }`
    ForMutate,
}

/// A `with` block or a loop that holds a place inside a collection, so the
/// collection may not be resized or replaced until it ends (mem.borrowing/W2,
/// ctrl.loops/LP8, LP14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    /// The collection, or the local its address or value was read into.
    pub source: LocalId,
    /// The bytes of `source` the collection sits in, when it is a field of
    /// it: offset and length.
    pub part: Option<(u32, u32)>,
    /// The collection as written, for messages.
    pub collection: String,
    pub form: HoldForm,
    /// The binding (`with`) or the loop header.
    pub at: rask_ast::Span,
    /// The name bound to the element where it sits, when there is one
    /// (`with v[0] as x`, `for mutate x in v`): the collection still owns it.
    pub binding: Option<(LocalId, String)>,
    /// The statements of the body, by block and position.
    pub body: Vec<(BlockId, usize)>,
}

/// MIR function
#[derive(Debug, Clone)]
pub struct MirFunction {
    pub name: String,
    /// The variables whose values move rather than copy: their type isn't
    /// Copy, so handing one on leaves the name empty. Filled where lowering
    /// reads a variable by name, so a variable nothing reads isn't listed.
    /// The ownership check reads it (v0.8 part B).
    pub moving_locals: std::collections::BTreeSet<LocalId>,
    /// The parameters written in the source, with where each is declared.
    /// A parameter lowering adds itself (a closure's environment, a
    /// wrapper's forwarded argument) isn't listed; the ownership check
    /// judges only these.
    pub declared_params: Vec<DeclaredParam>,
    /// The variables whose value has to be consumed exactly once (a
    /// resource, a `Heap`, a container of them), from the checker's type.
    /// The ownership check reports one still held where the function ends.
    pub linear_locals: std::collections::BTreeSet<LocalId>,
    /// Temporaries holding `none`: a linear variable given one owes nothing.
    pub empty_values: std::collections::BTreeSet<LocalId>,
    /// Locals holding a field read that isn't Copy: a view of storage the
    /// struct still holds (mem.borrowing/S1). The temporary the read lands
    /// in, and a `let` bound straight to one.
    pub views: std::collections::BTreeMap<LocalId, View>,
    /// The values `with` blocks end in, which outlive the block's bindings.
    pub with_values: Vec<WithValue>,
    /// The `with` blocks and loops holding a place in a collection.
    pub holds: Vec<Hold>,
    /// Block scopes: each one's enclosing scope. Scope 0 is the body.
    pub scopes: Vec<u32>,
    /// The scope each named variable was declared in. A variable ends with
    /// its scope; one missing here lives as long as the body.
    pub local_scopes: std::collections::BTreeMap<LocalId, u32>,
    /// The parameter a stdlib method's declaration says its result points
    /// into (`Vec.max_by_key` hands back an element of `self`).
    pub lends_from: Option<usize>,
    pub params: Vec<MirLocal>,
    pub ret_ty: MirType,
    pub locals: Vec<MirLocal>,
    pub blocks: Vec<MirBlock>,
    pub entry_block: BlockId,
    /// If true, export with C ABI (no name mangling)
    pub is_extern_c: bool,
    /// Written `@inline`: the inliner takes it whatever its size.
    pub inline_hint: bool,
    /// How each parameter was declared, by position. A `take` one the
    /// caller gave up: it is the frame's, and handing it to a keeper moves
    /// it. A borrowed one stays the caller's, so a keeper given it gets a
    /// copy (`callee_keeps::retains_what_it_hands_on`). A `mutate` one is the caller's slot, which the
    /// frame holds for the call and hands back full. Empty for a function
    /// lowering didn't build from a declaration.
    pub param_modes: Vec<rask_ast::ty::ParamMode>,
    /// A `for` loop's body lowered as the callback a sequence yields to. Its
    /// item parameter (index 1) is lowered as Borrow, and whether the body
    /// keeps the item is settled from the body once the program is lowered
    /// (`callee_keeps::settle_loop_item_modes`).
    pub item_mode_from_body: bool,
    /// The declaration this was lowered from, where a stack overflow in it
    /// is reported. `Span::new(0, 0)` for one lowering made up.
    pub span: rask_ast::Span,
}

impl MirFunction {
    /// Every local of this type, each one once.
    ///
    /// `params` is a *subset* of `locals` — `BlockBuilder::add_param` pushes a
    /// parameter into both. Code that iterated `locals` chained with `params`
    /// therefore saw every parameter twice, which is how a string parameter
    /// ended up with two RcDecs for one RcInc: the buffer was freed while the
    /// caller still held it (#698).
    pub fn locals_of_type(&self, ty: &MirType) -> Vec<LocalId> {
        let mut seen = std::collections::HashSet::new();
        self.locals
            .iter()
            .chain(self.params.iter())
            .filter(|l| l.ty == *ty)
            .filter(|l| seen.insert(l.id))
            .map(|l| l.id)
            .collect()
    }

    /// The declared type of one local, parameter or not.
    pub fn local_ty(&self, id: LocalId) -> Option<&MirType> {
        self.locals
            .iter()
            .chain(self.params.iter())
            .find(|l| l.id == id)
            .map(|l| &l.ty)
    }
}

/// Basic block in CFG
#[derive(Debug, Clone)]
pub struct MirBlock {
    pub id: BlockId,
    pub statements: Vec<MirStmt>,
    pub terminator: MirTerminator,
}

/// Local variable or temporary
#[derive(Debug, Clone)]
pub struct MirLocal {
    pub id: LocalId,
    pub name: Option<String>,
    pub ty: MirType,
    pub is_param: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalId(pub u32);

/// A parameter the program wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeclaredParam {
    pub local: LocalId,
    /// Where its name is written.
    pub at: rask_ast::Span,
    /// A closure's parameter, written between the pipes.
    pub of_closure: bool,
    /// Its value has to be consumed exactly once. Behind `mutate` that
    /// makes it a loan: nothing could be put back that the caller could
    /// consume, so it can't be handed on.
    pub linear: bool,
}
