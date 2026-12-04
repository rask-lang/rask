<!-- id: type.temporary -->
<!-- status: decided -->
<!-- summary: A struct declared @temporary makes values that live for the expression that makes them; nothing may keep one -->
<!-- depends: types/structs.md, types/generics.md -->
<!-- implemented-by: compiler/crates/rask-check/src/checker/temporary.rs -->

# Temporary Values

Some values are cheap because they point into something else, and only safe to
use while that something is still there: a piece of a string, a window onto a
buffer. `@temporary` on a struct says its values live for the expression that
makes them, and the compiler refuses every way of keeping one.

<!-- test: parse -->
```rask
/// A run of rows looked at in place.
@temporary(keep: [owned])
struct Window {
    rows: Vec<i64>
    from: usize
}

extend Window {
    /// Clones every row.
    func owned(self) -> Vec<i64> {
        return self.rows.clone()
    }
}
```

| Rule | Description |
|------|-------------|
| **TM1: What is temporary** | A struct declared `@temporary`, and a tuple, optional, result, array or union with one inside. A function may return one: the call is part of the expression that uses the value |
| **TM2: Nothing keeps one** | A `let`/`mut` binding, a field of a type that isn't itself temporary, and an element of a type that stores its arguments are each refused (E0303). A generic type stores an argument when the runtime owns storage for it (`Vec`, `Map`) or one of its fields mentions the parameter; `Sequence<T>` makes its items one call at a time and stores none, so `let words = line.split(" ")` is fine and `.to_vec()` on it is not |
| **TM3: The type says how to keep one** | `keep: [m, …]` names the methods that turn a value into something storable. The error lists each with the type it returns, read off the declaration, so a program's own temporary type gets the same advice the stdlib's does |
| **TM4: The doc comments are the explanation** | The error quotes the first paragraph of the struct's doc comment as what the type is, and the first paragraph of each keep method's as what keeping it that way costs. A mismatch that offers one of the type's conversions (E0308) quotes the same text. Without doc comments the error names the rule and the methods and nothing more |

Keeping `let w = window(rows)` with the declaration above reads:

```
error[E0303]: `w` would keep a `Window`
    = fix: `.owned()` keeps it as a `Vec<i64>`. Clones every row
    = why: `Window`: A run of rows looked at in place. It lives for the
          expression that makes it, so nothing may keep one
```

So those two opening paragraphs are written for that reader: what the thing is, and
what the call costs. I'd rather the type's author says it once than have the
compiler carry a paragraph per stdlib type.

`StringSlice` is the stdlib's (`std.strings/S2`): `@temporary(keep: [view,
to_string])`.
