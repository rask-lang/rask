// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Executing a function's IR.
//!
//! Each function is decoded once, on its first call, into a flat form with
//! value numbers resolved and immediates pulled out. A frame keeps every SSA
//! value as a `u128` cut to its type's width (floats as their bits), and its
//! stack slots in one block of real memory, so the program's pointers into
//! its own frame are real addresses C can read.

use std::alloc::Layout;
use std::mem::MaybeUninit;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::OnceLock;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{self, types, AtomicRmwOp, ExternalName, GlobalValueData, InstructionData, Opcode, Type};

use crate::{ct, ffi, track, DataAddr, Program, Trap};

pub(crate) struct Decoded {
    /// By `Block` number; blocks not in the layout stay empty.
    blocks: Vec<DBlock>,
    entry: u32,
    nvalues: usize,
    frame_size: usize,
    frame_align: usize,
    /// By `SigRef`: the signature, and its libffi form once an indirect
    /// call through it reaches C.
    sigs: Vec<(ir::Signature, OnceLock<Result<ffi::NativeSig, String>>)>,
    /// By `GlobalValue`.
    gvs: Vec<Gv>,
}

#[derive(Default)]
struct DBlock {
    /// Position in the layout: a jump to a block at or before the one
    /// jumping is a backward branch.
    pos: u32,
    params: Box<[u32]>,
    insts: Box<[DInst]>,
}

struct DInst {
    op: Opcode,
    args: Box<[u32]>,
    results: Box<[u32]>,
    /// The first result's type, else `INVALID`.
    res_ty: Type,
    /// The first argument's type, else `INVALID`.
    arg_ty: Type,
    /// The immediate, offset, callee index, signature or global value number.
    imm: i64,
    cond: Cond,
    /// An `atomic_rmw`'s operation.
    rmw: Option<AtomicRmwOp>,
    dests: Box<[Dest]>,
    /// The `SourceLoc` bits codegen gave the instruction.
    loc: u32,
}

#[derive(Clone, Copy)]
enum Cond {
    None,
    Int(IntCC),
    Float(FloatCC),
}

struct Dest {
    block: u32,
    args: Box<[u32]>,
}

enum Gv {
    Addr(usize),
    Tls(String, i64),
    Unsupported(String),
}

/// Stack slots up to this size live on the Rust stack; bigger frames are
/// allocated.
const SMALL_FRAME: usize = 512;

#[repr(align(16))]
struct SmallFrame([u8; SMALL_FRAME]);

fn decoded(p: &'static Program, idx: usize) -> Result<&'static Decoded, Trap> {
    let f = &p.funcs[idx];
    let body = f.body.as_ref().expect("decoded only for functions with bodies");
    f.decoded
        .get_or_init(|| decode(p, body))
        .as_ref()
        .map_err(|e| Trap::Fatal(format!("in `{}`: {e}", f.name)))
}

fn decode(p: &Program, func: &ir::Function) -> Result<Decoded, String> {
    let dfg = &func.dfg;
    let val = |v: ir::Value| dfg.resolve_aliases(v).as_u32();

    let mut slot_offsets = Vec::with_capacity(func.sized_stack_slots.len());
    let mut frame_size = 0usize;
    let mut frame_align = 16usize;
    for (_, slot) in func.sized_stack_slots.iter() {
        let align = 1usize << slot.align_shift;
        frame_align = frame_align.max(align);
        frame_size = frame_size.next_multiple_of(align.max(1));
        slot_offsets.push(frame_size);
        frame_size += slot.size as usize;
    }

    let user_index = |name: &ExternalName, want: u32| -> Result<i64, String> {
        match name {
            ExternalName::User(r) => {
                let n = &func.params.user_named_funcs()[*r];
                if n.namespace == want {
                    Ok(n.index as i64)
                } else {
                    Err(format!("a reference into namespace {} where {want} was expected", n.namespace))
                }
            }
            other => Err(format!("a reference to `{other:?}`, which the interpreter can't resolve")),
        }
    };

    let mut gvs = Vec::with_capacity(func.global_values.len());
    for (_, gv) in func.global_values.iter() {
        gvs.push(match gv {
            GlobalValueData::Symbol { name, offset, tls, .. } => match user_index(name, 1) {
                Ok(i) => match &p.data[i as usize] {
                    DataAddr::Addr(a) => {
                        if *tls {
                            Gv::Unsupported("a thread-local symbol defined by the program".to_string())
                        } else {
                            Gv::Addr((*a as i64).wrapping_add(offset.bits()) as usize)
                        }
                    }
                    DataAddr::Tls(n) => Gv::Tls(n.clone(), offset.bits()),
                },
                Err(e) => Gv::Unsupported(e),
            },
            other => Gv::Unsupported(format!("global value `{other}`")),
        });
    }

    let mut blocks: Vec<DBlock> = (0..dfg.num_blocks()).map(|_| DBlock::default()).collect();
    for (pos, block) in func.layout.blocks().enumerate() {
        let params = dfg.block_params(block).iter().map(|&v| val(v)).collect();
        let mut insts = Vec::new();
        for inst in func.layout.block_insts(block) {
            let data = &dfg.insts[inst];
            let args: Box<[u32]> = dfg.inst_args(inst).iter().map(|&v| val(v)).collect();
            let results: Box<[u32]> = dfg.inst_results(inst).iter().map(|&v| val(v)).collect();
            let res_ty = dfg.inst_results(inst).first().map_or(types::INVALID, |&v| dfg.value_type(v));
            let arg_ty = dfg.inst_args(inst).first().map_or(types::INVALID, |&v| dfg.value_type(v));
            let dests = data
                .branch_destination(&dfg.jump_tables)
                .iter()
                .map(|bc| Dest {
                    block: bc.block(&dfg.value_lists).as_u32(),
                    args: bc.args_slice(&dfg.value_lists).iter().map(|&v| val(v)).collect(),
                })
                .collect();
            let mut cond = Cond::None;
            let rmw = match *data {
                InstructionData::AtomicRmw { op, .. } => Some(op),
                _ => None,
            };
            let imm = match *data {
                InstructionData::UnaryImm { imm, .. } => imm.bits(),
                InstructionData::UnaryIeee64 { imm, .. } => imm.bits() as i64,
                InstructionData::UnaryIeee32 { imm, .. } => imm.bits() as i64,
                InstructionData::BinaryImm64 { imm, .. } => imm.bits(),
                InstructionData::IntCompareImm { cond: c, imm, .. } => {
                    cond = Cond::Int(c);
                    imm.bits()
                }
                InstructionData::IntCompare { cond: c, .. } => {
                    cond = Cond::Int(c);
                    0
                }
                InstructionData::FloatCompare { cond: c, .. } => {
                    cond = Cond::Float(c);
                    0
                }
                InstructionData::Load { offset, .. } | InstructionData::Store { offset, .. } => i64::from(offset),
                InstructionData::StackLoad { stack_slot, offset, .. }
                | InstructionData::StackStore { stack_slot, offset, .. } => {
                    slot_offsets[stack_slot.as_u32() as usize] as i64 + i64::from(offset)
                }
                InstructionData::Call { func_ref, .. } | InstructionData::FuncAddr { func_ref, .. } => {
                    user_index(&dfg.ext_funcs[func_ref].name, 0)?
                }
                InstructionData::CallIndirect { sig_ref, .. } => sig_ref.as_u32() as i64,
                InstructionData::UnaryGlobalValue { global_value, .. } => global_value.as_u32() as i64,
                _ => 0,
            };
            let loc = func.srcloc(inst).bits();
            insts.push(DInst { op: data.opcode(), args, results, res_ty, arg_ty, imm, cond, rmw, dests, loc });
        }
        blocks[block.as_u32() as usize] = DBlock { pos: pos as u32, params, insts: insts.into_boxed_slice() };
    }
    let entry = func.layout.entry_block().ok_or("a function with no blocks")?.as_u32();
    let sigs = func.dfg.signatures.values().map(|s| (s.clone(), OnceLock::new())).collect();
    Ok(Decoded { blocks, entry, nvalues: dfg.num_values(), frame_size, frame_align, sigs, gvs })
}

/// A panic leaving function `idx` through its call at `loc` goes in a
/// comptime run's trace. One raised while an earlier panic unwinds (in an
/// `ensure`) is contained by the runtime and isn't the one that stopped the
/// run, so its frames stay out.
#[cold]
fn unwinding(e: &Trap, idx: usize, loc: u32) {
    // SAFETY: reads the runtime's thread-local unwind depth.
    if matches!(e, Trap::Panic { .. }) && unsafe { ffi::rask_panic_unwinding() } == 0 {
        ct::unwound(idx, loc);
    }
}

/// Call function `idx` of the program: interpreted when it has a body,
/// through libffi when it's C.
pub(crate) fn call(p: &'static Program, idx: usize, args: &[u128]) -> Result<Vec<u128>, Trap> {
    if p.funcs[idx].body.is_none() {
        return ffi::call_import(p, idx, args);
    }
    let d = decoded(p, idx)?;
    ct::enter().map_err(|n| Trap::Stop(ct::Stop::Depth(n)))?;
    let result = call_body(p, idx, d, args);
    ct::leave();
    result
}

fn call_body(p: &'static Program, idx: usize, d: &'static Decoded, args: &[u128]) -> Result<Vec<u128>, Trap> {
    // SAFETY: reads the runtime's thread-local unwind stack head.
    let head = unsafe { ffi::rask_unwind_head() };

    let mut small = MaybeUninit::<SmallFrame>::uninit();
    let big = (d.frame_size > SMALL_FRAME).then(|| {
        Layout::from_size_align(d.frame_size, d.frame_align).expect("frame layout")
    });
    let frame = match big {
        // SAFETY: nonzero size; freed below.
        Some(layout) => unsafe { std::alloc::alloc(layout) },
        // SAFETY: only the address is taken.
        None => unsafe { std::ptr::addr_of_mut!((*small.as_mut_ptr()).0) as *mut u8 },
    };
    if frame.is_null() {
        return Err(Trap::Fatal("out of memory for a stack frame".to_string()));
    }

    let result = run(p, idx, d, args, frame as usize);

    if matches!(result, Err(Trap::Panic { .. })) {
        // The unwind records this frame pushed may live in its slots: run
        // them before the slots go.
        // SAFETY: `head` is a record below this frame's, still on the stack.
        unsafe { ffi::rask_unwind_run_to(head) };
    }
    if let Some(layout) = big {
        // SAFETY: allocated above with this layout.
        unsafe { std::alloc::dealloc(frame, layout) };
    }
    result
}

#[inline]
fn bits(ty: Type) -> u32 {
    ty.bits()
}

#[inline]
fn mask(v: u128, bits: u32) -> u128 {
    if bits >= 128 {
        v
    } else {
        v & ((1u128 << bits) - 1)
    }
}

#[inline]
fn sx(v: u128, bits: u32) -> i128 {
    if bits >= 128 || bits == 0 {
        v as i128
    } else {
        let s = 128 - bits;
        ((v << s) as i128) >> s
    }
}

fn signal(sig: libc::c_int, what: &str) -> Trap {
    if ct::active() {
        return Trap::Fatal(what.to_string());
    }
    // SAFETY: raising a signal the runtime handles (flush, then die by it),
    // as the native instruction would have.
    unsafe { libc::raise(sig) };
    Trap::Fatal(format!("{what} (signal {sig} returned)"))
}

fn run(p: &'static Program, idx: usize, d: &Decoded, args: &[u128], frame: usize) -> Result<Vec<u128>, Trap> {
    let mut regs = vec![0u128; d.nvalues];
    let mut tmp: Vec<u128> = Vec::new();
    let entry = &d.blocks[d.entry as usize];
    if entry.params.len() != args.len() {
        return Err(Trap::Fatal(format!(
            "`{}` called with {} arguments, takes {}",
            p.funcs[idx].name,
            args.len(),
            entry.params.len()
        )));
    }
    for (&r, &a) in entry.params.iter().zip(args) {
        regs[r as usize] = a;
    }
    let sp_marker = 0u8;
    let sp = &sp_marker as *const u8 as usize;

    let mut block = &d.blocks[d.entry as usize];
    'blocks: loop {
        for inst in block.insts.iter() {
            let a = |k: usize| regs[inst.args[k] as usize];
            let w = bits(inst.res_ty);
            let value: u128 = match inst.op {
                Opcode::Iconst => mask(inst.imm as i128 as u128, w),
                Opcode::F64const | Opcode::F32const => mask(inst.imm as u64 as u128, w),

                Opcode::Iadd => mask(a(0).wrapping_add(a(1)), w),
                Opcode::IaddImm => mask(a(0).wrapping_add(inst.imm as i128 as u128), w),
                Opcode::Isub => mask(a(0).wrapping_sub(a(1)), w),
                Opcode::Imul => mask(a(0).wrapping_mul(a(1)), w),
                Opcode::Ineg => mask(0u128.wrapping_sub(a(0)), w),
                Opcode::Udiv | Opcode::Urem => {
                    let (x, y) = (a(0), a(1));
                    if y == 0 {
                        return Err(signal(libc::SIGFPE, "integer division by zero"));
                    }
                    if inst.op == Opcode::Udiv { x / y } else { x % y }
                }
                Opcode::Sdiv | Opcode::Srem => {
                    let (x, y) = (sx(a(0), w), sx(a(1), w));
                    if y == 0 {
                        return Err(signal(libc::SIGFPE, "integer division by zero"));
                    }
                    if inst.op == Opcode::Sdiv {
                        if y == -1 && x == sx(1u128 << (w - 1), w) {
                            return Err(signal(libc::SIGFPE, "integer division overflow"));
                        }
                        mask(x.wrapping_div(y) as u128, w)
                    } else {
                        mask(x.wrapping_rem(y) as u128, w)
                    }
                }

                Opcode::Band => a(0) & a(1),
                Opcode::Bor => a(0) | a(1),
                Opcode::Bxor => a(0) ^ a(1),
                Opcode::BandImm => a(0) & mask(inst.imm as i128 as u128, w),
                Opcode::BorImm => a(0) | mask(inst.imm as i128 as u128, w),
                Opcode::BxorImm => a(0) ^ mask(inst.imm as i128 as u128, w),
                Opcode::Bnot => mask(!a(0), w),
                Opcode::Ishl | Opcode::Ushr | Opcode::Sshr | Opcode::IshlImm | Opcode::UshrImm | Opcode::SshrImm => {
                    let amt = match inst.op {
                        Opcode::Ishl | Opcode::Ushr | Opcode::Sshr => a(1),
                        _ => inst.imm as u128,
                    } as u32
                        & (w - 1);
                    match inst.op {
                        Opcode::Ishl | Opcode::IshlImm => mask(a(0) << amt, w),
                        Opcode::Ushr | Opcode::UshrImm => a(0) >> amt,
                        _ => mask((sx(a(0), w) >> amt) as u128, w),
                    }
                }
                Opcode::Rotl | Opcode::Rotr => {
                    let amt = (a(1) as u32) & (w - 1);
                    let x = a(0);
                    if amt == 0 {
                        x
                    } else if inst.op == Opcode::Rotl {
                        mask((x << amt) | (x >> (w - amt)), w)
                    } else {
                        mask((x >> amt) | (x << (w - amt)), w)
                    }
                }
                Opcode::Popcnt => a(0).count_ones() as u128,
                Opcode::Clz => (a(0).leading_zeros() - (128 - w)) as u128,
                Opcode::Ctz => {
                    let x = a(0);
                    if x == 0 { w as u128 } else { x.trailing_zeros() as u128 }
                }
                Opcode::Bitrev => a(0).reverse_bits() >> (128 - w),
                Opcode::Bswap => a(0).swap_bytes() >> (128 - w),

                Opcode::Uextend => a(0),
                Opcode::Sextend => mask(sx(a(0), bits(inst.arg_ty)) as u128, w),
                Opcode::Ireduce => mask(a(0), w),
                Opcode::Iconcat => a(0) | (a(1) << 64),
                Opcode::Bitcast => a(0),

                Opcode::UaddOverflow
                | Opcode::SaddOverflow
                | Opcode::UsubOverflow
                | Opcode::SsubOverflow
                | Opcode::UmulOverflow
                | Opcode::SmulOverflow => {
                    let (v, of) = overflow_op(inst.op, a(0), a(1), w);
                    regs[inst.results[1] as usize] = of as u128;
                    v
                }

                Opcode::Icmp | Opcode::IcmpImm => {
                    let aw = bits(inst.arg_ty);
                    let y = if inst.op == Opcode::Icmp { a(1) } else { mask(inst.imm as i128 as u128, aw) };
                    let Cond::Int(cc) = inst.cond else { unreachable!() };
                    icmp(cc, a(0), y, aw) as u128
                }
                Opcode::Fcmp => {
                    let Cond::Float(cc) = inst.cond else { unreachable!() };
                    let (x, y) = if inst.arg_ty == types::F32 {
                        (f32::from_bits(a(0) as u32) as f64, f32::from_bits(a(1) as u32) as f64)
                    } else {
                        (f64::from_bits(a(0) as u64), f64::from_bits(a(1) as u64))
                    };
                    fcmp(cc, x, y) as u128
                }
                Opcode::Select => {
                    if a(0) != 0 { a(1) } else { a(2) }
                }

                Opcode::Load => {
                    let addr = (a(0) as u64).wrapping_add(inst.imm as u64) as usize;
                    // SAFETY: the program's own load; native would do the same.
                    let v = unsafe { read(addr, inst.res_ty) };
                    if track::on() && track::poisoned(v, inst.res_ty.bytes()) {
                        track::touched(addr, inst.res_ty.bytes(), false, idx, inst.loc);
                    }
                    v
                }
                Opcode::Store => {
                    let addr = (a(1) as u64).wrapping_add(inst.imm as u64) as usize;
                    // A store over poison may be into a freed block.
                    // SAFETY: the bytes the store is about to write.
                    if track::on() && track::poisoned(unsafe { read(addr, inst.arg_ty) }, inst.arg_ty.bytes()) {
                        track::touched(addr, inst.arg_ty.bytes(), true, idx, inst.loc);
                    }
                    // SAFETY: the program's own store.
                    unsafe { write(addr, inst.arg_ty, a(0)) };
                    continue;
                }
                // The program's own atomics, on its own memory: other
                // threads may be at the same cell, natively or interpreted.
                // SAFETY: as for `Load` and `Store`; codegen aligns a cell.
                Opcode::AtomicLoad => unsafe { atomic_load(a(0) as usize, inst.res_ty) },
                Opcode::AtomicStore => {
                    // SAFETY: as above.
                    unsafe { atomic_store(a(1) as usize, inst.arg_ty, a(0)) };
                    continue;
                }
                // SAFETY: as above.
                Opcode::AtomicCas => unsafe { atomic_cas(a(0) as usize, inst.res_ty, a(1), a(2)) },
                Opcode::AtomicRmw => {
                    let op = inst.rmw.expect("an atomic_rmw decodes with its operation");
                    // SAFETY: as above.
                    unsafe { atomic_rmw(a(0) as usize, inst.res_ty, op, a(1)) }
                }
                Opcode::Fence => {
                    std::sync::atomic::fence(SeqCst);
                    continue;
                }
                Opcode::StackAddr => (frame + inst.imm as usize) as u128,
                // SAFETY: inside this frame's slots, as codegen laid them out.
                Opcode::StackLoad => unsafe { read(frame + inst.imm as usize, inst.res_ty) },
                Opcode::StackStore => {
                    // SAFETY: as above.
                    unsafe { write(frame + inst.imm as usize, inst.arg_ty, a(0)) };
                    continue;
                }
                Opcode::GlobalValue | Opcode::TlsValue => match &d.gvs[inst.imm as usize] {
                    Gv::Addr(addr) => *addr as u128,
                    Gv::Tls(name, off) => match rask_runtime_sys::data_symbol(name) {
                        Some(base) => (base as i64).wrapping_add(*off) as u64 as u128,
                        None => return Err(Trap::Fatal(format!("no thread-local `{name}` in the runtime"))),
                    },
                    Gv::Unsupported(what) => return Err(Trap::Fatal(format!("in `{}`: {what}", p.funcs[idx].name))),
                },
                Opcode::FuncAddr => ffi::func_addr(p, inst.imm as usize).map_err(Trap::Fatal)? as u128,
                Opcode::GetStackPointer => sp as u128,

                Opcode::Call => {
                    tmp.clear();
                    tmp.extend(inst.args.iter().map(|&r| regs[r as usize]));
                    let rets = track::calling(idx, inst.loc, || call(p, inst.imm as usize, &tmp))
                        .inspect_err(|e| unwinding(e, idx, inst.loc))?;
                    for (&r, v) in inst.results.iter().zip(rets) {
                        regs[r as usize] = v;
                    }
                    continue;
                }
                Opcode::CallIndirect => {
                    let callee = a(0) as usize;
                    tmp.clear();
                    tmp.extend(inst.args[1..].iter().map(|&r| regs[r as usize]));
                    let interpreted = p.trampolines.read().unwrap().get(&callee).copied();
                    let rets = track::calling(idx, inst.loc, || match interpreted {
                        Some(target) => call(p, target, &tmp),
                        None => {
                            let (sig, native) = &d.sigs[inst.imm as usize];
                            let native = native
                                .get_or_init(|| ffi::NativeSig::new(sig))
                                .as_ref()
                                .map_err(|e| Trap::Fatal(e.clone()))?;
                            if callee == 0 {
                                return Err(signal(libc::SIGSEGV, "call through a null function pointer"));
                            }
                            native.call(callee, &tmp)
                        }
                    })
                    .inspect_err(|e| unwinding(e, idx, inst.loc))?;
                    for (&r, v) in inst.results.iter().zip(rets) {
                        regs[r as usize] = v;
                    }
                    continue;
                }

                Opcode::Jump | Opcode::Brif | Opcode::BrTable => {
                    let k = match inst.op {
                        Opcode::Jump => 0,
                        Opcode::Brif => (a(0) == 0) as usize,
                        _ => {
                            let i = a(0) as usize;
                            if i + 1 < inst.dests.len() { i + 1 } else { 0 }
                        }
                    };
                    let dest = &inst.dests[k];
                    let next = &d.blocks[dest.block as usize];
                    if next.pos <= block.pos {
                        ct::tick().map_err(|q| Trap::Stop(ct::Stop::Quota(q)))?;
                    }
                    tmp.clear();
                    tmp.extend(dest.args.iter().map(|&r| regs[r as usize]));
                    for (&r, &v) in next.params.iter().zip(tmp.iter()) {
                        regs[r as usize] = v;
                    }
                    block = next;
                    continue 'blocks;
                }
                Opcode::Return => {
                    return Ok(inst.args.iter().map(|&r| regs[r as usize]).collect());
                }
                Opcode::Trap => return Err(signal(libc::SIGILL, "trap")),

                Opcode::Fpromote => (f32::from_bits(a(0) as u32) as f64).to_bits() as u128,
                Opcode::Fdemote => (f64::from_bits(a(0) as u64) as f32).to_bits() as u128,
                Opcode::FcvtFromSint => {
                    let x = sx(a(0), bits(inst.arg_ty));
                    if inst.res_ty == types::F32 {
                        (x as f32).to_bits() as u128
                    } else {
                        (x as f64).to_bits() as u128
                    }
                }
                Opcode::FcvtFromUint => {
                    let x = a(0);
                    if inst.res_ty == types::F32 {
                        (x as f32).to_bits() as u128
                    } else {
                        (x as f64).to_bits() as u128
                    }
                }
                Opcode::FcvtToSintSat | Opcode::FcvtToUintSat => {
                    let x = if inst.arg_ty == types::F32 {
                        f32::from_bits(a(0) as u32) as f64
                    } else {
                        f64::from_bits(a(0) as u64)
                    };
                    let signed = inst.op == Opcode::FcvtToSintSat;
                    mask(
                        match (w, signed) {
                            (8, true) => x as i8 as i128 as u128,
                            (16, true) => x as i16 as i128 as u128,
                            (32, true) => x as i32 as i128 as u128,
                            (64, true) => x as i64 as i128 as u128,
                            (_, true) => x as i128 as u128,
                            (8, false) => x as u8 as u128,
                            (16, false) => x as u16 as u128,
                            (32, false) => x as u32 as u128,
                            (64, false) => x as u64 as u128,
                            (_, false) => x as u128,
                        },
                        w,
                    )
                }
                Opcode::Fadd | Opcode::Fsub | Opcode::Fmul | Opcode::Fdiv => {
                    if inst.res_ty == types::F32 {
                        let (x, y) = (f32::from_bits(a(0) as u32), f32::from_bits(a(1) as u32));
                        (match inst.op {
                            Opcode::Fadd => x + y,
                            Opcode::Fsub => x - y,
                            Opcode::Fmul => x * y,
                            _ => x / y,
                        })
                        .to_bits() as u128
                    } else {
                        let (x, y) = (f64::from_bits(a(0) as u64), f64::from_bits(a(1) as u64));
                        (match inst.op {
                            Opcode::Fadd => x + y,
                            Opcode::Fsub => x - y,
                            Opcode::Fmul => x * y,
                            _ => x / y,
                        })
                        .to_bits() as u128
                    }
                }
                Opcode::Fneg => a(0) ^ (1u128 << (w - 1)),
                Opcode::Fabs => a(0) & !(1u128 << (w - 1)),
                Opcode::Floor | Opcode::Ceil | Opcode::Trunc | Opcode::Nearest => {
                    if inst.res_ty == types::F32 {
                        let x = f32::from_bits(a(0) as u32);
                        (match inst.op {
                            Opcode::Floor => x.floor(),
                            Opcode::Ceil => x.ceil(),
                            Opcode::Trunc => x.trunc(),
                            _ => x.round_ties_even(),
                        })
                        .to_bits() as u128
                    } else {
                        let x = f64::from_bits(a(0) as u64);
                        (match inst.op {
                            Opcode::Floor => x.floor(),
                            Opcode::Ceil => x.ceil(),
                            Opcode::Trunc => x.trunc(),
                            _ => x.round_ties_even(),
                        })
                        .to_bits() as u128
                    }
                }

                op => {
                    return Err(Trap::Fatal(format!(
                        "instruction `{op}` in `{}` is one the interpreter doesn't run yet",
                        p.funcs[idx].name
                    )))
                }
            };
            regs[inst.results[0] as usize] = value;
        }
        return Err(Trap::Fatal(format!("`{}` fell off the end of a block", p.funcs[idx].name)));
    }
}

fn overflow_op(op: Opcode, x: u128, y: u128, w: u32) -> (u128, bool) {
    let (sx_, sy) = (sx(x, w), sx(y, w));
    let smin = sx(1u128 << (w - 1), w);
    let smax = -(smin + 1);
    let in_signed = |v: i128| v >= smin && v <= smax;
    match op {
        Opcode::UaddOverflow => {
            let (v, c) = x.overflowing_add(y);
            (mask(v, w), c || (w < 128 && v >> w != 0))
        }
        Opcode::UsubOverflow => (mask(x.wrapping_sub(y), w), y > x),
        Opcode::UmulOverflow => match x.checked_mul(y) {
            Some(v) => (mask(v, w), w < 128 && v >> w != 0),
            None => (x.wrapping_mul(y), true),
        },
        Opcode::SaddOverflow => match sx_.checked_add(sy) {
            Some(v) => (mask(v as u128, w), !in_signed(v)),
            None => (mask(sx_.wrapping_add(sy) as u128, w), true),
        },
        Opcode::SsubOverflow => match sx_.checked_sub(sy) {
            Some(v) => (mask(v as u128, w), !in_signed(v)),
            None => (mask(sx_.wrapping_sub(sy) as u128, w), true),
        },
        _ => match sx_.checked_mul(sy) {
            Some(v) => (mask(v as u128, w), !in_signed(v)),
            None => (mask(sx_.wrapping_mul(sy) as u128, w), true),
        },
    }
}

fn icmp(cc: IntCC, x: u128, y: u128, w: u32) -> bool {
    let (a, b) = (sx(x, w), sx(y, w));
    match cc {
        IntCC::Equal => x == y,
        IntCC::NotEqual => x != y,
        IntCC::SignedLessThan => a < b,
        IntCC::SignedGreaterThanOrEqual => a >= b,
        IntCC::SignedGreaterThan => a > b,
        IntCC::SignedLessThanOrEqual => a <= b,
        IntCC::UnsignedLessThan => x < y,
        IntCC::UnsignedGreaterThanOrEqual => x >= y,
        IntCC::UnsignedGreaterThan => x > y,
        IntCC::UnsignedLessThanOrEqual => x <= y,
    }
}

fn fcmp(cc: FloatCC, x: f64, y: f64) -> bool {
    let uno = x.is_nan() || y.is_nan();
    match cc {
        FloatCC::Ordered => !uno,
        FloatCC::Unordered => uno,
        FloatCC::Equal => x == y,
        FloatCC::NotEqual => x != y,
        FloatCC::OrderedNotEqual => !uno && x != y,
        FloatCC::UnorderedOrEqual => uno || x == y,
        FloatCC::LessThan => x < y,
        FloatCC::LessThanOrEqual => x <= y,
        FloatCC::GreaterThan => x > y,
        FloatCC::GreaterThanOrEqual => x >= y,
        FloatCC::UnorderedOrLessThan => uno || x < y,
        FloatCC::UnorderedOrLessThanOrEqual => uno || x <= y,
        FloatCC::UnorderedOrGreaterThan => uno || x > y,
        FloatCC::UnorderedOrGreaterThanOrEqual => uno || x >= y,
    }
}

// Cranelift's atomics are all sequentially consistent, and so are these.

macro_rules! at_width {
    ($ty:expr, $addr:expr, |$cell:ident, $t:ident| $body:expr) => {
        match $ty.bytes() {
            1 => { type $t = u8; let $cell = std::sync::atomic::AtomicU8::from_ptr($addr as *mut u8); $body }
            2 => { type $t = u16; let $cell = std::sync::atomic::AtomicU16::from_ptr($addr as *mut u16); $body }
            4 => { type $t = u32; let $cell = std::sync::atomic::AtomicU32::from_ptr($addr as *mut u32); $body }
            _ => { type $t = u64; let $cell = std::sync::atomic::AtomicU64::from_ptr($addr as *mut u64); $body }
        }
    };
}

/// # Safety
/// `addr` must hold `ty.bytes()` bytes, aligned to that, that every other
/// access while this one runs reaches atomically.
unsafe fn atomic_load(addr: usize, ty: Type) -> u128 {
    at_width!(ty, addr, |cell, T| cell.load(SeqCst) as u128)
}

/// # Safety
/// As for `atomic_load`.
unsafe fn atomic_store(addr: usize, ty: Type, v: u128) {
    at_width!(ty, addr, |cell, T| cell.store(v as T, SeqCst))
}

/// What the cell held; it now holds `new` if that was `expected`.
///
/// # Safety
/// As for `atomic_load`.
unsafe fn atomic_cas(addr: usize, ty: Type, expected: u128, new: u128) -> u128 {
    at_width!(ty, addr, |cell, T| match cell.compare_exchange(expected as T, new as T, SeqCst, SeqCst) {
        Ok(v) | Err(v) => v as u128,
    })
}

/// What the cell held before `op` with `x` replaced it.
///
/// # Safety
/// As for `atomic_load`.
unsafe fn atomic_rmw(addr: usize, ty: Type, op: AtomicRmwOp, x: u128) -> u128 {
    let w = ty.bits();
    let mut old = atomic_load(addr, ty);
    loop {
        let (sold, sxx) = (sx(old, w), sx(x, w));
        let new = match op {
            AtomicRmwOp::Add => mask(old.wrapping_add(x), w),
            AtomicRmwOp::Sub => mask(old.wrapping_sub(x), w),
            AtomicRmwOp::And => old & x,
            AtomicRmwOp::Nand => mask(!(old & x), w),
            AtomicRmwOp::Or => old | x,
            AtomicRmwOp::Xor => old ^ x,
            AtomicRmwOp::Xchg => x,
            AtomicRmwOp::Umin => old.min(x),
            AtomicRmwOp::Umax => old.max(x),
            AtomicRmwOp::Smin => if sold <= sxx { old } else { x },
            AtomicRmwOp::Smax => if sold >= sxx { old } else { x },
        };
        let seen = atomic_cas(addr, ty, old, new);
        if seen == old {
            return old;
        }
        old = seen;
    }
}

/// Read a value of type `ty` at `addr`.
///
/// # Safety
/// `addr` must hold `ty.bytes()` readable bytes.
pub(crate) unsafe fn read(addr: usize, ty: Type) -> u128 {
    match ty.bytes() {
        1 => *(addr as *const u8) as u128,
        2 => (addr as *const u16).read_unaligned() as u128,
        4 => (addr as *const u32).read_unaligned() as u128,
        8 => (addr as *const u64).read_unaligned() as u128,
        _ => (addr as *const u128).read_unaligned(),
    }
}

/// Write `v`, of type `ty`, at `addr`.
///
/// # Safety
/// `addr` must hold `ty.bytes()` writable bytes.
pub(crate) unsafe fn write(addr: usize, ty: Type, v: u128) {
    match ty.bytes() {
        1 => *(addr as *mut u8) = v as u8,
        2 => (addr as *mut u16).write_unaligned(v as u16),
        4 => (addr as *mut u32).write_unaligned(v as u32),
        8 => (addr as *mut u64).write_unaligned(v as u64),
        _ => (addr as *mut u128).write_unaligned(v),
    }
}
