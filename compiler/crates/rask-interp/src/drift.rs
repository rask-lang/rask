// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Automated drift detection: verifies the interpreter handles every
//! method registered in rask-stdlib's implementation registry.
//!
//! One test loops over all registered types, constructs a dummy value,
//! and calls each method. If the interpreter returns NoSuchMethod,
//! the method is registered but not implemented — that's a bug.

use indexmap::IndexMap;
use std::sync::{Arc, Mutex, RwLock};

use crate::interp::Interpreter;
use crate::value::{FloatKind, ModuleKind, HandleInner, Value};

/// Construct a minimal dummy value for a given type name.
/// Only needs to route to the right dispatch — doesn't need valid data.
fn dummy_value(type_name: &str) -> Value {
    match type_name {
        "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" => Value::int(0),
        "i128" => Value::Int128(0),
        "u128" => Value::Uint128(0),
        "f64" => Value::Float(0.0, FloatKind::F64),
        "bool" => Value::Bool(false),
        "char" => Value::Char('a'),
        "string" => Value::String(Arc::new(Mutex::new(String::new()))),
        "bytes" => Value::Bytes(Arc::new(Vec::new())),
        "Vec" => Value::vec(vec![]),
        "Map" => Value::Map(Arc::new(Mutex::new(Default::default()))),
        "Rack" => {
            let rack = Arc::new(Mutex::new(crate::value::RackData::new()));
            crate::value::register_rack(&rack);
            Value::Rack(rack)
        }
        // A link needs a node to point at — that's the whole type.
        "Link" => {
            let rack = Arc::new(Mutex::new(crate::value::RackData::new()));
            crate::value::register_rack(&rack);
            let rack_id = rack.lock().unwrap().rack_id;
            let node = Arc::new(Mutex::new(crate::value::StructData {
                name: "Node".to_string(),
                fields: Default::default(),
                resource_id: None,
                type_args: None,
            }));
            rack.lock().unwrap().insert(Arc::clone(&node));
            Value::Link { rack_id, node }
        }
        "File" => Value::File(Arc::new(Mutex::new(None))),
        "Metadata" => Value::new_struct(
            "Metadata".to_string(),
            IndexMap::new(),
            None,
        ),
        "TcpListener" => Value::TcpListener(Arc::new(Mutex::new(crate::value::Socket::Failed))),
        "TcpConnection" => Value::TcpConnection(Arc::new(Mutex::new(crate::value::Socket::Failed))),
        "JsonValue" => Value::Enum {
            name: "JsonValue".to_string(),
            variant: "Null".to_string(),
            fields: vec![].into(),
            variant_index: 0, origin: None, type_args: None,
        },
        "Duration" => Value::Duration(0),
        "Instant" => Value::Instant(std::time::Instant::now()),
        "Path" => {
            let mut fields = IndexMap::new();
            fields.insert(
                "value".to_string(),
                Value::String(Arc::new(Mutex::new("/tmp".to_string()))),
            );
            Value::new_struct(
                "Path".to_string(),
                fields,
                None,
            )
        }
        "Handle" => Value::Handle(Arc::new(HandleInner {
            handle: Mutex::new(None),
            cancel: Default::default(),
            task_id: crate::value::next_task_id(),
        })),
        "Sender" => {
            let (tx, _rx) = crate::chan::Chan::pair(1);
            Value::Sender(tx)
        }
        "Receiver" => {
            let (_tx, rx) = crate::chan::Chan::pair(1);
            Value::Receiver(rx)
        }
        "Shared" => Value::Shared(Arc::new(RwLock::new(Value::Unit))),
        "Mutex" => Value::RaskMutex(Arc::new(Mutex::new(Value::Unit))),
        // Int rather than Unit: `Cell.get`/`replace` hand the payload back, and a
        // Unit payload makes them look unimplemented to this walk.
        "Cell" => Value::Cell(Arc::new(Mutex::new(Value::int(0)))),
        "Atomic" => Value::Atomic(Arc::new(Mutex::new(Value::int(0)))),
        _ => panic!("no dummy value for type '{type_name}'"),
    }
}

/// Map module name to ModuleKind.
fn module_kind(name: &str) -> ModuleKind {
    match name {
        "fs" => ModuleKind::Fs,
        "net" => ModuleKind::Net,
        "json" => ModuleKind::Json,
        "time" => ModuleKind::Time,
        "math" => ModuleKind::Math,
        "random" => ModuleKind::Random,
        "os" => ModuleKind::Os,
        "io" => ModuleKind::Io,
        "cli" => ModuleKind::Cli,
        _ => panic!("unknown module '{name}'"),
    }
}

// A type written in Rask has no Rust implementation in the interpreter: every
// method its stdlib declaration has must fall through the Rust layer to the
// Rask body. Read off the stub registry, so a method added to `stdlib/*.rk` is
// covered with no list to update here. The walk below covers only the
// registered primitive types, which is how a whole Rust copy of the HTTP
// module stood unnoticed (#1378).
#[test]
fn rask_implemented_types_have_no_rust_copy() {
    let mut interp = Interpreter::new();
    let reg = rask_stdlib::StubRegistry::load();
    for &type_name in rask_stdlib::registry::RASK_IMPLEMENTED_TYPES {
        let ty = reg
            .get_type(type_name)
            .unwrap_or_else(|| panic!("{type_name} is marked Rask-implemented but stdlib/*.rk doesn't declare it"));
        // The Rust layer answers some methods for every struct and enum
        // (`to_string`, `clone`, the derived comparisons). A type nobody
        // declared, of the same shape, says which: those aren't a copy.
        let shaped = |name: &str| {
            if type_name == "Method" {
                Value::Enum {
                    name: name.to_string(),
                    variant: "Get".to_string(),
                    fields: vec![].into(),
                    variant_index: 0,
                    origin: None,
                    type_args: None,
                }
            } else {
                Value::new_struct(name.to_string(), IndexMap::new(), None)
            }
        };
        let dummy = shaped(type_name);
        let control = shaped("NotAStdlibType");
        for m in &ty.methods {
            if interp.has_rust_method(control.clone(), &m.name) {
                continue;
            }
            assert!(
                !interp.has_rust_method(dummy.clone(), &m.name),
                "{type_name}.{} is implemented in stdlib/*.rk, but the interpreter also \
                 has a Rust implementation — that's the two implementations this is \
                 meant to prevent",
                m.name
            );
        }
    }
}

#[test]
fn all_registered_type_methods_implemented() {
    use rask_stdlib::registry::is_codegen_only_type;

    let mut interp = Interpreter::new();
    let reg = rask_stdlib::StubRegistry::load();
    let mut missing = Vec::new();
    for &type_name in rask_stdlib::registry::REGISTERED_TYPES {
        // Skip types that only exist for native codegen
        if is_codegen_only_type(type_name) {
            continue;
        }
        let dummy = dummy_value(type_name);
        // Written in Rask: `rask_implemented_types_have_no_rust_copy` checks
        // the opposite for these.
        if rask_stdlib::registry::is_rask_implemented(type_name) {
            continue;
        }
        for method in rask_stdlib::registry::type_method_names(type_name) {
            // A method with a Rask body in stdlib/*.rk runs that body, which
            // this bare interpreter hasn't loaded. `File.read_bytes` is one.
            let stub = reg.lookup_method(type_name, method);
            if stub.is_some_and(|m| m.has_body) {
                continue;
            }
            // Inherited from `Sequence` (type.sequence/SEQ49): a generated
            // forwarder to `as_sequence()`, Rask on both backends.
            if stub.is_none() && reg.get_type(type_name).is_some() {
                continue;
            }
            // Called on the type, `f64.from_bits(…)`, so there's no value to
            // dispatch on.
            if stub.is_some_and(|m| !m.takes_self) {
                continue;
            }
            // The compiler's own, not a method table's: `staged` only exists
            // as the source of a `with`.
            if stub.is_some_and(|m| m.builtin) {
                continue;
            }
            if !interp.has_method_dispatch(dummy.clone(), method) {
                missing.push(format!("{type_name}.{method}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "declared in stdlib/*.rk, but the interpreter answers NoSuchMethod: {}",
        missing.join(", ")
    );
}

// Every raw-pointer method has to answer. `PTR_METHODS` is the one list — the
// checker, MIR lowering and codegen all read it — and the interpreter simply
// had no entry at all, which is how `p.read()` came to be "no method on `i64`"
// (#935). Nothing checked, because the type walk above starts from
// `REGISTERED_TYPES` and a `*T` isn't a registered type.
//
// A method added to the table with a new `PtrSig` is caught by the compiler:
// `call_ptr_method` matches on the sig exhaustively. One added with an existing
// sig but an unhandled *name* is not, and this catches that.
#[test]
fn all_pointer_methods_implemented() {
    use crate::ptr::{call_ptr_method, RawPtr};
    use crate::interp::RuntimeError;

    // Points at a real buffer, so a read has something to read and the answer
    // is a value rather than an out-of-bounds panic.
    let p = RawPtr::bytes(&Arc::new(Mutex::new("ab".to_string())));

    for m in rask_stdlib::PTR_METHODS {
        // Enough arguments for the widest shape; the extras are ignored.
        let args = vec![Value::int(1), Value::RawPtr(p.clone())];
        let args = match m.sig {
            // `write` takes the value to store, not a count.
            rask_stdlib::PtrSig::Write => vec![Value::int(65)],
            // `eq`/`ne` compare against another pointer.
            rask_stdlib::PtrSig::Comparison => vec![Value::RawPtr(p.clone())],
            _ => args,
        };
        match call_ptr_method(&p, m.name, args, rask_ast::Target::LP64) {
            Err(RuntimeError::NoSuchMethod { .. }) | Err(RuntimeError::Generic(_)) => panic!(
                "`{}` is in rask-stdlib's PTR_METHODS but the interpreter has no \
                 implementation — add one in rask-interp/src/ptr.rs",
                m.name
            ),
            _ => {}
        }
    }
}

// Every registered module method has to have *an* implementation the
// interpreter can reach. Two count: Rust dispatch in `stdlib/`, or a Rask body
// in `stdlib/*.rk`, which `call_module_method` falls back to. It used to demand
// Rust, which was right when Rust was the only answer — `json.parse` is Rask now
// and that's the whole point of moving it.
#[test]
fn all_registered_module_methods_implemented() {
    let stubs = rask_stdlib::StubRegistry::load();
    let mut interp = Interpreter::new();
    for &module in rask_stdlib::registry::REGISTERED_MODULES {
        let kind = module_kind(module);
        for method in rask_stdlib::registry::module_method_names(module) {
            let in_rust = interp.has_module_dispatch(&kind, method);
            let in_rask = stubs
                .lookup_method(module, method)
                .map(|m| m.has_body)
                .unwrap_or(false);
            assert!(
                in_rust || in_rask,
                "{module}.{method} is registered in rask-stdlib with no implementation \
                 either side: no Rust dispatch in rask-interp, no Rask body in stdlib/{module}.rk"
            );
        }
    }
}

/// A stdlib enum value built in Rust carries the tag the interpreter reads off
/// that enum's declaration, so ordering and hashing treat it like one the
/// program built. Each site used to spell its own tag.
#[test]
fn rust_built_enums_carry_the_declared_tags() {
    let mut interp = Interpreter::new();
    interp.register_stdlib_enums();
    let tag = |v: &Value| match v {
        Value::Enum { variant_index, .. } => *variant_index,
        other => panic!("not an enum: {other:?}"),
    };
    for (enum_name, variant) in [
        ("IoError", "NotFound"),
        ("IoError", "Other"),
        ("IoError", "Cancelled"),
        ("JsonError", "MissingField"),
        ("ConvertError", "NotFinite"),
        ("ParseError", "OutOfRange"),
        ("SelectError", "Cancelled"),
        ("TryReceiveError", "Closed"),
        ("Ordering", "Greater"),
        ("MemoryOrder", "SeqCst"),
    ] {
        let built = Value::stdlib_enum(enum_name, variant, vec![]);
        let declared = interp.enum_variant(enum_name, variant, vec![]).unwrap();
        assert_eq!(tag(&built), tag(&declared), "{enum_name}.{variant}");
    }
    assert_eq!(tag(&Value::none()), rask_stdlib::wrappers::ABSENT_TAG);
    assert_eq!(tag(&Value::err(Value::Unit)), rask_stdlib::wrappers::ABSENT_TAG);
}

/// Module functions whose Rask body calls libc through `extern "C"`, which the
/// interpreter can't run, so it still answers them from a Rust copy. Only ever
/// shrinks: each one leaves by gaining an `@native` seam the interpreter
/// answers instead, as `fs.open` did (#1562).
const MODULE_FUNCTIONS_WITH_A_RUST_COPY: &[&str] = &[
    "fs.read_text", "fs.read_bytes", "fs.write_text", "fs.write_bytes",
    "fs.exists", "fs.read_lines", "fs.absolute_path", "fs.copy", "fs.rename",
    "fs.remove_file", "fs.create_dir", "fs.create_dir_all", "fs.append_text",
    "fs.current_dir", "fs.home_dir",
];

/// A module function written in Rask runs that body on the interpreter too.
/// The interpreter tries its Rust arms first, so a Rust copy of a function that
/// has a Rask body silently wins, and the two backends run different code:
/// `net.tcp_connect` had its address rules copied "in step" by comment.
#[test]
fn module_functions_with_a_rask_body_have_no_rust_copy() {
    let stubs = rask_stdlib::StubRegistry::load();
    let interp = Interpreter::new();
    let mut copies = Vec::new();
    for &module in rask_stdlib::registry::REGISTERED_MODULES {
        let kind = module_kind(module);
        for m in stubs.methods(module) {
            if m.has_body && interp.has_module_dispatch(&kind, &m.name) {
                copies.push(format!("{module}.{}", m.name));
            }
        }
    }
    for copy in &copies {
        assert!(
            MODULE_FUNCTIONS_WITH_A_RUST_COPY.contains(&copy.as_str()),
            "{copy} has a Rask body in stdlib/*.rk and a Rust copy in rask-interp. \
             Answer its `@native` seam instead and delete the copy"
        );
    }
    for listed in MODULE_FUNCTIONS_WITH_A_RUST_COPY {
        assert!(
            copies.iter().any(|c| c == listed),
            "{listed} no longer has a Rust copy; take it off MODULE_FUNCTIONS_WITH_A_RUST_COPY"
        );
    }
}
