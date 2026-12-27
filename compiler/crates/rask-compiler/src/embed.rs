// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `@embed_file("path")` reads its file here, before checking, because only
//! the driver knows which folder each source file belongs to
//! (ctrl.comptime/CT40–CT44). What it finds, or why it found nothing, goes
//! into the expression for the checker to type and report.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use rask_ast::decl::Decl;
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::rewrite::{rewrite_decls, Rewrite};

/// CT44's default.
const MAX_EMBED_BYTES: u64 = 16 * 1024 * 1024;

/// Reads every `@embed_file` in `decls`. `roots` maps a file id to the folder
/// its paths are relative to: the package root, or the file's own folder for
/// a file compiled on its own. A file id with no root (source given as text)
/// leaves the expression unread.
pub fn fill(decls: &mut [Decl], roots: &HashMap<u16, PathBuf>) {
    rewrite_decls(decls, &mut Filler { roots });
}

struct Filler<'a> {
    roots: &'a HashMap<u16, PathBuf>,
}

impl Rewrite for Filler<'_> {
    fn expr(&mut self, e: &mut Expr) {
        let file_id = e.span.file_id;
        if let ExprKind::EmbedFile { path, contents } = &mut e.kind {
            if contents.is_none() {
                if let Some(root) = self.roots.get(&file_id) {
                    *contents = Some(read(root, path));
                }
            }
        }
    }
}

fn read(root: &Path, written: &str) -> Result<Vec<u8>, String> {
    let rel = Path::new(written);
    let mut depth = 0usize;
    for part in rel.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            Component::ParentDir => return Err("the path leaves the package".to_string()),
            Component::RootDir | Component::Prefix(_) => {
                return Err("the path is absolute; it has to be relative to the package root".to_string())
            }
        }
    }
    if depth == 0 {
        return Err("the path names no file".to_string());
    }
    let full = root.join(rel);
    let missing = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => format!("no file at `{}`", full.display()),
        _ => format!("can't read `{}`: {e}", full.display()),
    };
    // A symlink inside the package can still point out of it.
    let real = full.canonicalize().map_err(missing)?;
    if let Ok(real_root) = root.canonicalize() {
        if !real.starts_with(&real_root) {
            return Err("the path leads out of the package through a link".to_string());
        }
    }
    let meta = std::fs::metadata(&real).map_err(missing)?;
    if !meta.is_file() {
        return Err(format!("`{}` isn't a file", full.display()));
    }
    if meta.len() > MAX_EMBED_BYTES {
        return Err(format!("the file is {} bytes; the limit is 16 MB", meta.len()));
    }
    std::fs::read(&real).map_err(missing)
}
