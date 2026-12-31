// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! How the ownership checker's errors read to the user.

use rask_ast::Span;
use crate::check::RevokedBy;
use rask_diagnostics::{Diagnostic, ToDiagnostic};

/// Using a `Link<T>` after its node was, or may have been, deleted.
///
/// The move checker is what proves this, but nothing moved: `delete` freed the
/// node, so every name for it is dead. Saying "moved" here would be wrong, and
/// the generic advice — "add `.clone()`" — would hand back a second dead pointer.
///
/// A revoked link died without being what the delete named: a `clear`, a
/// `deleting` call, or a possible alias of the node a delete did name. Its
/// node may be alive, so "was deleted here" would be a claim about a node the
/// code never deleted. A link whose rack moved to another task names a node
/// that lives on over there. One error each way, so one code.
fn link_deleted_diagnostic(
    name: &str,
    deleted_at: rask_ast::Span,
    use_span: rask_ast::Span,
    maybe: bool,
    reason: &crate::check::error::MoveReason,
) -> Diagnostic {
    use crate::check::error::MoveReason;
    if matches!(reason, MoveReason::LinkRackLeft) {
        let primary = if maybe {
            format!("`{}` is dead on at least one path reaching here", name)
        } else {
            format!("`{}` can't be followed from here on", name)
        };
        return Diagnostic::error(format!("`{}` points into a rack that moved to another task", name))
            .with_code("E0328")
            .with_primary(use_span, primary)
            .with_secondary(deleted_at, format!("the rack `{}` points into leaves this task here", name))
            .with_fix("read what you need before the rack moves, or do the work inside the task that gets it")
            .with_why("a rack that moves to another task takes its nodes along and cuts its links to everything left behind. The other task may delete the node at any time, so a local link left here would be a pointer nobody keeps alive. A `Link<T>?` field is set to none at the move");
    }
    if matches!(reason, MoveReason::LinkRackOutOfScope) {
        let primary = if maybe {
            format!("`{}` is dead on at least one path reaching here", name)
        } else {
            format!("`{}` names a freed node", name)
        };
        return Diagnostic::error(format!("`{}` points into a rack that went out of scope — use after free", name))
            .with_code("E0328")
            .with_primary(use_span, primary)
            .with_secondary(
                deleted_at,
                format!("the rack `{}` points into is held here, and freed with every node in it where this variable's block ends", name),
            )
            .with_fix("read what you need inside that block, or declare the rack where it outlives the last read")
            .with_why("a rack owns its nodes, so freeing it frees them all, and a link into it would point at freed memory [mem.racks/RK9]");
    }
    if matches!(reason, MoveReason::LinkElementFreed) {
        let primary = if maybe {
            format!("`{}` may be dead on at least one path reaching here", name)
        } else {
            format!("`{}` may name a freed node", name)
        };
        return Diagnostic::error(format!("`{}` may point into a rack that was freed — possible use after free", name))
            .with_code("E0328")
            .with_primary(use_span, primary)
            .with_secondary(
                deleted_at,
                format!(
                    "this frees an element of the container the rack `{}` points into was moved into, and it may be that rack",
                    name
                ),
            )
            .with_fix("read what you need before the element is replaced, or keep the rack out of the container until the last read")
            .with_why("a rack owns its nodes, so freeing it frees them all. Where a rack moved into a vector sits is followed through pushes, pops, and inserts, removes and writes at constant indexes; past any other call, or at an index known only at run time, it may be the element freed [mem.racks/RK9]");
    }
    if matches!(reason, MoveReason::LinkOwnerDeleted) {
        let primary = if maybe {
            format!("`{}` is dead on at least one path reaching here", name)
        } else {
            format!("`{}` names a freed node", name)
        };
        return Diagnostic::error(format!("`{}` points into a rack that lived in a deleted node — use after free", name))
            .with_code("E0328")
            .with_primary(use_span, primary)
            .with_secondary(deleted_at, format!("this deletes the node holding the rack `{}` points into, and the rack goes with it", name))
            .with_fix("read what you need before the delete, or take the node out with `take` to keep its racks")
            .with_why("a node owns the racks in its fields, so deleting it frees them and every node in them, and a link into one would point at freed memory [mem.racks/RK9]");
    }
    if matches!(reason, MoveReason::LinkRackFreed) {
        let primary = if maybe {
            format!("`{}` is dead on at least one path reaching here", name)
        } else {
            format!("`{}` names a freed node", name)
        };
        return Diagnostic::error(format!("`{}` points into a rack that was freed — use after free", name))
            .with_code("E0328")
            .with_primary(use_span, primary)
            .with_secondary(deleted_at, format!("the rack `{}` points into is freed here, with every node in it", name))
            .with_fix("read what you need before the rack goes, or keep the rack alive until the last read")
            .with_why("a rack owns its nodes, so freeing it frees them all, and a link into it would point at freed memory [mem.racks/RK9]");
    }
    let revoked = matches!(reason, MoveReason::LinkRevoked(_));
    let headline = if maybe || revoked {
        format!("`{}` may name a deleted node — possible use after free", name)
    } else {
        format!("`{}` names a deleted node — this is a use after free", name)
    };
    let primary = if maybe {
        format!("`{}` is dead on at least one path reaching here", name)
    } else if revoked {
        format!("`{}` may point at freed memory from here on", name)
    } else {
        format!("`{}` points at freed memory from here on", name)
    };
    let d = Diagnostic::error(headline).with_code("E0328").with_primary(use_span, primary);
    if let MoveReason::LinkRevoked(Some(RevokedBy::SecondDelete { first })) = reason {
        return d
            .with_secondary(deleted_at, format!("`{}` may name the same node as `{}`, so `{}` dies here", first, name, name))
            .with_fix(format!("delete both with one call on that rack, `delete_all([{}, {}])`; a node named twice is deleted once", first, name))
            .with_why("two links the body can't tell apart may name one node, and a second `delete` of it would free it twice [mem.racks/RK25]");
    }
    if let MoveReason::LinkRevoked(Some(RevokedBy::Rewritten { link, at, closure, deleted })) = reason {
        let whose = if *deleted { format!("`{}`'s too", name) } else { "the deleted one too".to_string() };
        let by = if *closure {
            format!("this closure assigns `{}`, so after a call to it `{}` may name any node, {}", link, link, whose)
        } else {
            format!("this call may write `{}`, so after it `{}` may name any node, {}", link, link, whose)
        };
        let gone = if *deleted {
            format!("this deletes whatever `{}` names now, so `{}` dies here", link, name)
        } else {
            format!("this deletes a node `{}` may name now, so `{}` dies here", name, name)
        };
        return d
            .with_secondary(*at, by)
            .with_secondary(deleted_at, gone)
            .with_fix(if *deleted {
                format!("read `{}` before the delete, or delete through a link no call or closure writes", name)
            } else {
                format!("read `{}` before the delete, or find its node again after it", name)
            })
            .with_why("a link written by a call or a closure no longer traces to the `insert` it came from, so the compiler can't tell it from the other links into that rack [mem.racks/RK5]");
    }
    if revoked {
        return d
            .with_secondary(deleted_at, format!("this can delete the node `{}` names, so `{}` dies here", name, name))
            .with_fix("find the node again after this line, or keep the link in a `Link<T>?` field")
            .with_why("a delete that can't say which nodes went leaves no local link into that rack trustworthy after it. A field can survive, because the rack nulls it if its node went and the `?` makes you check");
    }
    d.with_secondary(deleted_at, format!("the node `{}` names was deleted here", name))
        .with_help("read what you need before the delete, or keep the reference in a field so the rack can null it")
        .with_fix("move the reads above the delete, or keep the link in a `Link<T>?` field")
        .with_why("a `Link<T>` is a pointer to a node, and `delete` frees the node — so every name for it dies at once. A field can survive, because the rack nulls it and the `?` makes you check; a local can't be reached by the rack, so the compiler proves here that you never follow one")
}

impl ToDiagnostic for crate::check::error::OwnershipError {
    fn to_diagnostic(&self) -> Diagnostic {
        use crate::check::error::OwnershipErrorKind::*;
        use crate::check::error::{ClosureEscape, EnsureHold, Limiter};

        match &self.kind {
            CarriesUncloneable { captured, ty } => Diagnostic::error(format!(
                "this closure carries `{captured}`, and `{ty}` can't be cloned"
            ))
            .with_code("E0976")
            .with_primary(self.span, format!("carries `{captured}`"))
            .with_help(format!("put `{captured}` in a `Shared` and capture that; a `Shared` clones as a second reference"))
            .with_why("every closure can be cloned, and cloning one clones what it carries, so a closure may only carry Cloneable values [mem.closures/CV4]"),

            TaskCapturesBorrow { name, lender } => {
                use crate::check::Loaner;
                let (owner, help) = match lender {
                    Loaner::Caller => (
                        "the caller's, and the task may run after they free it".to_string(),
                        format!("take it: `take {name}: …` in the signature moves it into the task; or clone what the task needs before the spawn; or join the task in this block so it borrows"),
                    ),
                    Loaner::Part(from) => (
                        format!("part of `{from}`, which the caller lent, and the task may run after they free it"),
                        format!("take the whole value: `take {from}: …` in the signature lets the task own its part; or clone what the task needs before the spawn; or join the task in this block so it borrows"),
                    ),
                    Loaner::Loop(from) => (
                        format!("an element `{from}` still holds, and the task may run after `{from}` is freed"),
                        format!("clone it for the task (`let mine = {name}.clone()` before the spawn); or walk `{from}.take_all()` so the loop owns each item; or join the task inside the loop so it borrows"),
                    ),
                    Loaner::With(from) => (
                        format!("inside `{from}`, and the task may run after the block lets go of it"),
                        format!("clone what the task needs before the spawn; or join the task inside the block so it borrows"),
                    ),
                };
                Diagnostic::error(format!("a task that outlives this block reads `{name}`, which is only borrowed"))
                    .with_code("E0982")
                    .with_primary(self.span, format!("`{name}` is {owner}"))
                    .with_help(help)
                    .with_why("a task whose handle leaves the block that spawned it carries what it names, and a borrow isn't this block's to carry [conc.async/S5]")
            }

            TaskBorrowInGenericInstance { chain, name, lender, type_arg, read_at } => {
                use crate::check::Loaner;
                let func = chain.last().map(String::as_str).unwrap_or("?");
                let via = if chain.len() > 1 {
                    format!(" (reached through {})", chain.iter().map(|c| format!("`{}`", c)).collect::<Vec<_>>().join(" → "))
                } else {
                    String::new()
                };
                let whose = match lender {
                    Loaner::Caller => "the caller's".to_string(),
                    Loaner::Part(from) => format!("part of `{from}`, the caller's"),
                    Loaner::Loop(from) => format!("an element `{from}` still holds"),
                    Loaner::With(from) => format!("borrowed inside `{from}`"),
                };
                Diagnostic::error(format!(
                    "a task in `{func}` outlives its block and reads `{name}`, which is only borrowed and here a `{type_arg}`"
                ))
                .with_code("E0983")
                .with_primary(self.span, format!("this call makes `{name}` a `{type_arg}`{via}"))
                .with_secondary(*read_at, format!("`{name}` is {whose}, and the task may run after it's freed"))
                .with_help(format!(
                    "take it in `{func}` (`take {name}: …`) so the task owns it, or join the task in the block that spawns it, or bound the parameter `Copy`"
                ))
                .with_why("a task whose handle leaves the block that spawned it carries what it names. A Copy value is copied in; anything else would be freed twice, and a generic body is asked for each type it's called with [conc.async/S5, type.generics/G6]")
            }

            UseAfterMove { name, moved_at, reason } | UseAfterMaybeMove { name, moved_at, reason }
                if reason.ends_link() =>
            {
                let maybe = matches!(&self.kind, UseAfterMaybeMove { .. });
                link_deleted_diagnostic(name, *moved_at, self.span, maybe, reason)
            }

            LinkReaderDead { reader, link, deleted_at, maybe, reason } => {
                let d = link_deleted_diagnostic(link, *deleted_at, self.span, *maybe, reason);
                match reader {
                    crate::check::LinkReader::Closure { name: closure, view: None } => {
                        d.with_note(format!("`{closure}` captured `{link}`, so calling `{closure}` follows it"))
                    }
                    crate::check::LinkReader::Closure { name: closure, view: Some((view, path)) } => d
                        .with_note(format!(
                            "`{closure}` captured `{view}`, which views `{path}` where it sits in the node, so calling `{closure}` reads that node"
                        ))
                        .with_fix(format!("bind a copy that outlives the node: `let {view} = {path}.clone()`")),
                    crate::check::LinkReader::Holder { name } => d.with_note(format!(
                        "`{name}` holds a closure that may have captured `{link}`, so calling it may follow `{link}`"
                    )),
                    crate::check::LinkReader::Callee { name } => d
                        .with_note(format!("this call is also handed a closure that may delete `{name}`'s node, and it may run that closure and then read `{name}`"))
                        .with_fix(format!("delete after the call returns, or let the closure reach the node itself instead of also passing `{name}`")),
                    crate::check::LinkReader::View { name, path } => d
                        .with_note(format!("`{name}` views `{path}` where it sits in the node, so reading `{name}` reads that node"))
                        .with_fix(format!("bind a copy that outlives the node: `let {name} = {path}.clone()`")),
                }
            }

            MutableCaptureConflict { name, holder, captured_at, second_closure, lent_by_call } => {
                let primary = if *second_closure {
                    format!("`{}` can't be captured again while `{}` holds it", name, holder)
                } else {
                    format!("`{}` is reached here, and `{}` is still holding it", name, holder)
                };
                Diagnostic::error(format!(
                    "`{}` is already captured for writing by `{}`",
                    name, holder
                ))
                .with_code("E0878")
                .with_primary(self.span, primary)
                .with_secondary(
                    *captured_at,
                    if *lent_by_call {
                        format!("`{}` was lent `{}` for writing here, so it holds it exclusively", holder, name)
                    } else {
                        format!("`{}` writes `{}`, so it holds it exclusively", holder, name)
                    },
                )
                .with_fix(if name.contains('.') {
                    format!(
                        "move this below `{h}`'s last call, or make the field a box \
                         both can share, `Shared<…>`, and write it with \
                         `with {n}.write() as v {{ … }}` in each closure",
                        h = holder, n = name
                    )
                } else {
                    format!(
                        "move this below `{h}`'s last call, or put the variable in a box \
                         both can share: `let {n} = Shared.new(…)`, then \
                         `with {n}.write() as v {{ … }}` in each closure",
                        h = holder, n = name
                    )
                })
                .with_why(
                    "a closure that writes a captured variable holds the only \
                     name for it while it lives — that is what makes the write \
                     safe without a lock. A second closure, or a read in \
                     between two calls, is a second name for the same storage, \
                     and which of them wins depends on the order they run in. \
                     The capture ends at the closure's last use, so reading the \
                     variable after that is fine — seeing the mutations is the \
                     point [mem.closures/MC2, MC4]"
                        .to_string(),
                )
            }

            HeapDropLoses { ty } => Diagnostic::error(format!("dropping this `Heap` would lose the `{ty}` in it"))
                .with_code("E1027")
                .with_primary(self.span, format!("the box still holds a `{ty}` here, on at least one path"))
                .with_fix("move it out first and consume it: `mut c = *h`, then `drop(h)` frees the empty box")
                .with_why(format!(
                    "`{ty}` must be consumed, and there are no destructors: freeing the box can't consume what it holds [mem.resource-types/RC5]"
                )),

            BoxTakenFromPart { path, root } => {
                let copy = if path.starts_with('*') { format!("({path}).clone()") } else { format!("{path}.clone()") };
                Diagnostic::error(format!("`{path}` can't move out: the box belongs to `{root}`"))
                    .with_code("E0807")
                    .with_primary(self.span, format!("this takes what's in a box `{root}` holds, and leaves the box empty"))
                    .with_note(format!(
                        "a box inside `{root}` gives its payload up only to a write over the place that \
                         holds it, as `cur = *next` does walking a list"
                    ))
                    .with_fix(format!("copy the payload with `{copy}`"))
                    .with_why(
                        "the box stays in the value that holds it, and that value frees it, and what it \
                         holds, with itself. Writing over the place that holds the box takes the empty \
                         box away in the same step; anything else leaves a hole in the value \
                         [mem.heap/HP3, mem.ownership/O12, O14]"
                            .to_string(),
                    )
            }

            MutableFieldView { binding, path, field_ty, root, kept: Some(kept) } => {
                use crate::check::error::KeptWhole;
                // `mut body = req.body` takes the field; `req` was lent.
                let fix = match kept {
                    KeptWhole::Mutate => format!(
                        "assign `{path}` a new value in the same block, before anything \
                         else runs (`{path} = …`), or take a separate value with \
                         `mut {binding} = {path}.clone()`"
                    ),
                    _ => format!(
                        "work through the field (`{path}.push(…)`), or take a separate value \
                         with `mut {binding} = {path}.clone()`"
                    ),
                };
                let mut d = Diagnostic::error(format!("`{binding}` can't take `{path}` out of `{root}`"))
                    .with_code("E0873")
                    .with_primary(self.span, format!("`mut` takes the `{field_ty}` out of `{root}`"));
                let note = match kept {
                    KeptWhole::Mutate => Some(format!(
                        "`{root}` is a `mutate` parameter: the caller gets it back whole, \
                         so `{path}` has to be back in place before anything could return"
                    )),
                    _ => kept_whole_note(kept, root, path),
                };
                if let Some(note) = note {
                    d = d.with_note(note);
                }
                d.with_fix(fix).with_why(
                    "a `mut` binding of a field owns what it reads, so the field leaves \
                     the value until it's assigned again. A value this function was lent \
                     goes back whole, so nothing can leave it \
                     [mem.ownership/O12, O14]"
                        .to_string(),
                )
            }

            MutableFieldView { binding, path, field_ty, .. } => {
                // `*n.push(…)` would push to `n` and read the result.
                let place = if path.starts_with('*') { format!("({path})") } else { path.clone() };
                Diagnostic::error(format!(
                    "`{}` and `{}` would be the same `{}`, both writable",
                    binding, path, field_ty
                ))
                .with_code("E0873")
                .with_primary(self.span, "a field read is a view, not a copy")
                .with_fix(format!(
                    "work through the field — `{}.push(…)` reaches the same storage \
                     without a second name — or ask for a separate value with \
                     `mut {} = {}.clone()`",
                    place, binding, place
                ))
                .with_why(
                    "reading a field gives a view that lives until the block ends, \
                     and a read-only one sits happily beside the source. `mut` asks \
                     for exclusive access instead, and a plain binding can't say for \
                     how long — so both names stay live and a write through either \
                     is a write through both [mem.borrowing/S1, S5]"
                        .to_string(),
                )
            }

            FieldViewStored { into, path, root, field_ty, bound, kept, owed } => {
                use crate::check::error::{KeptWhole, Sink};
                // The value as written at the store: the field read, or the
                // name that holds the view.
                let shown = bound.as_ref().map(|(n, _)| n.as_str()).unwrap_or(path);
                let (headline, owner) = match into {
                    Sink::Return => (
                        format!("returning `{}` would give it a second owner", path),
                        "the caller".to_string(),
                    ),
                    Sink::Place { place: target, .. } => (
                        format!("`{}` and `{}` would be the same `{}`", target, path, field_ty),
                        format!("`{}`", target),
                    ),
                    Sink::StructField { ty, field } => (
                        format!("the new `{}` would share its `{}` with `{}`", ty, field, path),
                        format!("the new `{}`", ty),
                    ),
                    Sink::Element => (
                        format!("`{}` stored in a tuple or array would get a second owner", path),
                        "the tuple or array".to_string(),
                    ),
                    Sink::Payload { variant } => (
                        format!("`{}` would share its payload with `{}`", variant, path),
                        format!("`{}`", variant),
                    ),
                    Sink::Heap => (
                        format!("`Heap({})` would be a second owner of `{}`", shown, path),
                        "the `Heap`".to_string(),
                    ),
                    Sink::TakeArg { callee } => (
                        format!("`{}` takes `{}`, which `{}` still holds", callee, path, root),
                        format!("`{}`", callee),
                    ),
                    Sink::Closure => (
                        format!("the closure would carry `{}`, which `{}` still holds", shown, root),
                        "the closure".to_string(),
                    ),
                    Sink::Boxed { interface } => (
                        format!("boxing `{}` as `any {}` moves it, but `{}` still holds it", path, interface, root),
                        format!("the `any {}` box", interface),
                    ),
                    Sink::WithValue { binding } => (
                        format!("the `with` block would hand out `{}`, which ends with `{}`", path, binding),
                        "the block's result".to_string(),
                    ),
                };
                // Why `root` can't give the field up, as a note, and what to
                // do about it when that beats a clone.
                let field = path.rsplit('.').next().unwrap_or(path);
                // A payload that has to be consumed can't be cloned, and
                // moved out it leaves a box that can't be dropped: it belongs
                // somewhere that hands it back, whoever holds the box.
                let kept = match (kept, owed) {
                    (Some(KeptWhole::Heap), Some(ty)) => Some(KeptWhole::HeapResource { ty: ty.clone() }),
                    (kept, _) => kept.clone(),
                };
                let kept_note = kept.as_ref().and_then(|k| kept_whole_note(k, root, path));
                let kept_fix = owed.as_ref().map(|ty| {
                    let opt = if ty.contains(' ') { format!("({ty})?") } else { format!("{ty}?") };
                    format!("keep the `{ty}` in a `{opt}`, a `Vec` or a `Rack` instead of a `Heap`")
                });
                let kept_fix = kept_fix.or_else(|| matches!(kept, Some(KeptWhole::Mutate)).then(|| {
                    // A destructure's names are views a refill would
                    // free, so the swap always binds with its own `let`.
                    // A payload (`State.Running(job)`) has no field to
                    // swap into: a copy is the way out.
                    let name = bound.as_ref().map(|(n, _)| n.as_str()).unwrap_or(field);
                    if name == path.as_str() {
                        format!("hand on a copy: `{name}.clone()`")
                    } else {
                        format!("swap a replacement in: `let {name} = {path}`, then `{path} = …`, and hand on `{name}`")
                    }
                }));
                // `*hb.clone()` clones the box, not what it holds.
                let copy = if path.starts_with('*') { format!("({path}).clone()") } else { format!("{path}.clone()") };
                // A `Heap` payload leaves its box by a move, and a resource
                // has no clone: `mut c = *hc` is the way out either way.
                let heap_fix = (matches!(kept, Some(KeptWhole::Heap)) && *path == format!("*{root}")).then(|| {
                    let name = bound.as_ref().map(|(n, _)| n.as_str()).filter(|n| *n != path.as_str()).unwrap_or("x");
                    format!("move it out of the box: `mut {name} = {path}`")
                });
                let fix = kept_fix.or(heap_fix).unwrap_or_else(|| match bound {
                    Some((name, _)) if name == path => format!("hand on a copy: `{name}.clone()`"),
                    Some((name, _)) => format!("bind a separate value: `let {name} = {copy}`"),
                    None => match into {
                        Sink::Place { place: target, .. } => format!("store a separate value: `{target} = {copy}`"),
                        _ => format!("use a separate value: `{copy}`"),
                    },
                });
                let mut d = Diagnostic::error(headline)
                    .with_code("E0909")
                    .with_primary(
                        self.span,
                        match bound {
                            Some((name, _)) if name == path => format!("`{}` reads what `{}` holds, not a copy", name, root),
                            Some((name, _)) => format!("`{}` is a view of `{}`, not a copy", name, path),
                            None => "a field read is a view, not a copy".to_string(),
                        },
                    );
                if let Some((name, at)) = bound {
                    let from = if name == path { root } else { path };
                    d = d.with_secondary(*at, format!("`{}` views `{}` from here", name, from));
                }
                if let Some(note) = kept_note {
                    d = d.with_note(note);
                }
                d.with_fix(fix).with_why(format!(
                    "reading a field gives a view of storage `{}` still holds, \
                     and {} would own it too: one value with two owners, so a \
                     write through either changes both and each frees it \
                     [mem.borrowing/S1, S3]",
                    root,
                    owner
                ))
            }

            BorrowedFieldEscapes { path, root, field_ty, declared_at, is_mutate, of_closure } => {
                let mode = if *is_mutate { "`mutate` borrow" } else { "borrow" };
                let fix = if *of_closure {
                    format!(
                        "return a copy — `{}.clone()` — or take the parameter: `|take {}: …|`",
                        path, root
                    )
                } else {
                    format!(
                        "return a copy — `{}.clone()` — or take the {}: `{}`, \
                         so the call site shows the value going",
                        path,
                        if root == "self" { "receiver" } else { "parameter" },
                        if root == "self" { "take self".to_string() } else { format!("take {}: …", root) }
                    )
                };
                Diagnostic::error(format!(
                    "`{}` belongs to the caller — returning it hands out a second name for it",
                    path
                ))
                .with_code("E0872")
                .with_primary(self.span, match field_ty {
                    Some(t) => format!("`{}` isn't Copy, so this is a view, not a copy", t),
                    None => "this isn't Copy, so it is a view, not a copy".to_string(),
                })
                .with_secondary(*declared_at, format!("`{}` is a {} — the caller keeps it", root, mode))
                .with_fix(fix)
                .with_why(
                    "a parameter without `take` is the caller's value on loan. It, \
                     a field of it, or a payload matched out of it is a view that \
                     lives until the block ends. Handing \
                     that view back leaves the caller and the callee's caller both \
                     holding the same storage: a write through one is a write \
                     through the other, and whoever frees it second frees it twice \
                     [mem.borrowing/S3, mem.parameters/PM1]"
                        .to_string(),
                )
            }

            MixedJoin { part, holder, ty, part_at } => {
                Diagnostic::error(format!(
                    "this gives `{part}`, which `{holder}` still holds, on one path and a new `{ty}` on another"
                ))
                .with_code("E1030")
                .with_primary(self.span, "whatever holds this value would own it on one path and only borrow it on the other")
                .with_secondary(*part_at, format!("`{part}` stays in `{holder}`, which frees it"))
                .with_fix(format!(
                    "copy the part so every path gives a value of its own: `{part}.clone()`; \
                     or give the new `{ty}` a name of its own and pick between borrowed values"
                ))
                .with_why(
                    "a name either owns its value, and frees it when it goes, or borrows it from \
                     what still holds it. It has to be the same on every path, because nothing \
                     at run time records which path ran [mem.ownership/O12]",
                )
            }

            DropOfAnOwnedField { path, root, field_ty } => {
                Diagnostic::error(format!(
                    "`{}` belongs to `{}` — dropping it here frees it twice",
                    path, root
                ))
                .with_code("E0880")
                .with_primary(
                    self.span,
                    format!("`{}` moved in when it was stored, so `{}` gives it back", field_ty, root),
                )
                .with_fix(format!(
                    "drop the whole thing — `drop({})` — or let it go out of scope, \
                     which releases the field either way",
                    root
                ))
                .with_why(
                    "storing a box in a field moves it in, and the aggregate's \
                     release hands it back when the aggregate dies. A hand-drop of \
                     the same field is a second owner and both of them run — the \
                     drop frees the block and the release frees it again. A `drop` \
                     that quietly did nothing here would be worse: whether it frees \
                     anything would depend on whether its argument is a binding or a \
                     projection, which the line doesn't say \
                     [mem.heap/HP3, mem.linear/L5]"
                        .to_string(),
                )
            }

            LentValueEscapes { into, call, holder, lender, payload_ty, clone_form, lent_at } => {
                use crate::check::error::Sink;
                let verb = if matches!(into, Sink::Return) { "hand back" } else { "store" };
                let fix = match clone_form {
                    Some(m) => format!(
                        "{} a copy — `{}` has `{}`, which allocates a new `{}` and says so at the call site",
                        verb, lender, m, payload_ty
                    ),
                    None => format!(
                        "{} a copy — `.clone()` what the lookup answers with, so the new `{}` is visible here",
                        verb, payload_ty
                    ),
                };
                let second = match into {
                    Sink::Return => "returning it gives the caller a second name for it".to_string(),
                    Sink::Place { place, .. } => format!("storing it in `{}` gives it a second owner", place),
                    Sink::StructField { ty, field } => format!("the new `{}`'s `{}` would be a second owner of it", ty, field),
                    Sink::Element => "a tuple or array holding it would be a second owner".to_string(),
                    Sink::Payload { variant } => format!("`{}` holding it would be a second owner", variant),
                    Sink::Heap => "a `Heap` holding it would be a second owner".to_string(),
                    Sink::TakeArg { callee } => format!("`{}` would take it as a second owner", callee),
                    Sink::Closure => "a closure carrying it would be a second owner".to_string(),
                    Sink::Boxed { interface } => format!("an `any {}` box owns what it holds, so it would be a second owner", interface),
                    Sink::WithValue { binding } => format!("the `with` block's result would go on reading it after `{}` ends", binding),
                };
                let primary = match into {
                    Sink::Return => format!("the signature promises an owned `{}`, and this path doesn't have one", payload_ty),
                    _ => format!("this would own a `{}` that `{}` still holds", payload_ty, holder),
                };
                Diagnostic::error(format!("`{}` hands back what `{}` still holds — {}", call, holder, second))
                .with_code("E0879")
                .with_primary(self.span, primary)
                .with_secondary(*lent_at, format!("`{}` keeps the value; the lookup reads it in place", holder))
                .with_fix(fix)
                .with_why(
                    "a lookup reads the element where the container keeps it, so what \
                     comes back is the container's, not a copy. Two owners would free \
                     it twice, and the container can't hand it over and stay whole, so \
                     the copy is the program's to write [mem.borrowing/S3, \
                     mem.parameters/PM1]"
                        .to_string(),
                )
            }

            PointeeTaken { pointer, path, ty, into, read_at } => {
                use crate::check::error::Sink;
                let owner = match into {
                    Sink::Return => "returning it makes the caller a second owner".to_string(),
                    Sink::Place { place, .. } => format!("`{place}` would be a second owner of it"),
                    Sink::StructField { ty, field } => format!("the new `{ty}`'s `{field}` would be a second owner of it"),
                    Sink::Element => "a tuple or array holding it would be a second owner".to_string(),
                    Sink::Payload { variant } => format!("`{variant}` holding it would be a second owner"),
                    Sink::Heap => "a `Heap` holding it would be a second owner".to_string(),
                    Sink::TakeArg { callee } => format!("`{callee}` would take it as a second owner"),
                    Sink::Closure => "a closure carrying it would be a second owner".to_string(),
                    Sink::Boxed { interface } => format!("an `any {interface}` box would be a second owner of it"),
                    Sink::WithValue { binding } => format!("the `with` block's result would go on reading it after `{binding}` ends"),
                };
                let whole = *path == format!("*{pointer}");
                let headline = if whole {
                    format!("`*{pointer}` can't move out from behind the pointer: {owner}")
                } else {
                    format!("`{path}` is part of `*{pointer}` and can't move out from behind the pointer: {owner}")
                };
                let d = Diagnostic::error(headline)
                    .with_code("E1029")
                    .with_primary(self.span, format!("this would own a `{ty}` that still lives where `{pointer}` points"));
                // The read on an earlier line (`let c = unsafe *p`, then
                // `return c`) is worth pointing at; inside the use it isn't.
                let inside = read_at.start >= self.span.start && read_at.end <= self.span.end;
                let d = if inside { d } else { d.with_secondary(*read_at, "read here, where it lies") };
                let fix = if whole {
                    format!(
                        "take it out and leave another in its place:\n    let old = unsafe {pointer}.replace(v)\nor copy it:\n    let copy = (unsafe *{pointer}).clone()\nor use it where it lies: `unsafe {pointer}.len()`, `unsafe {pointer}.name`"
                    )
                } else {
                    format!(
                        "copy it:\n    {}{path}.clone()\nor take the whole value out and leave another in its place:\n    let old = unsafe {pointer}.replace(v)",
                        if path.starts_with('(') { "unsafe " } else { "" }
                    )
                };
                d.with_fix(fix)
                    .with_why(format!(
                        "`*{pointer}` reads the value where it lies, and whatever owns it there frees it later. A `{ty}` owns a block only one owner may free, so a second owner would free it twice. Only a type that copies can come out of a pointer by reading it [mem.unsafe]"
                    ))
            }

            LentValueGivenAway { call, holder, lender, payload_ty, method, clone_form } => {
                let fix = match clone_form {
                    _ if method == "drop" => format!(
                        "leave it to `{holder}`, which frees it when it goes — or put a new value in \
                         its place with `{call} = …`, which frees the old one"
                    ),
                    Some(c) => format!(
                        "copy it with `{holder}.{c}(…)`, which hands back a `{payload_ty}` of your own — \
                         or take it out with `{holder}.remove(…)` if `{holder}` is done with it"
                    ),
                    None => format!(
                        "hand `{method}` a copy: `{call}.clone()`. The cost of the new `{payload_ty}` shows there"
                    ),
                };
                Diagnostic::error(format!("`{method}` takes `{call}`, which `{holder}` still holds"))
                .with_code("E0906")
                .with_primary(
                    self.span,
                    format!("`{}` takes this `{}`, and it stays in `{}`", method, payload_ty, holder),
                )
                .with_fix(fix)
                .with_why(format!(
                    "a `{lender}` lookup reads the element where the container keeps it, so it isn't yours \
                     to give. A `take` owns what it's handed and frees it or passes it on, while \
                     `{holder}` frees the same value again later [mem.borrowing/S3, mem.parameters/PM1]"
                ))
            }

            MutableElementView { binding, elem_ty, call } => {
                Diagnostic::error(format!(
                    "`{}` and `{}` would be the same `{}`, both writable",
                    binding, call, elem_ty
                ))
                .with_code("E0871")
                .with_primary(self.span, "this element stays where the collection keeps it")
                .with_fix(format!(
                    "write `let {b}` for a read-only view, scope the writes with \
                     `with {c} as {b} {{ … }}`, or ask for a separate value with `.clone()`",
                    b = binding,
                    c = call
                ))
                .with_why(
                    "a `let` of an element that isn't Copy is a view of it where it sits, and \
                     a read-only one sits fine beside the collection. `mut` asks for exclusive \
                     access instead, and a plain binding can't say for how long, so both names \
                     stay live and a write through either is a write through both \
                     [mem.borrowing/E4, S5]"
                        .to_string(),
                )
            }

            CopyHandleInGenericInstance { chain, method, ty, handle, kind, at } => {
                let func = chain.last().map(String::as_str).unwrap_or("?");
                let via = if chain.len() > 1 {
                    format!(" (reached through {})", chain.iter().map(|c| format!("`{}`", c)).collect::<Vec<_>>().join(" → "))
                } else {
                    String::new()
                };
                let what = if method == "clone" {
                    format!("clones `{}`", ty)
                } else {
                    format!("copies the elements of `{}` with `{}`", ty, method)
                };
                let why = match kind {
                    crate::CopiedKind::Boxed => "each copy would share the boxed value with the original, so a change through one would show in the other, and two tasks could write it at once. The body is checked against each type it's called with [type.interfaces/TR11, type.generics/G6]",
                    crate::CopiedKind::Freed => "a copy duplicates the handle's pointer, and then both copies would free the same block. The body is checked against each type it's called with [type.generics/G6]",
                    crate::CopiedKind::Linear => "it is, or holds, a `@resource`, which is consumed exactly once; a copy would be consumed too, so the same handle would be closed twice. The body is checked against each type it's called with [mem.linear/L8, type.generics/G6]",
                };
                Diagnostic::error(format!("`{}` {}, and `{}` has no `clone`", func, what, handle))
                    .with_code("E1002")
                    .with_primary(self.span, format!("this call makes it copy `{}`{}", handle, via))
                    .with_secondary(*at, format!("the copy, in `{}`", func))
                    .with_fix(format!("move the values where they're wanted instead of copying them in `{}`, or call it with a type that clones", func))
                    .with_why(why)
            }

            ReplaceLentInGenericInstance { chain, param, ty, at } => {
                let func = chain.last().map(String::as_str).unwrap_or("?");
                Diagnostic::error(format!(
                    "`{}` replaces its `mutate` parameter `{}`, and this call lends it an `{}`",
                    func, param, ty
                ))
                .with_code("E0323")
                .with_primary(self.span, format!("`{}` gets an `{}` here", param, ty))
                .with_secondary(*at, format!("a whole new value for `{}`, in `{}`", param, func))
                .with_fix(format!("pass the concrete value instead of an `{}`, or have `{}` return the new value", ty, func))
                .with_why("the caller fixed the concrete type when it lent the value, and a different type wouldn't fit its slot [type.interfaces/TR18]")
            }

            TakeInGenericInstance { chain, param, type_arg, take_at } => {
                let func = chain.last().map(String::as_str).unwrap_or("?");
                let via = if chain.len() > 1 {
                    format!(" (reached through {})", chain.iter().map(|c| format!("`{}`", c)).collect::<Vec<_>>().join(" → "))
                } else {
                    String::new()
                };
                Diagnostic::error(format!(
                    "`{}` takes a `Shared<{}>` apart, and this call gives it `{}` = `{}`",
                    func, param, param, type_arg
                ))
                .with_code("E0920")
                .with_primary(self.span, format!("`{}` = `{}` here{}", param, type_arg, via))
                .with_secondary(*take_at, format!("`take` empties the box, in `{}`", func))
                .with_fix(format!(
                    "use `replace` in `{}` if any `{}` should work, or call it with a box holding a resource",
                    func, param
                ))
                .with_why("`take` empties the box, which is only sound on the last handle. A `Shared` is single-handle only when its value must be consumed, and the body is checked against each type it's called with [conc.sync/SH9]")
            }

            ElementLostInGenericInstance { chain, param, type_arg, method, holder: crate::LossHolder::Heap, at, .. } => {
                let func = chain.last().map(String::as_str).unwrap_or("?");
                Diagnostic::error(format!(
                    "`{}` frees a `Heap`, and this call puts `{}` = `{}` in it",
                    func, param, type_arg
                ))
                .with_code("E0849")
                .with_primary(self.span, format!("`{}` = `{}` here", param, type_arg))
                .with_secondary(*at, format!("`{}` frees the block and what it holds, in `{}`", method, func))
                .with_fix(format!("move it out of the box first in `{}` (`mut t = *h`) and hand it on", func))
                .with_why(format!(
                    "`{}` must be consumed, and there are no destructors: freeing the box can't consume what it holds. A generic body is checked against each type it's called with [mem.resource-types/RC5]",
                    type_arg
                ))
            }

            ElementLostInGenericInstance { chain, param, type_arg, method, holder: crate::LossHolder::Itself, at, .. } => {
                let func = chain.last().map(String::as_str).unwrap_or("?");
                Diagnostic::error(format!(
                    "`{}` throws a `{}` away with `{}`, and this call makes it `{}`",
                    func, param, method, type_arg
                ))
                .with_code("E0849")
                .with_primary(self.span, format!("`{}` = `{}` here", param, type_arg))
                .with_secondary(*at, format!("`{}` frees it without consuming it, in `{}`", method, func))
                .with_fix(format!("consume it in `{}` instead, or call it with a value that needn't be consumed", func))
                .with_why(format!(
                    "`{}` must be consumed exactly once, and there are no destructors. A generic body is checked against each type it's called with [mem.ownership/D3]",
                    type_arg
                ))
            }

            ElementLostInGenericInstance { chain, param, type_arg, method, kind, at, .. } => {
                use rask_ast::decl::ElementLoss as L;
                let func = chain.last().map(String::as_str).unwrap_or("?");
                let verb = match kind {
                    L::Drops => "drops",
                    L::Copies => "copies",
                    L::Stages => "buffers",
                };
                Diagnostic::error(format!(
                    "`{}` {} elements with `{}`, and this call gives it `{}` = `{}`",
                    func, verb, method, param, type_arg
                ))
                .with_code("E0849")
                .with_primary(self.span, format!("`{}` = `{}` here", param, type_arg))
                .with_secondary(*at, format!("`{}` {} an element, in `{}`", method, verb, func))
                .with_fix(format!(
                    "call it with elements that needn't be consumed, or have `{}` take them out instead (`pop`, `remove`, a rack's `take`)",
                    func
                ))
                .with_why(format!(
                    "`{}` must be consumed exactly once, and a generic body is checked against each type it's called with [mem.resource-types/RC5]",
                    type_arg
                ))
            }

            LinearInGenericInstance { chain, type_args, inner, inner_span } => {
                let func = chain.last().map(String::as_str).unwrap_or("?");
                let what = match inner.as_ref() {
                    ResourceNotConsumed { name, .. }
                    | ResourceNotConsumedOpaque { name, .. }
                    | OwnedNotConsumed { name } => format!("drops `{}` without consuming it", name),
                    LinearWildcardDiscard { .. } | ResourceDiscardedAsStatement { .. } => {
                        "throws a value away with `_`".to_string()
                    }
                    UseAfterMove { name, .. }
                    | UseAfterMaybeMove { name, .. } => format!("uses `{}` after giving it away", name),
                    LinearBoxed { interface, .. } => format!("boxes it as `any {}`", interface),
                    _ => "does something to it a linear value can't take".to_string(),
                };
                let inner_message =
                    crate::check::error::OwnershipError { kind: (**inner).clone(), span: *inner_span }.to_diagnostic().message;
                let via = if chain.len() > 1 {
                    format!(" (reached through {})", chain.iter().map(|c| format!("`{}`", c)).collect::<Vec<_>>().join(" → "))
                } else {
                    String::new()
                };
                Diagnostic::error(format!(
                    "`{}` {} — with {} that's a linear value",
                    func, what, type_args
                ))
                .with_code("E0904")
                .with_primary(self.span, format!("this call makes it {}{}", type_args, via))
                .with_secondary(*inner_span, format!("here, in `{}`: {}", func, inner_message))
                .with_fix(match inner.as_ref() {
                    LinearBoxed { interface, .. } => format!(
                        "keep the type in `{func}`: return or store the type parameter rather than an `any {interface}`, \
                         or don't pass a linear value here"
                    ),
                    _ => format!(
                        "consume it in `{func}` on every path (pass it to a `take` parameter, call its consuming method, or return it), or don't pass a linear value here"
                    ),
                })
                .with_why("a generic body is checked again for each type it's called with, and a linear value must be consumed exactly once. Fine for an ordinary `T`, this body isn't for that one [mem.linear/L1, L2, type.generics/G6]")
            }

            MovesInGenericInstance { chain, type_args, inner, inner_span } => {
                let func = chain.last().map(String::as_str).unwrap_or("?");
                let (what, reason, fix) = match inner.as_ref() {
                    UseAfterMove { name, reason, .. } | UseAfterMaybeMove { name, reason, .. } => (
                        format!("uses `{name}` after handing it on"),
                        Some(reason),
                        format!("clone `{name}` in `{func}` where it's handed on"),
                    ),
                    ConsumeBorrowedParam { name, .. } => (
                        format!("hands on `{name}`, which it only borrowed"),
                        None,
                        format!("clone `{name}` in `{func}` before handing it on, or declare it `take`"),
                    ),
                    BorrowedFieldEscapes { path, root, .. } => (
                        format!("returns `{path}`, which it only borrowed"),
                        None,
                        format!("return `{path}.clone()` in `{func}`, or declare `{root}` `take`"),
                    ),
                    ConsumeBorrowedCapture { name, .. } => (
                        format!("hands on `{name}` inside a closure that only borrowed it"),
                        None,
                        format!("clone `{name}` in the closure in `{func}` before handing it on"),
                    ),
                    BorrowedCaptureEscapes { path, .. } => (
                        format!("returns `{path}` from a closure that only borrowed it"),
                        None,
                        format!("return `{path}.clone()` from the closure in `{func}`"),
                    ),
                    ConsumeLentPart { path, .. } | FieldViewStored { path, .. } => (
                        format!("hands on `{path}`, part of a value it only borrowed"),
                        None,
                        format!("hand on `{path}.clone()` in `{func}`"),
                    ),
                    PartMissing { path, .. } => (
                        format!("reads `{path}` after handing it on"),
                        None,
                        format!("hand on `{path}.clone()` in `{func}`"),
                    ),
                    MutateParamLeftEmpty { name, .. } => (
                        format!("hands on `{name}` and gives the caller back nothing"),
                        None,
                        format!("hand on `{name}.clone()` in `{func}`, or put a new value in `{name}` before returning"),
                    ),
                    LentValueGivenAway { call, holder, .. } => (
                        format!("gives away `{call}`, which `{holder}` still holds"),
                        None,
                        format!("hand on `{call}.clone()` in `{func}`"),
                    ),
                    _ => (
                        "moves a value it copies for a smaller type".to_string(),
                        None,
                        format!("clone the value in `{func}`"),
                    ),
                };
                let inner_message =
                    crate::check::error::OwnershipError { kind: (**inner).clone(), span: *inner_span }.to_diagnostic().message;
                let via = if chain.len() > 1 {
                    format!(" (reached through {})", chain.iter().map(|c| format!("`{}`", c)).collect::<Vec<_>>().join(" → "))
                } else {
                    String::new()
                };
                let mut d = Diagnostic::error(format!("`{func}` {what} — with {type_args} that value moves"))
                    .with_code("E1014")
                    .with_primary(self.span, format!("this call makes it {type_args}{via}"))
                    .with_secondary(*inner_span, format!("here, in `{func}`: {inner_message}"));
                if let Some(crate::check::error::MoveReason::Type(cause)) = reason {
                    if let Some((note, _)) = cause.note_and_help("x") {
                        d = d.with_note(note);
                    }
                }
                d.with_fix(format!("{fix}, or call it with a type of 16 bytes or less"))
                .with_why("a `@copies` type, and a `Lanes` vector, copies only at 16 bytes or less, and a generic body is checked again for each type it's called with. Fine for a small type, this body isn't for that one [mem.value/CP5, type.generics/G1b]")
            }

            PartMissing { path, root, moved_at, into, when, named, write: true, .. } => {
                use crate::check::error::{MovedWhen, Sink};
                let handed = named.as_deref().unwrap_or(path);
                let (headline, here) = match when {
                    MovedWhen::Always => (format!("can't write into `{path}`: it was moved out"), format!("`{path}` holds nothing here to write into")),
                    MovedWhen::OnePath => (format!("can't write into `{path}`: it may have been moved out"), format!("`{path}` may hold nothing here")),
                    MovedWhen::EarlierPass => (
                        format!("can't write into `{path}`: the loop's previous pass moved it out"),
                        format!("`{path}` holds nothing here on the next pass"),
                    ),
                };
                let went = match into {
                    Some(Sink::TakeArg { callee }) => format!("`{callee}` took `{handed}` here"),
                    Some(Sink::Place { place, .. }) => format!("`{handed}` moved into `{place}` here"),
                    _ => format!("`{handed}` moved out here"),
                };
                let went = match when {
                    MovedWhen::Always => went,
                    MovedWhen::OnePath => format!("{went}, on one path"),
                    MovedWhen::EarlierPass => format!("{went}, and the loop comes back round"),
                };
                Diagnostic::error(headline)
                    .with_code("E0959")
                    .with_primary(self.span, here)
                    .with_secondary(*moved_at, went)
                    .with_fix(format!("assign `{path}` a whole new value (`{path} = …`), or hand on `{handed}.clone()` there and keep the original"))
                    .with_why(format!(
                        "a part moved out of `{root}` holds nothing until it's assigned again, so there's no field there to write. Assigning the part whole fills it [mem.ownership/O12, O13]"
                    ))
            }

            PartMissing { path, root, whole, moved_at, into, kept, reader, when, named, .. } => {
                use crate::check::error::{MovedWhen, Sink};
                // `if o? as t { keep.push(t) }`: the part was named through a
                // binding of `o`'s value, and that name is gone where `o` is
                // read again, so the read side talks about `o`.
                // `*hb`, a box's payload, is a part of `hb` written out.
                let bound = path
                    .split('.')
                    .next()
                    .filter(|first| first.strip_prefix('*').unwrap_or(first) != root);
                let part = match bound {
                    Some(_) => format!("part of `{root}`"),
                    None => format!("`{path}`"),
                };
                let headline = match (whole, when) {
                    (false, MovedWhen::Always) => format!("{part} was moved out, so there's nothing to read"),
                    (false, MovedWhen::OnePath) => format!("{part} may have been moved out on the way here"),
                    (false, MovedWhen::EarlierPass) => format!("{part} was moved out on the loop's previous pass"),
                    (true, MovedWhen::Always) => format!("`{root}` is used whole, but `{path}` was moved out of it"),
                    (true, MovedWhen::OnePath) => format!("`{root}` is used whole, but `{path}` may have been moved out of it"),
                    (true, MovedWhen::EarlierPass) => {
                        format!("`{root}` is used whole, but the loop's previous pass moved `{path}` out of it")
                    }
                };
                let here = if *whole {
                    format!("`{root}` is missing `{path}` here")
                } else {
                    let part = match bound {
                        Some(_) => format!("this part of `{root}`"),
                        None => format!("`{path}`"),
                    };
                    match (reader, when) {
                        (Some(f), MovedWhen::Always) => format!("`{f}` reads {part}, which is empty here"),
                        (Some(f), _) => format!("`{f}` reads {part}, which may be empty here"),
                        (None, MovedWhen::Always) => format!("{part} is empty here"),
                        (None, _) => format!("{part} may be empty here"),
                    }
                };
                // `match p { Pq(a, b) => keep.push(a) }`: the code hands on
                // `a`, and `p.a` is what's empty.
                let handed = named.as_deref().unwrap_or(path);
                let went = match into {
                    Some(Sink::TakeArg { callee }) => format!("`{callee}` took `{handed}` here"),
                    Some(Sink::Place { place, .. }) => format!("`{handed}` moved into `{place}` here"),
                    Some(Sink::StructField { ty, field }) => format!("`{handed}` moved into the new `{ty}`'s `{field}` here"),
                    Some(Sink::Element) => format!("`{handed}` moved into a tuple or array here"),
                    Some(Sink::Payload { variant }) => format!("`{handed}` moved into `{variant}` here"),
                    Some(Sink::Heap) => format!("`{handed}` moved into a `Heap` here"),
                    Some(Sink::Closure) => format!("`{handed}` moved into the closure here"),
                    Some(Sink::Boxed { interface }) => format!("`{handed}` moved into an `any {interface}` box here"),
                    Some(Sink::WithValue { .. }) => format!("`{handed}` moved out as the `with` block's value here"),
                    Some(Sink::Return) | None => format!("`{handed}` moved out here"),
                };
                let went = match when {
                    MovedWhen::Always => went,
                    MovedWhen::OnePath => format!("{went}, on one path"),
                    MovedWhen::EarlierPass => format!("{went}, and the loop comes back round"),
                };
                // Refill the hole where it can be named: a bound name is out
                // of scope by the read, so the whole of `o` is refilled.
                let target = if bound.is_some() { root } else { path };
                let refill = match when {
                    MovedWhen::EarlierPass => format!("assign `{target}` a new value before the next pass (`{target} = …`)"),
                    MovedWhen::OnePath => format!("assign `{target}` a new value on that path (`{target} = …`)"),
                    MovedWhen::Always => format!("assign `{target}` a new value before this line (`{target} = …`)"),
                };
                let fix = match into {
                    Some(Sink::Place { place, .. }) if *kept && !*whole && *when == MovedWhen::Always => {
                        format!("read `{place}` instead, or {refill}")
                    }
                    _ if bound.is_some() => format!("hand on `{handed}.clone()` there and keep the original, or {refill}"),
                    _ => format!("{refill}, or hand on `{handed}.clone()` there and keep the original"),
                };
                // `queue.push(req.body)` alone in a loop, or `if h.w? as x {
                // keep.push(x) }`: the take sits inside the read, said once.
                let nested = self.span.start <= moved_at.start && moved_at.end <= self.span.end;
                // `f(a.items, a)`, `|| tmp.len() + a.items.len()` after
                // `let tmp = a.items`: one step takes the part and uses the
                // value it came out of.
                let together = nested && *when == MovedWhen::Always;
                let (headline, fix) = if together {
                    let what = match into {
                        Some(Sink::TakeArg { callee }) => format!("`{callee}`"),
                        Some(Sink::Closure) => "the closure".to_string(),
                        _ => "this".to_string(),
                    };
                    let uses = if *whole { format!("`{root}` whole") } else { format!("`{path}`") };
                    (
                        format!("{what} gets `{path}` and {uses} at once"),
                        format!("copy the part where you name it (`{handed}.clone()`), so `{root}` keeps its own"),
                    )
                } else {
                    (headline, fix)
                };
                let d = if together {
                    let label = if *whole {
                        format!("`{path}` moves out of `{root}` here, and `{root}` goes along without it")
                    } else {
                        format!("`{path}` moves out here and is read here")
                    };
                    Diagnostic::error(headline).with_primary(*moved_at, label)
                } else if nested {
                    let again = match into {
                        Some(Sink::TakeArg { callee }) => format!("`{callee}` takes `{path}` again here, after the previous pass took it"),
                        _ => format!("this moves `{path}` out again, after the previous pass moved it"),
                    };
                    Diagnostic::error(headline).with_primary(*moved_at, again)
                } else {
                    Diagnostic::error(headline).with_primary(self.span, here).with_secondary(*moved_at, went)
                };
                let d = match (bound, named) {
                    (Some(b), _) => d.with_note(format!("`{b}` is bound to `{root}`'s value, so `{path}` is part of `{root}`")),
                    (None, Some(n)) => d.with_note(format!("the pattern bound `{n}` to `{path}`, so handing `{n}` on moves `{path}` out of `{root}`")),
                    (None, None) => d,
                };
                let held = if bound.is_some() { "that part".to_string() } else { format!("`{path}`") };
                d.with_code("E0959")
                    .with_fix(fix)
                    .with_why(format!(
                        "handing on part of a value you own moves just that part out. The rest of `{root}` stays yours, but {held} holds nothing until it's assigned again, and a value with a part missing can't be read there or used whole [mem.ownership/O12, O13]"
                    ))
            }

            ViewOutlivedReplace { name, path, viewed_at, read_at, element: true, given: None, .. } => {
                Diagnostic::error(format!("`{}` written while `{}` views one of its elements", path, name))
                    .with_code("E0958")
                    .with_primary(self.span, format!("this writes an element of `{}`, which may be the one `{}` reads", path, name))
                    .with_secondary(*viewed_at, format!("`{}` views this element", name))
                    .with_secondary(*read_at, read_again(name, *read_at, self.span))
                    .with_fix(format!(
                        "finish with `{n}` before this write, read the Copy fields you need straight from the element (`let n = {p}[i].field`) instead of binding all of it, or bind a separate value with `.clone()`",
                        p = path, n = name
                    ))
                    .with_why("a binding of an element that isn't Copy is a view: it reads the element where the collection keeps it, up to its last use. The checker doesn't tell one index from another, so a write to any element of the collection before that could be a write under it [mem.borrowing/E4, S1]".to_string())
            }

            ViewOutlivedReplace { name, path, viewed_at, read_at, element, given: Some(gone), .. } => {
                let owner = &gone.what;
                let (verb, does) = if gone.freed { ("freed", "frees") } else { ("given away", "gives away") };
                let (viewed, what_goes, reads) = if *element {
                    (format!("an element of `{}`", path), "its elements".to_string(), "one of them")
                } else {
                    (format!("`{}`", path), format!("`{}`", path), "it")
                };
                Diagnostic::error(format!("`{}` {} while `{}` views {}", owner, verb, name, viewed))
                    .with_code("E0958")
                    .with_primary(self.span, format!("this {} `{}`, and {} with it, while `{}` still reads {}", does, owner, what_goes, name, reads))
                    .with_secondary(*viewed_at, format!("`{}` views {}", name, viewed))
                    .with_secondary(*read_at, read_again(name, *read_at, self.span))
                    .with_fix(format!(
                        "finish with `{n}` before this line, or make `{n}` its own value with `.clone()` where it's bound",
                        n = name
                    ))
                    .with_why(if *element {
                        "binding an element that isn't Copy makes a view: it reads the element where the collection keeps it, up to its last use. Freeing the collection, or handing it to a new owner that can free it, takes that storage away while the view still reads it [mem.borrowing/S1]".to_string()
                    } else {
                        "a field read is a view of storage the struct still holds, up to the view's last use. Freeing the struct, or handing it to a new owner that can free it, takes that storage away while the view still reads it [mem.borrowing/S1]".to_string()
                    })
            }

            ViewOutlivedReplace { name, path, viewed_at, read_at, element: false, given: None, payload: true } => {
                Diagnostic::error(format!("`{}` written over while `{}`, bound out of it, is still read", path, name))
                    .with_code("E0958")
                    .with_primary(self.span, format!("this replaces `{}`, freeing what `{}` reads", path, name))
                    .with_secondary(*viewed_at, format!("`{}` is bound out of `{}`", name, path))
                    .with_secondary(*read_at, read_again(name, *read_at, self.span))
                    .with_fix(format!(
                        "finish with `{n}` before this line, or keep a copy with `let kept = {n}.clone()` and read that after it",
                        n = name
                    ))
                    .with_why("what a pattern binds out of a place is a view of it, up to the binding's last use, and the place can't be replaced before then: that frees what the binding reads [mem.borrowing/S1, S5]".to_string())
            }

            ViewOutlivedReplace { name, path, viewed_at, read_at, element: false, given: None, payload: false } => {
                Diagnostic::error(format!("`{}` written over while `{}` views it", path, name))
                    .with_code("E0958")
                    .with_primary(self.span, format!("this replaces `{}`, freeing what `{}` reads", path, name))
                    .with_secondary(*viewed_at, format!("`{}` views `{}`", name, path))
                    .with_secondary(*read_at, read_again(name, *read_at, self.span))
                    .with_fix(format!(
                        "use `{p}.clone()` to keep a copy, or bind the part on its own line, `let {n} = {p}`, and refill `{p}` straight after it with no `return`, `break`, `continue` or `try` in between, which makes the read a move",
                        p = path, n = name
                    ))
                    .with_why("a field read is a view of storage the struct still holds, up to the view's last use, and the source can't be replaced before then: that frees what the view reads. `let old = p.f` followed by `p.f = …` is a move only when the refill always runs [mem.borrowing/S1, S5]".to_string())
            }

            MutateParamLeftEmpty { name, consumed_at, declared_at, maybe, early } => {
                let label = if early.is_some() {
                    format!("`{}` is given away here", name)
                } else if *maybe {
                    format!("`{}` is given away on some paths here and not replaced", name)
                } else {
                    format!("`{}` is given away here and not replaced", name)
                };
                let fix = if early.is_some() {
                    format!("put `{}` back before the `try`, or catch the error here and refill `{}` before returning it", name, name)
                } else if *maybe {
                    format!("put a value back on every path — or move the `{}` out of the branch", name)
                } else {
                    format!("assign a replacement before returning: `{} = …`", name)
                };
                let d = Diagnostic::error(format!("gave `{}` away and didn't put anything back", name))
                    .with_code("E0836")
                    .with_primary(*consumed_at, label)
                    .with_secondary(*declared_at, format!("`{}` is declared `mutate`", name));
                let d = match early {
                    Some(at) => d.with_secondary(*at, format!("this `try` can return early, before `{}` is put back", name)),
                    None => d,
                };
                d.with_fix(fix)
                    .with_why("a `mutate` parameter is exclusive access, not ownership: the caller keeps the value and reads it after the call. Taking it out and writing a replacement back is what the mode is for — leaving the slot empty hands them a hole [mem.parameters/PM2, PM6]".to_string())
            }

            ConsumeConst { name, sink } => {
                let label = match sink {
                    Some(s) => format!("`{}` takes ownership, and a const isn't anyone's to give", s),
                    None => "this takes ownership, and a const isn't anyone's to give".to_string(),
                };
                Diagnostic::error(format!("cannot give away `{}` — it's a const", name))
                    .with_code("E0883")
                    .with_primary(self.span, label)
                    .with_fix(format!("hand over a copy: `{}.clone()`", name))
                    .with_why(
                        "every function reads the same const, so giving it away here would leave the rest holding nothing. The clone is written because it allocates [mem.ownership/O11]".to_string()
                    )
            }

            ConsumeBorrowedParam { name, declared_at, is_mutate, sink, of_closure, cloneable, only_a_copy } => {
                let how = if *is_mutate { "`mutate` parameter" } else { "borrowed parameter" };
                let label = match sink {
                    Some(s) => format!("`{}` takes ownership, and `{}` isn't yours to give", s, name),
                    None => format!("this takes ownership, and `{}` isn't yours to give", name),
                };
                let mutate_note = if *is_mutate {
                    " `mutate` is exclusive access — you may write through it, not give it away."
                } else {
                    ""
                };
                // `name` can be a field path (`self.inner`, `p.items`); what
                // the signature marks `take` is the parameter it starts at.
                let param = name.split('.').next().unwrap_or(name);
                let take_it = if param == "self" { "take self".to_string() } else { format!("take {}: …", param) };
                Diagnostic::error(format!("cannot give away `{}` — it's borrowed, not owned", name))
                    .with_code("E0835")
                    .with_primary(self.span, label)
                    .with_secondary(*declared_at, format!("`{}` is declared as a {}", param, how))
                    .with_fix(if *of_closure {
                        // An unmarked parameter already takes when the slot
                        // the closure fills takes it (mem.closures/CP1), so a
                        // borrowed one here sits in a slot that lends: `take`
                        // wouldn't fit it. Only a closure bound to a name
                        // picks its own modes.
                        format!(
                            "hand over a copy: `{n}.clone()` — the slot this closure fills lends `{p}`. A closure bound with `let` can take it instead: `|take {p}: …|`",
                            n = name,
                            p = param
                        )
                    } else if *cloneable && *only_a_copy {
                        format!("hand over a copy: `{n}.clone()` — taking `{n}` wouldn't help here", n = name)
                    } else if *cloneable {
                        format!(
                            "hand over a copy: `{n}.clone()`, or, if this function should own it, `{t}` in the signature so the caller can see it goes",
                            n = name,
                            t = take_it
                        )
                    } else {
                        format!("take it: `{}` in the signature — then the caller can see it goes", take_it)
                    })
                    .with_why(format!(
                        "the caller keeps a parameter it didn't mark `take` and goes on using it, so consuming it here would leave them holding something that's gone. For a `@resource` that's a second close of a real handle.{} [mem.parameters/PM1, mem.linear/L1]",
                        mutate_note
                    ))
            }

            UseAfterMove { name, moved_at, reason } => {
                use crate::check::error::MoveReason;
                let (note, help) = match reason {
                    MoveReason::Type(cause) if cause.note_and_help(name).is_some() => {
                        cause.note_and_help(name).unwrap()
                    }
                    MoveReason::Type(rask_check::MoveCause::Resource { type_name }) => (
                        format!(
                            "`{}` is a resource: it's consumed exactly once, and it can't be copied or cloned",
                            type_name
                        ),
                        format!("use `{}` before the line that consumes it, or not at all", name),
                    ),
                    MoveReason::LinkDeleted | MoveReason::LinkRevoked(_) | MoveReason::LinkRackLeft | MoveReason::LinkRackFreed | MoveReason::LinkRackOutOfScope | MoveReason::LinkElementFreed | MoveReason::LinkOwnerDeleted => (
                        // Unreachable — the guarded arms above handle them.
                        format!("`{}` names a deleted node", name),
                        "read the node before deleting it".to_string(),
                    ),
                    MoveReason::LinkMoved => (
                        format!(
                            "a `Link<T>` moves like any other name for a node — `{}` handed its node over rather than copying it",
                            name
                        ),
                        "read through the new name, or keep the edge in a `Link<T>?` field where the rack maintains it".to_string(),
                    ),
                    MoveReason::Owned | MoveReason::Type(rask_check::MoveCause::HeapBox) => (
                        format!(
                            "`{}` is a Heap box — it was consumed there, and its \
                             memory went with it",
                            name
                        ),
                        "consume it once. If two owners are really needed, clone the \
                         value into a second box"
                            .to_string(),
                    ),
                    MoveReason::Type(_) => (
                        format!("`{}` was moved — assignment transfers ownership", name),
                        format!(
                            "add `{}.clone()` if you need a separate copy",
                            name
                        ),
                    ),
                };
                Diagnostic::error(format!("use of moved value: `{}`", name))
                    .with_code("E0800")
                    .with_primary(self.span, "value used here after move")
                    .with_secondary(*moved_at, "value moved here")
                    .with_note(note)
                    .with_help(help)
            }

            // A move at or after the use can only reach it round a loop: the
            // first pass is fine, the second finds the value gone. Capturing
            // in a closure or `spawn` is a use like any other.
            UseAfterMaybeMove { name, moved_at, .. }
                if moved_at.file_id == self.span.file_id && moved_at.start >= self.span.start =>
            {
                let label = if moved_at.start == self.span.start {
                    "moved here on one pass, then used here on the next".to_string()
                } else {
                    "used here on the next pass".to_string()
                };
                let mut d = Diagnostic::error(format!("use of maybe-moved value: `{}`", name))
                    .with_code("E0813")
                    .with_primary(self.span, label)
                    .with_note(format!(
                        "the loop moves `{}` on one pass, so the pass after it finds nothing there",
                        name
                    ))
                    .with_help(format!(
                        "give each pass its own copy: `let mine = {}.clone()` inside the loop, \
                         then use `mine`",
                        name
                    ));
                if moved_at.start != self.span.start {
                    d = d.with_secondary(*moved_at, "moved here, later in the loop");
                }
                d
            }

            UseAfterMaybeMove { name, moved_at, reason } => {
                use crate::check::error::MoveReason;
                let note = match reason {
                    MoveReason::Type(rask_check::MoveCause::Resource { type_name }) => format!(
                        "`{}` is @resource — moved on one branch but not the other",
                        type_name
                    ),
                    MoveReason::Owned | MoveReason::Type(rask_check::MoveCause::HeapBox) => format!(
                        "`{}` is a Heap box — consumed on one branch but not the other, \
                         and after the branches join the compiler has to assume it went",
                        name
                    ),
                    _ => format!(
                        "`{}` is moved on one branch but not the other — after the branches \
                         join the compiler must assume it was moved",
                        name
                    ),
                };
                Diagnostic::error(format!("use of maybe-moved value: `{}`", name))
                    .with_code("E0813")
                    .with_primary(self.span, "value used here, but it may have been moved")
                    .with_secondary(*moved_at, "value moved here on one path")
                    .with_note(note)
                    .with_help(format!(
                        "move `{}` on every path, or restructure so the use happens inside the \
                         branch that still owns it",
                        name
                    ))
            }

            LocalSharedSent { name } => {
                Diagnostic::error("this `Shared` is task-local and cannot be sent")
                    .with_code("E0346")
                    .with_primary(self.span, format!("`{}` uses the `Local` strategy", name))
                    .with_fix(
                        "drop the `.local` — `Shared.new(…)` locks, and `Shared.mutex(…)` \
                         locks more cheaply when writes dominate"
                    )
                    .with_why(
                        "`Local` takes no lock at all, so two tasks touching it would \
                         race. It is the opt-out, not the default, and this error is \
                         what makes it safe to reach for [conc.sync/SH7]",
                    )
            }
            LocalValueSent { name, ty, marked } => {
                let label = local_label(ty, marked);
                Diagnostic::error(format!("`{name}` stays on the task that made it"))
                    .with_code("E0993")
                    .with_primary(self.span, label)
                    .with_fix(format!(
                        "make the `{marked}` inside the task, or keep it here and send the \
                         task what it needs from it"
                    ))
                    .with_why(
                        "`@local` says a value reaches state no lock guards, usually \
                         inside a C library, that other values reach too. Moved to \
                         another task, it and the ones left behind could be used at the \
                         same time [mem.resources/RL1]",
                    )
            }
            TaskBoundBoxed { interface, ty, why } => {
                let label = match why {
                    crate::check::error::BoxedBound::LocalBox => format!("a `{ty}` holds a `Local` `Shared`, which takes no lock"),
                    crate::check::error::BoxedBound::Marked(m) => local_label(ty, m),
                    crate::check::error::BoxedBound::Link => format!("a `{ty}` holds a link into a rack"),
                };
                Diagnostic::error(format!("a `{ty}` can't become an `any {interface}`"))
                    .with_code("E0996")
                    .with_primary(self.span, label)
                    .with_fix(format!(
                        "declare the interface `@local` (`@local interface {interface}`): its `any` \
                         then stays on this task and may hold this"
                    ))
                    .with_why(
                        "a plain `any` may be sent to another task, and once the value is \
                         boxed nothing at the send can see what it holds. So the check \
                         happens here, where the type is still known [type.interfaces/TR17]",
                    )
            }
            LinearBoxed { interface, ty, consumer } => Diagnostic::error(format!("a `{ty}` can't become an `any {interface}`"))
                .with_code("E1020")
                .with_primary(self.span, format!("a `{ty}` has to be consumed, and an `any` drops what it holds"))
                .with_fix(match consumer {
                    Some(m) => format!(
                        "declare the interface `@resource` (`@resource interface {interface}`): every \
                         `any {interface}` then has to be consumed by `.{m}()`, so it may hold a `{ty}`. \
                         Or take a type parameter (`<T: {interface}>`), which keeps the `{ty}`"
                    ),
                    None => format!(
                        "take a type parameter instead (`<T: {interface}>`): it keeps the `{ty}` one the \
                         caller has to consume"
                    ),
                })
                .with_why(
                    "an `any` releases what it holds when it goes out of scope, without calling \
                     anything on it. So whatever closes the value would never run, and nothing \
                     would say so [type.interfaces/TR19]",
                ),
            ParallelArgsConflict { what, other_span } => {
                let d = Diagnostic::error("these arguments may run at the same time, and they race".to_string())
                    .with_code("E0964")
                    .with_primary(self.span, what.clone());
                // One span for the whole call when the arguments have none.
                let d = if *other_span == self.span { d } else { d.with_secondary(*other_span, "may run while this one does") };
                d
                    .with_fix(
                        "pass closures that touch different variables, or one that only \
                         reads; a counter both need can be an `Atomic`",
                    )
                    .with_why(
                        "the function runs one of these in a task and the other beside it, \
                         which may be on different threads. A closure that writes what it \
                         captured, run beside something that touches the same thing (itself \
                         included), is a data race [conc.async/B4]",
                    )
            }
            SharedGraphWrite { what, freed: true } => {
                Diagnostic::error("a rack ends while a task beside it reads its nodes".to_string())
                    .with_code("E0962")
                    .with_primary(self.span, what.clone())
                    .with_fix("keep the rack where it is until the task's join")
                    .with_why(
                        "the task holds links into this rack and reads through them until \
                         its join. Freeing the rack frees every node those links point at \
                         [mem.racks/RK16]",
                    )
            }
            SharedGraphWrite { what, freed: false } => {
                Diagnostic::error("a task that shares a rack with the code beside it changes it".to_string())
                    .with_code("E0962")
                    .with_primary(self.span, what.clone())
                    .with_fix(
                        "record the change instead and make it after the join: \
                         `let ops = rack.staged()`, `ops.delete(key, n)` or \
                         `ops.relink(key, n, to, f)` in the task, return `ops`, then \
                         `rack.apply(ops)`",
                    )
                    .with_why(
                        "the task and the code before its join read this rack at the same \
                         time. Writing a node changes what the other side is reading, and \
                         storing a link anywhere records it with the rack, which the other \
                         side's stores write too [mem.racks/RK16]",
                    )
            }
            StagedFnHoldsLink => {
                Diagnostic::error("the function a `Staged` buffer keeps can't hold a link".to_string())
                    .with_code("E0963")
                    .with_primary(self.span, "this captures a link or a `Local` box")
                    .with_fix(
                        "pass the link as `to` and read it from the second parameter: \
                         `ops.relink(key, n, to, |mutate n: T, to: Link<T>| n.next = to)`",
                    )
                    .with_why(
                        "the buffer runs the function when it applies, after other deletes \
                         may have run. It checks `n` and `to` are alive first; a link the \
                         function captured is one nothing checks [mem.racks/RK20]",
                    )
            }
            SideConflict { name, other_writes, other_span } => {
                let other = if *other_writes { "written here too" } else { "read here, maybe at the same time" };
                Diagnostic::error(format!("a task and the code before its join both touch `{}`, and one writes it", name))
                    .with_code("E0960")
                    .with_primary(self.span, "written here")
                    .with_secondary(*other_span, other)
                    .with_fix(
                        "give the task its own variable and combine the results after the \
                         join: `let h = ThreadPool.spawn { left(v) }`, `let b = right(v)`, \
                         `h.join()! + b`. A counter both sides bump can be an `Atomic` instead",
                    )
                    .with_why(
                        "the task may run at the same time as the code before its join, so a \
                         write on one side and any use on the other is a data race. Reading \
                         the same thing on both is fine, and so are separate fields of one \
                         value [conc.async/B2]",
                    )
            }
            SideTaskBound { name, other, other_span, function_value: true } => {
                Diagnostic::error("a task and the code beside it call function values that may be the same closure".to_string())
                    .with_code("E0961")
                    .with_primary(self.span, side_label(name, "a function value is used here", "", " is used here"))
                    .with_secondary(*other_span, side_label(other, "and one here, maybe at the same time", "and ", " here, maybe at the same time"))
                    .with_fix(
                        "call them on one side, or take them as parameters, so each call \
                         of this function is checked for what it passes",
                    )
                    .with_why(
                        "a function value from a field, a container or a call may be a copy \
                         of another, and nothing here says whether it writes what it \
                         captured [conc.async/B3]",
                    )
            }
            SideTaskBound { name, other, other_span, .. } => {
                Diagnostic::error("a task and the code beside it both name a value only one task may use at a time".to_string())
                    .with_code("E0961")
                    .with_primary(self.span, side_label(name, "used here", "", " is used here"))
                    .with_secondary(*other_span, side_label(other, "and here, maybe at the same time", "and ", " here, maybe at the same time"))
                    .with_fix(
                        "use the `Local` box, the `@local` value or the function value on \
                         one side only; a box both sides need can be `Shared.new(…)`, \
                         which locks",
                    )
                    .with_why(
                        "a `Local` box takes no lock, two `@local` values may reach the \
                         same state behind them, and a function value the checker can't \
                         see into may touch the same graph or box the other block uses. \
                         On one side that's one thread at a time; across both it's a race \
                         [conc.async/B3, mem.resources/RL3]",
                    )
            }
            LinkSent { name, ty, bare_link } => {
                let label = if *bare_link {
                    format!("`{}` is a link into a rack", name)
                } else {
                    format!("`{}` is a `{}`, which holds a link", name, ty)
                };
                Diagnostic::error(format!("`{}` holds a link, which can't go to another task", name))
                    .with_code("E0901")
                    .with_primary(self.span, label)
                    .with_fix(
                        "copy out what the task needs before the spawn — `let id = n.id` — \
                         or hand it the whole graph: `let copy = rack.snapshot()` and use \
                         `copy` inside",
                    )
                    .with_why(
                        "a link is its node's address, and every link can write the node, \
                         so two tasks holding one would both write the same memory with \
                         nothing ordering them. A rack moves as a whole, links and all; a \
                         link on its own never crosses [mem.ownership/T2]",
                    )
            }
            LinkOutlivesRack { link, rack, via, carried } => {
                let holds = if *carried { "holds links into" } else { "lives in" };
                let (primary, fix) = match via {
                    crate::check::error::LinkEscape::Return => (
                        format!(
                            "`{}` {} `{}`, and `{}` dies when this function returns",
                            link, holds, rack, rack
                        ),
                        if *carried {
                            format!(
                                "return the nodes' data instead, or take the rack as a parameter so it outlives the call: `func …(mutate {}: Rack<…>) -> Vec<Link<…>>`",
                                rack
                            )
                        } else {
                            format!(
                                "return the node's data instead, or take the rack as a parameter so it outlives the call: `func …(mutate {}: Rack<…>) -> Link<…>`",
                                rack
                            )
                        },
                    ),
                    crate::check::error::LinkEscape::Assignment { target } => (
                        format!(
                            "`{}` outlives `{}`, and the node{} `{}` points at dies with it",
                            target, rack, if *carried { "s" } else { "" }, link
                        ),
                        format!(
                            "move `{}` out to where `{}` lives, or copy the fields you need out of the node before the scope ends",
                            rack, target
                        ),
                    ),
                };
                let headline = if *carried {
                    format!("`{}` holds links that would outlive the rack they point into", link)
                } else {
                    format!("`{}` would outlive the rack it points into", link)
                };
                Diagnostic::error(headline)
                    .with_code("E0379")
                    .with_primary(self.span, primary)
                    .with_fix(fix)
                    .with_why("a `Link<T>` is a pointer to a node, and the nodes live in the rack — so when the rack goes out of scope the node goes with it and the link dangles. Nothing else catches this: no `delete` happened, so the use-after-delete rule never looks, and a link is Copy so it escapes the scope that produced it. A link into a rack the *caller* owns is fine — that rack outlives the call")
            }
            NodeWriteNeedsWritableRack { link, rack, of_closure, lent_as } => {
                let param = lent_as.as_deref().unwrap_or(link);
                // `with_help` isn't rendered on this path — `fix` and `why` are —
                // so the actionable line goes in `with_fix`.
                let d = match rack {
                    Some(s) => Diagnostic::error(format!(
                        "cannot write this node — `{}` is only readable here",
                        s
                    ))
                    .with_code("E0378")
                    .with_primary(
                        self.span,
                        format!("writes a node in `{}` through `{}`", s, link),
                    )
                    .with_fix(if s == "self" {
                        "make the method writing: `mutate self` in its signature".to_string()
                    } else {
                        format!(
                            "make the rack writable: `mut {}` if it's a local, `mutate {}` in the signature if it's a parameter",
                            s, s
                        )
                    }),
                    None => Diagnostic::error(format!(
                        "cannot write this node — `{}` is a view",
                        link
                    ))
                    .with_code("E0378")
                    .with_primary(
                        self.span,
                        match lent_as {
                            Some(p) => format!("`{}` is a copy of `{}`, which was lent for reading, not for writing", link, p),
                            None => format!("`{}` was lent for reading, not for writing", link),
                        },
                    )
                    .with_fix(if *of_closure {
                        format!(
                            "write the node in a loop instead: `for {} in rack.nodes() {{ ... }}` where the rack is writable",
                            param
                        )
                    } else {
                        format!(
                            "say the function writes it: `mutate {}: Link<…>` in the signature — the caller then marks it `mutate {}` at the call",
                            param, param
                        )
                    }),
                };
                d.with_why("writing a node is a permission, and permission travels with the link: `n: Link<T>` is a view — it reads the node and everything reachable from it — and `mutate n: Link<T>` is the writable one. It's the same borrow-versus-mutate distinction every other type has, so no second link type is needed and no rack has to be threaded through. A view stays a view when you follow an edge, and can't be passed on as `mutate`; a writer's permission does travel along edges, because an edge only connects nodes in one rack")
            }
            UndeclaredDelete { param, operation } => {
                Diagnostic::error(format!(
                    "this can delete nodes the caller never named — declare `deleting {}`",
                    param
                ))
                .with_code("E0329")
                .with_primary(self.span, operation.clone())
                .with_help(format!(
                    "declare it: `deleting {}: Rack<…>` — or delete only links the caller handed over, as `take` parameters",
                    param
                ))
                .with_fix(format!("deleting {}", param))
                .with_why("`delete(take link)` is safe for the caller because the link is consumed at the call site — they can see the name die. A delete that chooses its own victim can't be seen from outside, so the caller's links are revoked at the call instead, and `deleting` is what tells them to expect it. `mutate` doesn't imply it: inserting and writing can't invalidate a link, deleting can")
            }

            ResourceNotConsumedOpaque { name, where_ } => {
                Diagnostic::error(format!(
                    "resource `{}` must be consumed before scope exit",
                    name
                ))
                .with_code("E0805")
                .with_primary(
                    self.span,
                    format!("scope ends after this, and `{}` is still owed", name),
                )
                .with_help(format!(
                    "consume the resource inside `{}`, then `discard {}` — or hold it \
                     somewhere the compiler can name, like a plain field",
                    name, name
                ))
                .with_fix(format!(
                    "take the resource out of `{}` and consume it",
                    name
                ))
                .with_note(format!(
                    "the resource sits in {} — there is no field path to it, so the whole of `{}` is owed rather than one field",
                    where_, name
                ))
                .with_why("resource types must be explicitly consumed — this prevents resource leaks")
            }

            LinearOverwritten { name, consume, through, payload } => {
                let d = Diagnostic::error(format!("`{}` still holds a value that has to be consumed", name))
                    .with_code("E0948")
                    .with_primary(self.span, "assigning here drops the old value without consuming it")
                    .with_why("a linear value is consumed exactly once; writing over it would throw the first one away unconsumed, which is the leak linearity rules out [mem.linear/L1]");
                match through {
                    Some(crate::Through::Caller) => d
                        .with_note(format!(
                            "`{}` is a `mutate` parameter: the caller owns the old value, so this function can't consume it",
                            name
                        ))
                        .with_fix(format!(
                            "change `{}` where it is instead of replacing it, or declare `take {}` and return the new value",
                            name, name
                        )),
                    Some(crate::Through::Link(link)) => d
                        .with_note(format!(
                            "`{}` is in the node `{}` links to, and a node can't hand out one field",
                            name, link
                        ))
                        .with_fix(format!(
                            "take the whole node out with `rack.take({})`, consume what it holds, and insert a new node",
                            link
                        )),
                    Some(crate::Through::Element(elem)) => d
                        .with_note(format!(
                            "`{}` is in `{}`, and an element can't hand out one field",
                            name, elem
                        ))
                        .with_fix("swap the whole element out with `vec.replace(i, new)` and consume the old one"),
                    None if *payload => d.with_fix(format!(
                        "move the old value out first, `mut old = {}`, consume `old`, then assign",
                        name
                    )),
                    None => d.with_fix(match consume.first() {
                        Some(call) => format!("consume it first: `{}`, then assign", call),
                        None => format!(
                            "move the old value out first, `let old = {}`, consume `old`, then assign",
                            name
                        ),
                    }),
                }
            }

            ResourceNotConsumed { name, consume, maybe } => {
                // A part of a value nobody named (`Two(…).b`): it can't be
                // reached once the expression ends.
                let unnamed = name.starts_with('(') || name.contains("(…)");
                let fix = match consume.as_slice() {
                    [] if unnamed => "bind the whole value first, `let v = …`, then pass each resource in it to something that takes it".to_string(),
                    [] => format!(
                        "pass `{}` to something that takes it, or `ensure` a call that does",
                        name
                    ),
                    [c] => format!(
                        "call `{0}` before the block ends, or `ensure {0}` right after acquiring it",
                        c
                    ),
                    calls => format!(
                        "call {} before the block ends, or `ensure` one of them right after acquiring it",
                        either(calls, "")
                    ),
                };
                Diagnostic::error(format!(
                    "resource `{}` must be consumed before scope exit",
                    name
                ))
                .with_code("E0805")
                // The span is the block's last statement, which is where the
                // scope ends — not always where the resource is. On an `if`
                // that consumes on one branch only, "resource goes out of scope
                // here" pointed at the `if` and read as nonsense.
                .with_primary(
                    self.span,
                    if *maybe {
                        format!("scope ends after this, and `{}` is still owed on a path that didn't consume it", name)
                    } else {
                        format!("scope ends after this, and `{}` is still owed", name)
                    },
                )
                .with_fix(fix)
                .with_why("resource types must be explicitly consumed — this prevents resource leaks")
            }

            ResourceLeaksOnTry { name, acquired_at, borrows: true, .. } => {
                Diagnostic::error(format!("`{}` can't be left running if this fails", name))
                    .with_code("E0881")
                    .with_primary(
                        self.span,
                        format!("the error leaves the function here, while the task `{}` still borrows from it", name),
                    )
                    .with_secondary(*acquired_at, format!("`{}` was spawned here", name))
                    .with_fix(format!(
                        "keep this call's result and `try` it after the join: `let r = …`, then `{n}.join()`, then `try r`; \
                         or catch the error and end the task before returning: `… catch e => {{ {n}.cancel() catch _ => {{}}; return e }}`",
                        n = name
                    ))
                    .with_why(
                        "a task joined where it was spawned borrows from this frame, so it has to end before anything leaves; `ensure` would make it carry what it borrows instead",
                    )
            }

            ResourceLeaksOnTry { name, acquired_at, consume, .. } => {
                Diagnostic::error(format!(
                    "`{}` would leak if this fails",
                    name
                ))
                .with_code("E0881")
                .with_primary(
                    self.span,
                    format!("the error leaves the function here, with `{}` still open", name),
                )
                .with_secondary(*acquired_at, format!("`{}` was acquired here", name))
                .with_fix(format!(
                    "add {} on the line after it's acquired",
                    ensure_call(name, consume)
                ))
                .with_why(
                    "a resource has to be consumed on every way out of the scope, and `try` is one of them",
                )
            }

            UnnamedLeaksEarly { type_name, on_try: false, .. } => {
                Diagnostic::error(format!("this `{}` leaks when the code leaves before it's finished", type_name))
                    .with_code("E1031")
                    .with_primary(
                        self.span,
                        format!("a `return`, `break` or `continue` inside this leaves before anything takes the `{}`", type_name),
                    )
                    .with_fix("work that value out first with `let`, before the resource is made, then build the value or make the call")
                    .with_why(
                        "a resource has to be consumed on every way out of the scope, and leaving from the middle of building it is one of them",
                    )
            }

            UnnamedLeaksEarly { type_name, made_at, on_try: true } => {
                Diagnostic::error(format!("this `{}` would leak if this fails", type_name))
                    .with_code("E1031")
                    .with_primary(
                        self.span,
                        format!("the error leaves the function here, before anything takes the `{}`", type_name),
                    )
                    .with_secondary(*made_at, format!("the `{}` is made here", type_name))
                    .with_fix("run the `try` first: bind its result with `let` before the resource is made, then build the value or make the call")
                    .with_why(
                        "a resource has to be consumed on every way out of the scope, and `try` is one of them",
                    )
            }

            ResourceCommitDeferred { name, acquired_at, consume } => {
                Diagnostic::error(format!("`{}` has no cleanup committed yet", name))
                    .with_code("E0882")
                    .with_primary(
                        self.span,
                        format!("this runs while `{}` has nothing scheduled to close it", name),
                    )
                    .with_secondary(*acquired_at, format!("`{}` was acquired here", name))
                    .with_fix(format!(
                        "add {} on the line after it's acquired, then use `{}` freely",
                        ensure_call(name, consume),
                        name
                    ))
                    .with_why(
                        "a panic here would leak it — nothing is scheduled to clean it up, and there are no destructors to fall back on",
                    )
            }

            EnsureConsumesNothing { name, acquired_at, consume } => {
                Diagnostic::error(format!("nothing in this `ensure` consumes `{}`", name))
                    .with_code("E0908")
                    .with_primary(
                        self.span,
                        format!("this doesn't consume `{}`, so nothing closes it at scope exit", name),
                    )
                    .with_secondary(*acquired_at, format!("`{}` was acquired here", name))
                    .with_fix(format!("call a method that takes `{}`: {}", name, ensure_call(name, consume)))
                    .with_why(
                        "`ensure` commits the cleanup its body runs, and a call that only borrows the resource is no cleanup",
                    )
            }

            ResourceDiscardedAsStatement { type_name } => {
                // `make().id` and a bare `make()` statement land here alike:
                // the resource never gets a name, so nothing can consume it.
                let short = type_name.split(['<', '.']).next().unwrap_or(type_name);
                let name = short.chars().next().map(|c| c.to_lowercase().to_string()).unwrap_or_else(|| "r".into());
                Diagnostic::error(format!(
                    "this `{}` is dropped as soon as it's made, and nothing consumes it",
                    type_name
                ))
                .with_code("E0840")
                .with_primary(self.span, format!("a `{}` is made here and dropped at the end of this expression", type_name))
                .with_help(format!(
                    "a resource has to reach a call that takes it; reading a field off it, or ignoring it, lets it fall on the floor"
                ))
                .with_fix(format!(
                    "bind it first — `let {n} = …` — read what you need from `{n}`, then consume `{n}` (or `ensure` the call right after binding it)",
                    n = name
                ))
                .with_why("a resource is consumed exactly once, by a call you write; the compiler never drops one for you, because that would skip its cleanup [mem.linear/L1]")
            }

            OwnedNotConsumed { name } => {
                Diagnostic::error(format!(
                    "`{}` was allocated with `Heap(…)` and never dropped",
                    name
                ))
                .with_code("E0837")
                .with_primary(self.span, "the value goes out of scope here, still owned")
                .with_help(format!(
                    "consume it exactly once: `drop({})`, hand it to a `take` parameter, \
                     store it in a field, or return it",
                    name
                ))
                .with_fix(format!("drop({})", name))
                .with_why(
                    "a Heap value has one owner and must be consumed exactly once \
                     (mem.linear/L1) — nothing else frees it",
                )
            }

            LinearCaptureCarried { name, ty } => {
                let ty = ty.clone().unwrap_or_else(|| "T".to_string());
                Diagnostic::error(format!(
                    "`{}` must be consumed, and a closure can't consume what it captures",
                    name
                ))
                .with_code("E0913")
                .with_primary(self.span, format!("this closure outlives its frame, so it would carry `{}` away and never let go of it", name))
                .with_fix(format!(
                    "pass it in as an argument the closure takes — a `take` parameter its \
                     caller fills:\n\n  \
                     |take {n}: {t}| {{ … }}\n\n\
                     or, if this runs once as a task, a task block, which may consume what \
                     it captures:\n\n  \
                     spawn {{ … }}",
                    n = name, t = ty
                ))
                .with_why(
                    "a closure may run any number of times, so its body can't give away \
                     what it captured [mem.closures/CM4]. One that outlives its frame moves \
                     its captures in [CM2], and a linear value moved there could never be \
                     consumed. A `take` parameter is a fresh value per call, so consuming it is fine",
                )
            }

            ConsumeLentPart { path, place, sink, returned } => {
                use crate::check::error::LentPlace as P;
                let label = match (sink, returned) {
                    (_, true) => "returning it hands it to the caller".to_string(),
                    (Some(s), _) => format!("`{}` takes ownership of it", s),
                    (None, _) => "this takes ownership of it".to_string(),
                };
                let (title, owner) = match place {
                    P::Param { root, .. } | P::Part { root, .. } => {
                        (format!("cannot give away `{}` — `{}` is borrowed, not owned", path, root), "the caller".to_string())
                    }
                    P::Capture { root, .. } => (
                        format!("cannot give away `{}` — `{}` is borrowed, not owned", path, root),
                        "the code that made the closure".to_string(),
                    ),
                    P::Const { root } => (format!("cannot give away `{}` — it's part of const `{}`", path, root), "the const".to_string()),
                    P::LoopItem { root, collection, .. } | P::With { root, collection, .. } => (
                        format!("cannot give away `{}` — `{}` is still an element of `{}`", path, root, collection),
                        format!("`{}`", collection),
                    ),
                    P::Element { container, kind: crate::check::error::Holds::Shared } if container.is_empty() => {
                        (format!("cannot give away `{}` — it's still in the `Shared`", path), "the `Shared`".to_string())
                    }
                    P::Element { container, .. } if container.is_empty() => {
                        (format!("cannot give away `{}` — it's still in its collection", path), "the collection".to_string())
                    }
                    P::Element { container, .. } => (
                        format!("cannot give away `{}` — it's still in `{}`", path, container),
                        format!("`{}`", container),
                    ),
                    P::Node { link } => (
                        format!("cannot give away `{}` — it's still in the rack node `{}` points at", path, link),
                        "the rack".to_string(),
                    ),
                };
                let mut d = Diagnostic::error(title).with_code("E0994").with_primary(self.span, label);
                let fix = match place {
                    P::Param { root, declared_at, is_mutate, of_closure } => {
                        let how = if *is_mutate { "a `mutate` parameter" } else { "a borrowed parameter" };
                        d = d.with_secondary(*declared_at, format!("`{}` is declared as {}", root, how));
                        if *is_mutate && !*returned {
                            format!("put a new value back before returning: `{} = …` on every path — or take the whole value with `take {}: …`", path, root)
                        } else if *of_closure {
                            format!("take the whole value: `|take {}: …|` — then its parts are yours to give away", root)
                        } else {
                            format!("take the whole value: `take {}: …` in the signature — then its parts are yours to give away", root)
                        }
                    }
                    P::Capture { root, closure_at } => {
                        d = d.with_secondary(*closure_at, format!("the closure borrows `{}` from here", root));
                        format!("consume `{}` outside the closure, where it's owned", path)
                    }
                    P::Const { .. } => "a const can't hand out a resource; keep it in a variable you own".to_string(),
                    P::LoopItem { root, collection, loop_at } => {
                        d = d.with_secondary(*loop_at, format!("`{}` only lends each element", collection));
                        format!("walk with `{}.consume(|take {}| …)`, which hands each element over, or take it out first with `{}.remove(i)`", collection, root, collection)
                    }
                    P::With { root, collection, with_at } => {
                        d = d.with_secondary(*with_at, format!("`{}` is reached through this, not taken out", root));
                        format!("change `{}` in place inside the block; to give the value away, take it out of `{}` first", root, collection)
                    }
                    P::Part { root, from, matched_at, is_mutate: false } => {
                        d = d.with_secondary(*matched_at, format!("`{}` comes out of borrowed `{}` here", root, from));
                        format!("take `{}` in the signature: `take {}: …`", from, from)
                    }
                    P::Part { root, from, matched_at, is_mutate: true } => {
                        d = d.with_secondary(*matched_at, format!("`{}` comes out of `{}`, lent with `mutate`, here", root, from));
                        format!("move the whole of `{from}` out and put a value back before returning: `let held = {from}`, then `{from} = …`")
                    }
                    P::Element { container, kind } => {
                        use crate::check::error::Holds as H;
                        let c = container.as_str();
                        match (kind, c.is_empty()) {
                            (H::Shared, false) => format!(
                                "take the value out of the `Shared` first: `let v = {}.take()` — then its fields are yours",
                                c
                            ),
                            (H::Shared, true) => {
                                "take the value out of the `Shared` first with its `take()` — then its fields are yours".to_string()
                            }
                            (H::Vec, false) => format!("take the element out first: `let e = {}.remove(i)` — then its fields are yours", c),
                            (H::Map, false) => format!("take the entry out first: `let e = {}.remove(key)` — then its fields are yours", c),
                            (H::Rack, false) => format!("take the node out first: `let n = {}.take(link)` — then its fields are yours", c),
                            (H::Array, _) => format!(
                                "hand on a copy: `{}.clone()` — a fixed array frees each element whole, so no part of one can leave it",
                                path
                            ),
                            (H::Other, false) => format!(
                                "take the element out of `{}` first (`remove`, `pop`, or a `consume` walk) — then its fields are yours",
                                c
                            ),
                            _ => "take the element out of its collection first (`remove`, `pop`, or a `consume` walk) — then its fields are yours".to_string(),
                        }
                    }
                    P::Node { link } => format!(
                        "take the node out of its rack first: `let n = rack.take({})` — then its fields are yours",
                        link
                    ),
                };
                d.with_fix(fix).with_why(format!(
                    "reading `{}` doesn't take it out: {} still holds it and will release it again, so consuming it here releases it twice. A resource leaves the place that owns it whole, by `take` [mem.linear/L1, mem.parameters/PM1]",
                    path, owner
                ))
            }

            ConsumeBorrowedPart { name, from, matched_at, is_mutate, sink } => {
                let label = match sink {
                    Some(s) => format!("`{}` takes ownership, and `{}` isn't yours to give", s, name),
                    None => format!("this takes ownership, and `{}` isn't yours to give", name),
                };
                let lent = if *is_mutate { "lent with `mutate`" } else { "borrowed" };
                let d = Diagnostic::error(format!(
                    "cannot give away `{}` — it's part of `{}`, which is {}",
                    name, from, lent
                ))
                .with_code("E0899")
                .with_primary(self.span, label)
                .with_secondary(*matched_at, format!("`{}` comes out of `{}` here", name, from));
                if *is_mutate {
                    d.with_fix(format!(
                        "move the whole of `{from}` out and put a value back before returning: \
                         `let held = {from}`, then `{from} = …` with a fresh value, then match `held`"
                    ))
                    .with_why(format!(
                        "the caller gets `{from}` back when this returns, `{name}` included. \
                         Matching doesn't take `{name}` out, so giving it away would hand the \
                         caller something that's gone [mem.parameters/PM1]"
                    ))
                } else {
                    d.with_fix(format!("take `{}` in the signature: `take {}: …`", from, from))
                    .with_why(format!(
                        "matching a borrowed value doesn't take it apart — the caller still holds `{}`, `{}` included, so giving `{}` away would leave them holding something that's gone. [mem.parameters/PM1, mem.linear/L1]",
                        from, name, name
                    ))
                }
            }

            GiveAwayHeldPart { name, from, bound_at, sink, takeable } => {
                let label = match sink {
                    Some(s) => format!("`{}` takes ownership, and `{}` is still in `{}`", s, name, from),
                    None => format!("this takes ownership, and `{}` is still in `{}`", name, from),
                };
                Diagnostic::error(format!(
                    "cannot give away `{}` — `{}` still holds it",
                    name, from
                ))
                .with_code("E0956")
                .with_primary(self.span, label)
                .with_secondary(*bound_at, format!("`{}` reads the box where `{}` keeps it", name, from))
                .with_fix(if *takeable {
                    format!(
                        "use `{}` where it is and let its owner free it; to move it out, \
                         empty the slot first: `take {}`",
                        name, from
                    )
                } else {
                    format!(
                        "use `{}` where it is and let its owner free it: a parameter that \
                         borrows accepts it. Nothing moves a box out of the value that \
                         holds it [mem.heap]",
                        name
                    )
                })
                .with_why(
                    "a box stored in a field belongs to what holds the field, and its \
                     release frees the box. Reading it back out with `? as` or a \
                     pattern is a borrow, so giving it away here would free it a \
                     second time [mem.heap/HP3, mem.linear/L5]"
                        .to_string(),
                )
            }

            PartOwnerChanged { owner, operation, part, from, part_at } => {
                Diagnostic::error(format!(
                    "cannot {} `{}` while `{}` reads a box inside it",
                    operation, owner, part
                ))
                .with_code("E0957")
                .with_primary(self.span, format!("`{}` goes with this, and `{}` still reads it", from, part))
                .with_secondary(*part_at, format!("`{}` reads `{}` from here to the end of its block", part, from))
                .with_fix(format!(
                    "finish with `{}` first: do this after the block that bound it",
                    part
                ))
                .with_why(
                    "a box read back out of its holder is a borrow, and the holder \
                     frees it. Giving the holder away or replacing the box while \
                     the borrow is live would leave it reading freed memory \
                     [mem.heap/HP3, mem.borrowing/S1]"
                        .to_string(),
                )
            }

            ConsumeLoopItem { name, from, by_sequence: false, loop_at, sink } => {
                let label = match sink {
                    Some(s) => format!("`{}` takes ownership, and `{}` is still in `{}`", s, name, from),
                    None => format!("this takes ownership, and `{}` is still in `{}`", name, from),
                };
                Diagnostic::error(format!(
                    "cannot give away `{}` — the loop only lends it out of `{}`",
                    name, from
                ))
                .with_code("E0902")
                .with_primary(self.span, label)
                .with_secondary(*loop_at, format!("each `{}` is borrowed from `{}`", name, from))
                .with_fix(format!("{}.clone()", name))
                .with_why(format!(
                    "a `for` loop lends each element and `{}` keeps it, so giving `{}` away would leave two owners of one value. [ctrl.loops/LP6]",
                    from, name
                ))
            }

            ConsumeLoopItem { name, from, by_sequence: true, loop_at, sink } => {
                let label = match sink {
                    Some(s) => format!("`{}` takes ownership of `{}`, which is only lent for this call", s, name),
                    None => format!("this takes ownership of `{}`, which is only lent for this call", name),
                };
                Diagnostic::error(format!(
                    "cannot give away `{}` — `{}` only lends each item to the loop body",
                    name, from
                ))
                .with_code("E0902")
                .with_primary(self.span, label)
                .with_secondary(*loop_at, format!("each `{}` is lent by `{}` for one pass of the body", name, from))
                .with_fix(format!("{}.clone()", name))
                .with_why(
                    "a sequence lends each item to the body and takes it back when the body ends, \
                     whether it walks a collection or made the item itself. Keeping one is a copy, \
                     and the copy is yours to write. [type.sequence/SEQ34]"
                        .to_string(),
                )
            }

            ConsumeWithBinding { name, from, with_at, sink } => {
                let label = match sink {
                    Some(s) => format!("`{}` takes ownership, and `{}` is still in `{}`", s, name, from),
                    None => format!("this takes ownership, and `{}` is still in `{}`", name, from),
                };
                Diagnostic::error(format!(
                    "cannot give away `{}` — `with` only lends it out of `{}`",
                    name, from
                ))
                .with_code("E0919")
                .with_primary(self.span, label)
                .with_secondary(*with_at, format!("`{}` is reached through this, not taken out", name))
                .with_fix(format!("change `{}` in place inside the block; to give the value away, take it out of `{}` first", name, from))
                .with_why(format!(
                    "`{}` still holds the value after the block, so giving `{}` away would leave two owners of one value. [mem.borrowing/W8]",
                    from, name
                ))
            }

            ConsumeBorrowedCapture { name, closure_at, ty, linear } => {
                let t = ty.as_deref().unwrap_or("…");
                let copy = if *linear {
                    String::new()
                } else {
                    format!("\n\nor give away a copy instead: `{}.clone()`", name)
                };
                Diagnostic::error(format!(
                    "cannot consume `{}` — a closure can't give away what it captured",
                    name
                ))
                .with_code("E0891")
                .with_primary(self.span, format!("this consumes `{}`", name))
                .with_secondary(*closure_at, format!("this closure captured `{}`", name))
                .with_fix(format!(
                    "pass `{n}` in instead of capturing it — a `take` parameter:\n\n  \
                     |take {n}: {t}| {{ … }}\n\n\
                     or, if this runs once as a task, a task block, which may consume what \
                     it captures:\n\n  \
                     spawn {{ … }}{copy}",
                    n = name
                ))
                .with_why(
                    "nothing says how many times a closure runs, so one `close()` in the \
                     body can be any number of closes at runtime. A `take` parameter is a \
                     new value on every call, so consuming it is fine [mem.closures/CM4]",
                )
            }

            BorrowedCaptureEscapes { path, root, ty, closure_at } => {
                Diagnostic::error(format!(
                    "`{}` is a capture — a closure can't return what it captured",
                    path
                ))
                .with_code("E0907")
                .with_primary(self.span, format!("`{}` isn't Copy, so this hands out `{}` itself", ty, path))
                .with_secondary(*closure_at, format!("this closure captured `{}`", root))
                .with_fix(format!("return a copy: `{}.clone()`", path))
                .with_why(
                    "a closure can't give away what it captured: nothing says how many \
                     times it runs, so every call would hand out the same value again, \
                     and the scope or environment that holds it still owns it \
                     [mem.closures/CM4]",
                )
            }

            EnsureReadsMoved { name, why, ensure_at } => {
                let given = format!("`{}` is given away here", name);
                let (primary, title, label, help) = match why {
                    EnsureHold::Reads => (
                        given.clone(),
                        format!("`{}` is given away while an `ensure` still reads it", name),
                        format!("this cleanup still runs at scope exit and reads `{}`", name),
                        format!(
                            "give the cleanup what it reads before it runs: move the `ensure` below its last use, \
                             or pass `{}.clone()` here",
                            name
                        ),
                    ),
                    EnsureHold::PartOf(whole) => (
                        given.clone(),
                        format!("`{}` is given away while an `ensure` still cleans up `{}`", name, whole),
                        format!("this cleanup consumes `{}` at scope exit, `{}` included", whole, name),
                        format!("give away all of `{}`, which cancels the cleanup, or ensure the parts one by one", whole),
                    ),
                    EnsureHold::AlsoCleans(other) => (
                        given.clone(),
                        format!("`{}` is given away while an `ensure` also cleans up `{}`", name, other),
                        format!("cancelling this cleanup would leave `{}` with nothing to clean it up", other),
                        format!("give `{}` and `{}` their own `ensure`", name, other),
                    ),
                    EnsureHold::CleanedTwice => (
                        format!("this cleanup runs first and gives `{}` away", name),
                        format!("`{}` is cleaned up by two `ensure`s", name),
                        format!("this cleanup runs second and would find `{}` gone", name),
                        format!("keep one `ensure` for `{}`", name),
                    ),
                };
                Diagnostic::error(title)
                    .with_code("E0977")
                    .with_primary(self.span, primary)
                    .with_secondary(*ensure_at, label)
                    .with_help(help)
                    .with_why("an `ensure` is cancelled by giving away what it cleans up (ctrl.ensure/C6); \
                               anything else it needs has to still be there when it runs")
            }

            EnsureMaybeConsumed { name, ensure_at, consumed_at } => {
                Diagnostic::error(format!(
                    "consumption of `{}` depends on which path ran",
                    name
                ))
                .with_code("E0821")
                .with_primary(*ensure_at, "cleanup scheduled here")
                .with_secondary(*consumed_at, format!("`{}` consumed only on this branch", name))
                .with_help(format!(
                    "exit inside the consuming branch (`return` right after consuming `{}`), \
                     or consume `{}` on every path",
                    name, name
                ))
                .with_fix(format!("move the exit inside the branch that consumes `{}`", name))
                .with_why("which cleanups run is decided at compile time (ctrl.ensure/C3) — a value \
                           consumed on some paths but not others has no definite answer at scope exit (C4)")
            }

            WithBlockStructuralMutation { collection, operation, via, binding_span } => {
                let (headline, primary) = match via {
                    Some(callee) => (
                        format!("`{}` can resize or reorder `{}`, and a `with` block is holding an element of it", callee, collection),
                        format!("`{}` can grow, shrink or reorder `{}` through this argument", callee, collection),
                    ),
                    None => (
                        format!("cannot {} `{}` inside `with` block", operation, collection),
                        format!("{} not allowed inside with block", operation),
                    ),
                };
                Diagnostic::error(headline)
                .with_code("E0808")
                .with_primary(self.span, primary)
                .with_secondary(*binding_span, "element borrowed here")
                .with_help("move the structural mutation outside the with block")
                .with_fix("move the structural mutation outside the with block")
                .with_why(format!(
                    "{} can reallocate or move its elements (`push` and `remove` change the buffer, \
                     `sort`, `swap` and `reverse` change which element sits where), \
                     so the borrowed element would be gone or name a different one. If the elements \
                     reference each other and get deleted individually, that is what a `Rack` \
                     is for — a node never moves, so nothing invalidates [mem.borrowing/W2]",
                    collection
                ))
            }

            UseAfterFree { name, freed_at, by: crate::FreedBy::Discard } => {
                Diagnostic::error(format!("use of discarded value: `{}`", name))
                    .with_code("E0811")
                    .with_primary(self.span, "value used here after discard")
                    .with_secondary(*freed_at, "value discarded here")
                    .with_help("remove the `discard` or restructure so the value isn't needed after this point")
                    .with_why("`discard` explicitly drops a value and invalidates its binding — using it afterwards is an error")
            }

            UseAfterFree { name, freed_at, by: crate::FreedBy::Drop } => {
                Diagnostic::error(format!("use of dropped value: `{}`", name))
                    .with_code("E0811")
                    .with_primary(self.span, "value used here after `drop`")
                    .with_secondary(*freed_at, "freed here")
                    .with_help("move the `drop` after the last use, or drop a clone")
                    .with_why("`drop(x)` frees the value where it's written and spends the binding — using it afterwards reads freed memory")
            }

            ScopeLimitedClosureEscapes { name, points_at: Some(local), via: ClosureEscape::Return, .. } => {
                let shown = if name == "<closure>" { "the returned value".to_string() } else { format!("`{name}`") };
                Diagnostic::error(format!("{shown} points at `{local}`, which dies when this function returns"))
                    .with_code("E0862")
                    .with_primary(self.span, format!("this hands back a closure that still reads `{local}`"))
                    .with_fix(format!("take `{local}` as a parameter so it outlives the call, or return a value that holds its own data"))
                    .with_why("a closure or sequence over a borrowed value lives only as long as that value (SL4), and the limit goes wherever the closure goes, inside a tuple or a struct too (SL5)")
            }

            ScopeLimitedClosureEscapes { name, points_at: Some(local), via: ClosureEscape::Caller, limiter: Limiter::LentClosure } => {
                Diagnostic::error(format!("the closure stored in `{name}` outlives `{local}`, which the caller lent only for this call"))
                    .with_code("E0862")
                    .with_primary(self.span, format!("`{name}` is the caller's and outlives this call; `{local}` is lent only for the call"))
                    .with_fix(format!("take `{local}` (`take {local}: ...`) so what's stored can carry it"))
                    .with_why("a closure passed to a borrowed parameter may point at the caller's variables instead of carrying them; a clone of it points at them too, and a closure that calls it points at it, so neither can outlive the call (CV2, SL5)")
            }

            ScopeLimitedClosureEscapes { name, points_at: Some(local), via: ClosureEscape::Caller, limiter: Limiter::Lent } => {
                Diagnostic::error(format!("the closure stored in `{name}` outlives `{local}`, which it points at"))
                    .with_code("E0862")
                    .with_primary(self.span, format!("`{name}` is the caller's and outlives this call; `{local}` is lent only for the call"))
                    .with_fix(format!("take `{local}` (`take {local}: ...`) so the closure can carry it, or build the closure from values it can keep"))
                    .with_why("a closure kept past the call carries what it captured, but a borrowed parameter isn't this function's to give, so the closure could only point at it (SL4, SL5)")
            }

            ScopeLimitedClosureEscapes { name, points_at: Some(local), via: ClosureEscape::Caller, limiter: Limiter::Own } => {
                Diagnostic::error(format!("the closure stored in `{name}` outlives `{local}`, which it points at"))
                    .with_code("E0862")
                    .with_primary(self.span, format!("`{name}` is the caller's and outlives this call; `{local}` dies when this function returns"))
                    .with_fix(format!("store a closure built right there, so it carries `{local}`, or keep `{local}` in the caller"))
                    .with_why("a closure that stays in its frame points at what it captured instead of carrying it, and a clone of it points there too, so it can't outlive any of them (CV2, MC3)")
            }

            ScopeLimitedClosureEscapes { name, points_at: Some(local), via: ClosureEscape::Task, limiter } => {
                let shown = if name == "<closure>" { "this closure".to_string() } else { format!("`{name}`") };
                let whose = match limiter {
                    Limiter::Own => format!("`{local}` dies with this frame"),
                    Limiter::Lent | Limiter::LentClosure => format!("`{local}` is the caller's, lent only for this call"),
                };
                let fix = match limiter {
                    Limiter::Own => format!("move the closure itself to the task instead of a clone, so it carries `{local}`; or join the task in this block so it borrows"),
                    Limiter::Lent | Limiter::LentClosure => format!("take `{local}` (`take {local}: ...`) and move it to the task; or join the task in this block so it borrows"),
                };
                Diagnostic::error(format!("{shown} goes to another task but points at `{local}`"))
                    .with_code("E0862")
                    .with_primary(self.span, format!("the other task may run after `{local}` is gone; {whose}"))
                    .with_fix(fix)
                    .with_why("a closure that stays in its frame points at what it captured instead of carrying it, and a clone of it points there too. A task that leaves its block, or a channel, takes it past that frame (CV2, CV3, conc.async/S5)")
            }

            ScopeLimitedClosureEscapes { name, points_at: Some(local), via: ClosureEscape::Taken, limiter } => {
                let shown = if name == "<closure>" { "this argument".to_string() } else { format!("`{name}`") };
                let whose = match limiter {
                    Limiter::Own => format!("`{local}` dies with this frame"),
                    Limiter::Lent | Limiter::LentClosure => format!("`{local}` is the caller's, lent only for this call"),
                };
                let fix = match limiter {
                    Limiter::Own => format!("pass the closure itself instead of a clone, so it carries `{local}`; or declare the parameter borrowed so the callee can't keep it"),
                    Limiter::Lent | Limiter::LentClosure => format!("take `{local}` (`take {local}: ...`) and pass it on; or declare the parameter borrowed so the callee can't keep it"),
                };
                Diagnostic::error(format!("{shown} goes to a parameter that takes it but points at `{local}`"))
                    .with_code("E0862")
                    .with_primary(self.span, format!("the callee keeps what it takes and may hold it after `{local}` is gone; {whose}"))
                    .with_fix(fix)
                    .with_why("a closure that stays in its frame points at what it captured instead of carrying it, and a clone of it points there too. A `take` parameter may keep it anywhere, another task included (CV2, CV3)")
            }

            ScopeLimitedClosureEscapes { name, points_at: Some(local), via: ClosureEscape::Boxed, limiter } => {
                let whose = match limiter {
                    Limiter::Own => format!("`{local}` dies with this frame"),
                    Limiter::Lent | Limiter::LentClosure => format!("`{local}` is the caller's, lent only for this call"),
                };
                let fix = match limiter {
                    Limiter::Own => format!("store a closure built right there, so it carries `{local}`"),
                    Limiter::Lent | Limiter::LentClosure => format!("take `{local}` (`take {local}: ...`) so what's stored can carry it"),
                };
                Diagnostic::error(format!("the closure stored in `{name}` outlives `{local}`, which it points at"))
                    .with_code("E0862")
                    .with_primary(self.span, format!("this stores it in a `Shared` box, and any handle to the box can call it after `{local}` is gone; {whose}"))
                    .with_fix(fix)
                    .with_why("a closure that stays in its frame points at what it captured instead of carrying it, and a clone of it points there too. A `Shared` box outlives the block that writes it, so what's stored there can't point into a frame (CV2, SL5)")
            }

            ScopeLimitedClosureEscapes { name, points_at: Some(local), via: ClosureEscape::Block, .. } => {
                let shown = if name == "<closure>" { "this closure".to_string() } else { format!("the closure in `{name}`") };
                Diagnostic::error(format!("{shown} outlives `{local}`, which it points at"))
                    .with_code("E0862")
                    .with_primary(self.span, format!("`{local}` ends with its block; the closure is still held after"))
                    .with_fix(format!("declare `{local}` in the block that holds the closure, or keep the closure only inside `{local}`'s block"))
                    .with_why("a closure that stays in its frame reads its captures where they live rather than copying them, so it can't outlive any of them (MC3). A Copy value is no exception")
            }

            ScopeLimitedClosureEscapes { name, points_at: None, .. } => {
                Diagnostic::error(format!(
                    "closure `{}` captures scoped borrow and cannot escape",
                    name
                ))
                .with_code("E0862")
                .with_primary(self.span, "closure would outlive its captured borrow")
                .with_fix("give the closure a value it can keep — clone what it reads, or hold the source somewhere that outlives it")
                .with_why("a closure that outlives its frame carries what it captured (CM1), but a borrow lent by a `with` block or a borrowed parameter isn't the frame's to give, so there is nothing to carry (SL2)")
            }

            PointedAtChanged { changed, holder, in_body: false } => {
                let who = holder.as_ref().map_or("a closure".to_string(), |h| format!("`{h}`"));
                let fix_who = holder.as_ref().map_or("the closure".to_string(), |h| format!("`{h}`"));
                Diagnostic::error(format!("`{changed}` changed while {who} still reads it"))
                    .with_code("E0868")
                    .with_primary(self.span, format!("this changes `{changed}`, and {who} would see the change"))
                    .with_fix(format!(
                        "if {fix_who} should see the change, hand it `{changed}` as a parameter instead of capturing it; if it should keep the value from before, finish with it before this line"
                    ))
                    .with_why("a closure that stays in its frame reads what it captured where it lives, and so does a sequence built over a variable: both borrow it (mem.closures/MC1). A borrowed variable can't change while the borrow lasts (mem.borrowing/A2), and this borrow lasts until the closure's last use")
            }

            PointedAtChanged { changed, holder, in_body: true } => {
                let who = holder.as_ref().map_or("the sequence".to_string(), |h| format!("`{h}`"));
                Diagnostic::error(format!("`{changed}` changed in a loop over {who}, which reads it"))
                    .with_code("E0868")
                    .with_primary(self.span, format!("this loop's body changes `{changed}`, and {who} reads it to find the next item"))
                    .with_fix(format!(
                        "find the items first, then change `{changed}`: for one item, end the chain in `.find(|x| …)` and use what it returns (`if ….find(|x| …)? as x {{ … }}`); for every item, end it in `.to_vec()` and loop over that"
                    ))
                    .with_why("a sequence built over a variable reads it where it lives, so it borrows it until the loop ends (mem.closures/MC1), and a borrowed variable can't change (mem.borrowing/A2). A `break` after the change doesn't end the borrow: nothing makes a sequence stop when its body answers `false`, so it may read the variable again")
            }

            PointedAtGiven { given, freed, holder } => {
                let (verb, does) = if *freed { ("freed", "frees") } else { ("given away", "gives away") };
                let who = holder.as_ref().map_or("a closure".to_string(), |h| format!("`{h}`"));
                let fix_who = holder.as_ref().map_or("the closure".to_string(), |h| format!("`{h}`"));
                Diagnostic::error(format!("`{given}` {verb} while {who} still reads it"))
                    .with_code("E0861")
                    .with_primary(self.span, format!("this {does} `{given}` while {who} can still read it"))
                    .with_fix(format!(
                        "finish with {fix_who} before this line, or hand on a copy: `{given}.clone()`"
                    ))
                    .with_why("a closure that stays in its frame reads what it captured where it lives, rather than copying it, and so does a sequence built over a variable (mem.closures/MC1, MC3). Handing the variable to a new owner, or freeing it, takes that storage away while the closure can still read it")
            }

            TaskWriteLost { name, spawn_span } => {
                Diagnostic::error(format!(
                    "`{}` is written in a task and nothing reads it back",
                    name
                ))
                .with_code("E0896")
                .with_primary(self.span, format!("this write lands on the task's own copy of `{}`", name))
                .with_secondary(*spawn_span, "the task gets a copy of every capture, and it dies with the task")
                .with_fix(format!(
                    "share the value instead: `let shared = Shared.new(…)`, capture `shared.clone()`, and write through `with shared.write() as {} {{ … }}`",
                    name
                ))
                .with_help("or return the value from the closure and read it off `join()`")
                .with_why("a task works on its own copy of what it captured, and `join()` is not a write-back — the write would be thrown away when the task ends")
            }

            HeldNodeDeleted { collection, link, holder_span, in_loop } => {
                let holder = if *in_loop { "the `for mutate` loop" } else { "the `with` block" };
                Diagnostic::error(format!(
                    "this can delete the node holding `{}`, and {} is still using it",
                    collection, holder
                ))
                .with_code("E0928")
                .with_primary(self.span, format!("the node `{}` names can be freed here", link))
                .with_secondary(*holder_span, format!("`{}` is held from here until the block ends", collection))
                .with_fix(format!(
                    "delete after the block ends, or copy what you need out of `{}` first",
                    collection
                ))
                .with_why(
                    "a node's fields live in the node, and deleting it frees them. Nodes never \
                     move, so deleting a different node is fine, but this one is where the held \
                     element lives [mem.racks/RK1, mem.borrowing/W2]",
                )
            }

            HeldEntryRemoved { collection, binding, holder_span, holder } => {
                use crate::check::EntryHolder;
                let why = "an entry that is a link, or holds a plain `Link<T>`, has no `none` to take, \
                     so a delete of its node removes the entry and the ones after it shift down";
                if *holder == EntryHolder::Call {
                    return Diagnostic::error(format!(
                        "this call can remove the entry of `{}` it is given to modify",
                        collection
                    ))
                    .with_code("E1000")
                    .with_primary(
                        self.span,
                        format!("this call can delete a node, and a delete removes every entry of `{}` that links to it", collection),
                    )
                    .with_secondary(*holder_span, format!("this entry of `{}` is lent to the call to modify", collection))
                    .with_fix(format!(
                        "delete after the call returns, or pass `{}` and the index so the call reaches the entry itself",
                        collection
                    ))
                    .with_why(format!(
                        "{}. The call would go on writing to whatever moved into its place \
                         [mem.racks/RK5, mem.racks/RK15]",
                        why
                    ));
                }
                let entry = binding.as_ref().map_or_else(|| "the held entry".to_string(), |b| format!("`{}`", b));
                let (block, fix) = if *holder == EntryHolder::ForMutate {
                    (
                        "the `for mutate` loop",
                        format!(
                            "update in the `for mutate` loop, then delete in a second, plain `for` loop over `{}`",
                            collection
                        ),
                    )
                } else {
                    (
                        "the `with` block",
                        format!("delete after the block ends, or copy what you need out of `{}` first", collection),
                    )
                };
                Diagnostic::error(format!(
                    "this delete can remove {} from `{}`, and {} is still using it",
                    entry, collection, block
                ))
                .with_code("E1000")
                .with_primary(self.span, format!("a delete removes every entry of `{}` that links to the node", collection))
                .with_secondary(*holder_span, format!("{} sits in `{}` from here until the block ends", entry, collection))
                .with_fix(fix)
                .with_why(format!(
                    "{}. The block would go on writing to whatever moved into its place \
                     [mem.racks/RK15, mem.borrowing/W2]",
                    why
                ))
            }

            PointerDangles { name, pointee, loss, lost_at, view: true } => {
                use crate::check::error::PointerLoss;
                let (what, at) = match loss {
                    // `resizes` also covers in-place reorders like `sort`,
                    // so the headline says "changed", and the label names the call.
                    PointerLoss::Resized { operation, via } => (
                        "changed".to_string(),
                        match via {
                            Some(callee) => format!("`{}` can change `{}` here", callee, pointee),
                            None => format!("this can {} `{}`", operation, pointee),
                        },
                    ),
                    PointerLoss::Moved => ("was moved".to_string(), format!("`{}` moves here", pointee)),
                    PointerLoss::Replaced => ("was replaced".to_string(), format!("`{}` is replaced here", pointee)),
                    PointerLoss::OutOfScope => ("went out of scope".to_string(), format!("`{}` is freed at the end of this block", pointee)),
                    PointerLoss::Written => ("was written".to_string(), format!("this writes the elements of `{}`", pointee)),
                };
                Diagnostic::error(format!("`{}` views part of `{}`, which {} before `{}` was done", name, pointee, what, name))
                    .with_code("E1021")
                    .with_primary(self.span, format!("`{}` is used here", name))
                    .with_secondary(*lost_at, at)
                    .with_fix(format!(
                        "finish with `{}` before `{}` changes, or cut `{}` again afterwards",
                        name, pointee, name
                    ))
                    .with_why(
                        "a `[T]` is a window onto another array's elements and doesn't own them. The array \
                         stays unchanged until the window's last use [type.arrays/AR5]",
                    )
            }

            PointerDangles { name, pointee, loss, lost_at, view: false } => {
                use crate::check::error::PointerLoss;
                let (what, at, fix) = match loss {
                    PointerLoss::Resized { operation, via } => (
                        "changed size, so its storage may have moved".to_string(),
                        match via {
                            Some(callee) => format!("`{}` can resize `{}` here", callee, pointee),
                            None => format!("this can {} `{}`, which may move its storage", operation, pointee),
                        },
                        format!("take the pointer again after the change: `{} = unsafe {}.as_ptr()`", name, pointee),
                    ),
                    PointerLoss::Moved => (
                        "was moved, and its storage went with it".to_string(),
                        format!("`{}` moves here", pointee),
                        format!("use `{}` before `{}` moves, or take a pointer into wherever it went", name, pointee),
                    ),
                    PointerLoss::Replaced => (
                        "was replaced, which freed what it held".to_string(),
                        format!("`{}` is replaced here", pointee),
                        format!("use `{}` before `{}` is replaced, or take it again after the assignment", name, pointee),
                    ),
                    // Only a `[T]` dies of a write; a raw pointer sees it.
                    PointerLoss::Written => unreachable!("only a `[T]` is killed by a write"),
                    PointerLoss::OutOfScope => (
                        "went out of scope".to_string(),
                        format!("`{}` is freed at the end of this block", pointee),
                        format!("declare `{}` where `{}` is, so it lives as long as the pointer is used", pointee, name),
                    ),
                };
                Diagnostic::error(format!("`{}` points into `{}`, which {}", name, pointee, what))
                    .with_code("E0929")
                    .with_primary(self.span, format!("`{}` is used here", name))
                    .with_secondary(*lost_at, at)
                    .with_fix(fix)
                    .with_why(
                        "a raw pointer doesn't keep what it points into alive or in place. The compiler \
                         knows where each pointer came from, so a read here is an error rather than a \
                         read of freed memory [mem.unsafe/PT3]",
                    )
            }

            PointerEscapes { pointee, into, view: true } => {
                use crate::check::error::PointerSink;
                let (headline, fix) = match into {
                    PointerSink::Return => (
                        format!("this returns a `[T]` cut from `{}`, which is freed when the function returns", pointee),
                        format!("return `{}` itself, or cut the `[T]` from a parameter", pointee),
                    ),
                    PointerSink::Place(place) => (
                        format!("`{}` outlives `{}`, so it can't hold a `[T]` cut from it", place, pointee),
                        format!("store `{}` itself", pointee),
                    ),
                    // A `[T]` parameter: what it views is the caller's.
                    PointerSink::Task(capture) if capture == pointee => (
                        format!("`{}` views the caller's array, which may be gone before the task runs", capture),
                        "take the array itself (`take v: Vec<T>`) and cut the `[T]` inside the task".to_string(),
                    ),
                    PointerSink::Task(capture) => (
                        format!("`{}` views part of `{}` and can't cross into a task", capture, pointee),
                        format!("move `{}` into the task and cut the `[T]` there", pointee),
                    ),
                    PointerSink::Sent => (
                        format!("this sends a `[T]` cut from `{}` to another task", pointee),
                        format!("send the elements in a `Vec`, or `{}` itself", pointee),
                    ),
                };
                Diagnostic::error(headline)
                    .with_code("E1022")
                    .with_primary(self.span, format!("views part of `{}`", pointee))
                    .with_fix(fix)
                    .with_why(
                        "a `[T]` doesn't own its elements, so it can't outlive the array it was cut from, \
                         and another task can't hold one. One cut from a parameter can be returned; the \
                         caller still has the array [type.arrays/AR4]",
                    )
            }

            PointerEscapes { pointee, into, view: false } => {
                use crate::check::error::PointerSink;
                let (headline, primary, fix) = match into {
                    PointerSink::Return => (
                        format!("this returns a pointer into `{}`, which is freed when the function returns", pointee),
                        format!("points into `{}`", pointee),
                        format!("return `{}` itself, or allocate with `alloc` and have the caller free it", pointee),
                    ),
                    PointerSink::Place(place) => (
                        format!("`{}` outlives `{}`, so it can't hold a pointer into it", place, pointee),
                        format!("points into `{}`, which is freed when the function returns", pointee),
                        format!("store `{}` itself, or allocate with `alloc` and free it explicitly", pointee),
                    ),
                    PointerSink::Task(capture) => (
                        format!("`{}` points into `{}` and can't cross into a task", capture, pointee),
                        format!("the task may still run after `{}` is gone", pointee),
                        format!("move `{}` into the task instead, or share it through a `Shared`", pointee),
                    ),
                    PointerSink::Sent => (
                        format!("this sends a pointer into `{}` to another task", pointee),
                        format!("the receiving task may still run after `{}` is gone", pointee),
                        format!("send `{}` itself, or share it through a `Shared`", pointee),
                    ),
                };
                Diagnostic::error(headline)
                    .with_code("E0930")
                    .with_primary(self.span, primary)
                    .with_fix(fix)
                    .with_why(
                        "a raw pointer doesn't keep what it points into alive. One into this frame's \
                         own values is good only while the frame is [mem.unsafe/PT2]",
                    )
            }

            PointerWriteUnderView { pointee, holder_span, in_loop } => {
                let holder = if *in_loop { "the `for mutate` loop" } else { "the `with` block" };
                Diagnostic::error(format!(
                    "this writes through a pointer into `{}` while {} holds a place in it",
                    pointee, holder
                ))
                .with_code("E0931")
                .with_primary(self.span, format!("writes into `{}`", pointee))
                .with_secondary(*holder_span, format!("`{}` is held from here until the block ends", pointee))
                .with_fix("write through the binding instead, or after the block ends".to_string())
                .with_why(
                    "while a binding holds a place, it's the one name that may change it. A write \
                     through a pointer would land under it and be lost or overwrite it [mem.unsafe/PT4]",
                )
            }

            InitOverLive { pointee } => Diagnostic::error(format!(
                "`init` here would lose the value `{}` holds",
                pointee
            ))
            .with_code("E1011")
            .with_primary(self.span, format!("`{}` holds a live value, and `init` drops nothing", pointee))
            .with_fix(format!("`let old = p.replace(v)` puts `v` in `{}` and hands the old value back", pointee))
            .with_why(
                "`init` is for memory that holds nothing yet. This pointer points at a variable, which \
                 always holds a value, so whatever that value owns would never be freed [mem.unsafe/PT8]",
            ),

            ArgReadsWritten { written, reader, closure: false } => {
                let holder = reader.as_ref().map_or("another argument".to_string(), |r| format!("`{}`", r));
                Diagnostic::error(format!(
                    "this call writes `{}` through one argument while another reads it",
                    written
                ))
                .with_code("E1036")
                .with_primary(self.span, format!("{} holds a `[T]` into `{}`, which a `mutate` argument writes", holder, written))
                .with_fix(
                    "pass the `[T]` as its own argument, where it's checked against the `mutate` one when the call \
                     runs, or copy out what you need before the call"
                        .to_string(),
                )
                .with_why(
                    "the callee would see the array change under a view it was told is read-only [arrays/AR8]",
                )
            }

            ArgReadsWritten { written, closure: true, .. } => Diagnostic::error(format!(
                "this call may run a closure that changes `{}` while another argument views it",
                written
            ))
            .with_code("E1036")
            .with_primary(self.span, format!("a closure passed here writes `{}`", written))
            .with_fix(format!("change `{}` before or after the call, not in a closure handed to it", written))
            .with_why(
                "a `[T]` argument points into the array. If the closure grows it, the view points at freed \
                 memory; if it writes it, a read-only view sees the change [arrays/AR5]",
            ),

            ForMutateStructuralMutation { collection, operation, via, loop_span, loop_form } => {
                // A plain `for` refuses any write to what it walks; the
                // others refuse only a resize, reorder or replacement.
                let writes = operation == "write into";
                let (headline, primary) = match via {
                    Some(callee) if writes => (
                        format!("`{}` writes into `{}`, which a `{}` is iterating", callee, collection, loop_form),
                        format!("`{}` writes into `{}` through this argument", callee, collection),
                    ),
                    Some(callee) => (
                        format!("`{}` can resize or reorder `{}`, which a `{}` is iterating", callee, collection, loop_form),
                        format!("`{}` can grow, shrink or reorder `{}` through this argument", callee, collection),
                    ),
                    None => (
                        format!("cannot {} `{}` during `{}` — invalidates iteration", operation, collection, loop_form),
                        format!("{} not allowed while `{}` is iterated", operation, collection),
                    ),
                };
                let (help, why) = if writes {
                    (
                        "walk it by index (`for i in 0..xs.len()`), or collect the changes and apply them after the loop",
                        "a `for` loop reads each item where it sits, so the collection is read-only while it runs: a write to it can free or change the item being read [ctrl.loops/LP8]",
                    )
                } else {
                    (
                        "collect changes and apply them after the loop",
                        "structural mutations (insert, remove, push, clear, and reordering with sort, swap or reverse) invalidate the iterator — elements may shift, be reallocated or change places",
                    )
                };
                Diagnostic::error(headline)
                .with_code("E0814")
                .with_primary(self.span, primary)
                .with_secondary(*loop_span, format!("`{}` is being iterated here", collection))
                .with_help(help)
                .with_why(why)
            }

            ForMutateTakeItem { item, collection, loop_span } => {
                Diagnostic::error(format!(
                    "cannot pass `{}` to `take` parameter — borrowed from `{}`",
                    item, collection
                ))
                .with_code("E0815")
                .with_primary(self.span, "would move element out of collection")
                .with_secondary(*loop_span, format!("`{}` is borrowed from `{}` during iteration", item, collection))
                .with_help(format!("clone `{}` before passing, or restructure to avoid taking ownership", item))
                .with_why("for-mutate borrows elements in place — taking ownership would leave a hole in the collection")
            }

            ResourceBoundMidChain { name, type_name, next_test } => {
                Diagnostic::error(format!("`{}` holds a `{}` that leaks if a later test fails", name, type_name))
                    .with_code("E0858")
                    .with_primary(self.span, format!("`{}` is bound here", name))
                    .with_secondary(*next_test, format!("when this is false, nothing can reach `{}` to consume it", name))
                    .with_help(format!(
                        "bind `{n}` in a test of its own and put the rest inside, where both outcomes can consume it: `if … as {n} {{ if … {{ … }} else {{ … }} }}`",
                        n = name
                    ))
                    .with_why("a resource is consumed exactly once on every path, and the else of a chain can't see what the chain bound [ctrl.flow/CF35, CF37]")
            }

            LinearWildcardDiscard { position: crate::check::error::LinearDiscardPosition::Unnamed { variant, index, arity }, type_name } => {
                let fields: Vec<&str> = (0..*arity).map(|i| if i == *index { "v" } else { "_" }).collect();
                let fix = format!("{}({})", variant, fields.join(", "));
                Diagnostic::error(format!("`{}` would silently drop the linear `{}` it carries", variant, type_name))
                    .with_code("E0816")
                    .with_primary(self.span, "a bare variant name tests the tag and leaves the payload unnamed")
                    .with_help(format!("name the payload and consume it: `{}`", fix))
                    .with_why("linear values must be consumed exactly once — a payload nobody names would leak [ER42/ER43]")
            }

            LinearWildcardDiscard { position: crate::check::error::LinearDiscardPosition::TypeTest { name }, type_name } => {
                Diagnostic::error(format!("this arm would silently drop the linear `{}` it matches", type_name))
                    .with_code("E0816")
                    .with_primary(self.span, "a type test with no binding leaves the value unnamed")
                    .with_help(format!("name the value and consume it: `{} as v`", name))
                    .with_why("linear values must be consumed exactly once — a value nobody names would leak [ER42/ER43]")
            }

            LinearWildcardDiscard { position, type_name } => {
                use crate::check::error::LinearDiscardPosition;
                let (label, help) = match position {
                    LinearDiscardPosition::Unnamed { .. } | LinearDiscardPosition::TypeTest { .. } => {
                        unreachable!("handled above")
                    }
                    LinearDiscardPosition::Scrutinee => (
                        format!("`_` would silently drop linear value of type `{}`", type_name),
                        "name the value with `name` (or `Type as name`) and consume it on every arm".to_string(),
                    ),
                    LinearDiscardPosition::Field { constructor, field, index } => {
                        let where_ = match (field, index) {
                            (Some(f), _) => format!("field `{}` of `{}`", f, constructor),
                            (None, Some(i)) => format!("field {} of `{}`", i, constructor),
                            (None, None) => format!("a field of `{}`", constructor),
                        };
                        (
                            format!("`_` discards linear `{}` payload in {}", type_name, where_),
                            "bind the linear field by name and consume it (e.g. `try value.close()`)".to_string(),
                        )
                    }
                };
                Diagnostic::error(format!(
                    "wildcard would silently drop linear value of type `{}`",
                    type_name
                ))
                .with_code("E0816")
                .with_primary(self.span, label)
                .with_help(help)
                .with_why("linear values must be consumed exactly once — a `_` here would leak the resource [ER42/ER43]")
            }
        }
    }
}


/// `` `ensure conn.close()` ``, or `` `ensure tx.commit()` or `ensure tx.rollback()` ``
/// when the type has several consuming methods and nothing says which one
/// cleans up.
/// Why `root` can't give `path` up (`KeptWhole`), as a note.
fn kept_whole_note(kept: &crate::check::error::KeptWhole, root: &str, path: &str) -> Option<String> {
    use crate::check::error::KeptWhole;
    Some(match kept {
        KeptWhole::Mutate => format!(
            "`{root}` is a `mutate` parameter: the caller gets it back whole, \
             so a part can't move out of it, even for a moment"
        ),
        KeptWhole::Borrowed => format!(
            "`{root}` is borrowed: the caller still owns it, so its parts can't move out \
             here. A `take {root}` parameter could give `{path}` away"
        ),
        KeptWhole::PartOf { from } => format!(
            "`{root}` is part of `{from}`, which is borrowed: the caller still owns it, \
             so nothing moves out of it here"
        ),
        KeptWhole::LoopItem { collection } => {
            format!("`{root}` is an element `{collection}` still holds: the loop only lends it")
        }
        KeptWhole::WithItem { collection } => {
            format!("`{root}` is an element `{collection}` still holds: `with` only lends it")
        }
        KeptWhole::Capture => format!("`{root}` is a capture: the closure reads it, it doesn't own it"),
        KeptWhole::Resource { ty } => format!(
            "`{root}` is a `@resource` `{ty}`: it moves whole, and only `{ty}`'s own \
             `take self` methods take it apart"
        ),
        KeptWhole::Heap => format!("`{root}` is a `Heap`: its payload moves out only by `mut x = *{root}`"),
        KeptWhole::HeapResource { ty } => format!(
            "`{root}` is a `Heap` of `{ty}`, which has to be consumed, and nothing takes a value back out of a `Heap`"
        ),
        KeptWhole::Node => format!(
            "`{root}` is a link: `{path}` is the node's own field, and the rack \
             still holds the node and frees the field with it"
        ),
        KeptWhole::Other => return None,
    })
}

fn ensure_call(name: &str, consume: &[String]) -> String {
    if consume.is_empty() {
        return format!("`ensure {}.<consuming method>()`", name);
    }
    either(consume, "ensure ")
}

/// `` `a` ``, `` `a` or `b` ``, `` `a`, `b` or `c` `` — each call quoted and prefixed.
fn either(calls: &[String], prefix: &str) -> String {
    let quoted: Vec<String> = calls.iter().map(|c| format!("`{}{}`", prefix, c)).collect();
    match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {}", rest.join(", "), last),
        None => String::new(),
    }
}

/// A label naming one side of a B3 conflict: `` `box` is used here``, or
/// `unnamed` when the value has no name to show.
fn side_label(name: &str, unnamed: &str, before: &str, after: &str) -> String {
    match name {
        "" => unnamed.to_string(),
        _ => format!("{before}`{name}`{after}"),
    }
}

/// Why a value of type `ty` stays on its task, given the `@local` type in it:
/// a struct or enum declared `@local`, or `any I` of an interface declared so.
fn local_label(ty: &str, marked: &str) -> String {
    match (ty == marked, marked.strip_prefix("any ")) {
        (true, Some(iface)) => format!("`{marked}` stays on its task: `{iface}` is declared `@local`"),
        (false, Some(iface)) => format!("a `{ty}` holds an `{marked}`, and `{iface}` is declared `@local`"),
        (true, None) => format!("`{marked}` is declared `@local`"),
        (false, None) => format!("a `{ty}` holds a `{marked}`, which is declared `@local`"),
    }
}

/// The label on the read that makes a write under a view wrong. A read that
/// sits above the write runs after it anyway: on a loop's next pass, or in an
/// `ensure` at block exit.
fn read_again(name: &str, read: Span, write: Span) -> String {
    if read.start < write.start {
        format!("`{name}` is read here, and this runs again after the write")
    } else {
        format!("`{name}` is still read here, after the write")
    }
}
