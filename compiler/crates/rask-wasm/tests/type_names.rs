// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The playground's interpreter keys types by name, so it renames its copy of
//! the program (`rask_interp::name_types_apart`). These suite files are the
//! programs that need it: a program type or interface named like a stdlib
//! one, a module-qualified type test, and transparent aliases.

const FILES: &[&str] = &[
    "t_type_shares_stdlib_name",
    "t_variant_literal_shares_stdlib_name",
    "t_any_interface_shadows_stdlib",
    "t_module_qualified_type_shadowed",
    "t_module_named_variant_literal_shadowed",
    "t_type_alias_structured_targets",
    "t_program_types_named_like_stdlib_in_interp",
    "t_newtype_named_like_stdlib_enum",
];

#[test]
fn the_playground_tells_same_named_types_apart() {
    let suite = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/suite");
    for name in FILES {
        let source = std::fs::read_to_string(suite.join(format!("{name}.rk"))).unwrap();
        let report = rask_wasm::Playground::new().run_tests(&source);
        assert!(report.is_ok(), "{name}: {report:?}");
    }
}

/// A newtype over a type with its own `encode` is written the way that
/// `encode` says. Native gets this wrong unless the program also encodes the
/// wrapped type directly (#2972); move this into the suite once it doesn't.
#[test]
fn a_newtype_keeps_the_encode_of_the_type_it_wraps() {
    let source = r#"
import json

struct Port {
    v: i64
}

Port implements Encode {
    func encode(self) -> string {
        return "p{self.v}"
    }
}

type Socket = Port

struct Cfg {
    w: Socket
    ws: Vec<Socket>
}

func main() {
    println(json.encode(Socket(Port(v: 2))))
    println(json.encode(Cfg(w: Socket(Port(v: 3)), ws: [Socket(Port(v: 4))])))
}
"#;
    let out = rask_wasm::Playground::new().run(source);
    assert_eq!(out.as_deref(), Ok("\"p2\"\n{\"w\":\"p3\",\"ws\":[\"p4\"]}\n"));
}
