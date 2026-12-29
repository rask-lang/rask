<!-- id: type.interfaces -->
<!-- status: decided -->
<!-- summary: Opt-in runtime polymorphism via `any Interface` with function pointer dispatch -->
<!-- depends: types/structs.md, types/generics.md -->
<!-- implemented-by: compiler/crates/rask-check/ -->

# Interfaces

Code specialization by default — each type gets its own optimized copy. Use `any Interface` for explicit runtime polymorphism when different types need to share a collection.

## Which Methods Work Through `any`

Any interface can be used with `any`. Individual methods that depend on the concrete type can't be called through `any` — the compiler rejects them at the call site, not when creating the `any` value.

| Rule | Description |
|------|-------------|
| **TR1: Per-method restriction** | Methods are checked individually; incompatible methods can't be called through `any`, but don't prevent using the interface with `any` |
| **TR2: No Self** | A method with `Self` anywhere in its signature, a parameter or the return type, can't be called through `any`. A box has erased its type: there is no type to return, and nothing to check an argument against, since two `any Shape` values (with `interface Shape: Equal`) may hold a `Circle` and a `Square`. So `a == b` on them is refused the same way. Such a method has no vtable slot, and a box never satisfies a bound or a comparison that needs one: `(a, 1) == (b, 1)`, `v.contains(a)`, `Set<any Shape>` and `Map<any Shape, V>` are compile errors too. An interface whose every method lacks a slot (`Equal`, `Comparable`) can't be boxed at all: `any Equal` is refused wherever it's written. To compare or key mixed values, give the interface a method that returns something comparable (`func key(self) -> string`) and use that. Go compares interface values at run time; Rask asks for the key method instead |
| **TR3: No generic methods** | Generic methods can't be called through `any` |
| **TR4: No associated types** | Methods using associated types can't be called through `any` — no vtable slot, rejected at the call site. The "(MVP)" hedge is gone: `type.associated-types/AT9` revisited this and kept it, because a projection has no one answer across the types behind an `any` |

<!-- test: parse -->
```rask
interface Clonable {
    func clone(self) -> Self       // can't call through any (returns Self)
    func name(self) -> string      // fine — concrete return type
}

let c: any Clonable = foo
c.name()                      // OK
```

The vtable only contains slots for compatible methods. Incompatible methods have no vtable entry.

## Syntax

| Rule | Description |
|------|-------------|
| **TR5: Explicit conversion** | Converting a concrete value to `any Interface` requires `value as any Interface` — at assignment, function arguments, collection elements, and struct fields alike. No implicit boxing |
| **TR6: Cast form** | `let w = button as any Widget` — the one conversion syntax, whether or not the target type is otherwise known |
| **TR7: Collection type** | `Vec<any Widget>`, `Map<string, any Handler>` — heterogeneous collections; each element is converted explicitly |

<!-- test: parse -->
```rask
func render(widget: any Widget) {
    widget.draw()
}

func render_all(widgets: Vec<any Widget>) {
    for w in widgets { w.draw() }
}
```

The `as any Interface` cast is the cost signal — each conversion heap-allocates (TR9), and the allocation is visible exactly where it happens:

<!-- test: parse -->
```rask
let button = Button(label: "OK")

let w = button as any Widget
render(button as any Widget)
let widgets: Vec<any Widget> = [
    button as any Widget
    slider as any Widget
    label as any Widget
]
router.add("/home", handler as any Handler)
```

## Boxing

Creating an `any Interface` value heap-allocates the concrete data.

| Rule | Description |
|------|-------------|
| **TR9: Heap allocation** | `any Interface` heap-allocates the concrete value and constructs a fat pointer (data pointer + vtable pointer) |
| **TR10: Owned data** | `any Interface` owns its heap data — same ownership model as Vec or string |
| **TR11: Move-only** | `any Interface` is never Copy; assignment moves. Cloneable only if the interface declares `func clone(self) -> any I`, naming its own box. A type fills that slot with its own `func clone(self) -> Self` (`type.generics/CL2`): the box's `clone` runs it and boxes the copy. A derived clone (CL1) fills it too. On a concrete `T`, or a type parameter bounded by the interface, `x.clone()` is that own clone and gives a `T`; only through the box does it give an `any I`. A `clone` declared to return `Self` has no slot (TR2), so it doesn't make the box Cloneable: `b.clone()` on the box is refused (E0332). A `Vec`, `Map`, tuple or struct holding one doesn't clone either: its copy would share the boxed value (E0965). A generic body that clones a `T`, or copies a `Vec<T>`'s elements (`chunks`, `push_all`), is checked again for each type it's called with, and a call that makes `T` such a box is refused there |

The `as any Interface` cast marks the allocation site (TR5).

## Dispatch

| Rule | Description |
|------|-------------|
| **TR12: Vtable dispatch** | `any Interface` method calls go through a vtable — a table of function pointers, one per compatible method. A method declared `take self` consumes the box (TR11): the method gets the value and releases it like any `take` parameter, and the box's block is freed at the call. So the receiver has to be one the caller owns, which a `for` loop's lent item or a borrowed parameter isn't (`mem.parameters/PM6`) |
| **TR13: Two-word value** | `any Interface` is a fat pointer: data pointer and vtable pointer (16 bytes) |

## Drop

| Rule | Description |
|------|-------------|
| **TR14: Scope cleanup** | When `any Interface` goes out of scope: call the vtable's `drop_fn(data_ptr)` if non-null, then free the heap allocation |
| **TR15: discard** | `discard` on `any Interface` triggers the same cleanup as scope exit |
| **TR16: Collection cleanup** | Dropping a collection of `any Interface` values drops each element individually through its vtable before freeing the collection |
| **TR19: No linear value in a plain box** | A box's release (TR14) calls nothing on what it holds, so a value that has to be consumed (`mem.linear`), a `@resource` struct or anything holding one, can't become an `any I` of an interface that isn't `@resource` (TR20). Converting one is a compile error (E1017), wherever the conversion is: an `as`, a coercion, the box a `try` makes into `any Error`. A lent box for a borrowing `any I` parameter releases nothing and is fine. Generic code keeps the type, so a `T: I` parameter given a `Conn` is still a `Conn` the caller has to close. In a generic body the conversion is judged per call, with the concrete type |
| **TR20: `@resource` interfaces** | An interface declared `@resource` makes its box linear: an `any I` of it must be consumed exactly once (`mem.linear`), by calling one of the interface's `take self` methods through it, and it follows every rule a `@resource` struct does (`ensure`, L7, a field consumed through its path). So it may hold a linear value: the method the caller has to call is the one that consumes what is inside. A type that isn't linear may implement one too; its boxes are linear all the same. The interface needs at least one `take self` method callable through the box (no `Self` in its signature, TR2; not generic, TR3), its own or inherited, or nothing could consume its box (E1018). The mark is inherited: an interface that extends a `@resource` one is `@resource` too, since its boxes carry the same consuming method. A generic `T: I` is judged by its own type, as with `@local` (TR17): a `T` that isn't linear is dropped freely, a linear one is consumed like any value of its type |

## Crossing Tasks

| Rule | Description |
|------|-------------|
| **TR17: `any` crosses tasks; `@local` interfaces don't** | A plain `any I` may go to another task like any other value. So `x as any I` is a compile error when `x` couldn't go itself: its type is or holds a `Shared<_, Local>`, a `@local` value (an `any J` of a `@local` interface counts) or a `Link` (`conc.sync/SH7`, `mem.resources/RL1`, `mem.ownership/T2`). Links between the nodes of a `Rack` it holds don't count: they travel with the rack (`mem.racks/RK24`). The check is at the conversion, where the concrete type is known: an `as`, or the box a `try` makes into `any Error` (`type.errors/ER32`). In a generic body it runs per instantiation and names the concrete type. An interface declared `@local` lifts that: `any I` of it may hold anything, and is itself refused wherever a `@local` struct is (`mem.resources/RL1`): sent, captured by a task, a field, element or payload of something sent. The mark changes only `any I`; a generic `T: I` is judged by its own type. It isn't inherited: an interface that extends a `@local` one is plain unless marked itself. An `any` of a `@local` interface converted to a plain one it extends is refused like any other task-bound value |
| **TR18: A lent `any I` can't be replaced** | A `mutate` parameter of type `any I` is the caller's own value, lent for the call (`mem.parameters/PM2`). The callee may call its methods, `mutate self` ones included, and write its fields through them, but a whole assignment `s = v` is a compile error, whatever the caller passed: the caller fixed the concrete type, and a value of another type wouldn't fit its slot. A function that wants to hand back a new value returns it. Since the value can't be replaced, it can't be consumed either (`mem.parameters/PM7`) |

<!-- test: compile-fail: ownership -->
```rask
import sync.Shared
import sync.Local

interface Bump {
    func bump(self) -> i64
}

struct Counter { c: Shared<i64, Local> }

Counter implements Bump {
    func bump(self) -> i64 {
        with self.c.read() as v { return v }
    }
}

func main() {
    let k = Counter(c: Shared.local(0))
    let b = k as any Bump      // error: a `Counter` holds a `Local` box
}
```

<!-- test: skip -->
```rask
@local
interface Widget {
    func draw(self)
}

struct Button { parent: Link<Node> }   // a link into the UI tree
Button implements Widget { func draw(self) { } }

let w = button as any Widget           // fine: `any Widget` stays on this task
```

## Cost

| Aspect | Specialized code | `any Interface` |
|--------|------------------|-------------|
| Method call | Direct call | Indirect (vtable lookup) |
| Inlining | Yes | No |
| Code size | One copy per type | One copy total |
| Memory | Value inline | Heap-allocated + pointer |
| Flexibility | Same-type only | Heterogeneous |

Overhead is one pointer indirection per call plus a heap allocation per value. Negligible for handlers, UI, plugins. For tight inner loops, prefer generics (specialized code) or enums.

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Method returns or takes `Self` | TR2 | Can't call through `any`; other methods still work |
| `a == b` on two `any Shape`, `Shape: Equal` | TR2 | Compile error; compare the concrete values, or take a generic `T: Shape` |
| Tuple or optional holding a box, `==` | TR2 | Compile error, as for the box itself |
| `Vec<any I>.contains`, `Set<any I>`, `Map<any I, V>` | TR2 | Compile error: no `eq` or `hash` to call; key on a concrete value |
| `any Equal`, `any Comparable` | TR2 | Compile error: a box of them could call nothing |
| Generic method | TR3 | Can't call through `any`; other methods still work |
| Clone of `any` value | TR11 | Only if the interface declares `clone(self) -> any I`; the type's own `clone(self) -> Self` fills it |
| Assignment | TR11 | Moves (never copies) |
| `s = v` on `mutate s: any I` | TR18 | Compile error; return the new value instead |
| `@resource` value converted to `any I` | TR19 | Compile error unless `I` is `@resource`; or take a `T: I` parameter |
| `any I` of a `@resource interface` | TR20 | Linear; consumed by one of `I`'s `take self` methods |
| Concurrency | TR17 | A plain `any I` crosses tasks; a task-bound value can't be converted to one. `any I` of a `@local` interface stays on its task |
| Pool element | — | Not supported; use `Vec<any Interface>` for heterogeneous collections |

## Error Messages

**Calling incompatible method through `any` [TR2]:**
```
ERROR [type.interfaces/TR2]: `clone` can't be called through `any`
   |
8  |  c.clone()
   |    ^^^^^ returns `Self`, which is erased by `any`

WHY: `any` erases the concrete type. Methods returning `Self`
     can't know what type to return.

FIX: Use a generic function for type-preserving operations:

  func do_clone<T: Clonable>(value: T) -> T {
      return value.clone()
  }
```

**Comparing two `any` values [TR2]:**
```
ERROR [type.interfaces/TR2]: two `any Shape` values can't be compared with an operator
   |
3  |  return a == b
   |           ^^ takes a `Self`, which `any` has erased

WHY: the two sides could hold different types, and nothing can
     check the argument is the same type as the boxed value.

FIX: compare the concrete values before boxing them, or take a
     generic `T: Shape` for both sides:

  func same<T: Shape>(a: T, b: T) -> bool {
      return a == b
  }
```

**Missing conversion to `any` [TR5]:**
```
ERROR [type.interfaces/TR5]: expected `any Widget`, found `Button`
   |
5  |  render(button)
   |         ^^^^^^ converting to `any Widget` heap-allocates — write it explicitly

FIX: Convert at the call site:

  render(button as any Widget)
```

## Examples

### HTTP Router

<!-- test: parse -->
```rask
interface Handler {
    func handle(self, req: Request) -> Response
}

struct Router {
    routes: Map<string, any Handler>
}

extend Router {
    func add(self, path: string, handler: any Handler) {
        self.routes.insert(path, handler)
    }

    func dispatch(self, req: Request) -> Response {
        if self.routes.get(req.path)? as handler {
            return handler.handle(req)
        }
        return Response.not_found()
    }
}
```

### UI Widget Tree

<!-- test: parse -->
```rask
interface Widget {
    func draw(self, canvas: Canvas)
    func size(self) -> (i32, i32)
}

struct Container {
    children: Vec<any Widget>
}

extend Container {
    func draw(self, canvas: Canvas) {
        for child in self.children {
            child.draw(canvas)
        }
    }
}
```

---

## Appendix (non-normative)

### Rationale

**TR1–TR4 (per-method restrictions):** Rust rejects entire interfaces from `dyn` if any method is incompatible — "trait is not object-safe." I think that's too coarse. An interface with nine compatible methods and one `Self`-returning method should work with `any` — you just can't call that one method. The error appears at the call site where the problem is, not at the coercion site where it isn't.

**TR5 (explicit conversion):** This flipped. The original design converted implicitly whenever the target type was `any Interface`, arguing the `any` in the type was signal enough. But the type can sit far from the conversion — a struct field in another file, a parameter in a signature you're not looking at — so the allocation happened at lines that showed nothing. That's a straight violation of transparency-of-cost: allocations are supposed to be visible in code where they occur. The cast is ceremony, and it's ceremony at exactly the sites where N allocations are happening — the place paying attention is the point. If the full requirement proves too heavy in real code, the candidate relaxation is narrow: implicit conversion only when the annotation is on the same line (`let w: any Widget = button`), explicit everywhere else. Decide from usage, not in the abstract.

**TR9 (heap allocation):** I chose owned heap allocation over alternatives. The `any` keyword is the cost signal — you see it in the type, you know there's indirection and allocation. This is a deliberate tradeoff: ergonomic for the use cases where you need it (handlers, plugins, UI), explicit enough that you won't accidentally use it in hot paths.

**TR18 (a lent `any I` stays the caller's):** `read_two(mutate file)` with a `File` going into `mutate r: any Reader` hands the callee the file itself, behind a vtable. If the callee could write `r = Buffer.new()`, the caller's `File` slot would have to hold a `Buffer`. It can't, so the old design boxed a copy, let the callee do what it liked, and copied back after the call, which went wrong on a panic and on `mutate v[0]`. Refusing the rebind lets the callee work on the caller's value in place, with no copy and nothing to undo. A function that produces a different value says so in its signature by returning it, where the caller sees it.

**TR17 (crossing tasks):** An `any I` hides its value's type, and every check that keeps a value on its task reads that type. I could look inside at run time, through the vtable, and panic at the spawn; I'd rather refuse at the conversion, where the type is still in plain sight. That makes a plain `any I` something any task may hold, which is what a handler or a plugin wants. The price is UI-shaped code: a widget that holds a link into its tree can't become a plain `any Widget`. Marking the interface `@local` says the whole family stays home, the same answer `@local` gives a struct. I kept the mark on the interface, not on the `any`, so there is no second kind of `any` to spell in types.

**TR19 (no linear value in a box):** A `Conn` boxed as `any Closer` used to compile, and the box's release freed the block with the connection still open: a leak the linearity check exists to stop, behind a cast nobody reads twice. The box can't make the call for you, because a consuming method may take arguments or fail, and the release has nowhere to put either. So the conversion is refused. A generic `T: Closer` does what the box was for, without hiding the type.

**TR20 (`@resource` interfaces):** TR19 left no way to hold "some connection, plain or TLS" in one field, and an HTTP client needs exactly that. The box can't know which method closes what it holds, but the interface can: marking it `@resource` says every box must go through one of its `take self` methods, so the obligation moves from the concrete type to the box and nothing is lost behind the cast. I considered making every interface with a `take self` method linear, with no mark. It needs no new word, but it changes what existing code means: a `Vec<any Job>` whose `run(take self)` is called on some jobs and not others stops compiling, and so does every box consumed on one branch and dropped on the other. Whether an interface is a resource is a decision about its values, the same one `@resource` states on a struct, so I kept it as the same mark in the same place.

**TR12 (vtable dispatch):** The cost is explicit. You write `any Interface`, you get indirection. No hidden polymorphism, no surprise performance cliffs. Specialized code generation remains the default for zero-overhead generics.

### Patterns & Guidance

**Prefer enums and closures before reaching for `any Interface`:**

| Need | Use | Why |
|------|-----|-----|
| Known set of types | Enum | Zero overhead, pattern matching, field access |
| Single shared method | `Func(Args) -> Ret` | No vtable, just a function pointer |
| Open set, multi-method | `any Interface` | When enums and closures don't fit |

**When to use `any Interface`:**

| Use Case | Example | Why `any` |
|----------|---------|-----------|
| HTTP handlers | `Vec<any Handler>` | Different handlers for different routes |
| UI widgets | `Vec<any Widget>` | Mix buttons, text, sliders in one view |
| Plugin systems | `Vec<any Plugin>` | Load unknown types at runtime |
| Event listeners | `Vec<any Listener>` | Different callbacks for same event |
| Heterogeneous caches | `Map<Key, any Value>` | Store different value types |

**When NOT to use `any Interface`:**

| Situation | Use Instead |
|-----------|-------------|
| All items same type | Regular generics `Vec<T>` |
| Known set of types | Enum with variants |
| Performance critical hot loop | Generics (specialized code) or enum |
| Need type-specific fields | Enum or separate collections |
| Single method interface | Function value: `Func(Request) -> Response` |

**Comparison with enums:**

| | `any Interface` | Enum |
|---|-------------|------|
| Open/extensible | Yes — add new types anytime | No — fixed set of variants |
| Pattern matching | No — only interface methods | Yes — full pattern matching |
| Access fields | No — only interface methods | Yes — direct field access |
| External types | Yes — works with any type | No — must be defined in enum |
| Memory | Heap allocation per value | Inline (tag + union) |

```rask
// Enum: closed set, full access
enum Shape {
    Circle(radius: f32)
    Rect(w: f32, h: f32)
}
match shape {
    Circle(radius) => ...  // Access fields
    Rect { w, h } => ...
}

// any: open set, methods only
mut shapes: Vec<any Drawable> = [circle, rect, custom_shape]
for s in shapes { s.draw() }  // Only interface methods
```

**How vtable dispatch works:**

An `any Interface` value has two parts:
1. **Data**: Pointer to heap-allocated concrete value
2. **Vtable**: Pointer to static function pointer table

```
┌─────────────┐
│ any Widget  │
├─────────────┤
│ data ───────┼──► [heap: concrete Button/TextBox/Slider value]
│ vtable ─────┼──► [draw_ptr, size_ptr, ...]
└─────────────┘
```

When you call `w.draw()`, the runtime loads the `draw` function pointer from the vtable and calls it with the data pointer.

### Collection Thinning (implementation note)

Collections of `any Interface` values can use a thin pointer optimization. Owned `any Interface` values heap-allocate with the vtable pointer as a header:

```
Heap block:  [vtable_ptr | concrete_data...]
              ^            ^
              base         base + 8
```

The fat pointer is `(data_ptr = base + 8, vtable_ptr)`. Collections can store just the base address (8 bytes instead of 16). Reading an element inflates it back to a fat pointer: `data = base + 8, vtable = *(base)`.

Borrowed fat pointers (function parameters where data_ptr points to stack data) don't have the vtable header — but borrowed values can't be stored in collections, so this is safe. Rask's ownership rules enforce the invariant. Half the element size, same spec-level model.

### Plugin System Example

<!-- test: parse -->
```rask
interface Plugin {
    func name(self) -> string
    func init(self)
    func run(self, ctx: Context)
}

struct App {
    plugins: Vec<any Plugin>
}

extend App {
    func load_plugin(self, plugin: any Plugin) {
        plugin.init()
        self.plugins.push(plugin)
    }
}
```

### Integration Notes

- **Ownership**: `any` values own their heap data — the data pointer is owned, not a reference (`mem.ownership`)
- **Cloneable**: `any Interface` is NOT automatically cloneable — requires an explicit interface method
- **Drop**: scope exit calls vtable `drop_fn` then frees the heap allocation (`TR14`)
- **Concurrency**: `any` values can be sent between tasks if the underlying type is sendable (`conc.tasks`)

### See Also

- [Structs](structs.md) — Method syntax, `extend` blocks (`type.structs`)
- [Generics](generics.md) — Code specialization, interface bounds (`type.generics`)
- [Enums](enums.md) — Closed-set alternative (`type.enums`)
- [Ownership](../memory/ownership.md) — Value ownership model (`mem.ownership`)
- [Value Semantics](../memory/value-semantics.md) — Copy vs move, `@copies` (`mem.value`)
