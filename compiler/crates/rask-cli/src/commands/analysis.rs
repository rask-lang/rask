// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Analysis commands: typecheck, ownership, comptime, unsafe report.

use colored::Colorize;
use rask_check::UnsafeCategory;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process;

use std::path::Path;

use crate::{output, Format, collect_rk_files};

/// Stop when a directory holds no Rask source. A directory that does is one
/// package, checked as one program whether or not it has a manifest
/// (struct.build/PK4), the way `rask build` compiles it.
fn require_rk_source(path: &str) {
    let p = Path::new(path);
    if p.is_dir() && collect_rk_files(p).is_empty() {
        eprintln!("{}: no .rk files found in {}", output::error_label(), output::file_path(path));
        process::exit(1);
    }
}

pub fn cmd_typecheck(path: &str, format: Format, verbose: bool) {
    require_rk_source(path);
    let mut result = crate::run_check_or_exit(path, format);

    if format == Format::Human {
        // The type table is a debug view, not a check result: it lists every
        // stdlib type as well as the program's, so a one-line file printed 74
        // types before saying OK. Behind --verbose, like the other commands.
        if verbose {
        println!("{} Types ({} registered) {}\n", "===".dimmed(), result.typed.types.iter().count(), "===".dimmed());
        for type_def in result.typed.types.iter() {
            match type_def {
                rask_types::TypeDef::Struct { name, fields, .. } => {
                    println!("  struct {} {{", name);
                    for (field_name, field_ty) in fields {
                        println!("    {}: {:?}", field_name, field_ty);
                    }
                    println!("  }}");
                }
                rask_types::TypeDef::Enum { name, variants, .. } => {
                    println!("  enum {} {{", name);
                    for (var_name, var_types) in variants {
                        if var_types.is_empty() {
                            println!("    {}", var_name);
                        } else {
                            println!("    {}({:?})", var_name, var_types);
                        }
                    }
                    println!("  }}");
                }
                rask_types::TypeDef::Interface { name, .. } => {
                    println!("  interface {}", name);
                }
                rask_types::TypeDef::Union { name, fields, .. } => {
                    println!("  union {} {{", name);
                    for (field_name, field_ty) in fields {
                        println!("    {}: {:?}", field_name, field_ty);
                    }
                    println!("  }}");
                }
                rask_types::TypeDef::NominalAlias { name, underlying, with_interfaces, .. } => {
                    if with_interfaces.is_empty() {
                        println!("  type {} = {:?}", name, underlying);
                    } else {
                        println!("  type {} = {:?} implements {}", name, underlying, with_interfaces.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", "));
                    }
                }
                // A primitive's entry exists to carry conformances (OR6); it
                // declares nothing this listing hasn't already said.
                rask_types::TypeDef::Primitive { .. } => {}
            }
        }

        println!("\n{} Expression Types ({}) {}\n", "===".dimmed(), result.typed.node_types.len(), "===".dimmed());
        let mut count = 0;
        for (node_id, ty) in &result.typed.node_types {
            if count < 20 {
                println!("  NodeId({}) -> {:?}", node_id.0, ty);
                count += 1;
            }
        }
        if result.typed.node_types.len() > 20 {
            println!("  ... and {} more", result.typed.node_types.len() - 20);
        }
        println!();
        }

        println!("{}", output::banner_ok("Typecheck"));
    }
}

pub fn cmd_comptime(path: &str, format: Format) {
    let p = Path::new(path);
    let files: Vec<String> = if p.is_dir() {
        let f = collect_rk_files(p);
        if f.is_empty() {
            eprintln!("{}: no .rk files found in {}", output::error_label(), output::file_path(path));
            process::exit(1);
        }
        f
    } else {
        vec![path.to_string()]
    };

    let multi = files.len() > 1;
    let mut total_evaluated = 0usize;
    let mut total_errors = 0usize;

    for file in &files {
        // Checked first, like every other command: the evaluator reads what
        // the resolver bound each name to, and an unchecked file has none of it.
        let result = match crate::run_check(file, format) {
            Ok(r) => r,
            Err(n) => {
                total_errors += n;
                continue;
            }
        };
        let mut comptime_interp = rask_compiler::comptime_interpreter(&result.decls, &result.typed, None);
        let decls = &result.decls;

        if multi && format == Format::Human {
            println!("{} {} {}", "===".dimmed(), output::file_path(file), "===".dimmed());
        }

        for decl in decls {
            if let rask_ast::decl::DeclKind::Const(c) = &decl.kind {
                if matches!(c.init.kind, rask_ast::expr::ExprKind::Comptime { .. }) {
                    match comptime_interp.eval_expr(&c.init) {
                        Ok(val) => {
                            total_evaluated += 1;
                            if format == Format::Human {
                                println!("  {} const {} = {:?}", output::status_pass(), c.name, val);
                            }
                        }
                        Err(e) => {
                            total_errors += 1;
                            if format == Format::Human {
                                eprintln!("  {} const {}: {}", output::status_fail(), c.name, e);
                            }
                        }
                    }
                }
            }
        }
    }

    if format == Format::Human {
        println!();
        if total_errors == 0 {
            println!("{}", output::banner_ok("Comptime"));
            println!();
            println!("Evaluated {} comptime block(s) successfully.", total_evaluated);
        } else {
            eprintln!("{}", output::banner_fail("Comptime", total_errors));
            eprintln!();
            eprintln!("{} evaluated, {} failed", total_evaluated, total_errors);
            process::exit(1);
        }
    }
}

fn category_label(cat: UnsafeCategory) -> &'static str {
    match cat {
        UnsafeCategory::PointerDeref => "Pointer Dereference",
        UnsafeCategory::PointerDerefWrite => "Pointer Dereference (write)",
        UnsafeCategory::PointerArithmetic => "Pointer Arithmetic",
        UnsafeCategory::PointerMethod => "Pointer Method",
        UnsafeCategory::ExternCall => "Extern Call",
        UnsafeCategory::UnsafeFuncCall => "Unsafe Function Call",
        UnsafeCategory::Transmute => "Transmute",
        UnsafeCategory::UnionFieldAccess => "Union Field Access",
        UnsafeCategory::UncheckedArith => "Unchecked Arithmetic",
    }
}

pub fn cmd_unsafe_report(path: &str, format: Format) {
    require_rk_source(path);
    let result = crate::run_check_or_exit(path, format);

    let ops = &result.typed.unsafe_ops;

    if format == Format::Json {
        let mut json = String::from("{\n  \"unsafe_ops\": [");
        for (i, (span, cat)) in ops.iter().enumerate() {
            if i > 0 { json.push(','); }
            let _ = write!(json,
                "\n    {{\"category\": \"{:?}\", \"start\": {}, \"end\": {}}}",
                cat, span.start, span.end
            );
        }
        let _ = write!(json, "\n  ],\n  \"total\": {}\n}}", ops.len());
        println!("{}", json);
        return;
    }

    // Human format
    if ops.is_empty() {
        println!("{}", output::banner_ok("Unsafe Report"));
        println!();
        println!("No unsafe operations found.");
        return;
    }

    // Build line map from the first source file (for line/col display).
    let line_map = result.source_files.first().map(|(_, s)| (s, rask_ast::LineMap::new(s)));

    // Group by category, preserving order via BTreeMap on discriminant
    let mut grouped: BTreeMap<u8, (UnsafeCategory, Vec<&rask_ast::Span>)> = BTreeMap::new();
    for (span, cat) in ops {
        let key = *cat as u8;
        grouped.entry(key).or_insert_with(|| (*cat, Vec::new())).1.push(span);
    }

    println!("{} Unsafe Report {}\n", "===".dimmed(), "===".dimmed());

    let mut total_categories = 0;
    for (_key, (cat, spans)) in &grouped {
        total_categories += 1;
        println!("{} ({})", category_label(*cat).yellow(), spans.len());
        for span in spans {
            if let Some((source, lm)) = &line_map {
                let (line, col) = lm.offset_to_line_col(source, span.start);
                println!("  {}:{}:{}", output::file_path(path), line, col);
            } else {
                println!("  offset {}..{}", span.start, span.end);
            }
        }
        println!();
    }

    println!("{} {} unsafe operation(s) across {} categor{} {}",
        "===".dimmed(),
        ops.len(),
        total_categories,
        if total_categories == 1 { "y" } else { "ies" },
        "===".dimmed(),
    );
}
