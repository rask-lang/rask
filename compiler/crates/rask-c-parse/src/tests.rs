// SPDX-License-Identifier: (MIT OR Apache-2.0)

use crate::*;

    fn parse(src: &str) -> CParseResult {
        parse_c_header(src).expect("parse failed")
    }

    // ---- Lexer + Parser integration ----

    #[test]
    fn parse_function_decl() {
        let r = parse("int printf(const char *fmt, ...);");
        assert_eq!(r.decls.len(), 1);
        match &r.decls[0].decl {
            CDecl::Function(f) => {
                assert_eq!(f.name, "printf");
                assert!(f.is_variadic);
                assert_eq!(f.ret_ty, CType::Int);
                assert_eq!(f.params.len(), 1);
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn parse_void_function() {
        let r = parse("void exit(int status);");
        match &r.decls[0].decl {
            CDecl::Function(f) => {
                assert_eq!(f.name, "exit");
                assert_eq!(f.ret_ty, CType::Void);
                assert!(!f.is_variadic);
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    // #1727: a type spelled with its tag used to swallow the declaration.
    #[test]
    fn tagged_types_in_declarations() {
        let r = parse(
            "struct node { int v; };\n\
             struct node *ny(struct node *n);\n\
             struct node mk(int v);\n\
             enum color pick(enum color c);\n\
             typedef struct node *NP, N2;\n",
        );
        let funcs: Vec<_> = r.decls.iter().filter_map(|i| match &i.decl {
            CDecl::Function(f) => Some((f.name.as_str(), f.ret_ty.clone())),
            _ => None,
        }).collect();
        let node = CType::StructTag("node".into());
        assert_eq!(funcs, vec![
            ("ny", CType::Pointer(Box::new(node.clone()))),
            ("mk", node.clone()),
            ("pick", CType::EnumTag("color".into())),
        ]);
        let typedefs: Vec<_> = r.decls.iter().filter_map(|i| match &i.decl {
            CDecl::Typedef(t) => Some((t.name.as_str(), t.target.clone())),
            _ => None,
        }).collect();
        assert_eq!(typedefs, vec![("NP", CType::Pointer(Box::new(node.clone()))), ("N2", node)]);
    }

    // #1751: a struct, union or enum defined in a declaration's type is a
    // definition and a declaration. The declaration used to be dropped and
    // the function came out nameless.
    #[test]
    fn a_type_defined_where_a_declaration_names_it() {
        let r = parse(
            "struct pair { int a; } mkpair(void);\n\
             union num { int i; float f; } *nums(int n);\n\
             enum color { RED, GREEN = 4 } pick(void);\n\
             struct { long z; } anon(void);\n\
             struct pt { int x; } origin;\n\
             int after(void);\n",
        );
        let funcs: Vec<_> = r.decls.iter().filter_map(|i| match &i.decl {
            CDecl::Function(f) => Some((f.name.as_str(), f.ret_ty.clone())),
            _ => None,
        }).collect();
        assert_eq!(funcs, vec![
            ("mkpair", CType::StructTag("pair".into())),
            ("nums", CType::Pointer(Box::new(CType::UnionTag("num".into())))),
            ("pick", CType::EnumTag("color".into())),
            ("anon", CType::StructTag("anon_anon0".into())),
            ("after", CType::Int),
        ]);
        let tags: Vec<_> = r.decls.iter().filter_map(|i| match &i.decl {
            CDecl::Struct(s) | CDecl::Union(s) => Some((s.tag.clone().unwrap(), s.fields.len())),
            CDecl::Enum(e) => Some((e.tag.clone().unwrap(), e.variants.len())),
            _ => None,
        }).collect();
        assert_eq!(tags, vec![
            ("pair".into(), 1), ("num".into(), 2), ("color".into(), 2), ("anon_anon0".into(), 1), ("pt".into(), 1),
        ]);
        let green = r.decls.iter().find_map(|i| match &i.decl {
            CDecl::Enum(e) => e.variants.iter().find(|v| v.name == "GREEN").and_then(|v| v.value),
            _ => None,
        });
        assert_eq!(green, Some(4));
        assert!(r.decls.iter().any(|i| matches!(&i.decl, CDecl::Variable(v) if v.name == "origin")));
    }

    // A declaration the binding drops (a static variable, a declarator the
    // parser can't read) still defines its type. `struct cfg` used to lose
    // its fields here and come out opaque.
    #[test]
    fn a_dropped_declaration_keeps_the_type_it_defines() {
        let r = parse(
            "static struct cfg { int level; int flags; } cfg_defaults = { 1, 0 };\n\
             struct s { int a; } (*cbs[4])(int);\n\
             enum { LO, HI = 3 } level(void);\n\
             int after(void);\n",
        );
        let records: Vec<_> = r.decls.iter().filter_map(|i| match &i.decl {
            CDecl::Struct(s) => Some((s.tag.clone().unwrap(), s.fields.len())),
            _ => None,
        }).collect();
        assert_eq!(records, vec![("cfg".into(), 2), ("s".into(), 1)]);
        // A tagless enum has no type name in C: its constants come out, and
        // the function returns an int.
        let level = r.decls.iter().find_map(|i| match &i.decl {
            CDecl::Function(f) if f.name == "level" => Some(f.ret_ty.clone()),
            _ => None,
        });
        assert_eq!(level, Some(CType::Int));
        assert!(r.decls.iter().any(|i| matches!(&i.decl, CDecl::Enum(e) if e.tag.is_none() && e.variants.len() == 2)));
        assert!(r.decls.iter().any(|i| matches!(&i.decl, CDecl::Function(f) if f.name == "after")));
    }

    // The wrapper for a static inline function is C, and a struct with no
    // tag has no name C can write there. That one function is skipped with
    // its reason; it used to break the whole import with a cc error.
    #[test]
    fn an_inline_function_over_a_tagless_struct_is_skipped() {
        let out = crate::translate::tests::bind(
            "static inline struct { int x; } anonmk(int x) { return (struct { int x; }){0}; }\n\
             struct pt { int x; };\n\
             static inline struct pt ptmk(int x) { struct pt p = { x }; return p; }\n",
        );
        assert!(out.contains("// skipped `anonmk`: its wrapper would have to name"), "{}", out);
        assert!(out.contains("func ptmk(x: c_int) -> Pt"), "{}", out);
    }

    #[test]
    fn parse_struct_with_fields() {
        let r = parse("struct Point { int x; int y; };");
        let found_struct = r.decls.iter().map(|i| &i.decl).find(|d| matches!(d, CDecl::Struct(_)));
        match found_struct {
            Some(CDecl::Struct(s)) => {
                assert_eq!(s.tag.as_deref(), Some("Point"));
                assert_eq!(s.fields.len(), 2);
                assert_eq!(s.fields[0].name, "x");
                assert_eq!(s.fields[1].name, "y");
                assert!(!s.is_forward);
            }
            other => panic!("expected Struct, got {:?}", other),
        }
    }

    #[test]
    fn parse_forward_decl() {
        let r = parse("struct Opaque;");
        match &r.decls[0].decl {
            CDecl::Struct(s) => {
                assert_eq!(s.tag.as_deref(), Some("Opaque"));
                assert!(s.is_forward);
            }
            other => panic!("expected forward Struct, got {:?}", other),
        }
    }

    #[test]
    fn parse_enum() {
        let r = parse("enum Color { RED, GREEN = 5, BLUE };");
        let found_enum = r.decls.iter().map(|i| &i.decl).find(|d| matches!(d, CDecl::Enum(_)));
        match found_enum {
            Some(CDecl::Enum(e)) => {
                assert_eq!(e.tag.as_deref(), Some("Color"));
                assert_eq!(e.variants.len(), 3);
                assert_eq!(e.variants[0].name, "RED");
                assert_eq!(e.variants[0].value, Some(0));
                assert_eq!(e.variants[1].name, "GREEN");
                assert_eq!(e.variants[1].value, Some(5));
                assert_eq!(e.variants[2].name, "BLUE");
                assert_eq!(e.variants[2].value, Some(6));
            }
            other => panic!("expected Enum, got {:?}", other),
        }
    }

    // An anonymous struct takes the name of its first typedef, and that typedef
    // then says `typedef FileHandle FileHandle` — which used to be emitted, and
    // shadowed the struct under the same name, so `c.FileHandle` resolved to an
    // alias pointing at nothing and had no fields (#948).
    #[test]
    fn a_typedef_names_the_anonymous_struct_it_wraps() {
        let r = parse("typedef struct { int fd; } FileHandle;");
        let structs: Vec<_> = r.decls.iter().map(|i| &i.decl).filter_map(|d| match d {
            CDecl::Struct(s) => Some(s),
            _ => None,
        }).collect();
        assert_eq!(structs.len(), 1, "one struct: {:?}", r.decls);
        assert_eq!(structs[0].tag.as_deref(), Some("FileHandle"));
        assert_eq!(structs[0].fields.len(), 1);
        assert!(
            !r.decls.iter().map(|i| &i.decl).any(|d| matches!(d, CDecl::Typedef(_))),
            "the name-donating typedef is a no-op: {:?}", r.decls
        );
    }

    // A second name in the same declaration still needs one, and it points at
    // the tag the first one donated.
    #[test]
    fn a_second_typedef_name_points_at_the_adopted_tag() {
        let r = parse("typedef struct { int fd; } FileHandle, *FilePtr;");
        let typedefs: Vec<_> = r.decls.iter().map(|i| &i.decl).filter_map(|d| match d {
            CDecl::Typedef(t) => Some(t),
            _ => None,
        }).collect();
        assert_eq!(typedefs.len(), 1, "one typedef: {:?}", r.decls);
        assert_eq!(typedefs[0].name, "FilePtr");
        assert_eq!(
            typedefs[0].target,
            CType::Pointer(Box::new(CType::StructTag("FileHandle".into())))
        );
    }

    // A tagged struct keeps both: the struct under its tag, and the alias.
    #[test]
    fn a_tagged_typedef_keeps_the_alias() {
        let r = parse("typedef struct file { int fd; } FileHandle;");
        let structs: Vec<_> = r.decls.iter().map(|i| &i.decl).filter_map(|d| match d {
            CDecl::Struct(s) => Some(s),
            _ => None,
        }).collect();
        assert_eq!(structs.len(), 1);
        assert_eq!(structs[0].tag.as_deref(), Some("file"));
        let typedefs: Vec<_> = r.decls.iter().map(|i| &i.decl).filter_map(|d| match d {
            CDecl::Typedef(t) => Some(t),
            _ => None,
        }).collect();
        assert_eq!(typedefs.len(), 1);
        assert_eq!(typedefs[0].name, "FileHandle");
        assert_eq!(typedefs[0].target, CType::StructTag("file".into()));
    }

    #[test]
    fn parse_define_integer() {
        let r = parse("#define MAX_SIZE 1024\n");
        match &r.decls[0].decl {
            CDecl::Define(d) => {
                assert_eq!(d.name, "MAX_SIZE");
                assert_eq!(d.body, vec![CTokenKind::IntLit(1024)]);
            }
            other => panic!("expected Define, got {:?}", other),
        }
    }

    #[test]
    fn parse_define_string() {
        let r = parse("#define VERSION \"1.0\"\n");
        match &r.decls[0].decl {
            CDecl::Define(d) => {
                assert_eq!(d.name, "VERSION");
                assert_eq!(d.body, vec![CTokenKind::StringLit("1.0".into())]);
            }
            other => panic!("expected Define, got {:?}", other),
        }
    }

    #[test]
    fn parse_define_function_macro() {
        let r = parse("#define MAX(a, b) ((a) > (b) ? (a) : (b))\n");
        match &r.decls[0].decl {
            CDecl::Define(d) => {
                assert_eq!(d.name, "MAX");
                assert_eq!(d.params, Some(vec!["a".to_string(), "b".to_string()]));
                assert_eq!(d.text, "#define MAX(a, b) ((a) > (b) ? (a) : (b))");
            }
            other => panic!("expected Define, got {:?}", other),
        }
    }

    #[test]
    fn parse_typedef_pointer() {
        let r = parse("typedef void *HANDLE;");
        match &r.decls[0].decl {
            CDecl::Typedef(td) => {
                assert_eq!(td.name, "HANDLE");
                assert_eq!(td.target, CType::Pointer(Box::new(CType::Void)));
            }
            other => panic!("expected Typedef, got {:?}", other),
        }
    }

    #[test]
    fn parse_unsigned_long_long() {
        let r = parse("unsigned long long get_size(void);");
        match &r.decls[0].decl {
            CDecl::Function(f) => {
                assert_eq!(f.ret_ty, CType::UnsignedLongLong);
                assert!(f.params.is_empty());
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn parse_stdint_types() {
        let r = parse("uint32_t hash(const uint8_t *data, size_t len);");
        match &r.decls[0].decl {
            CDecl::Function(f) => {
                assert_eq!(f.ret_ty, CType::FixedInt { bits: 32, signed: false });
                assert_eq!(f.params.len(), 2);
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn skip_static_function() {
        let r = parse("static int helper(void) { return 0; }");
        // Static functions should be skipped (per spec: internal linkage)
        assert!(r.decls.is_empty(), "static functions should be skipped");
    }

    #[test]
    fn skip_inline_body() {
        let r = parse("inline int square(int x) { return x * x; }");
        // Inline functions with bodies — kept as declaration, body discarded.
        // (inline is not static, so it's imported)
        match &r.decls[0].decl {
            CDecl::Function(f) => {
                assert_eq!(f.name, "square");
                assert!(f.is_inline);
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn comments_stripped() {
        let r = parse("/* block */ int foo(void); // line comment\n");
        match &r.decls[0].decl {
            CDecl::Function(f) => assert_eq!(f.name, "foo"),
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn parse_function_pointer_param() {
        let r = parse("void qsort(void *base, size_t n, size_t size, int (*cmp)(const void *, const void *));");
        match &r.decls[0].decl {
            CDecl::Function(f) => {
                assert_eq!(f.name, "qsort");
                assert_eq!(f.params.len(), 4);
                // Fourth param should be a function pointer
                match &f.params[3].ty {
                    CType::FuncPtr { ret, params, .. } => {
                        assert_eq!(**ret, CType::Int);
                        assert_eq!(params.len(), 2);
                    }
                    other => panic!("expected FuncPtr param, got {:?}", other),
                }
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn skip_preprocessor_conditionals() {
        let src = r#"
#ifdef _WIN32
int win_only(void);
#else
int unix_only(void);
#endif
"#;
        // Both branches visible (no real preprocessing — just skips directives)
        let r = parse(src);
        let funcs: Vec<_> = r.decls.iter().map(|i| &i.decl).filter(|d| matches!(d, CDecl::Function(_))).collect();
        assert_eq!(funcs.len(), 2);
    }

    #[test]
    fn parse_extern_variable() {
        let r = parse("extern int errno;");
        match &r.decls[0].decl {
            CDecl::Variable(v) => {
                assert_eq!(v.name, "errno");
                assert!(v.is_extern);
                assert_eq!(v.ty, CType::Int);
            }
            other => panic!("expected Variable, got {:?}", other),
        }
    }

    // ---- Resilience ----

    #[test]
    fn recovers_from_unparseable() {
        let src = r#"
int good_func(void);
this is garbage that should not parse;
int another_good(int x);
"#;
        let r = parse(src);
        let funcs: Vec<_> = r.decls.iter().map(|i| &i.decl)
            .filter(|d| matches!(d, CDecl::Function(_)))
            .collect();
        // Should recover and parse at least some functions
        assert!(funcs.len() >= 1, "should recover from parse errors");
    }

    #[test]
    fn hex_define() {
        let r = parse("#define FLAGS 0xFF00\n");
        match &r.decls[0].decl {
            CDecl::Define(d) => {
                assert_eq!(d.name, "FLAGS");
                assert_eq!(d.body, vec![CTokenKind::HexLit(0xFF00)]);
            }
            other => panic!("expected Define, got {:?}", other),
        }
    }

    // ---- End-to-end: realistic header ----

    #[test]
    fn realistic_header() {
        let src = r#"
#ifndef MYLIB_H
#define MYLIB_H

#include <stdint.h>

#define MYLIB_VERSION "2.0"
#define MYLIB_MAX_CONNS 128

typedef struct mylib_ctx mylib_ctx;

struct mylib_config {
    int port;
    const char *host;
    uint32_t timeout_ms;
};

typedef enum {
    MYLIB_OK = 0,
    MYLIB_ERR_CONNECT = -1,
    MYLIB_ERR_TIMEOUT = -2,
} mylib_status;

mylib_ctx *mylib_init(const struct mylib_config *cfg);
void mylib_destroy(mylib_ctx *ctx);
mylib_status mylib_send(mylib_ctx *ctx, const uint8_t *data, size_t len);

#endif
"#;
        let out = crate::translate::tests::bind(src);
        for want in [
            "extern \"C\" struct Mylib_ctx",
            "public struct Mylib_config {",
            "public type alias Mylib_status = c_int",
            "public const MYLIB_ERR_TIMEOUT: Mylib_status = -2",
            "public const MYLIB_VERSION: string = \"2.0\"",
            "public const MYLIB_MAX_CONNS: c_int = 128",
            "func mylib_init(cfg: *Mylib_config?) -> *Mylib_ctx?",
            "func mylib_send(ctx: *Mylib_ctx?, data: *u8?, len: c_size) -> Mylib_status",
        ] {
            assert!(out.contains(want), "missing `{}` in:\n{}", want, out);
        }
    }
