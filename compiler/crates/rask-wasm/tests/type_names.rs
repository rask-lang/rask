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
