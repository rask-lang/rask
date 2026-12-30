// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Display implementations for MIR types.

use crate::*;
use crate::operand::{BinOp, UnaryOp, MirConst};
use crate::stmt::{MirStmtKind, MirTerminatorKind};
use std::fmt;

impl fmt::Display for MirType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirType::Void => write!(f, "void"),
            MirType::Container(crate::ContainerKind::Vec) => write!(f, "vec"),
            MirType::Container(crate::ContainerKind::Map) => write!(f, "map"),
            MirType::Container(crate::ContainerKind::Rack(_)) => write!(f, "rack"),
            MirType::Container(crate::ContainerKind::Handle(release)) => write!(f, "handle<{release}>"),
            MirType::Bool => write!(f, "bool"),
            MirType::I8 => write!(f, "i8"),
            MirType::I16 => write!(f, "i16"),
            MirType::I32 => write!(f, "i32"),
            MirType::I64 => write!(f, "i64"),
            MirType::I128 => write!(f, "i128"),
            MirType::U8 => write!(f, "u8"),
            MirType::U16 => write!(f, "u16"),
            MirType::U32 => write!(f, "u32"),
            MirType::U64 => write!(f, "u64"),
            MirType::U128 => write!(f, "u128"),
            MirType::F32 => write!(f, "f32"),
            MirType::F64 => write!(f, "f64"),
            MirType::Char => write!(f, "char"),
            MirType::Ptr => write!(f, "ptr"),
            MirType::Heap(payload) => write!(f, "heap<{}>", payload),
            MirType::Buffer => write!(f, "buffer"),
            MirType::Struct(id) => write!(f, "struct#{}", id.id),
            MirType::Enum(id) => write!(f, "enum#{}", id.id),
            MirType::Array { elem, len } => write!(f, "[{}; {}]", elem, len),
            MirType::FuncPtr(id) => write!(f, "fn#{}", id.0),
            MirType::Link(sid) => write!(f, "link<#{}>", sid.id),
            MirType::RawPtr => write!(f, "rawptr"),
            MirType::Tuple(fields) => {
                write!(f, "(")?;
                for (i, field) in fields.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "{}", field)?;
                }
                write!(f, ")")
            }
            MirType::Option(inner) => write!(f, "{}?", inner),
            MirType::Result { ok, err } => write!(f, "{} or {}", ok, err),
            MirType::Union(variants) => {
                for (i, v) in variants.iter().enumerate() {
                    if i > 0 { write!(f, " | ")?; }
                    write!(f, "{}", v)?;
                }
                Ok(())
            }
            MirType::SimdVector { elem, lanes } => write!(f, "{}x{}", elem, lanes),
            MirType::InterfaceObject { interface_name } => write!(f, "any {}", interface_name),
        }
    }
}

impl fmt::Display for MirOperand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirOperand::Local(id) => write!(f, "_{}", id.0),
            MirOperand::Constant(c) => write!(f, "{}", c),
        }
    }
}

impl fmt::Display for MirConst {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirConst::Int(v) => write!(f, "{}", v),
            MirConst::Float(v) => write!(f, "{}", v),
            MirConst::Bool(v) => write!(f, "{}", v),
            MirConst::Int128(n) => write!(f, "{}", n),
            MirConst::Char(c) => write!(f, "'{}'", c),
            MirConst::String(s) => write!(f, "\"{}\"", s),
            MirConst::Bytes(b) => write!(f, "{}", rask_ast::token::bytes_literal(b)),
            MirConst::Elem(t) => write!(f, "elem<{}>", t),
            MirConst::CaptureSlot(t) => write!(f, "slot<{}>", t),
        }
    }
}

impl fmt::Display for BinOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sym = match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Mod => "%",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Gt => ">",
            BinOp::Le => "<=",
            BinOp::Ge => ">=",
            BinOp::And => "&&",
            BinOp::Or => "||",
            BinOp::BitAnd => "&",
            BinOp::BitOr => "|",
            BinOp::BitXor => "^",
            BinOp::Shl => "<<",
            BinOp::Shr => ">>",
            BinOp::WrappingAdd => "wrapping_add",
            BinOp::WrappingSub => "wrapping_sub",
            BinOp::WrappingMul => "wrapping_mul",
            BinOp::WrappingShl => "wrapping_shl",
            BinOp::WrappingShr => "wrapping_shr",
            BinOp::SaturatingAdd => "saturating_add",
            BinOp::SaturatingSub => "saturating_sub",
            BinOp::SaturatingMul => "saturating_mul",
            BinOp::OverflowAdd => "overflow_add?",
            BinOp::OverflowSub => "overflow_sub?",
            BinOp::OverflowMul => "overflow_mul?",
            BinOp::OverflowDiv => "overflow_div?",
            BinOp::RotateLeft => "rotl",
            BinOp::RotateRight => "rotr",
        };
        write!(f, "{}", sym)
    }
}

impl fmt::Display for UnaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sym = match self {
            UnaryOp::Neg => "-",
            UnaryOp::Not => "!",
            UnaryOp::BitNot => "~",
            UnaryOp::CountOnes => "popcnt ",
            UnaryOp::LeadingZeros => "clz ",
            UnaryOp::TrailingZeros => "ctz ",
            UnaryOp::ReverseBits => "bitrev ",
            UnaryOp::SwapBytes => "bswap ",
        };
        write!(f, "{}", sym)
    }
}

impl fmt::Display for MirRValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirRValue::Use(op) => write!(f, "{}", op),
            MirRValue::Ref(id) => write!(f, "&_{}", id.0),
            MirRValue::FuncAddr(name) => write!(f, "&fn {}", name),
            MirRValue::WrapSome(op) => write!(f, "Some({})", op),
            MirRValue::Deref(op) => write!(f, "*{}", op),
            MirRValue::BinaryOp { op, left, right } => {
                write!(f, "{} {} {}", left, op, right)
            }
            MirRValue::UnaryOp { op, operand } => {
                write!(f, "{}{}", op, operand)
            }
            MirRValue::Cast { value, target_ty } => {
                write!(f, "{} as {}", value, target_ty)
            }
            MirRValue::Bitcast { value, target_ty, .. } => {
                write!(f, "bitcast({}) to {}", value, target_ty)
            }
            MirRValue::Convert { value, target_ty, kind, .. } => {
                write!(f, "{} {} {}", value, kind.surface(), target_ty)
            }
            MirRValue::Field { base, field_index, .. } => {
                write!(f, "{}.{}", base, field_index)
            }
            MirRValue::EnumTag { value } => {
                write!(f, "tag({})", value)
            }
            MirRValue::ArrayIndex { base, index, elem_size, .. } => {
                write!(f, "{}[{} * {}]", base, index, elem_size)
            }
        }
    }
}

impl fmt::Display for MirStmt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            MirStmtKind::Assign { dst, rvalue } => {
                write!(f, "_{} = {}", dst.0, rvalue)
            }
            MirStmtKind::Store { addr, offset, value, store_size, .. } => {
                write!(f, "*(_{}+{}) = {}", addr.0, offset, value)?;
                // The width is half the meaning of a store — a copy that moves
                // 8 bytes into a 16-byte option looks identical to a correct one
                // without it.
                write!(f, "  [{}B]", store_size)
            }
            MirStmtKind::Call { dst, func, args } => {
                if let Some(d) = dst {
                    write!(f, "_{} = ", d.0)?;
                }
                write!(f, "{}(", func.callee)?;
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "{}", arg)?;
                }
                write!(f, ")")
            }
            MirStmtKind::ResourceRegister { dst, type_name, slot } => {
                match slot {
                    Some(l) => write!(f, "_{} = resource_register({} in _{})",
                                      dst.0, type_name, l.0),
                    None => write!(f, "_{} = resource_register({})",
                                   dst.0, type_name),
                }
            }
            MirStmtKind::ResourceConsume { resource_id } => {
                write!(f, "resource_consume(_{})", resource_id.0)
            }
            MirStmtKind::EnsurePush { cleanup_block } => {
                write!(f, "ensure_push(bb{})", cleanup_block.0)
            }
            MirStmtKind::EnsurePop => write!(f, "ensure_pop"),
            MirStmtKind::ClosureCreate { dst, func: body, captures, heap, task_bound, clone: _ } => {
                let alloc = match (*heap, *task_bound) {
                    (true, true) => "heap, task-bound",
                    (true, false) => "heap",
                    (false, _) => "stack",
                };
                write!(f, "_{} = closure[{}]({}, [", dst.0, alloc, body)?;
                for (i, cap) in captures.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "_{}@{}", cap.local_id.0, cap.offset)?;
                    let flags: Vec<&str> = [(cap.by_ref, "ref"), (cap.copy, "copy"), (cap.lent, "lent"), (cap.owns.is_some(), "owns")]
                        .into_iter()
                        .filter_map(|(on, name)| on.then_some(name))
                        .collect();
                    if !flags.is_empty() {
                        write!(f, " {}", flags.join(" "))?;
                    }
                }
                write!(f, "])")
            }
            MirStmtKind::ClosureCall { dst, closure, args, .. } => {
                if let Some(d) = dst {
                    write!(f, "_{} = ", d.0)?;
                }
                write!(f, "closure_call(_{}", closure.0)?;
                for arg in args {
                    write!(f, ", {}", arg)?;
                }
                write!(f, ")")
            }
            MirStmtKind::BindPlace { dst, addr } => write!(f, "_{} = place *_{}", dst.0, addr.0),
            MirStmtKind::LoadCapture { dst, env_ptr, offset, access } => {
                let how = match access {
                    crate::CaptureAccess::Value => "",
                    crate::CaptureAccess::Taken => "taken ",
                    crate::CaptureAccess::Borrowed => "_ref",
                    crate::CaptureAccess::Owned => "_own",
                    crate::CaptureAccess::Out => "_out",
                };
                write!(f, "_{} = load_capture{}(_{}+{})", dst.0, how, env_ptr.0, offset)
            }
            MirStmtKind::EnsureHookRegister { thunk, captures } => {
                write!(f, "ensure_hook_register({}, [{}])", thunk,
                    captures.iter().map(|c| format!("_{}", c.local_id.0)).collect::<Vec<_>>().join(", "))
            }
            MirStmtKind::EnsureHookPop { .. } => write!(f, "ensure_hook_pop()"),
            MirStmtKind::UnwindArm { slot, value, .. } => write!(f, "unwind_arm({}, _{})", slot, value.0),
            MirStmtKind::UnwindDisarm { slot } => write!(f, "unwind_disarm({})", slot),
            MirStmtKind::ClosureDrop { closure, made } => match made {
                Some(m) if m != closure => write!(f, "closure_drop(_{}) made _{}", closure.0, m.0),
                _ => write!(f, "closure_drop(_{})", closure.0),
            },
            MirStmtKind::ArrayStore { base, index, elem_size, value, .. } => {
                write!(f, "*(_{}+{}*{}) = {}", base.0, index, elem_size, value)
            }
            MirStmtKind::GlobalRef { dst, name } => {
                write!(f, "_{} = global_ref(\"{}\")", dst.0, name)
            }
            MirStmtKind::InterfaceBox { dst, value, concrete_type, interface_name, owns_value, .. } => {
                let how = if *owns_value { "interface_box" } else { "interface_box_lending" };
                write!(f, "_{} = {}({}, {} as any {})", dst.0, how, value, concrete_type, interface_name)
            }
            MirStmtKind::InterfaceCall { dst, interface_object, method_name, vtable_offset, args, takes_receiver, .. } => {
                if let Some(d) = dst {
                    write!(f, "_{} = ", d.0)?;
                }
                write!(f, "interface_call{}(_{}.{}@{}", if *takes_receiver { "_taking" } else { "" }, interface_object.0, method_name, vtable_offset)?;
                for arg in args {
                    write!(f, ", {}", arg)?;
                }
                write!(f, ")")
            }
            MirStmtKind::InterfaceDrop { interface_object, release: crate::BoxRelease::Borrows } => {
                write!(f, "interface_drop(_{})", interface_object.0)
            }
            MirStmtKind::InterfaceDrop { interface_object, release: crate::BoxRelease::Owns } => {
                write!(f, "interface_drop_owned(_{})", interface_object.0)
            }
            MirStmtKind::InterfaceDrop { interface_object, release: crate::BoxRelease::Taken } => {
                write!(f, "interface_drop_taken(_{})", interface_object.0)
            }
            MirStmtKind::InterfaceLend { dst, addr, concrete_type, interface_name, .. } => {
                write!(f, "_{} = interface_lend({}, {} as any {})", dst.0, addr, concrete_type, interface_name)
            }
            MirStmtKind::Phi { dst, args } => {
                write!(f, "_{} = phi [", dst.0)?;
                for (i, (block, op)) in args.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "{} from bb{}", op, block.0)?;
                }
                write!(f, "]")
            }
            MirStmtKind::RcInc { local } => {
                write!(f, "rc_inc(_{})", local.0)
            }
            MirStmtKind::RcDec { local } => {
                write!(f, "rc_dec(_{})", local.0)
            }
            MirStmtKind::Drop { local } => {
                write!(f, "drop(_{})", local.0)
            }
            MirStmtKind::ScopeEnd { locals } => {
                let names: Vec<String> = locals.iter().map(|l| format!("_{}", l.0)).collect();
                write!(f, "scope_end({})", names.join(", "))
            }
            MirStmtKind::RcIncContents { local, .. } => {
                write!(f, "rc_inc_contents(_{})", local.0)
            }
            MirStmtKind::ReleaseSlot { addr, offset, ty } => {
                write!(f, "release_slot(_{}+{}: {})", addr.0, offset, ty)
            }
            MirStmtKind::ZeroAggregate { local } => write!(f, "zero_aggregate(_{})", local.0),
            MirStmtKind::LaneOp { dst, op, left, right, elem, lanes } => {
                write!(f, "_{} = lanes<{:?} x {}>({:?}, {}", dst.0, elem, lanes, op, left)?;
                match right {
                    Some(crate::LaneRight::Vector(r)) => write!(f, ", {})", r),
                    Some(crate::LaneRight::Scalar(r)) => write!(f, ", splat {})", r),
                    None => write!(f, ")"),
                }
            }
            MirStmtKind::MovedOut { local } => write!(f, "moved_out(_{})", local.0),
            MirStmtKind::Guarded { flag, body } => {
                write!(f, "if _{} {{ ", flag.0)?;
                for s in body {
                    write!(f, "{}; ", s)?;
                }
                write!(f, "}}")
            }
        }
    }
}

impl fmt::Display for MirTerminator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            MirTerminatorKind::Return { value: Some(v) } => write!(f, "return {}", v),
            MirTerminatorKind::Return { value: None } => write!(f, "return"),
            MirTerminatorKind::Goto { target } => write!(f, "goto bb{}", target.0),
            MirTerminatorKind::Branch { cond, then_block, else_block } => {
                write!(f, "if {} then bb{} else bb{}", cond, then_block.0, else_block.0)
            }
            MirTerminatorKind::Switch { value, cases, default } => {
                write!(f, "switch {} [", value)?;
                for (i, (val, block)) in cases.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "{}: bb{}", val, block.0)?;
                }
                write!(f, ", default: bb{}]", default.0)
            }
            MirTerminatorKind::Unreachable => write!(f, "unreachable"),
            MirTerminatorKind::CleanupReturn { value, cleanup_chain } => {
                if let Some(v) = value {
                    write!(f, "cleanup_return {} [", v)?;
                } else {
                    write!(f, "cleanup_return [",)?;
                }
                for (i, b) in cleanup_chain.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "bb{}", b.0)?;
                }
                write!(f, "]")
            }
        }
    }
}

impl fmt::Display for MirFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Signature
        // The id is what calls in other functions print.
        write!(f, "func {} {}(", self.id, self.name)?;
        for (i, p) in self.params.iter().enumerate() {
            if i > 0 { write!(f, ", ")?; }
            if let Some(name) = &p.name {
                write!(f, "{}: {}", name, p.ty)?;
            } else {
                write!(f, "_{}: {}", p.id.0, p.ty)?;
            }
        }
        writeln!(f, ") -> {} {{", self.ret_ty)?;

        // Locals (non-param).
        for local in &self.locals {
            if !local.is_param {
                if let Some(name) = &local.name {
                    writeln!(f, "  let {}: {}  // _{}", name, local.ty, local.id.0)?;
                } else {
                    writeln!(f, "  let _{}: {}", local.id.0, local.ty)?;
                }
            }
        }
        if self.locals.iter().any(|l| !l.is_param) {
            writeln!(f)?;
        }

        // Blocks
        for block in &self.blocks {
            writeln!(f, "  bb{}:", block.id.0)?;
            for stmt in &block.statements {
                writeln!(f, "    {}", stmt)?;
            }
            writeln!(f, "    {}", block.terminator)?;
        }
        write!(f, "}}")
    }
}
