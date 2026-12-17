// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Laying a `ClifProgram` out in memory: each data object gets a block of
//! its own with its relocations written in, the way a linker would.

use std::collections::HashMap;
use std::fmt;
use std::sync::{OnceLock, RwLock};

use cranelift_module::{Init, Linkage, ModuleRelocTarget};
use rask_codegen::ClifProgram;

use crate::{DataAddr, Func, Program};

/// Why a program can't be loaded.
#[derive(Debug)]
pub struct LoadError(pub String);

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) fn load(program: ClifProgram, libraries: &[&std::path::Path]) -> Result<&'static Program, LoadError> {
    let ClifProgram { functions, data, sources } = program;

    let mut handles = Vec::with_capacity(libraries.len());
    for lib in libraries {
        let path = std::ffi::CString::new(lib.as_os_str().as_encoded_bytes())
            .map_err(|_| LoadError(format!("`{}` has a NUL in its path", lib.display())))?;
        // SAFETY: loading a library the caller built for this program; kept
        // open for the rest of the process, like the program.
        let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if h.is_null() {
            // SAFETY: dlerror's message is valid until the next dl call.
            let why = unsafe { std::ffi::CStr::from_ptr(libc::dlerror()) }.to_string_lossy().into_owned();
            return Err(LoadError(format!("loading `{}`: {why}", lib.display())));
        }
        handles.push(h as usize);
    }

    let mut addrs = Vec::with_capacity(data.len());
    for d in &data {
        let addr = match &d.body {
            Some(desc) => {
                let (size, bytes) = match &desc.init {
                    Init::Zeros { size } => (*size, None),
                    Init::Bytes { contents } => (contents.len(), Some(contents)),
                    Init::Uninitialized => {
                        return Err(LoadError(format!("data `{}` has no contents", d.name)))
                    }
                };
                let align = desc.align.unwrap_or(8).max(1) as usize;
                let layout = std::alloc::Layout::from_size_align(size.max(1), align)
                    .map_err(|e| LoadError(format!("data `{}`: {e}", d.name)))?;
                // SAFETY: nonzero size; leaked on purpose, C keeps pointers into it.
                let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
                if ptr.is_null() {
                    return Err(LoadError(format!("out of memory for data `{}`", d.name)));
                }
                if let Some(bytes) = bytes {
                    // SAFETY: `ptr` holds `size` bytes.
                    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, size) };
                }
                DataAddr::Addr(ptr as usize)
            }
            None if d.tls => DataAddr::Tls(d.name.clone()),
            None => match rask_runtime_sys::data_symbol(&d.name) {
                Some(p) => DataAddr::Addr(p as usize),
                None => match d.linkage {
                    Linkage::Import => {
                        return Err(LoadError(format!(
                            "`{}` is data the program reads from outside it, which the interpreter can't provide",
                            d.name
                        )))
                    }
                    _ => return Err(LoadError(format!("data `{}` was declared but never defined", d.name))),
                },
            },
        };
        addrs.push(addr);
    }

    let mut by_name = HashMap::new();
    let funcs: Vec<Func> = functions
        .into_iter()
        .enumerate()
        .map(|(i, f)| {
            by_name.insert(f.name.clone(), i);
            Func {
                name: f.name,
                sig: f.signature,
                body: f.body,
                places: f.places,
                inlined: f.inlined,
                sites: OnceLock::new(),
                decoded: OnceLock::new(),
                native: OnceLock::new(),
                trampoline: OnceLock::new(),
            }
        })
        .collect();

    let origin_files = data.iter().position(|d| d.name == "rask_origin_files").and_then(|t| {
        let c = data.iter().position(|d| d.name == "rask_origin_file_count")?;
        match (&addrs[t], &addrs[c]) {
            // SAFETY: the count object is the 8 bytes codegen wrote.
            (DataAddr::Addr(t), DataAddr::Addr(c)) => Some((*t, unsafe { *(*c as *const u64) })),
            _ => None,
        }
    });

    let data_by_name = data.iter().enumerate().map(|(i, d)| (d.name.clone(), i)).collect();
    let program: &'static Program = Box::leak(Box::new(Program {
        funcs,
        data: addrs,
        by_name,
        data_by_name,
        trampolines: RwLock::new(HashMap::new()),
        origin_files,
        libraries: handles,
        sources,
    }));

    // Relocations need every function's address, and a function's address
    // is its trampoline, which needs the program in place.
    for (i, d) in data.iter().enumerate() {
        let Some(desc) = &d.body else { continue };
        let DataAddr::Addr(base) = program.data[i] else { continue };
        for (offset, gv, addend) in &desc.data_relocs {
            let target = data_target(program, &desc.data_decls[*gv])
                .map_err(|e| LoadError(format!("data `{}`: {e}", d.name)))?;
            let value = (target as i64).wrapping_add(*addend) as u64;
            // SAFETY: codegen placed the relocation inside the object.
            unsafe { ((base + *offset as usize) as *mut u64).write_unaligned(value) };
        }
        for (offset, fref) in &desc.function_relocs {
            let ModuleRelocTarget::User { namespace: 0, index } = desc.function_decls[*fref] else {
                return Err(LoadError(format!("data `{}` names a function by a kind of name the interpreter doesn't know", d.name)));
            };
            let addr = crate::ffi::func_addr(program, index as usize)
                .map_err(|e| LoadError(format!("data `{}`: {e}", d.name)))?;
            // SAFETY: as above.
            unsafe { ((base + *offset as usize) as *mut u64).write_unaligned(addr as u64) };
        }
    }
    Ok(program)
}

fn data_target(program: &Program, target: &ModuleRelocTarget) -> Result<usize, String> {
    match target {
        ModuleRelocTarget::User { namespace: 1, index } => match &program.data[*index as usize] {
            DataAddr::Addr(a) => Ok(*a),
            DataAddr::Tls(name) => Err(format!("a pointer to thread-local `{name}` in static data")),
        },
        _ => Err("a data relocation of a kind the interpreter doesn't know".to_string()),
    }
}
