// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Parser for the Rask language.
//!
//! Transforms a token stream into an abstract syntax tree.

mod hints;
mod parser;
mod diagnostic;

pub use parser::{ParseError, ParseResult, Parser};

/// A type from its source spelling — `Vec<i64>?`, `func(i64) -> bool` — read
/// by the same parser that reads programs. `None` if it isn't one type.
pub fn parse_type(src: &str) -> Option<rask_ast::ty::TypeExpr> {
    let lexed = rask_lexer::Lexer::new(src).tokenize();
    if !lexed.is_ok() {
        return None;
    }
    Parser::new(lexed.tokens).parse_whole_type()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A parsed type as its canonical spelling, for comparing against text.
    fn ts<T: std::fmt::Display>(t: &T) -> String {
        t.to_string()
    }

    fn ots(t: &Option<rask_ast::ty::TypeExpr>) -> Option<String> {
        t.as_ref().map(|t| t.to_string())
    }

    fn vts(ts: &[rask_ast::ty::TypeExpr]) -> Vec<String> {
        ts.iter().map(|t| t.to_string()).collect()
    }

    fn bts(bs: &[rask_ast::decl::Bound]) -> Vec<String> {
        bs.iter().map(|b| b.ty.to_string()).collect()
    }

    use rask_ast::expr::Literal;
    use rask_ast::decl::DeclKind;
    use rask_ast::expr::{BinOp, ExprKind, UnaryOp};
    use rask_ast::stmt::StmtKind;

    fn parse(src: &str) -> ParseResult {
        let lex_result = rask_lexer::Lexer::new(src).tokenize();
        assert!(lex_result.is_ok(), "Lex errors: {:?}", lex_result.errors);
        Parser::new(lex_result.tokens).parse()
    }

    /// An attribute above `extern` reaches the declaration, and one above a
    /// block reaches every member. They used to be parsed and dropped, so
    /// `@memory_only` on a C function did nothing.
    #[test]
    fn extern_declarations_keep_their_attributes() {
        let result = parse("@memory_only\nextern \"C\" func a()\n\n@ambient\nextern \"C\" {\n    func b()\n    func c()\n}\n");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        let attrs: Vec<(String, Vec<String>)> = result.decls.iter().filter_map(|d| match &d.kind {
            DeclKind::Extern(e) => Some((e.name.clone(), e.attrs.iter().map(|a| a.name().to_string()).collect())),
            _ => None,
        }).collect();
        assert_eq!(attrs, vec![
            ("a".to_string(), vec!["memory_only".to_string()]),
            ("b".to_string(), vec!["ambient".to_string()]),
            ("c".to_string(), vec!["ambient".to_string()]),
        ]);
    }

    /// Parse source and return the statements from the first function body.
    fn parse_body(src: &str) -> Vec<rask_ast::stmt::Stmt> {
        let wrapped = format!("func __test__() {{\n{}\n}}", src);
        let result = parse(&wrapped);
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            f.body.clone()
        } else {
            panic!("Expected function");
        }
    }

    /// Parse source wrapped in a function, expecting errors.
    fn parse_body_err(src: &str) -> ParseResult {
        let wrapped = format!("func __test__() {{\n{}\n}}", src);
        let lex_result = rask_lexer::Lexer::new(&wrapped).tokenize();
        assert!(lex_result.is_ok(), "Lex errors: {:?}", lex_result.errors);
        let result = Parser::new(lex_result.tokens).parse();
        assert!(!result.is_ok(), "Expected parse error but got success");
        result
    }

    /// ctrl.ensure/ER2: the outermost `catch` on an ensure is the ensure's
    /// handler, not a fallback for the body's value.
    #[test]
    fn ensure_catch_is_the_handler() {
        use rask_ast::{expr::ExprKind, stmt::StmtKind};
        let body = parse_body("ensure f.close() catch e => log(e)\nensure { g() } catch _ => { h() }");
        let StmtKind::Ensure { body: b, catch_handler: Some((name, handler)) } = &body[0].kind else {
            panic!("expected an ensure with a handler: {:?}", body[0].kind)
        };
        assert_eq!(name, "e");
        assert!(matches!(&b[0].kind, StmtKind::Expr(e) if matches!(e.kind, ExprKind::MethodCall { .. })));
        assert_eq!(handler.len(), 1);
        let StmtKind::Ensure { catch_handler: Some((name, _)), .. } = &body[1].kind else {
            panic!("expected the block form with a handler")
        };
        assert_eq!(name, "_");

        let err = parse_body_err("ensure f.close() else |e| { log(e) }");
        assert!(err.errors[0].message.contains("catch e =>"), "{:?}", err.errors);
        assert_eq!(err.errors.len(), 1, "the old handler's braces end the function: {:?}", err.errors);
    }

    #[test]
    fn parse_all_examples() {
        let examples_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap()
            .parent().unwrap()
            .parent().unwrap()
            .join("examples");

        for entry in std::fs::read_dir(&examples_dir).expect("examples directory not found") {
            let path = entry.unwrap().path();
            if path.extension().map(|e| e == "rask").unwrap_or(false) {
                let src = std::fs::read_to_string(&path)
                    .expect(&format!("Failed to read {}", path.display()));
                let lex_result = rask_lexer::Lexer::new(&src).tokenize();
                assert!(lex_result.is_ok(), "Lex errors in {}: {:?}", path.display(), lex_result.errors);
                let parse_result = Parser::new(lex_result.tokens).parse();
                assert!(parse_result.is_ok(), "Parse errors in {}: {:?}", path.display(), parse_result.errors);
            }
        }
    }

    #[test]
    fn parse_grouped_imports_simple() {
        let result = parse("import std.{io, fs}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        assert_eq!(result.decls.len(), 2);

        // Check first import: std.io
        if let DeclKind::Import(ref imp) = result.decls[0].kind {
            assert_eq!(imp.path, vec!["std", "io"]);
            assert!(imp.alias.is_none());
        } else {
            panic!("Expected import declaration");
        }

        // Check second import: std.fs
        if let DeclKind::Import(ref imp) = result.decls[1].kind {
            assert_eq!(imp.path, vec!["std", "fs"]);
            assert!(imp.alias.is_none());
        } else {
            panic!("Expected import declaration");
        }
    }

    #[test]
    fn parse_grouped_imports_with_alias() {
        let result = parse("import pkg.{A as X, B, C as Y}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        assert_eq!(result.decls.len(), 3);

        if let DeclKind::Import(ref imp) = result.decls[0].kind {
            assert_eq!(imp.path, vec!["pkg", "A"]);
            assert_eq!(imp.alias, Some("X".to_string()));
        } else {
            panic!("Expected import declaration");
        }

        if let DeclKind::Import(ref imp) = result.decls[1].kind {
            assert_eq!(imp.path, vec!["pkg", "B"]);
            assert!(imp.alias.is_none());
        } else {
            panic!("Expected import declaration");
        }

        if let DeclKind::Import(ref imp) = result.decls[2].kind {
            assert_eq!(imp.path, vec!["pkg", "C"]);
            assert_eq!(imp.alias, Some("Y".to_string()));
        } else {
            panic!("Expected import declaration");
        }
    }

    #[test]
    fn parse_grouped_imports_nested_path() {
        let result = parse("import std.collections.map.{HashMap, Entry}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        assert_eq!(result.decls.len(), 2);

        if let DeclKind::Import(ref imp) = result.decls[0].kind {
            assert_eq!(imp.path, vec!["std", "collections", "map", "HashMap"]);
        } else {
            panic!("Expected import declaration");
        }

        if let DeclKind::Import(ref imp) = result.decls[1].kind {
            assert_eq!(imp.path, vec!["std", "collections", "map", "Entry"]);
        } else {
            panic!("Expected import declaration");
        }
    }

    #[test]
    fn parse_grouped_imports_trailing_comma() {
        let result = parse("import pkg.{A, B,}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        assert_eq!(result.decls.len(), 2);
    }

    #[test]
    fn parse_grouped_imports_multiline() {
        let result = parse("import pkg.{\n    A,\n    B,\n    C,\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        assert_eq!(result.decls.len(), 3);
    }

    #[test]
    fn parse_grouped_imports_lazy() {
        let result = parse("import lazy pkg.{A, B}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        assert_eq!(result.decls.len(), 2);

        if let DeclKind::Import(ref imp) = result.decls[0].kind {
            assert!(imp.is_lazy);
        } else {
            panic!("Expected import declaration");
        }

        if let DeclKind::Import(ref imp) = result.decls[1].kind {
            assert!(imp.is_lazy);
        } else {
            panic!("Expected import declaration");
        }
    }

    #[test]
    fn parse_grouped_imports_empty_braces_error() {
        let result = parse("import pkg.{}");
        assert!(!result.is_ok(), "Expected error for empty braces");
    }

    // Tests for Rust syntax error messages
    #[test]
    fn rust_syntax_pub_keyword() {
        let result = parse("pub struct Point { x: i32 }");
        assert!(!result.is_ok());
        assert_eq!(result.errors[0].message, "unknown keyword 'pub'");
        assert_eq!(result.errors[0].hint.as_deref(), Some("use 'public' instead of 'pub'"));
    }

    #[test]
    fn rust_syntax_fn_keyword() {
        let result = parse("fn add(a: i32) -> i32 { return a }");
        assert!(!result.is_ok());
        assert_eq!(result.errors[0].message, "unknown keyword 'fn'");
        assert_eq!(result.errors[0].hint.as_deref(), Some("use 'func' instead of 'fn'"));
    }

    #[test]
    fn struct_optional_commas() {
        // Commas between fields
        let result = parse("struct User {\n    name: string,\n    age: i32\n}");
        assert!(result.is_ok(), "commas between struct fields should be allowed");
        // All commas
        let result = parse("struct Vec3 { x: f64, y: f64, z: f64 }");
        assert!(result.is_ok(), "single-line comma-separated struct should parse");
        // No commas (original style)
        let result = parse("struct User {\n    name: string\n    age: i32\n}");
        assert!(result.is_ok(), "newline-separated struct fields should still work");
        // Trailing comma
        let result = parse("struct Point { x: i32, y: i32, }");
        assert!(result.is_ok(), "trailing comma should be allowed");
    }

    #[test]
    fn rust_syntax_double_colon() {
        let result = parse("func main() { let x = Result::Ok }");
        assert!(!result.is_ok());
        assert_eq!(result.errors[0].message, "unexpected '::'");
        assert_eq!(result.errors[0].hint.as_deref(), Some("use '.' for paths (e.g., Result.Ok) instead of '::'"));
    }

    #[test]
    fn const_stmt_in_body_rejected() {
        let result = parse("func main() { const x = 0 }");
        assert!(!result.is_ok());
        assert_eq!(result.errors[0].message, "'const' is only for module-level constants");
        assert_eq!(result.errors[0].hint.as_deref(), Some("use 'let' for local bindings ('mut' if it needs to change)"));
    }

    #[test]
    fn rust_syntax_let_mut() {
        let result = parse("func main() { let mut counter = 0 }");
        assert!(!result.is_ok());
        assert_eq!(result.errors[0].message, "'let mut' is not Rask");
        assert_eq!(result.errors[0].hint.as_deref(), Some("'mut x = ...' declares a rebindable binding — drop the 'let'"));
    }

    /// `let mut` is one error, and the statement still parses as the `mut`
    /// binding it meant, so the name is declared for everything after it.
    #[test]
    fn let_mut_recovers_as_a_mut_binding() {
        let result = parse("func main() {\n    let mut res : Vec<string> = [\"a\"]\n    res.push(\"b\")\n}");
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        let DeclKind::Fn(ref f) = result.decls[0].kind else { panic!("expected function") };
        assert!(
            matches!(
                &f.body[0].kind,
                rask_ast::stmt::StmtKind::Mut { name, ty: Some(_), init, .. }
                    if name == "res" && matches!(init.kind, rask_ast::expr::ExprKind::Array(_))
            ),
            "first statement: {:?}", f.body[0].kind,
        );
        assert_eq!(f.body.len(), 2);
    }

    /// Same recovery for a local `const`: read as the `let` it meant.
    #[test]
    fn local_const_recovers_as_a_let_binding() {
        let result = parse("func main() {\n    const limit = 3\n    println(limit)\n}");
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        let DeclKind::Fn(ref f) = result.decls[0].kind else { panic!("expected function") };
        assert!(
            matches!(&f.body[0].kind, rask_ast::stmt::StmtKind::Let { name, .. } if name == "limit"),
            "first statement: {:?}", f.body[0].kind,
        );
    }

    #[test]
    fn doc_comments_on_structs() {
        let result = parse("/// A point.\npublic struct Point {\n    x: f64\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Struct(ref s) = result.decls[0].kind {
            assert_eq!(s.doc.as_deref(), Some("A point."));
        } else {
            panic!("Expected struct");
        }
    }

    #[test]
    fn doc_comments_on_functions() {
        let result = parse("/// Add two numbers.\npublic func add(a: i32, b: i32) -> i32 { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            assert_eq!(f.doc.as_deref(), Some("Add two numbers."));
        } else {
            panic!("Expected function");
        }
    }

    #[test]
    fn doc_comments_multiline() {
        let result = parse("/// First line.\n/// Second line.\nfunc foo() { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            assert_eq!(f.doc.as_deref(), Some("First line.\nSecond line."));
        } else {
            panic!("Expected function");
        }
    }

    #[test]
    fn doc_comments_on_methods_in_extend() {
        let result = parse("extend Foo {\n    /// Do something.\n    public func bar(self) { }\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Impl(ref i) = result.decls[0].kind {
            assert_eq!(i.methods[0].doc.as_deref(), Some("Do something."));
        } else {
            panic!("Expected impl");
        }
    }

    #[test]
    fn parse_all_stdlib_stubs() {
        let stdlib_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap()
            .parent().unwrap()
            .parent().unwrap()
            .join("stdlib");
        if !stdlib_dir.exists() { return; }
        for entry in std::fs::read_dir(&stdlib_dir).expect("stdlib directory not found") {
            let path = entry.unwrap().path();
            if path.extension().map(|e| e == "rk").unwrap_or(false) {
                let src = std::fs::read_to_string(&path)
                    .expect(&format!("Failed to read {}", path.display()));
                let lex_result = rask_lexer::Lexer::new(&src).tokenize();
                assert!(lex_result.is_ok(), "Lex errors in {}: {:?}", path.display(), lex_result.errors);
                // Stubs declare `func assert(...)` and friends so the checker
                // knows their signatures — same allowance the stub loader uses.
                let parse_result = Parser::new(lex_result.tokens)
                    .allow_keyword_fn_names()
                    .parse();
                assert!(parse_result.is_ok(), "Parse errors in {}: {:?}", path.display(), parse_result.errors);
            }
        }
    }

    #[test]
    fn no_doc_means_none() {
        let result = parse("func plain() { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            assert!(f.doc.is_none());
        } else {
            panic!("Expected function");
        }
    }

    #[test]
    fn parse_option_enum_stub() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent().unwrap().parent().unwrap().parent().unwrap()
                .join("stdlib/option.rk")
        ).unwrap();
        let result = parse(&src);
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn parse_result_type_in_func() {
        // void or E return type
        let result = parse("extend Foo {\n    public func push(mutate self, v: T) -> void or PushError<T> { }\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn parse_optional_interface_object_in_parens() {
        // `(any Shape)?` — the parenthesized form must parse (#606). The bare
        // `any Shape?` means the same: `Shape?` isn't an interface, so the `?`
        // can only wrap the object (#1308).
        let result = parse("interface Shape { func area(self) -> f64 }\nfunc f() -> (any Shape)? { return none }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);

        let result = parse("interface Shape { func area(self) -> f64 }\nfunc f() -> any Shape? { return none }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        let rask_ast::decl::DeclKind::Fn(f) = &result.decls[1].kind else { panic!("expected a function") };
        assert!(
            matches!(&f.ret_ty, Some(rask_ast::ty::TypeExpr::Optional(inner)) if matches!(**inner, rask_ast::ty::TypeExpr::Any(_))),
            "`any Shape?` should be an optional interface object: {:?}", f.ret_ty,
        );
    }

    #[test]
    fn parse_optional_result_in_parens() {
        // `(T or E)?` must parse with the trailing `?` attached to the whole
        // parenthesized result, not dropped (#606).
        let result = parse("func f() -> (i64 or string)? { return none }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn parse_rejects_paren_unit_type() {
        // () in type position is an error (type.primitives/P6)
        let result = parse("func f() -> () { }");
        assert!(!result.errors.is_empty(), "Expected parse error for `()` in type position");
        assert!(
            result.errors[0].message.contains("`()`"),
            "Expected '()' mention, got: {}", result.errors[0].message
        );
    }

    #[test]
    fn parse_rejects_one_tuple_type() {
        // (T,) 1-tuples are not supported (type.tuples/TU3)
        let result = parse("func f() -> (i32,) { }");
        assert!(!result.errors.is_empty(), "Expected parse error for 1-tuple");
        assert!(
            result.errors[0].message.contains("1-tuples"),
            "Expected '1-tuples' mention, got: {}", result.errors[0].message
        );
    }

    #[test]
    fn parse_rejects_bare_or_after_params() {
        // `func foo() or Error` — `or` must follow an explicit return type
        let result = parse("func f() or Error { }");
        assert!(!result.errors.is_empty(), "Expected parse error for bare `or`");
        assert!(
            result.errors[0].message.contains("`or` must follow an explicit return type"),
            "Expected return-type mention, got: {}", result.errors[0].message
        );
    }

    #[test]
    fn parse_elided_void_return() {
        // `func foo()` — returns void implicitly, body is valid
        let result = parse("func greet(name: string) { println(name) }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            assert!(f.ret_ty.is_none(), "Elided return should be None (→ void)");
        } else {
            panic!("Expected function");
        }
    }

    #[test]
    fn parse_explicit_void_or_error() {
        // `func foo() -> void or Error` — explicit void with error
        let result = parse("func save() -> void or Error { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn parse_bare_return_statement() {
        // `return` with no value — parser must accept
        let result = parse("func f() { return }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            if let StmtKind::Return(value) = &f.body[0].kind {
                assert!(value.is_none(), "Bare return should have no value");
            } else {
                panic!("Expected Return stmt, got {:?}", f.body[0].kind);
            }
        }
    }

    #[test]
    fn parse_func_type_param() {
        // func(T) -> R as a parameter type
        let result = parse("extend Foo {\n    public func read(self, f: func(T) -> R) -> Option<R> { }\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn parse_unsafe_method_in_extend() {
        let result = parse("extend Foo {\n    public unsafe func as_ptr(self) -> i64 { }\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn parse_comptime_method_in_extend() {
        let result = parse("extend Foo {\n    public comptime func freeze(self) -> i64 { }\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn multiline_function_params() {
        let result = parse("func add(\n    a: i32,\n    b: i32,\n) -> i32 {\n    return a + b\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            assert_eq!(f.params.len(), 2);
            assert_eq!(f.params[0].name, "a");
            assert_eq!(f.params[1].name, "b");
        } else {
            panic!("Expected function");
        }
    }

    #[test]
    fn multiline_params_no_trailing_comma() {
        let result = parse("func add(\n    a: i32,\n    b: i32\n) -> i32 { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn nested_generics_in_param_list() {
        let result = parse(
            "struct Foo { x: i32 }\nfunc process(m: Map<string, Handle<Foo>>, items: Vec<Foo>) -> i32 {\n    return 0\n}"
        );
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[1].kind {
            assert_eq!(f.params.len(), 2);
            assert_eq!(f.params[0].name, "m");
            assert!(ots(&f.params[0].ty).unwrap_or_default().contains("Handle<Foo>"));
            assert_eq!(f.params[1].name, "items");
        } else {
            panic!("Expected function");
        }
    }

    #[test]
    fn triple_nested_generics() {
        let result = parse("func foo(x: A<B<C<i32>>>) { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            assert_eq!(ots(&f.params[0].ty).as_deref(), Some("A<B<C<i32>>>"));
        } else {
            panic!("Expected function");
        }
    }

    #[test]
    fn catch_on_a_continuation_line() {
        let result = parse(
            "func foo() -> i32 or string {\n    let x = bar()\n        catch e => \"fallback\"\n    return x\n}"
        );
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn catch_same_line() {
        let result = parse(
            "func foo() -> i32 or string {\n    let x = bar() catch e => \"fallback\"\n    return x\n}"
        );
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    /// `try … else` is gone; the error names both replacements (ER45/ER46).
    #[test]
    fn try_else_points_at_the_replacements() {
        let result = parse(
            "func foo() -> i32 or string {\n    let x = try bar() else |e| \"fallback\"\n    return x\n}"
        );
        assert!(!result.is_ok());
        assert!(result.errors.iter().any(|e| e.message.contains("no `else` clause")));
    }

    /// ER14: the binder is never optional.
    #[test]
    fn catch_without_a_binder_is_rejected() {
        let result = parse(
            "func foo() -> i32 or string {\n    let x = bar() catch \"fallback\"\n    return x\n}"
        );
        assert!(!result.is_ok());
        assert!(result.errors.iter().any(|e| e.message.contains("needs a binder")));
    }

    #[test]
    fn dep_as_variable_name() {
        let result = parse("func main() {\n    let dep = 42\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    #[test]
    fn dep_in_for_loop() {
        let result = parse("func main() {\n    let deps = Vec.new()\n    for dep in deps {\n        dep\n    }\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    /// `package` was a keyword only for the manifest block, which moved to
    /// rask.toml. It's an ordinary name now.
    #[test]
    fn package_is_an_ordinary_name() {
        let result = parse("func main() {\n    let package = 1\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
    }

    // ================================================================
    // A. Newline-as-terminator edge cases
    // ================================================================

    #[test]
    fn newline_unary_minus_on_next_line() {
        // `a` then `-b` on next line = two separate statements
        let stmts = parse_body("let x = a\n-b");
        assert_eq!(stmts.len(), 2, "should be two statements");
        assert!(matches!(stmts[0].kind, StmtKind::Let { .. }));
        if let StmtKind::Expr(ref e) = stmts[1].kind {
            assert!(matches!(e.kind, ExprKind::Unary { op: UnaryOp::Neg, .. }));
        } else {
            panic!("second statement should be unary negation expression");
        }
    }

    #[test]
    fn newline_binary_op_at_end_of_line() {
        // Operator at end of line continues expression
        let stmts = parse_body("let x = 1 +\n2");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::Add, .. }));
        } else {
            panic!("expected let with binary add");
        }
    }

    #[test]
    fn newline_binary_op_at_start_of_next_line() {
        // Operator at start of next line does NOT continue — `+ 2` is a new statement
        // `+` is not a valid prefix operator, so this errors
        let stmts = parse_body("let x = 1\n2 + 3");
        // First statement: let x = 1, second: 2 + 3
        assert_eq!(stmts.len(), 2);
    }

    #[test]
    fn newline_method_chain_across_lines() {
        // `.` is in postfix-across-newline check, so this chains
        let stmts = parse_body("foo\n.bar()\n.baz()");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            assert!(matches!(e.kind, ExprKind::MethodCall { .. }));
        } else {
            panic!("expected method call chain");
        }
    }

    #[test]
    fn newline_bracket_on_next_line_is_index() {
        // `[` IS in postfix check, so arr\n[0] = arr[0]
        let stmts = parse_body("arr\n[0]");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            assert!(matches!(e.kind, ExprKind::Index { .. }));
        } else {
            panic!("expected index expression");
        }
    }

    #[test]
    fn newline_paren_on_next_line_is_new_statement() {
        // `(` is NOT in postfix check, so foo\n(bar) = two statements
        let stmts = parse_body("foo\n(bar)");
        assert_eq!(stmts.len(), 2);
    }

    #[test]
    fn newline_return_then_expr_is_void_return() {
        // return\nfoo() = void return, then foo() as new statement
        let stmts = parse_body("return\nfoo()");
        assert_eq!(stmts.len(), 2);
        assert!(matches!(stmts[0].kind, StmtKind::Return(None)));
        if let StmtKind::Expr(ref e) = stmts[1].kind {
            assert!(matches!(e.kind, ExprKind::Call { .. }));
        } else {
            panic!("expected call expression after return");
        }
    }

    #[test]
    fn newline_optional_chain_across_lines() {
        // `?.` is in postfix check
        let stmts = parse_body("x\n?.field");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            assert!(matches!(e.kind, ExprKind::OptionalField { .. }));
        } else {
            panic!("expected optional field access");
        }
    }

    #[test]
    fn newline_in_grouping_parens_does_not_continue() {
        // Grouping parens (expr) do NOT skip newlines — unlike call parens f(args)
        // (1\n+ 2) fails: after parsing `1`, newline terminates, then expects `)`
        parse_body_err("let x = (1\n+ 2)");
    }

    #[test]
    fn newline_in_call_parens_continues() {
        // Call parens DO skip newlines (parse_args calls skip_newlines)
        let stmts = parse_body("let x = foo(\n1,\n2\n)");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Call { .. }));
        } else {
            panic!("expected call");
        }
    }

    #[test]
    fn newline_infix_at_start_of_line_continues() {
        // `&&` at start of next line continues the expression
        let stmts = parse_body("let ok = a > b\n&& b > c");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::And, .. }));
        } else {
            panic!("expected let with logical and");
        }
    }

    #[test]
    fn newline_logical_op_at_end_of_line_continues() {
        // Operator at end of line continues
        let stmts = parse_body("let ok = a > b &&\nb > c");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::And, .. }));
        } else {
            panic!("expected let with logical and");
        }
    }

    #[test]
    fn newline_ambiguous_prefix_ops_do_not_continue() {
        // `+` and `-` at start of next line are new statements (prefix ambiguity)
        let stmts = parse_body("let x = a\n-b");
        assert_eq!(stmts.len(), 2);

        // Plain identifiers on next line are new statements
        let stmts = parse_body("let ok = a > b\nb > c");
        assert_eq!(stmts.len(), 2);
    }

    #[test]
    fn newline_multiple_infix_continuations() {
        // Multiple lines of infix continuation
        let stmts = parse_body("let ok = a == 1\n&& b == 2\n&& c == 3");
        assert_eq!(stmts.len(), 1);
    }

    #[test]
    fn newline_comparison_continuation() {
        // `==` at start of next line continues
        let stmts = parse_body("let ok = a\n== b");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::Eq, .. }));
        } else {
            panic!("expected let with equality");
        }
    }

    #[test]
    fn newline_pipe_continuation() {
        // `||` at start of next line continues
        let stmts = parse_body("let ok = a\n|| b");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::Or, .. }));
        } else {
            panic!("expected let with logical or");
        }
    }

    #[test]
    fn newline_deeply_chained_optional() {
        // All `?.` continue across newlines
        let stmts = parse_body("a\n?.b\n?.c\n?.d");
        assert_eq!(stmts.len(), 1);
    }

    // ================================================================
    // B. Generic vs comparison disambiguation
    // ================================================================

    #[test]
    fn generic_method_call() {
        let stmts = parse_body("obj.method<i32>(x)");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::MethodCall { ref type_args, .. } = e.kind {
                assert!(type_args.is_some(), "should have type args");
                assert_eq!(vts(type_args.as_ref().unwrap()), vec!["i32".to_string()]);
            } else {
                panic!("expected method call");
            }
        } else {
            panic!("expected expression statement");
        }
    }

    #[test]
    fn comparison_is_not_read_as_generic_call() {
        // `name < ... > (` looked like a generic call to the lookahead, which
        // accepted any token between the angle brackets.
        for src in [
            "let c = p.f < (1 >> (2))",
            "let c = lo < hi && v > (lo + hi) / 2",
            "let c = a < (b + c) && d > (e)",
            "let c = i < n && xs[i] > (0)",
            "let c = a < b || c > (d)",
        ] {
            let stmts = parse_body(src);
            match &stmts[0].kind {
                StmtKind::Let { init, .. } => assert!(
                    matches!(init.kind, ExprKind::Binary { op: BinOp::Lt | BinOp::And | BinOp::Or, .. }),
                    "{src}: {:?}", init.kind
                ),
                _ => panic!("expected let: {src}"),
            }
        }
        // `a < b >> (1)` is `a < (b >> 1)`, not `a<b>(1)` with a stray `>`.
        let stmts = parse_body("let c = a < b >> (1)");
        match &stmts[0].kind {
            StmtKind::Let { init, .. } => match &init.kind {
                ExprKind::Binary { op: BinOp::Lt, right, .. } => {
                    assert!(matches!(right.kind, ExprKind::Binary { op: BinOp::Shr, .. }))
                }
                other => panic!("expected comparison, got {other:?}"),
            },
            _ => panic!("expected let"),
        }
        parse_body("let v = Vec<(Vec<i64>, i64)>.new()");
        parse_body("let m = Map<(i64, [i64; 2]), Vec<Vec<i64>>>.new()");
        parse_body("let f = apply<func(i64) -> i64?, i64 or string>(g)");
    }

    #[test]
    fn plain_comparison_lt() {
        let stmts = parse_body("a < b");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            assert!(matches!(e.kind, ExprKind::Binary { op: BinOp::Lt, .. }));
        } else {
            panic!("expected comparison");
        }
    }

    #[test]
    fn comparison_not_generic() {
        // a < b && b > c — two comparisons joined by &&
        let stmts = parse_body("a < b && b > c");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            assert!(matches!(e.kind, ExprKind::Binary { op: BinOp::And, .. }));
        } else {
            panic!("expected logical and");
        }
    }

    #[test]
    fn nested_generics_double_gt_in_type() {
        let result = parse("func f(x: Vec<Vec<i32>>) { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            assert_eq!(ots(&f.params[0].ty).as_deref(), Some("Vec<Vec<i32>>"));
        } else {
            panic!("expected function");
        }
    }

    #[test]
    fn triple_nested_generics_gt_splitting() {
        let result = parse("func f(x: A<B<C<i32>>>) { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            assert_eq!(ots(&f.params[0].ty).as_deref(), Some("A<B<C<i32>>>"));
        } else {
            panic!("expected function");
        }
    }

    #[test]
    fn generic_construction_parses_as_a_call() {
        // The parser can't tell building a value from calling a function:
        // desugar decides from the declarations, so this stays a call here.
        let stmts = parse_body("let p = Point<f64>(x: 1.0, y: 2.0)");
        assert_eq!(stmts.len(), 1);
        let StmtKind::Let { ref init, .. } = stmts[0].kind else { panic!("expected let") };
        let ExprKind::Call { ref func, ref args } = init.kind else { panic!("expected a call, got {:?}", init.kind) };
        assert!(matches!(&func.kind, ExprKind::GenericName { name, .. } if name == "Point"));
        assert_eq!(args.iter().map(|a| a.name.as_deref()).collect::<Vec<_>>(), vec![Some("x"), Some("y")]);
    }

    #[test]
    fn generic_static_method() {
        let stmts = parse_body("Vec<i32>.new()");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            assert!(matches!(e.kind, ExprKind::MethodCall { .. }));
        } else {
            panic!("expected method call");
        }
    }

    #[test]
    fn type_name_in_comparison_not_generic() {
        // Size < limit — no `.` or `{` after `>`, so it's comparison
        let stmts = parse_body("let ok = Size < limit");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::Lt, .. }));
        } else {
            panic!("expected comparison");
        }
    }

    #[test]
    fn nested_generic_in_param() {
        let result = parse("func f(x: Map<string, Vec<i32>>) { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        if let DeclKind::Fn(ref f) = result.decls[0].kind {
            assert_eq!(ots(&f.params[0].ty).as_deref(), Some("Map<string, Vec<i32>>"));
        } else {
            panic!("expected function");
        }
    }

    #[test]
    fn right_shift_not_generic() {
        let stmts = parse_body("let x = a >> b");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::Shr, .. }));
        } else {
            panic!("expected right shift");
        }
    }

    // ================================================================
    // C. Generic function calls (spec-parser alignment)
    //
    // The spec says `sort<i32>(items)` should parse as a generic call.
    // These tests verify the parser handles this correctly.
    // ================================================================

    /// Written types print back as written, parentheses included where a
    /// function's return would otherwise swallow what follows it.
    #[test]
    fn type_source_round_trips() {
        for src in [
            "(func(i64) -> i64)?",
            "func(i64) -> i64?",
            "(func() -> i64) or IoError",
            "func() -> i64 or IoError",
            "(i64 or E)?",
            "func(i64)?",
            "Map<string, func(i64) -> i64>",
        ] {
            let ty = parse_type(src).unwrap_or_else(|| panic!("`{src}` didn't parse"));
            assert_eq!(ty.source(), src);
            assert_eq!(parse_type(&ty.source()), Some(ty));
        }
    }

    /// `src` is one call whose callee is `name` with these written type arguments.
    fn assert_generic_call(src: &str, name: &str, args: &[&str]) {
        let stmts = parse_body(src);
        assert_eq!(stmts.len(), 1);
        let StmtKind::Expr(ref e) = stmts[0].kind else { panic!("expected expression") };
        let ExprKind::Call { ref func, .. } = e.kind else { panic!("expected call, got {:?}", e.kind) };
        let ExprKind::GenericName { name: ref got, ref type_args, .. } = func.kind else {
            panic!("expected a generic name, got {:?}", func.kind)
        };
        assert_eq!(got, name);
        let written: Vec<String> = type_args.iter().map(|t| t.to_string()).collect();
        assert_eq!(written, args);
    }

    #[test]
    fn generic_call_lowercase_func() {
        assert_generic_call("sort<i32>(items)", "sort", &["i32"]);
    }

    #[test]
    fn generic_call_uppercase_with_paren() {
        assert_generic_call("Vec<i32>(items)", "Vec", &["i32"]);
    }

    #[test]
    fn generic_call_multiple_type_args() {
        assert_generic_call("convert<i32, f64>(x)", "convert", &["i32", "f64"]);
    }

    #[test]
    fn generic_call_nested_type_arg() {
        assert_generic_call("process<Vec<i32>>(items)", "process", &["Vec<i32>"]);
    }

    #[test]
    fn generic_call_array_type_arg() {
        assert_generic_call("size_of<[u16; 3]>()", "size_of", &["[u16; 3]"]);
    }

    #[test]
    fn comparison_not_generic_call_no_paren() {
        // `a < b > c` — no `(` after `>`, so both angle brackets are comparison
        // operators, not a generic argument list.
        //
        // This used to assert the result was `(a < b) > c`. P2 made comparisons
        // non-associative, so that shape is now a parse error — and the error is
        // *better* evidence than the AST was. Reading `a<b>` as a generic call
        // would consume both brackets as one construct and leave nothing to
        // chain, so a P2 complaint can only come from having read `<` and `>` as
        // two comparisons. Same question, sharper witness.
        let result = parse_body_err("a < b > c");
        assert!(
            result.errors.iter().any(|e| e.message.contains("comparisons don't chain")),
            "`a < b > c` should read as two comparisons, not a generic call: {:?}",
            result.errors,
        );
    }

    #[test]
    fn comparison_not_generic_call_parenthesized_half() {
        // The half that still has an AST to check: one comparison, `>` used as
        // an operator with a call on its right. Nothing here is a chain, so P2
        // has no opinion and the tree is observable.
        let stmts = parse_body("let ok = (a < b) > c(1)");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::Gt, .. }));
        } else {
            panic!("expected comparison");
        }
    }

    // ================================================================
    // D. Expression vs statement context
    // ================================================================

    #[test]
    fn if_as_expression() {
        let stmts = parse_body("let x = if true { 1 } else { 2 }");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::If { .. }));
        } else {
            panic!("expected let with if expression");
        }
    }

    #[test]
    fn match_as_expression() {
        let stmts = parse_body("let x = match y {\n    1 => \"a\",\n    _ => \"b\"\n}");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Match { .. }));
        } else {
            panic!("expected let with match expression");
        }
    }

    #[test]
    fn nested_if_expression() {
        let stmts = parse_body("let x = if a { if b { 1 } else { 2 } } else { 3 }");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            if let ExprKind::If { ref then_branch, .. } = init.kind {
                assert!(matches!(then_branch.kind, ExprKind::Block(_)));
            } else {
                panic!("expected if expression");
            }
        } else {
            panic!("expected let");
        }
    }

    #[test]
    fn block_as_expression() {
        let stmts = parse_body("let x = {\n    let y = 1\n    y + 1\n}");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            if let ExprKind::Block(ref block_stmts) = init.kind {
                assert_eq!(block_stmts.len(), 2);
            } else {
                panic!("expected block expression");
            }
        } else {
            panic!("expected let");
        }
    }

    // ================================================================
    // E. Closure edge cases
    // ================================================================

    #[test]
    fn closure_in_function_arg() {
        let stmts = parse_body("foo(|x| x + 1)");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::Call { ref args, .. } = e.kind {
                assert_eq!(args.len(), 1);
                assert!(matches!(args[0].expr.kind, ExprKind::Closure { .. }));
            } else {
                panic!("expected call");
            }
        } else {
            panic!("expected expression");
        }
    }

    #[test]
    fn multiple_closures_as_args() {
        let stmts = parse_body("foo(|x| x, |y| y)");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::Call { ref args, .. } = e.kind {
                assert_eq!(args.len(), 2);
                assert!(matches!(args[0].expr.kind, ExprKind::Closure { .. }));
                assert!(matches!(args[1].expr.kind, ExprKind::Closure { .. }));
            } else {
                panic!("expected call with two closure args");
            }
        } else {
            panic!("expected expression");
        }
    }

    #[test]
    fn empty_closure() {
        let stmts = parse_body("let f = || { 42 }");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            if let ExprKind::Closure { ref params, .. } = init.kind {
                assert!(params.is_empty());
            } else {
                panic!("expected closure");
            }
        } else {
            panic!("expected let");
        }
    }

    #[test]
    fn bitwise_or_not_confused_with_closure() {
        let stmts = parse_body("let x = a | b");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::BitOr, .. }));
        } else {
            panic!("expected bitwise or");
        }
    }

    // ================================================================
    // F. Operator interaction edge cases
    // ================================================================

    #[test]
    fn range_in_array_index() {
        let stmts = parse_body("let x = arr[1..3]");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            if let ExprKind::Index { ref index, .. } = init.kind {
                assert!(matches!(index.kind, ExprKind::Range { .. }));
            } else {
                panic!("expected index expression");
            }
        } else {
            panic!("expected let");
        }
    }

    #[test]
    fn try_with_method_chain() {
        // try binds at PREFIX_BP (23), `.` at 25, so `.bar()` chains inside try
        let stmts = parse_body("let x = try foo().bar()");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            if let ExprKind::Try { ref expr, .. } = init.kind {
                // The inner expression should be the method chain foo().bar()
                assert!(matches!(expr.kind, ExprKind::MethodCall { .. }));
            } else {
                panic!("expected try expression, got {:?}", init.kind);
            }
        } else {
            panic!("expected let");
        }
    }

    #[test]
    fn optional_chaining_multiple() {
        let stmts = parse_body("let x = a?.b?.c");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            // The outer should be ?.c on something
            if let ExprKind::OptionalField { ref object, field: ref f, .. } = init.kind {
                assert_eq!(f, "c");
                assert!(matches!(object.kind, ExprKind::OptionalField { .. }));
            } else {
                panic!("expected optional field chain");
            }
        } else {
            panic!("expected let");
        }
    }

    #[test]
    fn null_coalescing_chain() {
        let stmts = parse_body("let x = a ?? b ?? c");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::NullCoalesce { .. }));
        } else {
            panic!("expected null coalescing");
        }
    }

    #[test]
    fn cast_binds_tighter_than_add() {
        // `as` has bp=21, `+` has (19,20), so (a as i32) + b
        let stmts = parse_body("let x = a as i32 + b");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            if let ExprKind::Binary { op: BinOp::Add, ref left, .. } = init.kind {
                assert!(matches!(left.kind, ExprKind::Cast { .. }));
            } else {
                panic!("expected add with cast on left");
            }
        } else {
            panic!("expected let");
        }
    }

    #[test]
    fn negation_of_method_call() {
        // PREFIX_BP (23) < postfix (25), so `-` applies to result of foo.bar()
        let stmts = parse_body("let x = -foo.bar()");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            if let ExprKind::Unary { op: UnaryOp::Neg, ref operand, .. } = init.kind {
                assert!(matches!(operand.kind, ExprKind::MethodCall { .. }));
            } else {
                panic!("expected negation of method call");
            }
        } else {
            panic!("expected let");
        }
    }

    // ================================================================
    // G. Multi-line construct edge cases
    // ================================================================

    #[test]
    fn multiline_function_call() {
        let stmts = parse_body("foo(\n    a,\n    b,\n    c\n)");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::Call { ref args, .. } = e.kind {
                assert_eq!(args.len(), 3);
            } else {
                panic!("expected call");
            }
        } else {
            panic!("expected expression");
        }
    }

    #[test]
    fn if_else_across_newlines() {
        let stmts = parse_body("if x > 0 {\n    a\n}\nelse {\n    b\n}");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::If { ref else_branch, .. } = e.kind {
                assert!(else_branch.is_some(), "should have else branch");
            } else {
                panic!("expected if expression");
            }
        } else {
            panic!("expected expression");
        }
    }

    #[test]
    fn match_with_multiline_block_arm() {
        let stmts = parse_body("match x {\n    1 => {\n        foo()\n        bar()\n    },\n    _ => baz()\n}");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::Match { ref arms, .. } = e.kind {
                assert_eq!(arms.len(), 2);
            } else {
                panic!("expected match");
            }
        } else {
            panic!("expected expression");
        }
    }

    #[test]
    fn chained_methods_with_generic_across_lines() {
        let stmts = parse_body("obj\n.method<T>()\n.other()");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::MethodCall { ref method, .. } = e.kind {
                assert_eq!(method, "other");
            } else {
                panic!("expected method call chain");
            }
        } else {
            panic!("expected expression");
        }
    }

    // ================================================================
    // H. Additional stress tests for combined edge cases
    // ================================================================

    #[test]
    fn generic_call_inside_method_chain() {
        // sort<i32>(items).len() — generic call then method chain
        let stmts = parse_body("sort<i32>(items).len()");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::MethodCall { ref method, ref object, .. } = e.kind {
                assert_eq!(method, "len");
                assert!(matches!(object.kind, ExprKind::Call { .. }));
            } else {
                panic!("expected method call on generic call result");
            }
        } else {
            panic!("expected expression");
        }
    }

    #[test]
    fn generic_in_if_condition() {
        // Generic call in a condition context (no brace exprs allowed)
        let stmts = parse_body("if is_valid<i32>(x) {\n    ok()\n}");
        assert_eq!(stmts.len(), 1);
    }

    #[test]
    fn comparison_with_parens_disambiguated() {
        // (a < b) > (c) — parenthesized comparison, not generic
        let stmts = parse_body("let x = (a < b) > (c)");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            assert!(matches!(init.kind, ExprKind::Binary { op: BinOp::Gt, .. }));
        } else {
            panic!("expected comparison");
        }
    }

    #[test]
    fn nested_function_call_with_comparison_not_generic() {
        // f(g(x < y)) — the `)` from g() should prevent generic scan
        // x < y is a comparison passed to g(), result passed to f()
        let stmts = parse_body("f(g(x < y))");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::Call { ref args, .. } = e.kind {
                assert_eq!(args.len(), 1);
                // The arg should be g(...), itself a call
                if let ExprKind::Call { args: ref inner_args, .. } = args[0].expr.kind {
                    assert_eq!(inner_args.len(), 1);
                    // Inner arg: x < y (comparison)
                    assert!(matches!(inner_args[0].expr.kind, ExprKind::Binary { op: BinOp::Lt, .. }));
                } else {
                    panic!("expected inner call");
                }
            } else {
                panic!("expected outer call");
            }
        } else {
            panic!("expected expression");
        }
    }

    #[test]
    fn multiline_closure_in_arg() {
        let stmts = parse_body("foo(|x| {\n    let y = x + 1\n    y\n})");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Expr(ref e) = stmts[0].kind {
            if let ExprKind::Call { ref args, .. } = e.kind {
                assert_eq!(args.len(), 1);
                assert!(matches!(args[0].expr.kind, ExprKind::Closure { .. }));
            } else {
                panic!("expected call with closure");
            }
        } else {
            panic!("expected expression");
        }
    }

    #[test]
    fn question_mark_on_next_line_chains() {
        // `?` is in postfix-across-newline check
        let stmts = parse_body("let x = try foo()\nlet y = bar()");
        assert_eq!(stmts.len(), 2);
    }

    #[test]
    fn return_with_value_same_line() {
        let stmts = parse_body("return foo()");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Return(Some(ref e)) = stmts[0].kind {
            assert!(matches!(e.kind, ExprKind::Call { .. }));
        } else {
            panic!("expected return with value");
        }
    }

    // mem.closures/CP2: typed mutable-borrow parameter `|mutate x: T|`
    #[test]
    fn closure_mutate_param_with_type() {
        let stmts = parse_body("let f = |mutate x: Item| { x.level += 1 }");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            if let ExprKind::Closure { ref params, .. } = init.kind {
                assert_eq!(params.len(), 1);
                assert_eq!(params[0].name, "x");
                assert!(params[0].is_mutate, "expected is_mutate = true");
                assert_eq!(ots(&params[0].ty).as_deref(), Some("Item"));
            } else {
                panic!("expected closure, got {:?}", init.kind);
            }
        } else {
            panic!("expected let binding");
        }
    }

    // `|mutate x|` names neither feature. Captures are inferred from the body
    // (MC1), so there is nothing to annotate; only parameters go between the
    // pipes (CP3), and a `mutate` parameter names its type (CP2).
    //
    // Two earlier messages here were worse. The first asked for a type, which
    // turns it into the parameter form — a different thing, accepted in
    // silence. The second called mutable capture unimplemented and pointed at
    // a `Shared` box; it is implemented, by inference, and the box is a real
    // cost for something the program already has.
    #[test]
    fn closure_mutate_on_a_capture_points_at_the_inferred_form() {
        let result = parse_body_err("let f = |mutate x| { x }");
        let e = result.errors.iter()
            .find(|e| e.message.contains("`mutate` on the capture `x`"))
            .unwrap_or_else(|| panic!("expected the capture message, got {:?}", result.errors));
        assert!(
            e.hint.as_deref().is_some_and(|h| h.contains("drop it")),
            "the fix is to write nothing, not to add a type: {:?}", e.hint
        );
        assert!(
            e.why.as_deref().is_some_and(|w| w.contains("mem.closures/MC1")),
            "should cite the rule that says captures are inferred: {:?}", e.why
        );
    }

    // Existing untyped closure params still parse as read-only borrows (CP1).
    #[test]
    fn closure_untyped_param_still_works() {
        let stmts = parse_body("let f = |x| x * 2");
        assert_eq!(stmts.len(), 1);
        if let StmtKind::Let { ref init, .. } = stmts[0].kind {
            if let ExprKind::Closure { ref params, .. } = init.kind {
                assert_eq!(params.len(), 1);
                assert!(!params[0].is_mutate);
                assert!(!params[0].is_take);
                assert!(params[0].ty.is_none());
            } else {
                panic!("expected closure");
            }
        } else {
            panic!("expected let binding");
        }
    }

    /// Extract the first declaration as a function.
    fn parse_fn(src: &str) -> rask_ast::decl::FnDecl {
        let result = parse(src);
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Fn(ref f) => f.clone(),
            _ => panic!("expected function"),
        }
    }

    // #313: `where` clauses parse. A bound on an implicit single-letter generic
    // creates the type param (equivalent to `<T: Comparable>`).
    #[test]
    fn where_clause_implicit_generic() {
        let f = parse_fn("func pick(a: T, b: T) -> T where T: Comparable { return a }");
        let t = f.type_params.iter().find(|p| p.name == "T").expect("T param");
        assert_eq!(bts(&t.bounds), vec!["Comparable".to_string()]);
    }

    // Multiple `+`-separated bounds in a where clause.
    #[test]
    fn where_clause_multiple_bounds() {
        let f = parse_fn("func s(x: T) where T: Comparable + Debug { }");
        let t = f.type_params.iter().find(|p| p.name == "T").expect("T param");
        assert_eq!(bts(&t.bounds), vec!["Comparable".to_string(), "Debug".to_string()]);
    }

    // Each bound knows where it was written, so a bad one is reported there (#1483).
    #[test]
    fn each_bound_carries_its_span() {
        let src = "func s<T: Comparable + io.Writer>(x: T) where T: Debug { }";
        let f = parse_fn(src);
        let t = f.type_params.iter().find(|p| p.name == "T").expect("T param");
        let written: Vec<&str> = t.bounds.iter().map(|b| &src[b.span.start..b.span.end]).collect();
        assert_eq!(written, ["Comparable", "io.Writer", "Debug"]);
    }

    // A where bound merges into an explicitly-declared type param, not a duplicate.
    #[test]
    fn where_clause_merges_into_explicit_param() {
        let f = parse_fn("func echo<T>(x: T) -> T where T: Comparable { return x }");
        assert_eq!(f.type_params.len(), 1);
        assert_eq!(f.type_params[0].name, "T");
        assert_eq!(bts(&f.type_params[0].bounds), vec!["Comparable".to_string()]);
    }

    // Full order: generics → params → return → where, across lines.
    #[test]
    fn where_clause_on_its_own_line() {
        let f = parse_fn(
            "func complex<K, V>(map: Map<K, V>, key: K) -> V\n    where K: HashKey, V: Clone\n{ return key }",
        );
        let k = f.type_params.iter().find(|p| p.name == "K").expect("K param");
        let v = f.type_params.iter().find(|p| p.name == "V").expect("V param");
        assert_eq!(bts(&k.bounds), vec!["HashKey".to_string()]);
        assert_eq!(bts(&v.bounds), vec!["Clone".to_string()]);
    }

    // Generic interface bound inside a where clause: `where T: Iterator<Item>`.
    #[test]
    fn where_clause_generic_bound() {
        let f = parse_fn("func run(x: T) where T: Iterator<Item> { }");
        let t = f.type_params.iter().find(|p| p.name == "T").expect("T param");
        assert_eq!(bts(&t.bounds), vec!["Iterator<Item>".to_string()]);
    }

    // CD1: one interface per block. A second name after `implements` is a
    // parse error that says how to split it.
    #[test]
    fn extend_conformance_list_rejected() {
        let result = parse("Bag implements Countable, Sizable { }");
        assert!(!result.is_ok(), "a comma list of interfaces should not parse");
        let msg = &result.errors[0].message;
        assert!(msg.contains("second interface"), "got: {msg}");
    }

    #[test]
    fn extend_single_conformance() {
        let result = parse("Bag implements Countable { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Impl(ref i) => {
                assert_eq!(ots(&i.interface).as_deref(), Some("Countable"));
                assert_eq!(ts(&i.target_ty), "Bag");
            }
            _ => panic!("expected extend block"),
        }
    }

    // Plain `extend T { }` has no declared conformances.
    #[test]
    fn extend_plain_no_conformance() {
        let result = parse("extend Bag { }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Impl(ref i) => assert!(i.interface.is_none()),
            _ => panic!("expected impl"),
        }
    }

    // A non-method member in an interface body used to spin the body loop forever —
    // nothing consumed the token and the loop condition stayed true (#1164).
    // Each of these has to report and then recover onto the method below it.
    #[test]
    fn interface_body_member_errors_instead_of_hanging() {
        // Each case is one bad member followed by one real method. The method
        // list matters as much as the error count: recovery that stops mid-way
        // through the bad member parses its remainder as another signature and
        // invents a method nobody wrote, which a conformer is then blamed for
        // not providing. `@allow(dead_code)` did exactly that, yielding
        // ["allow", "go"] with a single error, and an error count alone said
        // the case passed.
        for src in [
            "interface Thing {\n    const N = 3\n    func go(self) -> i64\n}",
            "interface Thing {\n    struct Nested { a: i64 }\n    func go(self) -> i64\n}",
            "interface Thing {\n    public\n    func go(self) -> i64\n}",
            "interface Thing {\n    @allow(dead_code)\n    func go(self) -> i64\n}",
            "interface Thing {\n    @allow(dead_code)\n    go(self) -> i64\n}",
        ] {
            let result = parse(src);
            assert!(!result.is_ok(), "expected an error for:\n{src}");
            assert_eq!(result.errors.len(), 1, "expected one error for:\n{src}\ngot {:?}", result.errors);
            match result.decls[0].kind {
                DeclKind::Interface(ref t) => {
                    let names: Vec<&str> = t.methods.iter().map(|m| m.name.as_str()).collect();
                    assert_eq!(names.len(), 1, "invented a method for:\n{src}\ngot {names:?}");
                }
                _ => panic!("expected interface for:\n{src}"),
            }
        }
    }

    // AT1/AT4/AT5: `type Out`, with its bound and its default, is an interface
    // member the parser keeps. It used to hang the body loop, then (once that
    // was guarded) report as unimplemented.
    #[test]
    fn interface_body_holds_associated_types() {
        let result = parse(
            "interface Mul {\n    type Out\n    type Key: Comparable\n    type Same = Self\n\
             \n    func mul(self, rhs: f64) -> Self.Out\n}",
        );
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Interface(ref t) => {
                let names: Vec<&str> = t.assoc_types.iter().map(|a| a.name.as_str()).collect();
                assert_eq!(names, ["Out", "Key", "Same"]);
                assert_eq!(bts(&t.assoc_types[1].bounds), ["Comparable"]);
                assert_eq!(ots(&t.assoc_types[2].default).as_deref(), Some("Self"));
                assert_eq!(t.methods.len(), 1);
                assert_eq!(ots(&t.methods[0].ret_ty).as_deref(), Some("Self.Out"));
            }
            _ => panic!("expected interface"),
        }
    }

    // GT1/GT4/GT5: an interface's type parameters, with bounds and defaults. These
    // used to be skipped without being recorded, so the name resolved to
    // nothing in the signatures and every conformance failed claiming a missing
    // method the block plainly had (#1164).
    #[test]
    fn interface_records_its_type_params() {
        let result = parse("interface Mul<Rhs = Self, K: Comparable> {\n    func mul(self, rhs: Rhs) -> Self\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Interface(ref t) => {
                assert_eq!(t.name, "Mul");
                let names: Vec<&str> = t.type_params.iter().map(|p| p.name.as_str()).collect();
                assert_eq!(names, ["Rhs", "K"]);
                assert_eq!(ots(&t.type_params[0].default).as_deref(), Some("Self"));
                assert_eq!(bts(&t.type_params[1].bounds), ["Comparable"]);
                assert_eq!(t.methods.len(), 1);
            }
            _ => panic!("expected interface"),
        }
    }

    // AT2: `type Out = Meters` in the conformance. The extend loop used to
    // reject it outright ("Expected 'func', found 'type'").
    #[test]
    fn extend_block_records_assoc_bindings() {
        let result = parse(
            "Meters implements Mul<f64> {\n    type Out = Meters\n\
             \n    func mul(self, k: f64) -> Meters { return self }\n}",
        );
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Impl(ref i) => {
                assert_eq!(ots(&i.interface).as_deref(), Some("Mul<f64>"));
                assert_eq!(i.assoc_bindings.len(), 1);
                assert_eq!(i.assoc_bindings[0].name, "Out");
                assert_eq!(ts(&i.assoc_bindings[0].ty), "Meters");
                assert_eq!(i.methods.len(), 1);
            }
            _ => panic!("expected extend"),
        }
    }

    // `duck interface` sets the structural flag.
    #[test]
    fn duck_interface_flag() {
        let result = parse("duck interface Frobber { func frob(self) -> i64 }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Interface(ref t) => {
                assert!(t.is_duck);
                assert_eq!(t.name, "Frobber");
            }
            _ => panic!("expected interface"),
        }
    }

    // A plain interface is not duck.
    #[test]
    fn plain_interface_not_duck() {
        let result = parse("interface Greeter { func greet(self) -> string }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Interface(ref t) => assert!(!t.is_duck),
            _ => panic!("expected interface"),
        }
    }

    // `duck` is an ordinary identifier anywhere but in front of `interface`.
    #[test]
    fn duck_scoped_still_identifiers() {
        let stmts = parse_body("let duck = 3\nlet scoped = duck + 1");
        assert_eq!(stmts.len(), 2);
    }

    // FD1: struct field declared defaults parse into Field.default.
    #[test]
    fn struct_field_defaults() {
        let result = parse("struct Config { public host: string\npublic port: i32 = 8080\nverbose: bool = false }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Struct(ref s) => {
                assert!(s.fields[0].default.is_none(), "host has no default");
                match s.fields[1].default.as_ref().map(|e| &e.kind) {
                    Some(ExprKind::Int(8080, _)) => {}
                    other => panic!("expected port default 8080, got {other:?}"),
                }
                match s.fields[2].default.as_ref().map(|e| &e.kind) {
                    Some(ExprKind::Bool(false)) => {}
                    other => panic!("expected verbose default false, got {other:?}"),
                }
            }
            _ => panic!("expected struct"),
        }
    }

    // E18-E20: field annotations parse into Field.attrs: a name and arguments.
    #[test]
    fn struct_field_annotations() {
        let result = parse(
            "struct ApiUser {\n@rename(\"user_name\")\npublic name: string\n@skip\npublic cache_key: string\n@default(0)\npublic login_count: i32 }",
        );
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Struct(ref s) => {
                let shown: Vec<Vec<String>> = s
                    .fields
                    .iter()
                    .map(|f| f.attrs.iter().map(|a| a.to_string()).collect())
                    .collect();
                assert_eq!(shown, vec![
                    vec!["rename(\"user_name\")".to_string()],
                    vec!["skip".to_string()],
                    vec!["default(0)".to_string()],
                ]);
                let rename = s.fields[0].attrs[0].positional().and_then(|v| v.string());
                let rename = rename.as_deref();
                assert_eq!(rename, Some("user_name"));
                assert!(s.fields[1].attrs[0].args.is_none());
            }
            _ => panic!("expected struct"),
        }
    }

    // AN5: a user annotation named through its package, with labelled
    // arguments. Brackets and strings keep their commas.
    #[test]
    fn a_package_qualified_attachment() {
        let result = parse(
            "struct Form {\n@liba.validate(max: 3, names: [\"a, b\", \"c\"])\ncode: i64 }",
        );
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        let DeclKind::Struct(ref s) = result.decls[0].kind else { panic!("expected struct") };
        let attr = &s.fields[0].attrs[0];
        assert_eq!(attr.path, vec!["liba".to_string(), "validate".to_string()]);
        assert_eq!(attr.arg("max").and_then(|v| v.literal()), Some(Literal::Int(3)));
        assert_eq!(attr.arg("names").map(|v| v.to_string()).as_deref(), Some("[\"a, b\", \"c\"]"));
        assert!(!attr.is("validate"));
    }

    // A value is an expression; only `@allow` and friends take rule names,
    // whose `/` and `-` are part of the name. A string reads the way it does
    // anywhere: `{0}` is an interpolation, `\{` an escaped brace.
    #[test]
    fn attribute_values_are_expressions() {
        let result = parse(
            "@allow(idiom/duck-interface)\nstruct S {\n@default(-1.5)\na: f64\n@default(Color.Red)\nb: Color\n@message(\"nf {id}\")\nc: i64\n@rename(\"\\{x\\}\")\nd: i64 }",
        );
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        let DeclKind::Struct(ref s) = result.decls[0].kind else { panic!("expected struct") };
        assert_eq!(s.attrs[0].positional().and_then(|v| v.rule_name()), Some("idiom/duck-interface"));
        let a = s.fields[0].attrs[0].positional().unwrap();
        assert_eq!(a.literal(), Some(Literal::Float(-1.5)));
        let b = s.fields[1].attrs[0].positional().unwrap();
        assert!(matches!(b.expr().map(|e| &e.kind), Some(rask_ast::expr::ExprKind::Field { .. })));
        let c = s.fields[2].attrs[0].positional().unwrap();
        assert!(matches!(c.expr().map(|e| &e.kind), Some(rask_ast::expr::ExprKind::StringInterp(_))));
        let d = s.fields[3].attrs[0].positional().and_then(|v| v.string());
        assert_eq!(d.as_deref(), Some("{x}"));
    }

    // CC2: `Ring<T> implements Show where T: Show` captures the condition.
    #[test]
    fn extend_conditional_conformance() {
        let result = parse("Ring<T> implements Show where T: Show { func show(self) -> string { return \"r\" } }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Impl(ref i) => {
                assert_eq!(ots(&i.interface).as_deref(), Some("Show"));
                let t = i.where_bounds.iter().find(|tp| tp.name == "T").expect("T bound");
                assert_eq!(bts(&t.bounds), vec!["Show".to_string()]);
            }
            _ => panic!("expected impl"),
        }
    }

    // AN1: annotation declarations parse — fields, defaults, visibility.
    #[test]
    fn annotation_decl_basic() {
        let result = parse("public annotation @validate {\n    min: i64 = 0\n    max: i64\n}");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Annotation(ref a) => {
                assert_eq!(a.name, "validate");
                assert!(a.is_pub);
                assert_eq!(a.fields.len(), 2);
                assert_eq!(a.fields[0].name, "min");
                assert!(a.fields[0].default.is_some());
                assert_eq!(a.fields[1].name, "max");
                assert!(a.fields[1].default.is_none());
            }
            _ => panic!("expected annotation declaration"),
        }
    }

    // AN1: a declaration is a keyword, a sigiled name, and a field body —
    // nothing else. `on` was a targets clause once; it is gone (AN2 deleted).
    #[test]
    fn annotation_decl_has_no_targets_clause() {
        let result = parse("annotation @route on func {\n    path: str\n}");
        assert!(!result.is_ok(), "`on` should no longer parse as a targets clause");
    }

    // AN1: methods are rejected — annotations are pure data.
    #[test]
    fn annotation_decl_rejects_methods() {
        let result = parse("annotation @bad {\n    func evil(self) { }\n}");
        assert!(!result.is_ok());
        assert!(
            result.errors.iter().any(|e| e.message.contains("annotations cannot have methods")),
            "got: {:?}", result.errors
        );
    }

    // AN1: the name keeps its `@` — the bare form points at the sigiled one.
    #[test]
    fn annotation_decl_without_sigil_errors() {
        let result = parse("annotation validate {\n    max: i64\n}");
        assert!(!result.is_ok());
        assert!(
            result.errors.iter().any(|e| e.message.contains("keep their `@` sigil")),
            "got: {:?}", result.errors
        );
    }

    // `annotation` stays usable as an ordinary identifier.
    #[test]
    fn annotation_still_identifier() {
        let stmts = parse_body("let annotation = 3\nlet x = annotation + 1");
        assert_eq!(stmts.len(), 2);
    }

    // Comma-separated single-line form parses too.
    #[test]
    fn annotation_decl_single_line() {
        let result = parse("annotation @alias { names: [str; 4], weight: i64 = 1 }");
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        match result.decls[0].kind {
            DeclKind::Annotation(ref a) => assert_eq!(a.fields.len(), 2),
            _ => panic!("expected annotation declaration"),
        }
    }

    /// Every name inside a `{hole}` carries its own place in the file, however
    /// deep it sits and whatever escapes or delimiter came before it. Only the
    /// top few node kinds used to be moved there, so an error about a closure
    /// body inside a string pointed near the top of the file (#1515).
    #[test]
    fn interpolation_spans_are_file_positions() {
        let src = concat!(
            "func main() {\n",
            "    println(\"a\\tb {f(|| { return zz })}\")\n",
            "    println(\"\\\"q\\\" {g(\"k\", yy)}\")\n",
            "    println(\"\\u{e9}\\{ {xx}\")\n",
            "    println(\"\"\"tri {ww}\"\"\")\n",
            "}\n",
        );
        let result = parse(src);
        assert!(result.is_ok(), "Parse errors: {:?}", result.errors);
        let mut seen = Vec::new();
        rask_ast::visit::walk_decls(&result.decls, &mut |e| {
            if let ExprKind::Ident(name) = &e.kind {
                seen.push((name.clone(), &src[e.span.start..e.span.end]));
            }
        });
        for name in ["f", "zz", "g", "yy", "xx", "ww"] {
            let found = seen.iter().find(|(n, _)| n == name)
                .unwrap_or_else(|| panic!("`{}` not found in {:?}", name, seen));
            assert_eq!(found.1, name, "span of `{}` covers the wrong text", name);
        }
    }

    /// `if total⏎ > limit⏎ {`: one error for the misplaced operator, none for
    /// the `{` that sits on its own line after it.
    #[test]
    fn leading_operator_is_one_error_when_the_brace_has_its_own_line() {
        let result = parse_body_err("if total\n    > limit\n{\n    return\n}");
        let messages: Vec<&str> = result.errors.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(messages, vec!["a line starts with `>`, but the line above already ended"]);
    }
}
