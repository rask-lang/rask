// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The C runtime's prototypes, as `rask_runtime.h` writes them.
//!
//! A runtime function's signature is written once, in the header the C
//! compiler checks the definition against. Lowering asks it whether a name is
//! a runtime symbol it can call directly; native codegen reads the registers
//! from it. Neither keeps a second copy.
//!
//! A prototype marked `RASK_PANICS` can panic, so codegen records the call's
//! source location before making it.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// One prototype as written: the C spelling of its return type and of each
/// parameter (type and name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    pub ret: String,
    pub params: Vec<String>,
    /// Marked `RASK_PANICS`.
    pub panics: bool,
}

/// What the header declares: its functions by name, the names it gives
/// function-pointer types (`typedef void (*RaskEnsureFn)(void *ctx)`), and
/// every function-pointer type it writes anywhere (a typedef, a parameter, a
/// struct field).
#[derive(Default)]
struct Header {
    functions: HashMap<String, Written>,
    fn_pointers: HashSet<String>,
    pointer_types: Vec<Written>,
}

fn header() -> &'static Header {
    static CACHE: OnceLock<Header> = OnceLock::new();
    CACHE.get_or_init(|| parse(include_str!("../../../runtime/rask_runtime.h")))
}

fn all() -> &'static HashMap<String, Written> {
    &header().functions
}

fn parse(header: &str) -> Header {
    // Comments and preprocessor lines out, then one declaration per `;`.
    let mut text = String::new();
    let mut in_block = false;
    for line in header.lines() {
        let mut line = line;
        if in_block {
            match line.find("*/") {
                Some(end) => {
                    line = &line[end + 2..];
                    in_block = false;
                }
                None => continue,
            }
        }
        if let Some(start) = line.find("/*") {
            if !line[start..].contains("*/") {
                in_block = true;
            }
            line = &line[..start];
        }
        let line = line.split("//").next().unwrap_or("");
        if line.trim_start().starts_with('#') {
            continue;
        }
        text.push_str(line);
        text.push(' ');
    }
    let mut out = Header { pointer_types: pointer_types(&text), ..Header::default() };
    for decl in text.split(|c| c == ';' || c == '{' || c == '}') {
        let decl = decl.trim();
        if decl.contains("typedef") {
            if let Some(at) = decl.find("(*") {
                let rest = &decl[at + 2..];
                if let Some(end) = rest.find(')') {
                    out.fn_pointers.insert(rest[..end].trim().to_string());
                }
            }
            continue;
        }
        let (Some(open), Some(close)) = (decl.find('('), decl.rfind(')')) else { continue };
        let head = decl[..open].trim();
        let Some(name_at) = head.rfind(|c: char| !(c.is_alphanumeric() || c == '_')) else {
            continue;
        };
        let name = &head[name_at + 1..];
        if name.is_empty() {
            continue;
        }
        let ret_words: Vec<&str> = head[..name_at + 1].split_whitespace().collect();
        let panics = ret_words.contains(&"RASK_PANICS");
        let ret = ret_words.iter().filter(|w| **w != "RASK_PANICS").copied().collect::<Vec<_>>().join(" ");
        let params: Vec<String> = decl[open + 1..close]
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty() && p != "void")
            .collect();
        out.functions.insert(name.to_string(), Written { ret, params, panics });
    }
    out
}

/// Every `ret (*name)(params)` in `text`, as a prototype.
fn pointer_types(text: &str) -> Vec<Written> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("(*").map(|i| i + from) {
        from = at + 2;
        let rest = &text[at + 2..];
        let name_len = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
        let Some(params) = rest[name_len..].trim_start().strip_prefix(')').map(str::trim_start) else { continue };
        let Some(params) = params.strip_prefix('(') else { continue };
        let Some(close) = params.find(')') else { continue };
        let start = text[..at].rfind(|c| matches!(c, '(' | ',' | ';' | '{' | '}')).map_or(0, |i| i + 1);
        let ret = text[start..at].split_whitespace().filter(|w| *w != "typedef").collect::<Vec<_>>().join(" ");
        let params = params[..close]
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty() && p != "void")
            .collect();
        out.push(Written { ret, params, panics: false });
    }
    out
}

/// The register a C value travels in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Register {
    I8,
    I16,
    I32,
    I64,
    I128,
    F32,
    F64,
}

/// A prototype as registers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registers {
    pub params: Vec<Register>,
    /// `None` for `void`.
    pub ret: Option<Register>,
}

impl Written {
    /// The registers this takes and returns, when every type is one
    /// `register` can say.
    pub fn registers(&self) -> Option<Registers> {
        let params: Option<Vec<Register>> = self.params.iter().map(|p| register(p).flatten()).collect();
        Some(Registers { params: params?, ret: register(&self.ret)? })
    }
}

/// The register C type `ty` (a parameter may carry its name) travels in, or
/// `None` for one this can't say: a struct by value, `...`. `void` is
/// `Some(None)`.
pub fn register(ty: &str) -> Option<Option<Register>> {
    if ty.contains('*') {
        return Some(Some(Register::I64));
    }
    let words: Vec<&str> = ty
        .split_whitespace()
        .filter(|w| !matches!(*w, "const" | "_Noreturn" | "extern" | "static" | "inline"))
        .collect();
    let base = match words.as_slice() {
        [] => return None,
        [t] => *t,
        [.., t, _name] if !matches!(*t, "unsigned" | "signed" | "long") => *t,
        [.., t] => *t,
    };
    Some(match base {
        "void" => None,
        "int8_t" | "uint8_t" | "bool" | "char" => Some(Register::I8),
        "int16_t" | "uint16_t" => Some(Register::I16),
        "int32_t" | "uint32_t" | "int" | "unsigned" => Some(Register::I32),
        "int64_t" | "uint64_t" | "size_t" | "ssize_t" | "intptr_t" | "uintptr_t" | "long" => Some(Register::I64),
        "RaskI128" | "RaskU128" => Some(Register::I128),
        "float" => Some(Register::F32),
        "double" => Some(Register::F64),
        t if is_fn_pointer_type(t) => Some(Register::I64),
        _ => return None,
    })
}

/// Every function-pointer type the header writes, as prototypes: the shapes
/// in which C calls a function it was handed.
pub fn pointer_prototypes() -> &'static [Written] {
    &header().pointer_types
}

/// The prototype `symbol` has in the header.
pub fn prototype(symbol: &str) -> Option<&'static Written> {
    all().get(symbol)
}

/// Does the header declare `symbol`?
pub fn declares(symbol: &str) -> bool {
    all().contains_key(symbol)
}

/// Is `name` a function-pointer type the header names with a typedef?
pub fn is_fn_pointer_type(name: &str) -> bool {
    header().fn_pointers.contains(name)
}

/// Every symbol the header declares.
pub fn symbols() -> impl Iterator<Item = &'static str> {
    all().keys().map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_panic_mark() {
        let h = parse("RASK_PANICS int64_t rask_a(int64_t x);\nvoid rask_b(void);").functions;
        assert!(h["rask_a"].panics);
        assert_eq!(h["rask_a"].ret, "int64_t");
        assert_eq!(h["rask_a"].params, vec!["int64_t x".to_string()]);
        assert!(!h["rask_b"].panics);
        assert!(h["rask_b"].params.is_empty());
    }

    #[test]
    fn reads_the_real_header() {
        assert!(declares("rask_vec_push"));
        assert!(all().len() > 400);
        assert!(is_fn_pointer_type("RaskEnsureFn"));
    }

    #[test]
    fn reads_function_pointer_types() {
        let h = parse("typedef int64_t (*RaskTaskFn)(void *env);\nvoid f(RaskMap *m, void (*fn)(char *value, void *ctx), void *ctx);");
        let shapes: Vec<_> = h.pointer_types.iter().map(|w| w.registers().unwrap()).collect();
        assert_eq!(shapes[0], Registers { params: vec![Register::I64], ret: Some(Register::I64) });
        assert_eq!(shapes[1], Registers { params: vec![Register::I64, Register::I64], ret: None });
        assert!(pointer_prototypes().len() > 10);
    }

    /// The playground's interpreter can hand C a Rask function only in a shape
    /// this header writes down. A function-pointer type declared in a `.c` file
    /// is a shape the header doesn't know: `sort_by` on floats called through
    /// one in vec.c, and in the browser that call hit a table index that
    /// wasn't there.
    #[test]
    fn function_pointer_types_are_declared_in_the_header() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
        let mut found = vec![];
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "c") {
                let text = std::fs::read_to_string(&path).unwrap();
                for (n, line) in text.lines().enumerate() {
                    if line.trim_start().starts_with("typedef") && line.contains("(*") {
                        found.push(format!("{}:{}: {}", path.file_name().unwrap().to_string_lossy(), n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(found.is_empty(), "declare these in rask_runtime.h:\n{}", found.join("\n"));
    }
}
