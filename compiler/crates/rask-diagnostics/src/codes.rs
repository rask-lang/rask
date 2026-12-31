// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Error code registry.
//!
//! Maps error codes (E0001, E0308, etc.) to titles, categories, and explanations.
//! Used by `rask explain <code>` and for error display.

use std::collections::HashMap;

/// Registry of all known error codes.
pub struct ErrorCodeRegistry {
    codes: HashMap<&'static str, ErrorCodeInfo>,
}

/// Information about a single error code.
pub struct ErrorCodeInfo {
    pub code: &'static str,
    pub title: &'static str,
    pub category: ErrorCategory,
    pub description: &'static str,
    pub example: &'static str,
}

/// Error category for grouping.
#[derive(Debug, Clone, Copy)]
pub enum ErrorCategory {
    Syntax,
    Resolution,
    Type,
    Interface,
    Ownership,
    /// The `R00xx` namespace: something that went wrong while the program ran,
    /// not while it was compiled. A reader looking one up off a panic has the
    /// same question as one reading a compile error off a build (#992).
    Runtime,
}

impl std::fmt::Display for ErrorCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ErrorCategory::Syntax => write!(f, "Syntax"),
            ErrorCategory::Resolution => write!(f, "Resolution"),
            ErrorCategory::Runtime => write!(f, "Runtime"),
            ErrorCategory::Type => write!(f, "Type"),
            ErrorCategory::Interface => write!(f, "Interface"),
            ErrorCategory::Ownership => write!(f, "Ownership"),
        }
    }
}

macro_rules! register_codes {
    ($($code:literal => ($title:literal, $cat:expr, $desc:literal, $example:literal)),* $(,)?) => {{
        let mut map = HashMap::new();
        $(
            map.insert($code, ErrorCodeInfo {
                code: $code,
                title: $title,
                category: $cat,
                description: $desc,
                example: $example,
            });
        )*
        map
    }};
}

impl Default for ErrorCodeRegistry {
    fn default() -> Self {
        use ErrorCategory::*;

        Self {
            codes: register_codes! {
                // Lexer errors (E00xx)
                "E0001" => ("unexpected character", Syntax,
                    "The lexer encountered a character that isn't valid in Rask source code. This usually means a stray special character or encoding issue.",
                    "// Error: unexpected '@' (outside attribute position)\nlet x = @value"),
                "E0002" => ("unterminated string literal", Syntax,
                    "A string was opened but never closed. A plain or interpolated string, an `r\"` raw string and an `x\"` bytes literal end at the next unescaped `\"` on the same line; reaching the end of the line first is this error. The forms that span lines run to the end of the file instead: a `\"\"\"` string ends at the next `\"\"\"`, and `r#\"` at `\"#`.",
                    "// Error: string never closed\nlet msg = \"hello world"),
                "E0003" => ("invalid escape sequence", Syntax,
                    "A backslash in a string was followed by a character that isn't a recognized escape. Valid escapes: \\n, \\t, \\r, \\\\, \\\", \\0.",
                    "// Error: \\q is not a valid escape\nlet s = \"path\\qname\""),
                "E0004" => ("invalid number format", Syntax,
                    "A numeric literal has an invalid format — perhaps a suffix typo, multiple dots, or an invalid digit for the base.",
                    "// Error: invalid suffix\nlet x = 42i3  // did you mean i32?"),

                "E0005" => ("invalid bytes literal", Syntax,
                    "A bytes literal `x\"…\"` holds pairs of hex digits, in either case, with spaces or newlines allowed between pairs. Anything else inside the quotes, or a digit left without a partner, is an error at that character.",
                    "// Error: odd number of digits\nconst MAGIC: bytes = x\"89 50 4E 4\""),

                "E0006" => ("unterminated block comment", Syntax,
                    "A `/*` comment never reached its `*/`, so the rest of the file was read as comment. Block comments nest: each `/*` inside one needs its own `*/`.",
                    "// Error: the inner /* opens a second level\n/* outer /* inner */\nfunc main() { }"),

                // Parser errors (E01xx)
                "E0100" => ("unexpected token", Syntax,
                    "The parser encountered a token that doesn't make sense in the current context. Check for missing operators, mismatched brackets, or Rust syntax habits.",
                    "// Error: unexpected '::'\nlet x = Option::Some(1)  // use Option.Some(1)"),

                // Resolver errors (E02xx)
                "E0200" => ("undefined symbol", Resolution,
                    "A name was used that hasn't been defined in the current scope. Check spelling, imports, and that the definition appears before use.",
                    "func main() {\n    println(value)  // error: 'value' not defined\n}"),
                "E0201" => ("duplicate definition", Resolution,
                    "Two items share the same name in the same scope. Rename one of them.",
                    "func add(a: i32) -> i32 { return a }\nfunc add(a: i32) -> i32 { return a }  // error: duplicate"),
                "E0229" => ("two entry points", Resolution,
                    "A program starts in one place: `main`, or the one function marked `@entry`. Having both, or two `@entry` functions, leaves the start ambiguous.",
                    "func main() {}\n@entry\nfunc start() {}  // error: two entry points"),
                "E0230" => ("dependency uses a capability it isn't allowed", Resolution,
                    "A dependency that reaches the network, the file system, other processes or foreign code says so by what it imports and declares, and the package that depends on it has to agree: the capability goes in `allow` on the dependency's entry in rask.toml (struct.build/PM3). The check is on the package graph, so `rask run`, `--interp`, `rask test` and `rask check` all refuse the same build.",
                    "# rask.toml\n[dependencies]\nlibpkg = { path = \"../libpkg\" }                    # error: libpkg declares an extern\nlibpkg = { path = \"../libpkg\", allow = [\"ffi\"] }  # fix"),
                "E0232" => ("a name two imports offer", Resolution,
                    "Two imports may offer different items under one name, whether each is a glob or names the item; that's fine until the name is used. A use has to mean one of them, so it's refused. Call it through its module, drop one of the imports, or alias a named one. A name the package declares itself wins over every glob.",
                    "import liba.*\nimport libb.who\nwho()             // error: `who` from liba or libb?\nimport liba\nliba.who()        // fix"),
                "E0204" => ("break outside of loop", Resolution,
                    "`break` (or `deliver`) can only appear inside a loop body (while, for, loop). It cannot be used in functions or top-level code.",
                    "func main() {\n    break  // error: not in a loop\n}"),
                "E0205" => ("continue outside of loop", Resolution,
                    "`continue` can only appear inside a loop body. It skips to the next iteration.",
                    "func main() {\n    continue  // error: not in a loop\n}"),
                "E0206" => ("return outside of function", Resolution,
                    "`return` can only appear inside a function body. It cannot be used at the top level.",
                    "return 42  // error: not in a function"),
                "E0207" => ("unknown package", Resolution,
                    "An import references a package that can't be found. Check the package name and that it's listed as a dependency.",
                    "import unknown_pkg  // error: package not found"),
                "E0233" => ("a dependency imports a package it doesn't declare", Resolution,
                    "Inside a dependency, `import` reaches the dependency's own sub-packages and the dependencies its own rask.toml lists (struct.build/D3b). A package the program also depends on is no exception: whether a library builds must not depend on what the program using it depends on. Add the package to the dependency's own `[dependencies]`.",
                    "# liba/rask.toml has no [dependencies]\n# liba/m.rk:\nimport libb   // error: `liba` imports `libb`, which its rask.toml doesn't declare\n\n# fix, in liba/rask.toml:\n[dependencies]\nlibb = { path = \"../libb\" }"),
                "E0208" => ("shadows import", Resolution,
                    "A local definition has the same name as an imported symbol. This can cause confusion. Rename the local or use an import alias.",
                    "import math\nlet math = 42  // error: shadows import"),
                "E0911" => ("a name an imported module already holds", Resolution,
                    "`import bits as b` binds `b` to the module, and a local or a type called `b` in the same program would be a second meaning for one name (struct.modules/IM8): nothing in `b.x` would say whether it reaches the module's member or the value's field. Rename yours, or import the module under another name.",
                    "import bits as b\nlet b = 5          // error: `b` is the module\n\n// fix: a name of its own\nlet count = 5\n// or another alias\nimport bits as bt"),
                "E0209" => ("shadows built-in", Resolution,
                    "A definition has the same name as a built-in type or function. This can cause confusing errors later. Choose a different name.",
                    "struct Vec { }  // error: shadows built-in Vec"),
                "E0210" => ("name is not in scope — it needs an import", Resolution,
                    "Nothing in Rask comes pre-imported. A stdlib name is in scope where the program asked for it and nowhere else, which is also what leaves the name free for a program that wants it for something of its own (structure.modules/IM1).\n\nThe import can name the module (`import math`, then `math.sin`) or the member (`import math.sin`, then `sin`) — the second is for names used often enough that the qualifier is noise.",
                    "let d = Duration.seconds(3)   // error: `Duration` is not in scope\n// fix: ask for it\nimport time.Duration\nlet d = Duration.seconds(3)"),

                // Type errors (E03xx)
                "E0308" => ("mismatched types", Type,
                    "An expression has a different type than what was expected. This is the most common type error — check that return types, assignments, and function arguments match.",
                    "func double(x: i32) -> i32 {\n    return \"hello\"  // error: expected i32, found string\n}"),
                "E0310" => ("arity mismatch", Type,
                    "A function was called with the wrong number of arguments. Check the function signature.",
                    "func add(a: i32, b: i32) -> i32 { return a + b }\nadd(1)  // error: expected 2 args, found 1"),
                "E0915" => ("a task started with a closure", Resolution,
                    "A task's body is a block: `spawn { … }`, `Thread.spawn { … }`, `ThreadPool.spawn { … }`. It runs once, so it may consume what it captures — a responder it answers, a connection it closes — and the block's value is what `join()` hands back.\n\nThe closure forms `spawn(|| …)` and `spawn_with(value, |take v: T| …)` are gone. Drop the parentheses and the bars, and name the value in the block rather than passing it in.",
                    "spawn(|| { work() }).detach()                      // error\nspawn_with(r, |take r: Responder| { r.respond(x) })  // error\n// fix\nspawn { work() }.detach()\nspawn { r.respond(x) }.detach()"),
                "E0999" => ("a `comptime if` in a `comptime for` reads a run-time value", Type,
                    "Inside a `comptime for`, each `comptime if` is settled while the loop unrolls, one copy of the body per item, before the program runs (ctrl.comptime/CT56). Its condition can read the loop's item (`f.size`, `f.name`), module consts, literals and `reflect` answers. A parameter or a local holds a value the program only has once it runs, so there is nothing to decide with yet.\n\nTo test a run-time value, use a plain `if`: the unrolled body is ordinary code.",
                    "func go(w: i64) {\n    comptime for f in reflect.fields<Rec>() {\n        comptime if f.size == w { println(f.name) }   // error: `w` is a run-time value\n    }\n}\n// fix\nfunc go(w: i64) {\n    comptime for f in reflect.fields<Rec>() {\n        if f.size == w { println(f.name) }\n    }\n}"),
                "E0998" => ("`for mutate` over a rack", Type,
                    "A rack's loop gives each node's link, and a link already writes its node: `n.field = v` in the body lands in the rack. `mutate` on the binding would only let the body point it at another node, which changes nothing in the rack (mem.racks/RK2, ctrl.loops/LP11). Drop `mutate`.",
                    "for mutate n in rack { n.hits += 1 }   // error\n// fix\nfor n in rack { n.hits += 1 }"),
                "E0914" => ("`for mutate` over a source that lends its items read-only", Type,
                    "`for mutate x in src` writes back through `x`, so the source has to lend each item for writing. A `Sequence<T>` lends them read-only (type.sequence/SEQ34): the writes would land in nothing the source keeps, so the loop is refused instead of silently doing nothing (SEQ45).\n\nA Vec or a Map is walked directly and does write through — loop over the collection, not its `as_sequence()`. A type of your own returns a `SequenceMut<T>` for a mutable walk. A `Set` never does: its values are its keys, so changing one is a remove and an insert.",
                    "for mutate x in v.as_sequence() { x = 0 }   // error: a Sequence lends read-only\n// fix\nfor mutate x in v { x = 0 }"),
                "E0912" => ("function types pass a parameter differently", Type,
                    "How a parameter is passed (lent, lent for writing with `mutate`, or handed over with `take`) is part of a function's type (type.functions/FT1). A call through a function value applies the mode exactly as a direct call does, so a `take` function in a `func(T)` slot would let the caller keep using what it handed over, and a borrowing function in a `func(take T)` slot would leak what it was given. Write the slot with the function's modes. A closure declares a mode the same way, between the pipes: `|take p: T|` fills a `func(take T)` slot.",
                    "func stash(take p: Vec<i64>) -> Vec<i64> { return p }\nlet f: func(Vec<i64>) -> Vec<i64> = stash   // error: `stash` takes its parameter\n// fix: `let f: func(take Vec<i64>) -> Vec<i64> = stash`"),
                "E0311" => ("type is not callable", Type,
                    "You tried to call something that isn't a function or closure. Only functions, closures, and constructors support `()` syntax.",
                    "let x = 42\nx()  // error: i64 is not callable"),
                "E0312" => ("no such field", Type,
                    "The struct doesn't have a field with this name. Check the struct definition for available fields.",
                    "struct Point { x: i32, y: i32 }\nlet p = Point(x: 1, y: 2)\np.z  // error: no field 'z' on Point"),
                "E0313" => ("no such method", Type,
                    "The type doesn't have a method with this name. Check the extend blocks for available methods, or verify the receiver type.",
                    "let v = Vec.new()\nv.length()  // error: did you mean v.len()?"),
                "E0314" => ("infinite type", Type,
                    "Inference found a type variable inside its own binding — solving it would need a type that contains itself forever. Usually an annotation somewhere in the chain settles it. For a *declaration* that contains itself, see E0890.",
                    "// the checker cannot pin a type that would have to hold itself\n// fix: annotate the binding, or break the cycle with `Heap<T>`"),
                "E0316" => ("invalid try context", Type,
                    "`try` propagates errors to the caller, so the enclosing function must return `T or E` (a Result type).",
                    "func f() {\n    let x = try might_fail()  // error: f() doesn't return Result\n}"),
                "E0317" => ("try with nowhere to go", Type,
                    "`try` leaves through the enclosing function's error branch, or, in a `test` block, ends the test (`std.testing/T20`). A constant's initializer has neither, so the error or `none` has to be handled where it happens. A constant computed under `comptime` can use `!` instead: an error there stops the build, and the message quotes it (`ctrl.comptime/CT47`).",
                    "const LIMIT: i64 = try parse_limit()        // error: nowhere to send the error\n// fix: say what the constant is when it fails\nconst LIMIT: i64 = parse_limit() ?? 100
// or, to reject a bad value while compiling:
const HOME = comptime url.parse(\"https://example.com\")!"),
                "E0318" => ("missing return statement", Type,
                    "A function with a non-void return type doesn't return a value on all paths. Rask requires explicit `return` in functions.",
                    "func double(x: i32) -> i32 {\n    x * 2  // error: missing 'return'\n    // fix: return x * 2\n}"),
                "E0319" => ("generic argument error", Type,
                    "A generic type was instantiated with the wrong number or kind of arguments.",
                    "// Vec takes 1 type param\nlet x: Vec<i32, string> = Vec.new()  // error"),
                "E0320" => ("aliasing violation", Type,
                    "A value was mutated while it's being borrowed. Finish using the borrow before mutating, or clone the value.",
                    "let v = Vec.new()\nlet first = v[0]  // borrows v\nv.push(4)  // error: v is borrowed"),
                "E0321" => ("mutate read-only parameter", Type,
                    "Parameters are read-only by default in Rask. To modify a parameter, add the `mutate` keyword.",
                    "func reset(v: Vec<i32>) {\n    v.clear()  // error: v is read-only\n}\n// fix: func reset(mutate v: Vec<i32>)"),
                "E0323" => ("a generic replaces a lent `any I`", Type,
                    "A generic whose `mutate x: T` parameter is assigned a whole new value is fine on its own. Called with a `mutate` parameter of type `any I`, though, that assignment would put a value of some other type in the slot the original caller lent, so that instance is refused. Pass the concrete value, or have the generic return the new value.",
                    "func reset<T>(mutate x: T, take y: T) {\n    x = y\n}\nfunc via(mutate s: any Src) {\n    reset(mutate s, Tiny(k: 1) as any Src)  // error: replaces the lent value\n}"),
                "E0324" => ("heap allocation in @no_alloc function", Type,
                    "@no_alloc functions run in real-time contexts where heap allocation causes unpredictable latency. Use stack-allocated alternatives or pre-allocated buffers.",
                    "@no_alloc\nfunc process(data: [f32; 64]) {\n    let v = Vec.new()  // error: allocates\n}"),
                "E0325" => ("replacing a `mutate` parameter of type `any I`", Type,
                    "A `mutate` parameter of type `any I` is the caller's own value, lent for the call. The caller chose its concrete type, so the callee may call its methods and write its fields but can't assign a whole new value: one of another type wouldn't fit the caller's slot. A function that wants to hand back a new value returns it.",
                    "func swap_out(mutate s: any Src) {\n    s = Tiny(k: 99)  // error: replaces the caller's value\n}\n// fix: return the new value\nfunc fresh() -> any Src {\n    return Tiny(k: 99)\n}"),
                "E0326" => ("rack of something that isn't a struct", Type,
                    "A `Rack<T>` holds nodes that point at each other through `Link<T>?` fields, and `delete` nulls every edge into the node it frees. A node that isn't a struct has no fields to hold an edge, so nothing about a rack applies to it. A list of values is a `Vec<T>`.",
                    "mut r = Rack<i32>.new()      // error: an i32 has no fields\n\n// fix: a Vec for values\nmut v: Vec<i32> = Vec.new()\n\n// or a struct node for a graph\nstruct Node { value: i32, next: Link<Node>? }\nmut r = Rack<Node>.new()"),
                "E0327" => ("required `Link<T>` edge unsupported", Type,
                    "A required edge (`Link<T>` with no `?`) needs a batch to construct — a cycle needs one side written before its target exists — and a declared delete policy (cascade or restrict) for when its target dies, because there is no `none` to set it to. Neither is implemented yet, so write `Link<T>?`. Inside a container a bare link is fine, because delete drops the entry rather than nulling it.",
                    "struct Entity {\n    target: Link<Entity>     // error: no `none` to fall back to\n    target2: Link<Entity>?   // fix\n    children: Vec<Link<Entity>>  // fine: delete drops the entry\n}"),
                "E0328" => ("use after delete on a `Link<T>`", Type,
                    "A `Link<T>` is a pointer to a node, and `rack.delete` frees that node — so every name for it dies at once. This is a use after free, proven at compile time. A link held in a `Link<T>?` *field* survives a delete, because the rack nulls it and the `?` makes you check; a local can't be reached by the rack, so the compiler tracks it instead. Note the invalidation point is the `delete` you wrote, not an inferred last use — the analysis stays inside one function body.",
                    "let n = rack.insert(Node(name: \"a\"))\nrack.delete(n)\nprintln(\"{n.name}\")   // error: `n` names a deleted node\n\n// fix: read before deleting\nlet label = n.name\nrack.delete(n)\nprintln(\"{label}\")"),
                "E0378" => ("node written through a rack you may only read", Type,
                    "A `Link<T>` is a path to a node, not permission to change it. The node lives in a rack, so the rack is what says whether it may be written — the same rule an element write has always had, where `scene.nodes[i].f = x` needs `mutate scene`. Asking the rack rather than the link is also what makes a read-only graph free: a function taking `s: Rack<T>` can read every node and write none, and because the question is about the rack, following an edge doesn\'t change the answer — there is nothing to propagate and no way to launder a readable link into a writable one.",
                    "func combat(world: Rack<Entity>) {\n    for e in world.nodes() {\n        if e.target? as t { t.health -= e.damage }   // error: `world` is only readable\n    }\n}\n\n// fix: say the nodes get written\nfunc combat(mutate world: Rack<Entity>) {\n    for e in world.nodes() {\n        if e.target? as t { t.health -= e.damage }\n    }\n}"),
                "E0331" => ("mutation method on `string`", Type,
                    "`string` is immutable (std.strings/S7). It's a 16-byte value and every copy shares one buffer, so an in-place write would change copies you never touched. `StringBuilder` is the mutable one: it owns its buffer alone, and `build()` transfers it to a string without copying.",
                    "mut out = \"\"\nout.push_str(\"hello\")   // error: string has no push_str\n\n// fix:\nmut b = StringBuilder.new()\nb.push(\"hello\")\nb.push_char('!')\nlet out = b.build()"),
                "E0342" => ("unknown context", Type,
                    "A `using` block references a context that doesn't exist. Valid contexts are `Multitasking` and `ThreadPool`.",
                    "using Foo {\n    // error: unknown context `Foo`\n}"),
                "E0345" => ("type name called as a function", Type,
                    "An enum's value is one of its variants, so the enum itself can't be called: name the variant, `Color.Red`. (A struct called with values by position is E0416; a nominal type declared with `type Name = Underlying` does take one value, `Name(value)`, T7.)",
                    "enum Color { Red, Green }\n\nlet c = Color(0)        // error\nlet c = Color.Red       // fix"),
                "E0347" => ("primitive type called to convert a value", Type,
                    "`i64(x)` reads like a conversion, but a primitive type isn't a function. A conversion is a method whose name says what happens when the value doesn't fit: `to` fails, `wrap` keeps the low bits, `clamp` pins to the range, `round`/`floor`/`ceil` decide a fraction (type.primitives/CV11–CV16). A widening that can't lose anything needs no call at all, and a lossless change of kind is `x as T`.",
                    "let n: i32 = 300\nlet b = u8(n)               // error\nlet b = n.clamp<u8>()       // fix: 255\nlet w: i64 = n              // widening needs no call"),
                "E0346" => ("task-local Shared sent to another task", Type,
                    "`Shared<T, Local>` takes no lock, so it may only be reached from the task that made it. Sending one to another task would be a data race, so it's rejected. `Local` is the opt-out; this rule is what makes it safe to reach for (conc.sync/SH7).",
                    "let counter = Shared.local(0)\nlet h = spawn {\n    with counter.write() as c { c += 1 }   // error\n}\n\n// fix: a strategy that locks\nlet counter = Shared.new(0)"),
                "E0997" => ("a `c_` name that isn't a C scalar", Type,
                    "The `c_*` names are C's integer types sized for the target: `c_char`, `c_short`, `c_ushort`, `c_int`, `c_uint`, `c_long`, `c_ulong`, `c_longlong`, `c_ulonglong`, `c_size` and `c_ssize`. Any other `c_` name isn't a type. In an `extern` signature it used to be taken for a word-sized integer, so `-> c_uchar` returned 4294967240 where C returned 200. C's `unsigned char` is `u8`, `signed char` is `i8`, `float` is `f32` and `double` is `f64`.",
                    "extern \"C\" func ubyte() -> c_uchar   // error\nextern \"C\" func ubyte() -> u8        // fix"),
                "E0994" => ("a resource given away out of a place you don't own", Ownership,
                    "Reading a field or an element doesn't take it out. When the place belongs to someone else (a parameter without `take`, a container's element, a rack node reached through a link) the owner still holds the resource after you read it, and closes it when they're done. Closing it, handing it to a `take` parameter or returning it from there would close it twice. Take the whole thing first: declare the parameter `take`, remove the element (`v.remove(i)`, or walk with `v.consume(|take e| …)`), or take the node out of its rack (`rack.take(link)`); then its parts are yours (mem.linear/L1).",
                    "func peek(s: Slot) {\n    s.c.close()         // error: `s` is borrowed\n}\nv[0].c.close()          // error: it's still in `v`\n// fix:\nfunc shut(take s: Slot) { s.c.close() }\nlet s = v.remove(0)\ns.c.close()"),
                "E0996" => ("a value that can't cross tasks converted to a plain `any`", Ownership,
                    "A plain `any I` may be sent to another task. Once a value is boxed into one, nothing at the send can see what it holds, so a value that must stay on its task (one holding a `Shared` with the `Local` strategy, a `@local` value or a link) may not become one. Declare the interface `@local`: its `any` then stays on its task, refused at a spawn or a channel exactly like a `@local` struct, and may hold anything. Generic code (`T: I`) is judged by its own type and isn't affected (type.interfaces/TR17).",
                    "interface Bump { func bump(self) }\nstruct Counter { n: Shared<i64, Local> }\nlet b = Counter { n: Shared.local(0) } as any Bump   // error\n\n// fix: the interface stays on its task too\n@local\ninterface Bump { func bump(self) }"),
                "E1020" => ("a value that has to be consumed converted to an `any`", Ownership,
                    "An `any I` releases what it holds when it goes out of scope, and its release calls nothing on the value. A `@resource` struct, or anything holding one, has to be consumed by a call like `close()`, so boxed it would be thrown away with nothing closing it. An interface declared `@resource` is the exception: its box has to be consumed by one of its `take self` methods, so it may hold a value that must be (type.interfaces/TR20). Generic code keeps the type: a `T: I` parameter given a `Conn` is still a `Conn` the caller has to consume, and the check follows it. In a generic body the conversion is judged per call, with the type the call gives it (type.interfaces/TR19).",
                    "interface Closer { func close(take self) }\n@resource\nstruct Conn { id: i64 }\nConn implements Closer {\n    func close(take self) { }\n}\n\nlet c = Conn(id: 1) as any Closer   // error\n\n// fix: make every box of it a resource\n@resource\ninterface Closer { func close(take self) }\n\n// or keep the type\nfunc finish<T: Closer>(take c: T) { c.close() }"),
                "E1025" => ("a `@resource` interface with nothing to consume its box", Ownership,
                    "An `any I` of an interface declared `@resource` is linear: it has to be consumed, by calling one of the interface's `take self` methods through it, the way a `@resource` struct is consumed by its `close()`. An interface with no such method leaves nothing that could, so every box of it would be an error (type.interfaces/TR20).",
                    "@resource\ninterface Stream {\n    func read_text(mutate self) -> string or IoError\n}   // error\n\n// fix: say what ends a stream's life\n@resource\ninterface Stream {\n    func read_text(mutate self) -> string or IoError\n    func close(take self) -> void or IoError\n}"),
                "E0993" => ("a `@local` value sent to another task", Ownership,
                    "A struct or enum declared `@local` stays on the task that made it, wherever it sits: a field, an option, a container element, a rack node, a closure capture. So does an `any I` of an interface declared `@local` (type.interfaces/TR17). It's for handles that share state the compiler can't see, like a statement and its database connection: each is its own value, so without the mark one could move to another task while the other stayed, and two tasks would be inside one C object. A task the frame waits for may still borrow one, as long as nothing beside it names another: that is one task at a time, which is the rule, and not one thread for ever (mem.resources/RL1, RL3).",
                    "@resource\n@local\nstruct Statement { raw: *u8 }\n\nfunc worker(take stmt: Statement) -> Handle<void> {\n    return spawn { stmt.step() }   // error: `Statement` is declared `@local`\n}\n\n// fix: prepare the statement inside the task, from a connection made there"),
                "E0380" => ("a locking strategy used as a container", Type,
                    "`Readers`, `Mutex` and `Local` say how a `Shared` value locks. They hold nothing, so they have no constructor or `lock`. `Mutex` used to be a container of its own; it became a strategy on `Shared<T, S>` along with `Cell`, which is `Local` now (analysis.storage-consolidation).",
                    "let m = Mutex.new(0)         // error\n\n// fix:\nlet m = Shared.mutex(0)      // a plain lock\nlet c = Shared.local(0)      // no lock, one task"),
                "E0905" => ("a terminal keeping items the chain only lends", Type,
                    "`to_vec`, `to_map` and `reduce` keep the items they're handed, and `find`, `min`, `max` and their `_by` and `_by_key` forms keep the one they answer with. They can copy a Copy item and keep one the chain owns, which is what a `map` closure returns. Anything else is lent: `filter`, `take`, `skip` and the other lending adapters hand on what their source lent them, and a sequence lends each item for one call (type.sequence/SEQ34, SEQ47, SEQ50).\n\nOver a vector held in a variable or a field a picked item is the element where it sits, read like `get`'s answer. Over a sequence that makes its items, or one held in a name, nothing holds the item once the walk moves on, so there's nothing to answer with. The terminal won't deep-clone on your behalf, because at ten thousand items that is ten thousand allocations the line doesn't show. A `map` closure's result belongs to the chain, so cloning there clones exactly once, where you wrote it.",
                    "let active = users.filter(|u| u.active).to_vec()      // error: `User` is lent\nlet best = rows().max_by_key(|r| r.len())             // error: nothing holds the item\n// fix: clone where you mean it\nlet active = users.filter(|u| u.active).map(|u| u.clone()).to_vec()\nlet best = rows().map(|r| r.clone()).max_by_key(|r| r.len())"),
                "E0924" => ("`zip` over elements that aren't Copy", Type,
                    "`Vec.zip` borrows both vectors and builds a new vector of pairs. Each pair owns what it holds, so it needs an element of its own, and a copy can only make one for a Copy type. A vector, a map or a struct bigger than 16 bytes would have to be cloned, and `zip` doesn't do that on your behalf (type.sequence/SEQ47). Pair by index instead, with the clone written where it happens.",
                    "let pairs = groups.zip(ids)          // error: `Vec<i64>` is lent\n\n// fix: clone where you mean it\nmut pairs: Vec<(Vec<i64>, i64)> = Vec.new()\nfor i in 0..groups.len() {\n    pairs.push((groups[i].clone(), ids[i]))\n}"),
                "E0906" => ("a container's value given to a `take`", Ownership,
                    "A lookup — `m.get(k)`, `v.first()`, `v[i]` — reads the element where the container keeps it. A `take` parameter, or a method declared `take self`, owns what it's handed: it frees it, or hands it on. Given a lookup's value, it gets something the container still holds, and the container frees it again later. A Copy value is copied into the method and is fine. For anything else, copy it, or take it out of the container so there is one owner.",
                    "let items = obj.get(\"k\")!.as_array()          // error: `obj` still holds it\n\n// fix: a copy of your own\nlet items = obj.get_clone(\"k\")!.as_array()\n// or take it out\nlet items = obj.remove(\"k\")!.as_array()"),
                "E1014" => ("a generic body uses a value twice, and a call makes it one that moves", Ownership,
                    "A `@copies` generic type such as `Pair<T>`, and a `Lanes<T, N>` vector, copies when it is 16 bytes or less and moves when it is bigger. Inside a generic body its size depends on the call, so the body is checked again for each type it is called with. Using the value after handing it on is fine at `Pair<i32>` (8 bytes, copied) and an error at `Pair<i128>` (32 bytes, moved). The error is reported at the call that supplied the big type, and points into the body at the line that uses the value again (type.generics/G1b, mem.value/CP5).",
                    "@copies\nstruct Pair<T> { a: T, b: T }\n\nfunc dup<T: Copy>(p: Pair<T>) -> (Pair<T>, Pair<T>) {\n    let x = p\n    return (x, p)\n}\n\ndup(Pair(a: 1, b: 2))                       // fine: 16 bytes\ndup(Pair(a: 1 as i128, b: 2 as i128))       // error: `Pair<i128>` moves\n\n// fix: clone where the value is used again\nlet x = p.clone()"),
"E1017" => ("`clone` of a value holding a newtype that has no `clone`", Type,
                    "A newtype has only the interfaces its declaration lists (type.aliases/T10), so `type Names = Vec<string>` has no `clone` unless it says `implements Cloneable`. A struct, enum, tuple, optional, `Vec` or `Map` holding one can't be cloned either: its clone clones each part, and this part has nothing to call. A struct or enum that writes its own `clone` decides for itself.",
                    "type Names = Vec<string>\nstruct Holder { n: Names }\nlet h2 = h.clone()   // error: `Names` has no `clone`\n// fix\ntype Names = Vec<string> implements Cloneable"),
                "E1018" => ("an interface's `clone` returning its own box at other type arguments", Interface,
                    "An `any I` box clones when `I` declares `func clone(self) -> any I` (type.interfaces/TR11). Each type fills that slot with its own `clone(self) -> Self`, and the box boxes the copy. The copy has the type arguments the original had, so in a generic interface the `clone` names its own box with its own parameters: `any Sub<U>` in `interface Sub<U>`. `any Sub<i64>` would hand a `Sub<string>` box's copy back typed as a box of `i64`s.",
                    "interface Sub<U> {\n    func get(self) -> U\n    func clone(self) -> any Sub<i64>   // error\n}\n// fix\ninterface Sub<U> {\n    func get(self) -> U\n    func clone(self) -> any Sub<U>\n}"),
                "E1015" => ("a generic body renders a value no block renders at the call's types", Type,
                    "A generic function's body passed the checker once, generic over `T`. It is checked again at each call's types, and a `{}` in it needs a `to_string()` for whatever type the call gives it. When the only `to_string` is in a block for some type arguments (`extend Pair<string>`), a call that makes the body render a `Pair<i64>` has nothing to run. The error is reported at the call that supplied those types, and points into the body at the render (type.generics/CC1, std.fmt/D4).",
                    "struct Pair<T> { a: T }\nextend Pair<string> {\n    func to_string(self) -> string { return self.a }\n}\n\nfunc show<T>(p: Pair<T>) -> string { return \"{p}\" }\n\nshow(Pair(a: \"x\"))     // fine\nshow(Pair(a: 3i64))    // error: no block renders a `Pair<i64>`\n\n// fix: write `to_string` in `extend Pair<i64>`, or in `extend Pair<T>` for every `T`"),
                "E1026" => ("`expect_text` where the test runner can't rewrite it", Type,
                    "`expect_text(text, \"…\")` compares text with a literal that `rask test --update` writes. So the expected text has to be a plain string literal, the call has to be made (not passed as a value), and it has to sit in a runtime `test` block's own body, outside any loop, closure or task, so it runs at most once and its literal holds one text (std.testing/T24, T25).",
                    "test \"lines\" {\n    for n in [1, 2] {\n        expect_text(\"{n}\")      // error: in a loop\n    }\n}\n\n// fix: check the joined text once\ntest \"lines\" {\n    expect_text(\"1\\n2\")\n}"),
                "E0904" => ("a generic body that can't take the linear type it's called with", Ownership,
                    "A generic function is checked again for every linear type argument it is called with. A body that drops its `T`, or uses it after giving it away, is fine for an `i64` and a leak or a double close for a `@resource`. The error is reported at the call that supplied the linear type, and points into the body at the line that does it (type.generics/G6, mem.linear/L1–L2).",
                    "func forget<T>(take x: T) { }\n\nforget(Conn(id: 1))   // error: `forget` drops `x`\n\n// fix: consume it, or return it to the caller\nfunc keep<T>(take x: T) -> T { return x }"),
                "E0919" => ("a `with` binding given away", Ownership,
                    "`with s.write() as v`, `with items[i] as v` and the rest reach into a value that stays where it is: the `Shared` or the collection still holds it after the block. So `v` can't be handed to a `take` parameter, stored, or moved into another binding. That would leave the value with two owners.\n\nTo get the value out of a `Shared`, use `take()` (when it holds a value that must be consumed) or `replace(new)`. To keep both, clone it.",
                    "let s = Shared.new(Conn.open())\nwith s.write() as c {\n    c.close()        // error: `s` still holds the connection\n}\n// fix:\ns.take().close()"),
                "E0902" => ("a loop's element given away", Ownership,
                    "A value-mode `for` lends each element: the collection still holds it, so the binding can't be handed to a `take` parameter, stored in a struct, tuple or array, or moved into another binding. That would leave the element with two owners, and both free it.\n\nClone it to keep both. To take the elements out of a `Vec` instead, loop over `take_all()`.",
                    "for v in groups {\n    out.push(v)          // error\n}\n// fix: out.push(v.clone()), or `for v in groups.take_all()`"),
                "E0901" => ("a link sent to another task", Type,
                    "A `Link<T>` is its node's address, and any link can write the node. A task can't be handed one, directly or inside a struct, option or container, because two tasks would then write one node unordered. A whole `Rack` can move, since its links go with the nodes they name; `snapshot()` copies one for a task that needs to read while this one keeps writing (mem.ownership/T2, mem.racks).",
                    "let a = rack.insert(Node(id: 1))\nlet h = spawn { a.id += 1 }   // error\n\n// fix: copy out what the task needs\nlet id = a.id\nlet h = spawn { use(id) }"),
                "E0903" => ("named arguments don't fit the callee", Type,
                    "A label puts its argument on the parameter it names, in any order. Unnamed arguments fill the parameters from the first, and once a call names one argument it names the rest. So a label the callee doesn't have, two arguments landing on one parameter, an unnamed argument after a named one, and a label on a callee with no parameter names (a closure value, an extern function, a tuple variant) have no parameter to go to.",
                    "func f(a: i64, b: i64) -> i64 { return a * 10 + b }\nf(b: 2, a: 1)   // fine: 12\nf(1, a: 2)      // error: `a` gets two arguments\nf(b: 2, 1)      // error: unnamed after named\n// fix\nf(1, b: 2)"),
                "E0900" => ("a blocking `Shared` access given a closure", Type,
                    "`read` and `write` on a `Shared` block until the lock is free, and a blocking access is scoped by a `with` block or by one expression (`s.read().field`). Closures are the shape of the non-blocking `try_read`/`try_write`, which can come back without the lock (conc.sync).",
                    "let d = s.read(|v| { return v * 2 })   // error\n\n// fix: a with block, whose value is its last expression\nlet d = with s.read() as v { v * 2 }"),
                "E0381" => ("Shared strategy mismatch", Type,
                    "The strategy in `Shared<T, S>` decides which lock the accessors take, so the constructor and the annotation have to agree. A bare `Shared<T>` means `Shared<T, Readers>` (conc.sync/SH2) — it is a defaulted parameter, not an absent one. Code that works under any strategy says so: `func serve<S>(c: Shared<Config, S>)` (SH4).",
                    "func bump(c: Shared<i32>) -> i32 {      // Shared<i32, Readers>\n    with c.write() as v { return v + 1 }\n}\n\nlet c = Shared.local(0)                 // Shared<i32, Local>\nbump(c)                                 // error\n\n// fix: agree on one, or be generic over it\nfunc bump<S>(c: Shared<i32, S>) -> i32 { ... }"),
                "E0352" => ("`spawn` with no runtime scope", Type,
                    "`spawn` submits the task to the runtime that `using Multitasking { }` installs, and `ThreadPool.spawn` to the one `using ThreadPool { }` installs. Nothing here installs it — so the program would panic on its first task. Only a function nothing calls is blamed at the `spawn` itself: the entry point, a `test` block, a `@test` function (conc.async/CC1, std.testing/T17). Anywhere else the block belongs at the call site rather than the definition, which is what lets a library function spawn per request and leave the scope to whoever calls it; that case is E0353.",
                    "func main() {\n    let h = spawn { work() }   // error: no scope installs a runtime\n    h.join()!\n}\n\n// fix: open the scope around the spawn and its join\nfunc main() {\n    using Multitasking {\n        let h = spawn { work() }\n        h.join()!\n    }\n}"),
                "E0353" => ("call reaches `spawn` with no runtime scope", Type,
                    "This function reaches `spawn` (or `ThreadPool.spawn`) through its call graph, and no `using Multitasking { }` (or `using ThreadPool { }`) block encloses the call — so the task has no runtime to go to and the program panics on reaching it. Rask infers which functions need a runtime rather than marking them in signatures, so nothing on the callee's declaration says this: the error is at the call, and names the function that spawns (conc.async/CC2). Adding a `spawn` deep in a private helper can therefore give callers a new scope requirement, the same way any API change would.",
                    "func launch_worker() {\n    spawn { work() }.detach()   // fine here — the caller opens the scope\n}\n\nfunc main() {\n    launch_worker()                 // error: reaches `spawn`, no scope\n}\n\n// fix: open it at the call\nfunc main() {\n    using Multitasking { launch_worker() }\n}"),
                "E0354" => ("duplicate variant in sum type", Type,
                    "A sum type cannot contain the same payload variant twice — `(T or E) or E` is ambiguous, because the compiler picks the branch from the value's type and an `E` value fits both. `none` is exempt: `T??` is a legal two-layer optional whose layers stay distinct. Use a named enum if you need two flavours of the same error.",
                    "// Error: duplicate `ParseError` branch\nfunc f() -> (i32 or ParseError) or ParseError { }\n\n// Fix: use a named enum\nenum LookupResult { Found(User), Missing, Forbidden }\nlet x: LookupResult = LookupResult.Missing"),
                "E0358" => ("generic instantiation collapses `T or E`", Type,
                    "A generic returning `T or E` was called with a type argument equal to `E`. Both branches would then carry the same type and the caller could not tell a success from an error. The signature's `T or E` is itself the requirement that they stay distinct — it is checked here, at the call, where the type argument is known. Newtype one side to keep them apart.",
                    "enum CacheError { Miss }\n\nfunc cached<T>(v: T) -> T or CacheError { return v }\n\nfunc main() {\n    let ok = cached(42)                 // T = i32: fine\n    let bad = cached(CacheError.Miss)   // error: T = CacheError\n\n    // Fix: newtype the success side\n    type Cached = CacheError implements …\n}"),
                "E0356" => ("unknown type in signature", Type,
                    "A PascalCase name in a function signature doesn't resolve to any declared type. Only single uppercase letters (T, U, K, V) are auto-generic type parameters — longer names must be declared types. This catches typos early instead of silently treating them as generics.",
                    "struct Config { port: i32 }\nfunc load(c: Confg) { }  // error: did you mean `Config`?\n\n// Auto-generic still works with single letters:\nfunc swap(a: T, b: T) -> (T, T) { return (b, a) }"),
                "E0357" => ("single-letter type name", Type,
                    "Single uppercase letters are reserved for type parameters. A struct, enum, interface, or union named `T` would be shadowed by the type-parameter convention in every signature.",
                    "struct T { }  // error: reserved for type parameters\n// fix: struct Token { }"),
                "E0355" => ("error type mismatch in try", Type,
                    "`try` propagates the inner error to the enclosing function, so the two error types have to line up. They line up three ways: the same type, a member of the function's error union, or a single-payload variant of the function's error enum. Anything else needs the wrap named at the call — `expr catch e => return …`.",
                    "enum ParseError { Syntax(string) }\nenum ApiError { Parse(ParseError), BadRequest(string) }\n\nfunc inner() -> i32 or ParseError { return 42 }\n\nfunc outer() -> i32 or ApiError {\n    let x = try inner()  // ok: ApiError.Parse takes a single ParseError\n    return x\n}"),
                "E0359" => ("ambiguous error wrap in try", Type,
                    "Two or more variants of the function's error enum take the propagated error as their only payload, so `try` has no way to choose. Name the variant at the call site.",
                    "enum StoreError { NotFound(string) }\nenum ApiError { Store(StoreError), Fatal(StoreError) }\n\nfunc outer() -> i32 or ApiError {\n    let x = try lookup()  // error: Store or Fatal?\n\n    // Fix: say which\n    let y = lookup() catch e => return ApiError.Store(e)\n    return y\n}"),
                "E0361" => ("type could not be inferred", Type,
                    "Inference finished with this binding's type still open. Usually nothing in scope constrains it — a `Vec.new()` that never gets pushed to, a const whose initializer the compiler can't evaluate. Writing the type out settles it. If it looks like it should have been inferable, that's a compiler bug: the alternative to this error is guessing a size, which silently corrupts floats, strings and structs.",
                    "let v = Vec.new()          // error: couldn't work out the type of `v`\nlet v: Vec<i64> = Vec.new()  // fix"),
                "E0364" => ("`??` on a result", Type,
                    "`??` fills in a missing value, and only an optional (`T?`) can be missing. A `T or E` carries an error instead, and dropping it silently is what `??` would do here — `catch` says out loud that an error is being discarded.",
                    "let n = parse(text) ?? 0        // error: parse returns `i64 or ParseError`\nlet n = parse(text) catch _ => 0  // fix: the discard is visible"),
                "E0360" => ("mutate through shared read lock", Type,
                    "`.read()` takes a shared lock — other readers may hold it at the same time, so its binding is read-only and never writes back. Use `.write()` for exclusive access when you need to mutate.",
                    "let config = Shared.new(Config())\nwith config.read() as c {\n    c.timeout = 10   // error: read lock\n}\n// fix:\nwith config.write() as c {\n    c.timeout = 10   // exclusive — written back at block exit\n}"),

                // Ownership errors (E08xx)
                "E0800" => ("use after move", Ownership,
                    "A value was used after being moved. Once ownership transfers, the original binding is invalid. Clone if you need both.",
                    "let v = Vec.new()\ntake_ownership(v)\nv.len()  // error: v was moved"),
                "E0801" => ("file can't be embedded", Type,
                    "`@embed_file(\"path\")` reads a file while compiling (CT40). The path is relative to the package root, or to the source file's own folder for a file run on its own, and has to stay inside it; the file must exist and be at most 16 MB (CT41, CT44).",
                    "const DATA: string = @embed_file(\"../secrets.txt\")  // error: outside the package"),
                "E0803" => ("`@embed_file` needs a `string` or `Vec<u8>` slot", Type,
                    "`@embed_file` is the file as text or as bytes, and only the type of the place it goes says which (CT42). Give the binding, parameter or return a type.",
                    "let data = @embed_file(\"logo.png\")           // error: text or bytes?\nlet data: Vec<u8> = @embed_file(\"logo.png\")  // fix"),
                "E0804" => ("embedded file isn't UTF-8", Type,
                    "A `string` holds UTF-8 text, so `@embed_file` into a `string` slot needs a file that is valid UTF-8 (CT42). Embed binary files as `Vec<u8>`.",
                    "const LOGO: string = @embed_file(\"logo.png\")  // error: not UTF-8\n// fix: `const LOGO: Vec<u8> = @embed_file(\"logo.png\")`"),
                "E0805" => ("resource not consumed", Ownership,
                    "A resource-typed value (marked with @resource) wasn't properly consumed. Resource types must be explicitly closed, released, or passed to a consuming function.",
                    "func open_file() {\n    let f = fs.open(\"data.txt\")\n    // error: f not consumed (must call f.close())\n}"),
                "E0811" => ("use after discard", Ownership,
                    "`discard` explicitly drops a value and invalidates its binding. Using the binding after `discard` is a compile error (D1).",
                    "let data = load_data()\ndiscard data\nprintln(data)  // error: use of discarded value"),
                "E0812" => ("`as` cast from a type parameter", Type,
                    "`as` from a type parameter `T` is checked against every type `T` could be (CV1). With `T: Integer`, `x as i128` is rejected because `T` could be `u128`, which doesn't fit; without a number bound, `T` may not be a number at all. Use `x.to<i128>()!`, which works on any `Integer` and fails at runtime only when the value doesn't fit.",
                    "func widen<T: Integer>(x: T) -> i128 {\n    return x as i128  // error: `T` could be `u128`\n}\n// fix: `return x.to<i128>()!`"),
                "E0813" => ("use after maybe-move", Ownership,
                    "A value moved on some paths but not all (e.g. one `if` branch) was used after the paths merged. The spec treats maybe-moved as moved (O3) — move on every path, or keep the use inside the branch that still owns the value.",
                    "let v = Vec.new()\nif c { consume(v) }\nv.len()  // error: v may have been moved"),
                "E0817" => ("invalid `as` cast", Type,
                    "`as` permits only lossless widening (CV1). Narrowing, sign reinterpretation, float↔int, int→char, and int↔bool are compile errors — name a policy with one of the six conversion methods (`to`, `wrap`, `clamp`, `round`, `floor`, `ceil`) or with `char.from_u32`.",
                    "let x: i8 = big as i8  // error: use `big.to<i8>()!`, `big.wrap<i8>()` or `big.clamp<i8>()`"),
                "E0818" => ("invalid conversion form", Type,
                    "A conversion method was used where its policy means nothing (CV11–CV16). Each is defined only on the source and target kinds it can say something about: `wrap` and `clamp` are integer-to-integer, `floor` and `ceil` are float-to-integer, and `round` is anything but integer-to-integer — there is nothing to round there. Anywhere else is an error rather than a no-op, so a method that reads as if it did something always did.",
                    "let x = n.floor<i32>()   // error if n is already an integer\n// fix: `n.to<i32>()!`, `n.wrap<i32>()` or `n.clamp<i32>()`"),
                "E0819" => ("index type mismatch", Type,
                    "An index expression `c[i]` used the wrong index type. Vec, arrays, slices, and strings are position-indexed by an integer; `Map<K,V>` is indexed by `K`. Range indexing (slicing) only works on Vec, arrays, slices, and strings.",
                    "let s = \"hi\"\nv[s]  // error: index a Vec with an integer, not a string"),
                "E0844" => ("a `for` over `take_all()` of linear elements", Ownership,
                    "The loop owns the vector `take_all` hands back, so a `break`, `return` or `try` out of it drops the elements it hasn't reached. When they must be consumed that's refused (RC5). Drain with `while v.pop()? as x`, which leaves the rest in `v`, still owed.",
                    "for f in files.take_all() { try f.close() }  // error: while files.pop()? as f { try f.close() }"),
                "E0849" => ("a generic body would lose a value that must be consumed", Ownership,
                    "A generic function throws its `T` away, and this call makes `T` something that must be consumed. It drops elements (`clear`) or copies one out (`get`) on a `Vec<T>` or `Map`, frees a `Heap<T>` with `drop`, or `discard`s a `T`. The body is checked against each type it's called with (RC5).",
                    "func wipe<T>(mutate v: Vec<T>) { v.clear() }\nwipe(mutate files)  // error: `T` = `File`"),
                "E0809" => ("a `@noreturn` body can finish", Type,
                    "A function marked `@noreturn` promises it never comes back, and callers rely on it: code after the call is unreachable, and an `if` arm or `??` fallback that calls it needs no value. Every path through its body has to end in something that doesn't come back either — `panic`, `exit`, another `@noreturn` call, a `loop` with no `break`.",
                    "@noreturn\nfunc fail(msg: string) {\n    println(msg)\n}  // error: falls off the end"),
                "E0850" => ("`return` in a `@noreturn` function", Type,
                    "A `@noreturn` function never comes back to its caller, so `return` contradicts it. End the path in `panic(…)` or `exit(…)` instead, or drop `@noreturn`.",
                    "@noreturn\nfunc fail() {\n    return  // error\n}"),
                "E0851" => ("`return` with a value in a test", Type,
                    "A test or benchmark returns nothing. It passes by reaching its end or a bare `return`. To check a value, `assert` on it.",
                    "test \"sum\" {\n    return 0  // error\n}"),
                "E0860" => ("a fixed array of values that must be consumed", Ownership,
                    "A fixed array can't hold a `@resource`, or anything that holds one (a struct with a resource field, a `Vec` of them, a `Heap` of one). Nothing moves a single element out of an array, so the array could only be dropped whole, and a drop can't consume what it holds (RC6). A `Vec` can: `consume` hands each element to a closure, and `pop` and `remove` hand one back.",
                    "let conns = [Conn(id: 1), Conn(id: 2)]  // error\n// fix:\nlet conns: Vec<Conn> = [Conn(id: 1), Conn(id: 2)]\nensure conns.consume(|take c| c.close())"),
                "E0823" => ("would drop or copy a linear element", Ownership,
                    "A `Vec`, `Map` or `Rack` holding values that must be consumed is itself owed, and the methods that would throw an element away (`clear`, `remove_where`, a rack's `delete`), hand out a copy of one (`get`, `first`, `clone`, a rack's `snapshot`) or park one in a buffer (`staged`) aren't available on it (RC5). Look at elements where they live (`with v[i] as x`, `for x in v`) and take them out with `pop`, `remove` or a rack's `take`.",
                    "@resource\nstruct File { fd: i32 }\nfiles.clear()  // error: pop each one and close it"),
                "E0821" => ("ensure receiver maybe-consumed", Ownership,
                    "A value a pending `ensure` acts on was consumed on some paths but not all, and the paths merge before scope exit (C4). Which cleanup runs must be statically definite — never decided by hidden runtime state (C3). Exit inside the consuming branch, or consume on every path.",
                    "let tx = try db.begin()\nensure tx.rollback()\nif fast { tx.commit() }  // error: paths merge with tx maybe-consumed\nlog(\"done\")"),
                "E0822" => ("missing struct field", Type,
                    "A struct literal left out a field that has no default value. Construction never zero-initializes — a defaultless field must be given a value, or declared with a default (`field: T = value`). A spread (`..base`) supplies every unlisted field.",
                    "struct Config { host: string, port: i32 = 8080 }\nlet c = Config()  // error: missing field `host`"),
                "E0824" => ("public duck interface", Type,
                    "A `duck interface` was declared `public`. Duck interfaces match by shape instead of by declaration, which makes them a versioning trap across a package boundary: an external type could start or stop satisfying the interface because its author added or removed a method, with nothing in either diff to notice. So duck interfaces stay package-internal (type.generics/DT1) — they're for code you're still sketching. Drop `duck` to harden the interface (the compiler generates the conformance declarations for types that already match), or drop `public`.",
                    "public duck interface Frobber {\n    func frobnicate(self)\n}\n// fix: `public interface Frobber` (nominal), or `duck interface Frobber` (package-internal)"),
                "E0825" => ("integer literal out of range", Type,
                    "An integer literal doesn't fit the type it ended up with. Unsuffixed literals are `i64` by default (type.primitives/L1) and widen to `u64`, then `i128`, when the value needs it; a literal that reaches a narrower type through an annotation, a suffix, or a parameter has to fit that type. Nothing wraps silently — pick a wider type, or convert at the use site.",
                    "let b: u8 = 300  // error: 300 doesn't fit u8 (0..=255)\n// fix: `let b: u16 = 300`, or `let b = (300 as i64).wrap<u8>()`"),
                "E0826" => ("type does not implement Displayable", Type,
                    "`{}` in a format template calls `to_string()`, which comes from `Displayable` (std.fmt/D4). Primitives have it; structs and enums opt in with `Type implements Displayable`, and error types get it for free from `message()` (D5). Optionals and results are never Displayable — an optional may have nothing to show, so the missing case has to be spelled out at the call.",
                    "let found: User? = lookup(id)\nprintln(\"{found}\")   // error: `User?` has no to_string()\n// fix: `println(\"{found ?? \\\"nobody\\\"}\")`, or narrow first with `if found? as u { … }`"),
                "E0827" => ("type can't be iterated", Type,
                    "A `for` loop walks a Vec, Map, array, slice, range or iterator chain. The thing in the iterator position resolved to a single value instead — most often a count where the range was meant, a string where `.chars()` was meant, or a struct where one of its collection fields was meant. A container reached through a field resolves later than the loop, so this is reported once its type settles rather than at the loop itself.",
                    "for x in self.count { … }   // error: `i64` can't be iterated\n// fix: `for x in 0..self.count { … }`"),
                "E0829" => ("with guard escapes its block", Type,
                    "A `with` block's guard — the name after `as` — is access to what the source holds, for the block's duration — not a value of its own. Rask hands out no guards, so the inner value can't outlive its scope. Returning the bare guard identifier as the block's own produced value would hand back a live view into memory the lock no longer protects once the block ends. This only fires for struct/enum/union payloads; scalars and `string` copy out fine as-is, since a plain identifier read of those is already an independent value.",
                    "let c = with counter as g { g }   // error: `g` (a `Counter`) can't leave the block\n// fix: `with counter as g { g.hits }`, or a method that returns an owned `Counter`"),
                "E0838" => ("`as` to a target it can't convert to", Type,
                    "`as` has exactly two meanings: converting between numbers (CV1) and erasing a value to an interface object (`as any Interface`, TR5). To a collection, a struct, or an enum there is nothing left for it to mean but reinterpreting the bits, which is what `transmute` needs `unsafe` for. It used to be accepted silently with no check at all, so `[1, 2, 3] as Vec<i64>` lowered to a stack array whose address was handed to `Vec_len` — and indexing the result segfaulted from ordinary safe code. To give a value a type, annotate the binding; to reinterpret on purpose, say `unsafe`.",
                    "let v = [1, 2, 3] as Vec<i64>  // error
// fix: let v: Vec<i64> = [1, 2, 3]"),
                "E0837" => ("a `Heap` value was never dropped", Ownership,
                    "`Heap(…)` allocates, and the value has exactly one owner who has to consume it exactly once (mem.linear/L1) — otherwise the allocation is never freed. Consuming it means `drop(name)`, handing it to a `take` parameter, storing it in a field or enum payload, or returning it. `ensure` works too when the consumption happens on an error path. This is the same rule `@resource` follows; only the spelling of the fix differs.",
                    "let p = own Node { v: 7 }\nprintln(\"{p.v}\")      // error: `p` is never dropped\n// fix: add `drop(p)`"),
                "E0836" => ("a `mutate` parameter was left empty", Ownership,
                    "`mutate` is exclusive access, not ownership (mem.parameters/PM2): the caller keeps the value and goes on reading it after the call. That makes taking the value out and writing a replacement back legitimate — `out.push(b.build()); b = StringBuilder.new()` is exactly what the mode is for. Consuming it and putting nothing back is not: the caller reads a hole. A replacement has to be assigned on every path that reaches the return. If the function really does take the value for good, declare the parameter `take` instead — then the call site shows it going.",
                    "func drain(mutate b: StringBuilder) -> string {\n    return b.build()      // error: consumed, nothing put back\n}\n// fix: `func drain(take b: StringBuilder) -> string`"),
                "E0835" => ("cannot give away a borrowed parameter", Ownership,
                    "A parameter declared without `take` is the caller's value on loan (mem.parameters/PM1): they keep it and go on using it after the call. Handing it to a `take` parameter or a `take self` method would consume something the callee doesn't own — the caller is never told, and for a `@resource` that is a second close of a live handle. `mutate` is the same answer for a different reason: exclusive access lets you write through the parameter, not give it away. Put `take` on the declaration if the function really does consume its argument; then the call site shows the value going.",
                    "func handle(c: Conn) { c.close() }   // error: `close` takes ownership\n// fix: `func handle(take c: Conn) { c.close() }`"),
                "E0834" => ("type can't be a Map key or a Set value", Type,
                    "A Map key, or a Set value, has to be Hashable: equal keys must hash equal, or a key can be inserted and then never found again (type.generics/HA1). Auto-derive covers the primitives, a struct or enum whose every field or payload is itself Hashable, and a tuple or array of Hashable elements (type.tuples/TU11). Three things are left out — `f32`/`f64`, because `NaN != NaN` breaks the contract outright (HA4); an aggregate that reaches a float through one of its fields; and a nominal newtype, which inherits only the interfaces its `implements …` clause names (type.aliases/T11). An `any I` box is never Hashable: hashing and comparing it would call an `eq` that takes the `Self` the box erased (type.interfaces/TR2).",
                    "type Id = u64\nlet ids: Map<Id, User> = Map.new()   // error: `Id` is not Hashable\n// fix: `type Id = u64 implements Equal, Hashable`"),
                "E0833" => ("no interface by that name", Type,
                    "A bound, a conformance header, or an `as any Interface` cast named something that isn\'t an interface. Usually a typo or a missing import. This used to be reported as \"`_` does not implement X\" — an unknown interface has no type to blame, so the placeholder stood in for one and the message pointed at the type system instead of at the name (type.generics/G1).",
                    "func narrow<T: Intger>(x: i64) -> T { … }   // error: no interface named `Intger`\n// fix: `func narrow<T: Integer>(x: i64) -> T { … }`"),
                "E0832" => ("`!` on a value that is always there", Type,
                    "`x!` extracts the payload of a `T?` and panics when the value is absent (type.optionals/OPT13). On a left side that can never be absent there is no wrapper to extract from and nothing that could panic, so the operator has no meaning. This usually turns up after a refactor that made something non-optional and left the `!` behind. Drop it. Note `!` is also boolean negation, and on a `bool?` neither reading applies — that case is E0830.",
                    "let n: i64 = 5\nlet v = n!   // error: `i64` has no payload to force out\n// fix: `let v = n`"),
                "E0377" => ("excluded field has no default to decode from", Type,
                    "A decode has to build the whole struct, and a `private` or `@no_serialize` field never appears in the input — so its value comes from its declared default (type.structs/FD1, FD6), from the type\'s own `decode`, or from nowhere. With none of them, the type isn\'t auto-`Decode` (std.encoding/E13a). Encoding is unaffected: it never needs a value for a field it omits, which is why the same type can be `Encode` and not `Decode`.\n\nA private field is also how a type says it protects an invariant: nothing outside it can write the field, and no decoder reads it off the wire. So such a type writes `decode`, which takes what the input holds, checks it and builds the value with the private field filled in (std.encoding/E12b).",
                    "struct Port {\n    private value: u16       // error: nothing to fill `value` on decode\n}\n// fix: say how a Port is decoded\nPort implements Decode {\n    func decode(raw: u16) -> Port or PortError {\n        if raw == 0 { return PortError(\"port 0 is reserved\") }\n        return Port(value: raw)\n    }\n}\n// or, for a field that is only excluded from the wire: `public token: string = \"\"`"),
                "E0376" => ("serialization annotation the compiler can\'t act on", Type,
                    "`@rename` takes a string literal and `@default` a comptime expression (std.encoding/E21), and both are checked at the declaration rather than at the encode site — an annotation the compiler silently ignores is worse than one it rejects, because the wire format then differs from what the source says. `@skip` is here too: it was renamed to `@no_serialize` because \"skip\" didn\'t say skip from what (E19), and left alone it reads as \"excluded\" while still serializing the field.",
                    "@skip\npublic token: string   // error: `@skip` is now `@no_serialize`\n\n@rename(user_name)\npublic name: string    // error: the serialized key has to be a string literal\n// fix: `@rename(\"user_name\")`"),
                "E0374" => ("`@copies` type over the 16-byte cap", Type,
                    "A copy is hidden work, so only a type of 16 bytes or less may copy (mem.value/CP3, VS6), padding and tags included. `@copies` can\'t raise the cap. The error sits on the declaration, at the field that took it over, so no use site has to find out on its own (CP4). A generic `@copies` type is rejected only when its fixed fields are over 16 on their own; otherwise each instantiation copies if it fits and moves if it doesn\'t (CP5).",
                    "@copies\nstruct Point { x: i64, y: i64, z: i64 }   // error: 24 bytes\n// fix: shrink the fields (`x: i32`), or drop `@copies` and let Point move"),
                "E0375" => ("`@copies` type with a field that moves", Type,
                    "A `@copies` type holds plain data only (mem.value/CP2, VS5d): types that copy, or tuples, fixed arrays and optionals of them. A field that owns something (a `Vec`, a `Map`, a struct without `@copies`) would get two owners when the value copies. A field of an unannotated struct doesn\'t qualify however small it is: that struct\'s author said it moves.",
                    "@copies\nstruct Tagged { names: Vec<string> }   // error: `Vec<string>` owns heap memory\n// fix: remove @copies, or take the field out"),
                "E0351" => ("`@copies` on a `@resource` type", Type,
                    "A `@resource` value is consumed exactly once (mem.linear/L1), so it can never be copied, and asking for both is a contradiction (mem.value/CP6).",
                    "@copies\n@resource\nstruct Conn { fd: i32 }   // error\n// fix: remove @copies"),
                "E0370" => ("integer doesn\'t fit its target", Type,
                    "An integer went into a position too small for it, or into one whose signedness can\'t hold it. Widening is implicit precisely because it can\'t fail (type.primitives/CV1a); this can, so the site says what to do with a value that doesn\'t fit rather than the compiler guessing. `u64` → `i64` and `i64` → `u64` are both here: the first has values above `i64.MAX`, the second has negatives.",
                    "let small: u8 = big   // error: `i64` doesn\'t fit in `u8`\n// fix: `let small = big.to<u8>()!` (assert it fits), `big.wrap<u8>()` (low bits), or `big.clamp<u8>()` (clamp)"),
                "E0371" => ("arithmetic across signedness", Type,
                    "Two integer widths meet under `+ - * / %` and `& | ^` when one type holds every value of the other: the narrower side widens, so `u32 + i64` is an `i64`. Here neither does — `u64` can\'t hold a negative `i32`, and `i32` can\'t hold a large `u64`. A shift (`<< >>`) can\'t cross signedness at all. Widening one side quietly is the conversion C makes, and it\'s why `-1 < 1u` is true there; Rask asks instead. Comparison is the deliberate exception (type.operators/ORD4): `5u64 > -1i32` answers by value, so there is nothing to guess. Convert one side and say what happens when it doesn\'t fit.",
                    "let u: u64 = 5\nlet i: i32 = -10\nlet sum = u + i   // error: `+` between `u64` and `i32`\n// fix: `let sum = u + i.wrap<u64>()`, or work in i64: `u.wrap<i64>() + i`\nlet ordered = u > i   // fine — comparison crosses signedness (ORD4)"),
                "E0372" => ("write through a binding", Type,
                    "A name a test or a pattern introduced isn\'t a slot. `if x? as v`, `r is E as e`, a match-arm payload and `catch e =>` all name the value the test proved was there, read out of the scrutinee (type.optionals/OPT19 binds a let) — a write to the name would land on that copy and never reach the original. A `for` element is the same, with a different remedy: a plain `for` walks read-only, and `for mutate x in xs` is the mode whose writes reach the collection (std.iteration/I1, I4). This used to be E0322, whose fix was \"add `mut`\" — not writable at any of these sites, since `if x? as mut v` doesn\'t parse.",
                    "if opt? as t { t.n += 1 }   // error: `t` is a binding\n// fix: copy out, then write the whole value back\nif opt? as t {\n    mut next = Counter(n: t.n + 1)\n    opt = next\n}\n\nfor c in xs { c.n += 1 }   // error: `c` is a read-only element\n// fix: `for mutate c in xs { c.n += 1 }`"),
                "E0373" => ("missing call-site `mutate` marker", Type,
                    "An argument going into a `mutate` parameter is written `mutate arg` (mem.parameters/PM4). This is asymmetry, not ceremony: a misread *move* is already caught — using a value after it moved is a compile error — but nothing catches a misread mutation, because `apply(player, 10)` reading as \"looks at player\" and \"rewrites player\" are both legal code. So the reading the compiler can\'t backstop is the one the source states. PM5: the marker follows the signature, never the argument\'s size, so a Copy argument writes it too. A method receiver is exempt — `player.take_damage(10)` operates on the receiver by construction. The marker on a parameter that *isn\'t* `mutate` is E0328: a marker with no mutation behind it is a lie.",
                    "func apply_damage(mutate p: Player, amount: i64) { … }\napply_damage(player, 10)   // error: mark it at the call site\n// fix: `apply_damage(mutate player, 10)`\n\nplayer.take_damage(10)     // fine — receivers are exempt"),
                "E0365" => ("`take` on a non-optional place", Type,
                    "`take slot` moves the payload out and leaves `none` behind (type.optionals/OPT32), so the place has to have an absent branch to leave. A place that is always there has none: reading it is just `slot`. On a `T or E` the answer is `match` — an error is not a slot you empty. The place\'s type often comes from a struct field, so this is reported once that field resolves rather than at the `take`.",
                    "struct Connection { pending: Request }\nlet req = take conn.pending   // error: `Request` is not a `T?` place\n// fix: declare it `pending: Request?`"),
                "E0831" => ("`??` on a value that is always there", Type,
                    "`??` supplies the branch a `T?` has and a plain value doesn't (type.optionals/OPT3, OPT11). On a left side that can never be absent there is nothing for the right side to be, so the operator has no meaning and no lowering. The usual way to get here is indexing: `m[k]` and `v[i]` panic when the element isn't there rather than handing back a `T?`, so a `??` after one reads like a miss-handler and isn't. Ask for the optional directly with `.get(k)`. For a `T or E` the answer is different — that's a failure, not an absence, and it's `catch` (E0364).",
                    "let v: i64 = m[key] ?? -1   // error: `m[key]` is an `i64`, always there\n// fix: `let v: i64 = m.get(key) ?? -1`"),
                "E0830" => ("`!` on an optional", Type,
                    "`!` negates a `bool`; a `T?` doesn't coerce to `T` (type.optionals/OPT5), so `!` doesn't reach through the wrapper. This matters most on `bool?`, where the payload's type makes `!x` look applicable — but a reader can't tell whether it negates the payload or tests for absence, and `x!` already means force-unwrap on the same operand. Test presence with `x is none`, or narrow first with `if x? as v { !v }`.",
                    "let x: bool? = flag()\nlet y = !x   // error: negation doesn't reach through the optional\n// fix: `if x? as v { !v }`, or `x is none` to test absence"),
                "E0841" => ("`@tag` on a variant with an unnamed payload", Type,
                    "Internal tagging writes the tag as a field *inside* the payload\'s object, beside the payload\'s own fields (std.encoding/E24). That needs field names to write: a variant whose payload is unnamed has exactly one value and no key to put it under, so the tag and the payload can\'t share the object without the compiler inventing a name. Either name the field, or drop `@tag` and let the variant encode externally (E22/E23), where the variant name is the key and an unnamed payload goes in directly.",
                    "@tag(\"type\")\nenum Shape {\n    Circle(f64)          // error: unnamed payload can\'t carry the tag\n}\n// fix: name it\n@tag(\"type\")\nenum Shape {\n    Circle { radius: f64 }   // → {\"type\": \"Circle\", \"radius\": 1.0}\n}"),
                "E0842" => ("`@tag` name collides with a payload field", Type,
                    "The tag is written as a field in the same object as the payload\'s own fields (std.encoding/E24), so a payload field with the tag\'s name would produce the key twice. Duplicate keys aren\'t valid JSON, and a decoder reading it back keeps only one — losing either the discriminant or the field. Nothing here is guessable, so it\'s rejected at the declaration: rename the tag or rename the field.",
                    "@tag(\"kind\")\nenum Event {\n    Click { kind: string }   // error: `kind` is both the tag and a field\n}\n// fix: rename one of them\n@tag(\"kind\")\nenum Event {\n    Click { button: string }\n}"),
                "E0843" => ("growing a fixed-size array", Type,
                    "A fixed array's length is part of its type: `[i32; 3]` is a different type from `[i32; 4]`, and the storage is exactly three elements wide with nothing after it to grow into. So `push`, `pop`, `insert` and the rest of the length-changing surface aren't operations it has. Until this was rejected they type-checked through the `Vec` method table and then did real damage: the interpreter quietly grew the value past its own type, and native read the first elements as a Vec header and walked off into whatever they happened to spell. Annotate the slot as `Vec<T>` if it needs to grow — the same literal builds one.",
                    "mut a: [i32; 3] = [1, 2, 3]\na.push(4)                    // error: `[i32; 3]` always holds 3 elements\n\n// fix: say it can grow\nmut a: Vec<i32> = [1, 2, 3]\na.push(4)                    // 4 elements"),
                "W0201" => ("unused import", Resolution,
                    "An `import` whose name nothing uses. Usually it's left over after the code that needed it was deleted or moved. It's only a warning, because commenting out a call to chase a bug shouldn't stop the build. Remove the line.",
                    "import time.Duration        // warning: nothing uses `Duration`\n\nfunc main() {\n    println(\"hi\")\n}\n\n// fix: remove the import"),
                "W0202" => ("glob import", Resolution,
                    "`import pkg.*` brings in every public name of the package. It works, but a reader of the file can't tell where a name came from, and a name the package adds later can collide with one of yours. Name the members you use, or import the package and write the qualifier.",
                    "import math.*              // warning: where does `sin` come from?\n\nfunc main() {\n    println(sin(0.0))\n}\n\n// fix: name it\nimport math.sin"),
                "W0901" => ("unused variable", Resolution,
                    "A `let` or `mut` binding that nothing reads. Usually it's a typo (the value went into `totl` and the code goes on using `total`) or a leftover from an edit, so the compiler says so instead of letting the computation vanish quietly. Assigning to the binding doesn't count as reading it. Start the name with `_` when the value is computed only for its side effect, or put `@allow(unused_variable)` on the function.",
                    "func main() {\n    let count = items.len()      // warning: `count` is never read\n    println(\"done\")\n}\n\n// fix: use it, or say it's meant\nlet _count = items.len()"),
                "W0902" => ("unreachable code", Type,
                    "A statement that comes after one control never gets past: a `return`, `break` or `continue`, a call that never comes back (`panic`, `exit`), a `loop` with no `break`, or an `if`/`match` whose every branch leaves. Usually it's a `return` left in while debugging, or a step that was meant to run first. Delete the dead code or move it up; put `@allow(unreachable_code)` on the function if it's meant.",
                    "func total(xs: Vec<i32>) -> i32 {\n    return 0\n    println(\"summing\")      // warning: nothing reaches this\n}\n\n// fix: put the step before the return\nfunc total(xs: Vec<i32>) -> i32 {\n    println(\"summing\")\n    return 0\n}"),
                "W0907" => ("multi-field update under a lock without staged()", Type,
                    "Two or more fields of a locked value written in one `with` block, without staging the update. Rask has no lock poisoning: a panic between the two writes releases the lock and the next task in reads whatever landed, so a multi-field invariant other tasks depend on can be observed half-done (ctrl.panic/LK3). `staged()` works on a copy and commits it as one move, which makes that impossible by construction — the clone is the price, and the method name is where it shows. This is a warning rather than an error because partial state is often harmless; where it is, `@allow(torn_lock_update)` on the enclosing function says so. Mutating method calls don't count: a method body is opaque, and flagging every pair of calls would drown the real signal.",
                    "with accounts.write() as a {\n    a.checking = a.checking - amount   // warning: first field\n    a.savings = a.savings + amount     // second\n}\n\n// fix: one commit, or nothing\nwith accounts.staged() as a {\n    a.checking = a.checking - amount\n    a.savings = a.savings + amount\n}"),
                "E0846" => ("`staged()` outside a `with` block", Type,
                    "Staged access takes the lock, binds a working copy, and commits it back as one move when the block exits — that exit is where the commit happens, so there has to be a block. `read` and `write` also have an expression-scoped form, `shared.write().field`, where the lock is held for just that chain; staged has no equivalent, because a single expression has no exit to commit at. Until this was rejected the interpreter reported an internal \"no method `staged`\" and native failed codegen with \"Function not found\".",
                    "let n = C.staged().checking        // error: no block to commit at\n\n// fix: a block, or plain exclusive access for one field\nwith C.staged() as a { a.checking = a.checking - 10 }\nlet n = C.write().checking"),
                "E0845" => ("`staged()` under the `Local` strategy", Type,
                    "Staged access takes the exclusive lock, works on a copy, and commits it as one move — so a panic mid-update leaves the last committed state rather than a half-written one. That matters only when another task could read the torn state. `Shared<T, Local>` is the single-task strategy: it takes no lock at all, nothing else can see the value, and a panic that unwinds past the block kills the only task that could. So the clone protects nothing and costs a copy, which is why it is refused at the call site rather than quietly performed.",
                    "const C: Shared<Acc, Local> = Shared.local(Acc(n: 1))\nwith C.staged() as a { … }      // error: nothing else can observe a tear\n\n// fix: plain exclusive access\nwith C.write() as a { … }"),
                "E0847" => ("`try` inside `ensure`", Type,
                    "An `ensure` body runs at scope exit, on the way out of the function — by then the return value is already decided, and on a panic there is no return at all. So there is nothing for `try` to propagate an error to. That is why cleanup errors are ignored by default (ctrl.ensure/ER1) and `catch e =>` exists to observe them (ER2); the same reasoning bars `try` from the handler, which is the last thing that runs (ER3). Until this was rejected the program type-checked, did nothing visible on the interpreter, and failed native codegen with an internal message about a type it couldn\'t work out.",
                    "ensure { let n = try f.close() }        // error: nowhere to propagate to\n\n// fix: observe the error here instead\nensure f.close() catch e => { log(e.message()) }"),
                "E0853" => ("`try` inside an unwrap message", Type,
                    "The message after `x!` or `r!` is built only when the force fails, on the way to the panic (type.errors/ER15). A `try` in it that fails there would return from the function instead of panicking, so the line would stop doing what the `!` says. Work the value out before the line, where a failure is visible, or drop the `try`.",
                    "let w = lookup(k)! \"no {k}: {try reason()}\"   // error: would return, not panic\n\n// fix: decide first, then force\nlet why = try reason()\nlet w = lookup(k)! \"no {k}: {why}\""),
                "E0848" => ("comptime test failed", Type,
                    "A `comptime test` runs during compilation, not in the test runner (std.testing/T11), so anything that stops it — a false `assert`, or a body the compiler can't evaluate — is a compile error. The second half is the common one: the compiler has no files, no sockets and no scheduler, only the comptime subset (ctrl.comptime/CT7), so a test that opens a file or reaches `spawn` can't run there at all. Drop the `comptime` and it becomes an ordinary test, reported by the runner like any other.",
                    "comptime func fact(n: i64) -> i64 {\n    if n <= 1 { return 1 }\n    return n * fact(n - 1)\n}\n\ncomptime test \"factorial\" {\n    assert fact(5) == 121      // error: left: 120, right: 121\n}\n\n// fix: correct the expectation — or, if the body needs a real runtime,\n// drop `comptime` and let the runner have it\ntest \"reads the fixture\" {\n    let text = try fs.read(\"fixture.json\")\n}"),
                "E0875" => ("a `comptime func` that reaches outside the compile-time subset", Type,
                    "CT7 rules out what the compiler can't do while compiling: a call that blocks (files, sockets, stdio, a channel, `sleep`), one that reads or changes state outside the program (the clock, environment variables, the process), and spawning. Growing a `Vec` or a `Map` is fine; building tables is what comptime is for. CT6 says a call in comptime position is legal iff the callee stays inside that subset — transitively, and with no marking required on the callee. `comptime func` is the assertion of that property at the definition: CT60 says the keyword buys definition-time checking, so the guarantee lands where the author is rather than erupting at a call site three packages away. Until this check existed the keyword bought nothing — a `comptime func` doing I/O compiled, and the failure came later and elsewhere, as the evaluator not finding a function it had never registered. The effect map is transitive, so a helper three hops down is named at the call that brings it in.",
                    "comptime func read_config() -> string {\n    return io.read_line() catch e => \"\"   // error: I/O isn't available while compiling\n}\n\n// fix: drop `comptime` and let callers decide\nfunc read_config() -> string { … }\n// or move the I/O out and pass the result in\ncomptime func parse_config(text: string) -> Config { … }"),
                "E0874" => ("a `with` source that is neither an element nor a `Shared`", Type,
                    "A `with` block scopes access to one thing: an element of a collection reached by index or key (`with items[i] as e`), or the value inside a `Shared` (`with shared.write() as v`). Both are cases where the block earns its keep — it holds the access open across several statements, and for a `Shared` holds the lock for the block's duration. A plain place is neither: there is nothing to hold, so `with h.data as d { d.push(1) }` does exactly what `h.data.push(1)` does, in three lines instead of one. Native compiled the form and the interpreter refused it at run time, which is how it went unnoticed — no file in the corpus uses it.",
                    "with h.data as d { d.push(1) }     // error: `h.data` is a `Vec`\n\n// fix: write through the field\nh.data.push(1)\n// or name an element\nwith h.data[0] as first { first.bump() }"),
                "E0926" => ("a `with` source that is a call on something other than a `Shared`", Type,
                    "A `with` block holds one place open across several statements and writes the binding back when the block ends. Only two sources give it a place to write back to: an element reached by key, and the payload behind a `Shared` lock (`.read()`, `.write()`, `.staged()`). A method on a user type returns a value, so the binding is a copy and the write-back has nowhere to go: the source said \"mutate inside a scope\" and the program did nothing. Both backends compiled it and printed the old value (#1658). A user type can't take part in `with` yet; analysis.library-protocols proposes an `Access` conformance for that.",
                    "struct Cell { value: i64 }\nextend Cell {\n    func write(mutate self) -> i64 { return self.value }\n}\n\nmut c = Cell(value: 1)\nwith c.write() as v {      // error: `v` is a copy of the returned i64\n    v += 1\n}\n\n// fix: call it and bind the result\nlet v = c.write()\n// or change the value where it lives, inside a `mutate self` method\nc.bump()"),
                "E0933" => ("an atomic order the operation has no use for", Type,
                    "An order says which neighbouring reads and writes may not move past an atomic operation. A load only reads, so it has an acquire half and nothing else; a store only writes, so it has a release half. `Release` on a load or `Acquire` on a store asks for a guarantee the operation can't give, and running it as `Relaxed` would hide that the program meant something else (mem.atomics/AT6). `AcqRel` is for read-modify-writes. An order that arrives in a variable is checked when the operation runs, and a misfit panics.",
                    "ready.store(true, order: MemoryOrder.Acquire)   // error: a store has no acquire half\n// fix: the release half is the store's\nready.store(true, order: MemoryOrder.Release)"),
                "E0909" => ("a field read stored as a second owner", Ownership,
                    "Reading a field gives a view of storage the source still holds (mem.borrowing/S1). Handing that view to anything that owns what it holds — a field or a variable, a struct literal, a tuple, a variant payload, a `Heap`, a `take` parameter, a `push` — makes that an owner of it too, so one value ends up with two owners: a write through either is a write through both, and each one frees it. A `let` that names the view first changes nothing: `let tmp = src.items` is still the view.\n\nFrom a value the function owns (a local or a `take` parameter) the field moves out instead, and the rest stays usable (mem.ownership/O12). This error is for a source the function doesn't own outright: a borrowed parameter, a `mutate` parameter, an element a collection holds, a closure's capture. There, ask for the copy, and the cost shows.",
                    "func rebuild(src: Bag) -> Bag {\n    mut out = Bag(items: [])\n    out.items = src.items             // error: a view of `src.items`\n    // fix: a copy of its own\n    out.items = src.items.clone()\n    return out\n}"),
                "E0873" => ("a `mut` binding of a field that can't leave its value", Ownership,
                    "A `mut` binding of a non-Copy field owns what it reads, so the field moves out of its value and stays empty until it's assigned again (mem.ownership/O12). From a local or a `take` parameter that's fine. A borrowed parameter goes back to the caller whole, and so does a `mutate` one, unless the field is assigned again in the same block before anything else runs (mem.parameters/PM7); a capture, a `Heap`'s contents and a name that is itself a view have nothing of their own to give. There, write through the field where it lives, or buy a separate value with `.clone()` and the cost shows.",
                    "func fill(h: Holder) {\n    mut data = h.data         // error: `h` is borrowed, `h.data` can't leave it\n    data.push(1)\n}\n\n// fix: a copy of its own\nmut data = h.data.clone()\n\n// or take the holder, and the field with it\nfunc fill(take h: Holder) {\n    mut data = h.data\n    data.push(1)\n}"),
                "E0872" => ("a borrowed field returned to the caller", Ownership,
                    "A parameter without `take` is the caller's value on loan (mem.parameters/PM1), and reading a field of it produces a view that lives until the block ends (mem.borrowing/S1). S3 is the rule that says a view can't leave: returning one gives your caller a second name for storage the *first* caller still owns. For a `Vec` field that is literally the same buffer — a `push` through the returned value is a `push` into the struct, on both backends — and at the end whoever frees it second frees it twice. Return a copy, or declare `take` so the call site shows the value going.",
                    "extend Named {\n    func value(self) -> Vec<i64> {\n        return self.value       // error: hands out the caller's Vec\n    }\n}\n\n// fix: a copy, and the cost is visible\nfunc value(self) -> Vec<i64> { return self.value.clone() }\n\n// or say the value goes\nfunc into_value(take self) -> Vec<i64> { return self.value }"),
                "E0871" => ("a non-Copy element bound `mut` out of a collection", Ownership,
                    "A `let` of an element that isn't Copy (`let r = rows[i]`, `rows.get(i)!`, a pick) is a view of the element where it sits. It lasts until the block ends, and the collection can't change while it does (mem.borrowing/B2, S1, S5). `mut` asks for a second writable name for the same element, and a write through either would be a write through both. `with` scopes the exclusive access; `.clone()` asks for a separate value and shows the cost.",
                    "mut items = Vec<BigThing>.new()\nitems.push(BigThing(data: Vec.new()))\nmut x = items[0]        // error: `x` and `items[0]` are the same element\n\nlet x = items[0]        // fine: a view until the block ends\n// to change it, scope it\nwith items[0] as x { x.data.push(1) }\n// or pay for a copy\nmut x = items[0].clone()"),
                "E0869" => ("a later argument changes what an earlier one lent the call", Type,
                    "Arguments are lent to a call in the order they're written, a method's receiver first (mem.aliasing). So in `pair(x, bump(mutate x))` the first argument still holds `x` when the second changes it, and which `x` the first one sees would depend on when it's read. A method that changes its receiver is a change too: `pair(c.n, c.bump())`. Reading is fine, since every argument runs before the call does, so `v.push(v.len())` is allowed. Work out the changing argument first, or write it before the one that reads the place.",
                    "func bump(mutate n: i64) -> i64 { n = n + 1; return n }\n\nmut x = 1\npair(x, bump(mutate x))      // error\n\n// fix: change it first\npair(bump(mutate x), x)      // 22"),
                "E0870" => ("two arguments of one call reach the same storage", Type,
                    "Borrows are tracked at field granularity (mem.borrowing/F1, F2), so `f(mutate p.health, p.score)` is fine — the two arguments name different fields and never meet. F3 is the case where one path contains the other: `f(mutate p.health, p)` gives the callee a write to one field and a reference to the whole struct beside it, and inside the body those are two names for overlapping memory with nothing in the signature saying so. Pass the fields the callee needs, or take the whole value once and reach the fields through it.",
                    "func both(mutate a: i32, b: Player) -> i32 { return b.score }\n\nlet n = both(mutate p.health, p)   // error: `p` contains `p.health`\n\n// fix: name the fields\nfunc both(mutate a: i32, b: i32) -> i32 { return b }\nlet n = both(mutate p.health, p.score)"),
                "E0840" => ("resource discarded as a statement", Ownership,
                    "A resource-typed value (marked @resource, like `Handle` — conc.async/H1) came back from a call used as a bare statement, with nothing to bind it to. The value is produced and dropped in the same instant, before anything could consume it — the same leak `E0805` catches for a named binding that falls out of scope unconsumed, just with no name to point at.",
                    "using Multitasking {\n    spawn { work() }   // error: Handle dropped without join()/detach()\n}\n// fix: let h = spawn { work() }\n//      h.detach()"),
                // ─── Backfill: emitted by convert.rs, previously unexplained (#892) ───
                "E0211" => ("C header could not be parsed", Resolution,
                    "`import c` runs the built-in C parser over the header, and it handles standard C — not C++, and not compiler-specific extensions. A header that pulls in templates, `__attribute__` forms the parser doesn't know, or vendor builtins stops here. The way past it is to skip the header for those declarations and write the handful you need by hand: an `extern \"C\"` block declares the symbol and its signature directly, and nothing has to be parsed.",
                    "import c \"vendor/simd_intrin.h\"   // error: can't parse this header\n\n// fix: declare just what you call\nextern \"C\" {\n    func vendor_add(a: i32, b: i32) -> i32\n}"),
                "E0212" => ("module has no such symbol to import", Resolution,
                    "A selective import — `import time.Duration` — names one symbol out of one module, and the module doesn't export that name. Usually a typo or a name that moved. This used to be accepted at resolution and only failed much later, at code generation, with an error that pointed at generated code instead of at the import line.",
                    "import string.Builder      // error: `string` has no `Builder`\n// fix: import string.StringBuilder\n//      or import the whole module: import string"),
                "E0227" => ("package has no such public member", Resolution,
                    "`pkg.name` names something another package declares `public`. The package has nothing public by this name: usually a typo, or a name that moved. A declaration without `public` is reported separately, as private to its package (E0877).",
                    "import libpkg\n\nlet n = libpkg.twise(2)    // error: `libpkg` has no public `twise`\n// fix: libpkg.twice(2)"),
                "E0231" => ("name not in an imported C header", Resolution,
                    "`import c \"x.h\" as c` makes the header a package of its own, and `c.name` reaches what the translation produced. Either the header declares nothing by that name, or the translation skipped it: a function-like macro whose body isn't an expression, a type C has no Rask counterpart for. The note says which. `rask bindc x.h` prints what the header translates to.",
                    "import c \"point.h\" as c\n\nlet p = c.Pointt(x: 1)   // error: `c.Pointt` isn't in the imported header\n// fix: c.Point(x: 1)"),
                "E0228" => ("annotation only reachable through its package", Resolution,
                    "`import annpkg` brings in the package, not the names it declares, so a bare `@validate` finds nothing even though `annpkg` declares it. Name it through the package, or import it by name (structure.modules/IM1, type.annotations/AN5).",
                    "import annpkg\n\n@validate(max: 3)          // error: `@validate` is not in scope\n// fix: @annpkg.validate(max: 3)\n// or:  import annpkg.validate"),
                "E0213" => ("`extern` name already declared with a different signature", Resolution,
                    "An `extern` name is one symbol in the linked program, so two signatures for it can't both be right: calls through one of them would pass the wrong arguments. Two packages that both declare `labs` must agree on its signature. Match the existing declaration, or drop yours.",
                    "// pa/a.rk\npublic extern \"C\" func labs(x: i64) -> i64\n// pb/b.rk\npublic extern \"C\" func labs(x: i32) -> i64   // error: already declared as `(i64) -> i64`\n// fix: declare it the same way in both, or import it from one"),
                "E0332" => ("a method with `Self` in its signature called through an interface object", Interface,
                    "`as any Interface` erases the concrete type, and a method with `Self` in its signature has to name it (type.interfaces/TR2). Returning `Self` leaves the caller no type to put the result in. Taking a `Self` leaves nothing to check the argument against: two `any Equal` values could hold a `Point` and a `string`, so `a == b` on them is refused the same way. This is a property of the method, not of the call: the same method is fine on the concrete type, where `Self` is known. Call it before boxing, take a generic `T: Interface` instead, or split the interface if only some methods need erasing.",
                    "interface Shape { func scaled(self, k: f64) -> Self }\nlet s: any Shape = circle\nlet bigger = s.scaled(2.0)   // error: what type is the result?\n// fix: scale first, then erase\nlet bigger: any Shape = circle.scaled(2.0)\n\nfunc same(a: any Equal, b: any Equal) -> bool {\n    return a == b              // error: `b` may not be the same type as `a`\n}\n// fix: func same<T: Equal>(a: T, b: T) -> bool"),
                "E1004" => ("an `any` type whose interface has no method a box can call", Interface,
                    "A box has erased its concrete type, so a method with `Self` in its signature, or with type parameters of its own, has no vtable slot (type.interfaces/TR2). When that's every method the interface has, as with `Equal` and `Comparable`, the box can be moved and dropped and nothing else, so the type is refused wherever it's written. An interface that declares no methods at all is a marker and boxes fine.",
                    "func same(a: any Equal, b: any Equal) -> bool { … }   // error: `eq` takes `Self`\n// fix: one type for both sides\nfunc same<T: Equal>(a: T, b: T) -> bool { return a == b }"),
                "E1003" => ("`==` on a tuple or optional with a part that can't be compared", Type,
                    "A tuple, optional or result compares part by part, through each part's own `eq` (type.tuples/TU9). A part with no `eq` — a struct holding a closure, or an `any I` box, whose `eq` would take a `Self` the box has erased (type.interfaces/TR2) — leaves nothing to compare it with, so the whole comparison is refused.",
                    "let a: any Shape = Circle(r: 1.0) as any Shape\nlet b: any Shape = Circle(r: 1.0) as any Shape\nprintln((a, 1) == (b, 1))   // error: `any Shape` has no `eq`\n// fix: compare a key the interface can give\nprintln((a.key(), 1) == (b.key(), 1))"),
                "E0334" => ("public function is missing type annotations", Type,
                    "A public function's signature is its contract, so it's written out rather than inferred (struct.grouping/GC5). Inference still works inside the body, and on anything not `public` — the rule is about what callers can see. A caller reading the declaration should not have to read the body to learn what goes in and what comes out.",
                    "public func scale(v, k) {        // error: no types on `v`, `k`, or the return\n    return v * k\n}\n// fix: write the contract\npublic func scale(v: f64, k: f64) -> f64 {\n    return v * k\n}"),
                "E0337" => ("range step of zero", Type,
                    "A zero step never advances, so the loop would run forever without making progress (ctrl.ranges/SP3). A step's sign also picks the direction: positive counts up, negative counts down. Zero says neither.",
                    "for i in (0..10).step(0) { … }   // error: never advances\n// fix: `.step(2)` to count up by two, `.step(-1)` on a descending range"),
                "E0338" => ("malformed format template", Syntax,
                    "A string with `{…}` in it is a format template: each brace pair holds an expression, a positional `{0}`, or an empty `{}` that takes the next argument, optionally followed by `:spec`. An unclosed `{`, a spec that isn't one, an index past the arguments given, or `{}` mixed with `{0}` in one template has no single meaning, so it's rejected where the string is written. A literal brace is `\\{` or `\\}`; a raw string `r\"…\"` is not a template.",
                    "println(\"total: {\")          // error: unclosed `{`\n// fix: println(\"total: \\{\")\nformat(\"{} {0}\", a, b)          // error: mixes `{}` with `{0}`\n// fix: format(\"{0} {1}\", a, b)"),
                "E0916" => ("an assignment to something that isn't a place", Type,
                    "`=` and `+=` store into a place: a variable, a field, an element by index, or the target of a pointer. A method call, a function call or a literal is a value, with no storage of its own for the new value to land in, so `v.len() = 3` has no meaning.\n\nThe checker used to let these through, and each backend then failed in its own words — \"invalid assignment target\" on the interpreter, a lowering error natively.\n\nFor a `Shared`, `s.write() += 1` is reported as an inline access with nothing chained (E0339): the value is reached through `with s.write() as v { v += 1 }`.",
                    "mut items = Vec.from([1, 2])\nitems.len() = 3        // error: a method call isn't a place\n// fix: change the thing the call reads\nitems.push(3)"),
                "E0859" => ("dereferencing a pointer that may be absent", Type,
                    "`*p` where `p` is a `*T?`. The absent case is the null address, so the pointer has to be unwrapped first, with `??` or `if p? as q` (mem.unsafe/PT6).",
                    "let p = unsafe getenv(\"HOME\\0\".as_ptr())   // *u8?\nprintln(unsafe *p)          // error\n// fix\nlet q = p ?? return\nprintln(unsafe *q)"),
                "E0937" => ("value C's `...` can't take", Type,
                    "A C variadic function reads each argument after its fixed ones as whatever type its format string or protocol says, so only plain numbers, `bool` and raw pointers can go there. They're passed with C's default promotions: integers narrower than `int` widen to `int`, and `f32` to `f64`.",
                    "unsafe c.printf(fmt.as_ptr(), \"hi\")          // error: a string\nunsafe c.printf(fmt.as_ptr(), s.as_ptr())     // fix: a C string's pointer"),
                "E0936" => ("capturing closure handed to C as a function pointer", Type,
                    "C calls a function pointer with only the arguments its signature lists, so a closure behind one has nowhere to find what it captured (struct.c-interop/CB6). A C API that hands a context pointer back to its callback (a `void *userdata` beside the function pointer) takes a capturing closure: the binding marks that pair with `@context`, and the closure travels as the context (CB3).",
                    "let k = 3\nunsafe c.call_cb(|a, b| a * k, 1, 2)   // error: captures `k`"),
                "E1001" => ("Rask closure type in a C signature", Type,
                    "C passes a function as a bare code address, `*func(...)` in Rask (struct.c-interop/TM2). A `func(...)` is a Rask closure: the address of a block that holds its code and what it captured, which C would jump into as if it were code. A parameter, a result, or a struct field that crosses to C has to be the function pointer; an `extern \"C\" func` or a closure that captures nothing passes as one (CB1, CB2).",
                    "extern \"C\" func k_call(f: func(i64) -> i64) -> i64     // error\nextern \"C\" func k_call(f: *func(i64) -> i64) -> i64    // fix"),
                "E1041" => ("an opaque C type used by value", Type,
                    "`extern \"C\" struct Name` declares a C type Rask knows only by name: no size, no fields. A value of it can't be laid out, so it may only appear behind a pointer, `*Name` (struct.c-interop/CI2). That covers a field, a parameter or result, a local, a container's element, and `read()` through a `*Name`. A struct held this way used to be laid out without the opaque part, and C wrote past its end.\n\n`rask bindc` makes a C type opaque when Rask can't write its layout, and makes whatever holds it by value opaque too, so bound code meets this only through hand-written declarations.",
                    "extern \"C\" struct Handle\n@layout(C)\nstruct Conn { h: Handle }     // error\n@layout(C)\nstruct Conn { h: *Handle }    // fix"),
                "E1040" => ("a struct aligned past 16 bytes passed to C by value", Type,
                    "C passes an argument on the stack when it doesn't fit in registers, and the stack is only aligned to 16 bytes. For a struct aligned to more (`@align(32)`, or a field's `@align(64)`), GCC and Clang disagree on where it goes, so no one placement matches every C library (struct.c-interop/TM9). Rask refuses it in the signature: an `extern \"C\" func` parameter, a parameter of a C-convention function, or a parameter of a callback type in one.\n\nPass a pointer instead. A result aligned past 16 bytes is fine: it goes in memory the caller lends, the same for every compiler.",
                    "@layout(C)\n@align(32)\nstruct Block { a: u64 }\nextern \"C\" func fill(b: Block)     // error\nextern \"C\" func fill(b: *Block)    // fix"),
                "E0935" => ("Rask function handed to C as a function pointer", Type,
                    "C calls a function pointer with C's calling convention, and a panic inside it would unwind through C's frames. An `extern \"C\" func` with a body is entered the C way and stops a panic at the boundary, so that's what C can be handed (struct.c-interop/CB1). A closure that captures nothing works too; one that captures needs the C API's context pointer (CB3).",
                    "func less(a: c_int, b: c_int) -> c_int { return a - b }\nunsafe c.call_cb(less, 1, 2)   // error\nextern \"C\" func less(a: c_int, b: c_int) -> c_int { return a - b }   // fix"),
                "E0934" => ("union member that owns memory", Type,
                    "Every member of a union is plain data: numbers, `bool`, `char`, raw pointers, fixed arrays of those, structs made only of those, and other unions (struct.c-interop/TM8). A union doesn't record which member is live, so a `string` or `Vec` member could never be released correctly: dropping the union can't know whether the bytes are a string or an integer.",
                    "union Value { n: i64, s: string }  // error: `s` owns its buffer\nunion Value { n: i64, p: *u8 }     // fix: hold a pointer and own the string elsewhere"),
                "E0949" => ("a match arm that never runs", Type,
                    "Arms are tried top to bottom and the first that matches wins, so an arm after a catch-all, or a second unguarded test of a variant an earlier arm already tested, can never run. A bare name that isn't a variant binds, which makes a misspelt variant a catch-all: everything below it goes dead. Delete the arm or move it up.",
                    "match shape {\n    Circle => 1\n    Sqare => 2      // binds: matches everything left\n    Dot => 3        // error: never runs\n}"),
                "E0948" => ("a linear value written over before it's consumed", Ownership,
                    "A `@resource` or a `Heap` has to be consumed exactly once. Assigning a new value to the binding while the old one is still owed drops the old one unconsumed. Consume it first, then assign.",
                    "mut c = Conn.open(1)\nc = Conn.open(2)        // error: the first is never closed\n// fix\nc.close()\nc = Conn.open(2)"),
                "E0995" => ("a block-bodied closure's last value, not returned", Type,
                    "A closure with an expression body (`|x| x * 2`) returns that expression. A closure with a `{ }` body is statements, like a function's body, and gives its result only through `return`. A value left as its last statement would be thrown away, so it is refused unless the closure's slot wants nothing back.",
                    "let double = |x| {\n    x * 2            // error\n}\n// fix\nlet double = |x| {\n    return x * 2\n}"),
                "E0947" => ("an `if` without `else` used for a value", Type,
                    "With no `else`, an `if` has nothing to be when its condition is false, so it is a statement and its type is `void`. A then-branch that produces a value needs the other branch written.",
                    "let a = if ready { 1 }            // error\n// fix\nlet a = if ready { 1 } else { 0 }"),
                "E0970" => ("`break` with a value out of a `comptime for`", Resolution,
                    "In a `comptime for` body, `break` stops the comptime loop and `continue` goes on to the next item (ctrl.comptime/CT70). The loop is written out once per item before the program runs, so there is nothing for a value to become: set a variable, then `break`.",
                    "comptime for f in reflect.fields<T>() {\n    if v.(f.name) == 0 { break 5 }   // error: no value to give\n}"),
                "E0969" => ("a template that couldn't be written out for an instance", Type,
                    "A generic function with a `comptime for` is written out as a plain function for each instance the program uses (ctrl.comptime/CT50). Writing one out needs every fact the loop reads to be known for that instance: `reflect.fields<T>()` needs `T` to be a struct, for instance.",
                    "func names<T>() -> Vec<string> { … comptime for f in reflect.fields<T>() … }\nnames<i64>()        // error: `i64` has no fields to walk"),
                "E0968" => ("a type parameter named like a declared type", Type,
                    "A declared type parameter can't reuse the name of a type the program declares: in `func f<Meters>(m: Meters)` with a `struct Meters`, every `Meters` in the body could mean either. Rename the parameter. A stdlib type's name is fine, since the program never wrote that type.",
                    "struct Meters { v: i64 }\nfunc f<Meters>(m: Meters) { }   // error\n// fix\nfunc f<Unit>(m: Unit) { }"),
                "E0967" => ("a method that takes `self` called on a type", Type,
                    "A method declared with `self` works on one value of its type. Calling it through the type, or through a type parameter, gives it no value to work on. Call it on a value; a function the type provides without a value is declared without `self`.",
                    "let m = Meters(v: 1.0)\nMeters.show()                // error: `show` takes `self`\n// fix\nm.show()"),
                "E0946" => ("a static method called on a value", Type,
                    "A method declared without `self` belongs to the type, not to a value of it. Calling it through a value suggests the value is used, and it isn't. Call it through the type.",
                    "let p = Point.origin()\nlet q = p.origin()          // error: `origin` takes no `self`\n// fix\nlet q = Point.origin()"),
                "E0945" => ("a range over something that doesn't count", Type,
                    "`a..b` steps from `a` toward `b`, so its bounds have to be numbers or chars. A range of strings has no next value to step to.",
                    "for s in \"a\"..\"z\" { … }     // error\n// fix\nfor c in 'a'..='z' { … }"),
                "E0944" => ("an exit started from inside `ensure`", Type,
                    "An `ensure` body runs as its block leaves, after the way out has been chosen. A `return` there would replace the value already being returned, and a `break` or `continue` aimed past the `ensure` would leave the rest of the cleanup unrun. Loops opened inside the body can still `break` out of themselves.",
                    "loop {\n    ensure { break }          // error\n    work()\n}\n// fix: decide the exit outside\nloop {\n    ensure log(\"done\")\n    if work() { break }\n}"),
                "E0943" => ("a destructure with the wrong number of names", Type,
                    "`let (a, b) = t` and `for (a, b) in xs` name every position of a tuple. With fewer names a value would vanish without a word; with more, a name would have nothing to hold. Use `_` for a position you don't need.",
                    "let (a, b) = (1, 2, 3)      // error: three values, two names\n// fix\nlet (a, b, _) = (1, 2, 3)"),
                "E0942" => ("an entry point the runtime can't call", Type,
                    "`main` (or an `@entry` function) is called by the runtime, which has nothing to pass and does nothing with a returned value but report an error. So it takes no parameters, and returns nothing or `void or E`. The command line is `os.args()`.",
                    "func main(n: i64) { … }          // error: who passes `n`?\nfunc main() -> i64 { … }         // error: who reads it?\n// fix\nfunc main() -> void or Error {\n    let args = os.args()\n    …\n}"),
                "E0941" => ("a field given two values", Type,
                    "A struct or variant literal names the same field twice. Only one value could be stored, so the other is a mistake.",
                    "Point(x: 1, x: 2, y: 3)     // error: `x` twice\n// fix\nPoint(x: 1, y: 3)"),
                "E0974" => ("a literal pattern on a type built from literals", Type,
                    "A type implementing `FromLiteral` builds a literal of itself while compiling (type.primitives/L9), so `0` in a `Fixed` slot is whatever `Fixed.from_literal(0)` returns, not the number 0. A `match` pattern compares bits and never runs the conversion, so a literal arm on such a type can't mean what it says. A guard compares with `==`, which does.",
                    "match x {\n    0 => …              // error\n    _ if x == 0 => …    // fine\n}"),
                "E0973" => ("a call more than one conformance's method takes", Type,
                    "A type conforming to one generic interface more than once has one method per conformance, and a call's argument types pick which (type.generics/GT7). These arguments fit more than one — usually because one of them has no type of its own yet, like `none` or an empty `Vec.new()`.",
                    "sink.feed(none)                 // error: Html? or Json?\nlet k: Html? = none\nsink.feed(k)                    // fine"),
                "E0972" => ("no conformance's method takes these arguments", Type,
                    "A type conforming to one generic interface more than once — `Render<Html>` and `Render<Json>` — has one `render` per conformance, and a call's argument types pick which (type.generics/GT7). None of them takes the arguments given.",
                    "report.render(Html(…))     // fine: Render<Html>\nreport.render(\"text\")      // error: no Render<string>"),
                "E0971" => ("a literal conversion that isn't `comptime`", Type,
                    "`from_literal` builds a literal of its type (type.primitives/L9). The literal is computed while compiling, so the binary holds the constant and the conversion never runs; that needs a `comptime func`.",
                    "Fixed implements FromLiteral<f64> {\n    func from_literal(value: f64) -> Fixed { … }           // error\n}\n// fix\nFixed implements FromLiteral<f64> {\n    comptime func from_literal(value: f64) -> Fixed { … }\n}"),
                "E0420" => ("a struct pattern on a two-branch value", Type,
                    "A struct's pattern, `Circle(r)`, takes a struct apart. A `Circle or Fail` is a choice between two types, so the pattern can't apply until a type pattern has picked the branch: `s is Circle as c`, then `c.r`.",
                    "func mk() -> Circle or Fail { … }\nif mk() is Circle(r) { … }          // error\nif mk() is Circle as c { use(c.r) }  // fine"),
                "E0954" => ("pattern names a variant the value can't be", Type,
                    "A `match` arm or `is` test names a variant of another enum, or one the scrutinee's enum doesn't declare. It could never match.",
                    "enum Color { Red, Green }\nenum Size { Big, Small }\nmatch c {\n    Size.Big => …        // error: `c` is a `Color`\n    Color.Blue => …      // error: `Color` has no `Blue`\n}"),
                "E0939" => ("`&` on a value with no storage", Type,
                    "`&x` is the raw address of `x`, for handing to C (mem.unsafe). Only storage has an address: a variable, or a field or element of one. Put a computed value in a variable first.",
                    "unsafe c.SDL_GetWindowSize(w, &width, &height)   // fine\nlet p = &(a + b)                                  // error: nothing stores `a + b`"),
                "E0940" => ("a C macro called with what it can't take", Type,
                    "A function-like macro from a header is callable from Rask when its body is arithmetic (struct.c-interop/PP4). It has no types of its own: each call types the body from its arguments by C's rules (integer promotion, the usual arithmetic conversions), and the result is the Rask number that C type is. So the arguments have to be numbers, and a macro that reads a field, calls a function, takes a variable number of arguments or hands back a pointer can't be called; its declaration says which.",
                    "let ms = c.SDL_NS_TO_MS(elapsed)          // fine: a u64 in, a u64 out\nlet locked = c.SDL_MUSTLOCK(surface)     // error: the macro reads `->flags`\n// fix: write it out in the wrapper\nlet locked = unsafe surface.flags & c.SDL_SURFACE_LOCK_NEEDED != 0"),
                "E0938" => ("union built from other than one member", Type,
                    "A union holds one member at a time, so it's built from exactly one: the one that's live (mem.unsafe/UN1). Naming none leaves nothing to read; naming two writes the same bytes twice and keeps the last.",
                    "union Bits { i: i32, f: f32 }\nlet b = Bits(i: 1, f: 2.0)  // error: pick one\nlet b = Bits(f: 2.0)        // fix"),
                "E0932" => ("`unsafe` on a conformance nothing relies on", Type,
                    "`unsafe T implements I` is for an `unsafe interface`: one whose contract unsafe code elsewhere relies on and the compiler can't check (mem.unsafe/UT1). On an ordinary interface, or on a plain `extend`, there's no such contract, so the word would promise nothing (UT3). Mark the methods that need it `unsafe func` instead.",
                    "interface Shape { func area(self) -> f64 }\nunsafe Circle implements Shape { … }   // error: Shape isn't unsafe\n// fix\nCircle implements Shape { … }"),
                "E0931" => ("writing through a pointer into a held place", Ownership,
                    "A `with` block or `for mutate` loop holds a place in a collection, and while it does that binding is the one name that may change it. A write through a raw pointer into the same collection lands under the binding, and is lost when the binding writes back or overwrites what it holds (mem.unsafe/PT4).",
                    "let p = unsafe xs.as_ptr()\nwith xs[0] as first {\n    unsafe { *p = 9 }   // error: `first` holds xs[0]\n    first += 1\n}"),
                "E0930" => ("a pointer into this frame leaving it", Ownership,
                    "A raw pointer doesn't keep what it points into alive. One taken from a value this function owns is good until the function returns, so it can't be returned, stored into a parameter's field, or sent to a task (mem.unsafe/PT2). A pointer into a parameter the function only borrows may be returned: what it points into is the caller's.",
                    "func data() -> *i32 {\n    let xs: Vec<i32> = [1, 2]\n    return unsafe xs.as_ptr()   // error: xs is freed on return\n}"),
                "E0929" => ("a pointer used after what it points into changed", Ownership,
                    "A call that answers a raw pointer answers one into the arguments it borrows: `xs.as_ptr()` points into `xs`. After `xs` changes size (its buffer may move), moves, is replaced or goes out of scope, the pointer points at freed or stale memory, so using it is an error (mem.unsafe/PT3).",
                    "let p = unsafe xs.as_ptr()\nxs.push(4)              // may move xs's buffer\nprintln(unsafe *p)      // error\n// fix: take the pointer again\nlet q = unsafe xs.as_ptr()"),
                "E0928" => ("a rack node deleted while a `with` or `for mutate` holds part of it", Ownership,
                    "`with a.items[0] as x` and `for mutate x in a.items`, where `a` is a link, hold a place inside the node `a` names. Deleting that node frees its fields while the block or loop is still using one. A delete that picks its own nodes (`clear`, a `deleting` call) may take that node too. Deleting a different node is fine: nodes never move (mem.racks/RK1, mem.borrowing/W2).",
                    "with a.items[0] as first {\n    r.delete(a)       // error: frees the node `first` lives in\n}\n// fix: delete after the block\nwith a.items[0] as first { use(first) }\nr.delete(a)"),
                "E1000" => ("a delete that can remove a container entry a `with`, a `for mutate` or a call holds", Ownership,
                    "A container entry that is a link, or holds a plain one (`Vec<(i64, Link<T>)>`), is removed when its node is deleted (mem.racks/RK15). So inside `with es[1] as e` or `for mutate e in es`, any delete into that rack might remove the entry `e` lives in while the block is still using it. The compiler can't tell which node an entry links to, so it refuses every delete into the rack until the block ends. Update in the `for mutate`, then delete in a second, plain `for` loop.\n\nA call given the entry as `mutate es[1]` is refused the same way when it's also given the rack to write, or a link to delete: the call could remove the entry it's writing to. Where the compiler can't see the rack (the call reaches it through a `Vec<Rack<T>>`), the delete panics instead.",
                    "with es[1] as e {\n    r.delete(b)       // error: may remove `e` from `es`\n}\n// fix: delete after the block\nwith es[1] as e { use(e) }\nr.delete(b)"),
                "E0927" => ("generic instantiation that never ends", Type,
                    "Native code compiles one copy of a generic function per set of type arguments. If each copy calls the function with a bigger type (`nest<T>` calling `nest<Vec<T>>`), the copies never run out, so compilation stops once a chain of instantiations passes 64 levels and shows where it starts (ctrl.comptime/CT68). The interpreter runs such a program, because it makes no copies.\n\nRecurse at the same type, or carry the varying part as a value.",
                    "func nest<T>(x: T, n: i32) -> i32 {\n    let v: Vec<T> = Vec.new()\n    return nest(v, n - 1)      // error: nest<Vec<T>>, nest<Vec<Vec<T>>>, …\n}"),
                "E0925" => ("a `Shared` that can hold itself", Type,
                    "A `Shared` is refcounted, and a struct may hold one. If a box's payload can hold a box of the same type again, directly or through further boxes, two of them can point at each other, and a refcount can't see that: both counts stay above zero after the last outside name dies, and neither is ever freed (conc.sync/SH10).\n\nRask has one place for values that point at each other: a rack. Put the nodes in a `Rack<T>`, make the edges `Link<T>?` fields, and share the rack in one box.",
                    "struct Node { next: Shared<Node>? }     // error: a Node's box can hold a Node\n// fix: nodes in a rack, the rack in one box\nstruct Node { next: Link<Node>? }\nlet graph = Shared.new(Rack.new())"),
                "E0917" => ("`clone` on a value consumed exactly once", Type,
                    "A `@resource` value or a `Heap` has to be consumed exactly once (mem.linear). A clone would make two of them, and one would be closed twice or never. A `Shared` holding such a value is single-owner for the same reason: cloning it would hand the value to two places that could each `take` it.\n\nPass the value on, or borrow it.",
                    "let f = fs.open(\"a.txt\")\nlet g = f.clone()         // error: two obligations for one file\n// fix: pass `f` itself, or borrow it\nread_header(f)"),
                "E0965" => ("`clone` on a value holding a handle that can't be copied", Type,
                    "Some stdlib types are a pointer to state the runtime owns and frees: `Random`, `Atomic<T>`, `cstring`, `Staged<T>`. They have no `clone`, so neither does anything holding one — a `Vec<Random>`, a struct with an `Atomic` field. A clone would copy the pointer, and the copy and the original would both free the same block.\n\nAn `any I` box is the same: a `Vec<any Shape>` copy would share each boxed value, so a change through one copy shows in the other.\n\nMove the value, or borrow it.",
                    "let rngs: Vec<Random> = make_rngs()\nlet copy = rngs.clone()      // error: two owners of each Random\n// fix: borrow `rngs`, or move it"),
                "E1027" => ("dropping a box that still holds a value that must be consumed", Ownership,
                    "There are no destructors, so `drop(h)` on a `Heap<T>` can't consume a `@resource` still in it (RC5). Move the value out first with `mut c = *h` and consume it; `drop(h)` then frees the empty box. The check follows every path: a box emptied on one branch and refilled or left full on another is still refused.",
                    "let h = Heap(Tok(id: 1))\ndrop(h)                     // error: the Tok is still in it\n// fix:\nmut t = *h\ndrop(h)\nt.done()"),
                "E1028" => ("a value that moves, copied out by `read()`", Ownership,
                    "`p.read()` copies the value at `p` and leaves it there. That is only sound for a type that copies: numbers, strings, pointers, `@copies` types. A `Vec`, a `Heap`, or a struct holding one owns a block, and the copy and the value still at `p` would both free it.\n\nTake the value out with `p.replace(v)`, which leaves another in its place, copy it with `(unsafe *p).clone()`, or use it where it lies through the pointer. `*p` used as an owned value is E1029.",
                    "func count(p: *Vec<i64>) -> usize {\n    let v = unsafe p.read()     // error: two owners of one buffer\n    // fix: use it where it lies\n    return unsafe p.len()\n}"),
                "E1029" => ("a value that moves, taken from behind a pointer", Ownership,
                    "`*p` names the value where it lies; it doesn't take it. Used as an owned value (handed to a `take` parameter as in `ns.push(unsafe *p)`, returned, stored, or bound with `mut`), it would leave the value at `p` and make a second owner of it. The same goes for a part of it: `(unsafe *p).tags`, an element, a payload matched out. A type that copies (numbers, strings, pointers, `@copies` types) is fine; a `Vec`, a `Heap`, or a struct holding one would be freed twice.\n\nTake it out with `p.replace(v)`, which leaves another in its place, copy it with `(unsafe *p).clone()`, or use it where it lies. A `read()` of such a type is E1028.",
                    "func first(p: *Vec<string>) -> Vec<string> {\n    return unsafe *p            // error: the Vec at `p` would have two owners\n    // fix: copy it\n    return (unsafe *p).clone()\n}"),
                "E1030" => ("an `if` or `match` that borrows on one path and owns on another", Ownership,
                    "Each arm of an `if` or `match` gives the expression its value. When one arm reads a part something else still holds (`c[0]`, `p.a`) and another makes a new value (`mk(7)`), whatever takes the result would borrow it on one path and own it on the other. Nothing at run time records which arm ran, so nothing could know whether to free it.\n\nCopy the part in its arm (`c[0].clone()`) so every path gives a value of its own, or keep the new value under its own name.",
                    "let x = if k == 1 { c[0] } else { mk(7) }   // error\n// fix: every arm gives its own value\nlet x = if k == 1 { c[0].clone() } else { mk(7) }"),
                "E1033" => ("`staged()` on a payload that can't be cloned", Type,
                    "`with s.staged() as v` edits a clone of the payload taken when the block starts, and moves it into the box when the block exits; a panic throws the clone away and leaves the box as it was (conc.sync/ST1–ST3). A payload holding a `Rack`, a file or a resource has no clone, so the copy would share it, and the commit would free it while the copy still held it.\n\nUse `write()`, which edits the payload where it sits.",
                    "struct World { nodes: Rack<Node>, tick: i64 }\nlet w = Shared.mutex(World(...))\nwith w.staged() as x { x.tick += 1 }   // error: a `Rack` can't be cloned\n// fix\nwith w.write() as x { x.tick += 1 }"),
                "E1037" => ("module consts whose initializers read each other", Resolution,
                    "Module consts are initialized before `main` starts, each after every const its initializer reads, directly or through a function it calls. Declaration order doesn't matter. Two consts that read each other have no order that works: whichever ran first would read the other's slot before it holds anything.\n\nBreak the loop: compute one of them from neither, or make it a function that builds the value when called.",
                    "func half() -> i64 { return B / 2 }\nconst A = half()        // error: `A` reads `B` through `half`\nconst B = A + 1         // ...and `B` reads `A`\n// fix: give one of them a start that reads neither\nconst B = 11"),
                "E1038" => ("type argument of the wrong kind", Type,
                    "A generic declares each parameter as a type (`T`) or as a `comptime` length (`comptime N: usize`). A written argument has to match: a type where the parameter stands for a type, a number or a length parameter where it stands for a length.",
                    "struct Buf<T, comptime N: usize> { items: [T; N] }\nlet b: Buf<i64, i64> = ...   // error: `N` is a length, `i64` is a type\n// fix: let b: Buf<i64, 4> = ..."),
                "E1016" => ("`clone` on a struct or enum that has none", Type,
                    "A struct or enum derives `clone` when every field (or variant payload) can be cloned, and a type can write its own `func clone(self) -> Self`. One with neither has no `clone`: calling it would copy the value's bytes, and the copy would share the original's `Vec`s and strings.\n\nWrite the `clone` the type should have, or move the value.",
                    "struct Conn { sock: Socket, log: Vec<string> }\nlet c2 = c.clone()          // error: a `Socket` can't be cloned\n// fix: move `c`, or write\nextend Conn {\n    func clone(self) -> Conn { … }\n}"),
                "E1021" => ("an array changed while a `[T]` cut from it was still in use", Ownership,
                    "A `[T]` is a window onto another array's elements: it holds where they start and how many there are, and owns none of them. Until the window's last use, the array it was cut from isn't resized, moved, replaced or freed, since any of those can move or free the elements the window points at (type.arrays/AR5). Finish with the window first, or cut it again after the change.",
                    "mut v: Vec<i64> = [1, 2, 3]\nlet s = v[..2]\nv.push(4)          // may move v's elements\nprintln(s[0])      // error: `s` still views `v`\n// fix: cut again after the push\nlet t = v[..2]"),
                "E1022" => ("a `[T]` outliving the array it was cut from", Ownership,
                    "A `[T]` doesn't own its elements, so it can't outlive the array they live in (type.arrays/AR4). One cut from a variable this function owns can't be returned, stored into a parameter, or sent to a task: the variable is freed when the function returns. One cut from a parameter can be returned, because the caller still has the array.",
                    "func head() -> [i64] {\n    let v: Vec<i64> = [1, 2, 3]\n    return v[..2]        // error: v is freed on return\n}\n// fix: cut from a parameter\nfunc head(v: Vec<i64>) -> [i64] {\n    return v[..2]\n}"),
                "E1023" => ("a write through a read-only `[T]`", Ownership,
                    "A `[T]` bound with `let`, passed to a plain parameter or held in a value only reads its elements (type.arrays/AR4). Several can view one array at once, so a write through one would change what the others see. Write through the array the view was cut from, or take a `mutate` `[T]` parameter.",
                    "mut v: Vec<i64> = [1, 2, 3]\nlet s = v[..2]\ns[0] = 9              // error: `s` only reads\nfor mutate x in s { } // error, the same\n// fix: write the array itself\nv[0] = 9"),
                "E1024" => ("a `[T]` parameter marked `take`", Ownership,
                    "A `take` parameter may keep what it's given past the call, and a `[T]` lives only as long as the array it was cut from, so a `[T]` can't be taken (type.arrays/AR4). Read the elements with a plain parameter, write them with `mutate`, or take the `Vec<T>` itself to own them.",
                    "func keep(take xs: [i64]) { … }    // error: nothing to own\n// fix: own the Vec\nfunc keep(take xs: Vec<i64>) { … }"),
                "E1034" => ("a `[T]` pointed at other elements", Ownership,
                    "A writable `[T]` (a `mutate` parameter or a `with` binding) is a window onto elements its owner lent for one call or one block (type.arrays/AR6, AR7). `xs = other` would point the window somewhere else, and the owner would no longer know which of its elements are being written. Write the elements one by one, or cut a new view with `with`.",
                    "func fill(mutate xs: [i64], ys: [i64]) {\n    xs = ys                  // error\n    // fix: copy the elements\n    for i in 0..xs.len() { xs[i] = ys[i] }\n}"),
                "E1035" => ("an array used inside `with` while a cut of it is bound", Ownership,
                    "`with v[a..b] as part { … }` lends those elements of `v` to `part` for the block (type.arrays/AR7). Inside it `v` is reached only through its bindings, so nothing else can write or resize the elements `part` is writing. `v.len()` is fine: nothing in the block can change it.",
                    "mut v: Vec<i64> = [1, 2, 3, 4]\nwith v[..2] as left {\n    left[0] = v[3]     // error: `v` is lent to `left`\n}\n// fix: read it before the block\nlet last = v[3]\nwith v[..2] as left { left[0] = last }"),
                "E1036" => ("a call writes an array through one argument while another reads it", Ownership,
                    "A `mutate` argument lets the callee write those elements while it runs. Another argument that holds a `[T]` into the same array (a struct field, a tuple, a closure's capture) would see them change under a view the callee was told is read-only, and a closure argument that grows the array would leave the `mutate` view pointing at freed memory (type.arrays/AR5, AR8). Pass the `[T]` as its own argument, where it's compared with the `mutate` one when the call runs, or read what you need before the call.",
                    "struct Holder { r: [i64] }\nfunc f(mutate xs: [i64], h: Holder) { … }\n\nmut v: Vec<i64> = [1, 2, 3]\nf(mutate v[..], Holder(r: v[0..1]))   // error: `h.r` reads what `xs` writes\n// fix: copy it out first\nlet first = v[0]"),
                "E1002" => ("a generic body copies a value, and a call makes it one that can't be copied", Type,
                    "A generic body may clone a `T`, or copy a `Vec<T>`'s elements with `chunks` or `push_all`. The body can't know what `T` will be, so each call that fixes `T` is checked instead. One that makes `T` an `any I` box whose interface declares no `clone`, or a handle the runtime frees (`Random`, `Atomic<T>`), is this error (type.interfaces/TR11, type.generics/G6). It's reported at the call and points at the copy inside, through as many generic calls as it took to get there.\n\nThe same rule without a generic in the way is E0965.",
                    "func dup<T>(v: Vec<T>) -> Vec<T> {\n    return v.clone()\n}\n\nlet shapes: Vec<any Shape> = make_shapes()\nlet copy = dup(shapes)     // error: the copy would share each boxed shape\n// fix: move or borrow the Vec, or give the interface a `clone`"),
                "E0918" => ("`take` on a `Shared` whose value isn't consumed exactly once", Type,
                    "`take` empties the box and gives back what it held. That's only sound for the last handle, and a `Shared` is guaranteed to be the last one only when its value is linear (a `@resource` or `Heap`), since those boxes can't be cloned (conc.sync/SH9). Any other `Shared` may have clones still reading it.\n\n`replace(new)` swaps a value out and leaves one behind; `get()` copies it.",
                    "let s = Shared.new(Vec.from([1, 2]))\nlet items = s.take()       // error: another handle might still read `s`\n// fix:\nlet items = s.replace(Vec.new())"),
                "E0920" => ("a generic `take` called with a value that isn't consumed exactly once", Ownership,
                    "A generic body may `take` a `Shared<T>`. It can't know whether `T` is a resource, so each call that fixes `T` is checked instead, and one that makes it an integer, a string or any other ordinary value is this error (conc.sync/SH9). It's reported at the call and points at the `take` inside, through as many generic calls as it took to get there.\n\nThe same rule without a generic in the way is E0918.",
                    "func unbox<T>(take s: Shared<T>) -> T {\n    return s.take()\n}\n\nlet n = unbox(Shared.new(5))   // error: `T` = `i32`, and `unbox` empties the box\n// fix: use `replace` in the body if any `T` should work"),
                "E0339" => ("`.read()`/`.write()` with nothing chained onto it", Type,
                    "Taking a lock on a `Shared` is expression-scoped: the lock is held for the chain it appears in and released at the end of it (mem.borrowing/E5). On its own, with no field access after it, the lock is taken and dropped in the same instant and the value goes nowhere. Chain a field to read one thing, or use `with` when you need several statements under the lock — that form holds it for the block.",
                    "counter.write()             // error: locks, then immediately unlocks\n// fix (one field): counter.write().hits = 0\n// fix (several statements):\nwith counter.write() as c {\n    c.hits = 0\n    c.last = now()\n}"),
                "E0348" => ("`Some(...)`/`Ok(...)`/`Err(...)` used as a constructor", Type,
                    "Rask has no wrapper constructors. A `T?` is built by writing the value or `none`, and a `T or E` by returning either side — the wrapping happens at the `return`, from the signature (type.optionals/OPT2, type.errors/ER2). There is nothing to call, which is the point: no name to import, no distinction between a `T` and a wrapped `T` at the call site.",
                    "return Some(user)     // error: `Some` isn't callable\nreturn Ok(user)       // error: `Ok` isn't callable\n// fix: just return the value — the signature says which branch it is\nreturn user"),
                "E0349" => ("stdlib function declared but not implemented", Type,
                    "The stdlib declares this function so the API can be referenced, and marks it `@unimplemented` because neither backend has a body for it yet. It's caught at the call rather than at run time, where it would crash or behave differently on the two backends.",
                    "let v = json.to_value(x)    // error: `@unimplemented`\n// fix: use an implemented alternative, or implement it in stdlib/"),
                "E0350" => ("`Some`/`None`/`Ok`/`Err` used as a pattern", Type,
                    "The same rule as E0348, on the pattern side: optionals and results have no variant names to match, so there is nothing for `Some(v)` to destructure (type.optionals/OPT2, type.errors/ER2). Presence and absence are operators; a result's error arms are matched by their actual error types.",
                    "if r is Ok(v) { … }              // error: `Ok` isn't a pattern\n// fix: operators for presence\nif r? as v { … }\n// fix: the real error type for the failure arm\nif r is ParseError as e { … }"),
                "E0362" => ("`try` on a value that can both fail and be absent", Type,
                    "A `T? or E` has two ways to leave the function and `try` only handles one, so which one it means would be a guess (type.errors/ER47, ER16b). Say both: `try` sends the error up, and `??` answers the absence here. The order reads left to right — propagate the failure, then deal with the miss.",
                    "let cfg = try load()          // error: error, or absence?\n// fix: one answer for each\nlet cfg = try load() ?? default_config()\nlet cfg = try load() ?? return none"),
                "E0363" => ("`catch` on an optional", Type,
                    "`catch` binds or drops an error, and an absence isn't one — `none` carries nothing to bind (type.errors/ER14). The fallbacks are split by shape on purpose: `??` for a miss, `catch` for a failure. Reaching for `catch` here usually means the value is more optional than you thought.",
                    "let port = read_port() catch _ => 8080   // error: nothing to catch\n// fix: `??` is the optional's fallback\nlet port = read_port() ?? 8080"),
                "E0366" => ("`take` on a `let` binding", Type,
                    "`take slot` moves the payload out and writes `none` back (type.optionals/OPT32) — that second half is a mutation, so the place has to be writable. A `let` isn't. If you only want to read the value and leave it there, drop the `take`.",
                    "let pending: Request? = …\nlet req = take pending    // error: `pending` isn't writable\n// fix: mut pending: Request? = …\n// or, if it should stay: let req = pending"),
                "E0367" => ("method call on a `T?` or `T or E`", Type,
                    "The wrapper shapes are operator-only: one spelling per job, and the right-hand side stays lazy by construction (std.stdlib/api-design SD4). So there is no `unwrap`, `expect`, `ok_or` or `and_then` to call — `x!` forces, `??` supplies a fallback, `x?.field` reaches through, `catch` handles a failure. Reaching for a method here is usually Rust muscle memory; the operator for the same job is shorter.",
                    "let n = maybe_count.unwrap_or(0)    // error: no methods on `i64?`\n// fix: the operator that does that job\nlet n = maybe_count ?? 0"),
                "E0368" => ("`?` on a result", Type,
                    "`?` asks whether a value is there, and a result answers a different question: it succeeded or it failed, and the failure carries an error (type.errors/ER12). Treating it as presence would step over that error without naming it. Test the failure with `is`, or handle it with `catch`.",
                    "if load()? { … }                     // error: this is a result\n// fix: name the failure\nif load() is ParseError as e { … }\nlet cfg = load() catch e => fallback(e)"),
                "E0382" => ("comparing two things that aren't the same type", Type,
                    "The two sides of a comparison have to be the same type, with one deliberate exception: two integers compare across signedness (type.operators/ORD4). `char` is not in that exception, because a `char` is a Unicode scalar rather than a number — comparing it to an integer answers by code point, which is right for ASCII and silently wrong for everything else. It bites hardest next to byte indexing: `s[i]` is a `u8` (std.strings/U1b), so `line[i] == ','` reads like a character test and means `line[i] == 44`.",
                    "if line[i] == ',' { … }        // error: `u8` against `char`\n// fix: say which one you meant\nif line[i] == 44u8 { … }                   // the byte\nif line.char_at(i)? as c { c == ',' }      // the character"),
                "E0379" => ("`Link` outlives the rack it points into", Ownership,
                    "A `Link<T>` is the address of a node, and the nodes live in the rack — so when the rack goes out of scope the node goes with it and the link dangles. Nothing else catches this: no `delete` happened, so the use-after-delete rule never looks, and a link is Copy, so it escapes the scope that produced it without a move to flag. A link into a rack the *caller* owns is fine, because that rack outlives the call.",
                    "func build() -> Link<Node> {\n    mut r: Rack<Node> = Rack.new()\n    return r.add(Node(v: 1))   // error: `r` dies at the return\n}\n// fix: let the caller own the rack\nfunc build(mutate r: Rack<Node>) -> Link<Node> {\n    return r.add(Node(v: 1))\n}"),
                "E0807" => ("a box's payload moved out of the value that holds the box", Ownership,
                    "A box held in a field, an element or a variant payload belongs to the value that holds it, and that value frees the box, and what it holds, with itself (mem.heap/HP3). Moving the payload out (`*n`, where `n` names a box inside `s`) leaves an empty box behind in `s`. The one move allowed is a write over the place that holds the box, as `cur = *next` does walking a list: the write takes the emptied box away in the same step (mem.ownership/O12, O14). Anywhere else, copy the payload and the cost shows.",
                    "mut s = make_steps()\nif s.a.next? as n {\n    s.b = *n                    // error: the box belongs to `s`\n}\n\n// fix: a copy of its own\ns.b = (*n).clone()\n\n// or the walk: the write over `s.a` takes the box with it\ns.a = *n"),
                "E0808" => ("collection restructured inside its own `with` block", Ownership,
                    "A `with` block borrows one element in place, and `push`, `insert`, `remove` or a resize can move the whole buffer — which would leave the binding pointing at freed memory. Do the structural change outside the block. If the elements reference each other and get deleted individually, a `Rack` is the way: a node never moves, so a `Link` into one stays valid across anything the rack does.",
                    "with items[0] as first {\n    items.push(other)      // error: may reallocate under `first`\n}\n// fix: move it out\nwith items[0] as first { use(first) }\nitems.push(other)"),
                "E0814" => ("collection changed during a `for` loop that walks it", Ownership,
                    "A `for` loop reads each item where it sits in the collection, so the loop holds a position in it. In a plain `for` the collection is read-only (ctrl.loops/LP8): a write to it can free or change the item the loop is reading. In `for mutate`, writing through the loop's binding is fine, but insert, remove, push or clear shifts the elements or moves the buffer, and the position no longer means what it did; the loop would skip elements, repeat them, or read freed memory. Collect the changes and apply them after, or walk by index.",
                    "for item in items {\n    items[0] = item        // error: `item` may be the element replaced\n}\nfor mutate item in items {\n    if item.dead { items.remove(i) }   // error: invalidates the walk\n}\n// fix: decide during, apply after\nmut doomed: Vec<i64> = []\nfor item in items { if item.dead { doomed.push(item.id) } }\nfor id in doomed { items.remove_by_id(id) }"),
                "E0815" => ("`for mutate` element passed to a `take` parameter", Ownership,
                    "`for mutate` lends each element in place — the collection still owns it. A `take` parameter consumes what it's given, which would leave a hole in the collection with nothing written back. Clone the element if the callee really needs its own, or change the callee to `mutate`, which writes through instead of consuming.",
                    "for mutate c in conns {\n    close(take c)          // error: `conns` still owns `c`\n}\n// fix: let the callee borrow it\nfor mutate c in conns { reset(mutate c) }"),
                "E0816" => ("`_` would drop a linear value", Ownership,
                    "A linear value is consumed exactly once (mem.linear/L1), and `_` consumes nothing — it discards the binding, so a resource or a `Heap<T>` matched into it is never closed or freed. Name it instead and consume it on every arm. This applies to the scrutinee and to payload fields alike: a `_` in a field position drops that field just as silently.",
                    "match conn {\n    _ => return              // error: the connection is never closed\n}\n// fix: name it and consume it\nmatch conn {\n    c => { c.close(); return }\n}"),
                "E0828" => ("value doesn't auto-wrap outside a `return`", Type,
                    "A plain value becomes a `T or E` at a `return`, where the signature says which branch it is. At an assignment there is no signature to read, so the choice between the success and the error side would be a guess — and it's written instead (type.errors/ER11). Optionals are exempt: a `T` widens to a `T?` anywhere, because `none` is the only other branch. Get the result from something that already returns one — a call, or a small `func` whose `return` does the wrapping.",
                    "let r: Config or ParseError = cfg    // error: which branch is `cfg`?\n// fix: let a return do the wrapping\nfunc ok(c: Config) -> Config or ParseError { return c }\nlet r = ok(cfg)"),
                "E0839" => ("`with shared as g` doesn't say which lock", Type,
                    "A `Shared` is read by many or written by one, and the two behave differently — a read binding lets other readers in and never writes back, a write binding shuts them out and does (conc.sync/R4). Which one you get is written rather than inferred, because the difference is not visible in the block's body but is very visible in production.",
                    "with counter as c { … }          // error: read or write?\n// fix: name the lock\nwith counter.read() as c { … }   // concurrent readers\nwith counter.write() as c { … }  // exclusive"),
                "E0383" => ("comptime evaluation failed", Type,
                    "A `comptime` value — `const X = comptime { … }`, a `comptime` block, a call to a `comptime func`, a default argument, a field's default — is computed while the program is being compiled (ctrl.comptime/CT2), or not at all. There is no second chance and no fallback: if the block panics, runs past the branch quota, indexes off the end, asks for something that only exists at run time (I/O, a pool, a spawn), reaches something the evaluator can't do, or produces a value nothing static can hold (a `Vec` inside a struct, an `any I`), the value doesn't exist and compilation stops. The alternative, quietly running the code when the program runs, turns a compile error into a crash in the field and makes `comptime` mean nothing.\n\nA long-running fold that is genuinely finite is the one case to override: `@comptime_quota(N)` on the const raises the backwards-branch limit from its 1,000 default (CT35).",
                    "const PRIMES = comptime { sieve(100000) }   // error: quota (1,000)\n// fix: say how much room it needs\n@comptime_quota(500000)\nconst PRIMES = comptime { sieve(100000) }"),
                "E0423" => ("a type test on a field of exactly that type", Type,
                    "In a pattern, `field: pattern` matches a field against a pattern, and a bare type name there is a type test: `result: IoError` asks whether a `result` of type `i64 or IoError` holds the `IoError`. That is a real question when the field is a union or an optional. On a field of exactly that type, `amount: i32` where `amount` is an `i32`, the test always passes and binds nothing. It is not a type annotation and it doesn't rename the field.\n\nThe fix is almost always the bare field, which binds it.",
                    "enum Payment { Cash(amount: i32) }\nmatch p {\n    Payment.Cash(amount: i32) => amount   // error: always matches, binds nothing\n}\n// fix: bind the field by its name\nmatch p {\n    Payment.Cash(amount) => amount\n}"),
                "E0424" => ("a name a type test never bound", Type,
                    "`result: IoError` in a pattern asks which branch the field holds, and binds nothing. Using `result` afterwards names something no pattern declared. To keep the value, say so with `as`: `result: IoError as result`, or any other name.",
                    "match job {\n    Job(id, result: IoError) => log(result.message())   // error: `result` isn't bound\n}\n// fix: bind the payload\nmatch job {\n    Job(id, result: IoError as e) => log(e.message())\n}"),
                "E0419" => ("a call's `T or E` result is ignored", Type,
                    "A call that can fail hands its error back as part of its result (`T or E`). Written as a statement on its own, the result goes nowhere: if the call fails, the program carries on as if it hadn't (type.errors/ER50). It is the statement's type that counts, not the shape of the expression: `handle.join()!` on a task whose body returns a `T or E` strips the join error and leaves the body's, and a `catch` handler that returns one drops it just the same. Every error has to be asserted, passed on or handled where the code says so. `!` asserts it succeeded and panics with the error's message if not, and `try` passes the error to the caller (when the enclosing function can carry it). `catch e => …` and `match` handle it here. There is no `@allow` for this.",
                    "save(d)                    // error: result of type `void or IoError` is ignored\n// fix: one of\nsave(d)!\ntry save(d)\nsave(d) catch e => log(e.message())"),
                "E0431" => ("a range pattern that matches nothing", Type,
                    "A range pattern `a..=b` matches every value from `a` up to `b`. Written with the start above the end, it matches no value at all, and the arm it heads can never run.",
                    "match n {\n    5..=1 => …     // error: matches nothing\n    _ => …\n}\n// fix\nmatch n {\n    1..=5 => …\n    _ => …\n}"),
                "E0432" => ("which instance a value is, left open", Type,
                    "The method (or interface) comes from blocks written for particular instances, like `extend Opt<string>`, and this value's type argument was never settled. With it open, nothing says which block's body runs, or whether the one block written applies at all. Giving the value a type settles it.",
                    "extend Opt<string> {\n    func greet(self) -> string { … }\n}\nprintln(Opt.Nothing.greet())   // error: which `Opt` is this?\n// fix\nlet o: Opt<string> = Opt.Nothing\nprintln(o.greet())"),
                "E0430" => ("arithmetic on literals that overflows its type", Type,
                    "Arithmetic overflow panics at run time (type.overflow/OV1). When every operand is a literal, the result is known while compiling, so an overflow there is a compile error instead of a panic waiting to happen (type.overflow/CT1). Each step counts: `(100 + 100) - 150` as an `i8` overflows at the `+`.",
                    "const BIG: i8 = 100 + 100     // error: 200 doesn't fit in `i8`\n// fix: a type that holds it\nconst BIG: i16 = 100 + 100"),
                "E0429" => ("a number format on a value that isn't a number", Type,
                    "`{:x}`, `{:X}`, `{:b}` and `{:o}` write an integer's bits in another base, and `{:e}` writes a number in scientific notation. A string or a struct has no digits to write, so the spec has nothing to do (std.fmt/CM3).",
                    "let s = \"hi\"\nprintln(\"{s:x}\")       // error: `{:x}` needs an integer\n// fix: print it as it is\nprintln(\"{s}\")"),
                "E0428" => ("a type name used as a value", Type,
                    "A type's name is a receiver (`Point.new()`, `Color.Red`) or a constructor (`Point(x: 1)`). On its own it has no value, so `let w = Point` has nothing to bind.",
                    "let w = Point             // error: a type, not a value\n// fix: build one\nlet w = Point(x: 0, y: 0)"),
                "E0425" => ("a `decode` or `encode` that a codec can\'t call", Type,
                    "A type writes its own decode as `func decode(wire: W) -> Self or E` in its `Decode` block, and its own encode as `func encode(self) -> W` in its `Encode` block (std.encoding/E12b). The decoders (json, csv, a claim\'s inputs) read the input as `W`, hand that to `decode`, and make a rejection into a decode error carrying `E`\'s message and where in the input it happened. The encoders (json, csv) call `encode` and write what it returns, `W`, the normal way. So `decode` is static, takes exactly one plain parameter that is itself `Decode` (a custom decode is fine, the decoder follows the chain), and returns `Self or E` with `E` an error type. `encode` takes a plain `self` and nothing else, and returns an `Encode` type that isn\'t a `T or E`. Neither can be on a generic type, and neither can chain back to the type itself.",
                    "Port implements Decode {\n    func decode(self, raw: u16) -> Port or PortError { … }   // error: no `self`\n}\nPort implements Encode {\n    func encode() -> u16 { … }                               // error: needs `self`\n}\n// fix\nPort implements Decode {\n    func decode(raw: u16) -> Port or PortError { … }\n}\nPort implements Encode {\n    func encode(self) -> u16 { … }\n}"),
                "E0426" => ("a type that decodes through its own `decode` would be written as its fields", Type,
                    "A type with its own `decode` is read as something other than its fields: a `Port` is read as a `u16`. A derived `Encode`, or an empty `T implements Encode { }` block, writes the fields, an object, which `decode` can\'t read back, so a value written out and read in again would fail at run time, in whoever reads the output (std.encoding/E12e). So such a type has to write its own `encode`, and without one it isn\'t `Encode`, nor is a `Vec`, `Map`, field or payload that holds one.\n\nTwo ways out. Write the type\'s `encode`, `decode` the other way round: every encoder then calls it wherever the type appears. Or keep the type from being written at all with `@no_encode`.",
                    "Port implements Decode {\n    func decode(raw: u16) -> Port or PortError { … }\n}\njson.encode(port)    // error: `Port` is read as a `u16`, and would be written as an object\n// fix\nPort implements Encode {\n    func encode(self) -> u16 { return self.value }\n}"),
                "E0418" => ("a runtime handle like `Vec` or `Map` written as a literal", Type,
                    "`Vec`, `Map`, `File` and the other runtime handles have no fields: the value is one word, the address of storage the runtime made. `Vec<i64>()` reads like building one with no fields given, but there are no fields to give and nothing a literal could build. Make one with its own function, usually `new`.",
                    "mut counts = Map<string, i64>()        // error: nothing to build\n// fix\nmut counts = Map<string, i64>.new()"),
                "E0417" => ("a type's name starts with a lowercase letter", Type,
                    "Values are built with parentheses, the way functions are called: `Point(x: 1)` and `point(1)` look alike except for the first letter. So the first letter carries the difference — a type's name starts with a capital, a function's doesn't — and a reader can tell building from calling without looking either one up.",
                    "struct point { x: i64 }      // error\n// fix:\nstruct Point { x: i64 }"),
                "E0416" => ("a value built from a type isn't filled by name", Type,
                    "A struct, or an enum variant whose fields have names, is built by naming its fields: `Point(x: 1, y: 2)`. A bare name is short for a field of the same name, so `Point(x, y)` works when locals `x` and `y` exist. A value with no name, or a name that isn't a field, has nothing to say which field it fills.\n\nPatterns read the same way: `Point(x, y: 0)` binds the field `x` and tests the field `y`. Only a positional variant (`Circle(f64)`) and a function take values by position.",
                    "struct Point { x: i64, y: i64 }\nlet p = Point(1, 2)          // error: which field is 1?\n// fix: name the fields\nlet p = Point(x: 1, y: 2)"),
                "E0384" => ("atomic payload doesn't fit one word", Type,
                    "An atomic is a value the hardware reads and writes in a single instruction, which means one machine word. `Atomic<T>` takes any payload that fits — every integer width, `bool`, a float, or a struct whose data is one word. Anything wider has no single instruction behind it, so there is nothing to make atomic (mem.atomics/GA2).\n\nRask gives every struct field its own word, so a two-field struct is 16 bytes however small the fields are written. `Shared<T, Mutex>` is the answer for a payload that size — it costs a lock, which is the honest price.",
                    "struct Slot { index: i32, gen: i32 }   // two fields, 16 bytes\nlet s = Atomic<Slot>.new(…)          // error: doesn't fit one word\n// fix: one word of data\nstruct Slot { packed: i64 }\nlet s = Atomic<Slot>.new(Slot(packed: 0))"),
                "E0385" => ("the field name in `value.(…)` isn\'t known at compile time", Type,
                    "`value.(expr)` is not dynamic field access — it is a compile-time rewrite to a direct field access, which is why it costs nothing at run time (ctrl.comptime/CT53). The name therefore has to be one the compiler can read: a string literal, a `comptime { … }` block, a `let` bound to either, or a `comptime for` binding\'s `.name`. A string that only exists once the program is running has nothing to rewrite to.\n\nA `mut` binding never qualifies, however it was initialised — it can be reassigned, so the name it holds at the access isn\'t decidable here.",
                    "let which = pick(n)          // a runtime string\nprintln(\"{b.(which)}\")       // error: not known at compile time\n// fix: name it, or fold it\nlet which = comptime { \"limit\" }\nprintln(\"{b.(which)}\")"),
                "E0214" => ("C header not found", Resolution,
                    "`import c \"header.h\"` reads a real file: the compiler parses the header to learn the declarations it is being asked to trust, so a header it can't open is a hard stop rather than a name it can guess at. The path is searched the same way a C compiler searches it — system include directories plus the project's own — so a missing one usually means the library's development package isn't installed, or the include path doesn't reach it.",
                    "import c \"sqlite3.h\"          // error: C header not found\n// fix: install the dev package, or point at the header\n// apt install libsqlite3-dev"),
                "E0215" => ("`break` names neither a value nor a label", Resolution,
                    "`break` does two jobs and the name after it says which: `break x` leaves the loop carrying `x`, and `break 'outer` jumps out of the loop wearing that label. A name that is neither a variable in scope nor a label on an enclosing loop can't be either, and guessing between them would silently turn a value into a jump.\n\nThe message lists the labels the enclosing loops do carry, which is usually enough to spot a typo.",
                    "loop {\n    break total          // error: `total` is neither\n}\n// fix: bind it first, or label the loop\nmut total = 0\nloop { break total }"),
                "E0216" => ("dependency is out of scope for this build", Resolution,
                    "A dependency under `[dev-dependencies]` or `[build-dependencies]` in rask.toml is linked by one kind of build and not the others. Dev deps go where `test` blocks go: a release build strips the tests (`std.testing/T1`) and doesn't link the deps behind them, so code that ships can't reach one. Build deps belong to the build script, `build.rk`.\n\nThe package does exist and the manifest does declare it — the build just isn't the one that links it. Either the use belongs in a test, or the dep belongs in `[dependencies]`.",
                    "# rask.toml\n[dev-dependencies]\ntestkit = { path = \"../testkit\" }\n\n// main.rk\nfunc main() { testkit.fixture() }   // error: out of scope\n// fix: move it to [dependencies], or keep the use in a test"),
                "E0219" => ("`self` where no receiver goes", Resolution,
                    "`self` names the value a method is called on, so it is the first parameter of a method and nowhere else: not later in the list, and not in a free function.",
                    "extend Point {\n    func shift(by: i32, self) -> Point { … }   // error\n    func shift(self, by: i32) -> Point { … }   // fix\n}"),
                "E0218" => ("a name bound twice in one pattern", Resolution,
                    "A pattern or parameter list names the same binding twice, as in `let (a, a) = pair` or `|x, x| …`. Only one value could live under the name, so the other is lost.",
                    "let (a, a) = (1, 2)      // error\n// fix\nlet (a, _) = (1, 2)"),
                "E0217" => ("two tests with one name", Resolution,
                    "A test is picked by its name: `rask test -f` matches it, the report lists it, and `rask test --sim` prints a replay line naming it. Two tests (or two benchmarks) in one file with the same name can't be told apart by any of those, so the second is rejected (`std.testing/T1a`). It's nearly always a copied test whose name wasn't changed.",
                    "test \"parses\" { assert 1 == 1 }\ntest \"parses\" { assert 2 == 2 }   // error: two tests named \"parses\"\n// fix: name what each one checks\ntest \"parses one\" { assert 1 == 1 }\ntest \"parses two\" { assert 2 == 2 }"),
                "E0220" => ("a test binds a name nothing can read", Resolution,
                    "A name bound by `is` or `? as` reaches the rest of its `&&` chain and the branch that runs because the chain held: the then-branch of an `if`, the body of a `while`, the arm a match guard guards. It reaches nothing else.\n\nSo a binding under `||` is an error: when the other side is the one that held, the name has no value. So is one under `!`, which runs its code exactly when the name didn't bind, and one in a plain expression such as `let ok = a? as v`, where nothing comes after it. Each of these used to compile and either failed later or dropped the name without a word.",
                    "if a? as x || b? { }        // error: `x` reaches nothing\nlet ok = a? as v            // error: `v` reaches nothing\n// fix: keep the test, drop the name\nlet ok = a?\n// or bind where a branch reads it\nif a? as x && x > 1 { use(x) }"),
                "E0223" => ("a capitalised pattern name that names nothing", Type,
                    "In a pattern, a capitalised bare name tests a variant of the value's enum or a type; a name that binds starts lowercase (type.enums/PM8). A capitalised name that is neither is a typo or a variant of some other enum.\n\nIt used to bind. A misspelt arm then caught every value the arms above it missed, and a misspelt field test inside `let … else` always matched, so its else never ran.\n\nOn a `T or E`, a variant of an enum branch is written with its enum: `IoError.Missing`. To compare against a constant, bind and guard: `n if n == LIMIT => …`.",
                    "match s {\n    Square(x) => 2\n    Circel => 1      // error: `Circel` is not a variant of `Shape`\n}\n// fix: did you mean `Circle`?\nmatch s {\n    Square(x) => 2\n    Circle => 1\n}"),
                "E0224" => ("`!(x is none)` on an optional", Type,
                    "On a `T?`, `x?` asks whether a value is there and `x is none` asks whether it isn't. `!(x is none)` asks the first question a second way. On a flat `T? or E` it means something else, a value or an error, and is allowed there.",
                    "let a: i64? = find()\nif !(a is none) { … }   // error\n// fix\nif a? { … }"),
                "E0225" => ("a guard whose `else` never runs", Type,
                    "`let … else` runs its else when the pattern doesn't match. A lowercase name binds any value, and a struct pattern with no literal fields covers every value of its struct, so the else can't run. On an optional or a result the guard that was meant is `??` or `catch` (ctrl.flow/CF14).",
                    "let n = find() else { return 0 }       // error: `n` takes the `none` too\n// fix\nlet n = find() ?? return 0"),
                "E0226" => ("a guard that picks a branch of an optional or a result", Type,
                    "`let i64 as n = load() else { return -1 }` asks the guard to do what `catch` and `??` already do on one line: keep the value, leave on the other branch. A guard is for patterns: a variant, a struct with a literal field, a nested test. To act on the error branch, test it with `if` or `match`, where it is handled (ctrl.flow/CF14).",
                    "let i64 as n = load() else { return -1 }   // error\n// fix\nlet n = load() catch _ => return -1"),
                "E0222" => ("a type test on an optional", Type,
                    "An optional `T?` holds a `T` or nothing. `x? as v` asks which and names the payload, so `x is T as v` says the same thing a second way. The type test is for a `T or E`, where there is more than one member to pick from (type.optionals/OPT19).",
                    "let a: i64? = find()\nif a is i64 as n { … }       // error\n// fix: the presence test\nif a? as n { … }"),
                "E1032" => ("a name bound inside an expression-form `unsafe`", Resolution,
                    "`unsafe e` means `unsafe { e }`: the expression form takes everything after it. In `if unsafe p.q? as q { … }` that is the whole test, binding included, so `q` ends with the `unsafe` and the branch can't see it. Parentheses end the `unsafe` before the test.",
                    "if unsafe p.q? as q { use(q) }     // error\n// fix: only the read is unsafe\nif (unsafe p.q)? as q { use(q) }"),
                "E0221" => ("an else branch reads what its condition bound", Resolution,
                    "`if s is Circle(r) { … } else { … }`: the else branch runs when the test failed, so `r` never got a value there. Every name a condition binds belongs to the then-branch alone.",
                    "if a? as x { use(x) } else { log(x) }   // error\n// fix: handle the missing case without the name\nif a? as x { use(x) } else { log(\"none\") }"),
                "E0234" => ("a script's module-level const reads a script variable", Resolution,
                    "In a file without main(), the top-level statements run in a synthetic entry point, and a const only they read runs there too, in source order. A const a function or type reads can't live inside that entry point, or the function couldn't see it, so it stays at module level and has its value before any statement runs. It can't read a variable a statement sets (struct.modules/PS4).",
                    "let width = 4\nconst AREA = width * width     // error: `area` reads `AREA`\nfunc area() -> i64 { return AREA }\n// fix: pass the value in\nfunc area(width: i64) -> i64 { return width * width }"),
                "E0235" => ("a script binds the name of its module-level const", Resolution,
                    "In a file without main(), a const a function or type reads stays at module level, outside the script's source order (E0234). A statement that binds the same name would then hide it from every statement after, wherever the const is written, so adding a reader would change what the script reads. Rename one of them (struct.modules/PS4).",
                    "let X = 7\nconst X = 1                     // error: `f` reads `X`\nfunc f() -> i64 { return X }\n// fix\nlet seven = 7"),
                "E0858" => ("a resource bound before another test in a chain", Ownership,
                    "In `if open(p)? as h && h.size() > 10 { … }`, the handle is bound and then tested. When the second test fails, the else runs, and the else can't see `h` (E0221). Nothing can close it, so it would leak on that path. A resource can be bound only by the last test of a chain, where the then-branch owns it; to test it further, bind it alone and test inside, where both outcomes can still reach it (ctrl.flow/CF37).",
                    "if open(p)? as h && h.size() > 10 { h.close() }   // error: leaks when the size test fails\n// fix\nif open(p)? as h {\n    if h.size() > 10 { use(h) }\n    h.close()\n}"),
                "E0301" => ("the type parameter's bounds don't declare this method", Type,
                    "Inside a generic function the only thing known about `T` is what its bounds say, so a call has to be one of the methods a bound declares. This one isn't — which means either the bound is missing or the method belongs on a different type.\n\nThis is the deliberate half of Rask's generics: a body is checked once, against the bounds, rather than re-checked per instantiation. The cost is that a method has to be promised before it can be called.",
                    "func largest<T>(xs: Vec<T>) -> T {\n    return xs.max()          // error: no `max` in T's bounds\n}\n// fix: promise it\nfunc largest<T: Comparable>(xs: Vec<T>) -> T { return xs.max() }"),
                "E0302" => ("cannot mutate a `let` binding", Type,
                    "`let` and `mut` are the whole of Rask's mutability story: a `let` name can't be reassigned and can't have a mutating method called on it. That's not ceremony — it is what makes a reader able to tell, from the declaration alone, whether a name's value can change under them.",
                    "let count = 0\ncount = count + 1            // error: `count` is a let binding\n// fix: say it changes\nmut count = 0\ncount = count + 1"),
                "E0303" => ("a temporary value can't be kept", Type,
                    "A type declared `@temporary` makes values that live for the expression that makes them: a string slice is the stdlib's (`s[i..j]`, `s.trim()`, the pieces `split` yields). Keeping one anywhere — in a binding, in a field, as a container's element — is refused, because the thing it was cut from may be gone by the time it is read.\n\nUse the value where it is made, or keep it the way its type says: `@temporary(keep: [...])` names the methods that turn one into something storable, and the error lists them, each with the opening of its doc comment: what keeping it that way costs. For a slice, `.view()` shares the source's buffer, so the whole source stays alive as long as the view does, and `.to_string()` copies the slice's bytes into a string of its own.",
                    "let head = text[0..4]        // error: a StringSlice can't be kept\n// fix: keep a copy, or a view\nlet head = text[0..4].to_string()\nlet head = text[0..4].view()"),
                "E0304" => ("a guard's `else` block has to leave", Type,
                    "`let Circle(r) = s else { … }` binds `r` for everything after the `let`. On the `else` path nothing was bound, so that path must never reach the code after it: the block ends in `return`, `break`, `continue`, or a panic.",
                    "let Circle(r) = s else { log(\"not a circle\") }   // error: `else` falls through\nprintln(\"{r}\")\n// fix: leave\nlet Circle(r) = s else { return }\nprintln(\"{r}\")"),
                "E0307" => ("`@reads_as` lends only methods that read", Type,
                    "A struct that reads as a field borrows that field's methods for reading: the ones that take `self` as a plain borrow. A method that changes the field (`mutate self`) or consumes it (`take self`) isn't lent, because the struct would change through a name that only promised to read it. Declare the method on the struct if it should have one.",
                    "@reads_as(items)\nstruct Bag { items: Vec<i64> }\nbag.push(3)                  // error: `push` changes `items`\n// fix: say so on the type\nextend Bag { func push(mutate self, x: i64) { self.items.push(x) } }"),
                "E0305" => ("`@reads_as` names a field the type doesn't have", Type,
                    "`@reads_as(field)` lends a struct the read-only methods of one of its own fields: a method the struct doesn't declare is looked up on that field and called on it. The argument has to be one of the struct's fields, because that is what makes the lending free — it's a field read, never a call.",
                    "@reads_as(txt)              // error: no field `txt`\nstruct Label { text: string }\n// fix\n@reads_as(text)\nstruct Label { text: string }"),
                "E0306" => ("a parameter marked with something it doesn't declare", Type,
                    "`mutate` and `deleting` at a call site each match a parameter that declares them. Writing one the signature doesn't ask for is a lie in the other direction — it reads as though the callee does something it doesn't — so it's rejected rather than ignored.",
                    "func log(msg: string) { … }\nlog(mutate msg)              // error: `msg` isn't a `mutate` parameter\n// fix: drop the marker\nlog(msg)"),
                "E0329" => ("a function that deletes nodes has to declare `deleting`", Ownership,
                    "Deleting from a rack revokes every link into it, including links the caller is holding and never passed in. A signature that doesn't say so leaves the caller with names that quietly stop being valid, which is precisely the thing links are supposed to make impossible.\n\n`deleting r: Rack<…>` is the declaration. The alternative, when the function only ever deletes what it was handed, is to take those links as `take` parameters instead — then nothing outside the call is affected.",
                    "func prune(r: Rack<Node>, n: Link<Node>) {\n    r.delete(n)              // error: this can delete nodes the caller never named\n}\n// fix: declare it\nfunc prune(deleting r: Rack<Node>, n: Link<Node>) { r.delete(n) }"),
                "E0330" => ("a `deleting` parameter is marked `deleting`, not `mutate`", Type,
                    "A `deleting` parameter is a `mutate` parameter that may also delete nodes the caller never named, so your links into that rack are revoked at this call. Those are different contracts, and printing them the same at the call site would hide the more serious one.\n\nThe fix is one token, and it's worth seeing here rather than discovering at the next read (mem.parameters/PM4, PM5).",
                    "prune(mutate scene, doomed)  // error: `prune` can delete from `scene`\n// fix: say which contract\nprune(deleting scene, doomed)"),
                "E0388" => ("this type can't be encoded or decoded", Type,
                    "`Encode`/`Decode` aren't written by hand — a type has them when its fields do, all the way down (std.encoding/E12). So this error names the field that stops it: something with no wire representation, like a file handle, a channel or a function.\n\nEither give the field a serializable type, or mark it `@no_serialize` to leave it out of the format and fill it in after decoding.",
                    "struct Session { id: i64, conn: TcpStream }\n// error: `Session` cannot be encoded — `conn`\n// fix: leave it out\nstruct Session { id: i64, @no_serialize conn: TcpStream }"),
                "E0335" => ("`+` doesn't join strings", Type,
                    "Joining strings allocates, and Rask keeps allocation visible at the call. `+` reads as free, so it isn't the spelling: interpolation shows the whole result being built in one place, and `StringBuilder` shows one allocation reused across many appends.\n\nThere is no `concat` either — one spelling per operation (std.api/SD5).",
                    "let full = first + \" \" + last      // error: `+` on strings\n// fix: write the pieces\nlet full = \"{first} {last}\""),
                "E0336" => ("`mutate self` call through `?.`", Type,
                    "`x?.m(…)` calls `m` on the value read out of `x` when it is present (type.optionals/OPT10). That value is a copy, the same as the binding `if x? as v` gives (OPT19), so a method that takes `mutate self` would change the copy and the change would be lost. Take the value out, change it, and put it back. A method that only reads is fine through `?.`.",
                    "mut c: Counter? = Counter(n: 1)\nc?.bump(5)   // error: would change a copy read out of `c`\n// fix: take it out, change it, put it back\nif (take c)? as val {\n    mut copy = val\n    copy.bump(5)\n    c = copy\n}"),
                "E0340" => ("`match` doesn't cover every case", Type,
                    "A `match` has to account for every value the scrutinee can be. The message names the variants that are missing — add an arm for each, or a `_` arm for the rest.\n\nExhaustiveness is what makes adding a variant to an enum a compile error at every place that has to change, instead of a silent fall-through at run time.",
                    "match state {\n    Idle => …\n    Running => …            // error: missing `Done`\n}\n// fix: cover it, or say you don't care\nmatch state {\n    Idle => …\n    Running => …\n    _ => …\n}"),
                "E0341" => ("name isn't defined", Type,
                    "Nothing by this name is in scope — check the spelling, or import it. Nothing in Rask comes pre-imported (structure.modules/IM1), so a stdlib name needs the import that brings it in even when it feels built in.",
                    "println(\"{PI}\")              // error: undefined name `PI`\n// fix: bring it in\nimport math\nprintln(\"{math.PI}\")"),
                "E0343" => ("`T or E` needs two different types", Type,
                    "A result's branch is picked by the value's type, so `i64 or i64` has nothing to pick with — a caller could not tell success from failure. The two sides have to differ.\n\nA newtype is the usual fix when both really are the same underlying type: `type ParseError = string` is a distinct type, so `i64 or ParseError` reads apart.",
                    "func find(k: string) -> string or string   // error: both sides are `string`\n// fix: newtype one side\ntype NotFound = string\nfunc find(k: string) -> string or NotFound"),
                "E0344" => ("an error type needs a `message`", Type,
                    "Anything on the error side of a `T or E` has to be able to say what went wrong, which means one method: `func message(self) -> string`. An enum gets it derived from its variants, so this usually means the error is a primitive — and a bare `string` or `i64` carries no meaning to a reader of the failure. Newtype it and give it a message.",
                    "func read(p: string) -> string or i64      // error: `i64` has no `message`\n// fix: give the error a name and words\ntype ReadError = i64\nextend ReadError { func message(self) -> string { return \"read failed: {self.value}\" } }"),
                "E0369" => ("`try` on something that isn't a result", Type,
                    "`try` takes the success side of a `T or E` (or the value of a `T?`) and sends the other branch out to the caller. A value with only one branch has nothing to propagate, so there is nothing for `try` to do.",
                    "let n = try compute()        // error: `compute()` returns `i64`\n// fix: drop the `try`\nlet n = compute()"),
                "E0386" => ("this needs an `unsafe` block", Type,
                    "Raw pointers, C calls and reinterpreting memory are the operations the compiler can't check for you, so they're written inside `unsafe { … }`. The block isn't permission — it's a marker that says \"the invariant here is mine, not the compiler's\", which is what makes it findable later.",
                    "let v = *p                   // error: dereference requires `unsafe`\n// fix: mark the region\nunsafe { let v = *p }"),
                "E0950" => ("a claim is false", Type,
                    "A claim says what code must do for every input (type.claims). The build ran it on generated inputs and found one it doesn't hold for: an `assert` failed, or the code under the claim panicked. The input shown is the smallest the checker could cut the failing one down to.\n\nEither the code is wrong or the claim is. A claim is written by people and kept out of the code's way on purpose, so if it's the claim, change it in review rather than alongside the code it checks.",
                    "claim never_overdrawn(ops: Vec<Op>) {\n    mut l = Ledger.new()\n    for op in ops { … }\n    assert l.balance() >= 0   // error: counterexample: ops = [Op.Withdraw(1)]\n}\n\n// fix the code: `withdraw` lost its overdraft check\nfunc withdraw(mutate self, amount: u32) -> bool {\n    if amount > self.balance() { return false }\n    …\n}"),
                "E0952" => ("a claim input taken as `mutate`", Type,
                    "The build makes a claim's inputs and hands them over (type.claims). Nothing outside the claim could see a change made through `mutate`, so an input is taken plainly; if the claim needs to change it, it makes its own copy.",
                    "claim drains(mutate q: Vec<i64>) { … }   // error\n\n// fix: take it, and work on a copy\nclaim drains(q: Vec<i64>) {\n    mut work = q.clone()\n    …\n}"),
                "E0953" => ("a claim not checked in full under `--claims=strict`", Type,
                    "`--claims=strict` asks for more than a claim holding: every input has to have been tried (type.claims/V6). A claim whose inputs are too many to walk is sampled, and so is one that meets another task, the clock or simulated I/O, since its schedules can't all be walked. An input that ran past the step budget isn't known to hold either. Each of those is fine in an ordinary build and an error here.",
                    "claim wide(x: u32) { … }   // error under --claims=strict: sampled\n\n// fix: narrow the input until it can be walked\nclaim narrow(x: u8) { … }"),
                "E0975" => ("a claim that holds for almost no inputs", Type,
                    "A type with its own `decode` (std.encoding/E12b) is built in a claim the way a decode builds it: its wire type is drawn from the claim\'s choices and handed to `decode`, and an input it refuses is thrown away. That keeps the claim honest about what a `T` is, but a type whose `decode` accepts little of what is drawn (a date read from a string, a checksum) is refused nearly every time, and a claim that held for the three inputs that got through has said almost nothing. So when `decode` refuses more than nine in ten of the inputs tried, the claim fails instead of passing (type.claims/IN4). What a claim discards itself (CL5) is its author\'s precondition and isn\'t counted.\n\nA type that builds itself through `claims.Generate` (IN2) is never decoded in a claim, so declaring one is the fix.",
                    "claim date_is_valid(d: DateTime) { … }   // error: `decode` refused 1000 of 1000\n\n// fix: say how to build one that decode accepts\nDateTime implements claims.Generate {\n    func generate(from: claims.Choices) -> DateTime { … }\n}"),
                "E0977" => ("ensure reads a value given away", Ownership,
                    "An `ensure` is cancelled by consuming what it cleans up (ctrl.ensure/C6): `ensure c.close()` then `eat(c)` means the cleanup doesn't run. Something else the cleanup only reads isn't covered: give that away and the cleanup still runs, with nothing to read. Pass a clone, or work out what the cleanup needs before scheduling it.",
                    "let c = Conn.open()\nensure c.close(tag.len())\nsink(tag)  // error: the ensure still reads `tag`"),
                "E0978" => ("a field read on an optional", Type,
                    "An optional has no fields of its own, and nothing about `x` proves the payload is there: `if x?` is a plain boolean and doesn't change `x`'s type (type.optionals/OPT19). `x?.field` reads the field when the value is present and gives `none` otherwise; `if x? as v` binds the payload so `v.field` is an ordinary read.",
                    "let user = find(id)\nprintln(user.name)              // error: `user` may be absent\n// fix: chain, or bind first\nprintln(user?.name ?? \"anon\")\nif user? as u { println(u.name) }"),
                "E0979" => ("an array repeat of a value that isn't plain data", Type,
                    "`[x; n]` puts a copy of the same `x` into every slot, so `x` has to be plain data (mem.value/VS11, VS5d): a type that copies, or a tuple, fixed array or optional of one. `[[0i64; 8]; 8]` and `[none; 64]` of `(i32, i32)?` are fine. A value that owns something (a `Vec`, a struct without `@copies`, a resource) would end up with n owners, and each would free it. Build the elements one at a time instead.",
                    "let rows = [row(\"a\"); 3]   // error: `Row` owns heap memory\n// fix: one element each\nmut rows: Vec<Row> = Vec.new()\nfor _ in 0..3 { rows.push(row(\"a\")) }"),
                "E0980" => ("a value over 64 KiB", Type,
                    "A value holds at most 64 KiB (mem.value/VS12): a fixed-size array, or a struct, tuple or enum whose parts add up past that though each fits. Any value can sit in a stack frame (a local, a temporary, an argument), and a task's stack is 1 MiB, so a bigger one would overflow natively. Hold that many elements in a `Vec`, which keeps them on the heap and grows to fit, or put a large part in a `Heap`.",
                    "let big = [0i64; 600000000]   // error: 4800000000 bytes\n// fix: on the heap\nmut big: Vec<i64> = Vec.new()\nfor _ in 0..600000000 { big.push(0) }"),
                "E0981" => ("a method whose `extend` header doesn't fit the receiver", Type,
                    "A method declared in an `extend` block whose header names a shape belongs only to receivers of that shape (std.reflect/R5). `flatten` is declared for a sequence of sequences and `to_map` for a sequence of pairs, so on any other sequence the method isn't there, though its name is.",
                    "let s = [1, 2].iter()\ns.to_map()        // error: `Sequence<i64>` isn't a sequence of pairs\n// fix: make pairs first\ns.map(|x| (x, x * 2)).to_map()"),
                "E0982" => ("a task that outlives its block reads a borrow", Ownership,
                    "A task whose handle leaves the block that spawned it carries what it names (conc.async/S5): a Copy value is copied in, anything else is moved. A borrow isn't the block's to move: a parameter the caller only lent, a loop item the collection still holds, or a `with` binding. The task could run after the owner frees it.",
                    "func report(items: Vec<i64>) {\n    spawn { println(\"{items.len()}\") }.detach()   // error: the caller only lent `items`\n}\n// fix: take it\nfunc report(take items: Vec<i64>) { … }"),
                "E0983" => ("a generic task that reads a borrow at a non-Copy type", Ownership,
                    "A generic function whose task leaves its block may read a borrowed parameter if the type is Copy, since the task gets a copy. Called with a type that isn't Copy, the same body would carry a borrow, so the call that picks that type is rejected (conc.async/S5, type.generics/G6).",
                    "func keep<T>(x: T) { spawn { use(x) }.detach() }\nkeep(7)          // fine: i64 is copied in\nkeep([1, 2])     // error: makes `x` a `Vec<i64>`\n// fix: `take x: T`, or bound `T: Copy`"),
                "E0984" => ("an array repeat whose count isn't known at compile time", Type,
                    "A fixed-size array's length is part of its type, so the count in `[x; n]` has to be known when the program is compiled: a literal or a module `const`. A count that only exists at run time belongs to a `Vec`.",
                    "let n = read_count()\nlet c = [0i64; n]   // error: `n` is known only at run time\n// fix: a vector\nmut c: Vec<i64> = Vec.with_capacity(n)\nfor _ in 0..n { c.push(0) }"),
                "E0989" => ("a lane literal with the wrong number of lanes", Type,
                    "A `Lanes<T, N>` vector's lane count is part of its type, so a literal `[a, b, ...]` assigned to one lists exactly N values, and `[x; n]` repeats exactly N times (type.simd/C1, C2).",
                    "import math.f32x4\nlet v: f32x4 = [1.0, 2.0, 3.0]   // error: 3 values for 4 lanes\n// fix: list every lane, or repeat one\nlet w: f32x4 = [0.0; 4]"),
                "E1005" => ("a generic call or type that makes a vector with an impossible lane count", Type,
                    "A `Lanes<T, N>` vector has 2, 4, 8, 16, 32 or 64 lanes (type.simd/T3). Written out, `Lanes<f32, 3>` is refused where it's written; a generic function or struct over `comptime N` only has a count once a call or `Buf<3>` gives one, so the code that passes 3 is where the error shows.",
                    "import math.splat\nlet v = splat<f32, 3>(1.0)   // error: 3 lanes\n// fix: a power of two\nlet v = splat<f32, 4>(1.0)"),
                "E1006" => ("a lane index past the vector's last lane", Type,
                    "A vector's lane count is part of its type, so `v[4]` on an `f32x4` is known to be out of range before the program runs, and is refused then (type.simd/LA1). An index computed at run time is checked at run time and panics instead.",
                    "import math.f32x4\nlet v: f32x4 = [1.0, 2.0, 3.0, 4.0]\nlet x = v[4]   // error: lanes are 0 to 3\n// fix\nlet x = v[3]"),
                "E1007" => ("a generic call or type that makes a vector with a lane type no vector holds", Type,
                    "A `Lanes<T, N>` lane is one of i8, i16, i32, i64, u8, u16, u32, u64, f32, f64 or bool (type.simd/T2). A generic function over `T: Numeric` accepts more than that, including `i128` and a program's own `Numeric` types, so the call that fills `T` in is checked and refused where it makes a vector of one.",
                    "import math.splat\nlet v = splat<i128, 4>(1)   // error: `i128` can't be a lane\n// fix: a lane type\nlet v = splat<i64, 4>(1)"),
                "E1008" => ("a recursive call at a growing type to a function without parameter types", Type,
                    "A parameter without a written type takes the type each call passes, and the function gets one copy per type (type.gradual/GC1). A call to itself is fine at the same type or a different one, but not at a type that contains the one it got: `nest(x)` calling `nest([x])` would need a copy for `T`, `[T]`, `[[T]]` and on without end (GC16).",
                    "func nest(x, n: i64) -> i64 {\n    if n == 0 { return 0 }\n    return nest([x], n - 1)   // error: `x` grows each call\n}\n// fix: write the type of `x`, or don't wrap it"),
                "E1009" => ("a type's own `debug` that isn't `func debug(self) -> string`", Type,
                    "Every type has `Debug`: one the compiler derives, or one the type writes itself (stdlib.fmt/G2, G3). Wherever a type's own `debug` is written, in an `extend` block or in `Type implements Debug`, it replaces the derived one, and `{x:debug}` calls it as `func debug(self) -> string`: it borrows the value and answers a string. A `debug` with another shape can't be called that way, so it is refused wherever it is written, in a block for an interface of your own too.\n\nIf the method means something else, give it another name.",
                    "extend Pt {\n    func debug(self, n: i64) -> string { … }   // error: `{p:debug}` passes no `n`\n}\n// fix: the formatter's shape, or another name\nextend Pt {\n    func debug(self) -> string { … }\n}"),
                "E1012" => ("a plain store through a pointer of a type that holds something", Type,
                    "`*p = v`, `p.f = v` and `p[i] = v` write the bytes of `v` over whatever is there and drop nothing (mem.unsafe/PT9). For a number or a pointer that's the whole story. For a `string`, a `Vec`, a `Heap`, an `any` box or a `@resource`, the value written over would never be freed or consumed, and whether there is one depends on what the memory held, which only the program knows. So it says: `init` puts a value where nothing lives yet, and `replace` hands back the old one as an ordinary value that drops or must be consumed.",
                    "struct Bag { items: Vec<i64> }\nmut b = Bag(items: Vec.from([1]))\nlet p = &b\nunsafe { p.items = Vec.from([2]) }      // error: the old Vec is lost\n\n// fix: take the old one back\nlet old = unsafe p.replace(Bag(items: Vec.from([2])))\n// or, into memory that holds nothing yet\nunsafe buf.init(Bag(items: Vec.new()))"),
                "E1011" => ("`init` through a pointer to a variable, of a type that holds something", Ownership,
                    "`p.init(v)` puts `v` where `p` points and drops nothing there (mem.unsafe/PT8). That's right for memory that holds nothing yet, a C buffer or `malloc`. A pointer made by `&x` points at a variable, and a variable always holds a value: when that value owns something (a `string`, a `Vec`, a resource), `init` over it would never free or consume it. `replace` puts `v` there and hands the old value back, to drop or keep.",
                    "mut s = \"a\".to_uppercase()\nlet p = &s\nunsafe p.init(\"b\".to_uppercase())     // error: the old string is lost\n// fix\nlet old = unsafe p.replace(\"b\".to_uppercase())"),
                "E1010" => ("a written `eq` cancelled the derived `hash` or `compare`", Type,
                    "A struct or enum gets `eq`, `hash` and `compare` from its fields. Write your own `eq` and the derived `hash` and `compare` go away (type.generics/OC1): they would still read every field, so two values your `eq` calls equal could hash differently, and a Map would file them as two keys, or sort as unequal. Using one of them is this error, at the use (OC2).\n\nDeclare the one you use so it agrees with your `eq`: equal values must hash the same, and `compare` must answer `Equal` exactly when `eq` says true. For an order needed in one place only (\"sort by salary\"), use `sort_by` and leave the type without one (OC3).",
                    "struct Pt { x: i64, tag: string }\nextend Pt {\n    func eq(self, other: Pt) -> bool { return self.x == other.x }\n}\nlet seen: Set<Pt> = Set.new()   // error: `Pt` has no `hash`\n// fix\nPt implements Hashable {\n    func hash(self) -> u64 { return self.x.hash() }\n}"),
                "E1013" => ("a type's own `clone` that isn't `func clone(self) -> Self`", Type,
                    "`x.clone()` is a copy of `x`: the call is typed as one, and a struct's derived clone and a `Vec`'s clone call each part's own `clone` the same way (type.generics/CL1, CL2). A type's own `clone` with another shape, one that answers something else, takes more arguments, takes or mutates `self`, or has no `self`, can't be called that way, so it is refused. That holds in a block for an interface that declares `clone(self) -> any I` too: the type's own `clone(self) -> Self` fills it, and the box boxes the copy (type.interfaces/TR11).\n\nIf the method means something else, give it another name.",
                    "extend Plain {\n    func clone(self) -> i64 { … }   // error: `o.clone()` expects a `Plain`\n}\n// fix: a copy of the value, or another name\nextend Plain {\n    func clone(self) -> Plain { … }\n}"),
                "E0985" => ("write into a payload `!` read out", Type,
                    "`x!` reads the payload out, the same as `if x? as v` does (type.optionals/OPT13, OPT19), so a write to one of its fields lands on that copy and never reaches the optional. Native dropped the write and the interpreter refused it at run time (#2075). A link is the exception: its fields are the node\'s, so `x!.f = v` on a `Link<T>?` writes the node. An index past the `!` is fine too, since a container\'s elements live in the container.",
                    "mut leaf: Leaf? = Leaf(id: 1)\nleaf!.id = 9   // error: `leaf!` is a copy\n// fix: copy out, change, assign back\nmut next = leaf!\nnext.id = 9\nleaf = next"),
                "E0990" => ("a constant in a pattern that isn't a number, char, bool or string", Type,
                    "A module constant in a pattern matches a value equal to it, the way a literal in the same place would (type.enums/PM9). So it has to be something a literal could be: a number, a `char`, a `bool` or a `string`, or a nominal type over one that keeps its `Equal` (`type Port = u16 implements Equal`). A struct has no literal form and its own idea of equality, so compare it in a guard. An enum constant is a variant that already has a name: write the variant.",
                    "const ORIGIN = Point(x: 0, y: 0)\nmatch p {\n    ORIGIN => \"origin\"     // error: `ORIGIN` is a `Point`\n    _ => \"elsewhere\"\n}\n// fix: compare in a guard\nmatch p {\n    q if q == ORIGIN => \"origin\"\n    _ => \"elsewhere\"\n}"),
                "E0991" => ("a lowercase name in a pattern hides a constant", Type,
                    "A lowercase name in a pattern always binds a new variable, and a bare one takes every value. When a module constant has that name, the arm looks like it compares against the constant, but it catches everything and the constant is hidden inside the arm (type.enums/PM9). Only a capitalised constant compares.",
                    "const max_retries = 3\nmatch n {\n    0 => \"first\"\n    max_retries => \"last\"   // error: binds every `n`\n}\n// fix: name the constant in capitals\nconst MAX_RETRIES = 3\nmatch n {\n    0 => \"first\"\n    MAX_RETRIES => \"last\"\n    _ => \"retry\"\n}"),
                "E0992" => ("`x is 3` where `x == 3` is meant", Type,
                    "`is` tests a shape: a variant, a type, or a pattern with parts. A pattern that is just one value, a literal or a constant, is an equality test, and that has one spelling: `==` (type.enums/PM9). Inside a larger pattern a literal or constant is fine: `p is (3, _)`, `a is Try(MAX)`.",
                    "if n is MAX { … }      // error\n// fix\nif n == MAX { … }"),
                "E0987" => ("`let` with a pattern that can fail and no `else`", Type,
                    "A `let` with a pattern on the left takes the value apart. When the pattern only matches some values, as a variant does on an enum with others, the `let` needs an `else` that leaves for the rest. A pattern that matches every value, like a struct destructure, needs none.",
                    "let Circle(r) = shape                 // error: `shape` may be a `Square`\n// fix: say what happens otherwise\nlet Circle(r) = shape else { return }"),
                "E0986" => ("loop item used as a different type than the loop yields", Type,
                    "A `for` loop's item has the element type of what it walks. When that source is a chain whose element type settles late (a `flatten` over a `map` waits on the closure's return type), the body is checked first, and a use that pins the item to some other type only shows up as a conflict once the source settles. The error then points at the loop, not at the use.",
                    "for r in rows.as_sequence().map(|v| v.as_sequence()).flatten() {\n    let q: i32 = r   // `r` is a `Vec<i64>`\n}\n// error: this loop yields `Vec<i64>`, but the body uses its item as `i32`"),
                "E0955" => ("the build module imported outside a build script", Type,
                    "`BuildContext` and `BuildError` are what `rask build` hands a package's `build.rk` (struct.build/BL4), and they only mean something while it runs the script. A program or a library can't import them: there's no build running to answer their methods. A build script has them in scope without an import.",
                    "import build.BuildContext      // error in main.rk\n// fix: move the code to build.rk\nfunc build(ctx: BuildContext) -> void or Error { … }"),
                "E0988" => ("a build script without the `build` function `rask build` calls", Type,
                    "`rask build` runs a package's `build.rk` by calling its `build` with the package's `BuildContext` (struct.build/BL1). That function has one shape: it takes the context and returns `void or Error`, so a failure can stop the build with a message.",
                    "func build() { … }      // error: takes no context\n// fix\nfunc build(ctx: BuildContext) -> void or Error { … }"),
                "E0951" => ("a claim outside a claims file", Type,
                    "A claim is only worth anything if the person who wrote it isn't the one who wrote the code it checks, so claims live apart from the code: in the package's `claims.rk`, or in a claims source its manifest lists (type.claims/CL2). The build compiles that file as a package of its own, which is also what limits a claim to the package's `public` items.",
                    "// ledger/ledger.rk\nclaim never_negative(x: u32) { … }   // error: not a claims file\n\n// fix: move it to ledger/claims.rk\nimport ledger\nclaim never_negative(x: u32) { … }"),
                "E0921" => ("`transmute` between types of different sizes", Type,
                    "`transmute` reinterprets the bytes of one value as another type. Both types have to occupy the same number of bytes, as laid out in memory, padding included: a smaller target would drop bytes, a larger one would read bytes that were never written.",
                    "let x: u32 = 7\nlet y: u64 = unsafe { transmute(x) }   // error: 4 bytes into 8\n// fix: widen with a conversion, which isn't a reinterpretation\nlet y: u64 = x"),
                "E0923" => ("a malformed `@packed` or `@align`", Type,
                    "`@packed` takes no arguments and removes every byte of padding from a struct: fields sit back to back in declaration order, and the struct's alignment is 1. `@align(N)` raises a struct's alignment to at least N, a power of two from 1 to 2^29. Every place the value lives honours it: frame slots, `Vec` and `Map` buffers, `Heap` blocks, rack nodes, `Shared` payloads, closure environments. The two can't be combined, and neither applies to an enum or a union.",
                    "@align(12)                    // error: not a power of two\nstruct Line { data: [u8; 64] }\n// fix: a power of two\n@align(64)\nstruct Line { data: [u8; 64] }"),
                "E0922" => ("`transmute` with no target type", Type,
                    "`transmute` takes its target type from where the result goes — a binding's annotation, a parameter, a return type. A call whose result has no written type has nothing to reinterpret as.",
                    "let bits = unsafe { transmute(1.0) }            // error: bits of what?\n// fix: annotate\nlet bits: u64 = unsafe { transmute(1.0) }"),
                "E0387" => ("`string.new()` doesn't exist", Type,
                    "An empty string is `\"\"`. `string.new()` only ever made sense as the start of a sequence of pushes, and `string` can't be mutated — one spelling per operation (std.api/SD5).\n\nIf that *was* what you wanted, `StringBuilder` is the type that owns its buffer and can be appended to.",
                    "mut s = string.new()         // error: no such constructor\n// fix: an empty string, or a builder\nmut b = StringBuilder.new()"),
                "E0333" => ("type doesn't implement the interface a bound requires", Interface,
                    "A bound is a promise the caller has to keep. This type doesn't keep it — either it's missing the methods the interface declares, or the interface covers a fixed set of types (like the numeric ones) and this isn't one of them.\n\nConformance is nominal (#283): a type has an interface because an `T implements Interface` block says so, not because its methods happen to line up.",
                    "func total<T: Numeric>(xs: Vec<T>) -> T { … }\ntotal(names)                 // error: `string` does not implement `Numeric`\n// fix: pass numbers, or widen the bound"),
                "E0389" => ("a resource can't be discarded", Type,
                    "`discard` throws a value away. A `@resource` has to be consumed exactly once by something that closes it, and throwing it away is the leak the linearity rules exist to prevent — a file that's never closed, a transaction that's never committed or rolled back.",
                    "discard file                 // error: `File` is a resource\n// fix: consume it properly\nfile.close()!"),
                "E0390" => ("a public function has to name its error types", Type,
                    "A `_` error type is inferred from the body, which is fine inside a package but not across its edge: the signature is the contract, and a caller can't see a union that only exists after the body is checked. Write the errors out (ER21).",
                    "public func load(p: string) -> Config or _    // error: `_` in a public signature\n// fix: name them\npublic func load(p: string) -> Config or (IoError or ParseError)"),
                "E0391" => ("an enum mixes explicit and automatic discriminants", Type,
                    "Either every variant gets a `= N` or none does. Mixing them makes the numbering of the unnumbered ones depend on where they sit in the list, which is a silent trap when a variant is inserted (type.enums/E16).",
                    "enum Status { Ok = 200, NotFound, Error = 500 }   // error: mixed\n// fix: number them all\nenum Status { Ok = 200, NotFound = 404, Error = 500 }"),
                "E0392" => ("a nominal type doesn't convert on its own", Type,
                    "`type Meters = f64` makes a distinct type, not an alias — that's the whole point, so a length can't be passed where a duration is wanted. It doesn't convert implicitly in either direction: `Meters(x)` wraps, `.value` unwraps (type.aliases/T9).",
                    "let d: f64 = distance        // error: `Meters` is not `f64`\n// fix: unwrap it\nlet d: f64 = distance.value"),
                "E0393" => ("a variant can't have both a payload and a discriminant", Type,
                    "An enum with explicit discriminants is integer-backed — its values *are* those numbers, which is what lets it cross a wire or an FFI boundary. A variant carrying fields has more than a number in it, so the two can't be combined (type.enums/E17).",
                    "enum Msg { Ping = 1, Data(Vec<u8>) = 2 }   // error: `Data` has both\n// fix: pick one\nenum Msg { Ping = 1, Pong = 2 }"),
                "E0394" => ("two variants share a discriminant", Type,
                    "Explicit discriminants have to be unique — two variants with the same number can't be told apart once the enum is written out and read back (type.enums/E15).",
                    "enum Code { Ok = 0, Done = 0 }   // error: both are 0\n// fix: give them different numbers\nenum Code { Ok = 0, Done = 1 }"),
                "E0395" => ("type aliases form a cycle", Type,
                    "Each alias has to bottom out in a concrete type. A cycle never does, so there is nothing to resolve it to (T6).",
                    "type A = B\ntype B = A                   // error: cyclic\n// fix: break it\ntype A = i64\ntype B = A"),
                "E0396" => ("field is not visible here", Type,
                    "A `private` field is reachable only from `extend` blocks on its own type: the boundary a struct draws around its invariants. A field with neither keyword belongs to the package that declared it, and only `public` fields are reachable from other packages, by name, in a literal or in a pattern. A method is how the outside asks for the value (type.structs/S4).",
                    "let n = account.balance      // error: `balance` is private\n// fix: ask for it\nlet n = account.current_balance()"),
                "E0397" => ("`else as e` has nothing to bind", Type,
                    "`else as e` binds what an `is` test ruled out: the scrutinee without the member the test named. Testing one member of a `T or E` leaves the rest; testing the whole value, or a value with one member, leaves nothing for `e` to be (type.errors/ER22).",
                    "if n is i64 as v { … } else as e { … }   // error: `n: i64` has no other member\n// fix: drop the binding\nif n is i64 as v { … } else { … }"),
                "E0398" => ("`is` names something the value can't be", Type,
                    "`is T as name` picks one branch of a two-branch value — a `T or E` or a `T?`. Either the scrutinee has only one branch, in which case the test can never be false, or the type named isn't one of the branches it does have, in which case it can never be true (type.errors/ER23).",
                    "let n: i64 = 3\nif n is string as s { … }    // error: `i64` has no branches\n// fix: test something with two"),
                "E0399" => ("`try` would propagate an absence into a function that returns an error", Type,
                    "Bare `try` sends the operand's other branch out unchanged, so that branch has to fit the return type. Here the operand is a `T?` and the function returns `T or E` — `none` isn't an error, and inventing one would be the compiler choosing what went wrong (type.errors/ER47).",
                    "func load() -> Config or IoError {\n    let raw = try cache[key]     // error: `none` has nowhere to go\n}\n// fix: name the error\nlet raw = cache[key] ?? return IoError.NotFound"),
                "E0400" => ("`try` would propagate an error into a function that returns an optional", Type,
                    "The mirror of E0399. The operand is a `T or E`, the function returns `T?`, and an error doesn't fit an absent branch — the information in it would be thrown away silently (type.errors/ER47).",
                    "func lookup() -> Config? {\n    let raw = try read(path)     // error: the error has nowhere to go\n}\n// fix: drop it where it happens\nlet raw = read(path) catch _ => return none"),
                "E0401" => ("arithmetic between an integer and a float", Type,
                    "An integer and a float in the same operation is a conversion, and a conversion that can lose the value isn't implicit (type.primitives/CV1a). Which loss is acceptable is the program's decision, so it's written at the site: `.round<f64>()` for the usual one, `as f64` only at widths where nothing can be lost.\n\nAn unsuffixed literal is not affected — it takes the other operand's type, so `x + 1` on an `f64` is `x + 1.0`.",
                    "let avg = total / count      // error: `f64` and `i64`\n// fix: say what happens to the integer\nlet avg = total / count.round<f64>()"),
                "E0402" => ("an atomic fetch on a payload it doesn't apply to", Type,
                    "`fetch_add` and its siblings are one instruction that reads, adds and writes back — the hardware does the adding, so the payload has to be a number it can add (mem.atomics/GA3). The payload fitting a word isn't enough: a struct of two `i32`s is eight bytes and still has no `+`.\n\n`fetch_and`, `fetch_or`, `fetch_xor` and `fetch_nand` combine bits, so they take an integer, where every bit pattern is a value, or a bool, which they combine logically. On a struct, float or char they would leave bits that aren't a value of the type.",
                    "let a = Atomic<Pair>.new(p)
a.fetch_add(1)   // error: no arithmetic on this payload
// fix: read, compute, put it back
let old = a.load()"),
                "E0403" => ("a field and a method on one type share a name", Type,
                    "One name per member of a type (type.structs/M7). A field holding a function is callable — `h.run(5)` calls it (M6) — so a method of the same name would make `h.run` and `h.run(5)` reach two different things, with nothing in either line to say which. The declaration is rejected instead of a precedence rule being invented for the call sites.",
                    "struct Handler {\n    public run: func(i64) -> i64\n}\nextend Handler {\n    public func run(self, x: i64) -> i64 { … }   // error: `run` is already a field\n}\n// fix: rename one of them"),
                "E0405" => ("a field holding a function, called like a method", Type,
                    "`h.run(5)` resolves `run` against the type\'s extend blocks, and a field is not in one — so the call does not resolve even though the name is right there (type.structs/M6). Reading the field is fine; it is the one-step spelling that is missing.\n\nThere is no rule making the field callable, deliberately. A struct of functions is a shape Rask has a better answer for: an interface, and `any Handler` for the swappable case. Adding the spelling would be support for a shape the canon does not use, and it is much easier to add later than to remove once programs lean on it.",
                    "struct Handler { public run: func(i64) -> i64 }\nh.run(5)             // error: `run` is a field, not a method\n// fix: read it, then call it\nlet f = h.run\nf(5)"),
                "E0406" => ("ordering two links", Type,
                    "`Link<T>` compares for identity, never for order (mem.racks/RK11). A link is the address of its node (RK2), so `<` would answer from wherever the allocator put the chunk — pad the heap before the rack is built and the same program gives a different order, which is exactly the unreproducible failure determinism/D11 exists to rule out.\n\nThere is nothing honest to define here: \"node A is less than node B\" is a statement about malloc, not about the graph. Order by something the nodes declare instead. `==` and `!=` are unaffected — two links are equal when they name the same node, which is both meaningful and stable.",
                    "links.sort()                // error: no order over nodes\nif a < b { … }              // error: same\n// fix: order by a field the nodes declare\nlinks.sort_by_key(|l| l.id)\nif a.id < b.id { … }"),
                "E0415" => ("an error union narrowed", Type,
                    "A result whose error side can hold a type the slot\'s error side can\'t. Error unions only ever widen, and only through `try` (type.errors/ER31): `try` of a `T or Fault` inside a function returning `T or Fault | Other` is fine, because every `Fault` is still a `Fault` there. The other way round would put an `Other` into a value whose type says it can only fail with `Fault`, and nothing downstream could tell. Handle the extra error where it arises (`catch`, or `is Other as e`), or give the slot the wider type.",
                    "func load() -> Config or IoError | ParseError { … }\nlet c: Config or IoError = load()   // error: can fail with `ParseError`\n// fix: handle it here\nlet c = load() catch e => return e\n// or widen the slot: `Config or IoError | ParseError`"),
                "E0414" => ("ordering two vectors, arrays, maps or sets", Type,
                    "`Vec<T>` compares for equality when `T` does (type.generics/EQ4) and hashes when `T` does (HA3b), but it has no order: CO1 names what is `Comparable`, and a sequence isn't on the list. Shorter-first, element-by-element and sum-first are each a reasonable order for two vectors, and nothing makes one of them the obvious reading of `<`.\n\nA fixed array borrows `Vec`'s methods, so it shares the answer. `Map` and `Set` compare for equality when their contents do (EQ4a) and have no order either: they don't even have a sequence order of their own to start from. A struct with a collection field doesn't get a derived order, for the same reason.\n\nSay which order you mean. Sorting a list of rows by one column is `sort_by_key`; anything else is `sort_by` with the comparison written out.",
                    "let a: Vec<i64> = [1, 2]\nlet b: Vec<i64> = [1, 3]\nif a < b { … }               // error: no order over vectors\n// fix: compare what you mean\nif a.len() < b.len() { … }\nrows.sort_by_key(|r| r[0])"),
                "E0408" => ("a type marked `@no_encode` or `@no_decode`", Type,
                    "The annotation is the type\'s own declaration saying its data does not belong in a wire format (std.encoding/E16). Its fields are usually perfectly serializable — a credential is a `string` — which is exactly why the rule has to be about the declaration and not about the fields.\n\nThe error fires wherever an `Encode` or `Decode` bound is asked of the type, which includes `json.encode(v)` with no written type argument.\n\nIt is separate from E0388, which means the fields genuinely have no wire representation. That one names the field; this one names the annotation, because there is no offending field to point at.",
                    "@no_encode\nstruct Secret {\n    public token: string\n}\n\njson.encode(s)        // error: `Secret` is marked `@no_encode`\n// fix: send a type that holds only what you meant to send\nstruct Claim {\n    public user: string\n}"),
                "E0412" => ("a call through a module names a function the module keeps to itself", Type,
                    "The stdlib is a package like any other, and only what it marks `public` is visible outside it (struct.modules/V1, V2). A module function without `public` is a helper behind one that has it: `json.parse` is the body `json.decode<JsonValue>` lowers to, and std.json's API is the one verb pair. A helper can change shape or disappear, so a program that reached it would break for reasons it couldn't see coming.",
                    "import json\nlet v = try json.parse(text)        // error: `json.parse` is not public\n// fix: the public verb\nlet v = try json.decode<JsonValue>(text)"),
                "E0413" => ("a call to a method its type keeps to itself", Type,
                    "Two ways a method is kept from a caller. `private` keeps it to its own type's `extend` blocks (struct.modules/V5): it's a helper the type's public methods are built from, free to change shape. A method declared without `public` belongs to its package (V1, V2), and the stdlib is a package of its own, so its unmarked methods are its internals.\n\nA method in a conformance block (`T implements I { … }`) has no visibility of its own. It is part of the conformance.",
                    "let r = 0..5\nr.last_value()                // error: `Range.last_value` is not public\n\nextend Pt { private func secret(self) -> i64 { … } }\np.secret()                    // error: `Pt.secret` is private\n// fix: call it from a method of `Pt`"),
                "E0427" => ("a name reached through a module that the module doesn't have", Type,
                    "`module.Name` outside a call names a type the module exports (`io.IoError`) or one of its functions as a value (`math.sqrt`). Anything else isn't looked up elsewhere: the module is where the path says to look. A module exports no constants or variables.",
                    "import http\nprintln(\"{http.Nonexistent}\")    // error: `http` has no member `Nonexistent`\n// fix: a name `http` declares\nlet r = http.Response.ok(\"x\")"),
                "E0411" => ("a call through a module names a function the module doesn't have", Type,
                    "`module.name(…)` calls something the module declares: a function it exports (`async.spawn`) or a member of its namespace (`time.sleep`, `fs.read_text`). A name that is neither isn't found anywhere else, even when some type in the module has a method by that name, because the module is where the call says to look.\n\nWhen a type in the module does declare it, the message names the type. `join_all` is a method on `Handles`, so it's called on one.",
                    "import async\nlet rs = async.join_all(hs)    // error: `async` has no function `join_all`\n// fix: it's a method on Handles\nlet rs = hs.join_all()"),
                "E0410" => ("two packages declare the same conformance, and this code sees both", Type,
                    "One type conforms to one interface one way (type.generics/XC3). Two *packages* each declaring `Doc implements Labeled` is not either package\'s mistake — neither can see the other — so the error belongs where the two meet, which is code that needs the conformance and can reach both declarations.\n\nThat is also why a collision nobody uses costs nothing: pull in both libraries, never ask for `Doc: Labeled`, and the program builds. Visibility is the using package\'s, not the build\'s (XC4) — `liba` keeps using its own conformance even while the program linking it also pulls in `libb`\'s.\n\nThe way to have two behaviours is to have two types. A nominal type is one line, shares the layout, and carries a conformance of its own (XC6, type.aliases/T2, T13). To keep one of the two instead, move the code that needs it into a package that depends on one of them and not both.",
                    "// liba and libb each declare `interfacepkg.Doc implements Labeled`\nprintln(d.label())            // error: two conformances in scope\n// fix: a type of your own, and say what it does\ntype MyDoc = interfacepkg.Doc\nMyDoc implements Labeled { … }"),
                "E0409" => ("one of the six auto-derived interfaces, declared by a package that doesn\'t own the type", Type,
                    "Six interfaces belong to the package that declares the type (type.generics/XC1). Four of them — `Equal`, `Hashable`, `Comparable`, `Cloneable` — are one answer per type: `Map`, `Set` and every sort built on them assume the type answers the same way everywhere, so a second answer from another package doesn\'t conflict loudly, it makes lookups miss entries the container holds.\n\n`Encode` and `Decode` are the other two, and they are markers with no methods (std.encoding/E11). Declaring one doesn\'t change how a type serializes, it changes whether it does — so a third-party conformance overrules a `@no_encode` the owner wrote, which is E0408 answered from outside.\n\nA builtin has a declarer too — the standard library — so `Vec<i64> implements Hashable` or `string implements Comparable` in an ordinary program is the same error. Reading \"no package\" as \"nothing to check\" is what let that through, and those are the types a program actually puts in containers: `\"abc\".hash()` answered the program\'s number while every `Map` went on using the real one.\n\nEvery other interface is open: any package may conform any foreign type to any foreign interface (XC2), which is the point of the rules these six are carved out of. A conformance you want anyway goes on a nominal type of your own — one line, same layout, its own conformance (type.aliases/T2, T13).",
                    "// in `liba`, for a `Doc` that `interfacepkg` declares\ninterfacepkg.Doc implements Hashable { … }   // error: only `interfacepkg` can\n// fix: hash a type you own\ntype MyDoc = interfacepkg.Doc\nMyDoc implements Hashable { … }"),
                "E0407" => ("the same conformance declared twice", Type,
                    "One type conforms to one interface one way (type.generics/XC3). Two `T implements Interface` blocks both supply the interface's methods, and nothing in either block says which set wins — the answer used to be whichever the compiler read last, which meant reordering files changed what a program did.\n\nWithin a package this is reported at the second block, because you own both. Two packages declaring the same pair is the other half of XC3 and belongs at the use site, where the names of both packages are worth printing.\n\nThe way to have two behaviours is to have two types. A nominal type is one line, shares the layout, and carries a conformance of its own (type.aliases/T2, T13).",
                    "Doc implements Labeled { … }\nDoc implements Labeled { … }   // error: already declared\n// fix: one of them gets its own type\ntype ShortDoc = Doc\nShortDoc implements Labeled { … }"),
                "E0404" => ("`take` on a Copy type", Type,
                    "The three parameter modes are read at the call site to know what happens to the argument (mem.parameters/PM4, PM5). `take` says the caller loses the value — and a Copy value is never given away: it is copied into the parameter and the caller keeps theirs (PM6b). So `take` on a type that is Copy at every instantiation promises something that does not happen, and the rule is that a marker says the truth or is not written (PM6c).\n\nOnly the spelling is checked, and only for types whose Copy-ness cannot change: the primitives and `string`. `take p: Point` is fine — a struct stops being Copy the day it grows past sixteen bytes — and so is `take item: T`, which is how `Vec.push` is declared.",
                    "func charge(take amount: i64) -> i64 {   // error: `take` on `i64` takes nothing\n    return amount * 2\n}\n// fix: drop the keyword\nfunc charge(amount: i64) -> i64 { … }"),
                "E0861" => ("a variable given away while a closure still reads it", Ownership,
                    "A closure that stays in its frame reads what it captured where it lives (mem.closures/MC1), and so does a sequence built over a variable. Until its last use, the variable has to stay where it is: handing it to a new owner, or freeing it, takes the storage away while the closure can still read it (MC3).\n\nUse the closure for the last time first, or give the new owner a copy.",
                    "let f = || v.len()\neat(v)                 // error: `f` still reads `v`\nprintln(\"{f()}\")\n// fix: finish with `f` first\nlet f = || v.len()\nprintln(\"{f()}\")\neat(v)"),
                "E0868" => ("a variable changed while a closure still reads it", Ownership,
                    "A closure that stays in its frame reads what it captured where it lives (mem.closures/MC1), and so does a sequence built over a variable. That makes it a borrow, and a borrowed variable can't change while the borrow lasts (mem.borrowing/A2). The borrow lasts until the closure's last use, and it covers only the fields the closure reads: one reading `w.width` doesn't stop a write to `w.xs`.\n\nChanging the variable in between, by assigning it, writing an element, pushing, clearing, or lending it `mutate`, would let the closure see a value it wasn't built over: a sequence over `v` walks whatever `v` holds when it runs, not what it held when it was made.\n\nIf the closure should see the change, hand it the variable as a parameter instead of capturing it. If it should keep the value from before, use it for the last time first.\n\nA `for` loop over a sequence that reads the variable borrows it until the loop ends, even when the body leaves with `break` right after the change: nothing makes a sequence stop when its body answers `false`. Find the items first, with `.find(|x| …)` for one or `.to_vec()` for all, then change the variable.",
                    "let s: Sequence<string> = v\nv.clear()               // error: `s` still reads `v`\nfor x in s { println(x) }\n// fix: walk it first\nlet s: Sequence<string> = v\nfor x in s { println(x) }\nv.clear()"),
                "E0862" => ("a closure holding a scoped borrow can't escape", Ownership,
                    "A closure that captures a block-scoped borrow lives as long as that block and no longer. Returning it, or storing it somewhere that outlives the block, would leave it holding a reference to something already gone.\n\nA closure that outlives its frame normally carries what it captured (mem.closures/CM1), so this only fires on a borrow it cannot take with it — one lent by a `with` block or a borrowed parameter. Give the closure a value of its own instead: clone what it needs, or hold the source somewhere that outlives it.",
                    "with data.read() as d {\n    return || { d.len() }    // error: closure would outlive the borrow\n}\n// fix: take a value the closure can keep\nlet n = with data.read() as d { d.len() }\nreturn || { n }"),
                "E0866" => ("a comptime field name that isn't a name", Type,
                    "`value.(expr)` reads the field `expr` names, so a `comptime` block in that position has to end with a string. A block that answers with anything else names no field.",
                    "b.(comptime { 42 })          // error: produces i64\n// fix: answer with the name\nb.(comptime { \"spent\" })"),
                "E0865" => ("a break value from a loop that produces none", Type,
                    "`while` and `for` are statements: when the condition goes false the loop ends with no value, so a `break` carrying one has nowhere to put it. `loop` is the form that produces a value — move the test inside it.",
                    "while cond {\n    break 42                 // error: `while` has no value\n}\n// fix: the test goes inside\nloop {\n    if !cond { break 42 }\n}"),
                "E0864" => ("a `match` on a type no set of arms can exhaust", Type,
                    "An integer, a float, a string or a char has more values than a list of arms can name, so a `match` on one needs an arm for whatever is left. Enums are different — their variants are finite, and covering them all is exhaustive without a wildcard.",
                    "match n {\n    1 => \"one\"\n    2 => \"two\"\n}                            // error: no arm for 3\n// fix: name the rest\nmatch n {\n    1 => \"one\"\n    2 => \"two\"\n    _ => \"many\"\n}"),
                "E0863" => ("`Error` is an interface, so it has no variants", Interface,
                    "`Error` is the interface every error type implements, and `any Error` is the erased form that holds one. Neither declares variants — those belong to the concrete error enum. Declare the error you mean and name its variant.",
                    "return Error.NotFound          // error: `Error` has no variants\n// fix: declare it\nenum LookupError { NotFound }\nreturn LookupError.NotFound"),
                "E0867" => ("an interface can't be built", Interface,
                    "An interface lists the methods a type has. It has no fields and no constructor, so `Named(\"x\")` builds nothing. Build a type that implements it.",
                    "return Error(\"too big\")       // error: `Error` is an interface\n// fix: declare the error\nenum SizeError { TooBig }\nreturn SizeError.TooBig"),
                "E0852" => ("a generic method can't be called through an interface object", Interface,
                    "`any Interface` erases the concrete type, and a generic method needs one — each instantiation is separate code, and there is nothing left to pick which. Call it on the concrete type instead (TR3).",
                    "func run(x: any Shape) { x.scale<f32>(2.0) }   // error: generic method\n// fix: take the concrete type\nfunc run<S: Shape>(x: S) { x.scale<f32>(2.0) }"),
                "E0854" => ("annotation used wrongly", Type,
                    "The annotation is real but this use of it isn't — a missing argument, an argument of the wrong shape, or an attachment point it doesn't cover. The message names which. An annotation the compiler can't act on is worse than one it rejects, because the source would say something the program doesn't do.",
                    "@tag struct Msg { … }        // error: `@tag` needs a name\n// fix: give it one\n@tag(\"kind\") struct Msg { … }"),
                "E0856" => ("package-level state written without a lock", Type,
                    "A module-level `const` is one instance for the whole program, reachable from every task. Writing to a bare one is a data race that doesn\'t announce itself — a `Vec` hammered from two threads loses updates and corrupts the heap. PS2 puts package-level mutable state behind `Shared`, `Shared.mutex` or `Atomic`; PS3 is why there is no `mut` at package level to reach for instead.",
                    "const NAMES: Vec<string> = Vec.new()\nNAMES.push(n)                // error: needs a lock\n// fix: give it a lock\nconst NAMES = Shared.new(Vec.new())\nwith NAMES.write() as v { v.push(n) }"),
                "E0857" => ("a pointer's element type doesn't match the slot's", Type,
                    "A pointer is an address, and whoever reads through it picks the stride from its own element type. So `*i64` and `*i32` are different types with no conversion between them — passing one where the other is declared doesn\'t reinterpret anything, it just makes the two ends disagree about how far apart the elements are.\n\nThis is the shape `import c` produces most often: a header\'s `int` is `c_int`, which is 32-bit, and a `Vec<i64>` buffer handed to it reads as twice as many half-width numbers.",
                    "c.sum(v.as_ptr(), 3)         // error: `*i64` where `*i32` is declared\n// fix: build it at the width the C side reads\nmut v: Vec<i32> = Vec.new()"),
                "E0876" => ("an import shadows a declaration here", Type,
                    "`import libpkg.Cat` brings the name `Cat` in bare, and a program that also declares `Cat` then has two things under one name in one scope. modules/IM8 makes that an error rather than letting one win.\n\nMerely *depending* on a package is fine — a library's `Cat` and a program's own `Cat` are different types by modules/RE2, and the library's is reachable as `libpkg.Cat` whether or not the program has one of its own. It is the unqualified import that collides, and it has two ways out: alias it, or drop it and write the qualified name.",
                    "import libpkg.Cat\nstruct Cat { legs: i64 }      // error: the import already binds `Cat`\n// fix: alias the import\nimport libpkg.Cat as LibCat\n// or drop it and qualify at the use site\nimport libpkg\nlet theirs = libpkg.Cat { name: \"mimi\" }"),
                "E0877" => ("naming another package's private declaration", Type,
                    "A package's declarations are all merged into the program that uses it, private ones included — that is what lets the package call its own helpers. It does not make them yours to call: a declaration without `public` is that package's internals, and `structure.modules` says only the public surface crosses the boundary.\n\nThis is the check for that, rather than a name that silently resolves to something a library never offered.",
                    "// helpers/lib.rk declares `func delay()`, no `public`\nprintln(\"{delay()}\")          // error: `delay` is private to `helpers`\n// fix: export it on purpose\npublic func delay() -> i64 { … }"),
                "E0878" => ("a variable two things want to write", Ownership,
                    "A closure that writes a variable it captured holds the only name for that variable while it lives. That is what makes the write safe with no lock and no annotation — the compiler can see there is nothing else to race with.\n\nA second closure over the same variable, or a read between two calls that change it, breaks that: two names for one piece of storage, and the answer depends on which runs first. mem.closures/MC2 is the rule; MC4 is why the capture ends at the closure's last use rather than at the end of the block, so reading the variable once the closure is done is exactly what you should do.",
                    "let a = || { n = n + 1 }\nlet b = || { n = n + 2 }      // error: `a` is still holding `n`\na()\nb()\n// fix: one closure, or a `Shared` they share\nlet n = Shared.new(0)\nlet a = || { with n.write() as v { v = v + 1 } }"),
                "E0966" => ("a reflect item's `has`, `get` or `is` outside its `comptime for`", Type,
                    "`f.has<A>()`, `f.get<A>().x` on a `FieldInfo` and `p.is<T>()` on a `ParamInfo` are answered while a `comptime for` unrolls: the compiler makes one copy of the loop body per field or parameter and puts the answer into each copy as a constant. An ordinary `for` over the same `Vec`, or an item kept in a variable, is a run-time value, and the answer was never stored in it. Read the plain fields (`name`, `type_name`, `is_mutate`) anywhere; ask these three inside the unrolled loop.",
                    "for f in reflect.fields<Row>() {\n    if f.has<label>() { … }     // error: not unrolled\n}\n// fix:\ncomptime for f in reflect.fields<Row>() {\n    comptime if f.has<label>() { … }\n}"),
                "E0976" => ("a closure carries a value that can't be cloned", Ownership,
                    "A closure that outlives its frame carries copies of what it captured, and every closure value can be cloned with `.clone()`, which clones what it carries. So what it carries has to be Cloneable: a value with no clone (an `any Interface` whose interface has no `clone`, a `Handles`) can't go in. Capture a `Shared` of it instead; cloning the closure then hands out a second reference to the same value (mem.closures/CV4).",
                    "func make(h: Handles<Job>) -> func() -> i64 {\n    return || h.len()        // error: `Handles<Job>` can't be cloned\n}\n// fix: share it\nfunc make(h: Shared<Handles<Job>>) -> func() -> i64 {\n    return || with h.read() as v { v.len() }\n}"),
                "E0964" => ("arguments a callee runs at the same time conflict", Ownership,
                    "A function may run a function value it was handed in a task while the code beside the task uses a second argument. Inside the function nothing says what the closures captured, so the call is checked instead: the same closure passed twice when it writes what it captured, or two arguments where one writes something the other reads or writes, is a data race (conc.async/B4). A declared function captures nothing and always passes.",
                    "func both(f: func(), g: func()) {\n    let h = ThreadPool.spawn { f() }\n    g()\n    h.join()!\n}\nlet bump = || { n += 1 }\nboth(bump, bump)   // error: one closure writing `n`, twice at once\n// fix: two closures over different variables, or an `Atomic`"),
                "E0962" => ("a task that shares a rack changes it", Ownership,
                    "A task that borrows its frame and the code before its join may read one rack at the same time (mem.racks/RK16). Neither may change it there: not by writing a node through a link, not by an insert or a delete, and not by storing a link anywhere, since a stored link is recorded with its rack so a delete can find it, and both sides' stores would write that record. The fix is to record the change in a `Staged` buffer, whose links aren't recorded, and apply it after the join. A loop over `rack.nodes()` is a read.",
                    "let h = ThreadPool.spawn { for e in w.nodes() { if e.hp <= 0 { w.delete(e) } } }   // error\nlet n = count(w)\n// fix: record it, apply after the join\nlet h = ThreadPool.spawn {\n    mut ops = w.staged()\n    for e in w.nodes() { if e.hp <= 0 { ops.delete(e.id, e) } }\n    ops\n}\nlet n = count(w)\nw.apply(h.join()!)"),
                "E0963" => ("a relink function captured a link", Ownership,
                    "`ops.relink(key, n, to, f)` keeps `f` until the buffer applies, and calls it then with the node `n` names and the link `to`. The apply checks that both are still alive, and skips the change if either is being deleted. A link `f` captured itself is one nothing checks, so it may not capture a link or a `Local` box at all (mem.racks/RK20).",
                    "ops.relink(k, n, other, |mutate x: Node, to: Link<Node>| x.next = target)   // error: captures `target`\n// fix: pass it as `to`\nops.relink(k, n, target, |mutate x: Node, to: Link<Node>| x.next = to)"),
                "E0960" => ("a task and the code before its join touch a place one of them writes", Ownership,
                    "A task joined in the block that spawned it borrows from the frame instead of taking a copy, and may run at the same time as the code between the spawn and the join. So the borrow rules have to hold between the two: if one writes a place, the other may not read or write it. Places compare by field path, so `p.x` on one side and `p.y` on the other is fine, and both may read the same thing (conc.async/B2).",
                    "let h = ThreadPool.spawn { count += 1 }   // error\nprint(count)\nh.join()!\n// fix: separate results, combined after\nlet h = ThreadPool.spawn { left_sum(v) }\nlet b = right_sum(v)\nlet total = h.join()! + b"),
                "E0961" => ("a task and the code beside it both name a `Local` box, a `@local` value or a function value from a field", Ownership,
                    "A `Local` box, a `@local` value, or a value holding either, may be named by a borrowing task or by the code before its join, not both, and so may a function value taken from a field, a container or a call (conc.async/B3). A `Local` box takes no lock, two `@local` values may reach the same state behind them (mem.resources/RL3), and two such function values may be copies of one closure that writes what it captured. A function-typed parameter is different: the function's callers are checked for what they pass (B4, E0964).",
                    "let t = ThreadPool.spawn { (h.f)() }   // error: `h.f` and `h.g` may be one closure\n(h.g)()\nt.join()!\n// fix: call them on one side, or take them as parameters so each call is checked"),
                "E0959" => ("a part of a value read after it was moved out", Ownership,
                    "Handing on a field or tuple element of a value you own moves just that part out: `queue.push(req.body)`, `let (n, list) = t`, `let old = p.f` ahead of `p.f = …`. The rest of the value stays yours, but the part holds nothing until it's assigned again. Reading it, or using the whole value (passing it, returning it, calling a method on it), in that stretch would read the empty slot. Assigning the part makes the value whole again (mem.ownership/O12, O13).",
                    "queue.push(req.body)\nlog(\"{req.id}\")       // fine: `req.id` is still there\narchive(req)            // error: `req.body` was moved out\n// fix: put a new one in first\nreq.body = Vec.new()\narchive(req)"),
                "E0958" => ("a field view read after the field was written over", Ownership,
                    "`let old = p.f` on a field that isn't Copy is a view: the struct still holds the storage (mem.borrowing/S1). Writing over `p.f` frees that storage, so reading `old` afterwards reads freed memory (S5).\n\nThe consume-and-replace pattern is still fine: when `p.f = …` comes later in the same block, with no `return`, `break`, `continue` or `try` in between or in the refill itself, the read is a move and `old` owns what it read. Anywhere else, the refill might not run, so the read stays a view.",
                    "let old = self.log\nif stop { return 0 }\nself.log = Vec.new()\nreturn old.len()       // error: `self.log` was written over\n// fix: refill first, then return\nlet old = self.log\nself.log = Vec.new()\nif stop { return 0 }\nreturn old.len()"),
                "E0957" => ("a box's holder changed while a binding still reads the box", Ownership,
                    "`if s.next? as n` and `Cons(_, rest)` read a box where its holder keeps it, and the binding is a borrow until its block ends. Giving the holder away, moving it, assigning over the field or calling something that replaces it would free the box under the binding, which then reads freed memory.\n\nFinish with the binding first: do the change after the block that bound it.",
                    "if (*first).next? as n {\n    drop(first)               // error: `n` still reads inside it\n    println(n.label)\n}\n// fix: use `n`, then let the block end\nif (*first).next? as n {\n    println(n.label)\n}\ndrop(first)"),
                "E0956" => ("a box read back out of its aggregate, given away", Ownership,
                    "A `Heap` stored in a field or an enum payload belongs to what holds it, and that value's release frees the block. Reading it back out, with `if s.next? as n` or a pattern like `Cons(_, rest)`, is a borrow: the binding is a name for the box where it sits, and it owes nothing.\n\nSo giving that binding away, to `drop`, a `take` parameter, a new binding or a `return`, would be a second owner, and both would free the block. Use it where it is: a parameter that borrows accepts it. When the slot is an optional (`next: Heap<Node>?`), `take` empties it and moves the box out, leaving `none` behind. A box in an enum payload has no empty state to leave, so nothing moves it out.\n\nA bare optional local is different: `Heap<T>?` is a wrapper, not an aggregate, so `if o? as h` hands `h` the box and the obligation with it.",
                    "if (*first).next? as n {\n    println(n.label)          // fine: reading it where it is\n    drop(n)                   // error: `(*first).next` still holds it\n}\n// fix: move it out explicitly\nlet n = take s.next"),
                "E0880" => ("a field dropped by hand that its aggregate already owns", Ownership,
                    "Storing a `Heap` in a field moves it in. The aggregate's release hands it back when the aggregate dies — that is what makes a `Heap` field and a `Vec` field alike work without anything being written at the use site.\n\nA hand-drop of the same field is a second owner, and both of them run: the drop frees the block and the aggregate's release frees it again, which the allocator reports as a double free rather than as anything to do with the line that caused it.\n\nThe other way out would be for `drop` to quietly do nothing on a field, and that is worse — the author wrote a consume and got none, and whether `drop(x)` frees anything would depend on whether `x` is a binding or a projection.",
                    "struct Holder { inner: Heap<Big> }\nlet h = Holder { inner: Heap(Big(…)) }\ndrop(h.inner)                 // error: `h` gives it back already\n// fix: drop the whole thing, or just let it go out of scope\ndrop(h)"),
                "E0879" => ("a container's own value returned as if it were the caller's", Ownership,
                    "`m.get(k)` reads the value where the map keeps it — that is what makes a lookup cheap, and it is why the map still holds it afterwards. A function whose return type is `Vec<i64>` promises the caller something to own, so handing that lookup straight back gives two names to one buffer: the caller frees it, the map still points at it.\n\nThe shape that hides this is `??`. `m.get(k) ?? Vec.new()` is the map's vector on one path and a fresh one on the other, and the line doesn't say which. Nothing can be right for both, so it's rejected here rather than decided at runtime.\n\nThe fix is a copy, and the copy is written down: `get_clone` on `Vec` and `Map`, or `.clone()` on what a lookup answers with.",
                    "func lookup(index: Map<string, Vec<i64>>, word: string) -> Vec<i64> {\n    return index.get(word) ?? Vec.new()   // error: the map still holds it\n}\n// fix: hand back a copy\nfunc lookup(index: Map<string, Vec<i64>>, word: string) -> Vec<i64> {\n    return index.get_clone(word) ?? Vec.new()\n}"),
                "E0881" => ("a resource that would leak if a `try` fails", Ownership,
                    "A resource has to be consumed on every way out of its scope, and `try` is one of them: when the call it guards fails, the error goes straight to the caller and nothing in between runs. So a `try` between acquiring a resource and consuming it is a leak on the error path — invisible, because the happy path closes it and the tests take the happy path.\n\n`ensure` is the answer and the reason it exists: it commits the cleanup at the point of acquisition, so every exit from that scope runs it, including the ones written as `try`. Consuming the resource explicitly later cancels the ensure (mem.linear/L6), so the happy path still reads the way it did.",
                    "let file = try File.open(path)\nlet header = try file.read_header()   // error: `file` would leak if this fails\n// fix: commit the cleanup first\nlet file = try File.open(path)\nensure file.close()\nlet header = try file.read_header()"),
                "E1031" => ("a resource still being built or passed when the code leaves early", Ownership,
                    "Struct fields and call arguments run left to right, and each is stored as it runs. A resource already in a half-built literal or handed to a call that hasn't happened yet has no name, so no `ensure` can cover it: when a later field's or argument's `try` fails, the error leaves the function and nothing closes it.\n\nRun the `try` first. Bind its result with `let` before the resource is made, then build the value or make the call, so the resource exists only once nothing between it and its owner can fail. Moving only the `try` out of the literal isn't enough when the resource was made earlier under a name: it then leaks under that name instead (E0881). A `try` in a plain field before any resource field is fine: when it fails, no resource exists yet.",
                    "let h = Holds(c: Conn.open(), n: try get(n))   // error: this `Holds` would leak if this fails\n// fix: run the `try` first\nlet n2 = try get(n)\nlet h = Holds(c: Conn.open(), n: n2)"),
                "E0882" => ("a statement between acquiring a resource and committing its cleanup", Ownership,
                    "A linear value is owed a consumption from the moment it exists. Between the line that acquires it and the line that commits the cleanup, nothing is scheduled to close it — and a panic on any line in that gap takes the task down without running anything. There is no destructor behind it; the handle is simply gone.\n\nE0881 already refuses a `try` in that gap, because a failing `try` is an exit written in the source. A panic is the same leak through an exit nothing marks: an index, an overflow, a call that asserts. Rather than a house rule about keeping the gap short, the gap has to be empty — the statement after an acquisition commits it.\n\nCommitting means `ensure`, a consuming call, a move, or handing it back. `ensure` is the usual one, and consuming the value later cancels it (mem.linear/L6), so the happy path reads unchanged. Two values acquired together may take one statement each; each `ensure` shortens the window, and registering them in acquisition order is what makes the LIFO teardown come out right.",
                    "let file = try File.open(path)\nlet limit = config.read_limit()   // error: a panic here leaks `file`\nensure file.close()\n// fix: commit first, then do the work\nlet file = try File.open(path)\nensure file.close()\nlet limit = config.read_limit()"),
                "E0908" => ("an `ensure` that consumes nothing", Ownership,
                    "`ensure` schedules its body to run at scope exit, and what that body consumes is what the `ensure` commits (mem.linear/L4). A body that only reads the resource — a method taking plain `self`, a field read passed along — commits nothing, so the resource is still owed and nothing will close it.\n\nThe consume can sit anywhere in the body: `ensure c.close()`, `ensure finish(c)`, and `ensure log.record(c.close())` all commit `c`.",
                    "let c = Conn.open(1)\nensure c.peek()           // error: `peek` borrows `c`\n// fix: a consuming method\nlet c = Conn.open(1)\nensure c.close()"),
                "E0883" => ("cannot give away a const", Ownership,
                    "A `const` is one value the whole program reads (mem.ownership/O11). No function owns it, so none of them can hand it to a `take` parameter or store it into an aggregate — doing so would leave every other reader holding something that\'s gone.\n\nA Copy const never hits this: a scalar, a `string` or a small struct is copied into the `take` rather than given (mem.parameters/PM6b), and nothing is written at the call. What reaches here is a const that owns heap, where producing another one allocates — so the clone is written, like every other allocation.",
                    "const NAMES: Vec<string> = [\"a\", \"b\"]\ntake_it(NAMES)          // error: NAMES isn\'t yours to give\n// fix: hand over a copy\ntake_it(NAMES.clone())"),
                "E0884" => ("one expression takes two locks at once", Type,
                    "An inline `.read()`/`.write()`/`.lock()` holds its lock until the expression it starts ends (conc.sync/R5). Two of them in one expression therefore hold two locks at the same time, and two tasks that do that in opposite orders wait on each other forever (conc.sync/DL4). Give each access a statement of its own, or copy the value out with `.get()` first.",
                    "println(\"{s.read().theme} {s.read().size}\")   // error: two locks\n// fix:\nlet theme = s.read().theme\nlet size = s.read().size\nprintln(\"{theme} {size}\")"),
                "E0898" => ("two blocks defining the same method on one type", Type,
                    "A type has one method per name (type.generics/MN1). Two blocks each defining it — two `extend` blocks, or two conformances that both write a `label` — used to be accepted, with the block read last winning silently, so reordering two files changed what a program did.\n\nWhen two interfaces want the same method with the same signature, one implementation serves both (MN2): one block defines it, the other leaves it out. When they want different signatures, the second conformance goes on a nominal type of its own (MN3), which shares the bytes and carries its own conformances. That is a rule about one name, not about ownership; Rask has no orphan rule.",
                    "Doc implements Labeled {\n    func label(self) -> string { … }\n}\nDoc implements Tagged {\n    func label(self) -> i64 { … }      // error: `Doc` already defines `label`\n}\n// fix:\ntype TaggedDoc = Doc\nTaggedDoc implements Tagged {\n    func label(self) -> i64 { … }\n}"),
                "E1039" => ("a method `@binary` already writes, written again", Type,
                    "A `@binary` struct gets `build`, `build_into`, `parse` and `from_bytes` written from its field specifiers (type.binary/G1–G3). A type has one method per name (type.generics/MN2), so an `extend` block can't write one of those again. It used to pass the checker, and codegen then found neither body.\n\nRename your method, or drop it and call the generated one.",
                    "@binary\nstruct Pkt { a: u8 }\nextend Pkt {\n    func build(self) -> Vec<u8> { … }   // error: `Pkt` is `@binary`, so it already has `build`\n}\n// fix:\nextend Pkt {\n    func encode(self) -> Vec<u8> { … }\n}"),
                "E0806" => ("a conformance writing a method the standard library already gives the type", Type,
                    "A type has one method per name (type.generics/MN2). A program may conform `f64` to its own interface (XC2), but not with a method `f64` already has, like `sqrt`: that gave it two bodies under one name, and calls found the standard library's, so the program's never ran. The standard library is part of every program, so this is the same clash as two blocks of the program's own (E0898).\n\nRename the method in the interface if the interface is yours. Otherwise conform a nominal type of your own: it shares the bytes and carries its own methods (MN3).",
                    "interface Rooty { func sqrt(self) -> string }\nf64 implements Rooty {\n    func sqrt(self) -> string { … }   // error: `f64` already has `sqrt`\n}\n// fix:\ntype Root = f64\nRoot implements Rooty {\n    func sqrt(self) -> string { … }\n}"),
                "E0897" => ("a method called on an interface's name", Type,
                    "An interface names what a type can do. Its methods are ordinary methods of every type that implements it (type.generics/MN1), so they run on a value: `d.label()`, not `Labeled.label(d)`. There is no interface-qualified call; if two interfaces want the same method name on one type with different signatures, the second conformance goes on a nominal type of its own (MN3).",
                    "interface Labeled { func label(self) -> string }\nDoc implements Labeled { func label(self) -> string { … } }\n\nlet d = Doc(n: 1)\nLabeled.label(d)      // error: `Labeled` is an interface\n// fix:\nd.label()"),
                "E0893" => ("a plain method inside an `implements` block", Type,
                    "An `implements` block is the contract. It holds the methods the interface declares (and the ones its parent interfaces declare), nothing else, so a reader can see exactly what the interface asks of the type by reading the block. A helper the interface never asked for is a plain method, and plain methods live in the type's own `extend T { }` block (type.generics/CD2).",
                    "interface Reader {\n    func read(mutate self, buf: Buffer) -> usize or IoError\n}\nLogSource implements Reader {\n    func read(mutate self, buf: Buffer) -> usize or IoError { … }\n    func rewind(mutate self) { … }        // error: `rewind` is not part of `Reader`\n}\n// fix:\nextend LogSource {\n    func rewind(mutate self) { … }\n}"),
                "E0889" => ("two conformances of one interface with a method a call can't choose between", Type,
                    "A type may conform to `Render<Html>` and `Render<Json>` at once — separate conformances with separate signatures and separate associated types. Each can have its own `render`, and a call picks one by its arguments, the way `x * 2.0` and `x * meters` pick their `Mul` (type.generics/GT7). That needs the arguments to differ. When both methods take the same arguments, `x.render(…)` has nothing to choose by.\n\nThe second conformance then goes on a nominal type of its own: `type Loud = Doc` shares the bytes and carries its own conformances (type.aliases/T2, T13). This is a rule about one name, not about ownership — who declared the type or the interface never enters into it, and Rask has no orphan rule.",
                    "interface Make<T> {\n    func make(self) -> T\n}\nReport implements Make<Html> {\n    func make(self) -> Html { … }\n}\nReport implements Make<Json> {     // error: both `make`s take nothing\n    func make(self) -> Json { … }\n}"),
                "E0888" => ("a conformance method whose signature isn\'t the one the interface asked for", Type,
                    "The method is there; what it takes or answers with isn\'t what the interface declared. An interface with type parameters is the usual way to land here — `interface Scale<Rhs>` requires `scale(self, k: Rhs)`, and the conformance header decides what `Rhs` is, so `Meters implements Scale<f64>` needs `k: f64` and nothing else.\n\nThis used to be reported as a missing method, which sent people looking for a method that was right there.",
                    "interface Scale<Rhs> {\n    func scale(self, k: Rhs) -> Self\n}\nMeters implements Scale<f64> {\n    func scale(self, k: i64) -> Meters { … }   // error: Scale<f64> asks for `k: f64`\n}"),
                "E0885" => ("a generic interface or type used with the wrong number of type arguments", Type,
                    "An interface's type parameter is substituted through every signature the interface requires, before any of them is checked. `interface Scale<Rhs> { func scale(self, k: Rhs) -> Self }` asks each conformance what `Rhs` is, and until it says, there is nothing to check an implementation against.\n\nA parameter declared with a default — `interface Mul<Rhs = Self>` — may be left out, and means the default. One without a default has to be written.\n\nThe same count applies where a variant names its enum: `Slot<i64>.Full(1)` writes one argument per parameter of `enum Slot<T>`, and `Slot.Full(1)` writes none and lets the payload decide. `Slot<i64, i64>.Full(1)` has an argument with no parameter to bind, and `Shape<i64>.Circle(…)` gives arguments to an enum that declares none.\n\nAnd wherever a type is written — a parameter, field, annotation, `extend` header, struct literal: `Box2<i64, string>` for `struct Box2<T>`, `Vec<i64, i64>` and `Map<string>` all name nothing. `Shared<T, S = Readers>` is the one type whose last parameter has a default, so `Shared<i64>` is fine.",
                    "interface Scale<Rhs> {\n    func scale(self, k: Rhs) -> Self\n}\nMeters implements Scale { … }     // error: Scale takes 1 type argument, found 0\n// fix: say what it is\nMeters implements Scale<f64> { … }"),
                "E0886" => ("a conformance that leaves an associated type unanswered", Type,
                    "An associated type is the conformance's to name: the interface says `type Out` and each conformance says what its `Out` is. It is read off the conformance rather than inferred from the method bodies, which is what makes it a lookup with one answer instead of a search with several.\n\nThe interface can supply a default — `type Out = Self` — and then a conformance may stay silent. Without one, the block has to say.",
                    "interface Mul<Rhs> {\n    type Out\n    func mul(self, rhs: Rhs) -> Self.Out\n}\nMeters implements Mul<f64> {      // error: doesn\'t say what `Out` is\n    func mul(self, k: f64) -> Meters { … }\n}\n// fix:\nMeters implements Mul<f64> {\n    type Out = Meters\n    func mul(self, k: f64) -> Meters { … }\n}"),
                "E0887" => ("an associated type nobody declared", Type,
                    "`type X = …` in a conformance answers an associated type one of the block\'s interfaces declared, and `Self.X` in an interface signature names one that interface declares. A name that matches neither is either a typo or a member that was never added to the interface.",
                    "interface Mul<Rhs> {\n    type Out\n    func mul(self, rhs: Rhs) -> Self.Out\n}\nMeters implements Mul<f64> {\n    type Ouput = Meters            // error: no associated type `Ouput`\n}"),
                "E0895" => ("a literal operand more than one conformance could take", Type,
                    "A bare literal takes its type from what it is used with. `3 * duration` has nothing to take it from — the right operand isn\'t a number — so the type comes from the conformance instead: whichever primitive forms this pair with `Duration`.\n\nWhen more than one does, there is no one answer, and defaulting the literal would silently pick a pair the author didn\'t name. A suffix says which.",
                    "i64 implements Mul<Tick> { … }\ni32 implements Mul<Tick> { … }\nlet n = 3 * tick        // error: could be any of i64, i32\n// fix:\nlet n = 3i64 * tick"),
                "E0894" => ("an operator whose operand pair names no conformance", Type,
                    "`a * b` is resolved from both operand types, in order, against a conformance somebody declared (type.operator-resolution/OR1). Until `Meters implements Mul<f64>` exists, nothing says what `Meters * f64` means or what type it answers with — and the left operand having a method called `mul` isn\'t that: the header is what registers the pair.\n\nThe conformance may be written by a package that owns neither type, which is how `2.0 * meters` becomes writable at all.\n\nPrimitive pairs are the language\'s own — `i64 + i64` needs nothing declared, and a mismatched one is E0382 instead.",
                    "struct Meters { v: f64 }\nextend Meters {\n    func mul(self, k: f64) -> Meters { … }\n}\nlet scaled = m * 2.0     // error: no `*` between `Meters` and `f64`\n// fix: the same body, under a header\nMeters implements Mul<f64> {\n    func mul(self, k: f64) -> Meters { … }\n}"),
                "E1019" => ("a program's block on a SIMD vector type", Type,
                    "`Lanes<T, N>` and its short names (`f32x4`, `i32x8`, …) are compiler-provided. Their methods are the standard library's, and a program's `extend` or `implements` block on one has nowhere to put its methods: the block used to be accepted and the methods simply didn't exist.\n\nA function that takes the vector does the same job, and a struct wrapping one can take any method or conformance.",
                    "extend Lanes<T, N> {               // error: a program can't add to `Lanes`\n    func twice(self) -> i32 { … }\n}\n// fix: a function\nfunc twice<comptime N: usize>(v: Lanes<f32, N>) -> i32 { … }"),
                "E0892" => ("an inherent method on a primitive", Type,
                    "`extend f64 { … }` adds nothing anyone can call: a primitive\'s methods come from a closed table in the compiler, and a block like this used to register nowhere at all — the method silently didn\'t exist, and the error turned up at the call site instead of at the block.\n\nA conformance is different. `f64 implements Mul<Meters>` registers against an interface, and the pair `(f64, Meters)` is what the operator resolves on — which is how `2.0 * meters` becomes writable by a package that owns neither type (type.operator-resolution/OR6).",
                    "extend f64 {                       // error: inherent method on a primitive\n    func doubled(self) -> f64 { … }\n}\n// fix: a conformance, on an interface that says what the operation is\nf64 implements Mul<Meters> {\n    type Out = Meters\n    func mul(self, m: Meters) -> Meters { … }\n}"),
                "E0890" => ("recursive type has no size", Type,
                    "A struct or enum reaches itself through inline storage only, so no finite layout exists: room for the value inside it means room for the one inside that. Fields, variant payloads, `T?`, tuples and arrays are all inline. `Heap<T>` puts the value in a block of its own and leaves the address in the field — the one for a list or a tree, where each node has a single owner. `Rack` plus `Link<T>?` is the one for nodes that point at each other or need identity. E0314 is the inference occurs-check, where a type variable turns up inside its own binding; this one is about a declaration.",
                    "struct Node {\n    value: i64\n    next: Node?    // error: `Node` contains itself\n}\n// fix: next: Heap<Node>?"),
                "E0855" => ("`@allow` names nothing, or `@warn` turns nothing on", Type,
                    "`@allow(...)` takes one compiler warning name or one lint rule id. A name that matches neither suppresses nothing, and the warning fires as if the annotation weren't there — which reads exactly like a warning you suppressed correctly that later stopped firing on its own. `@warn(...)` is refused for the same reason: no warning is turned on from an attribute yet, so it would look like it worked and change nothing. The one opt-in that exists, `blocking_print`, is about the whole build and is turned on with `--warn blocking_print`.",
                    "@allow(torn_lock_updat)      // error: names nothing\n// fix: spell it out\n@allow(torn_lock_update)\n\n@warn(blocking_print)        // error: turns nothing on\n// fix: rask check main.rk --warn blocking_print"),
                "E0899" => ("a part of a borrowed value given away", Ownership,
                    "Matching a value you only borrowed doesn't take it apart. The bindings in the arm are views into the caller's value, so they don't have to be consumed, and they can't be given away either — the same rule a borrowed parameter has (E0835).\n\nTake the value (`take s`) and the parts are yours: then each one has to be consumed.",
                    "func peek(s: Slot) -> i64 {\n    match s {\n        Slot.Empty => return 0,\n        Slot.Full(c) => { c.close()  return 1 }   // error\n    }\n}\n// fix: func finish(take s: Slot)"),
                "E0891" => ("a closure gives away what it captured", Ownership,
                    "A closure's body can read and write what it captured, never give it away — whether the closure points at the variable or carried it into its environment (mem.closures/CM4). Nothing says how many times a closure runs: one `close()` in the body reads as one consumption and is any number at runtime, so a closure handed to something that calls it twice closes the same handle twice.\n\nPass the value in instead. A `take` parameter is a fresh argument on every call, so consuming it is fine and reusing one value is the ordinary use-after-move error. Work that runs once as a task is a task block, which isn't a closure and may consume what it captures.",
                    "func twice(f: func()) { f()  f() }\n\nlet c = Conn.open(1)\ntwice(|| { c.close() })       // error: two calls, one `c`\n// fix: the value is an argument\nlet close_it = |take c: Conn| { c.close() }\nclose_it(c)\n// or, for a task\nspawn { c.close() }.detach()"),
                "E0913" => ("a linear value captured by a closure that outlives its frame", Ownership,
                    "A closure that is returned or stored moves its captures into its environment (mem.closures/CM2), and its body can't give a capture away (CM4). A `@resource` or `Heap<T>` moved there would never be consumed, so the capture is refused.\n\nHand the value over as an argument the closure takes instead, a `|take v: T|` parameter. Work that runs once as a task is a task block, which may capture the value and consume it.",
                    "func make_reader() -> func() -> i32 {\n    let c = Conn.open(1)\n    return || peek(c)          // error: `c` would be stranded in the closure\n}\n// fix: the caller hands it in\nfunc make_reader() -> func(take Conn) -> i32 {\n    return |take c: Conn| { ensure c.close()  return peek(c) }\n}"),
                "E0910" => ("a `take self` method called through a link", Ownership,
                    "A link reads like its node: `l.field` is the node's field and `l.method()` the node's method (mem.racks/RK2). The rack owns the node for its whole life (RK1), so a method that consumes its receiver can't be called through a link — it would move the node out from under the rack and every other link to it.\n\n`self` and `mutate self` methods are fine: they borrow the node in place. To end a node's life, delete it through the rack.",
                    "extend Task { func finish(take self) -> string { … } }\nlet l = rack.insert(Task(…))\nl.finish()                 // error: would move the node out of the rack\n// fix: borrow it\nextend Task { func summary(self) -> string { … } }\nl.summary()"),
                "E0907" => ("a closure returns what it captured", Ownership,
                    "A closure can't give away what it captured (mem.closures/CM4), and returning it is giving it away. A closure that stays in its frame holds the variable's address, so the caller would get a second name for a value the enclosing scope still owns; one that carried it holds it in its environment, and the next call would hand out the same value again.\n\nReturn a copy, and the cost shows.",
                    "let b = Bag(items: [1, 2])\nlet f = || b               // error: `b` is still the scope's\n// fix: a copy per call\nlet f = || b.clone()"),
                "E0896" => ("a task writes a capture nothing reads back", Ownership,
                    "A closure handed to `spawn` gets a copy of everything it captured, and that copy lives in the task's environment, which dies when the task does. So a write to a capture only reaches the task's own copy — the counter in the task is not the counter the parent prints, and `join()` hands back the closure's return value, not its captures.\n\nThe write is provably thrown away, which is why this is an error rather than a warning: there is no program that wants it.\n\nA read only saves a write if the read itself reaches a use. `for i in 0..10 { total += i }` reads every write — on the next iteration — and still throws the whole accumulation away, so it is rejected too.\n\nTwo fixes, depending on what the value is for. If the parent needs to see it, share it: `Shared` reached through a clone is one value both sides hold. If the task is computing an answer, return it and read it off `join()`.",
                    "mut count = 0\nspawn { count += 1 }     // error: lands on the task's copy\n// fix: one value, two holders\nlet total = Shared.new(0)\nlet t = total.clone()\nspawn { with t.write() as c { c += 1 } }"),
                "R0001" => ("division by zero", Runtime,
                    "Integer division and remainder by zero have no answer, so the program stops rather than continuing with a number nobody chose. Check the divisor first, or use a form that hands back an absence.\n\nThe same check at compile time reports this code too: a `comptime` block that divides by zero fails the fold with it.",
                    "let avg = total / count      // panics when `count` is 0\n// fix: decide what zero means here\nlet avg = if count == 0 { 0 } else { total / count }"),
                "R0002" => ("index out of bounds", Runtime,
                    "Every index into a Vec, an array or a string is range-checked at the access (std.collections/V1). A negative or too-large index panics — there is no wraparound and no negative-from-end indexing, because both turn a bug into a different value rather than into a stop.\n\n`get` is the form that answers `T?` instead of panicking.",
                    "let x = xs[i]                // panics when `i >= xs.len()`\n// fix: ask instead of assume\nlet x = xs.get(i) ?? default"),
                "R0003" => ("variable not found at run time", Runtime,
                    "The interpreter reached a name that isn't bound. This is almost always a compiler bug rather than a program one — an undefined name is E0341 at check time — so it usually means a lowering or scoping path let something through.",
                    "// no user-level fix: report it with the program that produced it"),
                "R0004" => ("function not found at run time", Runtime,
                    "A call reached a function the interpreter doesn't have. Check the spelling and the import, but if the name is a stdlib one this usually means the backend hasn't implemented it — a declaration marked `@unimplemented`, or one whose native symbol only exists on the other backend.",
                    "Timer.after(d)               // `@unimplemented`: no backend has it yet\n// fix: use a built alternative (`time.sleep` in a task)"),
                "R0005" => ("type error at run time", Runtime,
                    "A value turned out not to be the shape the operation needed. Most of these are caught at check time, so one arriving here usually means a type the checker left open — an inference variable that reached the interpreter as a guess.\n\nAn annotation on the binding is the usual fix, and worth reporting either way.",
                    "let xs = Vec.new()           // element type never settles\n// fix: say what it holds\nlet xs: Vec<i64> = Vec.new()"),
                "R0006" => ("wrong number of arguments", Runtime,
                    "A call reached the interpreter with an argument count the function doesn't take. Arity is checked at compile time (E0310), so this usually means a call built by the compiler itself — a desugaring or a generated method.",
                    "// no user-level fix: report it with the program that produced it"),
                "R0007" => ("no such method at run time", Runtime,
                    "The receiver has no method by this name. Method resolution happens at check time (E0313), so reaching here means the receiver's type was still open when it was checked — the call was deferred and the type it settled on has no such method.",
                    "let v = load()               // return type never settles\nv.push(1)                    // no `push` on what it became\n// fix: annotate the binding"),
                "R0008" => ("no such field at run time", Runtime,
                    "The value has no field by this name. Like R0007, this is the deferred half of a check that normally happens at compile time (E0312).",
                    "// annotate the binding whose type stayed open"),
                "R0009" => ("a closed resource was used", Runtime,
                    "A `@resource` is consumed exactly once, and the operations on it stop working after that. The compiler proves this for a value it can follow (E0800, use after move), so one arriving here got past it — usually through a container, a closure capture, or a dynamic path.",
                    "file.close()!\nfile.write(\"x\")!             // the handle is spent\n// fix: order the uses, or reopen"),
                "R0010" => ("panic", Runtime,
                    "Something called `panic(…)`, or a check the runtime performs failed and reported itself as one. The task unwinds: every `ensure` on the way out runs, locks release without poisoning, and the process exits 101 (ctrl.panic).\n\nThe message is the program's own, so what to do about it depends on what raised it.",
                    "panic(\"unreachable state: {tag}\")"),
                "R0011" => ("no arm matched", Runtime,
                    "A `match` reached a value none of its arms cover. Exhaustiveness is checked at compile time (E0340), so this means the scrutinee held something the checker didn't know it could — usually an integer-backed enum decoded from outside the program.",
                    "match tag_from_wire() {\n    Ok => …\n    Err => …                 // and the wire said 7\n}\n// fix: cover the rest\n_ => return DecodeError.UnknownTag"),
                "R0012" => ("more than one entry point", Runtime,
                    "A program has exactly one place to start. Both a `func main()` and an `@entry` function, or two `@entry` functions, leave nothing to pick between.",
                    "func main() { … }\n@entry func start() { … }    // two entry points\n// fix: keep one"),
                "R0013" => ("no entry point", Runtime,
                    "Nothing in the program says where to start. Add `func main()`, or mark a function `@entry`.\n\nA library doesn't need one — this is only an error for something being run.",
                    "// fix: give it a start\nfunc main() { … }"),
                "R0014" => ("assertion failed", Runtime,
                    "An `assert` found its condition false. The message shows both operands where the assertion was a comparison, so the two values are in front of you rather than one line up.\n\nAsserts are on in every build: an invariant worth writing down is worth checking where it matters.",
                    "assert total == expected\n// assertion failed: 41 == 42 (left: 41, right: 42)"),
                "R0015" => ("check failed", Runtime,
                    "A `check` found its condition false. Unlike `assert`, a failed `check` records the failure and lets the test carry on, so one run reports every one it finds instead of stopping at the first.",
                    "check a == 1\ncheck b == 2                 // both are reported"),
                "R0016" => ("`!` on a value that was absent", Runtime,
                    "`!` takes the payload of a `T?` and panics when there isn't one (type.optionals/OPT13). That's the point of the spelling — it's the short way to say \"I know this is here\", and it's loud when you were wrong.\n\n`??` substitutes a value instead, and `x is T as v` tests for one first.",
                    "let user = find(id)!         // panics when there's no such user\n// fix: say what happens when it's absent\nlet user = find(id) ?? guest()"),
                "R0017" => ("runtime error", Runtime,
                    "A runtime failure with no more specific code — the message carries what happened. If it reads like a compile error, it is one that reached the interpreter instead of the checker, and is worth reporting.",
                    "// no fixed shape: read the message"),
                "R0018" => ("arithmetic overflowed", Runtime,
                    "Arithmetic panics on overflow in every build, release included (type.overflow/OV1). A number that doesn't fit is a bug, and the alternatives — wrapping silently, or being undefined — both turn it into a wrong answer somewhere else.\n\nWhere wrapping *is* the intent, `Wrapping<T>` from `num` says so. Where it might not fit, `checked_add` and its siblings answer `T?`.\n\nThe same check at compile time reports this code too: a `comptime` block that overflows fails the fold with it.",
                    "let n = a + b                // panics when it doesn't fit\n// fix: say which\nlet n = a.checked_add(b) ?? i64.MAX"),
                "R0019" => ("`!` on a value that was an error", Runtime,
                    "`!` takes the ok payload of a `T or E` and panics on the error branch, using the error's own `message()` (type.errors/ER15). So the panic says what went wrong rather than just that something did.\n\n`try` sends the error to the caller instead, and `catch e =>` handles it here.",
                    "let cfg = load(path)!        // panics with the error's message\n// fix: propagate or handle\nlet cfg = try load(path)"),
                "R0022" => ("main returned an error", Runtime,
                    "`main` can return `T or E`, and an error out of it is a failed run: the message is printed and the process exits 1 (struct.targets/EX4). That's the whole mechanism — there is no separate exit-code plumbing to write.",
                    "func main() -> () or IoError {\n    try run()\n}\n// an error here prints its message and exits 1"),
                "R0023" => ("recursion too deep", Runtime,
                    "The interpreter spends one host stack frame per Rask call and those frames are large, so it moves onto a fresh stack every few hundred calls rather than overflowing. That chain is capped — around a gigabyte of live stack — so a recursion that never terminates stops here with a message instead of taking the machine down.\n\nCheck the base case if this was meant to terminate. Otherwise rewrite it as a loop, or run it natively with `rask run`, which has no such limit.",
                    "func depth(n: i64) -> i64 { return depth(n + 1) }   // never terminates\n// fix: give it a base case"),
                "W0303" => ("`discard` on a Copy type frees nothing", Type,
                    "`discard` exists to end a value\'s life before its scope does — to release the memory it owns at a point you choose rather than at the closing brace. A Copy type owns no memory, so there is nothing to release and the statement reads as a cost it doesn\'t pay (mem.ownership/D2).\n\nIt does still put the name out of use, which is D1 and holds for every type. If that was the point, a comment says so more clearly than a `discard` that looks like cleanup.",
                    "let n = 7\ndiscard n            // warning: frees nothing\n// fix: drop the line\nlet n = 7"),
                "W0302" => ("range step runs the wrong way, so the range is empty", Type,
                    "A positive step on a descending range, or a negative step on an ascending one, never reaches the far end — the loop body runs zero times (ctrl.ranges/SP1-SP2). That is legal and almost never intended, so it's a warning rather than an error. Match the step's sign to the range's direction, or swap the endpoints.",
                    "for i in (10..0).step(1) { … }   // warning: runs zero times\n// fix: descend\nfor i in (10..0).step(-1) { … }\n// or ascend\nfor i in (0..10).step(1) { … }"),
            },
        }
    }
}

impl ErrorCodeRegistry {
    pub fn get(&self, code: &str) -> Option<&ErrorCodeInfo> {
        self.codes.get(code)
    }

    pub fn all(&self) -> impl Iterator<Item = &ErrorCodeInfo> {
        self.codes.values()
    }
}

// ─── Registry audit ────────────────────────────────────────
// The registry and the emitters are two hand-maintained lists that have to
// agree, and nothing made them. `register_codes!` builds a HashMap, so a
// duplicate code is a silent overwrite rather than an `unreachable_patterns`
// warning — E0831 was registered twice and the later entry won, so anyone who
// hit "`??` on a value that is always there" and ran `rask explain E0831` got
// an explanation about `using` clauses on `main` instead (#892).
//
// These read each crate's `src/diagnostic.rs` and this file as text, so
// they're derived from what the compiler actually does rather than from a list
// someone has to remember to update.
#[cfg(test)]
mod registry_audit {
    use super::ErrorCodeRegistry;

    const CODES_RS: &str = include_str!("codes.rs");

    /// Every crate's `src/diagnostic.rs`, where its errors become diagnostics,
    /// as (`crate/src/diagnostic.rs`, text).
    fn diagnostic_sources() -> Vec<(String, String)> {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut out: Vec<(String, String)> = std::fs::read_dir(crates)
            .unwrap()
            .flatten()
            .filter_map(|c| {
                let path = c.path().join("src/diagnostic.rs");
                let text = std::fs::read_to_string(&path).ok()?;
                Some((format!("{}/src/diagnostic.rs", c.file_name().to_string_lossy()), text))
            })
            .collect();
        out.sort();
        assert!(out.len() >= 6, "found {} diagnostic.rs files; is the walk finding the crates?", out.len());
        out
    }

    /// Every `with_code("…")` in a `diagnostic.rs`, with the match arm it sits
    /// under and where.
    ///
    /// A `with_code` inside a free helper function belongs to that helper, not
    /// to whichever arm happened to be last: attributing one to the arm above
    /// it reported E0328 as shared with `ConflictingMethods`, which never
    /// emitted it (#992).
    fn emitted_codes() -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        for (file, text) in diagnostic_sources() {
            let mut arm = String::from("<none>");
            for (n, line) in text.lines().enumerate() {
                let indent = line.len() - line.trim_start().len();
                let head = line.trim_start();
                if head.starts_with("fn ")
                    || head.starts_with("pub fn ")
                    || head.starts_with("pub(crate) fn ")
                    || head.starts_with("pub(super) fn ")
                {
                    let name: String = head
                        .rsplit_once("fn ")
                        .map(|(_, r)| r.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect())
                        .unwrap_or_default();
                    arm = format!("fn {name}");
                }
                // Match arms sit at 8–16 spaces and start with the variant name.
                if (8..=16).contains(&indent) {
                    let name: String = head
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    let rest = head[name.len()..].trim_start();
                    if name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                        && (rest.starts_with('{') || rest.starts_with("=>") || rest.starts_with('('))
                    {
                        arm = name;
                    }
                }
                let mut rest = line;
                while let Some(i) = rest.find("with_code(\"") {
                    rest = &rest[i + "with_code(\"".len()..];
                    if let Some(end) = rest.find('"') {
                        let code = &rest[..end];
                        // Runtime codes too. `RuntimeDiagnostic` has its own R00xx
                        // namespace and the registry never covered it, so `rask
                        // explain R0001` said the code didn't exist — the same
                        // wrong answer a shared code gives, arrived at by a
                        // different route (#992). A reader looking a code up off a
                        // panic has the question a compile error's reader has.
                        if matches!(code.as_bytes()[0], b'E' | b'W' | b'R') {
                            out.push((code.to_string(), arm.clone(), format!("{}:{}", file, n + 1)));
                        }
                    }
                }
            }
        }
        out
    }

    /// Every code literal registered in this file, in source order.
    fn registered_codes() -> Vec<String> {
        CODES_RS
            .lines()
            .filter_map(|l| {
                let l = l.trim_start();
                let rest = l.strip_prefix('"')?;
                let end = rest.find('"')?;
                let code = &rest[..end];
                if rest[end + 1..].trim_start().starts_with("=>")
                    && code.len() == 5
                    && matches!(code.as_bytes()[0], b'E' | b'W' | b'R')
                    && code[1..].bytes().all(|b| b.is_ascii_digit())
                {
                    Some(code.to_string())
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn no_code_is_registered_twice() {
        let all = registered_codes();
        let mut seen = std::collections::HashMap::new();
        let mut dupes = Vec::new();
        for c in &all {
            if seen.insert(c.clone(), ()).is_some() {
                dupes.push(c.clone());
            }
        }
        assert!(
            dupes.is_empty(),
            "codes.rs registers these twice, so only the last entry survives \
             the HashMap and `rask explain` answers about the wrong error: {:?}",
            dupes
        );
    }

    #[test]
    fn registry_entries_are_reachable_by_get() {
        // Guards the failure mode above from the other side: the parsed source
        // and the built map must hold the same number of codes.
        let registry = ErrorCodeRegistry::default();
        assert_eq!(
            registry.all().count(),
            registered_codes().len(),
            "codes.rs has more entries than the built registry — some code is \
             registered twice and one entry was overwritten"
        );
    }

    /// Codes a `diagnostic.rs` emits with no `rask explain` entry.
    ///
    /// Every one of these is a user who reads a code off a diagnostic, asks the
    /// compiler what it means, and is told the code doesn't exist. This list may
    /// shrink, never grow. Two reasons appear here, and both clear once the
    /// underlying problem is fixed rather than by adding text:
    ///
    ///  - Shared codes (in SHARED_CODES below). An entry could only describe one
    ///    of the two errors, so the other meaning would get a confidently wrong
    ///    answer — which is exactly the E0831 bug this module exists to prevent.
    ///    Saying "unknown code" is the honest answer until they're renumbered.
    ///  - Match arms that are declared and formatted but never constructed.
    ///    Unreachable today, so there is no error to explain (#992).
    /// Empty, and it should stay that way: every code a program can produce can
    /// be looked up. The three that used to sit here were arms nobody could
    /// reach — two deleted (`MissingMutateAnnotation`, superseded by E0373, and
    /// `MessageCoverageMissing`, whose rule ER38 the derived `message()` covers)
    /// and one wired up (`DiscardCopyType`, mem.ownership/D2).
    const UNEXPLAINED: &[&str] = &[];

    #[test]
    fn every_emitted_code_can_be_explained() {
        let registry = ErrorCodeRegistry::default();
        let mut missing: Vec<String> = emitted_codes()
            .into_iter()
            .filter(|(code, _, _)| {
                registry.get(code).is_none() && !UNEXPLAINED.contains(&code.as_str())
            })
            .map(|(code, arm, at)| format!("{} ({} at {})", code, arm, at))
            .collect();
        missing.sort();
        missing.dedup();
        assert!(
            missing.is_empty(),
            "these codes are emitted but `rask explain` doesn't know them — \
             add an entry to codes.rs: {:#?}",
            missing
        );
    }

    /// The code literals every compiler crate's source emits, with where:
    /// `with_code("E…")`, and a `code: "E…"` field on an error struct of its
    /// own. Desugar's format-template errors were E0338 for months while the
    /// test above, reading the conversions alone, never saw them.
    fn emitted_anywhere() -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for e in entries.flatten() {
                let path = e.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|x| x == "rs") {
                    out.push(path);
                }
            }
        }
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut files = Vec::new();
        for c in std::fs::read_dir(crates).unwrap().flatten() {
            walk(&c.path().join("src"), &mut files);
        }
        let mut out = Vec::new();
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            for (n, line) in text.lines().enumerate() {
                for marker in ["with_code(\"", "code: \""] {
                    let mut rest = line;
                    while let Some(i) = rest.find(marker) {
                        rest = &rest[i + marker.len()..];
                        let code: String = rest.chars().take(5).collect();
                        if code.len() == 5
                            && matches!(code.as_bytes()[0], b'E' | b'W' | b'R')
                            && code[1..].bytes().all(|b| b.is_ascii_digit())
                        {
                            out.push((code, format!("{}:{}", file.display(), n + 1)));
                        }
                    }
                }
            }
        }
        assert!(out.len() > 200, "read only {} code sites; is the walk finding the crates?", out.len());
        out
    }

    #[test]
    fn every_code_any_crate_emits_can_be_explained() {
        let registry = ErrorCodeRegistry::default();
        let mut missing: Vec<String> = emitted_anywhere()
            .into_iter()
            .filter(|(code, _)| registry.get(code).is_none())
            .map(|(code, at)| format!("{code} at {at}"))
            .collect();
        missing.sort();
        assert!(missing.is_empty(), "emitted but not in codes.rs: {missing:#?}");
    }

    /// Codes that two or more genuinely different errors both report.
    ///
    /// A code is supposed to identify one error, so a shared code makes
    /// `rask explain` wrong for every meaning but one, and makes the code
    /// useless for searching. Thirty-one codes were shared; twenty-nine were
    /// split in #992. Which meaning kept the number was decided in this order:
    /// a citation by name in `specs/` pins it, otherwise the meaning the
    /// registry entry already described, otherwise the one a user hits most.
    ///
    /// The one left is one error spelled two ways for the reader's sake: a
    /// resource that wasn't consumed, named or opaque. Splitting it would make
    /// `rask explain` answer half a question. Pinned here so the count can only
    /// go down.
    const SHARED_CODES: &[&str] = &["E0805"];

    #[test]
    fn no_new_code_serves_two_errors() {
        let mut by_code: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
            Default::default();
        for (code, arm, _) in emitted_codes() {
            by_code.entry(code).or_default().insert(arm);
        }
        let new: Vec<String> = by_code
            .into_iter()
            .filter(|(code, arms)| arms.len() > 1 && !SHARED_CODES.contains(&code.as_str()))
            .map(|(code, arms)| {
                format!("{} → {:?}", code, arms.into_iter().collect::<Vec<_>>())
            })
            .collect();
        assert!(
            new.is_empty(),
            "these codes each report two or more different errors, so \
             `rask explain` can only describe one of them. Give the new error \
             its own code: {:#?}",
            new
        );
    }

    /// `own` is gone: capture is inferred (mem.closures) and a `take` argument
    /// carries no marker (mem.parameters/PM4). E0891's fix line still said
    /// `own ||`, and following it was a parse error (#1361).
    #[test]
    fn no_message_suggests_the_removed_own_keyword() {
        let says_own = |t: &str| t.contains("own ||") || t.contains("`own`") || t.contains("(own ");
        let mut found: Vec<String> = Vec::new();
        for info in ErrorCodeRegistry::default().all() {
            if [info.title, info.description, info.example].iter().any(|t| says_own(t)) {
                found.push(info.code.to_string());
            }
        }
        for (file, text) in diagnostic_sources() {
            for (i, line) in text.lines().enumerate() {
                if says_own(line) {
                    found.push(format!("{}:{}", file, i + 1));
                }
            }
        }
        assert!(found.is_empty(), "these still tell users to write `own`: {:?}", found);
    }
}
