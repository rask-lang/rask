// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! How the type checker's errors read to the user.

use rask_ast::Span;
use rask_diagnostics::{Diagnostic, ToDiagnostic};

/// A match with guarded arms that still misses something: say why the guarded
/// arm didn't count, since it looks like it covers the case.
const GUARDED_ARMS_NOTE: &str = "an arm with an `if` guard covers nothing: when the guard is false the value goes on to the arms below, so the rest still needs an unguarded arm";

/// Base name of a rendered type: `Map<_, _>` -> `Map`, `Vec<string>?` -> `Vec`.
fn type_base(ty: &str) -> &str {
    let ty = ty.trim_end_matches(['?', '!']);
    ty.split(['<', ' ']).next().unwrap_or(ty)
}

/// Levenshtein distance, capped by the shorter string — only used on method
/// names, so the quadratic table is a dozen cells.
fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Methods on `ty` whose names are close enough to `method` to be worth naming.
///
/// Two rules, and containment comes first because it catches the mistake models
/// and people actually make: a name that's right but truncated or missing its
/// prefix (`to_lower` for `to_lowercase`, `lower` for the same). Plain typos are
/// caught by edit distance, scaled to the name's length so short names don't
/// match everything. Empty when the type has no registry entry — a user-defined
/// type, where there's nothing to compare against.
fn nearest_methods(ty: &str, method: &str) -> Vec<&'static str> {
    nearest_names(&rask_stdlib::registry::type_method_names(type_base(ty)), method)
}

/// What a name from another language is called in Rask, where spelling
/// distance can't find it: `fs.read_file` is closer to `read_dir` than to
/// `read_text`. `owner` is a module or a type's base name. The answer may
/// name another module (`cli.args` → `os.args`).
fn rask_spelling(owner: &str, name: &str) -> Option<&'static str> {
    Some(match (owner, name) {
        ("fs", "read_file" | "read_to_string" | "read_all" | "readFile") => "read_text",
        ("fs", "write_file" | "writeFile" | "write_all") => "write_text",
        ("fs", "append_file" | "appendFile") => "append_text",
        ("fs", "mkdir") => "create_dir",
        ("fs", "mkdir_all" | "makedirs") => "create_dir_all",
        ("fs", "list_dir" | "listdir" | "readdir") => "read_dir",
        ("fs", "delete" | "unlink" | "remove") => "remove_file",
        ("cli" | "env" | "sys" | "process", "args" | "argv") => "os.args",
        ("os", "getenv" | "get_env" | "var") => "env",
        ("os", "argv") => "args",
        ("string" | "Vec" | "Map" | "Set" | "StringSlice", "size" | "length") => "len",
        ("Vec", "add" | "append" | "push_back") => "push",
        ("Map", "put" | "set") => "insert",
        ("Map", "contains_key" | "has" | "has_key") => "contains",
        _ => return None,
    })
}

/// The rules `nearest_methods` describes, over any list of names.
fn nearest_names<'a>(candidates: &[&'a str], method: &str) -> Vec<&'a str> {
    if candidates.is_empty() || method.is_empty() {
        return Vec::new();
    }
    let budget = (method.len() / 3).max(1);
    let mut scored: Vec<(usize, &'a str)> = candidates
        .iter()
        // Never the name that was written. "did you mean `load`?" for a call
        // that says `load` is worse than no suggestion: it reads as a compiler
        // that has lost track of itself.
        .filter(|cand| **cand != method)
        .filter_map(|cand| {
            if cand.contains(method) || method.contains(cand) {
                Some((0, *cand))
            } else {
                let d = edit_distance(method, cand);
                (d <= budget).then_some((d, *cand))
            }
        })
        .collect();
    scored.sort_by_key(|(d, name)| (*d, name.len(), *name));
    scored.truncate(2);
    scored.into_iter().map(|(_, name)| name).collect()
}


impl ToDiagnostic for crate::TypeError {
    fn to_diagnostic(&self) -> Diagnostic {
        use crate::TypeError::*;

        match self {
            Mismatch {
                expected,
                found,
                span,
                convert,
            } => {
                let diag = Diagnostic::error("mismatched types")
                    .with_code("E0308")
                    .with_primary(
                        *span,
                        format!("expected `{}`, found `{}`", expected, found),
                    );
                let typed = "Rask is statically typed — every expression must match its expected type";

                // Two types that print alike: the program declares a type with
                // a stdlib type's name, and the value is the stdlib's (#1333).
                if expected.to_string() == found.to_string() {
                    return diag.with_why(typed).with_fix(format!(
                        "two types are called `{}` here, the program's own and the standard \
                         library's; rename the program's so they stop sharing a name",
                        found
                    ));
                }

                // The found type has its own way to become the expected one:
                // a slice where a `string` goes offers `.to_string()`. Which
                // methods those are is read off the type's declaration, and so
                // is what the error says about them: the type's doc comment
                // opens with what a value of it is, each method's with what
                // calling it does. "Statically typed" told nobody why a slice isn't a
                // string or why the fix copies.
                if !convert.is_empty() {
                    let calls: Vec<String> = convert
                        .methods
                        .iter()
                        .map(|(m, cost)| match cost {
                            Some(cost) => format!("`x.{}()`. {}", m, cost),
                            None => format!("`x.{}()`", m),
                        })
                        .collect();
                    // The doc text is quoted as written, as its own sentence.
                    // Fitting it into one of ours meant lowering its first
                    // letter, and that turned `I/O` into `i/O`.
                    let costed = convert.methods.iter().any(|(_, cost)| cost.is_some());
                    let why = match &convert.what {
                        Some(what) => format!(
                            "`{}`: {}. That isn't a `{}`, and nothing converts on its own: \
                             becoming one is a call you write",
                            found, what, expected
                        ),
                        None => typed.to_string(),
                    };
                    return diag
                        .with_why(why)
                        .with_fix(format!("convert it: {}", calls.join(if costed { "\n" } else { " or " })))
                        .with_help(format!(
                            "`{}` doesn't become a `{}` on its own: a conversion is a call you can see",
                            found, expected
                        ));
                }
                let diag = diag.with_why(typed);

                // An optional is `Result { ok: T, err: None }` underneath, so the
                // Result branch below catches it too unless it's split off
                // first. It used to say "wrap with `try` to propagate the
                // error" for a `T?` — there is no error, and `try` is not the
                // fix a reader wants here: it only works at all inside a
                // function that itself returns an optional, and it throws the
                // absent case away at the call (#939).
                if found.is_option() {
                    if let Some(inner) = found.as_option() {
                        if *inner == *expected {
                            return diag
                                .with_fix(format!(
                                    "say what an absent value should do:\n\
                                     x ?? default      // supply one\n\
                                     x!                // assert it's there, panic if not\n\
                                     if x? as v {{ … }}  // handle both"
                                ))
                                .with_help(format!(
                                    "this is a `{}` — it may hold nothing, and a `{}` can't",
                                    found, expected
                                ));
                        }
                    }
                }

                // An interface object only goes one way: a value is boxed into
                // `any I`, and nothing takes it back out by assignment, since
                // the box may hold any type that implements `I` (#1723).
                if let crate::Type::InterfaceObject { interface_name, .. } = found {
                    if !matches!(expected, crate::Type::InterfaceObject { .. }) {
                        return diag
                            .with_why(format!(
                                "an `{found}` holds some type that implements `{interface_name}`, \
                                 and which one isn't known here; a value goes into the box, \
                                 never back out of it"
                            ))
                            .with_fix(format!(
                                "call `{interface_name}`'s methods on the box, or keep the \
                                 `{expected}` in a variable of its own before boxing it"
                            ))
                            .with_help(format!("an `{found}` doesn't become a `{expected}`"));
                    }
                }
                // Boxing happens where a value fills a slot. Met anywhere
                // else (inside another type, as with `Vec<Btn>` against
                // `Vec<any Widget>`), the two are different layouts.
                if let crate::Type::InterfaceObject { .. } = expected {
                    if !matches!(found, crate::Type::InterfaceObject { .. }) {
                        return diag
                            .with_why(format!(
                                "a `{found}` is boxed into `{expected}` where a value fills a slot \
                                 (a binding, an argument, a field, a return). Here the two meet \
                                 inside another type, and a collection of values isn't a \
                                 collection of boxes: they are laid out differently"
                            ))
                            .with_fix(format!(
                                "build the collection of `{expected}` and push each value into it, \
                                 so each is boxed as it goes in"
                            ))
                            .with_help(format!("a `{found}` here isn't an `{expected}`"));
                    }
                }

                // Suggest `try` when found is Result<T, E> and expected is T
                if let crate::Type::Result { ok, .. } = found {
                    if **ok == *expected {
                        return diag
                            .with_fix("wrap with `try` to propagate the error")
                            .with_help(format!("this expression returns `{}` — use `try` to unwrap the ok value or propagate the error", found));
                    }
                }

                diag
                    .with_fix(format!("change this to type `{}`", expected))
                    .with_help(format!("change this to type `{}`", expected))
            }

            SerializationOptedOut { ty, interface_name, attr, span } => {
                let verb = if interface_name == "Encode" { "serialized" } else { "decoded" };
                Diagnostic::error(format!("`{}` is marked `@{}`", ty, attr))
                    .with_code("E0408")
                    .with_primary(*span, format!("`{}` can't be {} here", ty, verb))
                    .with_why(format!(
                        "`@{}` is how `{}` says its data doesn't belong in a wire \
                         format. Its fields would serialize fine — that's usually \
                         the reason the annotation is there [std.encoding/E16].",
                        attr, ty
                    ))
                    .with_fix(format!(
                        "declare a type holding the fields you did mean to send, and \
                         encode that one. Or drop `@{}` from `{}` if it no longer applies.",
                        attr, ty
                    ))
            }

            DuplicateConformance { ty, interface_name, first, span } => {
                Diagnostic::error(format!(
                    "`{}` already declares conformance to `{}`",
                    ty, interface_name
                ))
                .with_code("E0407")
                .with_primary(*span, "second declaration of the same conformance")
                .with_secondary(*first, "the first one is here")
                .with_why(format!(
                    "Which `{}` methods `{}` gets would come down to which block \
                     the compiler read last (type.generics/XC3).",
                    interface_name, ty
                ))
                .with_fix(format!(
                    "keep one block, or give the second behaviour its own type:\n\
                     type My{} = {}\n\
                     extend My{} implements {} {{ … }}",
                    ty, ty, ty, interface_name
                ))
            }

            ForeignCoreConformance {
                ty, written, type_name, interface_name, owner, here, encoding, span, declared_at,
            } => {
                // A builtin belongs to the standard library, and the program
                // that extends it belongs to nobody in particular when the
                // build has no packages. Both need a name a reader recognises.
                let owner_name = match owner {
                    Some(p) => format!("`{}`", p),
                    None => "the standard library".to_string(),
                };
                let here_name = match here {
                    Some(p) => format!("`{}`", p),
                    None => "this program".to_string(),
                };
                let bare = type_name;
                let mut d = if *encoding {
                    Diagnostic::error(format!("only {} can make `{}` {}", owner_name, ty,
                        if interface_name.starts_with("Decode") { "decodable" } else { "encodable" }))
                        .with_primary(*span, format!("this block is in {}", here_name))
                        .with_why(format!(
                            "`{}` has no methods — declaring it doesn\'t change how `{}` \
                             serializes, it changes whether it does. That is the declaring \
                             package\'s call, and a type its owner marked `@no_encode` would \
                             be overruled from outside (type.generics/XC1).",
                            interface_name, ty
                        ))
                        .with_fix(format!(
                            "if you need these fields on a wire, carry them in a type {} owns:\n\
                             struct {}Wire {{ … }}",
                            here_name, bare
                        ))
                } else {
                    Diagnostic::error(format!(
                        "only {} can declare `{}` for `{}`", owner_name, interface_name, ty))
                        .with_primary(*span, format!("this block is in {}", here_name))
                        .with_why(format!(
                            "`{}` is one answer per type — `Map`, `Set` and every sort built \
                             on them assume `{}` answers the same way everywhere. A second \
                             answer from elsewhere doesn\'t conflict loudly; it makes lookups \
                             miss entries the container holds. Only {} can change the one \
                             `{}` already has (type.generics/XC1).",
                            interface_name, ty, owner_name, ty
                        ))
                        .with_fix(format!(
                            "put the behaviour you want on a type of your own:\n\
                             type My{} = {}\n\
                             extend My{} implements {} {{ … }}",
                            bare, written, bare, interface_name
                        ))
                };
                if let Some(at) = declared_at {
                    d = d.with_secondary(*at, format!("`{}` belongs to {}", ty, owner_name));
                }
                d.with_code("E0409")
            }

            AmbiguousConformance { ty, interface_name, sites, span } => {
                let mut d = Diagnostic::error(format!(
                    "two conformances of `{}` to `{}` are in scope", ty, interface_name
                ))
                .with_code("E0410")
                .with_primary(*span, format!(
                    "this needs `{}: {}`, and {} packages declare it",
                    ty, interface_name, sites.len()
                ));
                for (pkg, at) in sites {
                    d = d.with_secondary(*at, if pkg.is_empty() {
                        "declared here".to_string()
                    } else {
                        format!("declared by `{}`", pkg)
                    });
                }
                let names: Vec<String> =
                    sites.iter().map(|(p, _)| format!("`{}`", p)).collect();
                d.with_fix(format!(
                    "give the collision a type of its own, and say what it does:\n\
                     type My{0} = {1}\n\
                     extend My{0} implements {2} {{ … }}\n\
                     To keep one of the two implementations instead, move the code that \
                     needs it into a package that depends on {3}, not both.",
                    ty.rsplit('.').next().unwrap_or(ty),
                    ty,
                    interface_name,
                    names.join(" or on ")
                ))
                .with_why(format!(
                    "Picking one would come down to link order. Which `{}` methods `{}` \
                     gets has to be something the source says (type.generics/XC3). Neither \
                     declaration is wrong on its own — only code that can see both has a \
                     problem, which is why this is reported here and not at either block \
                     (XC4).",
                    interface_name, ty
                ))
            }

            FnParamModeMismatch { expected, found, index, span } => {
                use rask_ast::ty::ParamMode;
                let mode_at = |t: &crate::Type| match t {
                    crate::Type::Fn { params, .. } => params.get(*index).map(|p| p.mode),
                    _ => None,
                };
                let n = index + 1;
                let help = match (mode_at(expected), mode_at(found)) {
                    (Some(ParamMode::Take), _) => {
                        // A closure written in the slot takes what the slot
                        // hands over and can lend it on, so wrapping a
                        // borrowing function is the fix that needs no edit
                        // to the function (mem.closures/CP1).
                        let arity = match expected {
                            crate::Type::Fn { params, .. } => params.len(),
                            _ => 0,
                        };
                        let names: Vec<String> = (0..arity)
                            .map(|i| ["a", "b", "c", "d", "e"].get(i).map_or(format!("p{i}"), |s| s.to_string()))
                            .collect();
                        let names = names.join(", ");
                        format!(
                            "a `{expected}` hands parameter {n} over, and this function only lends \
                             it, so nothing would free it. Wrap the function in a closure written \
                             right there, `|{names}| f({names})`: its parameters take what the slot \
                             hands over and lend it to `f`. Or declare that parameter `take` \
                             (`|take p: T|` in a closure bound with `let`)"
                        )
                    }
                    (_, Some(ParamMode::Take)) => format!(
                        "this function takes ownership of parameter {n}. Through a `{expected}` \
                         the caller would go on using what it gave away; write the slot as \
                         `{found}` so a call through it moves the argument"
                    ),
                    (Some(ParamMode::Borrow), Some(ParamMode::Mutate)) => format!(
                        "this function writes parameter {n}. Write the slot as `{found}` and \
                         call it with `f(mutate x)`, so the write is visible where it happens"
                    ),
                    _ => format!(
                        "the slot lends parameter {n} for writing. Declare it `mutate` in the \
                         function (`|mutate x: T|` in a closure), or make the slot `{found}`"
                    ),
                };
                Diagnostic::error(format!(
                    "these function types pass parameter {n} differently"
                ))
                .with_code("E0912")
                .with_primary(*span, format!("expected `{}`, found `{}`", expected, found))
                .with_fix(help)
                .with_why(
                    "how a parameter is passed is part of a function's type: a call through a \
                     function value moves, lends, or lends for writing exactly as a direct call \
                     does, so the value's type has to say which [type.functions/FT1]",
                )
            }

            ArityMismatch {
                expected,
                found,
                span,
            } => {
                let fix_msg = if *found > *expected {
                    "remove the extra arguments".to_string()
                } else {
                    format!("add the missing argument{}", if expected - found == 1 { "" } else { "s" })
                };
                Diagnostic::error(format!(
                    "expected {} argument{}, found {}",
                    expected,
                    if *expected == 1 { "" } else { "s" },
                    found
                ))
                .with_code("E0310")
                .with_primary(*span, format!("takes {} argument{}", expected, if *expected == 1 { "" } else { "s" }))
                .with_help(fix_msg.clone())
                .with_fix(fix_msg)
                .with_why("function calls must provide exactly the number of arguments the function declares")
            }

            ArgPlacement { callee, problem, params, span } => {
                use crate::ArgProblem;
                let listed = match params {
                    Some(names) if names.is_empty() => format!("`{}` takes no parameters", callee),
                    Some(names) => format!(
                        "`{}`'s parameters are {}",
                        callee,
                        names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")
                    ),
                    None => String::new(),
                };
                match problem {
                    ArgProblem::UnknownLabel(label) => {
                        let names = params.as_deref().unwrap_or(&[]);
                        let fix = match rask_diagnostics::suggestions::did_you_mean(label, names.iter().map(String::as_str)) {
                            Some(close) => close,
                            None => "use one of the parameter names, or drop the label".to_string(),
                        };
                        Diagnostic::error(format!("`{}` has no parameter named `{}`", callee, label))
                            .with_code("E0903")
                            .with_primary(*span, "no parameter has this name")
                            .with_help(listed)
                            .with_fix(fix)
                            .with_why("a label puts its argument on the parameter it names, so it has to be one the callee declares")
                    }
                    ArgProblem::Repeated(label) => Diagnostic::error(format!("parameter `{}` gets two arguments", label))
                        .with_code("E0903")
                        .with_primary(*span, format!("`{}` already has an argument", label))
                        .with_help("an unnamed argument fills the next parameter in order, and a label fills the one it names; here both land on the same one")
                        .with_fix("drop one, or label the other with the parameter it was meant for")
                        .with_why("each parameter takes exactly one argument"),
                    ArgProblem::PositionalAfterLabel => Diagnostic::error("an unnamed argument after a named one")
                        .with_code("E0903")
                        .with_primary(*span, "which parameter is this?")
                        .with_help(listed)
                        .with_fix("name it, or move it before the named arguments")
                        .with_why("named arguments can come in any order, so an unnamed one after them has no position left to say which parameter it fills"),
                    ArgProblem::NoNames(label) => Diagnostic::error(format!(
                        "`{}` has no parameter names for `{}:` to match",
                        callee, label
                    ))
                        .with_code("E0903")
                        .with_primary(*span, "labeled argument")
                        .with_help("a closure value, an extern function, a tuple variant and a compiler-generated method take their arguments by position only")
                        .with_fix("drop the label and pass the argument by position")
                        .with_why("a label puts its argument on the parameter it names. With no names, there's nothing for it to find"),
                    ArgProblem::NotReordered => Diagnostic::error(format!(
                        "the compiler can't yet reorder named arguments in this call to `{}`",
                        callee
                    ))
                        .with_code("E0903")
                        .with_primary(*span, "written out of parameter order")
                        .with_help(listed)
                        .with_fix("write the arguments in parameter order")
                        .with_why("this kind of call is checked by position, so moving the arguments would check each against the wrong parameter. This is a compiler gap, not a language rule"),
                }
            }

            ArgumentChangedLater { callee, place, span } => {
                Diagnostic::error(format!(
                    "`{}` is lent to `{}` and then changed by a later argument",
                    place, callee
                ))
                .with_code("E0869")
                .with_primary(*span, format!("changes `{}` while the call holds it", place))
                .with_fix(format!(
                    "work out the changing argument first: `let v = …` before the call, then pass `v` and `{}`",
                    place
                ))
                .with_why("arguments are lent to a call in the order they're written, so the earlier argument still holds this place when the later one changes it [mem.aliasing]")
            }

            StructPatternByPosition { name, fields, span } => {
                let example = fields.iter().map(|f| format!("{f}: …")).collect::<Vec<_>>().join(", ");
                Diagnostic::error(format!("`{}(…)` matches its fields by name", name))
                    .with_code("E0416")
                    .with_primary(*span, "in this pattern")
                    .with_help("a bare name binds the field it names; anything else needs the field's name in front")
                    .with_fix(format!("write `{}({})`", name, example))
                    .with_why("a struct is built and matched by field name, so a position says nothing about which field it means")
            }

            StructPatternOnBranch { name, scrutinee, fields, span } => {
                let binder = name.chars().next().map(|c| c.to_ascii_lowercase()).unwrap_or('v');
                let reads = if fields.is_empty() {
                    String::new()
                } else {
                    let list = fields.iter().map(|f| format!("{binder}.{f}")).collect::<Vec<_>>().join(", ");
                    format!(", then read {list}")
                };
                Diagnostic::error(format!("`{}(…)` takes a `{}` apart, and this value is a `{}`", name, name, scrutinee))
                    .with_code("E0420")
                    .with_primary(*span, format!("the value may hold another branch than `{}`", name))
                    .with_fix(format!("test the branch and bind it with `{name} as {binder}`{reads}"))
                    .with_why("a struct's pattern takes a struct apart; a two-branch value is a choice between types, and a type pattern is what picks the branch (type.errors/ER23, ER27)")
            }

            NotCallable { ty, span } => {
                Diagnostic::error(format!("a value of type `{}` can't be called", ty))
                    .with_code("E0311")
                    .with_primary(*span, format!("this is a `{}`, not a function", ty))
                    .with_help("only functions and closures take `(…)`; to call a method on it, write `value.method(…)`")
                    .with_fix("only functions and closures take `(…)`; to call a method on it, write `value.method(…)`")
                    .with_why("`(…)` after a value runs it, and only a function has a body to run")
            }

            NoSuchField { ty, field, span } => {
                Diagnostic::error(format!(
                    "no field `{}` on type `{}`",
                    field, ty
                ))
                .with_code("E0312")
                .with_primary(*span, "unknown field")
                .with_help("check the struct definition for available fields")
                .with_fix("check the struct definition for available fields")
                .with_why("struct field access is checked at compile time — only declared fields exist")
            }

            // SEQ31: `collect` was removed, so the bare "no method" reads as if
            // it were a typo. Name the replacement instead.
            IncomparableOperands { left, right, op, span } => {
                let is_int = |t: &str| matches!(
                    t,
                    "i8" | "i16" | "i32" | "i64" | "i128"
                    | "u8" | "u16" | "u32" | "u64" | "u128"
                );
                let is_primitive = |t: &str| is_int(t)
                    || matches!(t, "f32" | "f64" | "bool" | "char" | "string" | "bytes");
                let l = left.to_string();
                let r = right.to_string();
                let diag = Diagnostic::error(format!(
                    "cannot apply `{}` to `{}` and `{}`", op, l, r
                ))
                .with_code("E0382")
                .with_primary(*span, format!("`{}` on the left, `{}` on the right", l, r));

                // The case worth spelling out. `s[i]` is a byte, so reaching for
                // a character literal next to it is the natural typo, and it
                // compiles into a code-point comparison that happens to be right
                // for ASCII.
                let char_and_int = (l == "char" && is_int(&r)) || (r == "char" && is_int(&l));
                if char_and_int {
                    diag.with_fix(concat!(
                        "`line[i] == 44u8` if you meant the byte, or ",
                        "`line.char_at(i)? as c` then compare `c` if you meant the character",
                    ).to_string())
                    .with_why(concat!(
                        "`char` is a Unicode scalar, not a number, so comparing it to an ",
                        "integer answers by code point — right for ASCII, silently wrong ",
                        "for everything else. Mixed signedness is the one deliberate ",
                        "exception here [type.operators/ORD4]",
                    ).to_string())
                } else if let Some(inner) = match right {
                    crate::Type::Result { ok, .. } => Some(ok.to_string()),
                    t if t.is_option() => t.as_option().map(|i| i.to_string()),
                    _ => None,
                } {
                    // A `T or E` or a `T?` as an operand. "Give it the
                    // operator" is nonsense for a wrapper — nobody extends
                    // `i64 or ParseError`. The answer is always to extract the
                    // value first, which is what these wrappers exist to make
                    // you do.
                    diag.with_fix(format!(
                        "take the value out first — `try expr`, `expr!`, or a `match` \
                         arm binding the `{inner}` — then apply `{op}` to that"
                    ))
                    .with_why(format!(
                        "`{r}` wraps `{inner}`, it isn't one. The wrappers have no \
                         operators at all, so the branch you didn't handle can't be \
                         silently skipped — native computed on the wrapper's address \
                         instead [type.errors/ER16]"
                    ))
                } else if let crate::Type::Array { len, .. } = right {
                    // Nobody extends `[f32; 2]`, and an array has no field to
                    // reach into. What was meant is one of two element-wise
                    // forms.
                    let each = format!("apply it to each element: `out[i] = left {op} right[i]` for `i` in `0..{len}`");
                    let fix = if left.is_simd_lane() {
                        format!("{each}, or make it a SIMD vector (`Lanes<{l}, {len}>`), where a scalar operand reaches every lane")
                    } else {
                        each
                    };
                    diag.with_fix(fix)
                    .with_why(format!(
                        "an array is a row of values, not a number, so `{l} {op} {r}` has no meaning of its \
                         own. Native computed on the array's address instead of saying so [type.operators]"
                    ))
                } else if let crate::Type::UnresolvedNamed(param) = right {
                    // Only a type parameter in scope reaches here unresolved
                    // (`reject_incomparable_operand`). Nobody can `extend T`,
                    // so the answer is a bound, or a value of a known type. A
                    // decimal takes `Float`: a `Numeric` may be an `i64`.
                    let (bound, example) = if matches!(left, crate::Type::F32 | crate::Type::F64) {
                        ("Float", "0.5")
                    } else {
                        ("Numeric", "0")
                    };
                    diag.with_fix(format!(
                        "make both sides `{r}`: with `<{param}: {bound}>` a literal can be a `{r}` \
                         (`{example} {op} value`), or apply `{op}` to a value whose type you know"
                    ))
                    .with_why(format!(
                        "`{r}` is whatever type the caller picks, and most types have no `{op}` with \
                         `{l}`. The body can only use what `{r}`'s bounds promise [type.generics]"
                    ))
                } else if is_primitive(&l) && !is_primitive(&r) {
                    // A struct or enum on the right of a primitive operator.
                    // "convert one side" is no help — there is nothing to
                    // convert a `Meters` into. Either reach into it or give the
                    // type the operator.
                    diag.with_fix(format!(
                        "reach into it — `{} {} value.field` — or give `{}` the operator: `extend {} {{ func {}(self, other: {}) -> … }}`",
                        l, op, r, r,
                        match op.as_str() {
                            "+" => "add", "-" => "sub", "*" => "mul",
                            "/" => "div", "%" => "rem",
                            _ => "compare",
                        },
                        l,
                    ))
                    .with_why(format!(
                        "`{}` has no `{}` with a `{}`, so nothing defines what the result would be. Native computed on the value's address instead of saying so [type.operators]",
                        l, op, r
                    ))
                } else {
                    diag.with_fix(format!(
                        "convert one side, so both are `{}` or both are `{}`", l, r
                    ))
                    .with_why(concat!(
                        "operands have to be the same type; two integers are the one ",
                        "exception, so signedness can be mixed [type.operators/ORD4]",
                    ).to_string())
                }
            }

            NoSuchMethod { ty, method, span } if method == "collect" => {
                Diagnostic::error(format!("no method `collect` on `{}`", ty))
                    .with_code("E0313")
                    .with_primary(*span, "materializing terminals name what they build")
                    .with_fix(
                        "`to_vec()` for a Vec, `to_map()` for a Map of pairs, `join(sep)` for a string"
                            .to_string(),
                    )
                    .with_why(
                        "`collect` didn't say what it produced, so it needed an annotation to \
                         mean anything — the named terminals say it at the call [type.sequence/SEQ31]"
                            .to_string(),
                    )
            }

            // `count` walks a sequence. A container already knows, so it has
            // `len` and never grew a `count` — which is the distinction between
            // the two words, and not one anybody guesses from the outside.
            NoSuchMethod { ty, method, span }
                if method == "count"
                    && rask_stdlib::registry::type_method_names(type_base(&ty.to_string()))
                        .contains(&"len") =>
            {
                Diagnostic::error(format!("no method `count` on `{}`", ty))
                    .with_code("E0313")
                    .with_primary(*span, "a container knows its length without walking")
                    .with_fix("use `.len()`".to_string())
                    .with_help(format!("`{}` has `len()` — O(1), same answer", ty))
                    .with_why(
                        "`count` is a sequence terminal: it walks and tallies, because a \
                         sequence has no length to ask for. Offering it on a container too \
                         would be a second, slower spelling of `len` [std.api/SD5]"
                            .to_string(),
                    )
            }

            // A substring is the slice operator, and a capped replace is
            // `replace`'s `limit:` argument. Neither is a method name, so the
            // spelling table can't point at it. Agentbench's three-run sweep
            // lost six tasks' first attempts to `substring` and `replacen`.
            NoSuchMethod { ty, method, span }
                if matches!(type_base(&ty.to_string()), "string" | "StringSlice")
                    && matches!(method.as_str(), "substring" | "substr" | "slice" | "replacen") =>
            {
                let (fix, help, why) = if method == "replacen" {
                    (
                        "s.replace(from, to, limit: n)",
                        "`replace` takes an optional `limit:` — the count of matches to replace",
                        "one method replaces every match or the first n; a second name for the capped case would be the same job twice [std.api/SD5]",
                    )
                } else {
                    (
                        "s[start..end].to_string()",
                        "slice with `s[start..end]` (byte offsets); `.to_string()` keeps a copy, `.view()` keeps it without copying",
                        "a substring is the slice operator; a method for it would be the slice under a second name [std.api/SD5]",
                    )
                };
                Diagnostic::error(format!("no method `{}` on `{}`", method, ty))
                    .with_code("E0313")
                    .with_primary(*span, "method not found")
                    .with_fix(fix.to_string())
                    .with_help(help.to_string())
                    .with_why(why.to_string())
            }

            NoSuchMethod { ty, method, span } => {
                // "check available methods on `string`" is a dead end when the
                // caller is one letter off. Nearly every method-not-found in
                // agentbench's first real run was a name that exists under
                // another spelling — `to_lower` for `to_lowercase`, twice in
                // two different tasks — so name the neighbour when there is one.
                let ty_name = ty.to_string();
                let diag = Diagnostic::error(format!(
                    "no method `{}` found for type `{}`",
                    method, ty
                ))
                .with_code("E0313")
                .with_primary(*span, "method not found");
                // `Heap` has no methods at all, so "check available methods on
                // `Heap`" is a dead end. Allocation is an operator and reading
                // is a dereference — say that instead (mem.heap/HP3).
                if matches!(ty, crate::Type::Heap(_)) {
                    return diag
                        .with_help("`Heap` has no methods — `Heap(expr)` allocates and `*ptr` reads")
                        .with_fix("let ptr = Heap(expr)")
                        .with_why(
                            "a heap value is made by the `Heap(…)` operator rather than by a constructor, so there is nothing to call on the name [mem.heap/HP3]",
                        );
                }
                // The type *does* have this method. Then the name isn't the
                // problem and "no method found" is the wrong sentence — as is
                // the suggestion that follows it, which offers back the name
                // that was written. `a.load(ord, 3)` on an `Atomic<i64>` said
                // "no method `load` found … did you mean `load`?", because
                // every arm of the atomic resolver is guarded on the argument
                // count and the fall-through only knows the name.
                if rask_stdlib::registry::type_method_names(type_base(&ty_name))
                    .contains(&method.as_str())
                {
                    return Diagnostic::error(format!("`{}.{}` doesn't match this call", ty, method))
                        .with_code("E0313")
                        .with_primary(*span, "wrong arguments for this method")
                        .with_help(format!("`{}` has `{}` — check the arguments against it", ty, method))
                        .with_fix(format!("check the arguments to `{}`", method))
                        .with_why(format!("the name resolves — `{}` does have `{}`, and it is the call that didn't fit", ty, method));
                }
                let names = match rask_spelling(type_base(&ty_name), method) {
                    Some(n) => vec![n],
                    None => nearest_methods(&ty_name, method),
                };
                match names {
                    names if !names.is_empty() => diag
                        .with_help(format!("did you mean `{}`?", names.join("` or `")))
                        .with_fix(format!("did you mean `{}`?", names.join("` or `")))
                        .with_why(format!(
                            "method calls are resolved at compile time against the type's \
                             extend blocks, and `{}` has no `{}`",
                            ty, method
                        )),
                    // Nothing close enough to guess at. A short list is still
                    // better than sending the reader off to find it.
                    _ => {
                        let all = rask_stdlib::registry::type_method_names(type_base(&ty_name));
                        let diag = if !all.is_empty() && all.len() <= 12 {
                            diag.with_fix(format!("`{}` has `{}`", ty, all.join("`, `")))
                        } else {
                            diag.with_help(format!("check available methods on `{}`", ty))
                                .with_fix(format!("check available methods on `{}`", ty))
                        };
                        diag.with_why("method calls are resolved at compile time against the type's extend blocks")
                    }
                }
            }

            PrivateModuleFunction { module, function, public, span } => {
                Diagnostic::error(format!("`{}.{}` is not public", module, function))
                    .with_code("E0412")
                    .with_primary(*span, format!("internal to the stdlib's `{}` module", module))
                    .with_fix(format!("use what `{}` makes public: {}", module, public.join(", ")))
                    .with_why(
                        "the stdlib is a package of its own, and a function it declares without \
                         `public` belongs to that package. It can change or go away without \
                         notice, which is the point of not making it public [struct.modules/V1, V2]",
                    )
            }

            NoSuchModuleFunction { module, function, owner, available, span } => {
                let diag = Diagnostic::error(format!(
                    "`{}` has no function `{}`",
                    module, function
                ))
                .with_code("E0411")
                .with_primary(*span, format!("not declared in `{}`", module))
                .with_why(
                    "a call through a module names something the module declares, and \
                     `module.name(…)` is looked up in that module only [structure.modules/IM1]",
                );
                if let Some((ty, takes_self)) = owner {
                    return if *takes_self {
                        let var = {
                            let mut c = ty.chars();
                            c.next()
                                .map(|f| f.to_lowercase().chain(c).collect::<String>())
                                .unwrap_or_default()
                        };
                        diag.with_help(format!("`{}` is a method on `{}`, not a function of `{}`", function, ty, module))
                            .with_fix(format!("call it on a `{}`: `{}.{}()`", ty, var, function))
                    } else {
                        diag.with_help(format!("`{}` belongs to `{}`, not to `{}`", function, ty, module))
                            .with_fix(format!("{}.{}(…)", ty, function))
                    };
                }
                if let Some(qualified) = rask_spelling(module, function).filter(|n| n.contains('.')) {
                    let other = qualified.split('.').next().unwrap_or_default();
                    return diag
                        .with_help(format!("that's in `{}`: `import {}`", other, other))
                        .with_fix(format!("{}(…)", qualified));
                }
                let names: Vec<&str> = available.iter().map(String::as_str).collect();
                let nearest = match rask_spelling(module, function) {
                    Some(n) => vec![n],
                    None => nearest_names(&names, function),
                };
                match nearest.first() {
                    Some(n) => diag
                        .with_help(format!("did you mean `{}.{}`?", module, n))
                        .with_fix(format!("{}.{}(…)", module, n)),
                    None if available.is_empty() => diag.with_fix(format!(
                        "`{}` has no functions of its own; call a method on one of its types",
                        module
                    )),
                    None => diag.with_fix(format!("pick one `{}` has: {}", module, available.join(", "))),
                }
            }

            NoSuchModuleMember { module, member, available, span } => {
                let diag = Diagnostic::error(format!("`{}` has no member `{}`", module, member))
                    .with_code("E0427")
                    .with_primary(*span, format!("not declared in `{}`", module))
                    .with_why(
                        "a name reached through a module is one the module declares: a type it \
                         exports or one of its functions [structure.modules/IM1]",
                    );
                let names: Vec<&str> = available.iter().map(String::as_str).collect();
                match nearest_names(&names, member).first() {
                    Some(n) => diag
                        .with_help(format!("did you mean `{}.{}`?", module, n))
                        .with_fix(format!("{}.{}", module, n)),
                    // A package's members aren't listed here.
                    None if available.is_empty() => diag,
                    None => diag.with_fix(format!("pick one `{}` has: {}", module, available.join(", "))),
                }
            }

            UnimplementedStdlibMethod { ty, method, span } => {
                Diagnostic::error(format!(
                    "`{}.{}` is declared but not implemented yet",
                    ty, method
                ))
                .with_code("E0349")
                .with_primary(*span, "no implementation behind this signature")
                .with_help(format!(
                    "the signature exists so the API can be referenced, but \
                     neither backend implements `{}.{}` — pick another method \
                     or implement it in stdlib/",
                    ty, method
                ))
                .with_note(
                    "stdlib signatures are marked `@unimplemented` when nothing \
                     backs them, so this is caught at the call instead of \
                     surfacing later as a missing function during codegen"
                )
            }
            NotDisplayable { ty, debug_only, is_wrapper, interpolated, fallible_text, type_param, span } => {
                let site = if *interpolated { "this placeholder" } else { "this call" };
                let mut diag = Diagnostic::error(format!(
                    "`{}` does not implement `Displayable`",
                    ty
                ))
                .with_code("E0826")
                .with_primary(*span, format!("`{}` has no `to_string()`", ty))
                .with_why(format!(
                    "{} renders this value through `Displayable`. Structs and enums opt in, \
                     so the compiler never invents output that looks intentional but isn't \
                     [std.fmt/D3, D4]",
                    if *interpolated { "`{}`" } else { "`print`" },
                ));
                // A container, tuple or `bytes` can't be extended, and doesn't
                // want to be — `{v:debug}` already renders it (std.fmt/G2).
                // The cases have genuinely different fixes.
                if *debug_only {
                    diag = diag
                        .with_help(format!(
                            "a `{}` has no single sensible rendering, so `{{}}` won't invent one",
                            ty
                        ))
                        .with_fix("ask for the debug view: `{value:debug}`");
                } else if *is_wrapper {
                    diag = diag
                        .with_help(format!(
                            "{} holds a `{}`, which may not have a value to show",
                            site, ty
                        ))
                        .with_fix(
                            "supply the missing case — `{value ?? \"none\"}` — or narrow \
                             first with `if value? as v { … }`",
                        );
                } else if *type_param {
                    diag = diag
                        .with_note(format!(
                            "a generic body is checked with `{ty}`'s bounds, and none of them \
                             renders it, so some `{ty}` this is called with may not [std.fmt/D4]"
                        ))
                        .with_fix(format!("bound it: `<{ty}: Displayable>`, or show it with `{{value:debug}}`"));
                } else if let Some(m) = fallible_text {
                    diag = diag
                        .with_note(format!(
                            "a `{ty}`'s text can fail to come back, so it doesn't render; \
                             `{m}()` answers it as `string or` an error"
                        ))
                        .with_fix(format!("value.{m}() catch e => \"…\"   // or `try value.{m}()`"));
                } else {
                    diag = diag.with_fix(format!(
                        "give it one: `{} implements Displayable {{ func to_string(self) -> string {{ … }} }}`",
                        ty
                    ))
                    .with_note(format!(
                        "an error type only needs `message()` — `extend {} {{ func message(self) -> string }}` \
                         bridges to Displayable on its own [std.fmt/D5]",
                        ty
                    ));
                }
                diag
            }
            NotDisplayableInInstance { ty, chain, at, call } => {
                let made = chain.last().map(String::as_str).unwrap_or("?");
                // `Pair<i64>.show` is the generic `Pair.show` at `i64`.
                let mut depth = 0;
                let generic: String = made
                    .chars()
                    .filter(|&c| {
                        depth += (c == '<') as i32;
                        let keep = depth == 0;
                        depth -= (c == '>') as i32;
                        keep
                    })
                    .collect();
                let reached = match chain.first() {
                    Some(outer) if chain.len() > 1 => format!("this makes `{outer}`, which needs `{made}`"),
                    _ => format!("this makes `{made}`"),
                };
                let diag = Diagnostic::error(format!("`{ty}` does not implement `Displayable`"));
                let diag = match call {
                    Some(call) => diag
                        .with_primary(*call, format!("{reached}, which renders a `{ty}`"))
                        .with_secondary(*at, format!("`{ty}` has no `to_string()` for this to run")),
                    None => diag.with_primary(*at, format!("`{made}` renders a `{ty}`, which has no `to_string()`")),
                };
                diag.with_code("E1015")
                    .with_help(format!(
                        "`{generic}` renders this value at whatever types its call gives it, \
                         and the blocks that write `to_string` don't cover `{ty}`"
                    ))
                    .with_fix(format!(
                        "write `to_string` for `{ty}` too, in an `extend` block over it or one \
                         generic over every argument"
                    ))
                    .with_why(
                        "a generic function is checked again at each call's types, and a block \
                         written for some type arguments renders only those [type.generics/CC1]",
                    )
            }
            UnboundedTypeParamMethod { param, method, bounds, suggest, span } => {
                let bound_list = if bounds.is_empty() {
                    format!("`{}` has no bounds", param)
                } else {
                    format!("bounds on `{}` are {}", param, bounds.join(" + "))
                };
                Diagnostic::error(format!(
                    "no method `{}` provided by the bounds on `{}`",
                    method, param
                ))
                .with_code("E0301")
                .with_primary(*span, "method not found")
                .with_help(match suggest {
                    Some(iface) => format!("`{}` comes from `{}`: bound `{}` by it", method, iface, param),
                    None => format!(
                        "add an interface bound that declares `{}`, e.g. `where {}: SomeInterface`",
                        method, param
                    ),
                })
                .with_fix(match suggest {
                    Some(iface) => format!("`<{}: {}>`, or add `+ {}` to its bounds", param, iface, iface),
                    None => format!("where {}: /* interface declaring `{}` */", param, method),
                })
                .with_why(format!(
                    "a type parameter only has the methods its bounds bring into scope ({})",
                    bound_list
                ))
            }

            InfiniteType { span, .. } => {
                Diagnostic::error("infinite type detected")
                    .with_code("E0314")
                    .with_primary(*span, "type references itself infinitely")
                    .with_help("break the cycle with an explicit type annotation")
                    .with_fix("break the cycle with an explicit type annotation or use `Heap<T>` for indirection")
                    .with_why("a type cannot contain itself without indirection")
            }

            UnknownTypeName { name, suggestion, span } => {
                let diag = Diagnostic::error(format!("unknown type `{}`", name))
                    .with_code("E0356")
                    .with_primary(*span, "not a declared type")
                    .with_why("only single uppercase letters (`T`, `U`) are type parameters — any longer name must be a declared type [type.gradual/PC2]");
                if let Some(s) = suggestion {
                    diag.with_fix(format!("did you mean `{}`?", s))
                        .with_help(format!("did you mean `{}`?", s))
                } else {
                    diag.with_help(format!(
                        "declare the type, or declare a type parameter: `func f<{}>(...)`",
                        name
                    ))
                    .with_fix(format!("declare `{}` or add it as a type parameter", name))
                }
            }

            UnknownCScalar { name, spelled, span } => {
                let known = rask_ast::target::C_SCALARS.join(", ");
                let diag = Diagnostic::error(format!("unknown C type `{}`", name))
                    .with_code("E0997")
                    .with_primary(*span, format!("not a C scalar; the ones Rask knows are {known}"))
                    .with_why("a `c_` name is one of a fixed set of C's integer types, whose widths follow the target; one Rask doesn't know would cross the C boundary as some other width and C would read the wrong bytes");
                match spelled {
                    Some(t) => diag.with_fix(format!("write `{t}`: Rask spells that C type with its own primitive")),
                    None => diag.with_fix(format!("use one of {known}, or a fixed-width type like `u8` or `i32`")),
                }
            }

            UnresolvedType { name: Some(name), hint, span, .. } => {
                let shown = hint.as_deref().unwrap_or("SomeType");
                Diagnostic::error(format!("couldn't work out the type of `{}`", name))
                    .with_code("E0361")
                    .with_primary(*span, "type is still open here")
                    .with_fix(format!("annotate it: `let {}: {} = …`", name, shown))
                    .with_help(format!(
                        "nothing in scope pins this down, so there's no type to compile \
                         against. Writing it out settles it: `let {}: {} = …`. If you \
                         think it should have been inferable, that's a compiler bug \
                         worth reporting.",
                        name, shown
                    ))
                    .with_why("every value needs a known type before it can be compiled — guessing one would silently pick the wrong size for a float, a string, or a struct")
            }

            UnresolvedType { name: None, ty, hint, span } => {
                let shown = hint.as_deref().unwrap_or("SomeType");
                Diagnostic::error("couldn't work out the type of this value")
                    .with_code("E0361")
                    .with_primary(*span, format!("this is a `{ty}`, and the `_` is still open"))
                    .with_fix(format!("name it with a type first: `let v: {shown} = …`, then use `v`"))
                    .with_help(
                        "nothing around this value pins its type down, and it has no name to \
                         annotate. Binding it with a type settles it. If you think it should \
                         have been inferable, that's a compiler bug worth reporting.",
                    )
                    .with_why("every value needs a known type before it can be compiled — guessing one would silently pick the wrong size for a float, a string, or a struct")
            }

            UnsettledInstance { ty, used_as, headers, example, span } => {
                let written = headers.iter().map(|h| format!("`{h}`")).collect::<Vec<_>>().join(" and ");
                let (primary, why) = if headers.len() == 1 {
                    (
                        format!("{used_as} only for {written}, and this value's type argument is still open"),
                        "that block is written for one instance; with the argument open, nothing says this value is it",
                    )
                } else {
                    (
                        format!("{used_as} for {written}, and this value's type argument is still open"),
                        "each of those blocks has its own body; with the argument open, nothing says which one runs",
                    )
                };
                let fix = match example {
                    Some(example) => format!("say which: give it a type, `let v: {example} = …`"),
                    None => format!("say which: give it a type, with `{ty}`'s arguments filled in"),
                };
                Diagnostic::error(format!("couldn't work out which `{}` this is", ty))
                    .with_code("E0432")
                    .with_primary(*span, primary)
                    .with_fix(fix)
                    .with_why(why)
            }

            SingleLetterTypeName { name, kind, span } => {
                Diagnostic::error(format!(
                    "single-letter type name `{}` is reserved for type parameters",
                    name
                ))
                .with_code("E0357")
                .with_primary(*span, format!("{} named with a single letter", kind))
                .with_help(format!("rename `{}` to a descriptive name", name))
                .with_fix(format!("rename `{}` to a descriptive name", name))
                .with_why("single uppercase letters in signatures always mean type parameters — a concrete type with that name would be unusable [type.gradual/PC3]")
            }

            LowercaseTypeName { name, kind, span } => {
                let mut fixed = name.clone();
                if let Some(first) = fixed.get(0..1) {
                    fixed.replace_range(0..1, &first.to_ascii_uppercase());
                }
                Diagnostic::error(format!("type name `{}` starts with a lowercase letter", name))
                    .with_code("E0417")
                    .with_primary(*span, format!("{} named in lowercase", kind))
                    .with_fix(format!("rename it `{}`", fixed))
                    .with_why("a type's name starts with a capital, so `Name(…)` reads as building a value and `name(…)` as calling a function, without looking anything up [type.structs/S1a]")
            }

            TryInNonPropagatingContext { return_ty, span } => {
                Diagnostic::error(format!(
                    "`try` requires function returning Result or Option, found `{}`",
                    return_ty
                ))
                .with_code("E0316")
                .with_primary(*span, "try used here")
                .with_help("change the function return type to `T or E` to use `try`")
                .with_fix("change the function return type to `T or E`")
                .with_why("`try` propagates errors upward — the enclosing function must declare an error type in its return")
            }

            TryErrorMismatch { inner_err, outer_err, span } => {
                Diagnostic::error(format!(
                    "error type mismatch: `try` propagates `{}`, but function returns `_ or {}`",
                    inner_err, outer_err
                ))
                .with_code("E0355")
                .with_primary(*span, format!("propagates `{}`", inner_err))
                .with_fix(format!(
                    "name the wrap here — `expr catch e => return {}.SomeVariant(e)` — or give `{}` a variant taking a single `{}`, which `try` then fills in on its own",
                    outer_err, outer_err, inner_err
                ))
                .with_why("try propagates errors to the enclosing function — the error types must be compatible [error-types/ER9]")
            }

            AmbiguousErrorWrap { inner_err, outer_err, variants, span } => {
                Diagnostic::error(format!(
                    "`try` can't tell which variant of `{}` should wrap `{}`",
                    outer_err, inner_err
                ))
                .with_code("E0359")
                .with_primary(*span, format!("propagates `{}`", inner_err))
                .with_note(format!(
                    "{} each take a single `{}`",
                    variants.iter().map(|v| format!("`{}`", v)).collect::<Vec<_>>().join(" and "),
                    inner_err,
                ))
                .with_fix(format!(
                    "name the one you want: `expr catch e => return {}.{}(e)`",
                    outer_err,
                    variants.first().map(String::as_str).unwrap_or("Variant"),
                ))
                .with_why("`try` only wraps on its own when exactly one variant of the boundary enum takes the error [error-types/ER31a]")
            }

            TryAbsenceIntoResult { return_ty, span } => {
                let diag = Diagnostic::error("`try` here would propagate `none`, and this function has no absent branch")
                    .with_code("E0399")
                    .with_primary(*span, "`none` has nowhere to go");
                // An inferred error union left with nothing in it shows as
                // `<error>`: the note would only confuse.
                let diag = match return_ty {
                    crate::Type::Result { err, .. } if **err == crate::Type::Error => diag,
                    _ => diag.with_note(format!("this function returns `{}`", return_ty)),
                };
                // A `void or E` function can also just stop.
                let fix = match return_ty {
                    crate::Type::Result { ok, .. } if **ok == crate::Type::Unit => {
                        "stop here instead: `x ?? return`, or name the error: `x ?? return <error>`"
                    }
                    _ => "name the error instead: `x ?? return <error>`",
                };
                diag.with_fix(fix)
                    .with_why("bare `try` sends the operand's other branch out unchanged, so it has to fit the return — an absence doesn't fit an error branch [type.errors/ER47]")
            }

            TryErrorIntoOptional { return_ty, span } => {
                Diagnostic::error("`try` here would propagate an error, and this function only returns absence")
                    .with_code("E0400")
                    .with_primary(*span, "the error has nowhere to go")
                    .with_note(format!("this function returns `{}`", return_ty))
                    .with_fix("drop the error where it happens: `r catch _ => return none`")
                    .with_why("bare `try` sends the operand's other branch out unchanged, so it has to fit the return [type.errors/ER47]")
            }

            TryOnFlatShape { found, span } => {
                Diagnostic::error(format!(
                    "`try` on `{}` has two ways to leave — the error and the absence",
                    found
                ))
                .with_code("E0362")
                .with_primary(*span, "which branch should leave?")
                .with_fix("say both: `try f() ?? return none` — `try` sends the error up, `??` handles the absence here")
                .with_why("a value that can fail and can be absent needs each outcome spelled out; `try` alone would guess [type.errors/ER47, ER16b]")
            }

            CatchOnOptional { found, span } => {
                Diagnostic::error(format!("`catch` on `{}` — an absence carries no error to bind", found))
                    .with_code("E0363")
                    .with_primary(*span, "nothing to catch")
                    .with_fix("use `??` for the absent case: `x ?? <value>`")
                    .with_why("`catch` names or drops an error; `none` isn't one [type.errors/ER14]")
            }

            PresenceTestOnResult { found, span } => {
                Diagnostic::error(format!("`?` on `{}` — `?` asks whether a value is there, and this can fail", found))
                    .with_code("E0368")
                    .with_primary(*span, "this is a result, not an optional")
                    .with_fix("test the error with `r is <ErrorType> as e`, or handle it with `r catch e => …`")
                    .with_why("presence and failure are different questions: a miss carries nothing, a failure carries an error you shouldn't step over [type.errors/ER12]")
            }

            CoalesceOnResult { found, span } => {
                Diagnostic::error(format!("`??` on `{}` — `?` marks absence, and this can fail", found))
                    .with_code("E0364")
                    .with_primary(*span, "this is a result, not an optional")
                    .with_fix("use `catch _ => <value>`, which says an error is being dropped")
                    .with_why("the fallbacks are split by shape on purpose: a miss carries nothing, a failure carries something you shouldn't silently lose [type.errors/ER12]")
            }

            CoalesceOnNonOptional { found, from_index, value_span, default_span, .. } => {
                // Two labels, because the operator is not the thing that's
                // wrong. Blaming the whole expression put the caret on the
                // binding and left the reader to work out which half of it
                // couldn't be missing (#662): the left operand's type is the
                // reason, and the fallback is the part to delete.
                let d = Diagnostic::error(format!(
                    "`??` on `{}` — there's no absent branch to fall back to", found
                ))
                .with_code("E0831")
                .with_primary(*value_span, format!("this is a `{}`, and it's always there", found))
                .with_secondary(*default_span, "so the fallback can never run");
                let d = if *from_index {
                    // The reason this case gets its own advice: indexing is the
                    // one operation that *looks* like it might not find
                    // anything and still hands back a plain `T`.
                    d.with_fix("ask for the optional instead of indexing:\n    m[k] ?? fallback   →   m.get(k) ?? fallback")
                } else {
                    d.with_fix("drop the `??` and its right side:\n    x ?? fallback   →   x")
                };
                d.with_why("`??` supplies the other branch of a `T?`. A value that is always present has no other branch, so there is nothing for the right side to be [type.optionals/OPT3, OPT11]")
            }

            ForceUnwrapOnNonOptional { found, span } => {
                Diagnostic::error(format!(
                    "`!` on `{}` — there's no payload to force out", found
                ))
                .with_code("E0832")
                .with_primary(*span, format!("this is a `{}`, and it's always there", found))
                .with_fix("drop the `!`:\n    x!   →   x")
                .with_why("`x!` takes the payload out of a `T?` and panics when there isn't one. A value that is always present has no wrapper to take it out of [type.optionals/OPT13]")
            }

            NotOnOptional { found, span } => {
                Diagnostic::error(format!("`!` on `{}` — negation doesn't reach through an optional", found))
                    .with_code("E0830")
                    .with_primary(*span, "this is an optional, not a bool")
                    .with_fix("test for absence with `x is none`, or narrow first and negate the payload: `if x? as v { !v }`")
                    .with_why("`T?` doesn't coerce to `T`; lifting `!` through the wrapper would be ambiguous — on a `bool?`, `!x` could mean negate the payload or test for absence, and `x!` already means force-unwrap [type.optionals/OPT5, OPT15]")
            }

            PointeeMismatch { from, to, span } => {
                let elem = |t: &crate::Type| match t {
                    crate::Type::RawPtr(inner) => inner.to_string(),
                    other => other.to_string(),
                };
                let (from_elem, to_elem) = (elem(from), elem(to));
                Diagnostic::error(format!(
                    "`{}` can't be used where `{}` is expected",
                    from, to
                ))
                    .with_code("E0857")
                    .with_primary(*span, format!(
                        "this points at `{}`, the slot reads `{}`",
                        from_elem, to_elem
                    ))
                    // A pointer to a scalar usually comes from a buffer's
                    // `as_ptr()`; a pointer to anything else from `&x`.
                    .with_fix(match to {
                        crate::Type::RawPtr(inner) if matches!(**inner, crate::Type::Generic { .. } | crate::Type::UnresolvedGeneric { .. } | crate::Type::UnresolvedNamed(_)
                            | crate::Type::Named(_) | crate::Type::Tuple(_) | crate::Type::Array { .. }
                            | crate::Type::String) => format!("point at a `{}`: `&x` where `x: {}`", to_elem, to_elem),
                        _ => format!("build the buffer at the element type the slot wants — a `Vec<{}>` here", to_elem),
                    })
                    .with_why("a pointer's element type is part of it: nothing converts the bytes, so the other side would read a different number of them at a different stride [mem.unsafe, struct.c-interop/TM2]")
            }

            ErrorUnionNarrowing { from, to, extra, span } => {
                Diagnostic::error(format!(
                    "`{}` doesn't fit in `{}` — it can fail with `{}`, and this can't",
                    from, to, extra
                ))
                    .with_code("E0415")
                    .with_primary(*span, format!("this can fail with `{}`", extra))
                    .with_fix(format!(
                        "handle `{extra}` here with `catch e => …` or `if r is {extra} as e`, or widen the slot's error type to include it"
                    ))
                    .with_why("an error union never narrows: a narrower slot would hold an error its own type says it can't, and the two backends read those bytes differently [type.errors/ER11, ER31]")
            }

            NarrowingNeedsPolicy { from, to, span } => {
                Diagnostic::error(format!(
                    "`{}` doesn't fit in `{}` — some values would be lost",
                    from, to
                ))
                    .with_code("E0370")
                    .with_primary(*span, format!("this is a `{}`", from))
                    .with_fix(format!(
                        "say which values to lose: `x.to<{}>()!` asserts it fits, \
                         `x.wrap<{}>()` keeps the low bits, `x.clamp<{}>()` pins to the range",
                        to, to, to
                    ))
                    .with_why(if [from, to].iter().any(|t| matches!(t, crate::Type::Usize | crate::Type::Isize)) {
                        "`usize` and `isize` are 32 bits on a 32-bit target, and a conversion is implicit only when it can't fail on any target, so the program means the same wherever it's built [type.primitives/CV1a, P2]"
                    } else {
                        "widening is implicit because it can't fail; this can, so the policy is written at the site rather than guessed [type.primitives/CV1a, CV2]"
                    })
            }

            IntFloatArithmetic { op, left, right, span } => {
                let (int_ty, float_ty) = if matches!(left, crate::Type::F32 | crate::Type::F64) {
                    (right, left)
                } else {
                    (left, right)
                };
                Diagnostic::error(format!(
                    "`{}` between `{}` and `{}` — one is an integer, the other a float",
                    op, left, right
                ))
                    .with_code("E0401")
                    .with_primary(*span, format!("`{}` on the left, `{}` on the right", left, right))
                    .with_fix(format!(
                        "bring the `{int_ty}` over and say what happens when it doesn't land exactly: `x.round<{float_ty}>()` is the usual one, and `x as {float_ty}` is only for the widths where it can't lose anything"
                    ))
                    .with_why(
                        "int→float is never implicit — a wide integer doesn't survive the trip (past 2^53 an `i64` loses its low bits in an `f64`), so the conversion has to be written. Native took the left operand's type and dropped the other side, which is why this was a wrong answer rather than an error [type.primitives/CV1a]"
                            .to_string(),
                    )
            }

            MixedSignednessArithmetic { op, left, right, span } => {
                Diagnostic::error(format!(
                    "`{}` between `{}` and `{}` — one is signed, the other isn't",
                    op, left, right
                ))
                    .with_code("E0371")
                    .with_primary(*span, format!("`{}` on the left, `{}` on the right", left, right))
                    .with_fix(format!(
                        "bring the `{}` over to `{}`, and say what happens when it doesn't fit: \
                         `x.clamp<{}>()` pins to the range, `x.wrap<{}>()` keeps the low bits, \
                         `x.to<{}>()` hands back a `{} or ConvertError`",
                        right, left, left, left, left, left
                    ))
                    .with_why(format!(
                        "there is no result type that holds both — `{}` can't hold every `{}` \
                         and `{}` can't hold every `{}`, so widening one silently would be a \
                         guess. Comparison is the exception: `a < b` has an answer by value even \
                         across signedness, and arithmetic doesn't [type.operators/ORD4]",
                        left, right, right, left
                    ))
            }

            NoAutoWrapOutsideReturn { value, target, span } => {
                Diagnostic::error(format!(
                    "a `{}` doesn't become a `{}` here — auto-wrap only fires at `return`",
                    value, target
                ))
                    .with_code("E0828")
                    .with_primary(*span, format!("this is a `{}`, and nothing wraps it", value))
                    .with_fix(format!(
                        "get the value from something that already returns `{}` — a call, or a \
                         small `func` whose `return` does the wrapping",
                        target
                    ))
                    .with_why("at a `return` the branch is obvious from the signature; at an assignment it isn't, so the choice between the success and error branch is written rather than inferred. Optionals are exempt — a `T?` widens anywhere, because `none` is the only other branch [type.errors/ER11]")
            }

            TakeOnNonOptional { found, span } => {
                Diagnostic::error(format!("`take` needs an optional slot, found `{}`", found))
                    .with_code("E0365")
                    .with_primary(*span, "not a `T?` place")
                    .with_fix("make the slot optional, or read it without emptying it:\n    pending: Request   →   pending: Request?\n    take conn.pending  →   conn.pending")
                    .with_why("`take` leaves `none` behind, so the place has to have an absent branch to leave [type.optionals/OPT32]")
            }

            TakeOnImmutablePlace { name, kind, span } => {
                use crate::checker::BindingKind as K;
                let (what, fix) = match kind {
                    K::Param => (
                        "a parameter that borrows".to_string(),
                        format!("declare it `mutate {name}: …` to empty it for the caller, or `take {name}: …` to own it"),
                    ),
                    K::Bound(crate::BoundFrom::Payload | crate::BoundFrom::Chain) => (
                        "a binding read out of another value".to_string(),
                        "`take` the slot in the value it was read out of, which has to be writable".to_string(),
                    ),
                    K::Bound(crate::BoundFrom::Element) => (
                        "a read-only loop element".to_string(),
                        format!("walk the collection with `for mutate {name} in …`"),
                    ),
                    K::Bound(crate::BoundFrom::ReadOnlySource) => (
                        "an element of a read-only binding".to_string(),
                        "declare the collection `mut`, or take the parameter as `mutate`".to_string(),
                    ),
                    K::WithRead => (
                        "bound from a shared read lock".to_string(),
                        format!("with shared.write() as {name} {{ … }}"),
                    ),
                    K::ModuleConst => (
                        "a module `const`".to_string(),
                        "keep the value somewhere writable: a `mut` local, or a field of a value you own".to_string(),
                    ),
                    K::Let | K::Mut | K::MutateParam => ("a `let` binding".to_string(), format!("declare it `mut {name} = …`")),
                    K::WithView => unreachable!("a `with` cut binding is writable"),
                };
                Diagnostic::error(format!("`take` would empty `{name}`, which is {what}"))
                    .with_code("E0366")
                    .with_primary(*span, "not writable")
                    .with_fix(fix)
                    .with_why("`take` writes `none` back into the slot — that's a mutation [type.optionals/OPT32]")
            }

            WrapperMethodCut { method, receiver, fix, span } => {
                Diagnostic::error(format!("no method `{}` on `{}`", method, receiver))
                    .with_code("E0367")
                    .with_primary(*span, "the wrapper shapes have no methods")
                    .with_fix(fix.clone())
                    .with_why("`T?` and `T or E` are operator-only: one spelling per job, and the right side is lazy by construction [std.api/SD4]")
            }

            WrapperFieldCut { field, receiver, chained, span } => {
                let fix = if *chained {
                    format!("`?.` unwraps one layer; bind the outer one first: `if x? as inner {{ … inner?.{0} … }}`", field)
                } else {
                    format!("`x?.{0}` reads it when present, or bind first: `if x? as v {{ … v.{0} … }}`", field)
                };
                Diagnostic::error(format!("no field `{}` on `{}`", field, receiver))
                    .with_code("E0978")
                    .with_primary(*span, "the value may be absent")
                    .with_fix(fix)
                    .with_why("an optional has no fields of its own, and `if x?` doesn't change `x`'s type: the payload is reached through `?.` or an `as` bind [type.optionals/OPT19]")
            }

            TryOutsideFunction { span } => {
                Diagnostic::error("`try` has nowhere to send the error here")
                    .with_code("E0317")
                    .with_primary(*span, "not inside a function or test")
                    .with_help("handle it where it happens: `?? fallback` for an optional, `catch e => …` for a result")
                    .with_fix("const LIMIT: i64 = parse_limit() ?? 100")
                    .with_why("`try` leaves through the enclosing function's error branch, or ends the enclosing test; a constant's initializer has neither. Under `comptime`, `!` turns an error into a compile error (ctrl.comptime/CT47)")
            }

            MissingReturn { function_name: Some(function_name), expected_type, span } => Diagnostic::error(format!(
                "missing return statement in `{}`",
                function_name
            ))
            .with_code("E0318")
            .with_primary(*span, "function ends without returning")
            .with_help(format!(
                "add `return` statement with a value of type `{}`",
                expected_type
            ))
            .with_fix(format!("add `return` statement with a value of type `{}`", expected_type))
            .with_why("all code paths in a non-void function must produce a value via explicit `return`"),
            // The same error in a closure: it has no name to give, and its
            // return type was read off its `return`s, not written.
            MissingReturn { function_name: None, expected_type, span } => {
                Diagnostic::error("this closure can end without returning a value".to_string())
                    .with_code("E0318")
                    .with_primary(*span, format!("a path reaches the end here, where the closure's `return`s give a `{}`", expected_type))
                    .with_fix(format!("end that path in `return` with a `{}`", expected_type))
                    .with_why("a closure with a `{ }` body returns only through `return`, like a function, so every path needs one [mem.closures]")
            }

            NoReturnFinishes { function_name, span } => Diagnostic::error(format!(
                "`{}` is `@noreturn`, but its body can finish",
                function_name
            ))
            .with_code("E0809")
            .with_primary(*span, "a path reaches the end of the function here")
            .with_fix("end every path in something that doesn't come back: `panic(…)`, `exit(…)`, a `loop` with no `break`; or drop `@noreturn`")
            .with_why("callers rely on `@noreturn`: code after the call is treated as unreachable, and an arm that calls it needs no value"),

            NoReturnReturns { span } => Diagnostic::error("`return` in a `@noreturn` function")
                .with_code("E0850")
                .with_primary(*span, "this would come back to the caller")
                .with_fix("end this path in `panic(…)` or `exit(…)`, or drop `@noreturn`")
                .with_why("a `@noreturn` function never comes back, so there's nothing for `return` to do"),

            ValueFromTest { span } => Diagnostic::error("a test returns nothing, so `return` can't hand back a value")
                .with_code("E0851")
                .with_primary(*span, "this value has nowhere to go")
                .with_fix("write `return` on its own to end the test early, or `assert` on the value")
                .with_why("a test or benchmark passes by reaching its end or a bare `return`, and fails on a failed `assert`, a `panic` or an error out of `try`"),

            GenericError(msg, span) => Diagnostic::error(format!("generic argument error: {}", msg))
                .with_code("E0319")
                .with_primary(*span, "invalid generic argument")
                .with_help("check the generic parameter count and types")
                .with_fix("check the generic parameter count and types")
                .with_why("generic arguments must match the declaration's type parameter constraints"),

            AliasingViolation { var, borrow_span, access_span, access_changes: true, method } => {
                Diagnostic::error(format!("cannot change `{}` while `{}` holds it", var, method))
                    .with_code("E0320")
                    .with_primary(*access_span, format!("the closure changes `{}` here", var))
                    .with_secondary(*borrow_span, format!("`{}` is lent to `{}` here", var, method))
                    .with_help("finish the change before the call, or work on a copy inside the closure")
                    .with_why("the closure runs while the call still holds the value, so the change could pull it out from under the call")
            }

            AliasingViolation { var, borrow_span, access_span, access_changes: false, method } => {
                Diagnostic::error(format!("cannot read `{}` while `{}` changes it", var, method))
                    .with_code("E0320")
                    .with_primary(*access_span, format!("the closure reads `{}` here", var))
                    .with_secondary(*borrow_span, format!("`{}` is lent to `{}` for changing here", var, method))
                    .with_help(format!("read what the closure needs into a `let` before calling `{}`", method))
                    .with_why("the closure runs while the call is changing the value, so it could see it half-changed")
            }

            MutateReadOnlyParam { name, span } => {
                Diagnostic::error(format!("cannot mutate parameter `{}`", name))
                    .with_code("E0321")
                    .with_primary(*span, format!("`{}` is read-only (default)", name))
                    .with_help("add `mutate` before the parameter to allow mutation".to_string())
                    .with_fix("add `mutate` keyword to the parameter declaration")
                    .with_why("parameters are read-only by default — add `mutate` to indicate the function modifies this value")
            }

            ReplaceLentInterface { name, interface, span } => {
                Diagnostic::error(format!("cannot replace `mutate` parameter `{}` of type `any {}`", name, interface))
                    .with_code("E0325")
                    .with_primary(*span, format!("`{}` is the caller's own value, lent as `any {}`", name, interface))
                    .with_help("call its methods or write its fields; to hand back a different value, return the new value")
                    .with_fix(format!("return the new value (`-> any {}`) and let the caller assign it", interface))
                    .with_why("the caller fixed the concrete type when it lent the value, and a different type wouldn't fit its slot [type.interfaces/TR18]")
            }

            OwnedLoopOverLinear { container, span } => Diagnostic::error(
                "a `for` over a vector it owns would drop what's left if it exits early",
            )
            .with_code("E0844")
            .with_primary(*span, format!("the loop owns this `{}`, and a `break`, `return` or `try` leaves the rest", container))
            .with_fix("drain with `while v.pop()? as x { … }`: an early exit leaves the rest in `v`, still owed")
            .with_why("the elements must be consumed exactly once, and nothing consumes what a loop leaves behind [mem.resource-types/RC5]"),

            RackNodeNotStruct { node, span } => {
                Diagnostic::error(format!("`Rack<{}>`: a rack's nodes have to be structs", node))
                    .with_code("E0326")
                    .with_primary(*span, format!("`{}` has no fields for an edge to live in", node))
                    .with_fix(format!("a list of values is a `Vec<{}>`; a graph wants a struct node whose edges are `Link<T>?` fields", node))
                    .with_why("a rack exists so its nodes can point at each other and `delete` can null the edges into one; a node with no fields has nothing to point with, so it would be a slower `Vec` [mem.racks/RK14]")
            }

            OpaqueByValue { name, span } => {
                Diagnostic::error(format!("`{name}` is an opaque C type, so it can only be used behind a pointer"))
                    .with_code("E1041")
                    .with_primary(*span, format!("holds a `{name}` by value"))
                    .with_fix(format!("use a pointer, `*{name}`, the way C code passes it around"))
                    .with_why("`extern \"C\" struct` declares a type by name only: Rask knows neither its size nor its fields, so it can't make room for one. C hands such a type out as a pointer [struct.c-interop/CI2]")
            }

            NonOptionalLink { span } => {
                Diagnostic::error("a required `Link<T>` edge is not supported yet")
                    .with_code("E0327")
                    .with_primary(*span, "this edge is required, so delete has no `none` to set it to")
                    .with_help("write the field as `Link<T>?` for now")
                    .with_fix("add `?` — `target: Link<Entity>?`")
                    .with_why("a required edge needs two things this prototype doesn't have: a batch to build it in (a cycle needs one side written before its target exists) and a declared delete policy — cascade or restrict — for when its target dies, since there is no `none` to fall back to. An optional edge needs neither. Inside a container (`Vec<Link<T>>`, `Map<K, Link<T>>`) a bare link is fine either way: delete drops the entry rather than nulling it")
            }

            RecursiveTypeHasNoSize { name, through, site, span } => {
                let what = match site {
                    crate::checker::HoldsItself::Field => "this field",
                    crate::checker::HoldsItself::Wraps => "the type it wraps",
                };
                Diagnostic::error(format!("`{}` contains itself, so it has no size", name))
                    .with_code("E0890")
                    .with_primary(
                        *span,
                        if through.is_empty() {
                            format!("{} is a `{}`, the type being declared", what, name)
                        } else {
                            format!("{} reaches `{}` again: {}", what, name, through)
                        },
                    )
                    .with_help(format!(
                        "store it in its own block: `Heap<{}>?`, or give the nodes identity with a `Rack` and `Link<{}>?`",
                        name, name
                    ))
                    .with_fix(format!(
                        "`Heap<{}>?` when each one has a single owner, or a `Rack` and `Link<{}>?` when they point at each other",
                        name, name
                    ))
                    .with_why(format!(
                        "a field is stored inline, so `{name}` needs room for the `{name}` inside it, which needs room for the one inside that, and no size satisfies it. `Heap<T>` puts the value in a block of its own and leaves the address in the field — that is the one for a list or a tree, where each node has a single owner. `Rack` plus `Link<T>?` is the one for nodes that point at each other or need identity [mem.racks]. `T?` and a tuple are inline too, so neither of them breaks the cycle on its own",
                        name = name
                    ))
            }

            LinkNotOrderable { op, recv, span } => {
                Diagnostic::error(format!("`{}` on `{}` would go by address", op, recv))
                    .with_code("E0406")
                    .with_primary(*span, "nodes have no order of their own")
                    .with_help("`==` asks whether two links name the same node; ordering needs something the nodes declare")
                    .with_fix("order by a field: `a.id < b.id`, or `links.sort_by_key(|l| l.id)`")
                    .with_why("a link is the address of its node [mem.racks/RK2], so `<` answers from wherever the allocator put the chunk. Padding the heap before the rack is built changes the result, which makes a sorted walk over links unreproducible [determinism/D11]. Two nodes have no order to define — only identity, which is what `==` compares [mem.racks/RK11]")
            }

            CollectionNotOrderable { op, recv, noun, span } => {
                Diagnostic::error(format!("`{}` on `{}`: {} has no order", op, recv, noun))
                    .with_code("E0414")
                    .with_primary(*span, "vectors, arrays, maps and sets compare for equality only")
                    .with_help("say which order you mean: by length, by one element, or by a key")
                    .with_fix("`a.len() < b.len()`, `a[0] < b[0]`, or `rows.sort_by_key(|r| r[0])`")
                    .with_why("`Vec<T>` is `Equal` and `Hashable` when `T` is [type.generics/EQ4, HA3b], and `Map`/`Set` are `Equal` when their contents are [EQ4a], but none is `Comparable` [CO1]. Shorter-first, element-by-element and sum-first are all reasonable orders for a collection, and none of them is the obvious one, so there is no `<` to guess at. A fixed array shares `Vec`'s methods and its answer")
            }

            TakeSelfThroughLink { method, node, span } => {
                Diagnostic::error(format!("`{}` takes its `{}`, and a link only reaches one", method, node))
                    .with_code("E0910")
                    .with_primary(*span, format!("`{}` would move the node out of its rack", method))
                    .with_help(format!("call it on a `{}` you own; a node's life ends with `rack.delete(link)`", node))
                    .with_fix(format!("if `{}` doesn't need to consume the node, declare it `func {}(self, …)` or `mutate self`", method, method))
                    .with_why("the rack owns its nodes for their whole life [mem.racks/RK1], and a link is a reference to one [RK2]. `take self` consumes the receiver, which would leave the rack holding a node that is gone — every other link to it would read freed memory")
            }

            SharedStrategyMismatch { found, expected, span } => {
                Diagnostic::error(format!(
                    "this `Shared` uses the `{}` strategy, but `{}` is expected here",
                    found, expected
                ))
                    .with_code("E0381")
                    .with_primary(*span, format!("`Shared<_, {}>` here", found))
                    .with_fix(format!(
                        "build it with `Shared.{}(…)`, or write the type as \
                         `Shared<_, {}>` if `{}` is what you meant",
                        match expected.as_str() {
                            "Mutex" => "mutex",
                            "Local" => "local",
                            _ => "new",
                        },
                        found, found
                    ))
                    .with_help(
                        "code that works under any strategy says so: \
                         `func serve<S>(c: Shared<Config, S>)` [conc.sync/SH4]",
                    )
                    .with_why(
                        "the strategy picks which lock the accessors take, so the two \
                         have to agree. A `Local` box read through the read-write-lock \
                         entry points blocks forever — it has no lock for them to take \
                         [conc.sync/SH2]",
                    )
            }

            SharedAccessClosure { method, span } => {
                Diagnostic::error(format!("`{}` on a `Shared` doesn't take a closure", method))
                    .with_code("E0900")
                    .with_primary(*span, format!("`.{}(…)` with an argument", method))
                    .with_fix(format!(
                        "open a `with` block, whose value is the block's last expression:\n    \
                         with s.{m}() as v {{ v * 2 }}\n\
                         or chain the access into one expression: `s.{m}().field`",
                        m = method,
                    ))
                    .with_why(
                        "`read` and `write` block until the lock is free, and a blocking \
                         access is scoped by a `with` block or a single expression. A \
                         closure is the shape of `try_read`/`try_write`, which can fail \
                         to get the lock and say so [conc.sync]",
                    )
            }

            StrategyAsContainer { name, constructor, span } => {
                Diagnostic::error(format!("`{}` is a strategy for `Shared`, not a container", name))
                    .with_code("E0380")
                    .with_primary(*span, format!("`{}` holds no value to make or lock", name))
                    .with_fix(format!("let shared = {}(value)", constructor))
                    .with_help(format!("`{}` builds a `Shared<T, {}>`", constructor, name))
                    .with_why(
                        "`Cell`, `Shared` and `Mutex` were one concept — one value, \
                         several accessors, a scoped view — differing only in what \
                         synchronization they took. `Shared` holds the value, and \
                         `Readers`, `Mutex` and `Local` name how it locks \
                         [analysis.storage-consolidation]",
                    )
            }

            MutateConst { name, span } => {
                Diagnostic::error(format!("cannot mutate `{}` — declared `let`", name))
                    .with_code("E0302")
                    .with_primary(*span, format!("`{}` is a let binding — immutable", name))
                    .with_help(format!("change `let {}` to `mut {}` to allow mutation", name, name))
                    .with_fix(format!("replace `let {}` with `mut {}`", name, name))
                    .with_why("`let` bindings forbid rebinding and mutation. Use `mut` when you need to modify the value or call mutating methods.")
            }

            MutateBoundName { name, from, span } => {
                use crate::BoundFrom;
                let d = Diagnostic::error(format!(
                    "cannot mutate `{}` — it's a binding, not a slot",
                    name
                ))
                    .with_code("E0372");
                match from {
                    BoundFrom::Payload | BoundFrom::Chain => d
                        .with_primary(*span, format!(
                            "`{}` is the value the test proved was there, read out of the original",
                            name
                        ))
                        .with_help("write through the original, or build a new value and put it back")
                        .with_fix(format!(
                            "read what you need inside the block and assign back outside it — \
                             `mut copy = {}.field` … `original = …` — or give the type a method \
                             that takes `mutate self` and call it on the original",
                            name
                        ))
                        .with_why("`as v` names the payload a test proved present, and there is no `let` here to make `mut`. The payload is read out of the scrutinee, so a write to `v` would land on the copy and be lost — the compiler rejects it instead of dropping it silently [type.optionals/OPT19]"),
                    BoundFrom::Element => d
                        .with_primary(*span, format!(
                            "`{}` is a read-only element of the collection being walked",
                            name
                        ))
                        .with_help("add `mutate` to the loop to write through the element")
                        .with_fix(format!("for mutate {} in … {{ … }}", name))
                        .with_why("a plain `for` yields elements read-only; `for mutate x in xs` is the mode whose writes reach the collection. Without it the two backends disagreed about what the write meant — the interpreter wrote through and native dropped it [std.iteration/I1, I4]"),
                    BoundFrom::ReadOnlySource => d
                        .with_primary(*span, format!(
                            "`{}` is an element of a read-only binding",
                            name
                        ))
                        .with_help("a `with` block writes its binding back into the source at the end, so the source has to be writable")
                        .with_fix("declare the collection `mut`, or take the parameter as `mutate`")
                        .with_why("`let` is deep and a plain parameter is read-only, element by element; `with` is a way to reach an element, not a way around that [mem.borrowing]"),
                }
            }

            MutateThroughChain { receiver, method, span } => {
                let call = match receiver {
                    Some(r) => format!("{r}?.{method}(…)"),
                    None => format!("?.{method}(…)"),
                };
                let from = match receiver {
                    Some(r) => format!("`{r}`"),
                    None => "the optional".to_string(),
                };
                // The rewrite's names must not shadow the receiver's root.
                let root = receiver.as_deref().map(|r| r.split('.').next().unwrap_or(r)).unwrap_or("o");
                let pick = |a: &'static str, b: &'static str| if root == a { b } else { a };
                let (val, copy) = (pick("val", "found"), pick("copy", "changed"));
                let fix = match receiver {
                    Some(r) => format!(
                        "take the value out, change it, and put it back:\n    if (take {r})? as {val} {{\n        mut {copy} = {val}\n        {copy}.{method}(…)\n        {r} = {copy}\n    }}"
                    ),
                    None => format!(
                        "keep the optional in a `mut` local first, then take the value out, change it, and put it back:\n    if (take o)? as {val} {{\n        mut {copy} = {val}\n        {copy}.{method}(…)\n        o = {copy}\n    }}"
                    ),
                };
                Diagnostic::error(format!("`{call}` would change a copy read out of {from}"))
                    .with_code("E0336")
                    .with_primary(*span, format!("`{method}` takes `mutate self`, and `?.` hands it the value read out of {from}"))
                    .with_fix(fix)
                    .with_why("`?.` reads the payload out the way `if x? as v` does, so a change made through it would land on the copy and be lost. The compiler refuses it rather than drop the write silently [type.optionals/OPT10, OPT19]")
            }

            WriteThroughForce { span } => {
                Diagnostic::error("cannot write into a payload `!` read out")
                    .with_code("E0985")
                    .with_primary(*span, "`!` hands back a copy of what the optional holds")
                    .with_help("copy the payload out, change the copy, and assign it back")
                    .with_fix("mut next = opt!\nnext.n = 5\nopt = next")
                    .with_why("`x!` reads the payload out, the same as `if x? as v` does, so a write into it would land on the copy and be lost [type.optionals/OPT19]. A link is different: its fields are the node's, so `x!.f = v` on a `Link<T>?` writes the node")
            }
            MutateWithBinding { name, span } => {
                Diagnostic::error(format!("cannot mutate `{}` — bound from a shared read lock", name))
                    .with_code("E0360")
                    .with_primary(*span, format!("`{}` comes from `.read()` — concurrent readers may hold the lock", name))
                    .with_help("use `.write()` for exclusive access if you need to mutate".to_string())
                    .with_fix(format!("with shared.write() as {} {{ … }}", name))
                    .with_why("a shared read lock permits other readers at the same time (conc.sync/R1) — writing back through it would race them")
            }

            StringIsImmutable { method, span } => {
                // `push` on a builder takes a string, `push_char` takes a char —
                // point at whichever matches what they were reaching for.
                let builder_call = match method.as_str() {
                    "push_char" | "push_byte" => "b.push_char(c)",
                    _ => "b.push(s)",
                };
                Diagnostic::error(format!("`string` has no `{}` — strings are immutable", method))
                    .with_code("E0331")
                    .with_primary(*span, "a string can't be modified in place".to_string())
                    .with_help("build the text in a StringBuilder, then call .build() for the finished string")
                    .with_fix(format!("mut b = StringBuilder.new()  …  {}  …  let s = b.build()", builder_call))
                    .with_why("a string is an immutable 16-byte value and every copy shares one buffer, so an in-place write would change copies you never touched. A StringBuilder owns its buffer alone, and build() hands it over without copying [std.strings/S7]")
            }
            StringNewRemoved { span } => {
                Diagnostic::error("`string.new()` doesn't exist — an empty string is `\"\"`")
                    .with_code("E0387")
                    .with_primary(*span, "no such constructor".to_string())
                    .with_help("if this was the start of a string you meant to append to, use a StringBuilder — `string` can't be mutated")
                    .with_fix("let s = \"\"".to_string())
                    .with_why("one spelling per operation [std.api/SD5] — `\"\"` is already the empty string, and `string.new()` only ever existed to open a sequence of pushes that `string` doesn't support [std.strings/S7]")
            }
            TemporaryKept { ty, holder, what, keep, span } => {
                use crate::KeptBy;
                let (title, label) = match holder {
                    KeptBy::Binding(name) => (
                        format!("`{}` would keep a `{}`", name, ty),
                        format!("`{}` would hold it past this line", name),
                    ),
                    KeptBy::Field { owner, field } => (
                        format!("`{}.{}` would keep a `{}`", owner, field, ty),
                        format!("a `{}` field outlives every expression that fills it", owner),
                    ),
                    KeptBy::Element(container) => (
                        format!("a `{}` would keep `{}` values", container, ty),
                        format!("`{}` holds its elements past this line", container),
                    ),
                };
                // What the type is comes first, in the declaration's own
                // words. "Declared `@temporary`" alone explained the refusal
                // by naming the rule that refuses.
                let is = match what {
                    Some(what) => format!("`{}`: {}. It", ty, what),
                    None => format!("`{}` is declared `@temporary`: a value", ty),
                };
                let mut d = Diagnostic::error(title)
                    .with_code("E0303")
                    .with_primary(*span, label)
                    .with_why(&format!(
                        "{} lives for the expression that makes it, so nothing may keep one — \
                         a binding, a field, or a container's element [type.temporary/TM2]",
                        is
                    ));
                if !keep.is_empty() {
                    // One way per line once any of them says what it costs:
                    // the costs are what the reader chooses between.
                    let costed = keep.iter().any(|(_, _, cost)| cost.is_some());
                    let ways: Vec<String> = keep
                        .iter()
                        .map(|(m, out, cost)| match cost {
                            Some(cost) => format!("`.{}()` keeps it as a `{}`. {}", m, out, cost),
                            None => format!("`.{}()` keeps it as a `{}`", m, out),
                        })
                        .collect();
                    d = d.with_fix(ways.join(if costed { "\n" } else { "; " }));
                }
                d
            }

            ReadsAsWrite { ty, field, method, span } => {
                Diagnostic::error(format!("`{}` doesn't lend `{}`: it doesn't only read", ty, method))
                    .with_code("E0307")
                    .with_primary(*span, format!("`{}` reads as its `{}`, for reading", ty, field))
                    .with_why("`@reads_as` lends the field's methods that take `self` as a plain borrow. One that changes or consumes the field would change the struct through a name that only promised to read it [type.reads-as/RA4]")
                    .with_fix(format!("declare `{}` on `{}` itself if it should have it", method, ty))
            }

            ReadsAsNoField { ty, written, fields, span } => {
                let title = match written {
                    Some(w) => format!("`{}` has no field `{}` to read as", ty, w),
                    None => format!("`@reads_as` on `{}` doesn't name a field", ty),
                };
                let mut d = Diagnostic::error(title)
                    .with_code("E0305")
                    .with_primary(*span, "a type reads as one of its own fields")
                    .with_why("`@reads_as(field)` lends a type the read-only methods of one of its fields, called on that field. Naming the field is what makes the lending free: it's a field read, not a conversion [type.reads-as/RA1]");
                if let Some(first) = fields.first() {
                    d = d.with_fix(format!("@reads_as({})", first));
                }
                d
            }

            WithGuardEscapes { name, type_name, span } => {
                Diagnostic::error(format!("the `with` guard `{}` can't leave its block", name))
                    .with_code("E0829")
                    .with_primary(*span, format!("`{}` (a `{}`) is only valid while this block holds access", name, type_name))
                    .with_help("copy a field out, or add a method that returns an owned value")
                    .with_fix(format!("with … as {} {{ {}.some_field }}", name, name))
                    .with_why("`with` hands out access to the value inside, for the block's duration, not a value of its own — returning the guard itself would leave a view into memory the lock no longer protects once the block ends")
            }

            TornLockUpdate { binding, source_name, first_field, second_field, first_span, second_span } => {
                Diagnostic::warning("multi-field update under a lock without staged()".to_string())
                    .with_code("W0907")
                    .with_primary(*first_span, format!("`{}` written first", first_field))
                    .with_secondary(
                        *second_span,
                        format!("`{}` second — a panic between these leaves other tasks a half-done update", second_field),
                    )
                    .with_help(format!(
                        "stage the update: `with {}.staged() as {} {{ … }}` commits as one move on a clean exit and discards on a panic",
                        source_name, binding,
                    ))
                    .with_fix(format!("with {}.staged() as {} {{ … }}", source_name, binding))
                    .with_why("Rask has no lock poisoning — a panic mid-update releases the lock and the next task reads whatever was written (ctrl.panic/LK1–LK4). `staged()` makes the update atomic against that by construction. Add `@allow(torn_lock_update)` to the enclosing function or test block if partial state is harmless here [tool.warnings/W9]")
            }

            UnreachableCode { span, after, leaves } => {
                use crate::checker::Leaves;
                let what = match leaves {
                    Leaves::Return => "this returns",
                    Leaves::Break => "this breaks out of the loop",
                    Leaves::Continue => "this goes back to the top of the loop",
                    Leaves::NoReturnCall => "this call never comes back",
                    Leaves::EndlessLoop => "this loop has no `break`, so it never ends",
                    Leaves::EveryBranch => "every branch of this leaves",
                };
                Diagnostic::warning("unreachable code".to_string())
                    .with_code("W0902")
                    .with_primary(*span, "nothing reaches this")
                    .with_secondary(*after, what)
                    .with_fix("delete the dead code, or move it above the statement that leaves")
                    .with_why("code that can't run is usually a mistake: a `return` left in while debugging, or a step that was meant to happen first. Put `@allow(unreachable_code)` on the function if it's meant [tool.warnings/W4]")
            }

            UnreachableArm { earlier, span } => {
                Diagnostic::error("unreachable match arm".to_string())
                    .with_code("E0949")
                    .with_primary(*span, format!("never runs: `{}` above takes every value it could", earlier))
                    .with_help("delete the arm, or move it above the one that takes its values")
                    .with_why("arms are tried top to bottom and the first match wins. A bare name that isn't a variant binds, so it matches everything — a misspelt variant reads exactly like this, which is why it's an error and not a warning [type.enums/PM7]")
            }

            StagedOutsideWith { name, span } => {
                Diagnostic::error("`staged()` only works as the source of a `with` block")
                    .with_code("E0846")
                    .with_primary(*span, "there is no block here for the commit to happen at")
                    .with_help(format!("write `with {}.staged() as v {{ … }}`; for a single field, `{}.write().field` takes the lock for the expression", name, name))
                    .with_fix(format!("with {}.staged() as v {{ … }}", name))
                    .with_why("staged access works on a copy and commits it as one move when the block exits. `read`/`write` also have an expression-scoped form, where the lock is held for the chain (mem.borrowing/E5) — staged has none, because there would be nowhere to put the commit [conc.sync/ST1]")
            }

            StagedOnLocal { name, span } => {
                Diagnostic::error("`staged()` has nothing to protect under `Local`")
                    .with_code("E0845")
                    .with_primary(*span, format!("`{}` is a `Shared<T, Local>` — one task, no unwind boundary", name))
                    .with_help("use `.write()` here; reach for `staged()` under `Readers` or `Mutex`, where another task could read a torn update")
                    .with_fix(format!("with {}.write() as …", name))
                    .with_why("staged access exists to make a multi-field update atomic against a panic that other tasks would observe. Under `Local` there is no other task to observe it, so the clone buys nothing and costs a copy [conc.sync/ST3a]")
            }

            StagedNotCloneable { name, payload, span } => {
                Diagnostic::error(format!("`staged()` needs a payload it can copy, and `{}` can't be cloned", payload))
                    .with_code("E1033")
                    .with_primary(*span, format!("this would work on a copy of `{}`'s payload", name))
                    .with_help(format!("use `with {}.write() as …`, which edits the payload where it sits", name))
                    .with_fix(format!("with {}.write() as …", name))
                    .with_why("staged access edits a clone taken when the block starts and moves it in when the block exits, so a panic leaves the original untouched. A value holding a rack, a file or a resource has no clone: the copy would share it, and the commit would free it under the copy [conc.sync/ST1]")
            }

            BareSharedWith { name, binding, span } => {
                Diagnostic::error(format!("`with {} as {}` doesn't say which lock", name, binding))
                    .with_code("E0839")
                    .with_primary(*span, "a `Shared` is read by many or written by one — this could be either")
                    .with_help("name the lock: `.read()` for concurrent readers, `.write()` for exclusive access")
                    .with_fix(format!("with {}.read() as {} {{ … }}", name, binding))
                    .with_why("the two locks behave differently — a read binding permits other readers and never writes back, a write binding blocks them and does — so which one you get is written rather than inferred [conc.sync/R4]")
            }

            NoAllocViolation { reason, function_name, span } => {
                Diagnostic::error(format!("heap allocation in @no_alloc function `{}`", function_name))
                    .with_code("E0324")
                    .with_primary(*span, reason.clone())
                    .with_help("use stack-allocated alternatives or pre-allocated buffers")
                    .with_fix("remove the allocation or move it outside the @no_alloc function")
                    .with_why("@no_alloc functions run in real-time contexts where heap allocation causes unpredictable latency")
            }

            GuardElseMustDiverge { span } => {
                Diagnostic::error("a guard's `else` has to leave")
                    .with_code("E0304")
                    .with_primary(*span, "this block can reach its end")
                    .with_fix("end it with `return`, `break`, `continue` or a panic")
                    .with_why("the pattern's names are used after the `let`, and on the `else` path they were never bound")
            }

            GuardNeverFails { binding, shape, else_span } => {
                use crate::checker::TwoBranch;
                let fix = match (binding, shape) {
                    (Some(n), TwoBranch::Optional) => format!("to leave when it's `none`: `let {n} = … ?? return`"),
                    (Some(n), TwoBranch::Result) => format!("to leave on an error: `let {n} = … catch _ => return`"),
                    _ => "drop the `else`".to_string(),
                };
                Diagnostic::error("this `let` always matches, so its `else` never runs")
                    .with_code("E0225")
                    .with_primary(*else_span, "never runs")
                    .with_fix(fix)
                    .with_why("a lowercase name binds whatever the value is, and so does a pattern that covers every value [ctrl.flow/CF14]")
            }

            GuardPicksBranch { ty, binding, optional, picks_value, span } => {
                let n = binding.as_deref().unwrap_or("v");
                let (message, fix) = match (optional, picks_value) {
                    (true, true) => ("a guard doesn't test an optional", format!("`let {n} = … ?? return`")),
                    (false, true) => (
                        "a guard doesn't test which branch a result holds",
                        format!("`let {n} = … catch _ => return`, or `catch e =>` to use the error"),
                    ),
                    (true, false) => ("a guard doesn't test an optional", "test it in an `if`: `if x is none { … }`".to_string()),
                    (false, false) => (
                        "a guard doesn't test which branch a result holds",
                        format!("test it where it's handled: `if r is {ty} as {n} {{ … }}`, or a `match`"),
                    ),
                };
                Diagnostic::error(message)
                    .with_code("E0226")
                    .with_primary(*span, format!("a test for the `{ty}` branch"))
                    .with_fix(fix)
                    .with_why("`??` and `catch` handle the other branch on the same line, with the exit written out and the value bound [ctrl.flow/CF14]")
            }

            LetPatternCanFail { missing, span } => {
                Diagnostic::error("this `let` pattern can fail to match")
                    .with_code("E0987")
                    .with_primary(*span, format!("the value may be {}", missing.join(" or ")))
                    .with_fix("end the line with `else { return }` (or `break`, `continue`, a panic)")
                    .with_why("without an `else` there is nothing to run when the value is something else")
            }

            UnexpectedAnnotation { annotation, param_name, param_index: _, span } => {
                Diagnostic::error(format!("unexpected `{}` annotation for parameter `{}`", annotation, param_name))
                    .with_code("E0306")
                    .with_primary(*span, format!("remove this annotation"))
                    .with_help(format!("remove `{}` annotation — parameter does not expect it", annotation))
                    .with_fix("remove the annotation")
                    .with_why("annotations must match parameter declarations")
            }

            MissingDeletingMarker { callee, arg, param_name, call, span } => {
                Diagnostic::error(format!(
                    "`{}` can delete from `{}` — say `deleting`, not `mutate`",
                    callee, arg
                ))
                    .with_code("E0330")
                    .with_primary(*span, format!("passed to the `deleting {}` parameter", param_name))
                    .with_fix(call.clone())
                    .with_why("PM5: the marker follows the signature. A `deleting` parameter is a `mutate` parameter that may also delete nodes the caller never named, and those are different contracts — writing `mutate` for both would print them the same. Your links into that rack are revoked at this call, which is worth seeing here rather than discovering at the next read [mem.parameters/PM4, PM5, analysis.fourth-option]")
            }

            MissingMutateMarker { callee, arg, param_name, call, span } => {
                Diagnostic::error(format!(
                    "`{}` mutates `{}` — mark it at the call site",
                    callee, arg
                ))
                    .with_code("E0373")
                    .with_primary(*span, format!("passed to the `mutate {}` parameter", param_name))
                    .with_fix(call.clone())
                    .with_why("the compiler backstops a misread *move* — using a value after it's moved is an error — but nothing backstops a misread mutation: both readings are legal code, so the one that can't be caught gets written down. The marker follows the signature, not the argument's size, so a Copy argument writes it too. A method receiver is exempt — `player.take_damage(10)` operates on the receiver by construction [mem.parameters/PM4, PM5]")
            }

            WithNeedsElementOrBox { place, ty, binding, span } => {
                Diagnostic::error(format!(
                    "`with` needs an element or a `Shared`, and `{}` is a `{}`",
                    place, ty
                ))
                .with_code("E0874")
                .with_primary(*span, "no element to scope and no lock to hold")
                .with_fix(format!(
                    "name the element — `with {}[…] as {}` — or write through it \
                     where it lives: `{}.method(…)`",
                    place, binding, place
                ))
                .with_why(
                    "a `with` block scopes access to one element of a collection, \
                     reached by key, or to a box's payload. It re-resolves the key \
                     after a structural change and holds the lock for the block; a \
                     plain place has neither, so the block does nothing the access \
                     itself doesn't already do. The interpreter said so at run time \
                     and native compiled it [mem.borrowing/W1-W7, conc.sync/R4]"
                        .to_string(),
                )
            }

            WithOverCall { call, receiver_ty, result_ty, binding, span } => {
                Diagnostic::error(format!(
                    "`with` can't scope `{}` — it's a call on a `{}`, not a `Shared` lock",
                    call, receiver_ty
                ))
                .with_code("E0926")
                .with_primary(
                    *span,
                    format!(
                        "returns a `{}` by value, so `{}` is a copy and nothing writes it back",
                        result_ty, binding
                    ),
                )
                .with_fix(format!("let {} = {}", binding, call))
                .with_why(format!(
                    "a `with` block holds one place open across several statements \
                     and writes the binding back when the block ends: an element \
                     reached by key (`with items[i] as e`) or the payload behind a \
                     `Shared` lock (`with shared.write() as v`). A `{}` is neither — \
                     a user type can't take part in `with` yet (analysis.library-protocols \
                     proposes an `Access` conformance for that) — so `{}` is an ordinary \
                     call whose result the block would silently discard. Call it and \
                     bind the result; if the method should change the value where it \
                     lives, give it `mutate self` and call it directly \
                     [mem.borrowing/W1, W5]",
                    receiver_ty, call
                ))
            }

            KeepsLentItems { terminal, elem, lender, collection, cloneable, span } => {
                let args = if terminal == "to_vec" || terminal == "to_map" { "()" } else { "(…)" };
                let (label, why) = if *collection {
                    (
                        format!("every item still belongs to `{}`", lender),
                        format!(
                            "`{}` keeps the items it's handed, and these are `{}`'s, lent for the walk. It won't deep-clone a `{}` on your behalf: the allocation would be invisible [type.sequence/SEQ47]",
                            terminal, lender, elem
                        ),
                    )
                } else {
                    (
                        format!("`{}` lends each item for one call", lender),
                        format!(
                            "a sequence lends each item for one call, and once the walk moves on nothing holds it, so there is nothing left for `{}` to keep. Over a vector a picked item is the element where it sits; here nothing holds it. `{}` won't deep-clone a `{}` on your behalf: the allocation would be invisible [type.sequence/SEQ47, SEQ50]",
                            terminal, terminal, elem
                        ),
                    )
                };
                Diagnostic::error(format!("`{}` has nothing it may keep — `{}` is lent, not owned", terminal, elem))
                    .with_code("E0905")
                    .with_primary(*span, label)
                    .with_fix(if *cloneable {
                        format!(
                            "clone where you mean it, and a `map` makes values the chain owns: `.map(|x| x.clone()).{}{}`",
                            terminal, args
                        )
                    } else {
                        format!(
                            "`{}` has no `clone`, so take the items out of `{}` instead (`take_all`, `pop`), or keep indices into it",
                            elem, lender
                        )
                    })
                    .with_why(why)
            }

            ZipOfLentItems { elem, span } => {
                Diagnostic::error(format!("`zip` can't pair `{}` — both vectors only lend their elements", elem))
                    .with_code("E0924")
                    .with_primary(*span, "the pairs would need elements of their own")
                    .with_fix("pair by index and clone where you mean it: `for i in 0..a.len() { pairs.push((a[i].clone(), b[i])) }`")
                    .with_why(format!(
                        "`zip` borrows both vectors and builds pairs that own what they hold. A copy can give a pair its own Copy value, and a `{}` isn't one; `zip` won't deep-clone it on your behalf, because the allocation would be invisible [type.sequence/SEQ47]",
                        elem
                    ))
            }

            CCallbackCaptures { captured, span } => Diagnostic::error(format!(
                "a closure handed to C as a function pointer can't capture `{captured}`"
            ))
            .with_code("E0936")
            .with_primary(*span, format!("captures `{captured}`"))
            .with_help("pass the state through the C API's context pointer, or capture nothing and reach it another way")
            .with_why("C calls a function pointer with only its own arguments, so there's nowhere for a capture to come from [struct.c-interop/CB6]"),

            ClosureCrossesToC { ty, fix, field, span } => Diagnostic::error(format!(
                "a C function can't take or return `{ty}`, a Rask closure"
            ))
            .with_code("E1001")
            .with_primary(*span, match field {
                Some(field) => format!("its field `{field}` is a closure"),
                None => "a closure type in a C signature".to_string(),
            })
            .with_fix(format!("write `{fix}`: a C function pointer, which an `extern \"C\" func` or a closure that captures nothing fills"))
            .with_why("a Rask closure is a pointer to a block holding its code and its captures, which C would call as if it were code [struct.c-interop/TM2]"),

            OverAlignedCArgument { ty, align, callback, span } => Diagnostic::error(format!(
                "`{ty}` is aligned to {align} bytes, too much to pass to C by value"
            ))
            .with_code("E1040")
            .with_primary(*span, match callback {
                Some(cb) => format!("a parameter of the callback `{cb}`"),
                None => "passed by value".to_string(),
            })
            .with_fix(format!("pass a pointer, `*{ty}`, or return it instead: a result aligned past 16 bytes goes in memory the caller lends"))
            .with_why("C puts an argument aligned past 16 bytes on a stack that's only aligned to 16, and GCC and Clang disagree on where. Rask can't match both [struct.c-interop/TM9]"),

            OwningStoreThroughPointer { ty, span } => {
                Diagnostic::error(format!("a plain store through a pointer can't write a `{ty}`"))
                    .with_code("E1012")
                    .with_primary(*span, format!("`{ty}` holds something a store over it would lose"))
                    .with_fix("say which memory it is:\n    p.init(v)              // nothing lives there yet (malloc, a C buffer)\n    let old = p.replace(v) // a live value: it comes back and drops normally\nfor a field or element, point at it first: `let f = &p.items`, then `f.replace(v)`")
                    .with_why("`=` through a pointer writes the bytes and drops nothing, so the value it writes over would never be freed or consumed. A plain store is only for a type that holds nothing: numbers, pointers, and structs, enums, tuples and arrays made only of those [mem.unsafe/PT9]")
            }

            PointeeReadMoves { ty, span } => {
                Diagnostic::error(format!("`read()` through a pointer can't copy a `{ty}`"))
                    .with_code("E1028")
                    .with_primary(*span, format!("`{ty}` moves, and the one at the pointer would still own the same memory"))
                    .with_fix("take it out and leave another in its place:\n    let old = p.replace(v)\nor copy what it holds:\n    let copy = (unsafe *p).clone()\nor use it where it lies: `unsafe p.len()`, `unsafe p.name`")
                    .with_why("`read()` copies the bytes and leaves the value where it is. For a type that moves, those bytes name a block only one owner may free, so the copy and the original would free it twice. Only a type that copies can be read out this way [mem.unsafe]")
            }

            RepeatNotCopy { ty, cause, span } => {
                use crate::MoveCause;
                let because = match cause {
                    MoveCause::Resource { .. } => format!("`{ty}` is a resource"),
                    MoveCause::HeapBox => format!("`{ty}` is a Heap box"),
                    MoveCause::NotDeclaredCopies { type_name, fits: Some(size) } => format!(
                        "`{type_name}` has no `@copies`; declaring it would make it plain data ({size} bytes, every field copies)"
                    ),
                    cause => match cause.note_and_help("x") {
                        Some((note, _)) => note,
                        None => format!("`{ty}` moves rather than copies"),
                    },
                };
                Diagnostic::error(format!("`[x; n]` repeats a `{ty}`, which isn't plain data"))
                    .with_code("E0979")
                    .with_primary(*span, because)
                    .with_help("build each element on its own: push them into a `Vec` in a loop")
                    .with_why("every slot of `[x; n]` gets a copy of the same `x`, so `x` must be plain data: a type that copies, or a tuple, array or optional of one, and a `@copies` type at any size. A value that owns something would end up with n owners [mem.value/VS11, VS5d]")
            }

            CopiesTooBig { type_name, size, field, generic, attr_span, span } => {
                let label = match (field.is_some(), generic) {
                    (true, false) => format!("with this field {type_name} is {size} bytes (limit is 16)"),
                    (true, true) => format!(
                        "with this field {type_name}'s fixed fields alone are {size} bytes (limit is 16)"
                    ),
                    (false, _) => format!("{type_name} is {size} bytes (limit is 16)"),
                };
                Diagnostic::error(format!("`@copies` type `{type_name}` is over the 16-byte cap"))
                    .with_code("E0374")
                    .with_primary(*span, label)
                    .with_secondary(*attr_span, "declared to copy here")
                    .with_why("a copy is hidden work, so only a type of 16 bytes or less may copy. The cap is fixed; `@copies` can't raise it [mem.value/CP3, VS6]")
                    .with_fix(format!(
                        "shrink the type, or remove @copies and let {type_name} move. Call sites that relied on copying will then ask for `.clone()`"
                    ))
            }

            CopiesFieldMoves { type_name, field_ty, cause, attr_span, span } => {
                let because = match cause {
                    crate::MoveCause::OwnsHeapMemory { .. } => format!("`{field_ty}` owns heap memory"),
                    crate::MoveCause::NotDeclaredCopies { type_name: inner, .. } => {
                        format!("`{inner}` has no `@copies`")
                    }
                    crate::MoveCause::Resource { .. } => format!("`{field_ty}` is a resource"),
                    crate::MoveCause::HeapBox => format!("`{field_ty}` is a Heap box"),
                    cause => match cause.note_and_help("x") {
                        Some((note, _)) => note,
                        None => format!("`{field_ty}` moves"),
                    },
                };
                Diagnostic::error(format!("`@copies` type `{type_name}` has a field that moves"))
                    .with_code("E0375")
                    .with_primary(*span, because)
                    .with_secondary(*attr_span, "declared to copy here")
                    .with_why("a `@copies` type holds plain data only: types that copy, or tuples, arrays and optionals of them. Copying a value that owns something would give it two owners [mem.value/CP2, VS5d]")
                    .with_fix("remove @copies, or take the field out.")
            }

            CopiesResource { type_name, span } => Diagnostic::error(format!(
                "`@copies` type `{type_name}` is also a `@resource`"
            ))
            .with_code("E0351")
            .with_primary(*span, "a resource can't copy")
            .with_why("a `@resource` value is consumed exactly once, so a second copy would be a second close [mem.value/CP6, mem.linear/L1]")
            .with_fix("remove @copies"),

            OverlappingArgumentBorrow { callee, written, other, span } => {
                let same = written == other;
                let headline = if same {
                    format!("`{}` gets `{}` twice, and writes through one of them", callee, written)
                } else {
                    format!(
                        "`{}` gets `{}` while `{}` is borrowed for writing",
                        callee, other, written
                    )
                };
                let label = if same {
                    format!("both arguments are `{}`", written)
                } else {
                    format!("`{}` and `{}` are the same storage", written, other)
                };
                Diagnostic::error(headline)
                .with_code("E0870")
                .with_primary(*span, label)
                .with_fix(format!(
                    "pass the fields the callee actually needs — `{}` alongside \
                     another field of the same value is fine, the whole value isn't",
                    written
                ))
                .with_why(
                    "borrows are tracked per field, so two arguments naming different \
                     fields of one value never conflict. These two do: one path \
                     contains the other, so the callee holds a write and a second \
                     reference to the same memory at once and has no way to tell \
                     [mem.borrowing/F3]"
                        .to_string(),
                )
            }

            TryOnNonResult { found, op, span } => {
                Diagnostic::error(format!("`{}` on `{}`, which has no absent or error branch", op, found))
                    .with_code("E0369")
                    .with_primary(*span, format!("a `{}` is always there", found))
                    .with_help(format!("`{}` works on a `T?` or a `T or E`; a plain value needs none of it", op))
            }

            ReflectItemNotUnrolled { info, method, span } => {
                let iterable = if *info == "ParamInfo" { "reflect.params<F>()" } else { "reflect.fields<T>()" };
                Diagnostic::error(format!(
                    "`{method}` on a `{info}` only answers inside a `comptime for` over it"
                ))
                    .with_code("E0966")
                    .with_primary(*span, "this isn't a `comptime for` binding")
                    .with_fix(format!(
                        "loop with `comptime for x in {iterable}` and ask `x.{method}<…>()` on the binding"
                    ))
                    .with_why(
                        "the answer is worked out while the compiler unrolls the loop, one \
                         copy of the body per item; a value kept past that has no answer \
                         left in it [std.reflect/R1]",
                    )
            }

            ComptimeIfReadsRuntime { name, span } => {
                Diagnostic::error(format!(
                    "a `comptime if` can't read `{name}`: its value is only known at run time"
                ))
                    .with_code("E0999")
                    .with_primary(*span, format!("`{name}` is a run-time value"))
                    .with_fix(format!(
                        "test `{name}` with a plain `if`, or decide on the loop item, a module \
                         const or a `reflect` answer"
                    ))
                    .with_why(
                        "inside a `comptime for` each `comptime if` is settled while the loop \
                         unrolls, one copy per item, before the program runs [ctrl.comptime/CT56]",
                    )
            }

            DynamicFieldNameNotComptime { span } => {
                Diagnostic::error("the field name in `value.(…)` isn\'t known at compile time")
                    .with_code("E0385")
                    .with_primary(*span, "this isn\'t a name the compiler can read")
                    .with_fix(
                        "write the name: `value.(\"field\")`, a `comptime { … }` block, \
                         a `let` bound to either, or a `comptime for` binding\'s `.name`",
                    )
                    .with_why(
                        "`value.(expr)` is rewritten to a direct field access while \
                         compiling, so there has to be a name to rewrite it to. A string \
                         that only exists once the program runs has nothing behind it \
                         [ctrl.comptime/CT53]",
                    )
            }

            AtomicPayload { ty, reason, span } => {
                Diagnostic::error(format!("`Atomic<{}>` — {}", ty, reason))
                    .with_code("E0384")
                    .with_primary(*span, "payload doesn't fit an atomic")
                    .with_why(
                        "an atomic is one machine word the hardware reads and writes in a \
                         single instruction; anything wider needs a lock [mem.atomics/GA2]",
                    )
                    .with_fix(
                        "use `Shared<T, Mutex>` for a payload this size, or pack the fields \
                         into one word yourself",
                    )
            }

            AtomicOrderDoesNotFit { reads, method, order, span } => {
                let (does, missing, fits) = if *reads {
                    ("only reads", "release", "Acquire")
                } else {
                    ("only writes", "acquire", "Release")
                };
                Diagnostic::error(format!("a `{method}` can't be `{order}`"))
                    .with_code("E0933")
                    .with_primary(*span, format!("a {method} {does}, so this order has no {missing} half to apply"))
                    .with_why(format!(
                        "an order says which neighbouring reads and writes may not move past this one; \
                         a {method} has nothing on the {missing} side to order [mem.atomics/AT6]"
                    ))
                    .with_fix(format!(
                        "`order: MemoryOrder.{fits}` if you meant to synchronize, or leave the order out \
                         for the sequentially consistent default"
                    ))
            }
            AtomicFetchOnPayload { ty, method, bitwise: false, span } => {
                Diagnostic::error(format!(
                    "`{}` needs a payload it can add, and `{}` isn't one", method, ty
                ))
                .with_code("E0402")
                .with_primary(*span, "no arithmetic on this payload")
                .with_why(
                    "`fetch_add` and its siblings are one instruction that reads, adds and \
                     writes back — the hardware does the adding, so the payload has to be a \
                     number it can add [mem.atomics/GA3]",
                )
                .with_fix(format!(
                    "read it, work out the new value, and put it back with \
                     `compare_exchange` — or hold the `{}` in a `Shared<T, Mutex>` instead",
                    ty
                ))
            }
            AtomicFetchOnPayload { ty, method, bitwise: true, span } => {
                Diagnostic::error(format!(
                    "`{}` needs an integer or bool payload, and `{}` isn't one", method, ty
                ))
                .with_code("E0402")
                .with_primary(*span, "no bitwise operation on this payload")
                .with_why(
                    "`fetch_and`, `fetch_or`, `fetch_xor` and `fetch_nand` combine the payload's \
                     bits as one integer; on a struct, float or char that makes bit patterns that \
                     aren't a value of the type, like a bool byte of 0xFE [mem.atomics/GA3]",
                )
                .with_fix(format!(
                    "read it, work out the new value, and put it back with \
                     `compare_exchange` — or hold the `{}` in a `Shared<T, Mutex>` instead",
                    ty
                ))
            }

            LoopItemMismatch { yields, used_as, span } => Diagnostic::error(format!(
                "this loop yields `{yields}`, but the body uses its item as `{used_as}`"
            ))
            .with_code("E0986")
            .with_primary(*span, format!("its items are `{yields}`"))
            .with_why(
                "a loop's item is the element type of what it walks. This source's \
                 element type settled only after the body was checked, so the \
                 conflict is reported here rather than where the item was used",
            )
            .with_fix(format!(
                "change the use in the body that expects `{used_as}`, or walk a source that yields `{used_as}`"
            )),

            NotIterable { found, shape, span } => {
                let ty = found.to_string();
                let mut diag = Diagnostic::error(format!("`{}` can't be iterated", ty))
                    .with_code("E0827")
                    .with_primary(*span, "`for` needs a collection here")
                    .with_why(
                        "`for` walks a Vec, Map, Rack, array, slice, range or sequence. \
                         A single value has no elements to visit \
                         [ctrl.control-flow]",
                    );
                // Each of these is a specific slip with a specific answer, and
                // naming the answer beats restating the rule.
                let is_number = matches!(
                    ty.as_str(),
                    "i8" | "i16" | "i32" | "i64" | "i128"
                        | "u8" | "u16" | "u32" | "u64" | "u128"
                );
                let heap_fix = match shape {
                    crate::checker::NotIterableShape::Heap { source: Some(source) } => {
                        Some(format!("walk what the box holds: `for x in *{}`", source))
                    }
                    crate::checker::NotIterableShape::Heap { source: None } => {
                        Some("walk what the box holds: put `*` in front of the box".to_string())
                    }
                    _ => None,
                };
                // A type parameter is one value of an unknown type; a body
                // that walks it wants the collection's type.
                let param_fix = match shape {
                    crate::checker::NotIterableShape::TypeParam { source } => {
                        let name = source.as_deref().unwrap_or("items");
                        Some(format!(
                            "take the collection, not one value: `{name}: Vec<{ty}>`, or `{name}: Sequence<{ty}>` for any walkable source"
                        ))
                    }
                    _ => None,
                };
                diag = match ty.as_str() {
                    // A string is a sequence, just not of itself.
                    "string" => diag.with_fix("ask for the elements: `for c in s.chars()`"),
                    // A count in the iterator position wants the range it counts.
                    _ if is_number => diag.with_fix("count with a range: `for i in 0..n`"),
                    // A box isn't walked through; its payload is.
                    _ if heap_fix.is_some() => diag.with_fix(heap_fix.unwrap_or_default()),
                    _ if param_fix.is_some() => diag.with_fix(param_fix.unwrap_or_default()),
                    // A channel end has no elements to walk: you ask it for
                    // the next value, and it tells you when the channel closed.
                    _ if *shape == crate::checker::NotIterableShape::ChannelEnd => diag.with_fix(
                        "receive in a loop and stop on the error branch: `loop { let r = rx.receive(); if r? as v { use(v) } else { break } }`",
                    ),
                    _ => diag.with_fix(format!(
                        "iterate a collection — a `Vec<{}>`, or a field of `{}` that holds one",
                        ty, ty
                    )),
                };
                diag
            }

            UnsafeRequired { operation, span } => {
                Diagnostic::error(format!("{} requires an `unsafe` block", operation))
                    .with_code("E0386")
                    .with_primary(*span, "unsafe operation outside unsafe block")
            }

            DerefOptionalPointer { found, span } => {
                Diagnostic::error(format!("`*` on a `{}`, which may be absent", found))
                    .with_code("E0859")
                    .with_primary(*span, "this pointer may be null")
                    .with_fix("unwrap it first: `let q = p ?? return …` or `if p? as q { … *q … }`")
                    .with_why("a `*T?` is the pointer or `none`, and `none` is the null address. Reading through it would read address 0, so the absent case is handled before the pointer is used [mem.unsafe/PT6]")
            }

            UnsafeWithoutContract { interface, span } => {
                let (headline, primary) = match interface {
                    Some(name) => (
                        format!("`{}` isn't an unsafe interface, so `unsafe` on this conformance promises nothing", name),
                        format!("nothing relies on a promise about `{}`", name),
                    ),
                    None => (
                        "`unsafe` on an `extend` promises nothing".to_string(),
                        "an `extend` adds methods; it can't make a promise".to_string(),
                    ),
                };
                Diagnostic::error(headline)
                    .with_code("E0932")
                    .with_primary(*span, primary)
                    .with_fix("remove `unsafe` here, and mark the methods that need it `unsafe func` instead")
                    .with_why("`unsafe` on a conformance is where an author signs for a contract other unsafe code relies on. On an ordinary interface nothing does, and a reader would look for a promise that isn't there [mem.unsafe/UT3]")
            }

            LayoutAttribute { problem, span } => {
                Diagnostic::error(problem.clone())
                    .with_code("E0923")
                    .with_primary(*span, "layout attribute")
                    .with_help("`@packed` removes a struct's padding; `@align(N)` raises its alignment to N, a power of two up to 2^29")
            }

            TransmuteSizeMismatch { from, to, from_size, to_size, span } => {
                let bytes = |n: u32| if n == 1 { "1 byte".to_string() } else { format!("{n} bytes") };
                Diagnostic::error(format!(
                    "`transmute` from `{from}` ({}) to `{to}` ({}): the sizes differ",
                    bytes(*from_size),
                    bytes(*to_size),
                ))
                .with_code("E0921")
                .with_primary(*span, format!("{} in, {} out", bytes(*from_size), bytes(*to_size)))
                .with_help("transmute reinterprets the same bytes, so both types must be the same size; to change a number's width, convert it instead (`x as u64` widens, `x.wrap<u32>()` narrows)")
            }

            TransmuteNeedsTarget { from, span } => {
                Diagnostic::error(format!("`transmute` of a `{}` has no type to reinterpret it as", from))
                    .with_code("E0922")
                    .with_primary(*span, "target type unknown")
                    .with_help("say the target where the value lands: `let bits: u64 = unsafe { transmute(x) }`")
                    .with_why("transmute keeps the bits and changes the type, so the type has to be one you wrote — inference falling back to a default would pick it for you")
            }

            InterfaceObjectSelfMethod { interface_name, method, returns, operator, span } => {
                let d = Diagnostic::error(if *operator {
                    format!("two `any {}` values can't be compared with an operator", interface_name)
                } else {
                    format!("`{}` can't be called through `any {}`", method, interface_name)
                })
                .with_code("E0332");
                if *returns && method == "clone" {
                    // TR11: a box clones through an interface clone that
                    // returns the box itself.
                    d.with_primary(*span, "returns `Self`, which `any` has erased")
                        .with_why("the box has forgotten its concrete type, so there is no type to give the copy")
                        .with_fix(format!("declare it in `{}` as `func clone(self) -> any {}`, so the copy comes back boxed", interface_name, interface_name))
                } else if *returns {
                    d.with_primary(*span, "returns `Self`, which `any` has erased")
                        .with_why("the box has forgotten its concrete type, so there is no type to give the result")
                        .with_fix(format!("call `{}` on the concrete value before boxing it, or take a generic `T: {}` instead of `any {}`", method, interface_name, interface_name))
                } else {
                    d.with_primary(*span, "takes a `Self`, which `any` has erased")
                        .with_why("the two sides could hold different types, and nothing can check the argument is the same type as the boxed value")
                        .with_fix(if *operator {
                            format!("compare the concrete values before boxing them, or take a generic `T: {}` for both sides", interface_name)
                        } else {
                            format!("call `{}` on the concrete values, or take a generic `T: {}` instead of `any {}`", method, interface_name, interface_name)
                        })
                }
            }

            MethodlessBox { interface, span } => Diagnostic::error(format!("`any {}` has no method a box can call", interface))
                .with_code("E1004")
                .with_primary(*span, format!("every method of `{}` takes or returns `Self`, or is generic", interface))
                .with_why("a box has erased its concrete type, so a method that names `Self` has nothing to name, and a generic one has no single body to put in the vtable. A box with no callable method can only be moved and dropped [type.interfaces/TR2]")
                .with_fix(format!("take a generic `T: {}` instead, or box as an interface with a method that doesn't name `Self`", interface)),

            NoEquality { ty, part, span } => {
                let boxed = matches!(part, crate::Type::InterfaceObject { .. });
                let d = Diagnostic::error(format!("`{}` can't be compared with `==`", ty))
                    .with_code("E1003")
                    .with_primary(*span, format!("`{}` has no `eq`", part));
                if boxed {
                    d.with_why("a tuple or optional compares part by part, and an `any` box can't run `eq`: the other box could hold a different type")
                        .with_fix("compare the concrete values before boxing them, or give the interface a method that returns a comparable key and compare those")
                } else {
                    d.with_why("a tuple or optional compares part by part, through each part's own `eq`")
                        .with_fix(format!("implement `Equal` for `{}`, or compare the parts that have one", part))
                }
            }

            ErrorInterfaceMember { member, span } => {
                Diagnostic::error(format!(
                    "`Error` is an interface, not an enum — `{}` is not one of its variants",
                    member
                ))
                .with_code("E0863")
                .with_primary(*span, "no such variant")
                .with_fix(format!(
                    "declare the error you mean — `enum MyError {{ {} }}` — and return `MyError.{}`",
                    member, member
                ))
                .with_why("`Error` is the interface every error type implements, and `any Error` is the erased form holding one. Neither has variants of its own — the variants belong to the concrete error enum")
            }

            ExpectTextMisuse { why, span } => {
                use crate::checker::ExpectTextMisuse as M;
                let (label, fix, why_text) = match why {
                    M::NotLiteral => (
                        "not a plain literal",
                        "write the text as a literal with no `{…}` holes (`r#\"…\"#` holds braces and quotes), or leave the argument out and run `rask test --update` to have it written",
                        "`rask test --update` writes the actual text into this argument, so it has to be a literal the runner can replace (std.testing/T24)",
                    ),
                    M::AsValue => (
                        "named here without a call",
                        "call it where the check happens: `expect_text(text, \"…\")`",
                        "each call is a place in the source the test runner rewrites, so it can't be passed around (std.testing/T24)",
                    ),
                    M::OutsideTest => (
                        "not in a test block's body",
                        "move the call into the `test` block, and have the helper return the text it would check",
                        "the runner writes one literal per call and reports calls by test, so a call belongs to one runtime test (std.testing/T25)",
                    ),
                    M::InLoop => (
                        "inside a loop",
                        "collect the texts in the loop and check them once after it, joined with `\"\\n\"`",
                        "one call's literal holds one text, and a loop would run the call with several (std.testing/T25)",
                    ),
                    M::InClosure => (
                        "inside a closure or task",
                        "return the text from the closure and check it in the test body",
                        "one call's literal holds one text, and a closure or task can run any number of times (std.testing/T25)",
                    ),
                };
                Diagnostic::error(why.message())
                    .with_code("E1026")
                    .with_primary(*span, label)
                    .with_fix(fix)
                    .with_why(why_text)
            }

            InterfaceCalled { name, span } => {
                let fix = if name == "Error" {
                    "declare the error you mean and return that: `enum TooBig { Over(i32) }`, then `return TooBig.Over(n)`".to_string()
                } else {
                    format!("build a type that implements `{name}` and use that: `Thing implements {name} {{ … }}`, then `Thing(…)`")
                };
                Diagnostic::error(format!("`{name}` is an interface, so it can't be built"))
                    .with_code("E0867")
                    .with_primary(*span, "an interface isn't a constructor")
                    .with_fix(fix)
                    .with_why("an interface lists methods a type has; it has no fields and no constructor of its own. A value of an interface type is always a value of some type that implements it")
            }

            InterfaceObjectGenericMethod { interface_name, method, span } => {
                Diagnostic::error(format!("generic method `{}` — cannot be called through `any {}`", method, interface_name))
                    .with_code("E0852")
                    .with_primary(*span, "generic method")
                    .with_help("generic methods can't be dispatched dynamically: each instantiation needs its own code, but an interface object erases the concrete type. Call it on the concrete type instead (TR3)")
            }

            // Encode/Decode are shape markers, not method sets — you can't write
            // them out, so "add the required methods" is the wrong advice. A type
            // qualifies when every field does (std.encoding/E12–E17); the fix is
            // to change the field, which means naming it.
            ExcludedFieldNeedsDefault { ty, field, span } => {
                Diagnostic::error(format!("`{}` cannot be decoded", ty))
                    .with_code("E0377")
                    .with_primary(*span, format!(
                        "field `{}` is left out of the wire form and has nothing to fill it",
                        field
                    ))
                    .with_fix(format!(
                        "if `{field}` is an invariant the type protects, write the type's `decode`: it reads what the input holds and builds the value itself, so no field has to come off the wire:\n\n  \
                         {ty} implements Decode {{\n      \
                         func decode(raw: u16) -> {ty} or MyError {{ … }}\n  \
                         }}\n\n\
                         otherwise give `{field}` a declared default (`{field}: T = value`), or an `@default(expr)` \
                         override if the default should only apply to decoding"
                    ))
                    .with_why("a decode has to build the whole struct, and a `private` or `@no_serialize` field never appears in the input, so its value comes from its default, from the type's own `decode`, or from nowhere. Encoding is unaffected: it never needs a value for a field it omits [std.encoding/E13a, E12b, type.structs/FD1, FD6]")
            }

            // E12b: the block has a `decode` or `encode`, but not one a codec can call.
            BadCustomWire { ty, hook, problem, span } => {
                use crate::checker::{WireHook, WireHookProblem as P};
                let method = hook.method();
                let (label, fix) = match problem {
                    P::TakesSelf => (
                        "`decode` is written with `self`".to_string(),
                        format!("drop `self`: a decode builds a `{ty}`, so there isn't one yet\n\n  func decode(raw: u16) -> {ty} or MyError {{ … }}"),
                    ),
                    P::NeedsSelf => (
                        "`encode` has no `self`".to_string(),
                        format!("an encode writes out the value it is called on:\n\n  func encode(self) -> u16 {{ … }}"),
                    ),
                    P::ParamCount(n) => match hook {
                        WireHook::Decode => (
                            format!("`decode` takes {n} parameters, it needs one"),
                            "take the one value the input holds and nothing else. If the input has several parts, make that value a struct of them\n\n  func decode(raw: Wire) -> Self or MyError { … }".to_string(),
                        ),
                        WireHook::Encode => (
                            format!("`encode` takes {n} {} besides `self`, it needs none", if *n == 1 { "parameter" } else { "parameters" }),
                            "an encode is `self` and nothing else. What it returns is what gets written\n\n  func encode(self) -> Wire { … }".to_string(),
                        ),
                    },
                    P::NotPlain { wire } => match hook {
                        WireHook::Decode => (
                            "the parameter is `mutate` or `take`".to_string(),
                            format!("write the parameter plain, `func decode(raw: {}) -> …`. The decoder built the value, so it is the one that releases it after `decode` answers", wire.as_deref().unwrap_or("Wire")),
                        ),
                        WireHook::Encode => (
                            "`self` is `mutate` or `take`".to_string(),
                            format!("write it plain, `func encode(self) -> …`. An encoder writes a value out and leaves it as it was"),
                        ),
                    },
                    P::Returns { found } => match hook {
                        WireHook::Decode => (
                            format!("`decode` returns `{found}`, it needs to return `{ty} or SomeError`"),
                            format!("return the value or the reason it was rejected\n\n  func decode(raw: u16) -> {ty} or MyError {{ … }}"),
                        ),
                        WireHook::Encode => (
                            format!("`encode` returns `{found}`, it needs to return what is written in its place"),
                            "return the value that stands for this one on the wire. Writing a value out can't fail, so it isn't a `T or E`\n\n  func encode(self) -> u16 { … }".to_string(),
                        ),
                    },
                    P::WireNotCodable { wire } => match hook {
                        WireHook::Decode => (
                            format!("`{wire}` can't be decoded, so nothing can read it from the input"),
                            format!("the parameter is what the input is read as first, so it has to be `Decode` itself: a number, a `string`, a struct of those, a `Vec` or `Map` of them, or another type with its own `decode`. `{wire}` isn't"),
                        ),
                        WireHook::Encode => (
                            format!("`{wire}` can't be encoded, so nothing can write it"),
                            format!("what `encode` returns is written the normal way, so it has to be `Encode` itself: a number, a `string`, a struct of those, a `Vec` or `Map` of them, or another type with its own `encode`. `{wire}` isn't"),
                        ),
                    },
                    P::ChainsBack => (
                        format!("`{ty}` goes through itself, or through a type that goes through `{ty}`"),
                        format!("the wire type has to be something that ends in a number, a `string` or a struct of those without coming back through `{ty}`"),
                    ),
                    P::GenericType => (
                        format!("`{ty}` is generic"),
                        format!("a custom `{method}` belongs to one concrete type. Write it for a type with no parameters; a generic container can hold that type"),
                    ),
                };
                let why = match hook {
                    WireHook::Decode => "the decoders (json, csv, a claim's inputs) call `decode` wherever the type appears: they read the input as the parameter's type, pass that value in, and turn a rejection into a decode error with its message and where it happened. That only works for `func decode(wire: W) -> Self or E` with `W` decodable and `E` an error [std.encoding/E12b]",
                    WireHook::Encode => "the encoders (json, csv) call `encode` wherever the type appears and write what it returns in the type's place, the normal way. That only works for `func encode(self) -> W` with `W` encodable [std.encoding/E12b]",
                };
                Diagnostic::error(format!("`{}`'s `{}` can't be used by {}", ty, method, if *hook == WireHook::Decode { "a decoder" } else { "an encoder" }))
                    .with_code("E0425")
                    .with_primary(*span, label)
                    .with_fix(fix)
                    .with_why(why)
            }

            // E12e: `Port` reads itself through `decode` and has no `encode` to write it.
            EncodeSkipsDecode { ty, owner, through, wire, span } => {
                let via = if *through {
                    format!(" (`{}` holds a `{}`)", ty, owner)
                } else {
                    String::new()
                };
                Diagnostic::error(format!("`{}` cannot be encoded: `{}` is read as a `{}` and would be written as its fields{}", ty, owner, wire, via))
                    .with_code("E0426")
                    .with_primary(*span, format!(
                        "`{owner}.decode` reads a `{wire}`, and an encode would write `{owner}` as an object of its fields, which `decode` doesn't read back"
                    ))
                    .with_fix(format!(
                        "write the `encode` that is `decode` the other way round:\n\n  \
                         {owner} implements Encode {{\n      \
                         func encode(self) -> {wire} {{\n          \
                         return /* the {wire} that `decode` reads */\n      \
                         }}\n  \
                         }}\n\n\
                         or keep it from being written at all with `@no_encode`"
                    ))
                    .with_why(format!(
                        "a value that is written out and read back should come back the same. `{owner}` is read through its own `decode`, so a derived `Encode`, or an empty `Encode {{ }}` block, would write its fields, which `decode` can't read, and the first round trip fails at run time, in whoever reads the output [std.encoding/E12e]"
                    ))
            }

            NotSerializable { ty, interface_name, verb, field, field_ty, span } => {
                let label = match (field, field_ty) {
                    (Some(f), Some(fty)) => {
                        format!("field `{}` has type `{}`, which can't be {}", f, fty, verb)
                    }
                    (Some(f), None) => format!("field `{}` can't be {}", f, verb),
                    _ => format!("`{}` is, or holds, a type with no serialized form", ty),
                };
                // The list of what qualifies belongs in `fix`: the formatter
                // drops `help` whenever fix/why are set, and someone reading
                // this is exactly the person who needs the list.
                const SERIALIZABLE: &str = "bool, the integer and float types, string, `T?`, \
                    `Vec<T>`, `[T; N]`, `Map<string, T>`, or a struct or enum of those";
                let fix = match field {
                    Some(f) => format!("mark `{f}` with `@no_serialize`, or give it a serializable type — {SERIALIZABLE}"),
                    None => format!("use a serializable type — {SERIALIZABLE}"),
                };
                Diagnostic::error(format!("`{}` cannot be {}", ty, verb))
                    .with_code("E0388")
                    .with_primary(*span, label)
                    .with_fix(fix)
                    .with_why(format!("`{}` isn't implemented by hand — a type has it when its fields do, all the way down (std.encoding/E12)", interface_name))
            }

            InterfaceNotSatisfied { ty, interface_name, context, missing, namesake, undeclared, span } => {
                use crate::InterfaceBoundContext as Ctx;
                let title = match context {
                    Ctx::CopyBound => format!("`{}` isn't Copy", ty),
                    _ => format!("`{}` does not implement `{}`", ty, interface_name),
                };
                // G1: the type has every method, and only the declaration is
                // missing. "Missing methods" sent the author looking for a
                // method that was already there.
                if *undeclared == Some(true) {
                    return Diagnostic::error(title)
                        .with_code("E0333")
                        .with_primary(*span, format!(
                            "`{}` has the methods `{}` asks for, but never says it implements it",
                            ty, interface_name
                        ))
                        .with_fix(format!("declare it; the methods can stay where they are:\n    {} implements {} {{}}", ty, interface_name))
                        .with_why("a type has an interface only where it says so, because a method with the right name and shape can still mean something else [type.generics/G1]");
                }
                // Two interfaces share the name: the type implements the
                // stdlib's, and this program's own is a different one (#1329).
                if *namesake {
                    return Diagnostic::error(title)
                        .with_code("E0333")
                        .with_primary(*span, format!(
                            "`{}` implements the standard library's `{}`, not this program's",
                            ty, interface_name
                        ))
                        .with_fix(format!(
                            "declare the conformance to this one, or rename the program's interface so the two stop sharing a name:\n    {} implements {} {{ … }}",
                            ty, interface_name
                        ))
                        .with_why("an interface is the declaration, not its name: the program's `interface` shadows the stdlib's for the program's own code, and a conformance to one says nothing about the other [type.generics/G1]");
                }
                let d = Diagnostic::error(title)
                    .with_code("E0333")
                    .with_primary(*span, match (context, missing) {
                        (Ctx::CopyBound, _) => format!("this needs a value that copies, and `{}` moves", ty),
                        (Ctx::NumericBound, _) => format!("`{}` is not one of the types `{}` covers", ty, interface_name),
                        (Ctx::ParamLacksBound { .. }, _) => format!("`{}` is declared without a `{}` bound", ty, interface_name),
                        // Name it. An interface can require more than the one method
                        // its name suggests — `Hashable` needs `eq` too — and
                        // "missing methods" sent the author back through a block
                        // that was one method short.
                        (_, Some((m, _))) => format!("`{}` has no `{}`, which `{}` requires", ty, m, interface_name),
                        _ if *undeclared == Some(false) => format!(
                            "`{}` never says it implements `{}`, and doesn't have its methods either",
                            ty, interface_name
                        ),
                        _ => format!("`{}` is missing methods `{}` requires", ty, interface_name),
                    });
                match context {
                    // A numeric interface is a set of primitive types, not a list
                    // of methods — there is nothing to implement.
                    Ctx::NumericBound => d
                        .with_fix(format!(
                            "pass one of the types `{}` covers:\n    Integer  → i8 i16 i32 i64 i128 u8 u16 u32 u64 u128\n    Float    → f32 f64\n    Numeric  → either",
                            interface_name
                        ))
                        .with_why("the numeric interfaces are membership, not conformance: their contents are constants like MIN, MAX and BITS, and a type is a member because of what it is [type.primitives/NT1-NT3]"),
                    Ctx::TypeParamBound { declarable } => d
                        .with_fix(if *declarable {
                            format!(
                                "use a type that implements `{0}`, or declare the conformance:\n    {1} implements {0} {{ … }}",
                                interface_name, ty
                            )
                        } else {
                            format!("use a type that implements `{}`", interface_name)
                        })
                        .with_why("a type's bound on its parameter holds for every value of the type: each method in its `extend` blocks may rely on it, so no instance may break it [type.generics/GF6]"),
                    Ctx::ParamLacksBound { where_ok } => d
                        .with_fix(if *where_ok {
                            format!(
                                "add the bound where `{1}` is declared:\n    <{1}: {0}>    or    where {1}: {0}",
                                interface_name, ty
                            )
                        } else {
                            format!("add the bound where `{1}` is declared:\n    <{1}: {0}>", interface_name, ty)
                        })
                        .with_why("a type parameter is one unknown type, and the body is checked once for every type it may stand for: it has only the conformances its bounds give it [type.generics/G1]"),
                    Ctx::NewtypeInherits { newtype } => d
                        .with_fix(format!(
                            "write `{0}`'s methods for `{1}` in an `extend {1}` block, or drop `{0}` from its `implements` clause",
                            interface_name, newtype
                        ))
                        .with_why("an interface a newtype lists runs the wrapped value's methods unless the newtype writes its own, so the wrapped type has to have them [type.aliases/T11]"),
                    Ctx::GenericBound => d
                        .with_fix(format!(
                            "pass a type that implements `{0}`, or declare the conformance:\n    {1} implements {0} {{ … }}",
                            interface_name, ty
                        ))
                        .with_why("a type parameter's bound is a promise the body relies on, so it's checked against the type argument at the call [type.generics/G1]"),
                    // No block can be written for these, so the conformance
                    // half of the advice above would send the author nowhere.
                    Ctx::BuiltinTypeBound => {
                        let fix = if interface_name == "Comparable" {
                            format!(
                                "`{}` has no order of its own. Say which one you mean with a comparator: `sort_by(|a, b| …)`, `min_by`, `max_by`",
                                ty
                            )
                        } else {
                            format!("pass a type that implements `{}`", interface_name)
                        };
                        d.with_fix(fix)
                            .with_why("a primitive, a stdlib collection, an optional, a result or a tuple has the conformances the language gives it and no others — there is no block a program may declare one in [type.generics/XC1]. `T?` and `T or E` in particular have operators but no methods [std.api/SD4]")
                    }
                    Ctx::ConformanceHeader => d
                        .with_fix(match missing {
                            Some((m, sig)) => format!(
                                "add it to the block, or drop `{}` from its header:\n    {}",
                                interface_name,
                                if sig.is_empty() { format!("func {}(…) {{ … }}", m) } else { sig.clone() }
                            ),
                            None => format!(
                                "add the missing methods to the block, or drop `{}` from its header:\n    {} implements {} {{ … }}",
                                interface_name, ty, interface_name
                            ),
                        })
                        .with_why("the header is the claim and the block is the evidence — a conformance is only declared once the methods are there [type.generics/G1]"),
                    // The copy rule, not a method list: nothing to implement.
                    Ctx::CopyBound => d
                        .with_fix("pass a type that copies (numbers, `bool`, `char`, `string`, an enum without payloads, or a type declared `@copies`), or have the function `take` its argument instead of requiring `Copy`")
                        .with_why("a struct or an enum with payloads copies only when it is declared `@copies`, and a tuple or array never does; `T: Copy` is what lets a function keep a copy of a value it only borrowed [mem.value/VS5]"),
                    Ctx::Boxing => d
                        .with_fix(format!(
                            "implement the interface before boxing:\n    {} implements {} {{ … }}",
                            ty, interface_name
                        ))
                        .with_why("a value boxed as `any Interface` carries a vtable built from its own type's methods, so its type has to implement the interface [type.generics/G7]"),
                }
            }

            ConformanceSignatureMismatch { ty, interface_name, method, expected, found, span } => {
                Diagnostic::error(format!("`{}.{}` doesn't match what `{}` requires", ty, method, interface_name))
                    .with_code("E0888")
                    .with_primary(*span, format!("this is `{}`", found))
                    .with_fix(format!("the interface asks for `{}`", expected))
                    .with_why("the header is the claim and the block is the evidence — a signature that differs answers a different question than the one the interface asked [type.generics/G1]")
            }

            DebugSignatureMismatch { ty, found, span } => {
                Diagnostic::error(format!("`{}.debug` doesn't match what `Debug` requires", ty))
                    .with_code("E1009")
                    .with_primary(*span, format!("this is `{}`", found))
                    .with_fix("write it as `func debug(self) -> string`, or give the method another name")
                    .with_why("every type has `Debug`, and a type's own `debug` replaces the derived one, so `{x:debug}` calls it as `func debug(self) -> string` [stdlib.fmt/G1]")
            }

            CloneSignatureMismatch { ty, found, span } => {
                Diagnostic::error(format!("`{}.clone` isn't `func clone(self) -> {}`", ty, ty))
                    .with_code("E1013")
                    .with_primary(*span, format!("this is `{}`", found))
                    .with_fix(format!("write it as `func clone(self) -> {}`, or give the method another name", ty))
                    .with_why("`x.clone()` is a copy of `x`, and a holder's derived clone and a container's clone call each part's `clone` as `func clone(self) -> Self` [type.generics/CL2]")
            }

            OverlappingInterfaceConformance { ty, first, second, method, span } => {
                Diagnostic::error(format!(
                    "`{}` conforms to both `{}` and `{}`, and a call to `{}` can't tell them apart",
                    ty, first, second, method
                ))
                .with_code("E0889")
                .with_primary(*span, format!("this `{}` takes the same arguments as the other one", method))
                .with_fix(format!(
                    "rename `{method}` in the interface you own, or conform a nominal type of your own instead: `type … = {ty}`, then `… implements {second}`",
                    method = method, ty = ty, second = second
                ))
                .with_why("two conformances of one interface can each have a `{method}`, and a call picks one by its arguments (type.generics/GT7). These take the same arguments, so `x.{method}(…)` has nothing to pick by. This is about the name, not about who owns the type or the interface: there is no orphan rule [type.generics/MN3]".replace("{method}", method))
            }

            DuplicateMethod { method, first, meets_at: Some(at), span, .. } => {
                Diagnostic::error(format!("`{}` is defined twice for `{}`", method, at))
                    .with_code("E0898")
                    .with_primary(*span, format!("this block's `{}` fits `{}`", method, at))
                    .with_secondary(*first, "and so does this one")
                    .with_fix(format!("keep one `{method}` for `{at}`: delete one, or give one block a header `{at}` doesn't fit", method = method, at = at))
                    .with_why("blocks with different headers can each define a method only while no instance fits both; one that fits both has two bodies under one name, and a call took whichever block it found first [type.generics/MN2]")
            }

            DuplicateMethod { ty, method, first, meets_at: None, span } => {
                Diagnostic::error(format!("`{}` already defines `{}`", ty, method))
                    .with_code("E0898")
                    .with_primary(*span, "defined again here")
                    .with_secondary(*first, "first defined here")
                    .with_fix(format!("a type has one `{m}`. If both interfaces want the same `{m}`, define it once and leave it out of the other block. If they want different ones, rename the method in the interface you own, or conform a nominal type of your own instead: `type … = {t}`", m = method, t = ty))
                    .with_why("a type has one method per name (type.generics/MN1), and the block read last used to win without a word, so reordering two files changed what a program did. This is a rule about one name, not about who owns the type or the interface: there is no orphan rule [type.generics/MN2]")
            }

            BinaryMethodClash { ty, method, first, span } => {
                Diagnostic::error(format!("`{}` is `@binary`, so it already has `{}`", ty, method))
                    .with_code("E1039")
                    .with_primary(*span, "defined again here")
                    .with_secondary(*first, format!("`@binary` writes `{}` from the fields", method))
                    .with_fix(format!("rename this method, or drop it and use the generated `{}`", method))
                    .with_why("a `@binary` struct gets `build`, `build_into`, `parse` and `from_bytes` written from its field specifiers (type.binary/G1–G3), and a type has one method per name [type.generics/MN2]")
            }

            BuiltinMethodClash { ty, method, interface, span } => {
                Diagnostic::error(format!("`{}` already has `{}` from the standard library", ty, method))
                    .with_code("E0806")
                    .with_primary(*span, format!("a second `{}` for `{}`", method, ty))
                    .with_fix(format!("rename the method in `{i}` if the interface is yours, or conform a nominal type of your own: `type … = {t}` then `… implements {i}`", i = interface, t = ty))
                    .with_why(format!("a type has one method per name (type.generics/MN2), and the standard library is part of every program. With two, `x.{m}()` ran the standard library's while `{i}`'s was never called [type.generics/MN3]", m = method, i = interface))
            }

            StaticCallOnInterface { interface_name, method, span } => {
                Diagnostic::error(format!("`{}` is an interface, and an interface has no static methods", interface_name))
                    .with_code("E0897")
                    .with_primary(*span, "names the interface, not a value")
                    .with_fix(format!("call it on a value of a conforming type: `value.{}(…)`", method))
                    .with_why(format!("an interface says what a type can do; `{}` runs on a value of a type that implements `{}`, and every conformance method is an ordinary method of that type [type.generics/MN1]", method, interface_name))
            }

            MethodOutsideInterface { ty, interface_name, method, span } => {
                let base = interface_name;
                Diagnostic::error(format!("`{}` is not part of `{}`", method, base))
                    .with_code("E0893")
                    .with_primary(*span, format!("`{}` doesn't ask for this", base))
                    .with_fix(format!("move it to the type's own block:\n    extend {} {{ func {}(…) }}", ty, method))
                    .with_why(format!("an `implements` block is the contract: a reader sees exactly what `{}` asks of `{}` and nothing else, so a plain method lives in `extend {} {{ }}` [type.generics/CD2]", base, ty, ty))
            }

            // A compiler-provided type, which has no declaration to name
            // its parameters.
            TypeArgKind { name, param, wants_length: false, found, span } if param.is_empty() => {
                Diagnostic::error(format!("`{name}` takes types, and `{found}` is not one"))
                    .with_code("E1038")
                    .with_primary(*span, "a length where a type goes")
                    .with_fix(format!("write a type, as in `{name}<i64>`"))
                    .with_why(format!("`{name}` is built into the compiler, and every parameter it has stands for a type"))
            }
            TypeArgKind { name, param, wants_length: false, found, span } => {
                let what = if found.chars().all(|c| c.is_ascii_digit()) { "a number" } else { "a `comptime` length" };
                Diagnostic::error(format!("`{name}`'s `{param}` is a type, and `{found}` is {what}"))
                    .with_code("E1038")
                    .with_primary(*span, "a length where a type goes")
                    .with_fix(format!("write a type for `{param}`, as in `{name}<i64>`"))
                    .with_why(format!("`{param}` is a type parameter: it stands for a type. Only a parameter declared `comptime {param}: usize` takes a number"))
            }
            TypeArgKind { name, param, wants_length: true, found, span } => {
                Diagnostic::error(format!("`{name}`'s `{param}` is a `comptime` length, and `{found}` is a type"))
                    .with_code("E1038")
                    .with_primary(*span, "a type where a number goes")
                    .with_fix(format!("write a number for `{param}`, as in `{name}<4>`"))
                    .with_why(format!("`{param}` is declared `comptime {param}: usize`: it stands for a length known while compiling, not a type"))
            }

            TypeArgCount { name, params, expected, found, site, span } => {
                let headline = match expected {
                    0 => format!("`{}` takes no type arguments, found {}", name, found),
                    1 => format!("`{}` takes 1 type argument, found {}", name, found),
                    n => format!("`{}` takes {} type arguments, found {}", name, n, found),
                };
                let d = Diagnostic::error(headline)
                    .with_code("E0885")
                    .with_primary(*span, if found < expected { "not enough here" } else { "too many here" });
                let shown = format!("{}<{}>", name, params.join(", "));
                let not_generic = format!("`{}` declares no type parameters, so there is nothing for an argument to stand for", name);
                let one_each = "each written argument stands for one declared parameter, in order; an extra one has no parameter to bind and a missing one would leave a parameter unbound";
                match site {
                    crate::TypeArgSite::Interface => d
                        .with_fix(format!("write it out: `{}` — the conformance decides what each one is", shown))
                        .with_why("an interface's type parameter is substituted through every signature it requires, so the conformance has to say what it is before anything can be checked against it [type.generics/GT2]"),
                    crate::TypeArgSite::Variant if params.is_empty() => d
                        .with_fix(format!("drop them: `{}.…`", name))
                        .with_why(not_generic),
                    crate::TypeArgSite::Variant => d
                        .with_fix(format!("one per parameter, `{}`, or none at all and the payload decides: `{}.…`", shown, name))
                        .with_why(one_each),
                    crate::TypeArgSite::Type if params.is_empty() => d
                        .with_fix(format!("drop them: `{}`", name))
                        .with_why(not_generic),
                    crate::TypeArgSite::Type => d
                        .with_fix(format!("one per parameter: `{}`", shown))
                        .with_why(one_each),
                }
            }

            MissingAssocType { ty, interface_name, assoc, span } => {
                Diagnostic::error(format!(
                    "`{}`'s `{}` conformance doesn't say what `{}` is",
                    ty, interface_name, assoc
                ))
                .with_code("E0886")
                .with_primary(*span, format!("`{}` is unanswered here", assoc))
                .with_fix(format!("name it in the block:\n    type {} = …", assoc))
                .with_why("an associated type is read off the conformance, not guessed from the methods — that is what keeps it a lookup instead of a search [type.associated-types/AT2]")
            }

            AmbiguousLiteralOperand { right, op, candidates, span } => {
                Diagnostic::error(format!(
                    "`{}` between a literal and `{}` has more than one reading", op, right
                ))
                .with_code("E0895")
                .with_primary(*span, format!("could be any of {}", candidates.join(", ")))
                .with_fix(format!(
                    "suffix the literal to say which: `3{} {} …`",
                    candidates.first().map(String::as_str).unwrap_or("i64"), op
                ))
                .with_why("a bare literal takes its type from what it's used with, and here several types form this pair — so there is no one answer to take [type.operator-resolution/OR1]")
            }

            NoOperatorConformance {
                left, right, op, interface_name, header, has_inherent, span,
            } => {
                let title = match right {
                    Some(right) => format!("no `{}` between `{}` and `{}`", op, left, right),
                    None => format!("`{}` has no `{}`", left, op),
                };
                let d = Diagnostic::error(title)
                    .with_code("E0894")
                    .with_primary(*span, match right {
                        Some(right) => format!("`{}` on the left, `{}` on the right", left, right),
                        None => format!("nothing defines `{}` on a `{}`", op, left),
                    });
                // The method is often already there — an `extend Meters { func
                // mul(…) }` that predates the conformance. Then the fix is one
                // header, not a body, and saying so is the difference between a
                // one-word edit and a rewrite.
                d.with_fix(if *has_inherent {
                    format!(
                        "`{}` has the method — move it under the header that registers it:\n                             {} implements {} {{ … }}",
                        left, left, header
                    )
                } else {
                    format!("{} implements {} {{ … }}", left, header)
                })
                    .with_why(&format!(
                        "an operator is resolved from both operand types, in order, against a \
                         conformance somebody declared — so `{}` is the one place that says what \
                         this pair means, and until it exists the result type isn't defined \
                         [type.operator-resolution/OR1]",
                        interface_name
                    ))
            }

            InherentMethodOnPrimitive { ty, method, span } => {
                Diagnostic::error(format!(
                    "`{}` takes conformances, not methods of its own", ty
                ))
                .with_code("E0892")
                .with_primary(*span, format!("`{}` can't be an inherent method here", method))
                .with_fix(format!(
                    "write it as a conformance:\n    {} implements SomeInterface {{ func {}(…) }}",
                    ty, method
                ))
                .with_why("a primitive's own methods are the compiler's, so an `extend` block on one adds nothing anyone can call — the method silently didn't exist. A conformance is different: it registers against an interface, which is how `2.0 * meters` becomes writable [type.operator-resolution/OR6]")
            }

            BlockOnLanes { ty, span } => {
                Diagnostic::error(format!("a program can't add to `{}`", ty))
                    .with_code("E1019")
                    .with_primary(*span, "this block's methods would never be found")
                    .with_fix("write a function that takes the vector, or a struct of your own that holds one and carries the methods")
                    .with_why("`Lanes` is compiler-provided, and its methods are the standard library's. A program's block on it filed its methods nowhere, so they didn't exist and the error turned up at the call instead [type.simd]")
            }

            UnknownAssocType { assoc, interface_name, known, span } => {
                let d = Diagnostic::error(format!(
                    "no associated type `{}` on `{}`",
                    assoc, interface_name
                ))
                .with_code("E0887")
                .with_primary(*span, "this isn't one of the interface's members");
                let refs: Vec<&str> = known.iter().map(|s| s.as_str()).collect();
                match rask_diagnostics::suggestions::did_you_mean(assoc, refs) {
                    Some(hint) => d.with_fix(hint),
                    None if known.is_empty() => d.with_fix(format!(
                        "`{}` declares no associated types — declare one:\n    type {}",
                        interface_name, assoc
                    )),
                    None => d.with_fix(format!("`{}` declares: {}", interface_name, known.join(", "))),
                }
                .with_why("a conformance answers exactly what the interface asked for [type.associated-types/AT1]")
            }

            NoSuchInterface { interface_name, known, span } => {
                let d = Diagnostic::error(format!("no interface named `{}`", interface_name))
                    .with_code("E0833")
                    .with_primary(*span, "this name isn't an interface");
                let refs: Vec<&str> = known.iter().map(|s| s.as_str()).collect();
                match rask_diagnostics::suggestions::did_you_mean(interface_name, refs) {
                    Some(hint) => d.with_fix(hint),
                    None => d.with_fix(format!(
                        "declare it, or drop the bound:\n    interface {} {{ … }}",
                        interface_name
                    )),
                }
                .with_why("a bound has to name an interface that exists — nothing can satisfy one that doesn't, so every call site would fail [type.generics/G1]")
            }

            PublicDuckInterface { name, span } => {
                Diagnostic::error(format!("`duck interface {}` cannot be public", name))
                    .with_code("E0824")
                    .with_primary(*span, "shape-matching can't cross a package boundary")
                    .with_fix(format!("drop `duck` to harden it — `public interface {}`, then declare conformance with `Type implements {} {{}}` on each matching type. Or drop `public` to keep it a package-internal sketch", name, name))
                    .with_why("a duck interface matches by shape, so an external type could start or stop satisfying it without either author changing a line they'd notice — a break semver can't describe. Duck interfaces stay package-internal (DT1)")
            }

            ResourceInterfaceWithoutTake { name, span } => {
                Diagnostic::error(format!("`@resource interface {name}` has no `take self` method a box can call"))
                    .with_code("E1025")
                    .with_primary(*span, format!("an `any {name}` has to be consumed, and nothing here consumes it"))
                    .with_fix(format!("declare the method that ends a value's life, e.g. `func close(take self) -> void or IoError`, or drop `@resource` if `any {name}` needn't be consumed"))
                    .with_why("the box of a `@resource` interface is linear: it's consumed by calling one of the interface's `take self` methods through it. With none, every box would be an error the moment it was made. A method that mentions `Self` or has type parameters of its own can't be called through a box, so it doesn't count [type.interfaces/TR20]")
            }

            // The fix used to name `string.concat(a, b)`, which has never
            // existed — following the message got you a second error, "no
            // method `concat` found for type `string`" (#900). Interpolation is
            // the one way to join two pieces, and StringBuilder is the one way
            // to join many, so those are what it says now.
            StringAddForbidden { span } => {
                Diagnostic::error("the `+` operator cannot be used on strings")
                    .with_code("E0335")
                    .with_primary(*span, "strings don't support `+`")
                    .with_fix("write the pieces in one string: `\"{a}{b}\"` — or build up with `StringBuilder` when you're joining in a loop")
                    .with_why("joining strings allocates, and Rask keeps allocation visible at the call. `+` reads as free, so it's spelled out instead: interpolation shows the whole result being built in one place, and StringBuilder shows one allocation reused across many appends")
            }

            NominalMismatch { expected, found, nominal_name, expected_is_nominal, span } => {
                let (label, fix, why) = if *expected_is_nominal {
                    // Expected nominal, found raw: wrap with constructor
                    (
                        format!("expected `{}`, found `{}`", expected, found),
                        format!("wrap with `{}(...)` to construct the nominal type", nominal_name),
                        format!("`{}` is a distinct type — raw `{}` values don't convert implicitly [type.aliases/T9]", nominal_name, found),
                    )
                } else {
                    // Expected raw, found nominal: unwrap with .value
                    (
                        format!("expected `{}`, found `{}`", expected, found),
                        format!("use `.value` to extract the underlying `{}` from `{}`", expected, nominal_name),
                        format!("`{}` is a distinct type — it doesn't convert to `{}` implicitly [type.aliases/T9]", nominal_name, expected),
                    )
                };
                Diagnostic::error("nominal type mismatch")
                    .with_code("E0392")
                    .with_primary(*span, label)
                    .with_fix(fix)
                    .with_help(format!("`type {} = ...` creates a distinct type — use `{}(value)` to wrap, `.value` to unwrap", nominal_name, nominal_name))
                    .with_why(why)
            }

            PublicInferredError { function_name, span } => {
                Diagnostic::error(format!(
                    "public function `{}` must declare error types explicitly",
                    function_name
                ))
                .with_code("E0390")
                .with_primary(*span, "replace `_` with explicit error types")
                .with_why("public functions are API contracts — callers need to see error types (ER21)")
                .with_help("use the \"Make error type explicit\" quick action to fill in the inferred union")
            }

            NonExhaustiveMatch { missing, guarded, span } => {
                let missing_str = missing.join(", ");
                let d = Diagnostic::error(format!("non-exhaustive match: missing {}", missing_str))
                    .with_code("E0340")
                    .with_primary(*span, format!("no arm matches {}", missing_str))
                    .with_help("add an arm for each, or a final `_` arm")
                    .with_fix("add an arm for each, or a final `_` arm")
                    .with_why("match expressions must cover all possible values");
                if *guarded {
                    d.with_note(GUARDED_ARMS_NOTE)
                } else {
                    d
                }
            }

            MatchNeedsWildcard { ty, guarded, span } => {
                let d = Diagnostic::error(format!(
                    "this `match` on `{}` has no arm for the values the others don't name",
                    ty
                ))
                .with_code("E0864")
                .with_primary(*span, "not every value has an arm")
                .with_fix("add a final `_ => …` arm, or name the rest: `other => …`")
                .with_why(format!(
                    "`{}` has more values than a list of arms can name, so a `match` on one \
                     needs an arm that takes whatever is left. Without it there is no answer \
                     for the values nobody wrote down",
                    ty
                ));
                if *guarded {
                    d.with_note(GUARDED_ARMS_NOTE)
                } else {
                    d
                }
            }

            ForMutateReadOnlySource { found, through_as_sequence, span } => {
                let ty = found.to_string();
                if *through_as_sequence {
                    // A set's values are its keys: changing one in place would
                    // leave it filed under the old one.
                    Diagnostic::error(format!("can't mutate the values of a `{}` in place", ty))
                        .with_code("E0914")
                        .with_primary(*span, "lends each value read-only")
                        .with_fix("remove the old value and insert the new one: `s.remove(old)` then `s.insert(new)`")
                        .with_why(
                            "a set's values are its keys — a value changed in place would sit \
                             where the old one hashed, so the set walks them read-only \
                             [type.sequence/SEQ45, std.collections]",
                        )
                } else {
                    Diagnostic::error(format!(
                        "`for mutate` needs a `SequenceMut`, and this is a `{}`",
                        ty
                    ))
                    .with_code("E0914")
                    .with_primary(*span, "lends each item read-only")
                    .with_fix(
                        "loop over the collection itself — `for mutate x in v` writes \
                         through for a Vec or a Map's values — or have your type return a \
                         `SequenceMut<T>`",
                    )
                    .with_why(
                        "a `Sequence<T>` hands each item to the loop body as a borrow, so a \
                         write would land in nothing the source keeps. Writing through takes \
                         a source that lends items for writing [type.sequence/SEQ34, SEQ45]",
                    )
                }
            }

            ForMutateOverRack { found, span } => {
                Diagnostic::error(format!("`for mutate` over a `{}`", found))
                    .with_code("E0998")
                    .with_primary(*span, "this loop gives links, which already write their nodes")
                    .with_fix("drop `mutate`: `for n in rack { n.field = v }` writes each node")
                    .with_why(
                        "a link is the node's address, so a write through it lands in the rack. \
                         `mutate` on the binding would only let the body point it at another \
                         node, which changes nothing in the rack [mem.racks/RK2, ctrl.loops/LP11]",
                    )
            }

            BreakValueFromStatementLoop { form, header, span } => {
                Diagnostic::error(format!("cannot break with a value from a `{}` loop", form))
                    .with_code("E0865")
                    .with_primary(*span, "value not allowed here")
                    .with_secondary(*header, format!("`{}` loop", form))
                    .with_fix("drop the value, or use `loop` and put the test inside it: `loop { if done { break v } … }`")
                    .with_why(format!(
                        "a `{}` loop is a statement — when its condition goes false it ends with \
                         no value, so there is nowhere for a break value to go. `loop` is the form \
                         that produces one [ctrl.flow/CF20, CF21]",
                        form
                    ))
            }

            ComptimeFieldNameNotString { ty, span } => {
                Diagnostic::error(format!(
                    "a `comptime` block naming a field has to produce a string — \
                     this one produced `{}`",
                    ty
                ))
                .with_code("E0866")
                .with_primary(*span, format!("produces `{}`", ty))
                .with_fix("end the block with the field's name as a string")
                .with_why("`value.(expr)` reads the field `expr` names, so the block has to answer with a name [ctrl.comptime/CT53]")
            }

            UndefinedName { name, span } => {
                Diagnostic::error(format!("undefined name `{}`", name))
                    .with_code("E0341")
                    .with_primary(*span, format!("`{}` is not defined", name))
                    .with_help("check spelling or add an import for this name")
                    .with_fix("check spelling or add an import")
                    .with_why("all names must be defined or imported before use")
            }

            FieldPatternExactType { pattern, field, ty, span } => Diagnostic::error(format!(
                "`{field}: {ty}` tests a type the field always has, and binds nothing"
            ))
            .with_code("E0423")
            .with_primary(*span, format!("`{field}` is already of type `{ty}`, so this always matches"))
            .with_help(format!(
                "after the colon goes a pattern. A bare type name there tests the field's type, \
                 which is useful on a union or optional field and says nothing on `{field}: {ty}`. \
                 It does not rename `{field}` or declare its type"
            ))
            .with_fix(format!("write `{pattern}({field})` to bind it"))
            .with_why(
                "the matched value already has its type, so a type test on a field of exactly \
                 that type can't fail and names nothing",
            ),

            NameNotBoundByTypePattern { name, ty, span } => Diagnostic::error(format!(
                "`{name}` is not bound: `{name}: {ty}` tests the field's type and binds nothing"
            ))
            .with_code("E0424")
            .with_primary(*span, format!("`{name}` is not defined here"))
            .with_help(format!(
                "after the colon goes a pattern, and a bare type name there is a type test. \
                 To keep the value, write `{name}: {ty} as {name}`"
            ))
            .with_fix(format!("write `{name}: {ty} as {name}`"))
            .with_why("a type pattern binds a name only when it says `as name`"),

            FormatSpecNeedsNumber { spec, wants, ty, span } => Diagnostic::error(format!(
                "`{{:{spec}}}` needs {wants}, found `{ty}`"
            ))
            .with_code("E0429")
            .with_primary(*span, format!("this is a `{ty}`"))
            .with_help("drop the spec to print the value as it is, or format a number")
            .with_why("hex, binary, octal and scientific write a number's digits; other values have none to write [std.fmt/CM3]"),

            ConstantOverflow { value, ty, min, max, span } => {
                let (comes_to, it, holds) = match value {
                    Some(v) => (format!(": it comes to {v}"), v.clone(), v.clone()),
                    None => (String::new(), "the result".to_string(), "it".to_string()),
                };
                Diagnostic::error(format!("this arithmetic overflows `{ty}`{comes_to}"))
                    .with_code("E0430")
                    .with_primary(*span, format!("{it} doesn't fit in `{ty}`"))
                    .with_why(format!(
                        "`{ty}` holds {min} through {max}; every operand here is a literal, so the \
                         overflow is known now and would only panic later [type.overflow/CT1]"
                    ))
                    .with_help(format!(
                        "use a type that holds {holds}, or wrap on purpose with `.wrapping_add()` and friends"
                    ))
            }

            EmptyRangePattern { start, end, span } => Diagnostic::error(format!(
                "`{start}..={end}` matches nothing"
            ))
            .with_code("E0431")
            .with_primary(*span, "the start is above the end")
            .with_help(format!("write it low to high: `{end}..={start}`"))
            .with_why("a range pattern matches the values from its start up to its end, so this arm could never run"),

            TypeNameAsValue { name, span } => Diagnostic::error(format!(
                "`{name}` is a type, not a value"
            ))
            .with_code("E0428")
            .with_primary(*span, "a type name used as a value")
            .with_help(format!(
                "build one with `{name}(…)`, or call one of its functions: `{name}.new()`"
            ))
            .with_why("a type's name is a receiver or a constructor; it has no value of its own"),

            UnknownContext { name, span } => {
                Diagnostic::error(format!("unknown context `{}` in `using` block", name))
                    .with_code("E0342")
                    .with_primary(*span, "not a recognized context")
                    .with_help("valid contexts are: `Multitasking`, `ThreadPool`")
                    .with_fix("replace with a valid context name")
                    .with_why("`using` blocks require a known runtime context to initialize")
            }

            CyclicTypeAlias { cycle, span } => {
                Diagnostic::error(format!("cyclic type alias: {}", cycle))
                    .with_code("E0395")
                    .with_primary(*span, "cycle detected here")
                    .with_help("break the cycle by removing one of the aliases")
                    .with_fix("break the cycle by removing one of the aliases")
                    .with_why("type aliases cannot form cycles — each alias must eventually resolve to a concrete type (T6)")
            }

            CallableFieldNotAMethod { ty, field, span } => {
                Diagnostic::error(format!("`{}` is a field on `{}`, not a method", field, ty))
                    .with_code("E0405")
                    .with_primary(*span, "the name is a field — the call is what doesn't resolve")
                    .with_help(format!(
                        "read it first, then call it: `let f = <receiver>.{}` and `f(…)`", field
                    ))
                    .with_fix(format!("`(<receiver>.{})(…)`, or bind it to a name first", field))
                    .with_why("method calls resolve against the type's extend blocks, and a field isn't in one. A single swappable behaviour is usually an interface — `any Handler` — which gives the call the spelling it wants [type.structs/M6]")
            }

            ArrayViewWrite { how, span } => {
                use crate::checker::ArrayViewWriteKind as W;
                match how {
                    W::With => Diagnostic::error("`with` over an element of a `[T]`, which is read-only")
                        .with_code("E1023")
                        .with_primary(*span, "the block writes this element back when it ends")
                        .with_fix("index the element to read it, or use `with` on the array it was cut from")
                        .with_why(
                            "a `with` binding is written back into its source, and a `[T]` only \
                             reads. Many of them can view one array at once [type.arrays/AR4, AR6]",
                        ),
                    W::Assign | W::ForMutate => Diagnostic::error(if *how == W::Assign {
                        "this writes through a `[T]`, which is read-only"
                    } else {
                        "`for mutate` over a `[T]`, which is read-only"
                    })
                    .with_code("E1023")
                    .with_primary(*span, "a read-only view of another array's elements")
                    .with_fix("write through the array it was cut from (`v[i] = x`, `for mutate x in v`), or take the view as a `mutate` parameter: `func f(mutate xs: [T])`")
                    .with_why(
                        "a `[T]` bound with `let`, passed plainly or held in a value only reads. \
                         Many of them can view one array at once, so a write through one would \
                         change what the others see [type.arrays/AR4, AR6]",
                    ),
                    W::TakeParam => Diagnostic::error("a `take` parameter can't be a `[T]`")
                        .with_code("E1024")
                        .with_primary(*span, "a `[T]` owns none of its elements, so there's nothing to give")
                        .with_fix("drop the keyword to read the elements, or take the `Vec<T>` itself to own them")
                        .with_why(
                            "a `[T]` lives only as long as the array it was cut from, and a `take` \
                             parameter may keep what it's given past the call [type.arrays/AR4]",
                        ),
                }
            }

            RepointArrayView { name, span } => {
                Diagnostic::error(format!("`{name}` is a writable `[T]` and can't be pointed at other elements"))
                    .with_code("E1034")
                    .with_primary(*span, format!("this would make `{name}` view another array"))
                    .with_fix(format!("write the elements one by one (`for mutate x in {name}`, `{name}[i] = x`) or with a method"))
                    .with_why(
                        "a writable `[T]` is lent: a `mutate` parameter or a `with` binding names \
                         elements the caller or the source still owns. Pointing it elsewhere \
                         wouldn't write those elements, and nothing would see the change \
                         [type.arrays/AR6, AR7]",
                    )
            }

            WithCutSourceUsed { source_name, binding, with_span, span } => {
                Diagnostic::error(format!("`{source_name}` is reached only through `{binding}` inside this `with`"))
                    .with_code("E1035")
                    .with_primary(*span, format!("`{source_name}` is lent to `{binding}` until the block ends"))
                    .with_secondary(*with_span, "lent here")
                    .with_fix(format!("use `{binding}`, or move this after the block; `{source_name}.len()` is fine"))
                    .with_why(
                        "inside `with v[a..b] as part`, `part` is the one writable name for those \
                         elements. Reading or passing `v` would see them change under it, and \
                         writing it would write them behind `part`'s back [type.arrays/AR7]",
                    )
            }

            TakeOnCopyType { param, ty, span } => {
                Diagnostic::error(format!(
                    "`take` on `{}` takes nothing — a Copy value is copied, not given", ty
                ))
                .with_code("E0404")
                .with_primary(*span, format!("`{}` is a `{}`, and the caller keeps theirs", param, ty))
                .with_help(format!(
                    "the signature promises the caller loses `{}`, and they don't", param
                ))
                .with_fix(format!("drop the keyword: `{}: {}`", param, ty))
                .with_why("a mode marker is read at the call site to know what happens to the argument, so one that says the wrong thing is worse than none [mem.parameters/PM6c]")
            }

            FieldMethodCollision { ty, name, span } => {
                Diagnostic::error(format!(
                    "`{}` has both a field and a method named `{}`", ty, name
                ))
                .with_code("E0403")
                .with_primary(*span, "this name is already a field")
                .with_help(format!(
                    "a field holding a function is callable, so `{}` would mean the field in one line and the method in the next",
                    name
                ))
                .with_fix("rename the method, or the field")
                .with_why("a type's fields and methods share one namespace, so a call site never has to know which of two things it reached [type.structs/M7]")
            }

            MethodNotVisible { ty, method, declared_by: None, span } => {
                Diagnostic::error(format!("`{}.{}` is private", ty, method))
                    .with_code("E0413")
                    .with_primary(*span, format!("called from outside `{}`'s own methods", ty))
                    .with_fix(format!(
                        "call it from a method of `{}`, or drop `private` from its declaration",
                        ty
                    ))
                    .with_why(
                        "`private` keeps a method to the type's own `extend` blocks, so its \
                         author can change it without checking every caller [struct.modules/V5]",
                    )
            }

            MethodNotVisible { ty, method, declared_by: Some(owner), span } => {
                Diagnostic::error(format!("`{}.{}` is not public", ty, method))
                    .with_code("E0413")
                    .with_primary(*span, format!("internal to {}", owner))
                    .with_fix(format!("use a public method of `{}`", ty))
                    .with_why(
                        "a method declared without `public` belongs to the package that \
                         declared it, and the stdlib is a package of its own. It can change or \
                         go away without notice, which is the point of not making it public \
                         [struct.modules/V1, V2]",
                    )
            }

            FieldNotVisible { ty, field, declared_by: None, span } => {
                Diagnostic::error(format!("field `{}` on `{}` is private", field, ty))
                    .with_code("E0396")
                    .with_primary(*span, format!("reached from outside the methods `{}`'s own package gives it", ty))
                    .with_fix("use a method of the type, or `..` in a pattern")
                    .with_why(
                        "`private` keeps a field to the type's own `extend` blocks, in the \
                         package that declared it, so the type can hold its invariants \
                         [type.structs/S4]",
                    )
            }

            FieldNotVisible { ty, field, declared_by: Some(owner), span } => {
                Diagnostic::error(format!("field `{}` on `{}` is not public", field, ty))
                    .with_code("E0396")
                    .with_primary(*span, format!("internal to {}", owner))
                    .with_fix(format!(
                        "use a public method of `{}`, or mark the field `public` where it is declared",
                        ty
                    ))
                    .with_why(
                        "a field declared without `public` belongs to the package that declared \
                         it. Building, reading or matching on it from another package would let \
                         that package depend on a layout its author never promised \
                         [type.structs/S4]",
                    )
            }

            PrimitiveTypeCalled { target, from, conversion, value, span } => {
                let x = value.as_deref().unwrap_or("x");
                let is_float = |t: &crate::Type| matches!(t, crate::Type::F32 | crate::Type::F64);
                let is_number = |t: &crate::Type| {
                    is_float(t)
                        || matches!(t, crate::Type::I8 | crate::Type::I16 | crate::Type::I32 | crate::Type::I64
                            | crate::Type::I128 | crate::Type::Isize | crate::Type::U8 | crate::Type::U16
                            | crate::Type::U32 | crate::Type::U64 | crate::Type::U128 | crate::Type::Usize)
                };
                let an = |t: &crate::Type| if matches!(t.to_string().chars().next(), Some('i' | 'f')) { "an" } else { "a" };
                let fix = match from {
                    Some(from) if *conversion == crate::checker::FreeConversion::Implicit => {
                        format!(
                            "drop the call: {} `{from}` becomes {} `{target}` wherever one is wanted, so `let y: {target} = {x}` is the whole conversion",
                            an(from), an(target)
                        )
                    }
                    Some(from) if *conversion == crate::checker::FreeConversion::As => format!(
                        "every `{from}` fits in {} `{target}`, so `{x} as {target}` is the whole conversion",
                        an(target)
                    ),
                    Some(from) if is_float(from) && is_float(target) => format!(
                        "`{x}.round<{target}>()` gives the nearest `{target}`"
                    ),
                    Some(from) if is_float(from) && is_number(target) => format!(
                        "say how the fraction goes: `{x}.round<{target}>()`, `{x}.floor<{target}>()` or `{x}.ceil<{target}>()`, each a `{target} or ConvertError`"
                    ),
                    Some(from) if is_number(from) && is_float(target) => format!(
                        "`{x}.round<{target}>()` gives the nearest `{target}`, which a wide integer may not hit exactly"
                    ),
                    Some(from) if is_number(from) && is_number(target) => format!(
                        "say what happens when it doesn't fit: `{x}.to<{target}>()` fails, `{x}.wrap<{target}>()` keeps the low bits, `{x}.clamp<{target}>()` pins to the range"
                    ),
                    _ if is_number(target) => format!(
                        "convert with a method on the value: `{x}.to<{target}>()`, `{x}.wrap<{target}>()`, `{x}.clamp<{target}>()` or `{x}.round<{target}>()`"
                    ),
                    _ => format!("a `{target}` is written as a literal, or comes from a method on the value"),
                };
                Diagnostic::error(format!("`{target}` is a type, not a function"))
                    .with_code("E0347")
                    .with_primary(*span, format!("`{target}(…)` calls a function named `{target}`, and there is none"))
                    .with_fix(fix)
                    .with_why(
                        "a conversion is a method whose name says what it does when the value doesn't fit: exact or fail, keep the low bits, pin to the range, round [type.primitives/CV11–CV16]"
                    )
            }

            TypeCalledAsFunction { name, kind, fields, span } => {
                let is_enum = kind.ends_with("enum");
                let fix = if is_enum {
                    format!("name a variant: `{}.Variant`", name)
                } else if fields.is_empty() {
                    format!("build it with no fields: `{}()`", name)
                } else {
                    let list: Vec<String> = fields.iter()
                        .map(|f| format!("{}: …", f))
                        .collect();
                    format!("name the fields: `{}({})`", name, list.join(", "))
                };
                let why = if is_enum {
                    "an enum value is one of its variants — there's no whole-enum constructor. \
                     `Name(value)` builds a nominal type declared with `type Name = …` (T7)"
                } else {
                    "a struct is built by naming its fields, `Name(field: value)`; only a nominal \
                     type declared with `type Name = …` takes one value by position (T7, S1)"
                };
                Diagnostic::error(format!("`{}` is {}, so calling it doesn't construct one", name, kind))
                    .with_code("E0345")
                    .with_primary(*span, format!("`{}` used as a function", name))
                    .with_help(fix.clone())
                    .with_fix(fix)
                    .with_why(why)
            }

            VariadicArg { ty, span } => {
                Diagnostic::error(format!("a `{ty}` can't be passed through C's `...`"))
                    .with_code("E0937")
                    .with_primary(*span, "not a number or a pointer")
                    .with_help("pass a number, a `bool` or a raw pointer; a string goes as `s.to_cstring()!.as_ptr()`")
                    .with_why("C reads each variadic argument as the type its format says, with nothing in the call to check it against [struct.c-interop]")
            }

            CMacroCall { name, problem, span } => {
                Diagnostic::error(format!("`{name}` is a C macro, and this call can't be made: {problem}"))
                    .with_code("E0940")
                    .with_primary(*span, "a C macro")
                    .with_fix("pass arguments of the types the macro's body uses them as; a macro whose body can't be typed is written out in Rask by whoever wraps the library")
                    .with_why("a C macro has no types of its own, so each call types its body from its arguments and the header's declarations, as C would [struct.c-interop/PP4]")
            }

            AddressOfValue { span } => {
                Diagnostic::error("`&` takes the address of somewhere a value is stored")
                    .with_code("E0939")
                    .with_primary(*span, "this is a value, not a place")
                    .with_help("put it in a variable first: `mut out = f()` then `&out`")
                    .with_why("an address points at storage: a variable, or a field or element of one. A computed value has none until it's put somewhere")
            }

            NotCCallable { name: Some(name), span } => {
                Diagnostic::error(format!("`{name}` can't be handed to C as a function pointer"))
                    .with_code("E0935")
                    .with_primary(*span, "a Rask function, not a C one")
                    .with_help(format!("declare it `extern \"C\" func {name}(…)` so C can call it"))
                    .with_why("C calls a function pointer with C's convention and can't stop a panic; an `extern \"C\"` function stops one at the boundary [struct.c-interop/CB1]")
            }
            NotCCallable { name: None, span } => {
                Diagnostic::error("only a named `extern \"C\"` function or a closure literal can be a C function pointer")
                    .with_code("E0935")
                    .with_primary(*span, "picks a function value when it runs")
                    .with_help("give each choice a `*func` type first (`let a: *func(c_int) -> c_int = add`), then pick between those")
                    .with_why("a C function pointer is the address of code fixed when it's compiled; a Rask function value is a closure, which C can't call [struct.c-interop/CB1]")
            }

            UnionOwningMember { union_name, member, ty, span } => {
                Diagnostic::error(format!("union `{union_name}` can't hold `{ty}`"))
                    .with_code("E0934")
                    .with_primary(*span, format!("`{member}` owns what it points to"))
                    .with_help("a union member is plain data: numbers, `bool`, raw pointers, arrays of those, `@layout(C)` structs and other unions")
                    .with_why("nothing records which member is live, so nothing could know whether to release this one [struct.c-interop/TM8]")
            }

            UnionMemberCount { ty, given, members, span } => {
                let (msg, label) = if given.is_empty() {
                    (format!("a `{ty}` needs its live member"), "no member given".to_string())
                } else {
                    let quoted: Vec<String> = given.iter().map(|f| format!("`{f}`")).collect();
                    (format!("a `{ty}` holds one member, and this names {}", given.len()), format!("{} all share the same bytes", quoted.join(", ")))
                };
                let example = members.first().map(|m| format!("{ty}({m}: …)")).unwrap_or_default();
                Diagnostic::error(msg)
                    .with_code("E0938")
                    .with_primary(*span, label)
                    .with_help(format!("name the one member that's live, e.g. `{example}`"))
                    .with_why("a union's members overlap, so it holds exactly one at a time [mem.unsafe/UN1]")
            }

            MissingFields { ty, fields, span } => {
                let (label, list) = if fields.len() == 1 {
                    ("missing field".to_string(), format!("`{}`", fields[0]))
                } else {
                    let quoted: Vec<String> = fields.iter().map(|f| format!("`{f}`")).collect();
                    ("missing fields".to_string(), quoted.join(", "))
                };
                Diagnostic::error(format!("{label} in `{ty}` initializer: {list}"))
                    .with_code("E0822")
                    .with_primary(*span, format!("{label}: {list}"))
                    .with_help(format!("provide a value for {list}, or give the field a default with `= <value>`"))
                    .with_fix("give every field a value — construction never zero-initializes")
                    .with_why("a field with no default must be provided; the compiler names it rather than silently zeroing (FD4)")
            }

            InCopy { function, with, inner, span } => {
                let inner_diag = inner.to_diagnostic();
                let typed: Vec<String> = with.iter().map(|(p, t)| format!("`{p}: {t}`")).collect();
                let typed = typed.join(", ");
                let mut labels = vec![rask_diagnostics::Label {
                    span: *span,
                    style: rask_diagnostics::LabelStyle::Primary,
                    message: Some(format!("this call checks `{function}` with {typed}")),
                }];
                labels.extend(inner_diag.labels.into_iter().map(|mut l| {
                    l.style = rask_diagnostics::LabelStyle::Secondary;
                    l
                }));
                let first = with.first().map(|(p, t)| format!("`{p}: {t}`")).unwrap_or_default();
                Diagnostic {
                    message: format!("`{function}` doesn't check with {typed}: {}", inner_diag.message),
                    labels,
                    help: None,
                    fix: inner_diag.fix,
                    why: Some(format!(
                        "a parameter without a written type takes the type each call passes, and the body is checked at that type; the error is reported at the call because the body is fine at other types{} [type.gradual/GC15]",
                        inner_diag.why.map(|w| format!(". Inside: {w}")).unwrap_or_default()
                    )),
                    ..inner_diag
                }
                .with_help(format!("pass a value the body works with, or write the parameter's type ({first} here) so the call is checked against it"))
            }

            GrowingRecursion { function, grows, from, to, span } => {
                let (what, help) = match grows {
                    crate::checker::Growing::Param(param) => (format!("`{param}`"), format!("write the type of `{param}`")),
                    crate::checker::Growing::Receiver(name) => (
                        format!("the receiver's `{name}`"),
                        format!("write the types of `{function}`'s parameters, so it is checked once, generic over `{name}`"),
                    ),
                };
                Diagnostic::error(format!("`{function}` calls itself at a growing type"))
                    .with_code("E1008")
                    .with_primary(*span, format!("{what} is `{from}` in the caller and `{to}` here"))
                    .with_help(help)
                    .with_why("a parameter without a written type gets a copy of the function per type it's called with; a call to itself with a type that contains the one it got would need copies without end [type.gradual/GC16]")
            }

            PublicMissingAnnotation { function_name, params, missing_return, span } => {
                let mut msg = format!("public function `{}` requires explicit type annotations", function_name);
                if !params.is_empty() {
                    msg.push_str(&format!(" — unannotated parameters: {}", params.join(", ")));
                }
                let mut diag = Diagnostic::error(msg)
                    .with_code("E0334")
                    .with_primary(*span, "public function with missing annotations")
                    .with_why("public functions are API contracts — callers need to see the full signature (GC5)");
                if !params.is_empty() {
                    diag = diag.with_help(format!("add type annotations to: {}", params.join(", ")));
                }
                if *missing_return {
                    diag = diag.with_help("add an explicit return type with `->`");
                }
                diag
            }

            DiscardCopyType { name, ty, span } => {
                Diagnostic::warning(format!(
                    "`discard {}` frees nothing — `{}` is a Copy type",
                    name, ty
                ))
                .with_code("W0303")
                .with_primary(*span, "there is no allocation here to release")
                .with_fix(format!("remove `discard {}`", name))
                .with_why("`discard` exists to end a value's life before its scope does, which only means something when the value owns memory. A Copy type owns none, so the statement reads as a cost it doesn't pay. It does still put the name out of use, so if that was the point, say so with a comment [mem.ownership/D1, D2]")
            }

            DiscardResourceType { name, ty, carrier: true, span, .. } => {
                Diagnostic::error(format!(
                    "cannot `discard` `{}`: this `{}` holds a value that must be consumed",
                    name, ty
                ))
                .with_code("E0389")
                .with_primary(*span, "freeing it would lose what it holds")
                .with_fix(format!("take each value out of `{}` and consume it", name))
                .with_why("there are no destructors, so freeing a box, a struct or a vector can't consume the resource inside it [mem.ownership/D3]")
            }

            DiscardResourceType { name, ty, consume, span, .. } => {
                let fix = match consume.as_slice() {
                    [] => format!(
                        "`{}` has no consuming method: pass `{}` to something that takes it",
                        ty, name
                    ),
                    [c] => format!("replace `discard {}` with `{}`", name, c),
                    calls => {
                        let quoted: Vec<String> = calls.iter().map(|c| format!("`{}`", c)).collect();
                        let (last, rest) = quoted.split_last().expect("two or more");
                        format!("replace `discard {}` with {} or {}", name, rest.join(", "), last)
                    }
                };
                Diagnostic::error(format!(
                    "cannot `discard` resource `{}` of type `{}`",
                    name, ty
                ))
                .with_code("E0389")
                .with_primary(*span, "resource types must be consumed properly")
                .with_fix(fix)
                .with_why("resource types must be consumed exactly once — `discard` would silently leak the resource")
            }

            ZeroStep { span } => {
                Diagnostic::error("a range can't step by 0".to_string())
                    .with_code("E0337")
                    .with_primary(*span, "this step never moves past the start")
                    .with_help("step by a positive number to count up, or a negative one to count down: `(0..10).step(2)`, `(10..0).step(-1)`")
                    .with_fix("step by a positive number to count up, or a negative one to count down: `(0..10).step(2)`, `(10..0).step(-1)`")
                    .with_why("a zero step would loop forever without making progress [ctrl.ranges/SP3]")
            }

            UnusedResult { ty, call, can_try, span } => {
                let mut fix = format!("{call}!    // panics with the error's message if it fails");
                if *can_try {
                    fix.push_str(&format!("\n    try {call}    // pass the error to the caller"));
                }
                Diagnostic::error(format!("result of type `{}` is ignored", ty))
                    .with_code("E0419")
                    .with_primary(*span, "if this fails, nothing finds out")
                    .with_fix(format!("say what happens on failure:\n    {fix}"))
                    .with_why("a call that can fail hands its error back as a value, so a statement that ignores the value ignores the failure and the program carries on as if it worked. Every error is asserted, passed on, or handled where the code says so [type.errors/ER50]")
            }

            StepDirectionMismatch { range_span, step_span, range_direction, step_direction } => {
                Diagnostic::warning("step direction mismatch — range will be empty".to_string())
                    .with_code("W0302")
                    .with_primary(*step_span, format!("{} step on {} range", step_direction, range_direction))
                    .with_secondary(*range_span, format!("range is {}", range_direction))
                    .with_help(format!(
                        "use a {} step for a {} range, or swap start and end",
                        if *step_direction == "positive" { "negative" } else { "positive" },
                        range_direction
                    ))
                    .with_why("a positive step on a descending range (or negative step on ascending range) produces zero iterations [ctrl.ranges/SP1-SP2]")
            }


            NotAPlace { what, span } => {
                Diagnostic::error(format!("can't assign to {}", what))
                    .with_code("E0916")
                    .with_primary(*span, "this is a value, not somewhere to store one")
                    .with_fix("assign to a variable (`x = v`), a field (`p.x = v`), an index (`items[i] = v`), or through a pointer (`*p = v`)")
                    .with_why("an assignment stores into a place that already exists; a call or a literal produces a value, and a new one has nowhere to go")
            }
            CloneLinear { ty, part, payload, span } => {
                let (label, fix) = match (payload, part) {
                    (None, Some(part)) => (
                        format!("a `{}` holds a `{}`, which is consumed exactly once, so copying it would copy that too", ty, part),
                        "pass it on (`take` it), or borrow it where a copy was wanted".to_string(),
                    ),
                    (Some(inner), _) => (
                        format!("this `Shared` holds a `{}`, so it has exactly one owner", inner),
                        "pass the `Shared` itself, or `take()` the value out when you're done with it".to_string(),
                    ),
                    (None, None) => (
                        format!("a `{}` is consumed exactly once, and a copy would be a second obligation", ty),
                        "pass it on (`take` it), or borrow it where a copy was wanted".to_string(),
                    ),
                };
                Diagnostic::error(format!("`{}` can't be cloned", ty))
                    .with_code("E0917")
                    .with_primary(*span, label)
                    .with_fix(fix)
                    .with_why("a value that must be consumed exactly once can't have two copies: one of them would be closed twice or never [mem.linear/L8]")
            }
            InterfaceCloneOtherBox { interface, found, own, span } => {
                Diagnostic::error(format!("`clone` in `{}` must return `{}`", interface, own))
                    .with_code("E1018")
                    .with_primary(*span, format!("returns `{}`, a box of other type arguments", found))
                    .with_fix(format!("return `{}`", own))
                    .with_why("a box's `clone` runs the boxed value's own `clone` and boxes the copy, which has the same type arguments as the original: a `Sub<string>` copy is no `Sub<i64>` [type.interfaces/TR11]")
            }
            CloneNewtypePart { ty, part, can_write_clone, span } => {
                let fix = if *can_write_clone {
                    format!("add `implements Cloneable` to the declaration of `{}`, or write a `clone` for `{}`", part, ty)
                } else {
                    format!("add `implements Cloneable` to the declaration of `{}`", part)
                };
                Diagnostic::error(format!("`{}` can't be cloned", ty))
                    .with_code("E1017")
                    .with_primary(*span, format!("it holds a `{}`, a newtype with no `clone`", part))
                    .with_fix(fix)
                    .with_why("a newtype has only the interfaces it lists, so it can't be cloned unless it says so, and neither can what holds it [type.aliases/T10]")
            }
            CloneHandle { ty, method, handle, boxed, span, .. } if method != "clone" => {
                let why = if *boxed {
                    "each copy would share the boxed value with the original, so a change through one would show in the other, and two tasks could write it at once [type.interfaces/TR11]"
                } else {
                    "a copy duplicates the handle's pointer, and then both copies would free the same block"
                };
                Diagnostic::error(format!("`{}` can't copy the elements of a `{}`", method, ty))
                    .with_code("E0965")
                    .with_primary(*span, format!("`{}` has no `clone`, and the elements hold it", handle))
                    .with_fix("move the elements where they're wanted (`pop`, `remove`, `take_all`), or index into the original")
                    .with_why(why)
            }
            CloneHandle { ty, boxed: true, inherited: Some(found), span, .. } => {
                Diagnostic::error(format!("`{}` can't be cloned", ty))
                    .with_code("E0965")
                    .with_primary(*span, format!("`{}` inherits `clone` from `{}`, which returns `{}`", found.own, found.parent, found.returns))
                    .with_fix(format!("declare `func clone(self) -> {}` in `{}`", found.own_box, found.own))
                    .with_why("a box clones only through a `clone` its own interface declares, returning that same box; the inherited one gives a different type [type.interfaces/TR11]")
            }
            CloneHandle { ty, handle, boxed: true, span, .. } => {
                let label = if ty == handle {
                    "a box holds one value, and its interface has no `clone`".to_string()
                } else {
                    format!("this holds `{}` boxes, and a copy would share them", handle)
                };
                Diagnostic::error(format!("`{}` can't be cloned", ty))
                    .with_code("E0965")
                    .with_primary(*span, label)
                    .with_fix("move it, or borrow it where a copy was wanted")
                    .with_why("the copy would share each boxed value, so a change through one copy would show in the other, and two tasks could write it at once [type.interfaces/TR11]")
            }
            CloneHandle { ty, handle, boxed: false, span, .. } => {
                let label = if ty == handle {
                    format!("a `{}` owns state the runtime frees, and it can't be copied", ty)
                } else {
                    format!("this holds a `{}`, which owns state the runtime frees and can't be copied", handle)
                };
                Diagnostic::error(format!("`{}` can't be cloned", ty))
                    .with_code("E0965")
                    .with_primary(*span, label)
                    .with_fix("move it, or borrow it where a copy was wanted")
                    .with_why("a clone copies the handle's pointer, and then both copies would free the same block")
            }
            CloneMissing { ty, field, span } => {
                let label = match field {
                    Some((name, fty)) => format!("`{}` has no `clone` because `{}` is a `{}`, which can't be cloned", ty, name, fty),
                    None => format!("`{}` has no `clone`", ty),
                };
                Diagnostic::error(format!("`{}` can't be cloned", ty))
                    .with_code("E1016")
                    .with_primary(*span, label)
                    .with_fix(format!("write `func clone(self) -> {}` in an `extend {}` block, or move the value instead", ty, ty))
                    .with_why("a struct or enum derives `clone` only when every field can be cloned; without one, a copy would share the original's heap memory")
            }
            TakeFromSharedBox { payload, span } => {
                Diagnostic::error(format!("`take` on a `Shared<{}>`", payload))
                    .with_code("E0918")
                    .with_primary(*span, format!("`{}` doesn't need to be consumed, so other handles could still be reading it", payload))
                    .with_fix("`replace(new)` to swap a value out and keep the box usable, or `get()` to copy it")
                    .with_why("`take` empties the box, which is only sound when this is the last handle; a `Shared` is single-handle only when it holds a value that must be consumed [conc.sync/SH9]")
            }
            BareSyncAccess { ty, method, span } => {
                let recv = ty.to_lowercase();
                Diagnostic::error(format!(
                    "standalone `.{}()` on `{}` has nothing chained onto it",
                    method, ty,
                ))
                    .with_code("E0339")
                    .with_primary(*span, format!("the lock this takes is released at the end of `.{}()`", method))
                    .with_fix(format!("`{}.get()` to copy the value out, or `{}.{}().field` to read one field", recv, recv, method))
                    .with_help(format!(
                        "three forms, by what you need: `{recv}.get()` copies the whole value \
                         out (Copy types), `{recv}.{method}().field` reads or writes one \
                         field under the lock, and `with {recv}.{method}() as v {{ … }}` \
                         holds it across several statements.",
                        recv = recv, method = method,
                    ))
                    .with_why("inline access is scoped to the chain it starts (conc.sync/R5), so a `.read()` with nothing chained takes a lock, releases it, and hands back a value that was only valid while it was held")
            }
            // DL4. This used to be reported as a `BareSyncAccess` with the
            // explanation glued onto the method name, so the message read
            // "standalone `.read (multiple sync accesses in one expression —
            // deadlock risk [conc.sync/DL4])()` has nothing chained onto it" —
            // which names a method nobody wrote and then says the wrong thing
            // about it, since the chain does have something chained.
            MultipleSyncAccesses { count, recv, method, span } => {
                Diagnostic::error(format!(
                    "this expression takes {} locks at once", count,
                ))
                    .with_code("E0884")
                    .with_primary(*span, "this is the second lock it takes")
                    .with_fix(format!(
                        "read one at a time: `let v = {}.{}().field` on a line of its own, \
                         or `{}.get()` to copy the whole value out",
                        recv, method, recv,
                    ))
                    .with_help(format!(
                        "`{}.{}()` holds its lock until the expression it starts ends, so a \
                         second one in the same expression is a second lock held at the same time",
                        recv, method,
                    ))
                    .with_why("an inline access holds its lock to the end of the expression it starts (conc.sync/R5), so two of them hold two locks at once — and two tasks doing that in opposite orders deadlock [conc.sync/DL4]")
            }
            MixedDiscriminants { enum_name, span } => {
                Diagnostic::error(format!("enum `{}` mixes explicit and auto-indexed discriminants", enum_name))
                    .with_code("E0391")
                    .with_primary(*span, "if any variant has `= N`, all must")
                    .with_why("mixed discriminants make variant ordering ambiguous [type.enums/E16]")
            }
            DiscriminantWithPayload { enum_name, variant, span } => {
                Diagnostic::error(format!("variant `{}` on `{}` has fields and an explicit discriminant", variant, enum_name))
                    .with_code("E0393")
                    .with_primary(*span, format!("variant `{}` cannot have both", variant))
                    .with_why("enums with explicit discriminants are integer-backed and cannot carry payloads [type.enums/E17]")
            }
            DuplicateDiscriminant { enum_name, value, first, second, span } => {
                Diagnostic::error(format!("duplicate discriminant value {} in `{}`", value, enum_name))
                    .with_code("E0394")
                    .with_primary(*span, format!("both `{}` and `{}` have value {}", first, second, value))
                    .with_why("each variant must have a unique discriminant value [type.enums/E15]")
            }
            TagOnUnnamedPayload { enum_name, variant, tag, span } => {
                Diagnostic::error(format!("`@tag(\"{}\")` needs a named payload, and `{}.{}` has an unnamed one", tag, enum_name, variant))
                    .with_code("E0841")
                    .with_primary(*span, format!("`{}` carries one unnamed value", variant))
                    .with_fix(format!("{}(value: …)   // name the field, and the tag sits beside it", variant))
                    .with_why(format!("internal tagging writes the tag as a field inside the payload's own object, so the payload needs field names for `{}` to sit beside. An unnamed value has no key to pair it with, and the compiler will not invent one. Dropping `@tag` also works: external tagging (std.encoding/E23) puts an unnamed payload directly under the variant name [std.encoding/E24]", tag))
            }
            TagCollidesWithField { enum_name, variant, tag, span } => {
                Diagnostic::error(format!("`@tag(\"{}\")` collides with a field on `{}.{}`", tag, enum_name, variant))
                    .with_code("E0842")
                    .with_primary(*span, format!("`{}` already has a field named `{}`", variant, tag))
                    .with_fix(format!("rename the field to something other than `{}`, or point `@tag` at a name no variant uses", tag))
                    .with_why(format!("the tag and the field would both be written as `\"{}\"` in the same object, so the encoded JSON would carry that key twice. Duplicate keys are not valid JSON, and a decoder reading it back keeps only one — losing either the variant or the field [std.encoding/E24]", tag))
            }
            ResultNotDisjoint { ty, span } => {
                Diagnostic::error(format!("`T or E` needs distinct types — both sides are `{}`", ty))
                    .with_code("E0343")
                    .with_primary(*span, "T and E must differ")
                    .with_help("newtype one side (e.g. `type MyError = ...`) or pick a different error type")
                    .with_why("type-based branch disambiguation only works when T and E are distinct [type.errors/ER3]")
            }
            ResultNotDisjointAtInstantiation { callee, param, arg, other, span } => {
                Diagnostic::error(format!("`{}` may not be `{}` here", param, arg))
                    .with_code("E0358")
                    .with_primary(*span, format!("{} = {}", param, arg))
                    .with_help(format!(
                        "newtype one side, e.g. `type Cached{arg} = {arg} implements …`, and pass that instead"
                    ))
                    .with_why(format!(
                        "`{callee}` returns `{param} or {other}`; the compiler picks the branch from the value's \
                         type, so with {param} = {arg} both branches would be `{arg}` and the caller could not \
                         tell them apart [type.errors/ER3a]"
                    ))
            }
            ErrorInterfaceMissing { ty, span } => {
                Diagnostic::error(format!("error type `{}` does not implement `Error`", ty))
                    .with_code("E0344")
                    .with_primary(*span, format!("`{}` needs a `message` method", ty))
                    .with_help(format!("add `extend {ty} {{ func message(self) -> string {{ ... }} }}`"))
                    .with_why("every error type must provide `func message(self) -> string`; primitives don't qualify — newtype them [type.errors/ER4]")
            }
            DuplicateSumVariant { ty, variant, span } => {
                Diagnostic::error(format!("duplicate variant `{}` in sum type `{}`", variant, ty))
                    .with_code("E0354")
                    .with_primary(*span, format!("`{}` appears more than once", variant))
                    .with_help("flatten the union or rename one branch")
                    .with_why("a sum type cannot contain the same payload variant twice — the compiler picks the branch from the value's type, and a `(T or E) or E` value fits both [type.unions/U5]")
            }
            TryInEnsure { region, span } => {
                Diagnostic::error(format!("`try` can\'t be used {}", region))
                    .with_code("E0847")
                    .with_primary(*span, "there is no caller to propagate an error to from here")
                    .with_help("drop the `try` and handle the error where it happens: `ensure f.close() catch e => { log(e.message()) }`")
                    .with_fix("remove `try`")
                    .with_why("cleanup runs at scope exit, after the function has already decided what it returns — an error raised there has nowhere to go, so ensure ignores it by default and `catch e =>` is how you see it [ctrl.ensure/ER3-ER4]")
            }
            TryInUnwrapMessage { span } => {
                Diagnostic::error("`try` can't be used inside an unwrap message")
                    .with_code("E0853")
                    .with_primary(*span, "this would return early instead of panicking")
                    .with_help("work the value out before the line, or drop the `try`: `let why = try reason()` then `x! \"lookup failed: {why}\"`")
                    .with_fix("bind the value first")
                    .with_why("the message is built only when the `!` fails, on the way to a panic; a `try` that fails there would return from the function instead, so the force would quietly stop being one [type.errors/ER15]")
            }
            TypeTestOnOptional { shown, binding, span } => {
                let fix = match binding {
                    Some(n) => format!("{shown}? as {n}"),
                    None => format!("{shown}?"),
                };
                Diagnostic::error(format!("`{shown}` is optional: test it with `{fix}`"))
                    .with_code("E0222")
                    .with_primary(*span, "a type test on an optional")
                    .with_fix(format!("write `{fix}`"))
                    .with_why("an optional holds its payload or nothing, so `?` already says which; a type test is for picking one member of a `T or E` [type.optionals/OPT19]")
            }
            NegatedAbsenceTest { shown, span } => {
                Diagnostic::error(format!("`!({shown} is none)` is spelled `{shown}?`"))
                    .with_code("E0224")
                    .with_primary(*span, "a second spelling of the presence test")
                    .with_fix(format!("write `{shown}?`"))
                    .with_why("on an optional, `?` is the presence test and `is none` the absence test; each has one spelling [type.optionals/OPT15]")
            }
            ConstantPatternType { name, ty, span } => {
                Diagnostic::error(format!("constant `{name}` is a `{ty}`, which can't be a pattern"))
                    .with_code("E0990")
                    .with_primary(*span, "only a constant a literal could stand for can be matched against: a number, char, bool or string")
                    .with_fix(format!("compare in a guard, `v if v == {name} => …`; for an enum, write the variant `{name}` holds"))
                    .with_why("a constant in a pattern stands in for a literal; a struct compares with its own equality, which a guard spells out, and an enum's variant already has a name [type.enums/PM9]")
            }
            PatternHidesConstant { name, span } => {
                Diagnostic::error(format!("`{name}` is a constant, but here it binds a new variable"))
                    .with_code("E0991")
                    .with_primary(*span, "this binds every value, hiding the constant")
                    .with_fix(format!("to compare against the constant, name it in capitals (`{}`); to bind, pick another name", name.to_uppercase()))
                    .with_why("a lowercase name in a pattern always binds; only a capitalised constant compares [type.enums/PM9]")
            }
            ValueTestWithIs { shown, value, span } => {
                Diagnostic::error(format!("`{shown} is {value}` is spelled `{shown} == {value}`"))
                    .with_code("E0992")
                    .with_primary(*span, "a second spelling of an equality test")
                    .with_fix(format!("write `{shown} == {value}`"))
                    .with_why("`is` tests a shape: a variant, a type, a pattern with parts; comparing with one value is `==` [type.enums/PM9]")
            }
            PatternNameNotVariant { name, enum_name, variants, suggestion, qualified, span } => {
                let why = "a capitalised name in a pattern tests a variant or a type; a name that binds starts lowercase [type.enums/PM8]";
                if !qualified.is_empty() {
                    let spelled = qualified.iter().map(|q| format!("`{q}`")).collect::<Vec<_>>().join(" or ");
                    return Diagnostic::error(format!("`{name}` is a variant of more than one branch"))
                        .with_code("E0223")
                        .with_primary(*span, "more than one enum this value can hold has this variant")
                        .with_fix(format!("write {spelled}"))
                        .with_why("a bare variant name is looked up in the enums the value can hold; when two have it, the enum says which [type.enums/PM8]");
                }
                match enum_name {
                    Some(enum_name) => {
                        let d = Diagnostic::error(format!("`{name}` is not a variant of `{enum_name}`"))
                            .with_code("E0223")
                            .with_primary(*span, format!("no `{enum_name}` variant is called this"));
                        let d = match suggestion {
                            Some(s) => d.with_fix(format!("did you mean `{s}`?")),
                            None => d.with_help(format!("`{enum_name}` has {}", variants.iter().map(|v| format!("`{v}`")).collect::<Vec<_>>().join(", "))),
                        };
                        d.with_why(why)
                    }
                    None => Diagnostic::error(format!("`{name}` names no variant or type here"))
                        .with_code("E0223")
                        .with_primary(*span, "neither a variant of this value nor a type")
                        .with_help(format!("name the variant with its enum, `Enum.{name}`, or bind with a lowercase name"))
                        .with_why(why),
                }
            }
            ElseBindingNotResult { name, span } => {
                Diagnostic::error(format!("`else as {}` has nothing to bind", name))
                    .with_code("E0397")
                    .with_primary(*span, "this test leaves no other value behind")
                    .with_help("test one member of a `T or E`: `if r is T as v { … } else as e { … }`")
                    .with_why("`else as e` binds what the test ruled out; that needs a result whose other members are still there [type.errors/ER22]")
            }
            RangeNotCountable { ty, span } if matches!(ty, rask_types::Type::F32 | rask_types::Type::F64) => {
                Diagnostic::error(format!("a `for` loop can't walk a range of `{}`", ty))
                    .with_code("E0945")
                    .with_primary(*span, "a float has no next value to step to")
                    .with_fix("say how far each step goes: `for x in (0.0..1.0).step(0.1)`, or make the bounds integers")
                    .with_why("a range steps from its start toward its end, which needs a type with a next value or a step [ctrl.ranges/R9]")
            }
            RangeNotCountable { ty, span } => {
                Diagnostic::error(format!("a range of `{}` doesn't count", ty))
                    .with_code("E0945")
                    .with_primary(*span, "a range's bounds have to be numbers or chars")
                    .with_help("to walk a list of values, write the list: `for s in [\"a\", \"b\"]`")
                    .with_why("a range steps from its start toward its end, which needs a type with a next value [ctrl.ranges]")
            }
            RepeatedBinding { name, span } => {
                Diagnostic::error(format!("`{}` is bound twice", name))
                    .with_code("E0218")
                    .with_primary(*span, format!("`{}` appears more than once in one arm's pattern", name))
                    .with_fix("rename one, or use `_` for a value you don't need")
                    .with_why("each name in one pattern holds one value; with two, the first could never be read")
            }

            BindingReachesNothing { why, span, .. } => {
                use crate::checker::DeadBinding::*;
                let (label, fix, why_text) = match why {
                    EitherSideOfOr => (
                        "bound on one side of `||`",
                        "test each case in its own branch, or bind with one pattern: `s is Circle(r) | Square(r)`",
                        "a binding carries across `&&`, never across `||`: when the other side is the one that held, this name has no value",
                    ),
                    UnderNot => (
                        "bound under `!`",
                        "drop the name and keep the test, e.g. `!(s is Circle)`",
                        "`!` flips the test, so the code that runs is the code where the name didn't bind",
                    ),
                    NotACondition => (
                        "nothing after this reads it",
                        "drop the name to keep the test (`a?`, `s is Circle`), or bind in an `if`: `if a? as v { … }`",
                        "a name bound by a test reaches the rest of its `&&` chain and the branch an `if`, `while` or match guard runs on it; here nothing follows",
                    ),
                };
                Diagnostic::error(self.to_string())
                    .with_code("E0220")
                    .with_primary(*span, label)
                    .with_fix(fix)
                    .with_why(why_text)
            }

            StaticCallOnValue { ty, method, span } => {
                Diagnostic::error(format!("`{}` is a static method of `{}`, called on a value", method, ty))
                    .with_code("E0946")
                    .with_primary(*span, format!("`{}` takes no `self`", method))
                    .with_fix(format!("call it through the type: `{}.{}(…)`", ty, method))
                    .with_why("a method without `self` doesn't receive the value it's called on, so calling it through one reads as if it used it [type.structs]")
            }
            InstanceCallOnType { ty, method, span } => {
                Diagnostic::error(format!("`{}` takes `self`, called on the type `{}`", method, ty))
                    .with_code("E0967")
                    .with_primary(*span, format!("`{}` needs a value of `{}` to run on", method, ty))
                    .with_fix(format!("call it on a value: `value.{}(…)`", method))
                    .with_why("a method with `self` works on one value, and a type names no value to hand it [type.structs, type.generics/GF7]")
            }
            ClosureTailNotReturned { found, span } => {
                Diagnostic::error("a closure with a `{ }` body returns only what `return` gives it".to_string())
                    .with_code("E0995")
                    .with_primary(*span, match found {
                        // A literal nothing settled: `{ 7 }` has no type yet.
                        rask_types::Type::Var(_) => "this value is the last statement, and nothing returns it".to_string(),
                        _ => format!("this `{}` is the last statement, and nothing returns it", found),
                    })
                    .with_fix("`return` it to give it back, or `let _ = …` to throw it away")
                    .with_why("an expression body is its own result; a block body is statements, like a function's, and leaves through `return` [mem.closures]")
            }
            IfWithoutElseValue { found, span } => {
                Diagnostic::error("an `if` without `else` has no value".to_string())
                    .with_code("E0947")
                    .with_primary(*span, format!("the then-branch gives a `{}`, and nothing says what the `if` is when the condition is false", found))
                    .with_fix("add the other branch: `if c { a } else { b }`")
                    .with_why("without `else` an `if` is a statement and is `void`; a value from one branch would be dropped [ctrl.flow/CF7]")
            }
            ExitInEnsure { what, span } => {
                Diagnostic::error(format!("`{}` can't leave an `ensure` block", what))
                    .with_code("E0944")
                    .with_primary(*span, "cleanup runs while the block is already leaving")
                    .with_help("decide the exit outside the `ensure`; inside, finish the cleanup and fall off the end")
                    .with_why("an `ensure` runs on the way out of its block, after the exit is chosen. Starting another exit from inside it would replace that one and skip the cleanup still to run [ctrl.ensure]")
            }
            EntrySignature { name, problem, span } => {
                Diagnostic::error(format!("entry point `{}` {}", name, problem))
                    .with_code("E0942")
                    .with_primary(*span, "the program starts here")
                    .with_fix("take no parameters and read the command line with `os.args()`; return nothing or `void or Error`")
                    .with_why("the runtime calls the entry point with nothing, and does nothing with a value it returns other than report an error [struct.targets/AR1]")
            }
            TupleArity { names, tuple, span } => {
                // Element types may still be open; the count is what matters.
                let len = match tuple { rask_types::Type::Tuple(e) => e.len(), _ => 0 };
                Diagnostic::error(format!("{} names for a tuple of {} values", names, len))
                    .with_code("E0943")
                    .with_primary(*span, format!("this tuple has {} values", len))
                    .with_fix(format!("write {} names, using `_` for the ones you don't need", len))
                    .with_why("a destructure names every position of the tuple, so nothing is dropped or left without a value by accident")
            }
            LiteralPatternOnBuiltType { ty, span } => {
                Diagnostic::error(format!("a literal can't be a pattern for `{}`", ty))
                    .with_code("E0974")
                    .with_primary(*span, format!("`{}` builds this value from the literal", ty))
                    .with_fix("compare in a guard: `_ if x == 0 => …`")
                    .with_why(format!("a `{ty}` written as a literal is built by its `from_literal` while compiling (type.primitives/L9), so its bits aren't the literal's, and a pattern only compares bits. `==` compares the built values"))
            }
            MethodNotForReceiver { ty, method, headers, span } => {
                let mut d = Diagnostic::error(format!("no method `{}` on `{}`", method, ty))
                    .with_code("E0981")
                    .with_primary(*span, "this receiver doesn't fit the block that declares it");
                for h in headers {
                    d = d.with_note(format!("`{}` is declared in `extend {}`", method, h));
                }
                d.with_why(format!(
                    "a method declared in an `extend` block whose header names a shape belongs \
                     only to receivers of that shape; `{ty}` isn't one (std.reflect/R5)"
                ))
            }
            AmbiguousConformanceCall { ty, method, candidates, span } => {
                let mut d = Diagnostic::error(format!("this `{}` call fits more than one of `{}`'s conformances", method, ty))
                    .with_code("E0973")
                    .with_primary(*span, "the arguments don't say which");
                for c in candidates {
                    d = d.with_note(format!("it fits `{}`", c));
                }
                d.with_fix("give the argument a type of its own: annotate the binding it comes from, or put a suffix on a literal")
                    .with_why(format!("`{ty}` has one `{method}` per conformance of the interface, and a call's arguments pick which (type.generics/GT7)"))
            }
            NoConformanceTakes { ty, method, args, candidates, span } => {
                let mut d = Diagnostic::error(format!("no `{}` on `{}` takes ({})", method, ty, args.join(", ")))
                    .with_code("E0972")
                    .with_primary(*span, "no conformance matches these arguments");
                for c in candidates {
                    d = d.with_note(format!("there is `{}`", c));
                }
                d.with_why(format!("`{ty}` has one `{method}` per conformance of the interface, and a call's arguments pick which (type.generics/GT7)"))
            }
            LiteralConversionNotComptime { ty, method, span } => {
                Diagnostic::error(format!("`{}.{}` builds literals, so it has to be a `comptime func`", ty, method))
                    .with_code("E0971")
                    .with_primary(*span, "runs at run time as written")
                    .with_fix(format!("comptime func {}(…)", method))
                    .with_why("a literal of a type that builds itself from literals is computed while compiling, so the program holds the constant and never runs the conversion (type.primitives/L9)")
            }
            FieldGivenTwice { ty, field, span } => {
                Diagnostic::error(format!("field `{}` of `{}` is given twice", field, ty))
                    .with_code("E0941")
                    .with_primary(*span, format!("`{}` already has a value", field))
                    .with_fix("drop one of them")
                    .with_why("each field takes exactly one value; with two, one of them is never stored")
            }
            PatternVariantMismatch { pattern, scrutinee, variants, namesake, span } => {
                let diag = Diagnostic::error(format!("pattern `{}` can't match a `{}`", pattern, scrutinee))
                    .with_code("E0954")
                    .with_why("a pattern is checked against the type of the value it matches; one naming another type's variant, or a variant that doesn't exist, would never match");
                if let Some(named) = namesake {
                    let scrutinee_shown = scrutinee.to_string();
                    if *named != scrutinee_shown {
                        // Two packages' types: the shown names already differ.
                        let variant = pattern.rsplit('.').next().unwrap_or(pattern);
                        return diag
                            .with_primary(*span, format!("this is `{}`, not `{}`", named, scrutinee_shown))
                            .with_fix(format!("name the matched type's variant: `{}.{}`", scrutinee_shown, variant));
                    }
                    return diag
                        .with_primary(*span, format!("this names a different type that is also called `{}`", scrutinee))
                        .with_fix(format!(
                            "two types are called `{}` here (usually the program's own and the standard \
                             library's); rename the program's so they stop sharing a name",
                            scrutinee
                        ));
                }
                if scrutinee.is_option() {
                    diag.with_primary(*span, format!("`{}` is an optional, not an enum", scrutinee))
                        .with_fix("bind the payload with `if x? as v { … }`, or test for it with `x?`")
                } else if variants.is_empty() {
                    diag.with_primary(*span, format!("`{}` isn't an enum, so it has no variants", scrutinee))
                } else {
                    let list = variants.iter().map(|v| format!("`{}`", v)).collect::<Vec<_>>().join(", ");
                    diag.with_primary(*span, format!("not a variant of `{}`", scrutinee))
                        .with_help(format!("`{}` has {}", scrutinee, list))
                }
            }
            TypePatternNotResult { ty_name, found, span } => {
                // Two shapes of the same mistake: a scrutinee that has no
                // branches at all, and one whose branches don't include this
                // type. The second reads badly under the first's wording.
                if matches!(found, crate::Type::Result { .. }) {
                    Diagnostic::error(format!(
                        "`{}` is not a branch of `{}` — this test can never be true",
                        ty_name, found
                    ))
                    .with_code("E0398")
                    .with_primary(*span, "not one of its branches")
                    .with_fix("name one of the branches, or drop the test")
                    .with_why("`is` dispatches on the branches the scrutinee actually has [type.errors/ER23]")
                } else {
                    Diagnostic::error(format!("`is {}` needs a two-branch scrutinee", ty_name))
                        .with_code("E0398")
                        .with_primary(*span, format!("found `{}`", found))
                        .with_fix("drop the test, or test a `T or E` or a `T?` — a plain value has only its own type, so the answer is already known")
                        .with_why("`is Type` picks one branch of a two-branch value [type.errors/ER23]")
                }
            }
            BadFieldAnnotation { attr, field, problem, fix, span } => {
                Diagnostic::error(format!("`@{}` on field `{}`: {}", attr, field, problem))
                    .with_code("E0376")
                    .with_primary(*span, format!("`@{}` here", attr))
                    .with_fix(fix.clone())
                    .with_why("a serialization annotation the compiler can't act on is worse than one it rejects — the wire format would differ from what the source says [std.encoding/E19, E21]")
            }

            UnimportedAnnotation { name, binding, span } => {
                Diagnostic::error(format!(
                    "`@{}` is not in scope — `{}` declares it, but `import {}` brings in the package, not its names",
                    name, binding, binding
                ))
                .with_code("E0228")
                .with_primary(*span, format!("`{}` here means `{}.{}`", name, binding, name))
                .with_fix(format!("@{}.{}", binding, name))
                .with_help(format!(
                    "or import the annotation by name: `import {}.{}` (structure.modules/IM1, type.annotations/AN5)",
                    binding, name
                ))
            }

            BadAnnotation { name, problem, fix, why, span } => {
                Diagnostic::error(format!("annotation `{}`: {}", name, problem))
                    .with_code("E0854")
                    .with_primary(*span, format!("`{}` here", name))
                    .with_fix(fix.clone())
                    .with_why(*why)
            }

            MutatePackageState { name, ty, span } => {
                Diagnostic::error(format!(
                    "`{}` is package-level state — writing to it needs a lock",
                    name,
                ))
                    .with_code("E0856")
                    .with_primary(*span, format!("this writes to a bare `const {}`", ty))
                    .with_fix(format!(
                        "hold it in a `Shared` — `const {n} = Shared.new(…)` — and write through `with {n}.write() as v {{ … }}`",
                        n = name,
                    ))
                    .with_help("a module-level `const` is one instance for the whole program, so every task reaches the same value. `Shared.new(…)` gives it a read-write lock, `Shared.mutex(…)` an exclusive one, and `Atomic` covers a single word. There is no `mut` at package level to reach for instead [structure.modules/PS3]")
                    .with_why("two tasks writing an unsynchronized collection is a data race, and it doesn't announce itself — a `Vec` hammered from two threads loses updates and corrupts the heap. Data races being impossible by construction is the safety property this rule holds up [structure.modules/PS2]")
            }

            UnknownAllowName { attr, name, suggestion, span } => {
                if *attr == "warn" {
                    // No warning is turned on from an attribute yet. The one
                    // opt-in that exists is about the whole build, so it's a flag.
                    let diag = Diagnostic::error(format!("`@warn({})` turns nothing on", name))
                        .with_code("E0855")
                        .with_primary(*span, format!("`@warn({})` on this declaration", name))
                        .with_why("no warning is switched on by `@warn` yet, so this would look like it worked and change nothing");
                    match suggestion {
                        Some(flag) => diag
                            .with_fix(format!("rask check <file> --warn {}", flag))
                            .with_help(format!("`{}` is about the whole build, so it's turned on from the command line", flag)),
                        None => diag
                            .with_fix("remove it".to_string())
                            .with_help(format!(
                                "the opt-in warnings that exist are turned on with `--warn`: {}",
                                rask_ast::allow_names::OPT_IN_WARNINGS.join(", ")
                            )),
                    }
                } else {
                    let diag = Diagnostic::error(format!("`@allow({})` names nothing", name))
                        .with_code("E0855")
                        .with_primary(*span, format!("`@allow({})` on this declaration", name))
                        .with_why("an `@allow` that matches nothing is silent, and silence is exactly what a correctly-suppressed warning looks like — so a typo here would hide itself forever");
                    match suggestion {
                        Some(s) => diag
                            .with_fix(format!("did you mean `@allow({})`?", s))
                            .with_help(format!("did you mean `@allow({})`?", s)),
                        None => diag
                            .with_fix("use a compiler warning name or a lint rule id".to_string())
                            .with_help(format!(
                                "`@allow` takes one warning name or one lint rule id. Known names: {}",
                                rask_ast::allow_names::all().collect::<Vec<_>>().join(", ")
                            )),
                    }
                }
            }

            HandleLiteral { ty, written_args, has_new, span } => {
                let full = if written_args.is_empty() {
                    ty.clone()
                } else {
                    format!("{}<{}>", ty, written_args.join(", "))
                };
                let fix = if *has_new {
                    format!("make one with `{full}.new()`")
                } else {
                    format!("make one with one of `{ty}`'s functions")
                };
                Diagnostic::error(format!("`{full}` can't be built from a literal"))
                    .with_code("E0418")
                    .with_primary(*span, format!("`{ty}` has no fields to fill in"))
                    .with_fix(fix)
                    .with_why(format!(
                        "`{ty}` is a handle to storage the runtime makes, so there's nothing for a literal to build"
                    ))
            }
            LegacyWrapperConstructor { name, span } => {
                let (what, fix) = match name.as_str() {
                    "Some" => (
                        "Option has no `Some` constructor — bare values auto-wrap at return/assignment",
                        "drop the wrapper: `return value` instead of `return Some(value)`",
                    ),
                    "Ok" => (
                        "Result has no `Ok` constructor — bare T values auto-wrap at return",
                        "drop the wrapper: `return value` instead of `return Ok(value)`",
                    ),
                    "Err" => (
                        "Result has no `Err` constructor — return the error value directly",
                        "drop the wrapper: `return MyError.Variant` instead of `return Err(MyError.Variant)`",
                    ),
                    _ => ("legacy wrapper constructor", "remove the wrapper"),
                };
                Diagnostic::error(format!("`{}(...)` isn't a constructor in Rask", name))
                    .with_code("E0348")
                    .with_primary(*span, format!("`{}` is not callable", name))
                    .with_help(fix)
                    .with_why(format!("{} [type.optionals/OPT2, type.errors/ER2]", what))
            }
            LegacyWrapperPattern { name, with_binding, span } => {
                let fix = match name.as_str() {
                    "Some" if *with_binding => "use the operator form: `if x? as v { ... }`, or `let v = x ?? return none` in guard position",
                    "Some" => "use the operator form: `if x? { ... }`, `x?`, or `x != none`",
                    "None" => "use `x == none` for the absent check",
                    "Ok" if *with_binding => "use the operator form: `if r? as v { ... }`, or a type pattern: `r is <T> as v else { ... }`",
                    "Ok" => "use `r?` for the present check",
                    "Err" if *with_binding => "use a type pattern: `if r is <ErrType> as e { ... }`, `match r { ... <ErrType> as e => ... }`",
                    "Err" => "use `r is <ErrType>` with the function's actual error type",
                    _ => "use the operator form or a type pattern",
                };
                Diagnostic::error(format!("`{}` is not a pattern name", name))
                    .with_code("E0350")
                    .with_primary(*span, format!("`{}` is not a pattern", name))
                    .with_help(fix)
                    .with_why("Option/Result have no Some/None/Ok/Err constructors or patterns — operators and type patterns cover all cases [type.optionals/OPT2, type.errors/ER2]")
            }
            InvalidCast { src_ty: source, dst_ty: target, target_name, class, span } => {
                use crate::InvalidCastClass as C;
                let n = target_name;
                let (label, why, fix) = match class {
                    C::Narrowing => (
                        format!("cannot narrow `{}` to `{}` with `as`", source, target),
                        "`as` only permits lossless widening — narrowing may lose data [type.primitives/CV2]",
                        Some(format!("x.to<{n}>()!   // asserts it fits\n  x.wrap<{n}>()   // wraps\n  x.clamp<{n}>()   // clamps", n = n)),
                    ),
                    C::SignReinterpret => (
                        format!("cannot reinterpret sign converting `{}` to `{}` with `as`", source, target),
                        "`as` only permits lossless widening — a negative value has no unsigned representation [type.primitives/CV3]",
                        Some(format!("x.to<{n}>()!   // asserts it fits\n  x.wrap<{n}>()   // bit-preserving\n  x.clamp<{n}>()   // clamps", n = n)),
                    ),
                    C::FloatToInt => (
                        format!("cannot convert float `{}` to integer `{}` with `as`", source, target),
                        "float-to-int loses the fraction and can overflow — `as` doesn't allow it [type.primitives/CV4]",
                        Some(format!("x.round<{n}>()!   // nearest\n  x.floor<{n}>()!   // toward -inf\n  x.ceil<{n}>()!   // toward +inf\n  x.to<{n}>()!   // only if there's no fraction", n = n)),
                    ),
                    C::FloatNarrowing => (
                        format!("cannot narrow `{}` to `{}` with `as`", source, target),
                        "`as` only permits lossless widening — narrowing a float loses precision [type.primitives/CV4]",
                        None,
                    ),
                    C::IntToFloat => (
                        format!("cannot convert `{}` to `{}` with `as`", source, target),
                        "an `as` cast promises nothing was lost, and this one can lose precision: past its mantissa a float lands on multiples of 2, then 4, then 128 [type.primitives/CV1]",
                        Some(format!("x.round<{n}>()   // nearest representable, ties to even", n = n)),
                    ),
                    C::IntToChar => (
                        format!("cannot convert `{}` to `char` with `as`", source),
                        "not every integer is a valid Unicode scalar value [type.primitives/CH5]",
                        Some("char.from_u32(n)   // returns char?".to_string()),
                    ),
                    C::Bool => (
                        "no conversion between `bool` and numeric types with `as`".to_string(),
                        "`bool` is not a number — there is no implicit int↔bool conversion [type.primitives/BL3]",
                        Some("n != 0   // int → bool\n  if b { 1 } else { 0 }   // bool → int".to_string()),
                    ),
                    C::Other => (
                        format!("cannot convert `{}` to `{}` with `as`", source, target),
                        "`as` only permits lossless widening [type.primitives/CV1]",
                        None,
                    ),
                };
                let mut diag = Diagnostic::error(label.clone())
                    .with_code("E0817")
                    .with_primary(*span, label)
                    .with_why(why);
                if let Some(fix) = fix {
                    diag = diag.with_fix(fix.clone()).with_help(format!("use an explicit conversion:\n  {}", fix));
                }
                diag
            }
            AsCastNotConvertible { src_ty, target_name, span } => {
                Diagnostic::error(format!(
                    "`as {}` reinterprets the bits — it doesn't convert",
                    target_name,
                ))
                    .with_code("E0838")
                    .with_primary(*span, format!("this is a `{}`", src_ty))
                    .with_fix(format!(
                        "to give a value a type, annotate the binding:\n                           let x: {t} = …\n\
                         to reinterpret on purpose, say so:\n                           unsafe {{ … as {t} }}",
                        t = target_name,
                    ))
                    .with_why(
                        "`as` converts between numbers and boxes an interface object \
                         (`as any Interface`); to any other target it is a bit \
                         reinterpretation, which is unsafe [type.primitives/CV1–CV4, \
                         mem.unsafe]",
                    )
            }
            EmbedFileUnreadable { path, reason, span } => {
                Diagnostic::error(format!("can't embed `{path}`"))
                    .with_code("E0801")
                    .with_primary(*span, reason.clone())
                    .with_why(
                        "`@embed_file` reads the file while compiling; its path is relative to the \
                         package root and stays inside it, and the file is at most 16 MB \
                         [ctrl.comptime/CT41, CT44]",
                    )
            }
            EmbedFileNeedsType { found, span } => {
                let label = match found {
                    Some(ty) => format!("this goes into `{ty}`, which is neither"),
                    None => "nothing here says whether it's text or bytes".to_string(),
                };
                let fix = "let data: string = @embed_file(\"…\")".to_string();
                Diagnostic::error("`@embed_file` needs a `string` or `Vec<u8>` slot")
                    .with_code("E0803")
                    .with_primary(*span, label)
                    .with_why(
                        "the file is text or bytes, and only the type of the place it goes says \
                         which [ctrl.comptime/CT42]",
                    )
                    .with_help(format!("give it a type:\n  {fix}\nor `Vec<u8>` for the raw bytes"))
            }
            EmbedFileNotUtf8 { path, offset, span } => {
                Diagnostic::error(format!("`{path}` isn't UTF-8, so it can't be a `string`"))
                    .with_code("E0804")
                    .with_primary(*span, format!("invalid UTF-8 at byte {offset}"))
                    .with_why("a `string` holds UTF-8 text [ctrl.comptime/CT42]")
                    .with_help("embed it as bytes: give the slot the type `Vec<u8>`")
            }
            TypeParamCast { param, could_be, target_name: n, span } => {
                let (label, why) = match could_be {
                    Some(ty) => (
                        format!("`{param}` could be `{ty}`, which `as` can't turn into `{n}` without loss"),
                        "`as` only permits lossless conversion, and in a generic function it has to be \
                         lossless for every type the bound lets in [type.primitives/CV1]",
                    ),
                    None => (
                        format!("`{param}` may not be a number, so `as {n}` has nothing to convert"),
                        "`as` converts between numbers; a bound of `Integer` or `Float` is what makes \
                         `{param}` one [type.primitives/CV1]",
                    ),
                };
                let fix = format!("x.to<{n}>()!   // asserts it fits");
                Diagnostic::error(label.clone())
                    .with_code("E0812")
                    .with_primary(*span, label)
                    .with_why(why.replace("{param}", param))
                    .with_help(format!("use an explicit conversion:\n  {fix}"))
                    .with_fix(fix)
            }
            InvalidConvert { message, span } => {
                Diagnostic::error(message.clone())
                    .with_code("E0818")
                    .with_primary(*span, "invalid conversion form")
                    .with_why("each conversion form names its data-loss behavior; the source and target kinds must match it [type.primitives/CV11–CV16]")
            }
            ArrayRepeatCount { span } => Diagnostic::error("the count of `[x; n]` isn't known at compile time")
                .with_code("E0984")
                .with_why("a fixed-size array's length is part of its type, so the count has to be a literal, a module `const` or a `comptime` parameter")
                .with_primary(*span, "known only when the program runs")
                .with_help("for a count known only at run time, push the elements into a `Vec`"),
            LaneCountMismatch { ty, lanes, found, span } => {
                Diagnostic::error(format!("`{}` has {} lanes, but the literal gives {}", ty, lanes, found))
                    .with_code("E0989")
                    .with_why("a lane vector's lane count is part of its type, and a literal fills every lane [type.simd/C1]")
                    .with_primary(*span, format!("{} values for {} lanes", found, lanes))
                    .with_help(format!("list {} values, or write `[x; {}]` to repeat one", lanes, lanes))
            }
            LaneCountInvalid { ty, lanes, span } => Diagnostic::error(format!("`{}` has {} lanes, which no vector can have", ty, lanes))
                .with_code("E1005")
                .with_why("a lane count is a power of two from 2 to 64, the widths vector hardware has [type.simd/T3]")
                .with_primary(*span, format!("this makes a vector of {} lanes", lanes))
                .with_help(format!(
                    "call it with a lane count of 2, 4, 8, 16, 32 or 64; for {} values, use the next power of two up and ignore the extra lanes",
                    lanes
                )),
            LaneTypeInvalid { ty, elem, span } => Diagnostic::error(format!("`{}` can't be a SIMD lane", elem))
                .with_code("E1007")
                .with_why(format!(
                    "a lane is a machine number or `bool`, one of {} [type.simd/T2]; `T: Numeric` lets more types into the generic body than a vector holds",
                    rask_ast::primitives::SIMD_ELEMS.join(", ")
                ))
                .with_primary(*span, format!("this makes `{}`", ty))
                .with_help("call it with one of those lane types; for other values, use an array or a `Vec`"),
            LaneIndexOutOfRange { ty, index, lanes, span } => Diagnostic::error(format!("`{}` has no lane {}", ty, index))
                .with_code("E1006")
                .with_why("an index known at compile time is checked against the lane count, which is part of the vector's type [type.simd/LA1]")
                .with_primary(*span, format!("lanes are numbered 0 to {}", lanes - 1)),
            ValueTooLarge { ty, bytes, span } => {
                let d = Diagnostic::error(format!("`{}` is too large for a value", ty))
                    .with_code("E0980")
                    .with_why("any value can land in a stack frame and a task's stack is 1 MiB, so one value holds at most 64 KiB");
                match bytes {
                    Some(bytes) => d
                        .with_primary(*span, format!("{} bytes", bytes))
                        .with_help("keep this many elements in a `Vec`, which holds them on the heap"),
                    None => d
                        .with_primary(*span, "its parts add up to over 64 KiB")
                        .with_help("keep the large parts on the heap, in a `Vec` or a `Heap`"),
                }
            }
            IntLiteralOutOfRange { literal, ty, min, max, span } => {
                let label = format!("`{}` doesn't fit in `{}`", literal, ty);
                Diagnostic::error(format!("integer literal `{}` is out of range for `{}`", literal, ty))
                    .with_code("E0825")
                    .with_primary(*span, label)
                    .with_why(format!(
                        "`{}` holds {} through {}{} — a literal outside that range would have to \
                         wrap, and nothing here wraps silently",
                        ty, min, max,
                        if matches!(ty, crate::Type::Usize | crate::Type::Isize) {
                            " on the target being built"
                        } else {
                            ""
                        },
                    ))
                    .with_help(format!(
                        "use a type that holds it, or convert at the use site:\n  \
                         x.wrap<{ty}>()   // wraps\n  x.clamp<{ty}>()   // clamps",
                        ty = ty,
                    ))
            }
            EqCancelled { ty, method, wanted_by, eq_at, owner, span } => {
                let fix = if let Some(owner) = owner {
                    format!(
                        "only `{owner}`, which declares `{ty}`, can give it a `{method}` that agrees with its `eq`; \
                         until it does, {}",
                        if *method == "hash" { format!("key on something `{ty}` holds that is Hashable") } else { "pass an order where one is needed: `sort_by(|a, b| …)`".to_string() }
                    )
                } else if *method == "hash" {
                    format!(
                        "declare a `hash` that agrees with this `eq`: values it calls equal must hash the same\n\n  \
                         {ty} implements Hashable {{\n      \
                         func hash(self) -> u64 {{ … }}\n  \
                         }}"
                    )
                } else {
                    format!(
                        "declare the order, agreeing with this `eq`: `compare` answers `Equal` exactly when `eq` says true\n\n  \
                         {ty} implements Comparable {{\n      \
                         func compare(self, other: {ty}) -> Ordering {{ … }}\n  \
                         }}\n\n\
                         For an order needed only here, pass one instead: `sort_by(|a, b| …)`"
                    )
                };
                let mut d = Diagnostic::error(format!("`{}` has no `{}`: its written `eq` cancelled the derived one", ty, method))
                    .with_code("E1010")
                    .with_primary(*span, wanted_by.clone());
                if eq_at.end > eq_at.start {
                    d = d.with_secondary(*eq_at, format!("this `eq` replaces the field-by-field one, so `{}` no longer gets one", ty));
                }
                d.with_fix(fix).with_why(format!(
                    "a derived `{}` reads every field, and this `eq` may not, so two values it calls equal could {} [type.generics/OC1, OC2]",
                    method,
                    if *method == "hash" { "hash differently and a Map would keep both as different keys" } else { "still sort as different" },
                ))
            }
            UnhashableKey { key, container, fix, span } => {
                use crate::KeyFix;
                let what = if container == "Set" { "Set value".to_string() } else { match container.as_str() { "Map" => "Map key".to_string(), c => format!("key of `{}`", c) } };
                let d = Diagnostic::error(format!("`{}` can't be a {}", key, what))
                    .with_code("E0834")
                    .with_primary(*span, format!("`{}` is not Hashable", key));
                match fix {
                    KeyFix::Float => {
                        let bits = if *key == crate::Type::F32 { 32 } else { 64 };
                        d.with_fix(format!(
                            "key on the bits — `x.to_bits()`, a `u{bits}` — or on a rounded integer if that is what the key means"
                        ))
                        .with_why(
                            "a Map key has to hash equal whenever it compares equal, and `NaN != NaN` breaks that — a NaN key can never be looked up again, and `-0.0` and `0.0` compare equal while their bits differ [type.generics/HA4]"
                                .to_string(),
                        )
                    }
                    KeyFix::NominalClause => d
                        .with_fix(format!(
                            "list it where the type is declared: `type {key} = … implements Equal, Hashable`"
                        ))
                        .with_why(
                            "a nominal newtype inherits exactly the interfaces its `implements` clause names — it deliberately doesn't pick up the wrapped type's, so a Map key has to be asked for [type.aliases/T11, type.generics/HA1]"
                                .to_string(),
                        ),
                    KeyFix::Boxed => d
                        .with_fix(format!(
                            "key on a concrete value: give the interface a method that returns one (`func key(self) -> string`) and use `{container}<string>`"
                        ))
                        .with_why(
                            "hashing and comparing a box would call its `eq`, which takes a `Self` the box has erased: two boxes can hold different types [type.interfaces/TR2]. Nothing can implement `Hashable` for an `any` box either [type.generics/XC1]"
                                .to_string(),
                        ),
                    KeyFix::ExtendBlock => d
                        .with_fix(format!(
                            "{key} implements Equal {{ func eq(self, other: {key}) -> bool {{ … }} }}\n  {key} implements Hashable {{ func hash(self) -> u64 {{ … }} }}"
                        ))
                        .with_why(
                            "a Map key has to hash equal whenever it compares equal. Auto-derive covers primitives and aggregates whose every field is itself Hashable; anything else says so with a declared conformance [type.generics/HA1, G1]"
                                .to_string(),
                        ),
                }
            }

            SharedCycle { owner, field, payload, path, span } => {
                let chain = std::iter::once(owner.clone())
                    .chain(path.iter().cloned())
                    .collect::<Vec<_>>()
                    .join(" → ");
                Diagnostic::error(format!(
                    "`{}.{}` is a `Shared` that can point back at `{}`",
                    owner, field, owner
                ))
                .with_code("E0925")
                .with_primary(*span, format!("`Shared<{}>` here can hold `{}` again: {}", payload, owner, chain))
                .with_fix(format!(
                    "put the `{}` values in a rack and share that: `Shared<Rack<{}>>`, with `Link<{}>?` for the edges",
                    owner, owner, owner
                ))
                .with_why(
                    "a `Shared` is refcounted. Two boxes holding each other keep both counts above \
                     zero after every outside name is gone, and nothing ever frees them. A rack owns \
                     its nodes, so a cycle of links costs nothing [mem.racks/RK1], and `delete` nulls \
                     the edges into a dead node [RK3]",
                )
            }

            LinearElementLost { container, method, elem, kind, span } => {
                use rask_ast::decl::ElementLoss as L;
                let rack = container == "Rack";
                let (label, why, fix) = match kind {
                    L::Copies => (
                        format!("`{}` would copy a `{}` out of this `{}`", method, elem, container),
                        format!(
                            "`{}` must be consumed exactly once, so there can't be a second one \
                             [mem.resource-types/RC5]",
                            elem
                        ),
                        if rack {
                            "look at a node where it lives (`with rack[n] as x { … }`), or take it \
                             out with `take(n)`"
                                .to_string()
                        } else {
                            "look at it where it lives — `with v[i] as x { … }`, `for x in v`, or \
                             `v.read(i, |x| …)` — or take it out with `remove(i)` or `pop()`"
                                .to_string()
                        },
                    ),
                    L::Stages => (
                        format!("`{}` would buffer changes to a `{}` of `{}`", method, container, elem),
                        format!(
                            "a buffer nobody applies drops the nodes recorded in it, and a staged \
                             delete drops one when it applies. `{}` must be consumed \
                             [mem.racks/RK23]",
                            elem
                        ),
                        "change this rack directly: `insert` to add a node, `take(n)` to get one \
                         back and consume it"
                            .to_string(),
                    ),
                    L::Drops => {
                        let what = if method == "=" {
                            "assigning over an element".to_string()
                        } else {
                            format!("`{}`", method)
                        };
                        (
                            format!("{} would drop a `{}` still in this `{}`", what, elem, container),
                            format!(
                                "`{}` must be consumed, and nothing consumes what {} throws away \
                                 [mem.resource-types/RC5]",
                                elem, what
                            ),
                            if method == "=" {
                                "take the old one out first and consume it: `let old = v.remove(i)`, \
                                 then `v.insert(i, new)`"
                                    .to_string()
                            } else if rack {
                                "take the node out and consume it: `rack.take(n)` hands it back, \
                                 and `rack.consume(|take x| …)` hands back all of them"
                                    .to_string()
                            } else {
                                "take each one out and consume it: `while v.pop()? as x { … }`, or \
                                 `v.consume(|take x| …)` for all of them"
                                    .to_string()
                            },
                        )
                    }
                };
                Diagnostic::error(label.clone())
                    .with_code("E0823")
                    .with_primary(*span, label)
                    .with_why(why)
                    .with_fix(fix)
            }
            IndexTypeMismatch { container, found, kind, span } => {
                use crate::IndexErrorKind as K;
                let (label, why, fix) = match kind {
                    K::ExpectedInteger => (
                        format!("cannot index `{}` with `{}`", container, found),
                        "position-indexed containers take an integer index — any integer width, range-checked as a value [std.collections/V1]".to_string(),
                        None,
                    ),
                    K::ExpectedKey(key) => (
                        format!("cannot index `{}` with `{}`", container, found),
                        format!("a map is indexed by its key type `{}` [std.collections/K1]", key),
                        None,
                    ),
                    K::NotSliceable => (
                        format!("cannot slice `{}` with a range", container),
                        "a range index reads a run of positions, and a map has none — it is keyed [std.collections/V1]".to_string(),
                        None,
                    ),
                    K::NotIndexed => (
                        format!("cannot index `{}`", container),
                        "a rack isn't indexed: its nodes are reached through their links, \
                         and a link reads like its node, so `h.field` is the node's field \
                         [mem.racks/RK2]"
                            .to_string(),
                        Some("read or write through the link: `h.field = value`".to_string()),
                    ),
                    K::NotCuttable => (
                        format!("cannot cut `{}` with a range", container),
                        "a range index gives part of a run of elements, and only a `Vec<T>`, a \
                         fixed array, a `[T]` or a string is one [type.arrays/AR1, type.operators/IX4]"
                            .to_string(),
                        None,
                    ),
                    K::NotPositioned => (
                        format!("`{}` has no positions to index", container),
                        "a sequence yields its elements one at a time as it runs, so nothing \
                         is stored at a position until something drives it — two positions at \
                         once is what `zip` and indexing both need, and a push source can't \
                         hold one [type.sequence/SEQ39]"
                            .to_string(),
                        Some("materialize it first: `seq.to_vec()[i]`".to_string()),
                    ),
                    K::NoIndex { underlying: Some(under) } => (
                        format!("cannot index `{}`", container),
                        format!(
                            "`{}` is its own type, not a `{}`: a nominal type keeps none of its \
                             underlying type's operators, `[…]` included [type.aliases/T10]",
                            container, under
                        ),
                        Some("index the value inside: `x.value[i]`".to_string()),
                    ),
                    K::NoIndex { underlying: None } => (
                        format!("cannot index `{}`", container),
                        "`[…]` reads a position of a `Vec`, an array, a string or `bytes`, \
                         or a key of a `Map`; nothing else has an index [type.operators/IX1]"
                            .to_string(),
                        None,
                    ),
                };
                let mut diag = Diagnostic::error(label.clone())
                    .with_code("E0819")
                    .with_primary(*span, label)
                    .with_why(why);
                if let Some(fix) = fix {
                    // `with_fix`, not `with_help`: this is the fix line, and
                    // help doesn't render here — the pool case has been
                    // carrying an invisible `let h = pool.insert(value)` all
                    // along.
                    diag = diag.with_fix(fix);
                }
                diag
            }
            ResourceArray { array, within, span } => {
                let elem = match array {
                    crate::Type::Array { elem, .. } => elem.to_string(),
                    other => other.to_string(),
                };
                let (title, label) = match within {
                    Some(w) => (
                        format!("`{}` holds a `{}`, whose values must be consumed", w, array),
                        format!("nothing can take a `{}` out of the array in `{}` to consume it", elem, w),
                    ),
                    None => (
                        format!("`{}` holds values that must be consumed", array),
                        format!("nothing can take a `{}` out of this array to consume it", elem),
                    ),
                };
                Diagnostic::error(title)
                    .with_code("E0860")
                    .with_primary(*span, label)
                    .with_why(
                        "an array's elements can't be moved out one at a time, and there are no \
                         destructors, so the array could only be dropped whole, losing what it \
                         holds [mem.resource-types/RC6]"
                            .to_string(),
                    )
                    .with_fix(format!(
                        "hold them in a `Vec<{0}>`, which says how each one is consumed: \
                         `let v: Vec<{0}> = […]` then `ensure v.consume(|take x| …)`",
                        elem
                    ))
            }
            FixedArrayGrowth { method, array, span } => {
                let (elem, len) = match array {
                    crate::Type::Array { elem, len } => (elem.to_string(), len.to_string()),
                    other => (other.to_string(), "0".to_string()),
                };
                let label = format!("`{}` doesn't exist on a fixed array", method);
                Diagnostic::error(label.clone())
                    .with_code("E0843")
                    .with_primary(
                        *span,
                        format!("`[{}; {}]` always holds {} element{}",
                            elem, len, len, if len == "1" { "" } else { "s" }),
                    )
                    .with_fix(format!(
                        "let it grow: `mut a: Vec<{}> = […]` — the same literal builds one",
                        elem
                    ))
                    .with_why(
                        "a fixed array's length is part of its type, and its storage is exactly that wide — there is nowhere for another element to go [std.collections/V1]"
                            .to_string(),
                    )
            }
        }
    }
}

