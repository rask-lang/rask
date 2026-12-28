// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! VTable contents for interface objects: what goes in one, and what it's called.
//!
//! The offsets live in `rask_mir::vtable_layout`, because lowering picks a
//! `InterfaceCall`'s offset and this crate writes the pointers it will read.

pub use rask_mir::vtable_layout::{
    method_offset, VTABLE_ALIGN_OFFSET, VTABLE_METHODS_START, VTABLE_OWNED_COUNT_OFFSET,
    VTABLE_OWNED_ENTRIES_OFFSET, VTABLE_SIZE_OFFSET,
};

/// Metadata for a single vtable: one (concrete type, interface) pair.
#[derive(Debug, Clone)]
pub struct VTableInfo {
    /// Data section name, from monomorphization's vtable table.
    pub data_name: String,
    /// Concrete type name: "Button"
    pub concrete_type: String,
    /// Interface name: "Widget"
    pub interface_name: String,
    /// sizeof(concrete_type) in bytes
    pub concrete_size: u32,
    /// alignof(concrete_type) in bytes
    pub concrete_align: u32,
    /// Compatible methods in vtable order (interface declaration order, minus incompatible)
    pub methods: Vec<VTableMethod>,
    /// The concrete value's type, for the vtable's owned-entry list: what a
    /// box that owns the value (a moved-in one) releases, and what a crossing
    /// cuts. Described the way a container element's is; owning nothing leaves
    /// the list null.
    pub concrete_mir: Option<rask_mir::MirType>,
}

/// A single method entry in a vtable.
#[derive(Debug, Clone)]
pub struct VTableMethod {
    /// Method name: "draw"
    pub name: String,
    /// The body the slot calls; `None` when the type has none for it.
    pub func: Option<rask_mir::FuncId>,
    /// Byte offset in the vtable: 32, 40, ...
    pub vtable_offset: u32,
    /// The method takes `self` as a value in a register (a scalar, a
    /// string, a handle) rather than as the address of where it lives.
    /// A box only has the address, so the slot points at a thunk that
    /// loads the value first.
    pub self_by_value: bool,
}

impl VTableInfo {
    /// Total size of the vtable in bytes.
    pub fn byte_size(&self) -> u32 {
        VTABLE_METHODS_START + (self.methods.len() as u32) * 8
    }
}
