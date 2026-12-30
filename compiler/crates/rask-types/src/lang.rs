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
    /// The compiler-provided containers. A program may declare its own
    /// `Rack` or `Link`, so these are recognised by declaration, never by
    /// name (#2283).
    Vec,
    Map,
    Rack,
    Link,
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
            "vec" => LangItem::Vec,
            "map" => LangItem::Map,
            "rack" => LangItem::Rack,
            "link" => LangItem::Link,
            _ => return None,
        })
    }
}

impl crate::TypeDef {
    /// The lang item this declaration is marked as, `@lang(…)`. Only the
    /// stdlib may write the attribute, so a program's type answers `None`.
    pub fn lang_item(&self) -> Option<LangItem> {
        self.attrs()
            .iter()
            .filter(|a| a.is("lang"))
            .flat_map(|a| a.args.iter().flatten())
            .find_map(|a| a.value.ident())
            .and_then(LangItem::from_attr)
    }
}
