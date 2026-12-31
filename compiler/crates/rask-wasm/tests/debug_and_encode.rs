// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `{x:debug}` and `json.encode` in the playground, which renders in its own
//! interpreter rather than through MIR: a type's own `debug` wins at any
//! depth, even one written for a single instance (#2974); a struct that reads
//! as a field renders as it; a newtype without its own `debug` or `encode`
//! renders and encodes as what it wraps (#2972).

const FILES: &[&str] = &[
    "t_debug_newtype",
    "t_part_uses_its_own_debug",
    "t_debug_wrappers",
    "t_debug_own_in_payload",
    "t_json_encode_newtype",
    "t_json_encode_self_newtype",
    "t_json_decode_self_newtype",
    "t_json_decode_self_custom",
    "t_json_generic_newtype",
    "t_newtype_holds_itself_clone",
    "t_map_newtype_key",
    "t_newtype_own_compare",
    "t_view_nested_rows",
];

#[test]
fn the_playground_renders_debug_and_encode_like_native() {
    let suite = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/suite");
    for name in FILES {
        let source = std::fs::read_to_string(suite.join(format!("{name}.rk"))).unwrap();
        let report = rask_wasm::Playground::new().run_tests(&source);
        assert!(report.is_ok(), "{name}: {report:?}");
    }
}
