// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! A stdlib interface default copied into a type's conformance must be
//! desugared as stdlib code: its `Solo(v: …)` calls name stdlib structs and
//! get the stdlib struct's field defaults (#3152), and a conformance written
//! in another stdlib module still gets the default (#3153).

use crate::{desugar, Desugaring};
use rask_ast::decl::{Decl, DeclKind};

fn parse(source: &str, file_id: u16) -> Vec<Decl> {
    let lex = rask_lexer::Lexer::new_with_file_id(source, file_id).tokenize();
    assert!(lex.errors.is_empty(), "lex errors: {:?}", lex.errors);
    let parsed = rask_parser::Parser::new_with_file_id(lex.tokens, 0, file_id).parse();
    assert!(parsed.errors.is_empty(), "parse errors: {:?}", parsed.errors);
    parsed.decls
}

fn conformance_method<'a>(decls: &'a [Decl], target: &str, method: &str) -> Option<String> {
    decls.iter().find_map(|d| match &d.kind {
        DeclKind::Impl(i) if format!("{:?}", i.target_ty).contains(target) && i.interface.is_some() => i
            .methods
            .iter()
            .find(|m| m.name == method)
            .map(|m| format!("{:?}", m.body)),
        _ => None,
    })
}

#[test]
fn stdlib_default_builds_stdlib_struct() {
    let stdlib = parse(
        "struct Solo { v: i64, w: i64 = 7 }\n\
         public interface Based {\n\
         \x20   func base(self) -> i64\n\
         \x20   func solo_v(self) -> i64 {\n\
         \x20       let s = Solo(v: self.base())\n\
         \x20       return s.v + s.w\n\
         \x20   }\n\
         }\n",
        900,
    );
    // The program has its own `Solo` with a different field: the copied
    // default must not look names up in the program.
    let mut program = parse(
        "struct Solo { name: string }\n\
         struct Mine { n: i64 }\n\
         Mine implements Based {\n\
         \x20   func base(self) -> i64 { return self.n }\n\
         }\n",
        0,
    );
    let out = desugar(&mut program, Desugaring::Program { stdlib: &stdlib, packages: &Default::default() });
    assert!(out.errors.is_empty(), "desugar errors: {:?}", out.errors);
    let body = conformance_method(&program, "Mine", "solo_v").expect("solo_v injected into Mine");
    assert!(body.contains("StructLit") && body.contains("\"Solo\""), "Solo(v: …) not a literal: {body}");
    assert!(body.contains("\"w\""), "stdlib field default w not filled: {body}");
    assert!(!body.contains("\"name\""), "program's Solo used: {body}");
}

#[test]
fn stdlib_conformance_in_other_module_gets_default() {
    let mut stdlib = parse(
        "public interface Pq {\n\
         \x20   func p(self) -> i64\n\
         \x20   func twice(self) -> i64 { return self.p() * 2 }\n\
         }\n",
        900,
    );
    stdlib.extend(parse(
        "public struct B64Q { public v: i64 }\n\
         B64Q implements hex.Pq {\n\
         \x20   public func p(self) -> i64 { return self.v }\n\
         }\n",
        901,
    ));
    let out = desugar(&mut stdlib, Desugaring::Stdlib);
    assert!(out.errors.is_empty(), "desugar errors: {:?}", out.errors);
    assert!(conformance_method(&stdlib, "B64Q", "twice").is_some(), "twice not injected into B64Q");
}
