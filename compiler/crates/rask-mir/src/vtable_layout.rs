// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Where things sit in a vtable.
//!
//! Layout: `[size:i64, align:i64, owned_entries:ptr, owned_count:i64, method_0:i64, …]`.
//!
//! Lowering picks the offset for a `InterfaceCall` and codegen writes the method
//! pointers, so both need this and they must agree. They didn't: the header was
//! three words in three places, and shortening it in codegen alone left every
//! `InterfaceCall` reading one word past its method — a segfault on the first
//! dispatch.
//!
//! `owned_entries` describes what the concrete value owns, the way a container
//! element's list does. The release walks it for a box that *owns* the value
//! inside it, which is the case whenever the value was moved in rather than borrowed. The checker draws
//! that line already: `boxes.push(h)` moves — using `h` afterwards is E0800 —
//! while `through_a_box(h)` borrows and leaves `h` usable. So a box in a
//! container, a struct field or a return value owns its contents and needs a
//! release for them; a box built for a call does not, and `InterfaceDrop` (which is
//! only emitted for that borrowed case) must never walk it.
//!
//! Getting that backwards is what #1144 was: the slot used to be called for
//! every box and released the value's strings, so a borrowed box decremented a
//! buffer the frame still owned. Null for a concrete type whose value owns
//! nothing.
//!
//! The list is data rather than a generated release function so that a
//! crossing can walk it too: a channel send or a spawn cuts the racks inside a
//! boxed value, which an `any I` element type can't describe (#2291).

/// Byte offset of the size field. The runtime reads it by word index.
pub const VTABLE_SIZE_OFFSET: u32 = rask_mono::runtime_abi::RASK_VTABLE_SIZE_WORD as u32 * 8;
/// Byte offset of the alignment field. The runtime reads it by word index.
pub const VTABLE_ALIGN_OFFSET: u32 = rask_mono::runtime_abi::RASK_VTABLE_ALIGN_WORD as u32 * 8;
/// Byte offset of the owned-entry list describing what the concrete value
/// owns; null when it owns nothing. The runtime reads it by word index.
pub const VTABLE_OWNED_ENTRIES_OFFSET: u32 =
    rask_mono::runtime_abi::RASK_VTABLE_OWNED_ENTRIES_WORD as u32 * 8;
/// Byte offset of that list's length.
pub const VTABLE_OWNED_COUNT_OFFSET: u32 =
    rask_mono::runtime_abi::RASK_VTABLE_OWNED_COUNT_WORD as u32 * 8;
/// Byte offset where method pointers begin.
pub const VTABLE_METHODS_START: u32 = 32;

/// Byte offset of the method at `index` among an interface's compatible methods.
pub fn method_offset(index: usize) -> u32 {
    VTABLE_METHODS_START + (index as u32) * 8
}

/// The bodies a vtable call may land in, by interface and method: one per
/// type boxed as that interface. A pass reasoning about what an
/// `InterfaceCall` hands back asks the same question of each of them that it
/// asks of a named callee.
#[derive(Debug, Default, Clone)]
pub struct VtableBodies(std::collections::HashMap<(String, String), Vec<Option<crate::FuncId>>>);

impl VtableBodies {
    /// `body` is `None` for a slot no body answers; recorded as is, so a
    /// question about that method can't be answered "every body does".
    pub fn insert(&mut self, interface: &str, method: &str, body: Option<crate::FuncId>) {
        self.0.entry((interface.to_string(), method.to_string())).or_default().push(body);
    }

    /// Every body `interface.method` may dispatch to, or `None` when no
    /// vtable for the interface is known. A slot no body answers is `None`.
    pub fn bodies(&self, interface: &str, method: &str) -> Option<&[Option<crate::FuncId>]> {
        self.0
            .get(&(interface.to_string(), method.to_string()))
            .map(Vec::as_slice)
            .filter(|b| !b.is_empty())
    }

    /// Every function some vtable slot points at. They are called from
    /// places no call site shows.
    pub fn all(&self) -> impl Iterator<Item = crate::FuncId> + '_ {
        self.0.values().flatten().flatten().copied()
    }
}
