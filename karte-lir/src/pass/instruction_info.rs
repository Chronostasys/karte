//! 单一权威 LIR 指令语义元数据表
//!
//! 所有 LIR 分析与优化 Pass（DefUse、Liveness、ConstantFolding、DeadCodeElimination、
//! CopyPropagation、MemoryOptimization、BlockLayout、Verifier 等）均共享此模块，
//! 彻底消除各 Pass 之间分散、漂移、遗漏指令的 `match` 表。
//!
//! **约束**：本模块所有核心分类函数均采用**穷尽匹配**（禁止 `_ =>` 通配分支），
//! 保证未来新增任何 `Instruction` 变体时，编译器在编译期强制更新所有元数据。

use crate::{Instruction, LabelId, Operand, Register};

/// 将单个 `Operand` 中被引用的寄存器追加到 `out`（零额外分配，供内部使用）
pub fn push_operand_registers(op: &Operand, out: &mut Vec<Register>) {
    match op {
        Operand::Register { id } => out.push(*id),
        Operand::Memory { base, .. } => out.push(*base),
        Operand::StructField { struct_addr, .. } => out.push(*struct_addr),
        Operand::Immediate { .. } | Operand::Label { .. } | Operand::MemoryRef { .. } => {}
    }
}

/// 返回单个 `Operand` 中被引用的所有寄存器（含内存与结构体基址）
pub fn operand_registers(op: &Operand) -> Vec<Register> {
    let mut out = Vec::new();
    push_operand_registers(op, &mut out);
    out
}

/// 获取指令定义（写入）的所有寄存器（穷尽匹配，包含 `LoadPair` 的 `dst1` 和 `dst2`）
pub fn defined_registers(instr: &Instruction) -> Vec<Register> {
    match instr {
        Instruction::Move { dst, .. }
        | Instruction::Add { dst, .. }
        | Instruction::Sub { dst, .. }
        | Instruction::Mul { dst, .. }
        | Instruction::Div { dst, .. }
        | Instruction::Mod { dst, .. }
        | Instruction::BitAnd { dst, .. }
        | Instruction::BitOr { dst, .. }
        | Instruction::BitXor { dst, .. }
        | Instruction::ShiftLeft { dst, .. }
        | Instruction::ShiftRight { dst, .. }
        | Instruction::BitNot { dst, .. }
        | Instruction::IntCast { dst, .. }
        | Instruction::CompareSet { dst, .. }
        | Instruction::StructAlloc { dst, .. }
        | Instruction::StructFieldLoad { dst, .. }
        | Instruction::StructFieldAddr { dst, .. }
        | Instruction::Alloc { dst, .. }
        | Instruction::StringConcat { dst, .. }
        | Instruction::StringEqual { dst, .. }
        | Instruction::StringCompare { dst, .. }
        | Instruction::StringCharAt { dst, .. }
        | Instruction::StringSubstring { dst, .. }
        | Instruction::StringContains { dst, .. }
        | Instruction::SplitCount { dst, .. }
        | Instruction::Trim { dst, .. }
        | Instruction::CharToString { dst, .. }
        | Instruction::GcAlloc { dst, .. }
        | Instruction::Syscall6 { dst, .. }
        | Instruction::MemLoad64 { dst, .. }
        | Instruction::ToString { dst, .. }
        | Instruction::Load64 { dst, .. }
        | Instruction::Load32 { dst, .. }
        | Instruction::Load8 { dst, .. }
        | Instruction::LoadGlobal { dst, .. }
        | Instruction::Phi { dst, .. }
        | Instruction::FloatAdd { dst, .. }
        | Instruction::FloatSub { dst, .. }
        | Instruction::FloatMul { dst, .. }
        | Instruction::FloatDiv { dst, .. }
        | Instruction::FloatNeg { dst, .. }
        | Instruction::FloatSqrt { dst, .. }
        | Instruction::FloatCompareSet { dst, .. }
        | Instruction::IntToFloat { dst, .. }
        | Instruction::FloatToInt { dst, .. }
        | Instruction::FloatCast { dst, .. }
        | Instruction::FiberCreate { dst, .. }
        | Instruction::FiberEnter { dst, .. }
        | Instruction::FiberSuspend { dst, .. }
        | Instruction::FiberResume { dst, .. }
        | Instruction::FiberResult { dst, .. }
        | Instruction::FiberSuspendTag { dst, .. }
        | Instruction::FiberSuspendPayload { dst, .. } => vec![*dst],

        Instruction::LoadPair { dst1, dst2, .. } => vec![*dst1, *dst2],

        Instruction::Call { result, .. }
        | Instruction::CallIndirect { result, .. }
        | Instruction::EffectPerform { result, .. }
        | Instruction::ExternCall { result, .. } => result.map(|r| vec![r]).unwrap_or_default(),

        // 不定义寄存器的指令（注：MemCopy.dst 是写入内存的目标地址指针，属于读取该寄存器而非重定义它）
        Instruction::Compare { .. }
        | Instruction::Jump { .. }
        | Instruction::JumpEqual { .. }
        | Instruction::JumpNotEqual { .. }
        | Instruction::JumpGreater { .. }
        | Instruction::JumpGreaterEqual { .. }
        | Instruction::JumpLess { .. }
        | Instruction::JumpLessEqual { .. }
        | Instruction::FloatBranch { .. }
        | Instruction::JumpIndirect { .. }
        | Instruction::JumpRegister { .. }
        | Instruction::Return { .. }
        | Instruction::Label { .. }
        | Instruction::Nop { .. }
        | Instruction::EffectPushHandler { .. }
        | Instruction::EffectPopHandler { .. }
        | Instruction::EffectResume { .. }
        | Instruction::StructFieldStore { .. }
        | Instruction::MemCopy { .. }
        | Instruction::Free { .. }
        | Instruction::Retain { .. }
        | Instruction::Release { .. }
        | Instruction::Safepoint { .. }
        | Instruction::MemStore64 { .. }
        | Instruction::PrintString { .. }
        | Instruction::PrintNumber { .. }
        | Instruction::PrintBool { .. }
        | Instruction::Panic { .. }
        | Instruction::Store64 { .. }
        | Instruction::Store32 { .. }
        | Instruction::Store8 { .. }
        | Instruction::StorePair { .. }
        | Instruction::GcRegOp { .. }
        | Instruction::FiberAbort { .. }
        | Instruction::FiberDestroy { .. } => Vec::new(),
    }
}

/// 获取指令使用（读取）的所有寄存器（穷尽匹配）
pub fn used_registers(instr: &Instruction) -> Vec<Register> {
    let mut used = Vec::new();
    match instr {
        Instruction::Move { src, .. }
        | Instruction::BitNot { src, .. }
        | Instruction::IntCast { src, .. }
        | Instruction::FloatNeg { src, .. }
        | Instruction::FloatSqrt { src, .. }
        | Instruction::IntToFloat { src, .. }
        | Instruction::FloatToInt { src, .. }
        | Instruction::FloatCast { src, .. } => {
            push_operand_registers(src, &mut used);
        }

        Instruction::Add { src1, src2, .. }
        | Instruction::Sub { src1, src2, .. }
        | Instruction::Mul { src1, src2, .. }
        | Instruction::Div { src1, src2, .. }
        | Instruction::Mod { src1, src2, .. }
        | Instruction::BitAnd { src1, src2, .. }
        | Instruction::BitOr { src1, src2, .. }
        | Instruction::BitXor { src1, src2, .. }
        | Instruction::ShiftLeft { src1, src2, .. }
        | Instruction::ShiftRight { src1, src2, .. }
        | Instruction::Compare { src1, src2, .. }
        | Instruction::CompareSet { src1, src2, .. }
        | Instruction::FloatAdd { src1, src2, .. }
        | Instruction::FloatSub { src1, src2, .. }
        | Instruction::FloatMul { src1, src2, .. }
        | Instruction::FloatDiv { src1, src2, .. }
        | Instruction::FloatCompareSet { src1, src2, .. }
        | Instruction::FloatBranch { src1, src2, .. } => {
            push_operand_registers(src1, &mut used);
            push_operand_registers(src2, &mut used);
        }

        Instruction::Load64 { addr, .. }
        | Instruction::Load32 { addr, .. }
        | Instruction::Load8 { addr, .. }
        | Instruction::LoadPair { addr, .. }
        | Instruction::MemLoad64 { addr, .. }
        | Instruction::Free { addr, .. } => {
            used.push(*addr);
        }

        Instruction::Store64 { addr, src, .. }
        | Instruction::Store32 { addr, src, .. }
        | Instruction::Store8 { addr, src, .. } => {
            used.push(*addr);
            push_operand_registers(src, &mut used);
        }

        Instruction::StorePair {
            addr, src1, src2, ..
        } => {
            used.push(*addr);
            used.push(*src1);
            used.push(*src2);
        }

        Instruction::StructFieldLoad { struct_addr, .. }
        | Instruction::StructFieldAddr { struct_addr, .. } => {
            used.push(*struct_addr);
        }

        Instruction::StructFieldStore {
            struct_addr, src, ..
        } => {
            used.push(*struct_addr);
            push_operand_registers(src, &mut used);
        }

        Instruction::MemCopy { dst, src, .. } => {
            used.push(*dst);
            used.push(*src);
        }

        Instruction::Call {
            args, arg_operands, ..
        } => {
            used.extend_from_slice(args);
            for op in arg_operands {
                push_operand_registers(op, &mut used);
            }
        }

        Instruction::CallIndirect {
            function_register,
            args,
            arg_operands,
            ..
        } => {
            used.push(*function_register);
            used.extend_from_slice(args);
            for op in arg_operands {
                push_operand_registers(op, &mut used);
            }
        }

        Instruction::JumpIndirect {
            function_register, ..
        } => {
            used.push(*function_register);
        }

        Instruction::JumpRegister {
            target_register, ..
        } => {
            used.push(*target_register);
            for p in 0..=4 {
                used.push(Register::Physical(p));
            }
        }

        Instruction::Return { value, .. } => {
            if let Some(reg) = value {
                used.push(*reg);
            }
        }

        Instruction::EffectPushHandler { tag, .. } => {
            push_operand_registers(tag, &mut used);
        }

        Instruction::EffectPerform { tag, payload, .. } => {
            push_operand_registers(tag, &mut used);
            push_operand_registers(payload, &mut used);
        }

        Instruction::EffectResume { value, .. } => {
            push_operand_registers(value, &mut used);
        }

        Instruction::Retain { value, .. }
        | Instruction::Release { value, .. }
        | Instruction::CharToString { value, .. }
        | Instruction::ToString { value, .. }
        | Instruction::PrintNumber { value, .. }
        | Instruction::PrintBool { value, .. } => {
            used.push(*value);
        }

        Instruction::PrintString { ptr, .. } => {
            used.push(*ptr);
        }

        Instruction::StringConcat { left, right, .. }
        | Instruction::StringEqual { left, right, .. }
        | Instruction::StringCompare { left, right, .. } => {
            used.push(*left);
            used.push(*right);
        }

        Instruction::StringCharAt { str_ptr, index, .. } => {
            used.push(*str_ptr);
            used.push(*index);
        }

        Instruction::StringSubstring {
            str_ptr,
            start,
            length,
            ..
        } => {
            used.push(*str_ptr);
            used.push(*start);
            used.push(*length);
        }

        Instruction::StringContains {
            str_ptr, char_code, ..
        } => {
            used.push(*str_ptr);
            used.push(*char_code);
        }

        Instruction::SplitCount {
            str_ptr, separator, ..
        } => {
            used.push(*str_ptr);
            used.push(*separator);
        }

        Instruction::Trim { str_ptr, .. } => {
            used.push(*str_ptr);
        }

        Instruction::GcAlloc { size, .. } => {
            used.push(*size);
        }

        Instruction::Syscall6 {
            sysno,
            a1,
            a2,
            a3,
            a4,
            a5,
            a6,
            ..
        } => {
            used.extend_from_slice(&[*sysno, *a1, *a2, *a3, *a4, *a5, *a6]);
        }

        Instruction::MemStore64 { addr, value, .. } => {
            used.push(*addr);
            used.push(*value);
        }

        Instruction::Phi { incoming, .. } => {
            for (_, op) in incoming {
                push_operand_registers(op, &mut used);
            }
        }

        Instruction::FiberCreate { entry_fn, arg, .. } => {
            used.push(*entry_fn);
            used.push(*arg);
        }

        Instruction::ExternCall { args, .. } => {
            used.extend(args.iter().copied());
        }

        Instruction::FiberEnter { handle, .. }
        | Instruction::FiberAbort { handle, .. }
        | Instruction::FiberDestroy { handle, .. }
        | Instruction::FiberResult { handle, .. }
        | Instruction::FiberSuspendTag { handle, .. }
        | Instruction::FiberSuspendPayload { handle, .. } => {
            used.push(*handle);
        }

        Instruction::FiberSuspend { tag, payload, .. } => {
            used.push(*tag);
            used.push(*payload);
        }

        Instruction::FiberResume { handle, value, .. } => {
            used.push(*handle);
            used.push(*value);
        }

        Instruction::Jump { .. }
        | Instruction::JumpEqual { .. }
        | Instruction::JumpNotEqual { .. }
        | Instruction::JumpGreater { .. }
        | Instruction::JumpGreaterEqual { .. }
        | Instruction::JumpLess { .. }
        | Instruction::JumpLessEqual { .. }
        | Instruction::Label { .. }
        | Instruction::Nop { .. }
        | Instruction::EffectPopHandler { .. }
        | Instruction::StructAlloc { .. }
        | Instruction::Alloc { .. }
        | Instruction::Safepoint { .. }
        | Instruction::Panic { .. }
        | Instruction::LoadGlobal { .. }
        | Instruction::GcRegOp { .. } => {}
    }
    used
}

/// 指令是否具有不可消除的副作用（控制流、内存写、陷阱如 Div/Mod、运行时调用、标志位等）
pub fn has_side_effects(instr: &Instruction) -> bool {
    match instr {
        Instruction::Store64 { .. }
        | Instruction::Store32 { .. }
        | Instruction::Store8 { .. }
        | Instruction::StorePair { .. }
        | Instruction::Alloc { .. }
        | Instruction::StructAlloc { .. }
        | Instruction::StructFieldStore { .. }
        | Instruction::MemCopy { .. }
        | Instruction::Free { .. }
        | Instruction::Retain { .. }
        | Instruction::Release { .. }
        | Instruction::Call { .. }
        | Instruction::CallIndirect { .. }
        | Instruction::Return { .. }
        | Instruction::Jump { .. }
        | Instruction::JumpEqual { .. }
        | Instruction::JumpNotEqual { .. }
        | Instruction::JumpLess { .. }
        | Instruction::JumpLessEqual { .. }
        | Instruction::JumpGreater { .. }
        | Instruction::JumpGreaterEqual { .. }
        | Instruction::FloatBranch { .. }
        | Instruction::JumpIndirect { .. }
        | Instruction::JumpRegister { .. }
        | Instruction::Compare { .. }
        | Instruction::CompareSet { .. }
        | Instruction::Label { .. }
        | Instruction::EffectPushHandler { .. }
        | Instruction::EffectPopHandler { .. }
        | Instruction::EffectPerform { .. }
        | Instruction::EffectResume { .. }
        | Instruction::GcRegOp { .. }
        | Instruction::Safepoint { .. }
        // 整数除法/取余在除数为 0（或 i64::MIN / -1）时触发硬件陷阱
        | Instruction::Div { .. }
        | Instruction::Mod { .. }
        | Instruction::StringConcat { .. }
        | Instruction::StringEqual { .. }
        | Instruction::StringCompare { .. }
        | Instruction::StringCharAt { .. }
        | Instruction::StringSubstring { .. }
        | Instruction::StringContains { .. }
        | Instruction::SplitCount { .. }
        | Instruction::Trim { .. }
        | Instruction::CharToString { .. }
        | Instruction::GcAlloc { .. }
        | Instruction::Syscall6 { .. }
        | Instruction::MemLoad64 { .. }
        | Instruction::MemStore64 { .. }
        | Instruction::ToString { .. }
        | Instruction::PrintString { .. }
        | Instruction::PrintNumber { .. }
        | Instruction::PrintBool { .. }
        | Instruction::Panic { .. }
        | Instruction::FiberCreate { .. }
        | Instruction::ExternCall { .. }
        | Instruction::FiberEnter { .. }
        | Instruction::FiberSuspend { .. }
        | Instruction::FiberResume { .. }
        | Instruction::FiberAbort { .. }
        | Instruction::FiberDestroy { .. }
        | Instruction::FiberResult { .. }
        | Instruction::FiberSuspendTag { .. }
        | Instruction::FiberSuspendPayload { .. } => true,

        Instruction::Move { .. }
        | Instruction::Add { .. }
        | Instruction::Sub { .. }
        | Instruction::Mul { .. }
        | Instruction::BitAnd { .. }
        | Instruction::BitOr { .. }
        | Instruction::BitXor { .. }
        | Instruction::ShiftLeft { .. }
        | Instruction::ShiftRight { .. }
        | Instruction::BitNot { .. }
        | Instruction::IntCast { .. }
        | Instruction::FloatAdd { .. }
        | Instruction::FloatSub { .. }
        | Instruction::FloatMul { .. }
        | Instruction::FloatDiv { .. }
        | Instruction::FloatNeg { .. }
        | Instruction::FloatSqrt { .. }
        | Instruction::FloatCompareSet { .. }
        | Instruction::IntToFloat { .. }
        | Instruction::FloatToInt { .. }
        | Instruction::FloatCast { .. }
        | Instruction::Load64 { .. }
        | Instruction::Load32 { .. }
        | Instruction::Load8 { .. }
        | Instruction::LoadGlobal { .. }
        | Instruction::LoadPair { .. }
        | Instruction::StructFieldLoad { .. }
        | Instruction::StructFieldAddr { .. }
        | Instruction::Nop { .. }
        | Instruction::Phi { .. } => false,
    }
}

/// 指令是否读取内存
pub fn reads_memory(instr: &Instruction) -> bool {
    match instr {
        Instruction::Load64 { .. }
        | Instruction::Load32 { .. }
        | Instruction::Load8 { .. }
        | Instruction::LoadPair { .. }
        | Instruction::LoadGlobal { .. }
        | Instruction::StructFieldLoad { .. }
        | Instruction::MemCopy { .. }
        | Instruction::MemLoad64 { .. }
        | Instruction::Call { .. }
        | Instruction::CallIndirect { .. }
        | Instruction::Syscall6 { .. }
        | Instruction::EffectPushHandler { .. }
        | Instruction::EffectPopHandler { .. }
        | Instruction::EffectPerform { .. }
        | Instruction::EffectResume { .. }
        | Instruction::StringConcat { .. }
        | Instruction::StringEqual { .. }
        | Instruction::StringCompare { .. }
        | Instruction::StringCharAt { .. }
        | Instruction::StringSubstring { .. }
        | Instruction::StringContains { .. }
        | Instruction::SplitCount { .. }
        | Instruction::Trim { .. }
        | Instruction::PrintString { .. }
        | Instruction::GcRegOp { .. }
        | Instruction::Safepoint { .. }
        | Instruction::FiberCreate { .. }
        | Instruction::ExternCall { .. }
        | Instruction::FiberEnter { .. }
        | Instruction::FiberSuspend { .. }
        | Instruction::FiberResume { .. }
        | Instruction::FiberAbort { .. }
        | Instruction::FiberDestroy { .. }
        | Instruction::FiberResult { .. }
        | Instruction::FiberSuspendTag { .. }
        | Instruction::FiberSuspendPayload { .. } => true,

        Instruction::Move { .. }
        | Instruction::Add { .. }
        | Instruction::Sub { .. }
        | Instruction::Mul { .. }
        | Instruction::Div { .. }
        | Instruction::Mod { .. }
        | Instruction::BitAnd { .. }
        | Instruction::BitOr { .. }
        | Instruction::BitXor { .. }
        | Instruction::ShiftLeft { .. }
        | Instruction::ShiftRight { .. }
        | Instruction::BitNot { .. }
        | Instruction::IntCast { .. }
        | Instruction::Compare { .. }
        | Instruction::CompareSet { .. }
        | Instruction::Jump { .. }
        | Instruction::JumpEqual { .. }
        | Instruction::JumpNotEqual { .. }
        | Instruction::JumpGreater { .. }
        | Instruction::JumpGreaterEqual { .. }
        | Instruction::JumpLess { .. }
        | Instruction::JumpLessEqual { .. }
        | Instruction::FloatBranch { .. }
        | Instruction::JumpIndirect { .. }
        | Instruction::JumpRegister { .. }
        | Instruction::Return { .. }
        | Instruction::Label { .. }
        | Instruction::Nop { .. }
        | Instruction::StructAlloc { .. }
        | Instruction::StructFieldStore { .. }
        | Instruction::StructFieldAddr { .. }
        | Instruction::Alloc { .. }
        | Instruction::Free { .. }
        | Instruction::Retain { .. }
        | Instruction::Release { .. }
        | Instruction::CharToString { .. }
        | Instruction::GcAlloc { .. }
        | Instruction::MemStore64 { .. }
        | Instruction::ToString { .. }
        | Instruction::PrintNumber { .. }
        | Instruction::PrintBool { .. }
        | Instruction::Panic { .. }
        | Instruction::Store64 { .. }
        | Instruction::Store32 { .. }
        | Instruction::Store8 { .. }
        | Instruction::StorePair { .. }
        | Instruction::Phi { .. }
        | Instruction::FloatAdd { .. }
        | Instruction::FloatSub { .. }
        | Instruction::FloatMul { .. }
        | Instruction::FloatDiv { .. }
        | Instruction::FloatNeg { .. }
        | Instruction::FloatSqrt { .. }
        | Instruction::FloatCompareSet { .. }
        | Instruction::IntToFloat { .. }
        | Instruction::FloatToInt { .. }
        | Instruction::FloatCast { .. } => false,
    }
}

/// 指令是否写入内存
pub fn writes_memory(instr: &Instruction) -> bool {
    match instr {
        Instruction::Store64 { .. }
        | Instruction::Store32 { .. }
        | Instruction::Store8 { .. }
        | Instruction::StorePair { .. }
        | Instruction::StructFieldStore { .. }
        | Instruction::MemCopy { .. }
        | Instruction::MemStore64 { .. }
        | Instruction::Alloc { .. }
        | Instruction::StructAlloc { .. }
        | Instruction::Free { .. }
        | Instruction::Retain { .. }
        | Instruction::Release { .. }
        | Instruction::GcAlloc { .. }
        | Instruction::Call { .. }
        | Instruction::CallIndirect { .. }
        | Instruction::Syscall6 { .. }
        | Instruction::EffectPushHandler { .. }
        | Instruction::EffectPopHandler { .. }
        | Instruction::EffectPerform { .. }
        | Instruction::EffectResume { .. }
        | Instruction::GcRegOp { .. }
        | Instruction::Safepoint { .. }
        | Instruction::StringConcat { .. }
        | Instruction::StringCharAt { .. }
        | Instruction::StringSubstring { .. }
        | Instruction::Trim { .. }
        | Instruction::CharToString { .. }
        | Instruction::ToString { .. }
        | Instruction::FiberCreate { .. }
        | Instruction::FiberEnter { .. }
        | Instruction::FiberSuspend { .. }
        | Instruction::FiberResume { .. }
        | Instruction::FiberAbort { .. }
        | Instruction::FiberDestroy { .. } => true,

        Instruction::ExternCall { name, .. } => name != "karte_rt_evidence_lookup",

        Instruction::Move { .. }
        | Instruction::Add { .. }
        | Instruction::Sub { .. }
        | Instruction::Mul { .. }
        | Instruction::Div { .. }
        | Instruction::Mod { .. }
        | Instruction::BitAnd { .. }
        | Instruction::BitOr { .. }
        | Instruction::BitXor { .. }
        | Instruction::ShiftLeft { .. }
        | Instruction::ShiftRight { .. }
        | Instruction::BitNot { .. }
        | Instruction::IntCast { .. }
        | Instruction::Compare { .. }
        | Instruction::CompareSet { .. }
        | Instruction::Jump { .. }
        | Instruction::JumpEqual { .. }
        | Instruction::JumpNotEqual { .. }
        | Instruction::JumpGreater { .. }
        | Instruction::JumpGreaterEqual { .. }
        | Instruction::JumpLess { .. }
        | Instruction::JumpLessEqual { .. }
        | Instruction::FloatBranch { .. }
        | Instruction::JumpIndirect { .. }
        | Instruction::JumpRegister { .. }
        | Instruction::Return { .. }
        | Instruction::Label { .. }
        | Instruction::Nop { .. }
        | Instruction::StructFieldLoad { .. }
        | Instruction::StructFieldAddr { .. }
        | Instruction::StringEqual { .. }
        | Instruction::StringCompare { .. }
        | Instruction::StringContains { .. }
        | Instruction::SplitCount { .. }
        | Instruction::MemLoad64 { .. }
        | Instruction::PrintString { .. }
        | Instruction::PrintNumber { .. }
        | Instruction::PrintBool { .. }
        | Instruction::Panic { .. }
        | Instruction::Load64 { .. }
        | Instruction::Load32 { .. }
        | Instruction::Load8 { .. }
        | Instruction::LoadPair { .. }
        | Instruction::LoadGlobal { .. }
        | Instruction::Phi { .. }
        | Instruction::FloatAdd { .. }
        | Instruction::FloatSub { .. }
        | Instruction::FloatMul { .. }
        | Instruction::FloatDiv { .. }
        | Instruction::FloatNeg { .. }
        | Instruction::FloatSqrt { .. }
        | Instruction::FloatCompareSet { .. }
        | Instruction::IntToFloat { .. }
        | Instruction::FloatToInt { .. }
        | Instruction::FloatCast { .. }
        | Instruction::FiberResult { .. }
        | Instruction::FiberSuspendTag { .. }
        | Instruction::FiberSuspendPayload { .. } => false,
    }
}

/// 指令是否可能修改任意内存（需要保守清空内存转发/缓存表；注：`Store64` 由调用方按别名单独处理）
pub fn clobbers_memory(instr: &Instruction) -> bool {
    match instr {
        Instruction::Store64 { .. } => false,
        other => writes_memory(other)
            || matches!(
                other,
                Instruction::PrintString { .. }
                    | Instruction::PrintNumber { .. }
                    | Instruction::PrintBool { .. }
                    | Instruction::Panic { .. }
                    | Instruction::StringEqual { .. }
                    | Instruction::StringCompare { .. }
                    | Instruction::StringContains { .. }
                    | Instruction::SplitCount { .. }
                    | Instruction::FiberResult { .. }
                    | Instruction::FiberSuspendTag { .. }
                    | Instruction::FiberSuspendPayload { .. }
            ),
    }
}

/// 指令是否为控制流边界（需要清空局部基本块内的分析/传播状态）
pub fn is_control_flow_boundary(instr: &Instruction) -> bool {
    match instr {
        Instruction::Label { .. }
        | Instruction::Jump { .. }
        | Instruction::JumpEqual { .. }
        | Instruction::JumpNotEqual { .. }
        | Instruction::JumpGreater { .. }
        | Instruction::JumpGreaterEqual { .. }
        | Instruction::JumpLess { .. }
        | Instruction::JumpLessEqual { .. }
        | Instruction::FloatBranch { .. }
        | Instruction::JumpIndirect { .. }
        | Instruction::JumpRegister { .. }
        | Instruction::Return { .. }
        | Instruction::Panic { .. }
        | Instruction::EffectPushHandler { .. }
        | Instruction::EffectPopHandler { .. }
        | Instruction::EffectPerform { .. }
        | Instruction::EffectResume { .. }
        | Instruction::FiberEnter { .. }
        | Instruction::FiberSuspend { .. }
        | Instruction::FiberResume { .. }
        | Instruction::FiberAbort { .. } => true,

        Instruction::Move { .. }
        | Instruction::Add { .. }
        | Instruction::Sub { .. }
        | Instruction::Mul { .. }
        | Instruction::Div { .. }
        | Instruction::Mod { .. }
        | Instruction::BitAnd { .. }
        | Instruction::BitOr { .. }
        | Instruction::BitXor { .. }
        | Instruction::ShiftLeft { .. }
        | Instruction::ShiftRight { .. }
        | Instruction::BitNot { .. }
        | Instruction::IntCast { .. }
        | Instruction::Compare { .. }
        | Instruction::CompareSet { .. }
        | Instruction::Call { .. }
        | Instruction::CallIndirect { .. }
        | Instruction::Nop { .. }
        | Instruction::StructAlloc { .. }
        | Instruction::StructFieldLoad { .. }
        | Instruction::StructFieldStore { .. }
        | Instruction::StructFieldAddr { .. }
        | Instruction::MemCopy { .. }
        | Instruction::Alloc { .. }
        | Instruction::Free { .. }
        | Instruction::Retain { .. }
        | Instruction::Release { .. }
        | Instruction::Safepoint { .. }
        | Instruction::StringConcat { .. }
        | Instruction::StringEqual { .. }
        | Instruction::StringCompare { .. }
        | Instruction::StringCharAt { .. }
        | Instruction::StringSubstring { .. }
        | Instruction::StringContains { .. }
        | Instruction::SplitCount { .. }
        | Instruction::Trim { .. }
        | Instruction::CharToString { .. }
        | Instruction::GcAlloc { .. }
        | Instruction::Syscall6 { .. }
        | Instruction::MemLoad64 { .. }
        | Instruction::MemStore64 { .. }
        | Instruction::ToString { .. }
        | Instruction::PrintString { .. }
        | Instruction::PrintNumber { .. }
        | Instruction::PrintBool { .. }
        | Instruction::Load64 { .. }
        | Instruction::Store64 { .. }
        | Instruction::Load32 { .. }
        | Instruction::Store32 { .. }
        | Instruction::Load8 { .. }
        | Instruction::Store8 { .. }
        | Instruction::StorePair { .. }
        | Instruction::LoadPair { .. }
        | Instruction::LoadGlobal { .. }
        | Instruction::GcRegOp { .. }
        | Instruction::Phi { .. }
        | Instruction::FloatAdd { .. }
        | Instruction::FloatSub { .. }
        | Instruction::FloatMul { .. }
        | Instruction::FloatDiv { .. }
        | Instruction::FloatNeg { .. }
        | Instruction::FloatSqrt { .. }
        | Instruction::FloatCompareSet { .. }
        | Instruction::IntToFloat { .. }
        | Instruction::FloatToInt { .. }
        | Instruction::FloatCast { .. }
        | Instruction::FiberCreate { .. }
        | Instruction::ExternCall { .. }
        | Instruction::FiberDestroy { .. }
        | Instruction::FiberResult { .. }
        | Instruction::FiberSuspendTag { .. }
        | Instruction::FiberSuspendPayload { .. } => false,
    }
}

/// 指令是否为基本块终结指令
pub fn is_terminator(instr: &Instruction) -> bool {
    matches!(
        instr,
        Instruction::Jump { .. }
            | Instruction::JumpEqual { .. }
            | Instruction::JumpNotEqual { .. }
            | Instruction::JumpGreater { .. }
            | Instruction::JumpGreaterEqual { .. }
            | Instruction::JumpLess { .. }
            | Instruction::JumpLessEqual { .. }
            | Instruction::FloatBranch { .. }
            | Instruction::JumpIndirect { .. }
            | Instruction::JumpRegister { .. }
            | Instruction::Return { .. }
            | Instruction::Panic { .. }
    )
}

/// 指令是否为条件分支
pub fn is_conditional_jump(instr: &Instruction) -> bool {
    matches!(
        instr,
        Instruction::JumpEqual { .. }
            | Instruction::JumpNotEqual { .. }
            | Instruction::JumpGreater { .. }
            | Instruction::JumpGreaterEqual { .. }
            | Instruction::JumpLess { .. }
            | Instruction::JumpLessEqual { .. }
            | Instruction::FloatBranch { .. }
    )
}

/// 提取跳转指令目标标签
pub fn jump_target(instr: &Instruction) -> Option<LabelId> {
    match instr {
        Instruction::Jump { target, .. }
        | Instruction::JumpEqual { target, .. }
        | Instruction::JumpNotEqual { target, .. }
        | Instruction::JumpGreater { target, .. }
        | Instruction::JumpGreaterEqual { target, .. }
        | Instruction::JumpLess { target, .. }
        | Instruction::JumpLessEqual { target, .. }
        | Instruction::FloatBranch { target, .. } => Some(*target),
        _ => None,
    }
}

/// 指令是否可能破坏调用者保存寄存器（外部调用/运行时调用/Fiber 切换）
pub fn clobbers_caller_saved_registers(instr: &Instruction) -> bool {
    match instr {
        Instruction::Call { .. }
        | Instruction::CallIndirect { .. }
        | Instruction::Syscall6 { .. }
        | Instruction::Safepoint { .. }
        | Instruction::GcRegOp { .. }
        | Instruction::GcAlloc { .. }
        | Instruction::StructAlloc { .. }
        | Instruction::Free { .. }
        | Instruction::Retain { .. }
        | Instruction::Release { .. }
        | Instruction::StringConcat { .. }
        | Instruction::StringEqual { .. }
        | Instruction::StringCompare { .. }
        | Instruction::StringCharAt { .. }
        | Instruction::StringSubstring { .. }
        | Instruction::StringContains { .. }
        | Instruction::SplitCount { .. }
        | Instruction::Trim { .. }
        | Instruction::CharToString { .. }
        | Instruction::ToString { .. }
        | Instruction::PrintString { .. }
        | Instruction::PrintNumber { .. }
        | Instruction::PrintBool { .. }
        | Instruction::Panic { .. }
        | Instruction::EffectPushHandler { .. }
        | Instruction::EffectPopHandler { .. }
        | Instruction::EffectPerform { .. }
        | Instruction::EffectResume { .. }
        | Instruction::FiberCreate { .. }
        | Instruction::FiberEnter { .. }
        | Instruction::FiberSuspend { .. }
        | Instruction::FiberResume { .. }
        | Instruction::FiberAbort { .. }
        | Instruction::FiberDestroy { .. }
        | Instruction::FiberResult { .. }
        | Instruction::FiberSuspendTag { .. }
        | Instruction::FiberSuspendPayload { .. } => true,

        // 内联快路径 Alloc（栈分配或 <=120B 堆指针递增分配）与内联 evidence_lookup 快路径
        // 绝不破坏调用者保存寄存器（冷慢路径由 CallsiteLiveRegisterPass + JIT 慢路径自行保存/恢复）
        Instruction::Alloc {
            size,
            allocation_type,
            ..
        } => match allocation_type {
            crate::AllocationType::Stack => false,
            crate::AllocationType::Heap | crate::AllocationType::HeapAtomic => *size > 120,
            crate::AllocationType::Static => true,
        },
        Instruction::ExternCall { name, .. } => name != "karte_rt_evidence_lookup",

        Instruction::Move { .. }
        | Instruction::Add { .. }
        | Instruction::Sub { .. }
        | Instruction::Mul { .. }
        | Instruction::Div { .. }
        | Instruction::Mod { .. }
        | Instruction::BitAnd { .. }
        | Instruction::BitOr { .. }
        | Instruction::BitXor { .. }
        | Instruction::ShiftLeft { .. }
        | Instruction::ShiftRight { .. }
        | Instruction::BitNot { .. }
        | Instruction::IntCast { .. }
        | Instruction::Compare { .. }
        | Instruction::CompareSet { .. }
        | Instruction::Jump { .. }
        | Instruction::JumpEqual { .. }
        | Instruction::JumpNotEqual { .. }
        | Instruction::JumpGreater { .. }
        | Instruction::JumpGreaterEqual { .. }
        | Instruction::JumpLess { .. }
        | Instruction::JumpLessEqual { .. }
        | Instruction::FloatBranch { .. }
        | Instruction::JumpIndirect { .. }
        | Instruction::JumpRegister { .. }
        | Instruction::Return { .. }
        | Instruction::Label { .. }
        | Instruction::Nop { .. }
        | Instruction::StructFieldLoad { .. }
        | Instruction::StructFieldStore { .. }
        | Instruction::StructFieldAddr { .. }
        | Instruction::MemCopy { .. }
        | Instruction::Load64 { .. }
        | Instruction::Store64 { .. }
        | Instruction::Load32 { .. }
        | Instruction::Store32 { .. }
        | Instruction::Load8 { .. }
        | Instruction::Store8 { .. }
        | Instruction::StorePair { .. }
        | Instruction::LoadPair { .. }
        | Instruction::MemLoad64 { .. }
        | Instruction::MemStore64 { .. }
        | Instruction::LoadGlobal { .. }
        | Instruction::Phi { .. }
        | Instruction::FloatAdd { .. }
        | Instruction::FloatSub { .. }
        | Instruction::FloatMul { .. }
        | Instruction::FloatDiv { .. }
        | Instruction::FloatNeg { .. }
        | Instruction::FloatSqrt { .. }
        | Instruction::FloatCompareSet { .. }
        | Instruction::IntToFloat { .. }
        | Instruction::FloatToInt { .. }
        | Instruction::FloatCast { .. } => false,
    }
}

/// 收集指令中所有 `Operand` 引用（穷尽匹配，用于 `BlockLayoutPass` 等精确追踪 `Operand::Label`）
pub fn instruction_operands<'a>(instr: &'a Instruction) -> Vec<&'a Operand> {
    let mut ops = Vec::new();
    match instr {
        Instruction::Move { src, .. }
        | Instruction::BitNot { src, .. }
        | Instruction::IntCast { src, .. }
        | Instruction::Store64 { src, .. }
        | Instruction::Store32 { src, .. }
        | Instruction::Store8 { src, .. }
        | Instruction::StructFieldStore { src, .. }
        | Instruction::FloatNeg { src, .. }
        | Instruction::FloatSqrt { src, .. }
        | Instruction::IntToFloat { src, .. }
        | Instruction::FloatToInt { src, .. }
        | Instruction::FloatCast { src, .. } => {
            ops.push(src);
        }

        Instruction::Add { src1, src2, .. }
        | Instruction::Sub { src1, src2, .. }
        | Instruction::Mul { src1, src2, .. }
        | Instruction::Div { src1, src2, .. }
        | Instruction::Mod { src1, src2, .. }
        | Instruction::BitAnd { src1, src2, .. }
        | Instruction::BitOr { src1, src2, .. }
        | Instruction::BitXor { src1, src2, .. }
        | Instruction::ShiftLeft { src1, src2, .. }
        | Instruction::ShiftRight { src1, src2, .. }
        | Instruction::Compare { src1, src2, .. }
        | Instruction::CompareSet { src1, src2, .. }
        | Instruction::FloatAdd { src1, src2, .. }
        | Instruction::FloatSub { src1, src2, .. }
        | Instruction::FloatMul { src1, src2, .. }
        | Instruction::FloatDiv { src1, src2, .. }
        | Instruction::FloatCompareSet { src1, src2, .. }
        | Instruction::FloatBranch { src1, src2, .. } => {
            ops.push(src1);
            ops.push(src2);
        }

        Instruction::Call { arg_operands, .. }
        | Instruction::CallIndirect { arg_operands, .. } => {
            for op in arg_operands {
                ops.push(op);
            }
        }

        Instruction::EffectPushHandler { tag, .. } => {
            ops.push(tag);
        }

        Instruction::EffectPerform { tag, payload, .. } => {
            ops.push(tag);
            ops.push(payload);
        }

        Instruction::EffectResume { value, .. } => {
            ops.push(value);
        }

        Instruction::Phi { incoming, .. } => {
            for (_, op) in incoming {
                ops.push(op);
            }
        }

        Instruction::Jump { .. }
        | Instruction::JumpEqual { .. }
        | Instruction::JumpNotEqual { .. }
        | Instruction::JumpGreater { .. }
        | Instruction::JumpGreaterEqual { .. }
        | Instruction::JumpLess { .. }
        | Instruction::JumpLessEqual { .. }
        | Instruction::JumpIndirect { .. }
        | Instruction::JumpRegister { .. }
        | Instruction::Return { .. }
        | Instruction::Label { .. }
        | Instruction::Nop { .. }
        | Instruction::EffectPopHandler { .. }
        | Instruction::StructAlloc { .. }
        | Instruction::StructFieldLoad { .. }
        | Instruction::StructFieldAddr { .. }
        | Instruction::MemCopy { .. }
        | Instruction::Alloc { .. }
        | Instruction::Free { .. }
        | Instruction::Retain { .. }
        | Instruction::Release { .. }
        | Instruction::Safepoint { .. }
        | Instruction::StringConcat { .. }
        | Instruction::StringEqual { .. }
        | Instruction::StringCompare { .. }
        | Instruction::StringCharAt { .. }
        | Instruction::StringSubstring { .. }
        | Instruction::StringContains { .. }
        | Instruction::SplitCount { .. }
        | Instruction::Trim { .. }
        | Instruction::CharToString { .. }
        | Instruction::GcAlloc { .. }
        | Instruction::Syscall6 { .. }
        | Instruction::MemLoad64 { .. }
        | Instruction::MemStore64 { .. }
        | Instruction::ToString { .. }
        | Instruction::PrintString { .. }
        | Instruction::PrintNumber { .. }
        | Instruction::PrintBool { .. }
        | Instruction::Panic { .. }
        | Instruction::Load64 { .. }
        | Instruction::Load32 { .. }
        | Instruction::Load8 { .. }
        | Instruction::StorePair { .. }
        | Instruction::LoadPair { .. }
        | Instruction::LoadGlobal { .. }
        | Instruction::GcRegOp { .. }
        | Instruction::FiberCreate { .. }
        | Instruction::ExternCall { .. }
        | Instruction::FiberEnter { .. }
        | Instruction::FiberSuspend { .. }
        | Instruction::FiberResume { .. }
        | Instruction::FiberAbort { .. }
        | Instruction::FiberDestroy { .. }
        | Instruction::FiberResult { .. }
        | Instruction::FiberSuspendTag { .. }
        | Instruction::FiberSuspendPayload { .. } => {}
    }
    ops
}
