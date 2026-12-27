// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The stdlib declarations the compiler needs by identity. Each is marked
//! where it is declared, `@lang(field_info) public struct FieldInfo`, and the
//! checker files its `TypeId` once while registering declarations. Every pass
//! after asks for the item, never for a name.

/// One declaration the compiler relies on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LangItem {
    /// What `compare` returns. The checker registers it; nothing declares it.
    Ordering,
    FieldInfo,
    /// What a format reads a field as; `FieldInfo.wire_kind` holds one.
    WireKind,
    MethodInfo,
    VariantInfo,
    ParamInfo,
    JsonValue,
    Choices,
    /// `async.Handle<T>`, what a task block hands back.
    TaskHandle,
    /// `async.Sender<T>` and `async.Receiver<T>`, a channel's two ends.
    Sender,
    Receiver,
    /// `Sequence<T>` and `SequenceMut<T>`: nominal, but a closure at run time.
    Sequence,
    SequenceMut,
    /// `Range<T>`. A loop over a range held in a value runs its `as_sequence`.
    Range,
}

impl LangItem {
    /// The item an `@lang(…)` argument names.
    pub fn from_attr(name: &str) -> Option<Self> {
        Some(match name {
            "ordering" => LangItem::Ordering,
            "field_info" => LangItem::FieldInfo,
            "wire_kind" => LangItem::WireKind,
            "method_info" => LangItem::MethodInfo,
            "variant_info" => LangItem::VariantInfo,
            "param_info" => LangItem::ParamInfo,
            "json_value" => LangItem::JsonValue,
            "choices" => LangItem::Choices,
            "task_handle" => LangItem::TaskHandle,
            "sender" => LangItem::Sender,
            "receiver" => LangItem::Receiver,
            "sequence" => LangItem::Sequence,
            "sequence_mut" => LangItem::SequenceMut,
            "range" => LangItem::Range,
            _ => return None,
        })
    }
}
