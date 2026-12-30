// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Script mode (struct.modules/PS4): which of a script's consts run in its
//! entry point, and which stay at module level because a declaration reads
//! them.

use std::collections::{HashMap, HashSet, VecDeque};

use rask_ast::decl::{ConstReader, Decl, DeclKind, ScriptConst};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::NodeId;

use super::{is_entry, Resolver};
use crate::SymbolId;

/// Place each const the parser marked `ScriptConst::Unplaced`.
///
/// One a declaration of its file reads, by name or as an array length, stays
/// at module level as `Kept`, and so does a const a kept one reads. The rest
/// move into their file's entry point as `let`s, in source order, so they run
/// with the statements around them.
///
/// The reads come from resolving the file: a parameter or a local named like
/// a const, a field label and a method name read no const. Run after desugar,
/// so a name inside `"{…}"` is an expression, and before `resolve`.
pub fn place_script_consts(decls: &mut Vec<Decl>) {
    let mut files: Vec<u16> = decls
        .iter()
        .filter(|d| matches!(&d.kind, DeclKind::Const(c) if c.script == Some(ScriptConst::Unplaced)))
        .map(|d| d.span.file_id)
        .collect();
    files.sort_unstable();
    files.dedup();
    for file in files {
        let file_decls: Vec<Decl> = decls.iter().filter(|d| d.span.file_id == file).cloned().collect();
        let kept = kept_consts(&file_decls);
        place(decls, file, &kept);
    }
}

/// The file's script consts that stay at module level, each with what keeps it.
fn kept_consts(file_decls: &[Decl]) -> HashMap<NodeId, ConstReader> {
    // Resolved alone, without the stdlib or the package: an unresolved name
    // reads no const, and the errors are `resolve`'s to report.
    let mut r = Resolver::new();
    r.collect_declarations(file_decls);
    let reads: Vec<HashSet<SymbolId>> = file_decls
        .iter()
        .map(|d| {
            r.check_annotations(std::slice::from_ref(d));
            r.resolve_bodies(std::slice::from_ref(d));
            let mut read: HashSet<SymbolId> = std::mem::take(&mut r.resolutions).into_values().collect();
            read.extend(std::mem::take(&mut r.length_reads));
            read
        })
        .collect();
    let consts: HashMap<SymbolId, usize> = file_decls
        .iter()
        .enumerate()
        .filter(|(_, d)| matches!(&d.kind, DeclKind::Const(c) if c.script.is_some()))
        .filter_map(|(i, d)| r.decl_symbols.get(&d.id).map(|&s| (s, i)))
        .collect();
    let consts_read = |i: usize| {
        let mut read: Vec<usize> = reads[i].iter().filter_map(|s| consts.get(s).copied()).collect();
        read.sort_unstable();
        read
    };

    // The first reader in source order is the one an error names.
    let mut kept: HashMap<usize, ConstReader> = HashMap::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    for (i, d) in file_decls.iter().enumerate() {
        match &d.kind {
            DeclKind::Const(_) => continue,
            DeclKind::Fn(f) if is_entry(f) => continue,
            _ => {}
        }
        let reader = match &d.kind {
            DeclKind::Fn(f) => ConstReader::Function(f.name.clone()),
            _ => ConstReader::Declaration(d.name().map(str::to_string)),
        };
        for c in consts_read(i) {
            if !kept.contains_key(&c) {
                kept.insert(c, reader.clone());
                queue.push_back(c);
            }
        }
    }
    while let Some(k) = queue.pop_front() {
        let name = file_decls[k].name().unwrap_or_default().to_string();
        for c in consts_read(k) {
            if !kept.contains_key(&c) {
                kept.insert(c, ConstReader::Const(name.clone()));
                queue.push_back(c);
            }
        }
    }
    // A read lands on one of two consts with one name. Both stay, so
    // `resolve` reports the duplicate rather than the script reading one
    // and the function the other.
    let names: HashMap<&str, ConstReader> =
        kept.iter().map(|(&i, r)| (file_decls[i].name().unwrap_or_default(), r.clone())).collect();
    for &i in consts.values() {
        if let Some(r) = names.get(file_decls[i].name().unwrap_or_default()) {
            kept.entry(i).or_insert_with(|| r.clone());
        }
    }
    kept.into_iter().map(|(i, reader)| (file_decls[i].id, reader)).collect()
}

fn place(decls: &mut Vec<Decl>, file: u16, kept: &HashMap<NodeId, ConstReader>) {
    let mut moved: Vec<Stmt> = Vec::new();
    decls.retain_mut(|d| {
        if d.span.file_id != file {
            return true;
        }
        let DeclKind::Const(c) = &mut d.kind else { return true };
        if c.script != Some(ScriptConst::Unplaced) {
            return true;
        }
        if let Some(reader) = kept.get(&d.id) {
            c.script = Some(ScriptConst::Kept { reader: reader.clone() });
            return true;
        }
        moved.push(Stmt {
            id: d.id,
            kind: StmtKind::Let { name: c.name.clone(), name_span: c.name_span, ty: c.ty.clone(), init: c.init.clone() },
            span: d.span,
        });
        false
    });
    if moved.is_empty() {
        return;
    }
    let entry = decls
        .iter_mut()
        .find(|d| d.span.file_id == file && matches!(&d.kind, DeclKind::Fn(f) if is_entry(f)))
        .expect("the parser marks a script's consts only when it builds the script's entry point");
    let DeclKind::Fn(f) = &mut entry.kind else { unreachable!() };
    f.body.extend(moved);
    f.body.sort_by_key(|s| s.span.start);
    let start = f.body.first().map_or(f.span.start, |s| s.span.start).min(f.span.start);
    let end = f.body.last().map_or(f.span.end, |s| s.span.end).max(f.span.end);
    f.span.start = start;
    f.span.end = end;
    f.decl_start = f.decl_start.min(start);
    entry.span.start = start;
    entry.span.end = end;
}
