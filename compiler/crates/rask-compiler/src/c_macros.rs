// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Calls of C function-like macros (struct.c-interop/PP4).
//!
//! A macro has no symbol to call, and no types until a call gives it some. The
//! checker typed each call from its arguments by C's rules and lowering
//! carried that onto the call (`FunctionRef::c_macro`). Here a call whose
//! arguments are all constants becomes its value, computed the way C would,
//! so `c.SDL_BUTTON_MASK(c.SDL_BUTTON_LEFT)` costs nothing. Any other call
//! goes to a C function written for those argument types, compiled at link
//! like the variadic wrappers: `c.SDL_NS_TO_MS(t)` with a `u64` calls
//! `rask_macro_SDL_NS_TO_MS__u64(t)`, whose body is the macro's, so C's
//! promotions and wrapping are C's own.

use std::collections::BTreeMap;

use rask_ast::ty::TypeExpr;
use rask_c_parse::cexpr::{self, CVal, MacroCall};
use rask_mir::{MirConst, MirFunction, MirOperand, MirRValue, MirStmtKind};

use crate::variadic::Wrapper;

/// The constant a call folds to, when every argument is one and C defines
/// the result.
fn fold(call: &MacroCall, args: &[MirOperand], target: rask_ast::Target) -> Option<MirConst> {
    let mut vals = Vec::with_capacity(args.len());
    for (a, ty) in args.iter().zip(&call.args) {
        vals.push(match a {
            MirOperand::Constant(MirConst::Int(i)) => CVal::Int(*i as i128, ty.clone()),
            MirOperand::Constant(MirConst::Bool(b)) => CVal::Int(*b as i128, ty.clone()),
            MirOperand::Constant(MirConst::Float(f)) => CVal::Float(*f, ty.clone()),
            _ => return None,
        });
    }
    Some(match call.compute(&vals)? {
        CVal::Int(v, ty) if rask_c_parse::cexpr::rask_scalar(&ty, target) == Some("bool") => MirConst::Bool(v != 0),
        // A `u64` above `i64::MAX` keeps its bits.
        CVal::Int(v, _) => MirConst::Int(v as i64),
        CVal::Float(f, _) => MirConst::Float(f),
        CVal::Str(_) => return None,
    })
}

/// How codegen declares one of a wrapper's types: the Rask number, or a
/// pointer, which crosses as a word.
fn sig_type(ty: &rask_c_parse::CType, types: &rask_check::TypeTable) -> Option<rask_types::Type> {
    match cexpr::canonical(ty) {
        rask_c_parse::CType::Pointer(_) => Some(rask_types::Type::RawPtr(Box::new(rask_types::Type::Unit))),
        other => cexpr::rask_scalar(&other, types.target())
            .and_then(|name| rask_check::resolve_type_expr(&TypeExpr::named(name), types).ok())
            .map(|ty| crate::emit::c_abi_type(ty, types)),
    }
}

/// `unsigned char` → `unsigned_char`, `SDL_Surface *` → `SDL_Surface_p`:
/// a C type as part of a symbol.
fn symbol_part(c: &str) -> String {
    let mut out = String::new();
    for ch in c.trim().chars() {
        match ch {
            '*' => out.push('p'),
            c if c.is_ascii_alphanumeric() => out.push(c),
            _ if out.ends_with('_') => {}
            _ => out.push('_'),
        }
    }
    out.trim_matches('_').to_string()
}

/// The C function a call with these argument types goes to. Arithmetic
/// computes the body as written; a macro that reads memory or calls into C
/// is compiled with its header and called by its own name, so C does all of
/// it.
fn wrapper(call: &MacroCall, types: &rask_check::TypeTable) -> Option<Wrapper> {
    let param_types: Vec<rask_types::Type> = call.args.iter().map(|a| sig_type(a, types)).collect::<Option<_>>()?;
    let ret_ty = sig_type(&call.result, types)?;
    let parts: Vec<String> = call.arg_c.iter().map(|c| symbol_part(c)).collect();
    // `cb.F` → `2cb_1F`, `c#2.F` → `4c_h2_1F`: each part escaped (`_` →
    // `_u`, `#` → `_h`) and after its length, so no package, macro name or
    // argument types run into another's however they're spelled.
    let symbol: Vec<String> = call
        .symbol
        .split('.')
        .map(|part| {
            let part = part.replace('_', "_u").replace('#', "_h");
            format!("{}{}", part.len(), part)
        })
        .collect();
    let symbol = symbol.join("_");
    let name = if parts.is_empty() {
        format!("rask_macro_{}", symbol)
    } else {
        format!("rask_macro_{}__{}", symbol, parts.join("_"))
    };
    let source = if call.header.is_some() {
        let params: Vec<String> = call.arg_c.iter().enumerate().map(|(i, t)| format!("{} a{}", t, i)).collect();
        let args: Vec<String> = (0..call.arg_c.len()).map(|i| format!("a{}", i)).collect();
        format!(
            "{ret} {name}({params}) {{ return ({ret})({mac}({args})); }}\n",
            ret = call.result_c,
            name = name,
            params = if params.is_empty() { "void".to_string() } else { params.join(", ") },
            mac = call.name,
            args = args.join(", "),
        )
    } else {
        let params: Vec<String> =
            call.params.iter().zip(&call.arg_c).map(|(p, t)| format!("{} {}", t, p)).collect();
        format!(
            "{ret} {name}({params}) {{ return ({ret})({body}); }}\n",
            ret = call.result_c,
            name = name,
            params = if params.is_empty() { "void".to_string() } else { params.join(", ") },
            body = call.body,
        )
    };
    Some(Wrapper {
        source,
        sig: rask_codegen::ExternFuncSig { name: name.clone(), link_name: None, param_types, ret_ty: Some(ret_ty) },
    })
}

/// The C functions macro calls go to: the arithmetic ones, which need no
/// header, and the ones compiled with the header they name.
#[derive(Default)]
pub struct Routed {
    pub plain: Vec<Wrapper>,
    /// With the headers each is compiled with, its records' first and its
    /// macro's last.
    pub with_header: Vec<(Vec<String>, Wrapper)>,
}

/// Fold or route every macro call in `functions`, and answer the C functions
/// the routed ones need (one per macro and argument types).
pub fn route_calls(functions: &mut [MirFunction], types: &rask_check::TypeTable) -> Result<Routed, Vec<String>> {
    let mut plain: BTreeMap<String, Wrapper> = BTreeMap::new();
    let mut with_header: BTreeMap<String, (Vec<String>, Wrapper)> = BTreeMap::new();
    let mut errors = Vec::new();
    for f in functions.iter_mut() {
        for block in &mut f.blocks {
            for stmt in &mut block.statements {
                let MirStmtKind::Call { dst, func, args } = &mut stmt.kind else { continue };
                let Some(call) = func.c_macro.take() else { continue };
                if call.header.is_none() {
                    if let (Some(d), Some(value)) = (*dst, fold(&call, args, types.target())) {
                        stmt.kind = MirStmtKind::Assign { dst: d, rvalue: MirRValue::Use(MirOperand::Constant(value)) };
                        continue;
                    }
                }
                let Some(w) = wrapper(&call, types) else {
                    errors.push(format!("`{}` is a C macro whose types have no C spelling here", call.name));
                    continue;
                };
                func.callee = rask_mir::Callee::Extern(w.sig.name.clone());
                match &call.header {
                    Some(h) => {
                        let mut headers: Vec<String> =
                            call.record_headers.iter().filter(|r| *r != h).cloned().collect();
                        headers.push(h.clone());
                        with_header.entry(w.sig.name.clone()).or_insert((headers, w));
                    }
                    None => {
                        plain.entry(w.sig.name.clone()).or_insert(w);
                    }
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(Routed { plain: plain.into_values().collect(), with_header: with_header.into_values().collect() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rask_c_parse::CType;

    fn mask(arg: CType) -> MacroCall {
        MacroCall {
            name: "MASK".into(),
            symbol: "MASK".into(),
            body: "(((unsigned int)1) << (X - 1))".into(),
            params: vec!["X".into()],
            args: vec![arg.clone()],
            result: CType::UnsignedInt,
            header: None,
            record_headers: Vec::new(),
            arg_c: vec![cexpr::spell(&arg).to_string()],
            result_c: "unsigned int".into(),
        }
    }

    #[test]
    fn constant_arguments_fold() {
        let folded = fold(&mask(CType::Int), &[MirOperand::Constant(MirConst::Int(3))], rask_ast::Target::LP64);
        assert!(matches!(folded, Some(MirConst::Int(4))), "{folded:?}");
    }

    #[test]
    fn what_c_leaves_undefined_doesnt_fold() {
        let folded = fold(&mask(CType::Int), &[MirOperand::Constant(MirConst::Int(40))], rask_ast::Target::LP64);
        assert!(folded.is_none());
    }

    #[test]
    fn a_run_time_call_gets_a_function_for_its_types() {
        let w = wrapper(&mask(CType::UnsignedChar), &rask_check::TypeTable::new(rask_ast::Target::LP64)).unwrap();
        assert_eq!(w.sig.name, "rask_macro_4MASK__unsigned_char");
        assert_eq!(
            w.source,
            "unsigned int rask_macro_4MASK__unsigned_char(unsigned char X) { return (unsigned int)((((unsigned int)1) << (X - 1))); }\n"
        );
    }
}
