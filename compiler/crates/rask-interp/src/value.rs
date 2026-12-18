// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Runtime values.

use std::collections::HashMap;
use indexmap::IndexMap;
use std::fmt;
use std::fs::File as StdFile;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock, Weak};
use std::sync::LazyLock;

use rask_ast::expr::Expr;

/// What a generic body's type parameters stand for in the call running it,
/// `None` for a body with none. Shared, since every closure built under it
/// keeps a copy.
pub type GenericFrame = Option<Arc<HashMap<String, rask_types::Type>>>;

/// Width and signedness carried by `Value::Int`, so integer arithmetic is
/// self-describing (type.overflow). `Untyped` means the width wasn't known at
/// the value's creation (e.g. an internally-produced length or index) and is
/// treated as i64 with no overflow check. Concrete kinds are range-checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntKind {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    Untyped,
}

impl IntKind {
    /// The range a `comptime if` holds arithmetic on this value to
    /// (`rask_ast::comptime_if::Fact`). `Untyped` is an `i64`.
    pub fn fact_range(self) -> Option<(i128, i128)> {
        use rask_ast::comptime_if::int_range;
        match self {
            IntKind::I8 => int_range("i8"),
            IntKind::I16 => int_range("i16"),
            IntKind::I32 => int_range("i32"),
            IntKind::I64 | IntKind::Untyped => None,
            IntKind::U8 => int_range("u8"),
            IntKind::U16 => int_range("u16"),
            IntKind::U32 => int_range("u32"),
            IntKind::U64 => int_range("u64"),
        }
    }

    /// P2: what `usize` is on this target — pointer-sized.
    pub fn usize_kind(target: rask_ast::Target) -> IntKind {
        if target.pointer_bits() == 32 { IntKind::U32 } else { IntKind::U64 }
    }

    /// P2: what `isize` is on this target.
    pub fn isize_kind(target: rask_ast::Target) -> IntKind {
        if target.pointer_bits() == 32 { IntKind::I32 } else { IntKind::I64 }
    }

    /// Unsigned widths carry their value as a bit pattern in the signed slot.
    pub fn is_unsigned(self) -> bool {
        matches!(self, IntKind::U8 | IntKind::U16 | IntKind::U32 | IntKind::U64)
    }

    /// Map a checker type to an int kind. Non-integers and i128/u128 (their own
    /// `Value` variants) map to `Untyped`.
    pub fn from_type(ty: &rask_types::Type, target: rask_ast::Target) -> IntKind {
        use rask_types::Type;
        match ty {
            Type::I8 => IntKind::I8,
            Type::I16 => IntKind::I16,
            Type::I32 => IntKind::I32,
            Type::I64 => IntKind::I64,
            Type::U8 => IntKind::U8,
            Type::U16 => IntKind::U16,
            Type::U32 => IntKind::U32,
            Type::U64 => IntKind::U64,
            Type::Usize => IntKind::usize_kind(target),
            Type::Isize => IntKind::isize_kind(target),
            _ => IntKind::Untyped,
        }
    }

    pub fn signed(self) -> bool {
        matches!(self, IntKind::I8 | IntKind::I16 | IntKind::I32 | IntKind::I64 | IntKind::Untyped)
    }

    /// Bit width, or None for `Untyped` (no fixed width → unchecked).
    pub fn bits(self) -> Option<u32> {
        Some(match self {
            IntKind::I8 | IntKind::U8 => 8,
            IntKind::I16 | IntKind::U16 => 16,
            IntKind::I32 | IntKind::U32 => 32,
            IntKind::I64 | IntKind::U64 => 64,
            IntKind::Untyped => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            IntKind::I8 => "i8",
            IntKind::I16 => "i16",
            IntKind::I32 => "i32",
            IntKind::I64 => "i64",
            IntKind::U8 => "u8",
            IntKind::U16 => "u16",
            IntKind::U32 => "u32",
            IntKind::U64 => "u64",
            IntKind::Untyped => "int",
        }
    }

    /// Map a type-name string (as used by `as` casts) to an int kind.
    pub fn from_name(s: &str, target: rask_ast::Target) -> Option<IntKind> {
        Some(match s {
            "i8" => IntKind::I8,
            "i16" => IntKind::I16,
            "i32" => IntKind::I32,
            "i64" => IntKind::I64,
            "isize" => IntKind::isize_kind(target),
            "u8" => IntKind::U8,
            "u16" => IntKind::U16,
            "u32" => IntKind::U32,
            "u64" => IntKind::U64,
            "usize" => IntKind::usize_kind(target),
            _ => return None,
        })
    }

    /// Mask/sign-extend an i64 into this kind's width (the value a cast to this
    /// kind must hold). Untyped and 64-bit kinds pass through.
    pub fn wrap(self, n: i64) -> i64 {
        let bits = match self.bits() {
            Some(b) if b < 64 => b,
            _ => return n,
        };
        let mask = (1i128 << bits) - 1;
        let masked = (n as i128) & mask;
        let v = if self.signed() && (masked & (1i128 << (bits - 1))) != 0 {
            masked - (1i128 << bits)
        } else {
            masked
        };
        v as i64
    }

    /// Pick the more specific of two kinds — arithmetic operands share a type,
    /// but one side may be untyped (e.g. a generic constant).
    pub fn unify(self, other: IntKind) -> IntKind {
        match (self, other) {
            (IntKind::Untyped, k) | (k, IntKind::Untyped) => k,
            (a, _) => a,
        }
    }

    /// The width integer arithmetic between the two runs at: the wider. The
    /// checker allowed two widths to meet only where that one holds every
    /// value of the other (type.primitives/CV1a); taking the left's, `u32 +
    /// u64` overflowed at 32 bits where native widened.
    pub fn wider(self, other: IntKind) -> IntKind {
        match (self.bits(), other.bits()) {
            (Some(a), Some(b)) if b > a => other,
            _ => self.unify(other),
        }
    }
}

/// Width carried by `Value::Float`, the float counterpart of `IntKind`.
///
/// Every float is stored in an `f64` slot, so without this tag an `f32`
/// computation kept ~29 bits of mantissa it doesn't have and drifted away from
/// native, where the same program does true 32-bit arithmetic. `round` puts the
/// result back on the f32 grid after each operation.
///
/// A single `+ - * /` or `sqrt` done in f64 and then rounded to f32 gives
/// exactly the f32 answer — f64 carries more than twice f32's mantissa, so
/// there's no double-rounding error to worry about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatKind {
    F32,
    F64,
    /// Width not known where the value was made (an internal constant, a
    /// stdlib return). Treated as f64.
    Untyped,
}

impl FloatKind {
    pub fn from_type(ty: &rask_types::Type) -> FloatKind {
        use rask_types::Type;
        match ty {
            Type::F32 => FloatKind::F32,
            Type::F64 => FloatKind::F64,
            _ => FloatKind::Untyped,
        }
    }

    pub fn from_name(s: &str) -> Option<FloatKind> {
        Some(match s {
            "f32" => FloatKind::F32,
            "f64" => FloatKind::F64,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            FloatKind::F32 => "f32",
            FloatKind::F64 | FloatKind::Untyped => "f64",
        }
    }

    /// Snap a value onto this width's grid. The f64 cases are identity.
    pub fn round(self, v: f64) -> f64 {
        match self {
            FloatKind::F32 => v as f32 as f64,
            FloatKind::F64 | FloatKind::Untyped => v,
        }
    }

    /// An untyped operand takes the other side's width, matching `IntKind`.
    pub fn unify(self, other: FloatKind) -> FloatKind {
        match (self, other) {
            (FloatKind::Untyped, k) | (k, FloatKind::Untyped) => k,
            (a, _) => a,
        }
    }

    /// Spell a value at this width. f64 uses Rust's own shortest form; f32
    /// mirrors `rask_fmt_float` in the C runtime so both backends print a
    /// float the same way.
    pub fn format(self, v: f64) -> String {
        match self {
            FloatKind::F32 => format_f32(v as f32),
            FloatKind::F64 | FloatKind::Untyped => v.to_string(),
        }
    }
}

/// The shortest decimal that reads back as the same `f32`, spelled out with no
/// exponent — the same walk the C runtime does.
///
/// Rust's own `{}` on an f32 also round-trips, but picks a different spelling
/// for some values (123456792f32 comes out as `123456790`), so matching native
/// means matching its algorithm rather than substituting an equivalent one.
fn format_f32(val: f32) -> String {
    if val.is_nan() {
        return "NaN".to_string();
    }
    if val.is_infinite() {
        return if val < 0.0 { "-inf" } else { "inf" }.to_string();
    }
    if val == 0.0 {
        return if val.is_sign_negative() { "-0" } else { "0" }.to_string();
    }

    let d = val as f64;
    // Fewest significant digits that still read back as this f32.
    let mut prec = 1;
    while prec < 9 {
        if format!("{:.*e}", prec - 1, d).parse::<f32>() == Ok(val) {
            break;
        }
        prec += 1;
    }

    // Spell out that rendering's own digits. Re-rendering with `{:.*}` and a
    // decimal count instead looked equivalent and isn't: a large magnitude
    // gives a negative count, and clamping it to zero prints the double's
    // exact value — 1e20f32 came out as 100000002004087734272 rather than
    // 100000000000000000000 (#845).
    expand_scientific(&format!("{:.*e}", prec - 1, d))
}

/// `1.2345e20` → `123450000000000000000`, `1.5e-9` → `0.0000000015`.
fn expand_scientific(rendered: &str) -> String {
    let (mantissa, exp) = match rendered.split_once('e') {
        Some((m, e)) => (m, e.parse::<i32>().unwrap_or(0)),
        None => return rendered.to_string(),
    };
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.trim_start_matches('-');
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    let digits: String = format!("{int_part}{frac_part}");
    let point = int_part.len() as i32 + exp;

    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if point <= 0 {
        out.push_str("0.");
        for _ in 0..-point {
            out.push('0');
        }
        out.push_str(&digits);
    } else if point as usize >= digits.len() {
        out.push_str(&digits);
        for _ in digits.len()..point as usize {
            out.push('0');
        }
    } else {
        out.push_str(&digits[..point as usize]);
        out.push('.');
        out.push_str(&digits[point as usize..]);
    }
    if out.contains('.') {
        out.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        out
    }
}

/// Process-global active Multitasking runtime slot (conc.async/C1).
/// At most one `using Multitasking { }` block may be active per process.
pub static ACTIVE_RUNTIME: LazyLock<RwLock<Option<Arc<MultitaskingRuntime>>>> =
    LazyLock::new(|| RwLock::new(None));

/// Global rack ID counter. Each Rack gets a unique ID.
static NEXT_STORE_ID: AtomicU32 = AtomicU32::new(1);

pub fn next_rack_id() -> u32 {
    NEXT_STORE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Live racks by id, weakly held.
///
/// Root-edge registration needs to get from a link to its rack at the moment
/// the link is written into an outside field. In the real design that's static
/// — the compiler knows which field targets which rack — so this registry is
/// prototype scaffolding, not part of the model. Nothing on the read path
/// touches it.
static STORE_REGISTRY: LazyLock<Mutex<HashMap<u32, Weak<Mutex<RackData>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn register_rack(rack: &Arc<Mutex<RackData>>) {
    crate::rack::RACKS_MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = rack.lock().unwrap().rack_id;
    let mut reg = STORE_REGISTRY.lock().unwrap();
    reg.retain(|_, w| w.strong_count() > 0);
    reg.insert(id, Arc::downgrade(rack));
}

pub fn rack_by_id(id: u32) -> Option<Arc<Mutex<RackData>>> {
    STORE_REGISTRY.lock().unwrap().get(&id).and_then(|w| w.upgrade())
}

/// Which slot holds an edge, for dedup and for unlinking on overwrite.
///
/// Owned rather than borrowed so it can key a map: registration is then O(1),
/// which matters because a hub with N incoming edges gets N registrations and a
/// linear dedup scan would make building it quadratic.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BacklinkKey {
    /// Holder allocation address. Stable for the allocation's life.
    pub holder: usize,
    /// Field name for a struct slot; `None` for a container, whose backlink
    /// names the container rather than a position.
    pub field: Option<String>,
}

/// One place that holds an edge — a *backlink*. The rack keeps, per node, the
/// set of places pointing at it, so `delete` can find and fix every incoming
/// edge without looking at anything else (analysis.fourth-option, rule 2).
///
/// Three kinds because an edge can be held three ways: a scalar field
/// (`target: Link<T>?`), an element of an edge list (`children: Vec<Link<T>>`),
/// or a value in an index (`by_name: Map<K, Link<T>>`). A node field and a root
/// field are the same kind here — a root edge is just an edge whose holder
/// happens to live outside the rack, which is why root edges need no separate
/// mechanism.
///
/// Weak throughout: recording a backlink must not keep the holder alive.
///
/// A struct slot is named exactly, so overwriting `a.target` unlinks the old
/// target's backlink precisely. A container backlink names the container and no
/// position, because positions shift under insertion and rehashing — so it is
/// one entry per (container, target) pair however many elements match, and it is
/// dropped when a fixup visit finds the container no longer holds that edge.
#[derive(Debug, Clone)]
pub enum Backlink {
    /// A named field of a struct — a node's edge, or a root edge.
    Field(Weak<Mutex<StructData>>, String),
    /// An element of an edge list.
    Element(Weak<Mutex<VecData>>),
    /// A value in an index.
    Entry(Weak<Mutex<MapData>>),
    /// A local whose value is a tuple holding links: the tuple is a value,
    /// not a cell, so the local's own storage is what a delete rewrites.
    Var(Weak<Mutex<Value>>),
}

impl Backlink {
    pub fn key(&self) -> BacklinkKey {
        match self {
            Backlink::Field(w, f) => BacklinkKey {
                holder: w.as_ptr() as usize,
                field: Some(f.clone()),
            },
            Backlink::Element(w) => BacklinkKey { holder: w.as_ptr() as usize, field: None },
            Backlink::Entry(w) => BacklinkKey { holder: w.as_ptr() as usize, field: None },
            Backlink::Var(w) => BacklinkKey { holder: w.as_ptr() as usize, field: None },
        }
    }
}

/// Node identity used to key the backlink index. A link carries the node's
/// `Arc`, so this is available at O(1) wherever a link is.
///
/// Sound as a key because the rack holds a strong reference to every live
/// node: the allocation can't be freed and its address reused while the node is
/// still in the rack, so two live nodes never share a key.
pub fn node_key(node: &Arc<Mutex<StructData>>) -> usize {
    Arc::as_ptr(node) as usize
}

/// Internal rack storage — the arena half of `Rack<T>` + `Link<T>`.
///
/// There are no generation counters, because there is no
/// stale state to detect: `delete` walks every incoming edge and nulls it, so
/// a link is either absent or valid. Slots hold the node's `Arc<Mutex<StructData>>`,
/// and a `Value::Link` holds that same Arc — following a link is a pointer
/// deref with nothing to check.
#[derive(Debug, Clone)]
pub struct RackData {
    pub rack_id: u32,
    /// Live nodes, in insertion order. `None` marks a freed slot.
    pub slots: Vec<Option<Arc<Mutex<StructData>>>>,
    pub free_list: Vec<u32>,
    pub len: usize,
    /// Incoming edges per node: who points at me. This is what makes `delete`
    /// cost O(in-degree) instead of a scan.
    /// Keyed by slot so registration and unlinking are both O(1) — a hub with
    /// N incoming edges takes N registrations, and a linear dedup scan would
    /// make building it quadratic. `IndexMap` rather than `HashMap` so the
    /// fixup visits holders in a deterministic order.
    pub incoming: HashMap<usize, IndexMap<BacklinkKey, Backlink>>,
    /// Slot index per node, so `delete` doesn't scan `slots` to find one.
    pub slot_of: HashMap<usize, u32>,
    /// For a snapshot: the rack it was copied from, and the node it copied each
    /// of its own nodes from. `corresponding` uses these to translate a link the
    /// caller still holds into the equivalent node over here.
    pub origin_id: Option<u32>,
    pub origin: HashMap<usize, Arc<Mutex<StructData>>>,
    /// Bumped by every node that leaves. A `Staged` buffer remembers it, and
    /// one the rack has deleted past can't apply (mem.racks/RK21).
    pub epoch: u64,
}

/// A `Staged<T>` buffer: structural changes recorded now and made by
/// `rack.apply` (mem.racks/RK17). Its links are the nodes themselves, with no
/// backlink recorded, so no delete fixup reaches them.
#[derive(Debug)]
pub struct StagedData {
    pub rack_id: u32,
    pub epoch: u64,
    pub ops: Vec<StagedOp>,
}

#[derive(Debug)]
pub struct StagedOp {
    pub key: u64,
    pub kind: StagedKind,
}

#[derive(Debug)]
pub enum StagedKind {
    Delete(Arc<Mutex<StructData>>),
    Insert(Value),
    Relink { node: Arc<Mutex<StructData>>, to: Arc<Mutex<StructData>>, f: Value },
}

impl RackData {
    pub fn new() -> Self {
        Self {
            rack_id: next_rack_id(),
            slots: Vec::new(),
            free_list: Vec::new(),
            len: 0,
            incoming: HashMap::new(),
            slot_of: HashMap::new(),
            origin_id: None,
            origin: HashMap::new(),
            epoch: 0,
        }
    }

    /// Insert a node, returning its slot index.
    pub fn insert(&mut self, node: Arc<Mutex<StructData>>) -> u32 {
        self.len += 1;
        let key = node_key(&node);
        let idx = if let Some(free_idx) = self.free_list.pop() {
            self.slots[free_idx as usize] = Some(node);
            free_idx
        } else {
            self.slots.push(Some(node));
            (self.slots.len() - 1) as u32
        };
        self.slot_of.insert(key, idx);
        // A reused slot must not inherit the previous occupant's backlinks.
        self.incoming.remove(&key);
        idx
    }

    /// Slot index of a node, or `None` if it isn't in this rack. O(1).
    pub fn index_of(&self, node: &Arc<Mutex<StructData>>) -> Option<usize> {
        self.slot_of.get(&node_key(node)).map(|i| *i as usize)
    }

    /// Record that `holder` points at `target`. Idempotent, and drops entries
    /// whose holder has died.
    ///
    /// Over-approximating is safe: a backlink left behind after its edge was
    /// overwritten costs the fixup one wasted visit, because the fixup re-checks
    /// that the slot really points at the dying node before rewriting it. A
    /// *missing* backlink would be unsound, so registration errs toward
    /// recording.
    pub fn register_backlink(&mut self, target: &Arc<Mutex<StructData>>, holder: Backlink) {
        self.incoming
            .entry(node_key(target))
            .or_default()
            .insert(holder.key(), holder);
    }

    /// Forget that `slot` points at `target` — the old half of an overwrite.
    ///
    /// Exact for a struct field, which names its slot. A container slot names
    /// only the container, so its backlink is dropped when the container stops
    /// holding *any* edge to the target, not when one element changes.
    pub fn unregister_backlink(&mut self, target: &Arc<Mutex<StructData>>, slot: &BacklinkKey) {
        let key = node_key(target);
        if let Some(entry) = self.incoming.get_mut(&key) {
            entry.shift_remove(slot);
            if entry.is_empty() {
                self.incoming.remove(&key);
            }
        }
    }

    /// Take a node's incoming-edge list, for the delete that is about to fix it.
    pub fn take_incoming(&mut self, node: &Arc<Mutex<StructData>>) -> Vec<Backlink> {
        self.incoming
            .remove(&node_key(node))
            .map(|m| m.into_values().collect())
            .unwrap_or_default()
    }

    pub fn live_nodes(&self) -> Vec<Arc<Mutex<StructData>>> {
        self.slots.iter().flatten().cloned().collect()
    }
}

/// Built-in function kinds (global functions without module prefix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinKind {
    Print,
    Println,
    EPrint,   // eprint(...) — same as print, to stderr
    EPrintln, // eprintln(...) — same as println, to stderr
    Panic,
    Format,
    Cancelled,      // cancelled() — cooperative cancellation check
    Todo,
    Unreachable,
    /// The yield handed to a `Sequence<T>` by a `for` loop (type.sequence/SEQ6).
    ///
    /// Not a name any program can write — `register.rs` never binds it — so the
    /// only way to hold one is to be the sequence a `for` loop is driving. The
    /// loop body it runs, and where the body's `break`/`return` go, live on the
    /// interpreter's `yield_stack`.
    SequenceYield,
    Skip,       // skip("reason") — skip rest of test
    ExpectFail, // expect_fail() — invert pass/fail
    Drop,       // drop(ptr) — consume an Owned<T> (mem.owned/OW3); no-op here,
                // the interpreter's values go when the last name to them does
}

/// Type constructor kinds (for static method calls like Vec.new()).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeConstructorKind {
    Vec,
    Map,
    String,
    Char,
    Rack,
    Cell,
    Channel,
    Shared,
    Mutex,
    Atomic,
    Ordering,
    F32,
    F64,
}

impl TypeConstructorKind {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "Vec" => Self::Vec,
            "Map" => Self::Map,
            "string" => Self::String,
            "char" => Self::Char,
            "Rack" => Self::Rack,
            "Cell" => Self::Cell,
            "Channel" => Self::Channel,
            "Shared" => Self::Shared,
            "Mutex" => Self::Mutex,
            "Atomic" => Self::Atomic,
            "Ordering" => Self::Ordering,
            "f32" => Self::F32,
            "f64" => Self::F64,
            _ => return None,
        })
    }

    /// The type's name as the stdlib declares it: `Vec` for `Vec.new`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Vec => "Vec",
            Self::Map => "Map",
            Self::String => "string",
            Self::Char => "char",
            Self::Rack => "Rack",
            Self::Cell => "Cell",
            Self::Channel => "Channel",
            Self::Shared => "Shared",
            Self::Mutex => "Mutex",
            Self::Atomic => "Atomic",
            Self::Ordering => "Ordering",
            Self::F32 => "f32",
            Self::F64 => "f64",
        }
    }
}

impl Value {
    /// What a type's name evaluates to. One answer however the name got into
    /// scope: an import binding `Channel` used to get a plain `Type` while the
    /// unimported spelling got the constructor, so `Channel.buffered(4)` broke
    /// as soon as the program wrote `import async.{Channel}`.
    pub fn for_type_name(name: &str) -> Value {
        match TypeConstructorKind::from_name(name) {
            Some(kind) => Value::TypeConstructor(kind),
            None => Value::Type(name.to_string()),
        }
    }
}

/// Module kinds for stdlib modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleKind {
    Fs,     // fs.read_file, fs.write_file, etc.
    Io,     // io.read_line, io.print, etc.
    Cli,    // cli.Parser, cli.CliError
    Std,    // std.exit (legacy alias for os.exit)
    Time,   // time.Instant, time.Duration, time.sleep
    Random, // random.f64, random.range, Rng, etc.
    Math,   // math.sin, math.PI, etc.
    Os,     // os.env, os.args, os.exit, os.platform, etc.
    Json,   // json.parse, json.stringify, json.encode, etc.
    Path,   // Path.new (type constructor via module)
    Net,    // net.tcp_listen, net.tcp_connect
    Async,  // async.spawn (green task spawner)
    Thread, // thread.Thread, thread.ThreadPool
    Http,    // http.serve, http.get, etc.
    Reflect, // std.reflect — compile-time type introspection
}

impl ModuleKind {
    /// The name this module is imported under, and the stem of its stdlib file.
    pub fn name(self) -> &'static str {
        match self {
            ModuleKind::Fs => "fs",
            ModuleKind::Io => "io",
            ModuleKind::Cli => "cli",
            ModuleKind::Std => "std",
            ModuleKind::Time => "time",
            ModuleKind::Random => "random",
            ModuleKind::Math => "math",
            ModuleKind::Os => "os",
            ModuleKind::Json => "json",
            ModuleKind::Path => "path",
            ModuleKind::Net => "net",
            ModuleKind::Async => "async",
            ModuleKind::Thread => "thread",
            ModuleKind::Http => "http",
            ModuleKind::Reflect => "reflect",
        }
    }

    /// The module a name imports, if it's a stdlib module.
    pub fn from_name(name: &str) -> Option<ModuleKind> {
        ALL_MODULE_KINDS.iter().copied().find(|m| m.name() == name)
    }

    /// Types and enums this module brings into scope.
    ///
    /// Comes from `rask_stdlib::modules`, which reads the module's own `.rk`
    /// file — the same table the resolver uses. The interpreter used to keep
    /// three lists of its own for the three import spellings, and they
    /// disagreed: `http`'s types were reachable only through a glob import.
    pub fn exported_types(self) -> impl Iterator<Item = &'static str> {
        let e = rask_stdlib::modules::exports(self.name());
        e.types
            .iter()
            .map(String::as_str)
            .chain(e.enums.iter().map(|(n, _): &(String, Vec<String>)| n.as_str()))
    }

    /// True when `name` is one of this module's exported types.
    pub fn exports_type(self, name: &str) -> bool {
        rask_stdlib::modules::exports_type(self.name(), name)
    }
}

/// Every module kind. `from_name` walks this, so a new variant is reachable as
/// soon as it has a name.
pub const ALL_MODULE_KINDS: &[ModuleKind] = &[
    ModuleKind::Fs,
    ModuleKind::Io,
    ModuleKind::Cli,
    ModuleKind::Std,
    ModuleKind::Time,
    ModuleKind::Random,
    ModuleKind::Math,
    ModuleKind::Os,
    ModuleKind::Json,
    ModuleKind::Path,
    ModuleKind::Net,
    ModuleKind::Async,
    ModuleKind::Thread,
    ModuleKind::Http,
    ModuleKind::Reflect,
];

impl Value {
    /// The tracker key for a value tracked like a file: a `File`, or a socket
    /// (`tcp_listen`, `accept`, `tcp_connect` register them the same way).
    /// Sockets were missing from every walk over resources, so one captured by
    /// a task stayed owed by the spawner and was reported leaked there.
    pub fn tracked_as_file(&self) -> Option<usize> {
        match self {
            Value::File(rc) => Some(Arc::as_ptr(rc) as *const () as usize),
            Value::TcpListener(rc) => Some(Arc::as_ptr(rc) as *const () as usize),
            Value::TcpConnection(rc) => Some(Arc::as_ptr(rc) as *const () as usize),
            Value::UdpSocket(rc) => Some(Arc::as_ptr(rc) as *const () as usize),
            _ => None,
        }
    }
}

/// A UDP socket, or one that was closed.
#[derive(Debug)]
pub enum UdpHandle {
    Open(std::net::UdpSocket),
    Closed,
}

/// What every spawn form hands back (conc.async/H5).
pub struct HandleInner {
    pub handle: Mutex<Option<std::thread::JoinHandle<Result<Value, String>>>>,
    /// Raised by `cancel()`, read by `cancelled()` and by the waits it ends.
    pub cancel: Arc<CancelToken>,
    /// ctrl.panic/F1: which task this is, for the detached-panic report.
    pub task_id: i64,
}

impl HandleInner {
    pub fn new(
        handle: std::thread::JoinHandle<Result<Value, String>>,
        cancel: Arc<CancelToken>,
    ) -> Arc<Self> {
        Arc::new(HandleInner { handle: Mutex::new(Some(handle)), cancel, task_id: next_task_id() })
    }
}

/// A task's cancel flag, and a condvar a waiting body sleeps on so a cancel
/// wakes it (conc.async/CN3).
#[derive(Default)]
pub struct CancelToken {
    flag: std::sync::atomic::AtomicBool,
    lock: Mutex<()>,
    wake: std::sync::Condvar,
    /// How to wake the body out of a channel or select wait, while it's in one.
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// Registered while a body waits; dropping it deregisters.
pub struct CancelWake<'a>(&'a CancelToken);

impl Drop for CancelWake<'_> {
    fn drop(&mut self) {
        *self.0.waker.lock().unwrap() = None;
    }
}

impl CancelToken {
    pub fn cancel(&self) {
        {
            let _held = self.lock.lock().unwrap();
            self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
            self.wake.notify_all();
        }
        // Read after raising the flag; the body registers before it last reads
        // the flag, so one of the two sees the other.
        let waker = self.waker.lock().unwrap().clone();
        if let Some(w) = waker {
            w();
        }
    }

    /// `wake` runs if a cancel comes while the guard is alive.
    pub fn wake_on_cancel(&self, wake: Arc<dyn Fn() + Send + Sync>) -> CancelWake<'_> {
        *self.waker.lock().unwrap() = Some(wake);
        CancelWake(self)
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Wait up to `d` or until cancelled; true when cancelled.
    pub fn wait(&self, d: std::time::Duration) -> bool {
        let held = self.lock.lock().unwrap();
        let (_held, _) = self.wake
            .wait_timeout_while(held, d, |_| !self.is_cancelled())
            .unwrap();
        self.is_cancelled()
    }
}

std::thread_local! {
    static CURRENT_CANCEL: std::cell::RefCell<Option<Arc<CancelToken>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run a spawned body with `token` as what `cancelled()` reads. A pool worker
/// runs many bodies, so the previous token is put back after.
pub fn with_cancel_flag<R>(token: Arc<CancelToken>, f: impl FnOnce() -> R) -> R {
    let prev = CURRENT_CANCEL.with(|c| c.replace(Some(token)));
    let out = f();
    CURRENT_CANCEL.with(|c| *c.borrow_mut() = prev);
    out
}

/// Whether whatever is running this thread has been asked to stop.
pub fn cancel_requested() -> bool {
    CURRENT_CANCEL.with(|c| c.borrow().as_ref().is_some_and(|t| t.is_cancelled()))
}

/// The running task's token, for a wait a cancel should end. None outside a
/// task, where nothing can cancel the caller.
pub fn current_cancel() -> Option<Arc<CancelToken>> {
    CURRENT_CANCEL.with(|c| c.borrow().clone())
}

/// Task ids, handed out in spawn order like the runtime's `rask_next_task_id`.
pub fn next_task_id() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static NEXT: AtomicI64 = AtomicI64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl fmt::Debug for HandleInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HandleInner")
    }
}

/// A task submitted to a thread pool.
pub struct PoolTask {
    pub work: Box<dyn FnOnce() + Send>,
}

/// Inner state for a thread pool.
pub struct ThreadPoolInner {
    pub sender: Mutex<Option<mpsc::Sender<PoolTask>>>,
    pub workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    pub size: usize,
    /// Jobs spawned and not yet finished, detached ones included.
    pub pending: Mutex<usize>,
    pub idle: std::sync::Condvar,
}

impl ThreadPoolInner {
    pub fn job_started(&self) {
        *self.pending.lock().unwrap() += 1;
    }

    pub fn job_done(&self) {
        let mut n = self.pending.lock().unwrap();
        *n -= 1;
        if *n == 0 {
            self.idle.notify_all();
        }
    }

    /// Wait for every job to finish. A job still running may spawn onto the
    /// pool, so the block is open until this returns.
    pub fn drain(&self) {
        let mut n = self.pending.lock().unwrap();
        while *n > 0 {
            n = self.idle.wait(n).unwrap();
        }
    }
}

impl fmt::Debug for ThreadPoolInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ThreadPoolInner(size={})", self.size)
    }
}

/// The `using Multitasking(workers: n)` scope, and the bound it puts on how
/// many tasks run at once.
///
/// `workers: n` means n *runnable* workers on both backends — a task blocked in
/// `join` isn't running anything, so it doesn't hold a slot, and native grows a
/// replacement thread for the duration. Here the count is a plain semaphore: a
/// task waits for a slot before it starts its body and hands it back at the
/// end, and `join` gives its slot up while it waits.
///
/// This used to start n worker threads reading a channel. Nothing ever sent to
/// that channel — every spawn starts its own thread — so the workers sat idle for the lifetime of every block and
/// `workers: n` bounded nothing at all: `using Multitasking(2)` with two
/// hundred spawns ran two hundred tasks at once here and two natively (#1111).
pub struct MultitaskingRuntime {
    pub workers: usize,
    slots: Mutex<Slots>,
    slot_freed: Condvar,
}

/// A queue, not a count: each taker draws a ticket and runs once its ticket is
/// below `granted`. First come, first served, so a task that steps aside at a
/// safe point goes behind whoever was already waiting instead of racing them
/// for the slot it just gave up — nothing makes a `Mutex` fair.
struct Slots {
    next: u64,
    granted: u64,
}

impl MultitaskingRuntime {
    /// Fallible for the browser playground, which has no threads at all: a
    /// scope that could never run a task refuses to open rather than accepting
    /// a `spawn` it can't honour (#1172).
    pub fn new(workers: usize) -> Result<Self, crate::RuntimeError> {
        if !crate::HAS_THREADS {
            return Err(crate::RuntimeError::Generic(
                "threads not available in browser playground".to_string(),
            ));
        }
        Ok(Self {
            workers,
            slots: Mutex::new(Slots { next: 0, granted: workers.max(1) as u64 }),
            slot_freed: Condvar::new(),
        })
    }

    /// Wait for a slot to run in.
    pub fn take_slot(&self) {
        let mut slots = self.slots.lock().unwrap();
        let ticket = slots.next;
        slots.next += 1;
        while ticket >= slots.granted {
            slots = self.slot_freed.wait(slots).unwrap();
        }
    }

    /// Hand a slot back.
    pub fn give_slot(&self) {
        let mut slots = self.slots.lock().unwrap();
        slots.granted += 1;
        // Every waiter checks its own ticket, so all of them hear it.
        self.slot_freed.notify_all();
    }

    /// Is a task queued behind the running ones?
    pub fn has_waiters(&self) -> bool {
        let slots = self.slots.lock().unwrap();
        slots.next > slots.granted
    }

    /// Wait for every task the block started, which is what block exit means
    /// (conc.async/C4, std.testing/T19): a task that hangs or panics fails the
    /// test that spawned it, under that test's name, rather than surfacing
    /// somewhere later or not at all.
    ///
    /// A detached task's result goes to a reaper thread, and those were joined
    /// once, at process exit — so a task's output arrived after the block had
    /// returned, and inside a `test` block it was lost outright, the runner
    /// having restored the captured output before the task ever wrote (#1093).
    ///
    /// Draining the whole list is right because C1 allows one block per
    /// process: every reaper standing at this point belongs to this block.
    pub fn shutdown(&self) {
        crate::join_detached_reapers();
    }
}

impl fmt::Debug for MultitaskingRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MultitaskingRuntime(workers={})", self.workers)
    }
}

/// Struct instance data behind Arc<Mutex<>> for shared mutation.
/// IndexMap preserves field declaration order (CO3).
#[derive(Debug, Clone)]
pub struct StructData {
    pub name: String,
    pub fields: IndexMap<String, Value>,
    /// Resource tracking ID (Some for @resource types).
    pub resource_id: Option<u64>,
    /// What a generic struct's parameters stand for in this value: `T = i64`
    /// for a `Sq<i64>`. A method called through `any Shape` reads them here,
    /// since the receiver's static type no longer says (#1764).
    pub type_args: GenericFrame,
}

/// A Map key: the value, and what its type's own `hash` said about it.
///
/// The interpreter computes the hash when it builds the key
/// (`Interpreter::map_key`), and finds a key by comparing candidates with the
/// type's own `eq` (`Interpreter::map_index`) — the same two methods `==` and
/// `.hash()` call, so a user's `Version implements Equal` decides what counts
/// as the same key here as it does natively (#1391). The structural equality
/// below is only what `IndexMap` falls back on when it inserts a key the
/// interpreter already knows isn't there.
#[derive(Debug, Clone)]
pub struct MapKey {
    pub value: Value,
    pub hash: u64,
}

impl MapKey {
    /// A string key, for the places that build a map without an interpreter
    /// (JSON decoding). Same hash `string.hash()` answers.
    pub fn string(s: String) -> MapKey {
        let hash = crate::builtins::fnv1a(s.as_bytes());
        MapKey { value: Value::String(Arc::new(Mutex::new(s))), hash }
    }
}

impl PartialEq for MapKey {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && crate::interp::Interpreter::value_eq(&self.value, &other.value)
    }
}

impl Eq for MapKey {}

impl std::hash::Hash for MapKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

/// Map's backing store. Kept insertion-ordered (`IndexMap`, not `HashMap`) so
/// internal users that need a specific order — struct-to-JSON encoding
/// walking fields in declaration order, JSON decoding preserving source order
/// — can just iterate it directly. A real Rask `Map`'s *observable* order
/// (`.keys()`, `.values()`, `.iter()`, `for`, printing, `take_all`) must not
/// be insertion order per determinism/D7 — those call sites go through
/// `map_entries_seeded` instead of iterating this directly.
///
/// json.rs's `value_to_json` reads a Rask Map through `map_entries_seeded`
/// too, so `json.encode` writes entries in the order `for` visits them
/// (#1938). The JSON object it builds keeps that order in a `MapData`.
pub type MapData = IndexMap<MapKey, Value>;

/// Per-process random value mixed into a key's hash to order a Map's
/// observable iteration (determinism/D7: seeded hash order, not insertion
/// order, not attacker-predictable). `RandomState` pulls its keys from OS
/// entropy, so this varies run to run without a hand-rolled seed source.
fn map_order_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    static SEED: LazyLock<u64> = LazyLock::new(|| {
        std::collections::hash_map::RandomState::new().build_hasher().finish()
    });
    *SEED
}

/// Every bit of the result depends on every bit of `x` (splitmix64's
/// finalizer). Sorting by `hash ^ seed` alone kept most of the hashes' own
/// order: a seed only flips the bits where keys first differ, so eight keys
/// came out in about sixteen orders, and five runs agreeing was a coin toss
/// away from happening.
fn scramble(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// A Map's entries in seeded hash order — what every user-observable Map
/// operation (`.keys()`, `.values()`, `.iter()`, `for`, printing, `take_all`)
/// iterates instead of the insertion-ordered backing store. Stable for a
/// given key set within one process, but neither insertion order nor
/// guessable across processes.
pub fn map_entries_seeded(map: &MapData) -> Vec<(Value, Value)> {
    let seed = map_order_seed();
    let mut entries: Vec<(u64, Value, Value)> = map.iter()
        .map(|(k, v)| (scramble(k.hash ^ seed), k.value.clone(), v.clone()))
        .collect();
    entries.sort_by_key(|(order, _, _)| *order);
    entries.into_iter().map(|(_, k, v)| (k, v)).collect()
}

/// A vector's elements plus its capacity bound (`std.collections/CP1-CP3`).
///
/// Derefs to the elements, so everything that just wants the contents reads and
/// writes them directly; only the bounded operations look at `bound`.
#[derive(Debug, Clone, Default)]
pub struct VecData {
    pub items: Vec<Value>,
    /// CP2: the ceiling this vector may not grow past. `None` is unbounded.
    /// `Vec.fixed(0)` is a real bound of zero, so it can't be spelled with 0.
    pub bound: Option<usize>,
    /// Set when the node that owned this vector is deleted: natively the
    /// vector is freed with it, so a loop still walking it stops there
    /// (mem.racks/RK15).
    pub freed: bool,
    /// A fixed-size array `[T; N]`, which is a value: binding, assigning or
    /// passing it makes a copy (`copy_on_bind`), the way a struct is copied.
    /// A `Vec` is a handle and moves instead. Both are this storage, so the
    /// type checker's word for the literal is what sets this.
    pub array: bool,
    /// Loops walking this vector right now. A removal moves each one back so
    /// it still visits every entry present when it gets there (mem.racks/RK15).
    pub cursors: Cursors,
}

/// Where a `for` loop over a vector stands: the next index to visit and the
/// end it stops at, fixed when the loop began so entries added during it are
/// not visited. A vector dropped under the loop detaches it.
#[derive(Debug, Default)]
pub struct VecCursor {
    pub next: usize,
    pub end: usize,
    pub detached: bool,
}

/// The cursors registered on one vector. A copy of the vector's storage is
/// not being walked by anyone, so cloning gives an empty list.
#[derive(Debug, Default)]
pub struct Cursors(pub Vec<Arc<Mutex<VecCursor>>>);

impl Clone for Cursors {
    fn clone(&self) -> Self {
        Cursors(Vec::new())
    }
}

impl VecData {
    /// An element left the vector at `index`: every loop past it steps back,
    /// the way native's `remove_at` moves its registered cursors.
    pub fn removed_at(&self, index: usize) {
        for c in &self.cursors.0 {
            let mut c = c.lock().unwrap();
            if index < c.next {
                c.next -= 1;
            }
            if index < c.end {
                c.end -= 1;
            }
        }
    }

    /// The vector stopped being its owner's: loops still walking it end.
    pub fn detach_cursors(&mut self) {
        for c in self.cursors.0.drain(..) {
            c.lock().unwrap().detached = true;
        }
    }

    pub fn new(items: Vec<Value>) -> Self {
        VecData { items, bound: None, freed: false, array: false, cursors: Cursors::default() }
    }

    pub fn fixed(n: usize) -> Self {
        VecData { items: Vec::with_capacity(n), bound: Some(n), freed: false, array: false, cursors: Cursors::default() }
    }

    /// CP2: at the bound, and so refusing further growth.
    pub fn is_full(&self) -> bool {
        self.bound.is_some_and(|b| self.items.len() >= b)
    }

    /// Room left before the bound, or `None` when unbounded.
    pub fn remaining(&self) -> Option<usize> {
        self.bound.map(|b| b.saturating_sub(self.items.len()))
    }
}

impl From<Vec<Value>> for VecData {
    fn from(items: Vec<Value>) -> Self {
        VecData::new(items)
    }
}

impl std::ops::Deref for VecData {
    type Target = Vec<Value>;
    fn deref(&self) -> &Vec<Value> {
        &self.items
    }
}

impl std::ops::DerefMut for VecData {
    fn deref_mut(&mut self) -> &mut Vec<Value> {
        &mut self.items
    }
}

/// What a closure's type says it returns.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClosureRet {
    /// Returns a `T or E`: a bare value (a `void` body, a bare `return`) is
    /// the success side, as for a function declared that way.
    pub wraps_ok: bool,
    /// Optional layers on the success side; `None` while the type is open.
    pub layers: Option<usize>,
}

/// An enum value's payload, shared between copies of the value and copied
/// only when one of them writes to it.
///
/// It used to be a plain `Vec<Value>`, so every read of a variable holding
/// an enum copied the whole payload, and a recursive enum is one payload
/// inside the next: reading a 4,000-cell `Heap` list copied 4,000 cells, and
/// building one took quadratic time (#2085). Now a copy is a reference count.
///
/// `cells` says whether anything in the payload is storage a binding must
/// copy for itself (a struct, a fixed array, see `Value::copy_on_bind`).
/// Most payloads hold none, and binding one then copies nothing; a payload
/// that holds another enum reads that enum's answer instead of walking it.
#[derive(Debug, Clone)]
pub struct Payload(Arc<PayloadData>);

#[derive(Debug)]
struct PayloadData {
    items: Vec<Value>,
    cells: bool,
}

impl Payload {
    pub fn new(items: Vec<Value>) -> Self {
        let cells = items.iter().any(Value::needs_own_copy);
        Payload(Arc::new(PayloadData { items, cells }))
    }

    /// The payload's values to change. Copies them first when another value
    /// shares them, so the change is this value's alone.
    pub fn make_mut(&mut self) -> &mut Vec<Value> {
        if Arc::get_mut(&mut self.0).is_none() {
            let items = self.0.items.clone();
            self.0 = Arc::new(PayloadData { items, cells: self.0.cells });
        }
        let data = Arc::get_mut(&mut self.0).expect("unshared after the copy");
        // A write can put a struct in; assume it did.
        data.cells = true;
        &mut data.items
    }

    /// The values, owned: taken when nothing else shares them.
    pub fn into_vec(self) -> Vec<Value> {
        match Arc::try_unwrap(self.0) {
            Ok(data) => data.items,
            Err(shared) => shared.items.clone(),
        }
    }

    fn cells(&self) -> bool {
        self.0.cells
    }
}

impl std::ops::Deref for Payload {
    type Target = Vec<Value>;
    fn deref(&self) -> &Vec<Value> {
        &self.0.items
    }
}

impl From<Vec<Value>> for Payload {
    fn from(items: Vec<Value>) -> Self {
        Payload::new(items)
    }
}

impl FromIterator<Value> for Payload {
    fn from_iter<I: IntoIterator<Item = Value>>(iter: I) -> Self {
        Payload::new(iter.into_iter().collect())
    }
}

impl<'a> IntoIterator for &'a Payload {
    type Item = &'a Value;
    type IntoIter = std::slice::Iter<'a, Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.items.iter()
    }
}

impl IntoIterator for Payload {
    type Item = Value;
    type IntoIter = std::vec::IntoIter<Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

/// A runtime value in the interpreter.
#[derive(Debug, Clone)]
pub enum Value {
    /// Unit value
    Unit,
    /// Boolean
    Bool(bool),
    /// Integer stored as i64, tagged with its source width (type.overflow).
    Int(i64, IntKind),
    /// 128-bit signed integer
    Int128(i128),
    /// 128-bit unsigned integer
    Uint128(u128),
    /// Float stored as f64, tagged with its source width. The tag is what
    /// keeps `f32` arithmetic on the f32 grid instead of silently running at
    /// double precision.
    Float(f64, FloatKind),
    /// Character
    Char(char),
    /// String (mutable, like Vec)
    String(Arc<Mutex<String>>),
    /// `bytes`: immutable, so the `Arc` is the refcount and nothing locks
    Bytes(Arc<Vec<u8>>),
    /// Struct instance (shared reference for mutation through self methods)
    Struct(Arc<Mutex<StructData>>),
    /// Enum variant
    Enum {
        name: String,
        variant: String,
        fields: Payload,
        /// Variant index in declaration order (for Comparable ordering).
        variant_index: u32,
        /// Error origin: `"file.rk:42"` — set by `try` at first propagation (ER15).
        origin: Option<Arc<str>>,
        /// What a generic enum's parameters stand for in this value, as
        /// `StructData::type_args` (#1764). `None` for the stdlib's enums.
        type_args: GenericFrame,
    },
    /// Function reference
    Function {
        name: String,
        /// What a generic function's type parameters stand for in the use
        /// that named it (`v.map(keep)`), `None` for a plain one. A call
        /// through the value runs the body under these.
        generics: GenericFrame,
    },
    /// Built-in function
    Builtin(BuiltinKind),
    /// Range value (for iteration). `step` and `rev` carry the ctrl.ranges
    /// adapters: `(0..10).step(2)` sets step, `.rev()` walks the same element
    /// set backwards. A plain range is step 1, not reversed.
    /// Vec (growable array) with interior mutability
    Vec(Arc<Mutex<VecData>>),
    /// Tuple — fixed arity, heterogeneous, immutable (type.tuples).
    ///
    /// A tuple used to be a `Vec` here, which meant nothing downstream could
    /// tell the two apart: `{t:debug}` printed `[1, "x"]` where native prints
    /// `(1, "x")`, and "is this a tuple?" had no answer at all (#1063).
    Tuple(Arc<Vec<Value>>),
    /// Type constructor (for static method calls like Vec.new())
    TypeConstructor(TypeConstructorKind),
    /// Enum variant constructor (e.g., Option.Some before calling with args)
    EnumConstructor {
        enum_name: String,
        variant_name: String,
        field_count: usize,
        variant_index: u32,
    },
    /// Module (fs, io, cli, std, env)
    Module(ModuleKind),
    /// A module's function imported bare (`import time.sleep`). Calling it is
    /// calling `time.sleep(…)`.
    ModuleFunction { module: ModuleKind, function: String },
    /// User package namespace (for cross-package qualified access)
    Package(String),
    /// Open file handle (Option allows close to invalidate)
    File(Arc<Mutex<Option<StdFile>>>),
    /// Closure: params, body, and the storage its captures are bound to.
    ///
    /// Slots, not values. A scope-limited closure borrows the variables it
    /// captures, so it has to reach the same storage the definer writes —
    /// binding names to values made every write through a capture land on a
    /// copy (#1038). An `own` closure gets fresh slots holding deep copies,
    /// which is what capturing by move means.
    Closure {
        params: Vec<String>,
        body: Arc<Expr>,
        captured_env: HashMap<String, crate::env::Slot>,
        /// Captures that are the caller's storage behind a `mutate`
        /// parameter. Shared even by a carrying closure, and still borrowed
        /// inside its body, so a closure built there shares them too (CM3).
        lent: std::collections::HashSet<String>,
        /// The captures it holds copies of rather than the definer's storage
        /// (CM1: it was returned, stored or handed to a `take`). Empty for a
        /// closure that points at all of them. A clone copies these and
        /// points at the rest again (CV2).
        carried: Vec<String>,
        /// Captured a link or a `Local` box, so `spawn` refuses it (#1356).
        task_bound: bool,
        /// The type arguments of the generic body it was built in, for
        /// whatever generic calls and closures its own body makes.
        generics: GenericFrame,
        /// What its type says it returns, so the value its body hands back
        /// is shaped the way a function's declared return shapes it.
        ret: ClosureRet,
    },
    /// Duration (time span in nanoseconds)
    Duration(u64),
    /// Instant (monotonic timestamp)
    Instant(std::time::Instant),
    /// Type value (for accessing static methods like Instant.now())
    Type(String),
    /// A checked type held by reflection metadata, hidden behind a `__` key
    /// so `param.is<T>()` compares types rather than their spellings. Never
    /// reaches user code (ctrl.comptime/CT66).
    ReflectedType(Arc<rask_types::Type>),
    /// Cell<T> (CE1–CE6: single heap-allocated mutable value)
    Cell(Arc<Mutex<Value>>),
    /// Rack (arena of nodes; edges into it are fixed at delete)
    Rack(Arc<Mutex<RackData>>),
    /// Structural changes to a rack, waiting for `rack.apply`.
    Staged(Arc<Mutex<StagedData>>),
    /// Link — one edge to a node. Holds the node pointer directly, so following
    /// it is a deref with no generation check and no rack lookup. `rack_id`
    /// only names the owning rack for structural ops and for delete's fixup.
    Link {
        rack_id: u32,
        node: Arc<Mutex<StructData>>,
    },
    /// From any spawn form (conc.async/H5)
    Handle(Arc<HandleInner>),
    /// Channel sender
    Sender(Arc<crate::chan::SenderEnd>),
    /// Channel receiver
    Receiver(Arc<crate::chan::ReceiverEnd>),
    /// Multitasking runtime (from `using Multitasking { }`)
    MultitaskingRuntime(Arc<MultitaskingRuntime>),
    /// Map (key-value storage with Value keys)
    Map(Arc<Mutex<MapData>>),
    /// `Atomic<T>` — one type for every payload (mem.atomics/GA1).
    ///
    /// A mutex rather than a lock-free word: the interpreter is the reference
    /// for *what the answer is*, and a mutex gives every operation the
    /// sequentially-consistent answer whatever ordering was asked for. It also
    /// holds a payload a machine word can't — a word-sized struct is a legal
    /// payload (GA2) and there is no `AtomicStruct` in Rust to borrow.
    ///
    /// There were three of these — bool, usize, u64 — each with `load` and
    /// `store` and nothing else, which is how `swap` and `fetch_add` came back
    /// "no method on type `Atomic<usize>`".
    Atomic(Arc<Mutex<Value>>),
    /// Shared<T> (RwLock wrapper for concurrent read-heavy access)
    Shared(Arc<RwLock<Value>>),
    /// Mutex<T> (exclusive lock wrapper)
    RaskMutex(Arc<Mutex<Value>>),
    TcpListener(Arc<Mutex<Socket<std::net::TcpListener>>>),
    TcpConnection(Arc<Mutex<Socket<std::net::TcpStream>>>),
    /// UDP socket
    UdpSocket(Arc<Mutex<UdpHandle>>),
    /// SIMD f32x8 (8-wide f32 vector for SIMD operations)
    SimdF32x8([f32; 8]),
    /// Random number generator (xoshiro256++ state)
    Rng(Arc<Mutex<RngState>>),
    /// StringBuilder's growable buffer. Shared so a `mutate self` push is
    /// visible through the caller's binding, matching the native handle.
    StringBuilder(Arc<Mutex<String>>),
    /// Raw pointer (`*T`). Holds the buffer it points into and an element
    /// index rather than an address — see `ptr.rs`.
    RawPtr(crate::ptr::RawPtr),
    /// Nominal type wrapper: `type UserId = u64` — wraps the underlying value
    Nominal {
        type_name: String,
        inner: Box<Value>,
    },
    /// Nominal type constructor: makes a type name callable as `UserId(42)`
    NominalConstructor {
        type_name: String,
    },
}

/// xoshiro256++ PRNG state.
#[derive(Debug, Clone)]
pub struct RngState {
    s: [u64; 4],
}

impl RngState {
    pub fn from_seed(seed: u64) -> Self {
        // SplitMix64 to expand seed into 4 state words.
        //
        // The counter advances by the golden gamma and nothing else; the
        // mixing runs on a copy. That's what makes the state a Weyl sequence
        // with a full 2^64 period. Feeding the mixed value back into `z`
        // instead — which this used to do — turns the counter into a chaotic
        // map with no period guarantee, and gave the interpreter a different
        // stream from the C runtime for the same seed.
        let mut z = seed;
        let mut s = [0u64; 4];
        for slot in &mut s {
            z = z.wrapping_add(0x9e3779b97f4a7c15);
            let mut r = z;
            r = (r ^ (r >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            r = (r ^ (r >> 27)).wrapping_mul(0x94d049bb133111eb);
            *slot = r ^ (r >> 31);
        }
        Self { s }
    }

    pub fn from_system() -> Self {
        Self::from_seed(crate::seed_entropy())
    }

    pub fn next_u64(&mut self) -> u64 {
        let result = (self.s[0].wrapping_add(self.s[3]))
            .rotate_left(23)
            .wrapping_add(self.s[0]);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }

    pub fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / ((1u64 << 24) as f32)
    }

    pub fn next_bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    pub fn range_i64(&mut self, lo: i64, hi: i64) -> i64 {
        if lo >= hi { return lo; }
        let range = (hi - lo) as u64;
        lo + (self.next_u64() % range) as i64
    }
}

/// A socket as the interpreter holds it. The raw `listen`/`connect`/`accept`
/// seams in stdlib/net.rk answer a handle the Rask body then inspects: native's
/// -1 is `Failed` (errno says why) and -2 is `Unresolved`. Closing leaves
/// `Failed` too.
#[derive(Debug)]
pub enum Socket<T> {
    Open(T),
    Failed,
    Unresolved,
}

impl<T> Socket<T> {
    pub fn is_open(&self) -> bool {
        matches!(self, Socket::Open(_))
    }

    pub fn as_ref(&self) -> Option<&T> {
        match self {
            Socket::Open(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_mut(&mut self) -> Option<&mut T> {
        match self {
            Socket::Open(s) => Some(s),
            _ => None,
        }
    }

    /// The socket, leaving `Failed` behind.
    pub fn take(&mut self) -> Option<T> {
        match std::mem::replace(self, Socket::Failed) {
            Socket::Open(s) => Some(s),
            _ => None,
        }
    }
}

impl Value {
    /// The success side of a `T or E`.
    pub fn ok(value: Value) -> Value {
        Self::wrapper("Result", "Ok", vec![value])
    }

    /// The error side of a `T or E`.
    pub fn err(error: Value) -> Value {
        Self::wrapper("Result", "Err", vec![error])
    }

    /// A present `T?`.
    pub fn some(value: Value) -> Value {
        Self::wrapper("Option", "Some", vec![value])
    }

    /// An absent `T?`.
    pub fn none() -> Value {
        Self::wrapper("Option", "None", vec![])
    }

    fn wrapper(name: &str, variant: &str, fields: Vec<Value>) -> Value {
        Self::stdlib_enum(name, variant, fields)
    }

    /// What `compare` answers.
    pub fn ordering(ord: std::cmp::Ordering) -> Value {
        let variant = match ord {
            std::cmp::Ordering::Less => "Less",
            std::cmp::Ordering::Equal => "Equal",
            std::cmp::Ordering::Greater => "Greater",
        };
        Self::stdlib_enum("Ordering", variant, vec![])
    }

    /// A value of an enum the stdlib declares, tagged by that declaration.
    /// Naming a variant the stdlib doesn't declare is an interpreter bug.
    pub fn stdlib_enum(enum_name: &str, variant: &str, fields: Vec<Value>) -> Value {
        let tag = rask_stdlib::modules::variant_tag(enum_name, variant)
            .unwrap_or_else(|| panic!("the stdlib declares no `{enum_name}.{variant}`"));
        Value::Enum {
            name: enum_name.to_string(),
            variant: variant.to_string(),
            fields: fields.into(),
            variant_index: tag,
            origin: None,
            type_args: None,
        }
    }

    /// An unbounded vector holding `items`.
    pub fn vec(items: Vec<Value>) -> Value {
        Value::Vec(Arc::new(Mutex::new(VecData::new(items))))
    }

    /// A fixed-size array `[T; N]`: the same storage as a `Vec`, but a value
    /// that is copied wherever it changes owner.
    pub fn array(items: Vec<Value>) -> Value {
        let mut data = VecData::new(items);
        data.array = true;
        Value::Vec(Arc::new(Mutex::new(data)))
    }

    /// A tuple of these elements.
    pub fn tuple(items: Vec<Value>) -> Value {
        Value::Tuple(Arc::new(items))
    }

    /// The elements of a tuple, or of a `Vec` standing in for one.
    ///
    /// Tuples were `Vec` values everywhere until #1063, and a few producers
    /// outside the interpreter still hand one over — a two-element `Vec` in
    /// tuple position reads as a pair rather than failing.
    pub fn as_tuple_elements(&self) -> Option<Vec<Value>> {
        match self {
            Value::Tuple(items) => Some((**items).clone()),
            Value::Vec(v) => Some(v.lock().unwrap().items.clone()),
            _ => None,
        }
    }

    /// CP3: a vector bounded at `n`, pre-allocated.
    pub fn vec_fixed(n: usize) -> Value {
        Value::Vec(Arc::new(Mutex::new(VecData::fixed(n))))
    }

    /// Integer of unknown source width (lengths, indices, internal results).
    /// Unchecked for overflow — use `Value::Int(n, kind)` when the width is
    /// known (from a literal, cast, or typed context).
    pub fn int(n: i64) -> Self {
        Value::Int(n, IntKind::Untyped)
    }

    /// Create a new struct value wrapped in Arc<Mutex<>>.
    pub fn new_struct(name: String, fields: IndexMap<String, Value>, resource_id: Option<u64>) -> Self {
        Value::Struct(Arc::new(Mutex::new(StructData { name, fields, resource_id, type_args: None })))
    }

    /// A struct value of a generic type, with what its parameters stand for.
    pub fn new_generic_struct(
        name: String,
        fields: IndexMap<String, Value>,
        resource_id: Option<u64>,
        type_args: GenericFrame,
    ) -> Self {
        Value::Struct(Arc::new(Mutex::new(StructData { name, fields, resource_id, type_args })))
    }

    /// Create an enum value with an explicit variant index for ordering.
    pub fn enum_with_index(name: String, variant: String, fields: Vec<Value>, variant_index: u32) -> Self {
        Value::Enum { name, variant, fields: fields.into(), variant_index, origin: None, type_args: None }
    }

    /// Get the type name for error messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Unit => "void",
            Value::Bool(_) => "bool",
            Value::Int(_, _) => "i64",
            Value::Int128(_) => "i128",
            Value::Uint128(_) => "u128",
            Value::Float(_, _) => "f64",
            Value::Char(_) => "char",
            Value::String(_) => "string",
            Value::Bytes(_) => "bytes",
            Value::Struct(_) => "struct",
            Value::Enum { .. } => "enum",
            Value::Function { .. } => "func",
            Value::Builtin(_) => "builtin",
            Value::Vec(_) => "Vec",
            Value::Tuple(_) => "tuple",
            Value::TypeConstructor(_) => "type",
            Value::EnumConstructor { .. } => "enum constructor",
            Value::Module(_) => "module",
            Value::ModuleFunction { .. } => "func",
            Value::Package(_) => "package",
            Value::File(_) => "File",
            Value::Closure { .. } => "closure",
            Value::Duration(_) => "Duration",
            Value::Instant(_) => "Instant",
            Value::Type(_) | Value::ReflectedType(_) => "type",
            Value::Cell(_) => "Cell",
            Value::Rack(_) => "Rack",
            Value::Staged(_) => "Staged",
            Value::Link { .. } => "Link",
            Value::Handle(_) => "Handle",
            Value::MultitaskingRuntime(_) => "MultitaskingRuntime",
            Value::Sender(_) => "Sender",
            Value::Receiver(_) => "Receiver",
            Value::Map(_) => "Map",
            Value::Atomic(_) => "Atomic",
            Value::Shared(_) => "Shared",
            Value::RaskMutex(_) => "Mutex",
            Value::TcpListener(_) => "TcpListener",
            Value::TcpConnection(_) => "TcpConnection",
            Value::UdpSocket(_) => "UdpSocket",
            Value::SimdF32x8(_) => "f32x8",
            Value::Rng(_) => "Random",
            Value::StringBuilder(_) => "StringBuilder",
            Value::RawPtr(_) => "raw pointer",
            Value::Nominal { .. } => "nominal",
            Value::NominalConstructor { .. } => "nominal constructor",
        }
    }

    /// Copy a value into a new owner, giving value-type aggregates independent
    /// storage (mem value semantics VS1). A ≤16-byte struct is Copy; binding or
    /// storing it must copy, so mutating the copy can't alias the source.
    ///
    /// Structs, enums, and nominals are copied structurally — their value-type
    /// fields recurse, so nested aggregates are independent too. Reference/box
    /// types (Vec, Map, String, Cell, Shared, Mutex, Rack, links) keep sharing
    /// their storage: they're move-only, so the source is already dead, and boxes
    /// alias by design. Resource-tracked structs (@resource) are move-only linear
    /// values — never duplicate their storage.
    pub fn copy_on_bind(&self) -> Value {
        match self {
            Value::Struct(s) => {
                let guard = s.lock().unwrap();
                if guard.resource_id.is_some() {
                    // Linear resource: moved, not copied. Keep the shared cell.
                    return Value::Struct(Arc::clone(s));
                }
                let fields: IndexMap<String, Value> = guard.fields.iter()
                    .map(|(k, v)| (k.clone(), v.copy_on_bind()))
                    .collect();
                Value::new_generic_struct(guard.name.clone(), fields, guard.resource_id, guard.type_args.clone())
            }
            // Nothing in the payload to copy: share it (#2085).
            Value::Enum { fields, .. } if !fields.cells() => self.clone(),
            Value::Enum { name, variant, fields, variant_index, origin, type_args } => Value::Enum {
                name: name.clone(),
                variant: variant.clone(),
                fields: fields.iter().map(|f| f.copy_on_bind()).collect(),
                variant_index: *variant_index,
                origin: origin.clone(),
                type_args: type_args.clone(),
            },
            Value::Nominal { type_name, inner } => Value::Nominal {
                type_name: type_name.clone(),
                inner: Box::new(inner.copy_on_bind()),
            },
            // A tuple's elements are owned the way a struct's fields are.
            Value::Tuple(items) => Value::tuple(items.iter().map(|v| v.copy_on_bind()).collect()),
            // A fixed-size array is a value: the new owner gets its own
            // elements, so `mut b = a; b[0] = 9` leaves `a` alone. A `Vec`
            // is not copied; it is a handle that moves.
            Value::Vec(v) => {
                let guard = v.lock().unwrap();
                if !guard.array {
                    return self.clone();
                }
                let mut copy = VecData::new(guard.items.iter().map(Value::copy_on_bind).collect());
                copy.array = true;
                Value::Vec(Arc::new(Mutex::new(copy)))
            }
            // Reference/box types share; scalars are cheap clones.
            other => other.clone(),
        }
    }

    /// Does `copy_on_bind` give this value storage of its own, rather than
    /// share it? Asked of a payload's values once, when the payload is made.
    fn needs_own_copy(&self) -> bool {
        match self {
            Value::Struct(s) => s.lock().unwrap().resource_id.is_none(),
            Value::Enum { fields, .. } => fields.cells(),
            Value::Nominal { inner, .. } => inner.needs_own_copy(),
            Value::Tuple(items) => items.iter().any(Value::needs_own_copy),
            Value::Vec(v) => v.lock().unwrap().array,
            _ => false,
        }
    }

    /// Whether dropping this value can drop other values: what `Drop` checks
    /// before it looks at the stack.
    fn holds_values(&self) -> bool {
        match self {
            Value::Enum { fields, .. } => !fields.is_empty(),
            Value::Vec(_) | Value::Map(_) | Value::Tuple(_) | Value::Struct(_)
            | Value::Cell(_) | Value::Atomic(_) | Value::Shared(_) | Value::RaskMutex(_)
            | Value::Closure { .. } | Value::Nominal { .. } | Value::Link { .. }
            | Value::Rack(_) => true,
            _ => false,
        }
    }

    /// Deep clone a value — creates independent copies of reference-counted internals.
    pub fn deep_clone(&self) -> Value {
        crate::with_stack_room(|| self.deep_clone_here())
    }

    fn deep_clone_here(&self) -> Value {
        match self {
            Value::String(s) => Value::String(Arc::new(Mutex::new(s.lock().unwrap().clone()))),
            Value::Vec(v) => {
                let guard = v.lock().unwrap();
                let deep: Vec<Value> = guard.iter().map(Value::deep_clone).collect();
                if guard.array { Value::array(deep) } else { Value::vec(deep) }
            }
            Value::Tuple(items) => Value::tuple(items.iter().map(Value::deep_clone).collect()),
            Value::Struct(s) => {
                let guard = s.lock().unwrap();
                let deep_fields: IndexMap<String, Value> = guard.fields.iter()
                    .map(|(k, v)| (k.clone(), v.deep_clone()))
                    .collect();
                Value::new_generic_struct(guard.name.clone(), deep_fields, guard.resource_id, guard.type_args.clone())
            }
            Value::Enum { name, variant, fields, variant_index, origin, type_args } => {
                Value::Enum {
                    name: name.clone(),
                    variant: variant.clone(),
                    fields: fields.iter().map(Value::deep_clone).collect(),
                    variant_index: *variant_index,
                    origin: origin.clone(),
                    type_args: type_args.clone(),
                }
            }
            Value::Cell(c) => {
                let inner = c.lock().unwrap().deep_clone();
                Value::Cell(Arc::new(Mutex::new(inner)))
            }
            Value::Closure { params, body, captured_env, lent, carried, task_bound, generics, ret } => {
                // CV2: a carried capture is copied, so writes one closure
                // makes to its state don't show in the other. A pointed-at
                // capture is the definer's storage, and the clone points at
                // it again. A carried closure inside the environment is
                // cloned the same way (CV3).
                let env: HashMap<String, crate::env::Slot> = captured_env.iter()
                    .map(|(k, v)| {
                        let slot = if carried.contains(k) && !lent.contains(k) {
                            crate::env::captured_slot(v.get().unwrap_or(Value::Unit).deep_clone())
                        } else {
                            v.clone()
                        };
                        (k.clone(), slot)
                    })
                    .collect();
                Value::Closure {
                    params: params.clone(),
                    body: body.clone(),
                    captured_env: env,
                    lent: lent.clone(),
                    carried: carried.clone(),
                    task_bound: *task_bound,
                    generics: generics.clone(),
                    ret: *ret,
                }
            }
            Value::Map(m) => {
                let map = m.lock().unwrap();
                let deep: MapData = map.iter()
                    .map(|(k, v)| (MapKey { value: k.value.deep_clone(), hash: k.hash }, v.deep_clone()))
                    .collect();
                Value::Map(Arc::new(Mutex::new(deep)))
            }
            Value::RaskMutex(m) => {
                let inner = m.lock().unwrap();
                Value::RaskMutex(Arc::new(std::sync::Mutex::new(inner.deep_clone())))
            }
            // Value types — regular clone is sufficient
            other => other.clone(),
        }
    }


    /// Extract u64 from Value::Int (for Duration constructors).
    pub fn as_int(&self) -> Result<i64, String> {
        match self {
            Value::Int(n, _) => Ok(*n),
            _ => Err(format!("Expected integer, found {}", self.type_name())),
        }
    }

    pub fn as_u64(&self) -> Result<u64, String> {
        match self {
            Value::Int(n, _) if *n >= 0 => Ok(*n as u64),
            // A `u64` past i64's range is held as its bit pattern.
            Value::Int(n, IntKind::U64) => Ok(*n as u64),
            Value::Int(n, _) => Err(format!("Cannot convert negative integer {} to u64", n)),
            _ => Err(format!("Expected integer, found {}", self.type_name())),
        }
    }

    /// Extract f64 from Value::Float (for Duration.seconds_f64).
    pub fn as_f64(&self) -> Result<f64, String> {
        match self {
            Value::Float(f, _) => Ok(*f),
            Value::Int(n, _) => Ok(*n as f64),
            _ => Err(format!("Expected float, found {}", self.type_name())),
        }
    }

    /// Get the resource ID if this value is a tracked resource.
    pub fn resource_id(&self) -> Option<u64> {
        match self {
            Value::Struct(s) => s.lock().unwrap().resource_id,
            _ => None,
        }
    }

    /// Extract Duration nanos from Value::Duration.
    pub fn as_duration(&self) -> Result<u64, String> {
        match self {
            Value::Duration(nanos) => Ok(*nanos),
            _ => Err(format!("Expected Duration, found {}", self.type_name())),
        }
    }

    /// Extract Instant from Value::Instant.
    pub fn as_instant(&self) -> Result<std::time::Instant, String> {
        match self {
            Value::Instant(instant) => Ok(*instant),
            _ => Err(format!("Expected Instant, found {}", self.type_name())),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A value can nest deeper than one stack holds (#2084).
        if crate::stack_nearly_exhausted() {
            let text = crate::grow_interp_stack(|| self.to_string());
            return f.write_str(&text);
        }
        match self {
            Value::Unit => write!(f, "()"),
            Value::Bool(b) => write!(f, "{}", b),
            // An unsigned value holds its bit pattern in the i64, so the top
            // half of u64 prints as a negative number unless the width says
            // otherwise (#517).
            Value::Int(n, k) if k.is_unsigned() => write!(f, "{}", *n as u64),
            Value::Int(n, _) => write!(f, "{}", n),
            Value::Int128(n) => write!(f, "{}", n),
            Value::Uint128(n) => write!(f, "{}", n),
            // An f32 prints at f32 width. Widening it to f64 first spells the
            // same number as 0.01666666567325592 instead of 0.016666666.
            Value::Float(n, k) => write!(f, "{}", k.format(*n)),
            Value::Char(c) => write!(f, "{}", c),
            Value::String(s) => write!(f, "{}", s.lock().unwrap()),
            // Not Displayable (std.bytes/BY6); this is only reached by
            // internal rendering, which gets the literal form.
            Value::Bytes(b) => write!(f, "{}", rask_ast::token::bytes_literal(b)),
            Value::Struct(s) => {
                let guard = s.lock().unwrap();
                write!(f, "{}(", guard.name)?;
                for (i, (k, v)) in guard.fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}: {}", k, v)?;
                }
                write!(f, ")")
            }
            Value::Enum { name, variant, fields, .. } => {
                write!(f, "{}.{}", name, variant)?;
                if !fields.is_empty() {
                    write!(f, "(")?;
                    for (i, v) in fields.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{}", v)?;
                    }
                    write!(f, ")")?;
                }
                Ok(())
            }
            Value::Function { name, .. } => write!(f, "<func {}>", name),
            Value::Builtin(kind) => write!(f, "<builtin {:?}>", kind),
            Value::Vec(v) => {
                let vec = v.lock().unwrap();
                write!(f, "[")?;
                for (i, item) in vec.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", item)?;
                }
                write!(f, "]")
            }
            Value::Tuple(items) => {
                write!(f, "(")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", item)?;
                }
                write!(f, ")")
            }
            Value::TypeConstructor(kind) => {
                let base_name = match kind {
                    TypeConstructorKind::Vec => "Vec",
                    TypeConstructorKind::Map => "Map",
                    TypeConstructorKind::String => "string",
                    TypeConstructorKind::Char => "char",
                    TypeConstructorKind::Rack => "Rack",
                    TypeConstructorKind::Cell => "Cell",
                    TypeConstructorKind::Channel => "Channel",
                    TypeConstructorKind::Shared => "Shared",
                    TypeConstructorKind::Mutex => "Mutex",
                    TypeConstructorKind::Atomic => "Atomic",
                    TypeConstructorKind::Ordering => "Ordering",
                    TypeConstructorKind::F32 => "f32",
                    TypeConstructorKind::F64 => "f64",
                };
                write!(f, "{}", base_name)
            },
            Value::EnumConstructor {
                enum_name,
                variant_name,
                ..
            } => {
                write!(f, "{}.{}", enum_name, variant_name)
            }
            Value::Module(kind) => write!(f, "<module {}>", kind.name()),
            Value::ModuleFunction { module, function } => write!(f, "<func {}.{}>", module.name(), function),
            Value::Package(name) => write!(f, "<package {}>", name),
            Value::File(file) => {
                if file.lock().unwrap().is_some() {
                    write!(f, "<file>")
                } else {
                    write!(f, "<closed file>")
                }
            }
            Value::Closure { params, .. } => {
                write!(f, "<closure |{}|>", params.join(", "))
            }
            Value::Duration(nanos) => {
                if *nanos >= 1_000_000_000 {
                    write!(f, "{}s", *nanos / 1_000_000_000)
                } else if *nanos >= 1_000_000 {
                    write!(f, "{}ms", *nanos / 1_000_000)
                } else if *nanos >= 1_000 {
                    write!(f, "{}μs", *nanos / 1_000)
                } else {
                    write!(f, "{}ns", *nanos)
                }
            }
            Value::Instant(_) => write!(f, "<Instant>"),
            Value::Type(name) => write!(f, "<type {}>", name),
            Value::ReflectedType(ty) => write!(f, "<type {}>", ty),
            Value::Cell(c) => {
                let inner = c.lock().unwrap();
                write!(f, "Cell({})", inner)
            }
            Value::Rack(s) => {
                let rack = s.lock().unwrap();
                write!(f, "<Rack len={}>", rack.len)
            }
            Value::Staged(s) => write!(f, "<Staged len={}>", s.lock().unwrap().ops.len()),
            // Print the node, not the address — a link is the node, as far as
            // reading it goes.
            Value::Link { node, .. } => {
                let guard = node.lock().unwrap();
                write!(f, "{}", Value::Struct(Arc::new(Mutex::new(guard.clone()))))
            }
            Value::Handle(_) => write!(f, "<Handle>"),
            Value::MultitaskingRuntime(r) => write!(f, "<Multitasking runtime workers={}>", r.workers),
            Value::Sender(_) => write!(f, "<Sender>"),
            Value::Receiver(_) => write!(f, "<Receiver>"),
            Value::Map(m) => {
                let entries = map_entries_seeded(&m.lock().unwrap());
                write!(f, "Map {{ ")?;
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}: {}", k, v)?;
                }
                write!(f, " }}")
            }
            Value::Shared(s) => {
                let inner = s.read().unwrap();
                write!(f, "Shared({})", inner)
            }
            Value::RaskMutex(m) => {
                let inner = m.lock().unwrap();
                write!(f, "Mutex({})", inner)
            }
            Value::Atomic(a) => {
                let inner = a.lock().unwrap();
                write!(f, "Atomic({})", inner)
            }
            Value::TcpListener(l) => {
                if l.lock().unwrap().is_open() {
                    write!(f, "<TcpListener>")
                } else {
                    write!(f, "<closed TcpListener>")
                }
            }
            Value::TcpConnection(c) => {
                if c.lock().unwrap().is_open() {
                    write!(f, "<TcpConnection>")
                } else {
                    write!(f, "<closed TcpConnection>")
                }
            }
            Value::UdpSocket(u) => match &*u.lock().unwrap() {
                UdpHandle::Open(_) => write!(f, "<UdpSocket>"),
                _ => write!(f, "<closed UdpSocket>"),
            },
            Value::SimdF32x8(v) => {
                write!(f, "f32x8(")?;
                for (i, x) in v.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "{}", x)?;
                }
                write!(f, ")")
            }
            Value::Rng(_) => write!(f, "<Random>"),
            Value::StringBuilder(_) => write!(f, "<StringBuilder>"),
            // Native prints a pointer as its address in decimal. The number
            // differs between runs there too, so nothing can depend on it —
            // what matters is that it reads as an address and not as `0`.
            Value::RawPtr(p) => write!(f, "{}", p.addr()),
            // A nominal newtype's inherited interfaces delegate to the value it
            // wraps (type.aliases/T12), so rendering one shows the value. The
            // wrapper form printed `Id(42)` where native — which carries no
            // wrapper at runtime — printed `42`.
            Value::Nominal { inner, .. } => write!(f, "{}", inner),
            Value::NominalConstructor { type_name } => write!(f, "<type {}>", type_name),
        }
    }
}

/// How many values a range yields (ctrl.ranges R1/R2/R4, SP1–SP4).
///
/// One formula for every combination of direction, step, and inclusivity:
/// truncating division of the span by the step, rounded up when the span
/// doesn't divide evenly, and floored at zero. A step pointing the wrong way
/// makes the quotient negative, which is exactly the empty range the spec asks
/// for — `(0..10).step(-1)` yields nothing rather than looping forever.
///
/// Codegen builds the same expression in MIR, so the two backends agree by
/// construction rather than by two hand-written loops happening to match.
pub fn range_count(start: i64, end: i64, inclusive: bool, step: i64) -> i64 {
    if step == 0 {
        return 0;
    }
    let diff = end.wrapping_sub(start);
    let q = diff / step;
    let n = if inclusive {
        q + 1
    } else if q * step != diff {
        q + 1
    } else {
        q
    };
    n.max(0)
}

/// Rust drops what a value holds by recursing into it, a host frame or more per
/// level, so dropping a list built by a loop a million deep ran off the stack
/// and aborted the interpreter (#2084). When the stack is nearly spent, the rest
/// of the drop continues on a fresh segment.
impl Drop for Value {
    fn drop(&mut self) {
        if self.holds_values() && crate::stack_nearly_exhausted() {
            let rest = std::mem::replace(self, Value::Unit);
            crate::grow_interp_stack(move || drop(rest));
        }
    }
}

/// The float total order (`type.operators/ORD3`): `-0.0` below `0.0`, and
/// every NaN, whatever its sign, equal to every other and above `+inf`.
/// Rust's `total_cmp` is IEEE totalOrder, which puts a negative NaN first;
/// x86 makes `0.0 / 0.0` negative and ARM positive, so every NaN is made the
/// positive one before comparing (#2197).
pub(crate) fn float_total_cmp(a: f64, b: f64) -> std::cmp::Ordering {
    let canon = |x: f64| if x.is_nan() { f64::from_bits(0x7ff8_0000_0000_0000) } else { x };
    canon(a).total_cmp(&canon(b))
}
