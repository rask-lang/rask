// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Executing a function's IR.
//!
//! Each function is decoded once, on its first call, into a flat form with
//! value numbers resolved and immediates pulled out. A frame keeps every SSA
//! value as a `u128` cut to its type's width (floats as their bits), and its
//! stack slots in one block of real memory, so the program's pointers into
//! its own frame are real addresses C can read.

use std::alloc::Layout;
use std::ffi::c_char;
use std::mem::MaybeUninit;
use std::sync::OnceLock;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{self, types, ExternalName, GlobalValueData, InstructionData, Opcode, Type};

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
            insts.push(DInst { op: data.opcode(), args, results, res_ty, arg_ty, imm, cond, dests, loc });
        }
        blocks[block.as_u32() as usize] = DBlock { pos: pos as u32, params, insts: insts.into_boxed_slice() };
    }
    let entry = func.layout.entry_block().ok_or("a function with no blocks")?.as_u32();
    let sigs = func.dfg.signatures.values().map(|s| (s.clone(), OnceLock::new())).collect();
    Ok(Decoded { blocks, entry, nvalues: dfg.num_values(), frame_size, frame_align, sigs, gvs })
}

/// What a native frame costs on the stack besides its slots: the return
/// address, the saved frame pointer and a few saved registers. A recursion
/// of small functions compiled natively takes about this much per call.
const FRAME_OVERHEAD: usize = 48;

/// What the C frames between an interpreted call into C and C's call back
/// into Rask (a sort and its comparator call, say) cost natively, roughly.
const C_BETWEEN: usize = 256;

/// Slot memory a run loop has before it allocates: enough for the frames of
/// a callback from C that calls nothing deep.
const FIRST_CHUNK: usize = 1024;

#[repr(align(16))]
struct FirstChunk {
    _bytes: [u8; FIRST_CHUNK],
}

/// The stack slots of one run loop's frames, freed in the reverse order of
/// taking. A frame's slots are real memory whose address the program may
/// hand to C, so they never move: the arena grows by adding chunks, not by
/// reallocating. Chunk 0 is the loop's own `FirstChunk`, on the host stack.
struct Slots {
    /// Start and size of each chunk.
    chunks: Vec<(usize, usize)>,
    cur: usize,
    top: usize,
}

type Mark = (usize, usize);

impl Slots {
    fn new(first: usize) -> Slots {
        Slots { chunks: vec![(first, FIRST_CHUNK)], cur: 0, top: 0 }
    }

    fn mark(&self) -> Mark {
        (self.cur, self.top)
    }

    fn release(&mut self, m: Mark) {
        (self.cur, self.top) = m;
    }

    fn take(&mut self, size: usize, align: usize) -> Result<usize, Trap> {
        loop {
            let (base, cap) = self.chunks[self.cur];
            let at = (base + self.top).next_multiple_of(align);
            if at + size <= base + cap {
                self.top = at + size - base;
                return Ok(at);
            }
            // The rest of this chunk stays unused until the frames in it go.
            let want = (cap * 2).clamp(64 << 10, 4 << 20).max(size + align);
            self.cur += 1;
            self.top = 0;
            if self.cur < self.chunks.len() && self.chunks[self.cur].1 >= size + align {
                continue;
            }
            if self.cur < self.chunks.len() {
                // Too small for this frame, and nothing in it is in use.
                let (old, old_cap) = self.chunks[self.cur];
                // SAFETY: allocated below with this layout.
                unsafe { std::alloc::dealloc(old as *mut u8, Self::layout(old_cap)) };
            }
            // SAFETY: nonzero size; freed on release or drop.
            let ptr = unsafe { std::alloc::alloc(Self::layout(want)) };
            if ptr.is_null() {
                self.chunks.truncate(self.cur);
                self.cur -= 1;
                return Err(Trap::Fatal("out of memory for a stack frame".to_string()));
            }
            if self.cur < self.chunks.len() {
                self.chunks[self.cur] = (ptr as usize, want);
            } else {
                self.chunks.push((ptr as usize, want));
            }
        }
    }

    fn layout(size: usize) -> Layout {
        Layout::from_size_align(size, 16).expect("chunk layout")
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        for &(ptr, cap) in &self.chunks[1..] {
            // SAFETY: allocated in `take` with this layout.
            unsafe { std::alloc::dealloc(ptr as *mut u8, Self::layout(cap)) };
        }
    }
}

/// An interpreted call in progress.
struct Frame {
    idx: usize,
    d: &'static Decoded,
    regs: Vec<u128>,
    block: u32,
    /// The next instruction of `block`; while the frame waits on a call,
    /// one past that call.
    pc: usize,
    /// This frame's stack slots.
    slots: usize,
    /// The arena before them.
    mark: Mark,
    /// The runtime's unwind stack head when the frame began.
    head: *mut std::ffi::c_void,
    /// What the frame counts for against the stack limit.
    cost: usize,
    /// The call record of the call the frame waits on.
    calling: Option<usize>,
}

impl Frame {
    /// The call the frame waits on.
    fn call_inst(&self) -> &'static DInst {
        &self.d.blocks[self.block as usize].insts[self.pc - 1]
    }
}

enum Exit {
    /// Call interpreted function `idx` with the arguments in `tmp`.
    Call(usize),
    /// Return the values in `tmp`.
    Return,
}

/// A panic leaving function `idx` through its call at `loc` goes in a
/// comptime run's trace.
#[cold]
fn unwinding(e: &Trap, idx: usize, loc: u32) {
    if matches!(e, Trap::Panic { .. }) {
        ct::unwound(idx, loc);
    }
}

/// Call function `idx` of the program: interpreted when it has a body,
/// through libffi when it's C.
///
/// One call here runs every interpreted call the program makes until it
/// returns, on a frame stack of its own: a Rask call doesn't recurse in the
/// interpreter, so a deep recursion costs heap, not host stack. Only C
/// calling back into Rask (a comparator handed to a sort, a task's entry)
/// comes back here and starts another loop.
///
/// The program's stack checks still work: `get_stack_pointer` answers with
/// where the loop's first frame would be natively, less what the frames
/// above it would cost natively. So the stack limit stops a recursion at
/// about the depth a native build reaches, with the same panic. A loop C
/// started also really uses host stack, and starts no higher than that; a
/// recursion through a callback costs the host a few KiB a level and runs
/// out sooner than native, with the same panic.
pub(crate) fn call(p: &'static Program, idx: usize, args: &[u128]) -> Result<Vec<u128>, Trap> {
    if p.funcs[idx].body.is_none() {
        return ffi::call_import(p, idx, args);
    }
    let mut first = MaybeUninit::<FirstChunk>::uninit();
    let mut slots = Slots::new(first.as_mut_ptr() as usize);
    let host = &first as *const _ as usize;
    // SAFETY: reads a thread-local.
    let caller = unsafe { ffi::rask_stack_program_sp() } as usize;
    let sp = match caller {
        0 => host,
        // C called back into Rask: the program's stack goes on below the
        // interpreted frame that called C, past the C frames between. The
        // host stack is the floor: what this loop itself uses is real.
        caller => host.min(caller.saturating_sub(C_BETWEEN)),
    };
    let mut used = 0usize;
    let mut spare: Vec<Vec<u128>> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut tmp = args.to_vec();

    let mut cur = enter(p, idx, &tmp, &mut slots, &mut spare, &mut used)?;
    let failed = loop {
        match exec(p, &mut cur, &mut tmp, sp - used) {
            Ok(Exit::Call(target)) => {
                let at = cur.call_inst();
                let calling = track::push(cur.idx, at.loc);
                match enter(p, target, &tmp, &mut slots, &mut spare, &mut used) {
                    Ok(callee) => {
                        cur.calling = calling;
                        stack.push(std::mem::replace(&mut cur, callee));
                    }
                    Err(e) => {
                        track::pop(calling);
                        unwinding(&e, cur.idx, at.loc);
                        break e;
                    }
                }
            }
            Ok(Exit::Return) => {
                leave(cur, &mut slots, &mut spare, &mut used);
                match stack.pop() {
                    None => return Ok(tmp),
                    Some(caller) => {
                        cur = caller;
                        track::pop(cur.calling.take());
                        for (&r, &v) in cur.call_inst().results.iter().zip(tmp.iter()) {
                            cur.regs[r as usize] = v;
                        }
                    }
                }
            }
            Err(e) => break e,
        }
    };

    // `failed` leaves every frame, innermost first.
    loop {
        if matches!(failed, Trap::Panic { .. }) {
            // The unwind records this frame pushed may live in its slots:
            // run them before the slots go.
            // They run where the frame is, as natively.
            // SAFETY: `head` is a record below this frame's, still live.
            unsafe {
                let outer = ffi::rask_stack_program_sp_swap((sp - used) as *mut c_char);
                ffi::rask_unwind_run_to(cur.head);
                ffi::rask_stack_program_sp_swap(outer);
            }
        }
        leave(cur, &mut slots, &mut spare, &mut used);
        match stack.pop() {
            None => {
                if caller == 0 && matches!(failed, Trap::Panic { .. }) {
                    // The program's frames on this stack are all gone, so an
                    // overflow is over (the C catches on the way here passed
                    // it on).
                    // SAFETY: plain thread-local update.
                    unsafe { ffi::rask_stack_limit_restore() };
                }
                return Err(failed);
            }
            Some(caller) => {
                cur = caller;
                track::pop(cur.calling.take());
                unwinding(&failed, cur.idx, cur.call_inst().loc);
            }
        }
    }
}

/// Begin a frame for interpreted function `idx` with `args`.
fn enter(
    p: &'static Program,
    idx: usize,
    args: &[u128],
    slots: &mut Slots,
    spare: &mut Vec<Vec<u128>>,
    used: &mut usize,
) -> Result<Frame, Trap> {
    let d = decoded(p, idx)?;
    let entry = &d.blocks[d.entry as usize];
    if entry.params.len() != args.len() {
        return Err(Trap::Fatal(format!(
            "`{}` called with {} arguments, takes {}",
            p.funcs[idx].name,
            args.len(),
            entry.params.len()
        )));
    }
    ct::enter().map_err(|n| Trap::Stop(ct::Stop::Depth(n)))?;
    // SAFETY: reads the runtime's thread-local unwind stack head.
    let head = unsafe { ffi::rask_unwind_head() };
    let mark = slots.mark();
    let at = match slots.take(d.frame_size, d.frame_align) {
        Ok(at) => at,
        Err(e) => {
            ct::leave();
            return Err(e);
        }
    };
    let mut regs = spare.pop().unwrap_or_default();
    regs.clear();
    regs.resize(d.nvalues, 0);
    for (&r, &a) in entry.params.iter().zip(args) {
        regs[r as usize] = a;
    }
    let cost = d.frame_size.next_multiple_of(16) + FRAME_OVERHEAD;
    *used += cost;
    Ok(Frame { idx, d, regs, block: d.entry, pc: 0, slots: at, mark, head, cost, calling: None })
}

/// End frame `f`.
fn leave(f: Frame, slots: &mut Slots, spare: &mut Vec<Vec<u128>>, used: &mut usize) {
    slots.release(f.mark);
    *used -= f.cost;
    ct::leave();
    spare.push(f.regs);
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

fn signal(sig: std::ffi::c_int, what: &str) -> Trap {
    if ct::active() {
        return Trap::Fatal(what.to_string());
    }
    // SAFETY: raising a signal the runtime handles (flush, then die by it),
    // as the native instruction would have.
    unsafe { crate::c::raise(sig) };
    Trap::Fatal(format!("{what} (signal {sig} returned)"))
}

/// Run frame `f` until it calls an interpreted function or returns.
fn exec(p: &'static Program, f: &mut Frame, tmp: &mut Vec<u128>, sp: usize) -> Result<Exit, Trap> {
    let (idx, d, frame) = (f.idx, f.d, f.slots);
    let regs = &mut f.regs;
    let mut at = f.block;
    let mut block = &d.blocks[at as usize];
    let mut pc = f.pc;
    'blocks: loop {
        while let Some(inst) = block.insts.get(pc) {
            pc += 1;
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
                        return Err(signal(crate::c::SIGFPE, "integer division by zero"));
                    }
                    if inst.op == Opcode::Udiv { x / y } else { x % y }
                }
                Opcode::Sdiv | Opcode::Srem => {
                    let (x, y) = (sx(a(0), w), sx(a(1), w));
                    if y == 0 {
                        return Err(signal(crate::c::SIGFPE, "integer division by zero"));
                    }
                    if inst.op == Opcode::Sdiv {
                        if y == -1 && x == sx(1u128 << (w - 1), w) {
                            return Err(signal(crate::c::SIGFPE, "integer division overflow"));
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

                Opcode::Call | Opcode::CallIndirect => {
                    let target = if inst.op == Opcode::Call {
                        Some(inst.imm as usize)
                    } else {
                        p.trampolines.read().unwrap().get(&(a(0) as usize)).copied()
                    };
                    let skip = (inst.op == Opcode::CallIndirect) as usize;
                    tmp.clear();
                    tmp.extend(inst.args[skip..].iter().map(|&r| regs[r as usize]));
                    if let Some(t) = target.filter(|&t| p.funcs[t].body.is_some()) {
                        (f.block, f.pc) = (at, pc);
                        return Ok(Exit::Call(t));
                    }
                    // SAFETY: plain thread-local swaps; put back below.
                    let outer = unsafe { ffi::rask_stack_program_sp_swap(sp as *mut c_char) };
                    let rets = track::calling(idx, inst.loc, || match target {
                        Some(t) => ffi::call_import(p, t, tmp),
                        None => {
                            let callee = a(0) as usize;
                            let (sig, native) = &d.sigs[inst.imm as usize];
                            let native = native
                                .get_or_init(|| ffi::NativeSig::new(sig))
                                .as_ref()
                                .map_err(|e| Trap::Fatal(e.clone()))?;
                            if callee == 0 {
                                return Err(signal(crate::c::SIGSEGV, "call through a null function pointer"));
                            }
                            native.call(callee, tmp)
                        }
                    });
                    // SAFETY: as above.
                    unsafe { ffi::rask_stack_program_sp_swap(outer) };
                    let rets = rets.inspect_err(|e| unwinding(e, idx, inst.loc))?;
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
                    (at, block, pc) = (dest.block, next, 0);
                    continue 'blocks;
                }
                Opcode::Return => {
                    tmp.clear();
                    tmp.extend(inst.args.iter().map(|&r| regs[r as usize]));
                    return Ok(Exit::Return);
                }
                Opcode::Trap => return Err(signal(crate::c::SIGILL, "trap")),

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
