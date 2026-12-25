//! x86-64 JIT编译器
//!
//! 将LIR指令编译为x86-64机器码
//! 使用 System V ABI 调用约定
//!
//! 寄存器编号（与 karte-common calling_convention x86_64 版一致）：
//! 0=RAX, 1=RCX, 2=RDX, 3=RBX, 4=RSP, 5=RBP, 6=RSI, 7=RDI,
//! 8=R8, 9=R9, 10=R10, 11=R11, 12=R12, 13=R13, 14=R14, 15=R15

use super::code_buffer::{CodeBuilder, JumpType};
use super::compiler_trait::*;
use super::ffi::{RuntimeArg, RuntimeCall, RuntimeIntrinsic};
use super::jit_utils;
include!("dispatch_macro.rs");
use karte_common::calling_convention::{CallingConvention, CC};
use karte_lir::pass::instruction_info::{
    clobbers_caller_saved_registers, defined_registers, is_conditional_jump, is_terminator,
    used_registers,
};
use karte_lir::{ComparisonCondition, Instruction, LirFunction, LirProgram, Operand, Register};
use std::collections::HashMap;

/// x86_64 基本块级 XMM 影子寄存器缓存槽（System V ABI 全部 XMM0..XMM15 均为 caller-saved）
#[derive(Debug, Clone, Copy)]
struct XmmCacheSlot {
    xmm: u8,
    is_f32: bool,
    dirty: bool,
    last_use: u32,
}

const X86_XMM_POOL: [u8; 14] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];

#[derive(Debug)]
struct X86XmmCache {
    slots: [Option<XmmCacheSlot>; 16],
    xmm_owner: [Option<u8>; 16],
    clock: u32,
}

impl X86XmmCache {
    fn new() -> Self {
        Self {
            slots: [None; 16],
            xmm_owner: [None; 16],
            clock: 0,
        }
    }

    fn clear(&mut self) {
        self.slots = [None; 16];
        self.xmm_owner = [None; 16];
        self.clock = 0;
    }

    fn tick(&mut self) -> u32 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn emit_movq_gpr_to_xmm(xmm: u8, gpr: u8, is_f32: bool, cb: &mut CodeBuilder) {
        cb.emit_byte(0x66);
        let rex = (if is_f32 { 0x40 } else { 0x48 })
            | if xmm >= 8 { 0x04 } else { 0 }
            | if gpr >= 8 { 0x01 } else { 0 };
        if !is_f32 || gpr >= 8 || xmm >= 8 {
            cb.emit_byte(rex);
        }
        cb.emit_bytes(&[0x0F, 0x6E, 0xC0 | ((xmm & 7) << 3) | (gpr & 7)]);
    }

    fn emit_movq_xmm_to_gpr(gpr: u8, xmm: u8, is_f32: bool, cb: &mut CodeBuilder) {
        cb.emit_byte(0x66);
        let rex = (if is_f32 { 0x40 } else { 0x48 })
            | if xmm >= 8 { 0x04 } else { 0 }
            | if gpr >= 8 { 0x01 } else { 0 };
        if !is_f32 || gpr >= 8 || xmm >= 8 {
            cb.emit_byte(rex);
        }
        cb.emit_bytes(&[0x0F, 0x7E, 0xC0 | ((xmm & 7) << 3) | (gpr & 7)]);
    }

    fn emit_movsd_xmm_to_xmm(dst_xmm: u8, src_xmm: u8, is_f32: bool, cb: &mut CodeBuilder) {
        if dst_xmm == src_xmm {
            return;
        }
        // MOVSD/MOVSS dst, src: F2/F3 [REX] 0F 10 /r
        cb.emit_byte(if is_f32 { 0xF3 } else { 0xF2 });
        if dst_xmm >= 8 || src_xmm >= 8 {
            let rex = 0x40
                | if dst_xmm >= 8 { 0x04 } else { 0 }
                | if src_xmm >= 8 { 0x01 } else { 0 };
            cb.emit_byte(rex);
        }
        cb.emit_bytes(&[0x0F, 0x10, 0xC0 | ((dst_xmm & 7) << 3) | (src_xmm & 7)]);
    }

    fn flush_gpr(&mut self, gpr: u8, cb: &mut CodeBuilder) {
        if gpr >= 16 {
            return;
        }
        if let Some(slot) = &mut self.slots[gpr as usize] {
            if slot.dirty {
                Self::emit_movq_xmm_to_gpr(gpr, slot.xmm, slot.is_f32, cb);
                slot.dirty = false;
            }
        }
    }

    fn invalidate_gpr(&mut self, gpr: u8) {
        if gpr >= 16 {
            return;
        }
        if let Some(slot) = self.slots[gpr as usize].take() {
            self.xmm_owner[slot.xmm as usize] = None;
        }
    }

    fn flush_all(&mut self, cb: &mut CodeBuilder) {
        for gpr in 0..16u8 {
            self.flush_gpr(gpr, cb);
        }
    }

    fn flush_and_clear_all(&mut self, cb: &mut CodeBuilder) {
        self.flush_all(cb);
        self.clear();
    }

    fn active_xmm_regs(&self) -> Vec<u8> {
        let mut regs: Vec<u8> = self.slots.iter().flatten().map(|s| s.xmm).collect();
        regs.sort_unstable();
        regs.dedup();
        regs
    }

    fn emit_flush_dirty_without_mutating(&self, cb: &mut CodeBuilder) {
        for (gpr, slot) in self.slots.iter().enumerate() {
            if let Some(s) = slot {
                if s.dirty {
                    Self::emit_movq_xmm_to_gpr(gpr as u8, s.xmm, s.is_f32, cb);
                }
            }
        }
    }

    fn emit_save_active_xmms(xmms: &[u8], cb: &mut CodeBuilder) -> usize {
        if xmms.is_empty() {
            return 0;
        }
        let space = jit_utils::align_to(xmms.len() * 8, 16);
        // SUB RSP, space (48 81 EC imm32)
        cb.emit_bytes(&[0x48, 0x81, 0xEC]);
        cb.emit_bytes(&(space as i32).to_le_bytes());
        for (i, &xmm) in xmms.iter().enumerate() {
            // MOVSD [RSP + i*8], xmm (F2 [REX.R] 0F 11 ModRM SIB disp32)
            cb.emit_byte(0xF2);
            if xmm >= 8 {
                cb.emit_byte(0x44);
            }
            cb.emit_bytes(&[0x0F, 0x11, 0x84 | ((xmm & 7) << 3), 0x24]);
            cb.emit_bytes(&((i * 8) as i32).to_le_bytes());
        }
        space
    }

    fn emit_restore_active_xmms(xmms: &[u8], space: usize, cb: &mut CodeBuilder) {
        if xmms.is_empty() {
            return;
        }
        for (i, &xmm) in xmms.iter().enumerate() {
            // MOVSD xmm, [RSP + i*8] (F2 [REX.R] 0F 10 ModRM SIB disp32)
            cb.emit_byte(0xF2);
            if xmm >= 8 {
                cb.emit_byte(0x44);
            }
            cb.emit_bytes(&[0x0F, 0x10, 0x84 | ((xmm & 7) << 3), 0x24]);
            cb.emit_bytes(&((i * 8) as i32).to_le_bytes());
        }
        // ADD RSP, space (48 81 C4 imm32)
        cb.emit_bytes(&[0x48, 0x81, 0xC4]);
        cb.emit_bytes(&(space as i32).to_le_bytes());
    }

    fn alloc_xmm_for_gpr(
        &mut self,
        gpr: u8,
        is_f32: bool,
        dirty: bool,
        pinned: &[u8],
        cb: &mut CodeBuilder,
    ) -> u8 {
        let now = self.tick();
        if let Some(slot) = &mut self.slots[gpr as usize] {
            slot.is_f32 = is_f32;
            slot.dirty = dirty;
            slot.last_use = now;
            return slot.xmm;
        }
        let chosen = X86_XMM_POOL
            .iter()
            .copied()
            .find(|&x| self.xmm_owner[x as usize].is_none() && !pinned.contains(&x))
            .unwrap_or_else(|| {
                let victim_xmm = X86_XMM_POOL
                    .iter()
                    .copied()
                    .filter(|x| !pinned.contains(x))
                    .min_by_key(|&x| {
                        self.xmm_owner[x as usize]
                            .and_then(|g| self.slots[g as usize])
                            .map(|s| s.last_use)
                            .unwrap_or(0)
                    })
                    .expect("X86 XMM pool 至少 14 个寄存器");
                if let Some(victim_gpr) = self.xmm_owner[victim_xmm as usize] {
                    self.flush_gpr(victim_gpr, cb);
                    self.invalidate_gpr(victim_gpr);
                }
                victim_xmm
            });
        self.xmm_owner[chosen as usize] = Some(gpr);
        self.slots[gpr as usize] = Some(XmmCacheSlot {
            xmm: chosen,
            is_f32,
            dirty,
            last_use: now,
        });
        chosen
    }
}

/// x86-64编译器
#[derive(Debug)]
pub struct X86Compiler {
    /// 调试模式
    debug_mode: bool,
    /// 当前函数使用的 callee-saved 寄存器列表
    current_function_used_regs: Vec<u8>,
    /// 当前函数的栈帧大小（用于 FP 偏移量）
    current_stack_frame_size: usize,
    /// 内部函数 epilogue 需要跳过的栈帧大小
    /// LIR 指令（Sub vm_sp, N）分配帧空间，prologue 不分配，
    /// 但 epilogue 需要知道帧大小才能正确恢复 callee-saved
    stack_frame_size_for_epilogue: usize,
    /// 当前函数名（用于生成唯一内联标签）
    current_function_name: String,
    /// 局部唯一标签计数器
    unique_label_counter: usize,
    /// 基本块级 XMM 浮点影子寄存器缓存
    xmm_cache: X86XmmCache,
}

impl X86Compiler {
    /// 创建新的x86编译器
    pub fn new(debug_mode: bool) -> crate::Result<Self> {
        Ok(Self {
            debug_mode,
            current_function_used_regs: Vec::new(),
            current_stack_frame_size: 0,
            stack_frame_size_for_epilogue: 0,
            current_function_name: String::new(),
            unique_label_counter: 0,
            xmm_cache: X86XmmCache::new(),
        })
    }

    fn next_label(&mut self, prefix: &str) -> String {
        let label = format!(
            "{}_{}_{}",
            self.current_function_name, prefix, self.unique_label_counter
        );
        self.unique_label_counter += 1;
        label
    }

    // 寄存器映射：x86_64 硬件特殊寄存器需要映射
    // Physical(4=RSP) → R10 (虚拟栈指针，不能改硬件RSP)
    // Physical(5=RBP) → R11 (虚拟帧指针，不能改硬件RBP)
    // 其他寄存器保持不变
    /// LIR 物理寄存器到 x86_64 硬件寄存器的映射
    /// 由于 CallingConvention 现在直接使用 REG_R10 和 REG_R11 作为
    /// stack_pointer 和 frame_pointer，不再需要重映射
    fn map_register(&self, reg: u8) -> u8 {
        reg  // 1:1 映射，不需要重映射
    }

    /// 反向映射：x86_64 硬件寄存器 → LIR Physical 编号
    fn unmap_register(&self, hw_reg: u8) -> u8 {
        hw_reg  // 1:1 映射，不需要重映射
    }

    /// 获取物理寄存器编号（映射后的 x86_64 硬件寄存器）
    fn get_physical_register(&self, reg: &Register) -> crate::Result<u8> {
        match reg {
            Register::Physical(id) => {
                if *id >= 16 {
                    Err(format!("x86_64 不支持寄存器编号 {}: 最多16个通用寄存器", id).into())
                } else {
                    Ok(self.map_register(*id))
                }
            }
            Register::Virtual(id) => {
                // 虚拟寄存器不应出现在 JIT 阶段，寄存器分配必须在 JIT 之前完成
                panic!("JIT 编译器遇到虚拟寄存器 Virtual({})，寄存器分配应在 JIT 之前完成", id);
            }
        }
    }

    /// 获取未映射的 LIR 物理寄存器编号
    fn get_lir_register(&self, reg: &Register) -> crate::Result<u8> {
        match reg {
            Register::Physical(id) => {
                if *id >= 16 {
                    Err(format!("x86_64 不支持寄存器编号 {}", id).into())
                } else {
                    Ok(*id)
                }
            }
            Register::Virtual(id) => {
                Err(format!("x86_64 JIT 遇到虚拟寄存器 v{}", id).into())
            }
        }
    }

    /// 编译单个指令
    fn compile_instruction(
        &mut self,
        instruction: &Instruction,
        code_builder: &mut CodeBuilder,
        _program: &LirProgram,
        is_main_function: bool,
    ) -> crate::Result<()> {
        if self.debug_mode {
            log::debug!("x86 编译指令: {:?}", instruction);
        }

        // x86_64 硬件 SSE2 IEEE-754 浮点指令（直连基本块级 XMM 缓存）
        match instruction {
            Instruction::Nop { .. } => {
                code_builder.emit_byte(0x90);
                return Ok(());
            }
            Instruction::FloatAdd { dst, src1, src2, is_f32, .. } => {
                return self.compile_float_binop(dst, src1, src2, *is_f32, 0x58, code_builder);
            }
            Instruction::FloatSub { dst, src1, src2, is_f32, .. } => {
                return self.compile_float_binop(dst, src1, src2, *is_f32, 0x5C, code_builder);
            }
            Instruction::FloatMul { dst, src1, src2, is_f32, .. } => {
                return self.compile_float_binop(dst, src1, src2, *is_f32, 0x59, code_builder);
            }
            Instruction::FloatDiv { dst, src1, src2, is_f32, .. } => {
                return self.compile_float_binop(dst, src1, src2, *is_f32, 0x5E, code_builder);
            }
            Instruction::FloatNeg { dst, src, is_f32, .. } => {
                return self.compile_float_neg(dst, src, *is_f32, code_builder);
            }
            Instruction::FloatSqrt { dst, src, is_f32, .. } => {
                return self.compile_float_sqrt(dst, src, *is_f32, code_builder);
            }
            Instruction::FloatCompareSet { dst, condition, src1, src2, is_f32, .. } => {
                return self.compile_float_compare_set(dst, condition, src1, src2, *is_f32, code_builder);
            }
            Instruction::FloatBranch { condition, negate, src1, src2, target, is_f32, .. } => {
                return self.compile_float_branch(condition, *negate, src1, src2, target, *is_f32, code_builder);
            }
            Instruction::IntToFloat { dst, src, to_f32, .. } => {
                return self.compile_int_to_float(dst, src, *to_f32, code_builder);
            }
            Instruction::FloatToInt { dst, src, from_f32, .. } => {
                return self.compile_float_to_int(dst, src, *from_f32, code_builder);
            }
            Instruction::FloatCast { dst, src, from_f32, to_f32, .. } => {
                return self.compile_float_cast(dst, src, *from_f32, *to_f32, code_builder);
            }
            // 原生内联 MemLoad64 (addr == 0 ? 0 : *(u64*)addr): 零 FFI 调用、零寄存器破坏
            Instruction::MemLoad64 { dst, addr, .. } => {
                let dst_reg = self.get_physical_register(dst)?;
                let addr_reg = self.get_physical_register(addr)?;
                self.xmm_cache.flush_gpr(addr_reg, code_builder);
                self.xmm_cache.invalidate_gpr(dst_reg);
                let done_label = self.next_label("mem_ld_done");
                if dst_reg != addr_reg {
                    self.emit_mov_reg_imm64(code_builder, dst_reg, 0);
                }
                // TEST addr, addr (48/4D 85 /r)
                self.emit_rex_prefix(code_builder, true, addr_reg, 0, addr_reg);
                code_builder.emit_byte(0x85);
                self.emit_modrm(code_builder, 0b11, addr_reg, addr_reg);
                code_builder.emit_jump(JumpType::ConditionalEqual, &done_label);
                self.emit_mov_reg_mem(code_builder, dst_reg, addr_reg, 0);
                code_builder.define_label(&done_label)?;
                return Ok(());
            }
            // 原生内联 MemStore64 (if addr != 0 { *(u64*)addr = val }): 零 FFI 调用、零寄存器破坏
            Instruction::MemStore64 { addr, value, .. } => {
                let addr_reg = self.get_physical_register(addr)?;
                let val_reg = self.get_physical_register(value)?;
                self.xmm_cache.flush_gpr(addr_reg, code_builder);
                self.xmm_cache.flush_gpr(val_reg, code_builder);
                let done_label = self.next_label("mem_st_done");
                self.emit_rex_prefix(code_builder, true, addr_reg, 0, addr_reg);
                code_builder.emit_byte(0x85);
                self.emit_modrm(code_builder, 0b11, addr_reg, addr_reg);
                code_builder.emit_jump(JumpType::ConditionalEqual, &done_label);
                self.emit_mov_mem_reg(code_builder, addr_reg, 0, val_reg);
                code_builder.define_label(&done_label)?;
                return Ok(());
            }
            // 内联 Immix bump-pointer 分配：快路径保留 XMM 缓存，冷慢路径按需保存/恢复 XMM
            Instruction::Alloc { dst, size, alignment, allocation_type, .. } => {
                return self.compile_alloc(dst, *size, *alignment, allocation_type, code_builder, None);
            }
            // 6 指令内联尾恢复 Evidence Stack 栈顶查找快路径：零 C FFI 调用、零 TLS 开销、保留 XMM 缓存
            Instruction::ExternCall { name, args, result, .. }
                if name == "karte_rt_evidence_lookup" =>
            {
                if let (Some(dst), [tag]) = (result.as_ref(), args.as_slice()) {
                    return self.compile_evidence_lookup_fast_path(tag, dst, code_builder);
                }
                self.xmm_cache.flush_and_clear_all(code_builder);
                return self.compile_extern_call(name, args, result.as_ref(), code_builder, None);
            }
            _ => {}
        }

        // 其余非浮点指令保持严格的 XMM 缓存一致性：
        // - Label / 无条件跳转 / 返回 / 调用 / 运行时指令：刷回并清空整个 XMM 缓存
        // - 条件分支（JumpEqual 等）：仅刷回 dirty 槽位到 GPR（MOVQ 不修改 RFLAGS），
        //   保留 clean 缓存供 fallthrough 路径复用！
        if matches!(instruction, Instruction::Label { .. })
            || (is_terminator(instruction) && !is_conditional_jump(instruction))
            || clobbers_caller_saved_registers(instruction)
        {
            self.xmm_cache.flush_and_clear_all(code_builder);
        } else if is_conditional_jump(instruction) {
            self.xmm_cache.flush_all(code_builder);
        } else {
            for r in used_registers(instruction) {
                if let Ok(gpr) = self.get_physical_register(&r) {
                    self.xmm_cache.flush_gpr(gpr, code_builder);
                }
            }
            for r in defined_registers(instruction) {
                if let Ok(gpr) = self.get_physical_register(&r) {
                    self.xmm_cache.invalidate_gpr(gpr);
                }
            }
        }

        if let Instruction::IntCast { dst, src, src_bits, dst_bits, signed, .. } = instruction {
            return self.compile_intcast(dst, src, *src_bits, *dst_bits, *signed, code_builder);
        }

        // 共享的指令 dispatch（通过宏生成，避免跨平台重复）
        dispatch_compile_instruction!(self, instruction, code_builder, is_main_function, None, "x86_64")
    }
}

// ============================================================================
// 指令编译方法
// ============================================================================
impl X86Compiler {
    fn compile_move(
        &self,
        dst: &Register,
        src: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;

        match src {
            Operand::Register { id } => {
                let src_reg = self.get_physical_register(id)?;
                if dst_reg != src_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            Operand::Label { id } => {
                // mov reg, label - 使用 lea 加载标签地址
                let label_name = format!("label_{}", id.0);
                code_builder.emit_label_address(&label_name);
                // 然后 mov reg, [rip + 0] 加载8字节地址
                self.emit_mov_reg_rip_rel(code_builder, dst_reg, 0);
            }
            _ => {
                return Err(format!("mov指令不支持的操作数类型: {:?}", src).into());
            }
        }
        Ok(())
    }

    fn compile_add(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;

        match src1 {
            Operand::Register { id } => {
                let src1_reg = self.get_physical_register(id)?;
                if dst_reg != src1_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src1_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => {
                return Err(format!("add指令不支持的src1类型: {:?}", src1).into());
            }
        }

        match src2 {
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                self.emit_add_reg_reg(code_builder, dst_reg, src2_reg);
            }
            Operand::Immediate { value } => {
                self.emit_add_reg_imm32(code_builder, dst_reg, *value as i32);
            }
            _ => {
                return Err(format!("add指令不支持的src2类型: {:?}", src2).into());
            }
        }
        Ok(())
    }

    fn compile_sub(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;

        match src1 {
            Operand::Register { id } => {
                let src1_reg = self.get_physical_register(id)?;
                if dst_reg != src1_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src1_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => {
                return Err(format!("sub指令不支持的src1类型: {:?}", src1).into());
            }
        }

        match src2 {
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                self.emit_sub_reg_reg(code_builder, dst_reg, src2_reg);
            }
            Operand::Immediate { value } => {
                self.emit_sub_reg_imm32(code_builder, dst_reg, *value as i32);
            }
            _ => {
                return Err(format!("sub指令不支持的src2类型: {:?}", src2).into());
            }
        }
        Ok(())
    }

    fn compile_mul(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;

        match src1 {
            Operand::Register { id } => {
                let src1_reg = self.get_physical_register(id)?;
                if dst_reg != src1_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src1_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => {
                return Err(format!("mul指令不支持的src1类型: {:?}", src1).into());
            }
        }

        match src2 {
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                self.emit_imul_reg_reg(code_builder, dst_reg, src2_reg);
            }
            Operand::Immediate { value } => {
                self.emit_imul_reg_imm32(code_builder, dst_reg, *value as i32);
            }
            _ => {
                return Err(format!("mul指令不支持的src2类型: {:?}", src2).into());
            }
        }
        Ok(())
    }

    fn compile_div(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let rax: u8 = 0; // RAX
        let rdx: u8 = 2; // RDX
        // 🔧 临时寄存器：R8/R9 可能被寄存器分配器分配给虚拟寄存器，
        // 因此在使用前必须 push 保护，使用后 pop 恢复。
        let r9: u8 = 9;
        let r8: u8 = 8;

        // 先处理 src2（除数），因为它可能在 RDX 中，CQO 会覆盖 RDX
        let src1_reg = match src1 {
            Operand::Register { id } => self.get_physical_register(id)?,
            _ => 0xFF,
        };

        let div_src_reg: u8;
        let mut temp_reg_used: Option<u8> = None;
        match src2 {
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                if src2_reg == rdx {
                    // src2 在 RDX 中，CQO 会覆盖它，需要保存到临时寄存器
                    let temp = if src1_reg == r9 { r8 } else { r9 };
                    // push 临时寄存器保护其值
                    self.emit_push(code_builder, temp);
                    temp_reg_used = Some(temp);
                    self.emit_mov_reg_reg(code_builder, temp, rdx);
                    div_src_reg = temp;
                } else {
                    div_src_reg = src2_reg;
                }
            }
            Operand::Immediate { value } => {
                // 立即数加载到临时寄存器
                let temp = if src1_reg == r9 { r8 } else { r9 };
                self.emit_push(code_builder, temp);
                temp_reg_used = Some(temp);
                self.emit_mov_reg_imm64(code_builder, temp, *value);
                div_src_reg = temp;
            }
            _ => {
                return Err(format!("div指令不支持的src2类型: {:?}", src2).into());
            }
        }

        // 将 src1 加载到 RAX
        match src1 {
            Operand::Register { id } => {
                let src1_phys = self.get_physical_register(id)?;
                if rax != src1_phys {
                    self.emit_mov_reg_reg(code_builder, rax, src1_phys);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, rax, *value);
            }
            _ => {
                return Err(format!("div指令不支持的src1类型: {:?}", src1).into());
            }
        }

        // CQO (将 RAX 符号扩展到 RDX:RAX)
        self.emit_rex_prefix(code_builder, true, 0, 0, 0);
        code_builder.emit_byte(0x99);

        // IDIV div_src_reg
        self.emit_idiv_reg(code_builder, div_src_reg);

        // 商在 RAX，移动到 dst
        if dst_reg != rax {
            self.emit_mov_reg_reg(code_builder, dst_reg, rax);
        }

        // pop 恢复临时寄存器
        if let Some(temp) = temp_reg_used {
            self.emit_pop(code_builder, temp);
        }
        Ok(())
    }

    /// 编译取余指令
    /// x86 的 IDIV 指令将 RDX:RAX 除以操作数，余数在 RDX 中
    fn compile_mod(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let rax: u8 = 0; // RAX
        let rdx: u8 = 2; // RDX
        // 🔧 临时寄存器：R8/R9 可能被寄存器分配器分配给虚拟寄存器，
        // 因此在使用前必须 push 保护，使用后 pop 恢复。
        let r9: u8 = 9;
        let r8: u8 = 8;

        // 先处理 src2（除数），因为它可能在 RDX 中，CQO 会覆盖 RDX
        let src1_reg = match src1 {
            Operand::Register { id } => self.get_physical_register(id)?,
            _ => 0xFF,
        };

        let div_src_reg: u8;
        let mut temp_reg_used: Option<u8> = None;
        match src2 {
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                if src2_reg == rdx {
                    // src2 在 RDX 中，CQO 会覆盖它，需要保存到临时寄存器
                    let temp = if src1_reg == r9 { r8 } else { r9 };
                    self.emit_push(code_builder, temp);
                    temp_reg_used = Some(temp);
                    self.emit_mov_reg_reg(code_builder, temp, rdx);
                    div_src_reg = temp;
                } else {
                    div_src_reg = src2_reg;
                }
            }
            Operand::Immediate { value } => {
                // 立即数加载到临时寄存器
                let temp = if src1_reg == r9 { r8 } else { r9 };
                self.emit_push(code_builder, temp);
                temp_reg_used = Some(temp);
                self.emit_mov_reg_imm64(code_builder, temp, *value);
                div_src_reg = temp;
            }
            _ => {
                return Err(format!("mod指令不支持的src2类型: {:?}", src2).into());
            }
        }

        // 将 src1 加载到 RAX
        match src1 {
            Operand::Register { id } => {
                let src1_phys = self.get_physical_register(id)?;
                if rax != src1_phys {
                    self.emit_mov_reg_reg(code_builder, rax, src1_phys);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, rax, *value);
            }
            _ => {
                return Err(format!("mod指令不支持的src1类型: {:?}", src1).into());
            }
        }

        // CQO (将 RAX 符号扩展到 RDX:RAX)
        self.emit_rex_prefix(code_builder, true, 0, 0, 0);
        code_builder.emit_byte(0x99);

        // IDIV div_src_reg
        self.emit_idiv_reg(code_builder, div_src_reg);

        // 余数在 RDX，移动到 dst
        if dst_reg != rdx {
            self.emit_mov_reg_reg(code_builder, dst_reg, rdx);
        }

        // pop 恢复临时寄存器
        if let Some(temp) = temp_reg_used {
            self.emit_pop(code_builder, temp);
        }
        Ok(())
    }

    fn compile_compare(
        &self,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        match (src1, src2) {
            (Operand::Register { id: id1 }, Operand::Register { id: id2 }) => {
                let reg1 = self.get_physical_register(id1)?;
                let reg2 = self.get_physical_register(id2)?;
                self.emit_cmp_reg_reg(code_builder, reg1, reg2);
            }
            (Operand::Register { id }, Operand::Immediate { value }) => {
                let reg = self.get_physical_register(id)?;
                if *value >= i32::MIN as i64 && *value <= i32::MAX as i64 {
                    self.emit_cmp_reg_imm32(code_builder, reg, *value as i32);
                } else {
                    // 使用临时寄存器（避开 reg）装载 64 位立即数，PUSH/POP 不修改 EFLAGS
                    let tmp: u8 = if reg == 0 { 1 } else { 0 };
                    code_builder.emit_byte(0x50 + tmp); // PUSH tmp
                    self.emit_mov_reg_imm64(code_builder, tmp, *value);
                    self.emit_cmp_reg_reg(code_builder, reg, tmp);
                    code_builder.emit_byte(0x58 + tmp); // POP tmp (preserves flags)
                }
            }
            _ => {
                return Err(format!(
                    "compare指令不支持的操作数组合: {:?}, {:?}",
                    src1, src2
                ).into());
            }
        }
        Ok(())
    }

    /// 编译 CompareSet 指令：cmp src1, src2; setcc dst_byte; movzbq dst, dst_byte
    /// 直接从比较条件产生 0/1 值到 dst 寄存器，不产生分支。
    fn compile_compare_set(
        &self,
        dst: &Register,
        condition: &ComparisonCondition,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;

        // 获取 src1/src2 的物理寄存器编号（如果有）
        let src1_reg = match src1 {
            Operand::Register { id } => Some(self.get_physical_register(id)?),
            _ => None,
        };
        let src2_reg = match src2 {
            Operand::Register { id } => Some(self.get_physical_register(id)?),
            _ => None,
        };

        // 寄存器分配器可能将 dst 与 src1/src2 分配到同一物理寄存器。
        // 由于 XOR dst, dst 会先清零目标，如果 dst == src，则 src 的值被摧毁。
        // 解决方案：如果有冲突，先将冲突的 src 值保存到虚拟栈上的临时位置。
        let dst_conflicts_src1 = src1_reg == Some(dst_reg);
        let dst_conflicts_src2 = src2_reg == Some(dst_reg);
        let vm_sp: u8 = 10; // R10 = 虚拟栈指针

        // 如果 dst 与 src1 冲突，将 src1 原始值保存到 [vm_sp - 8]
        if dst_conflicts_src1 {
            if let Some(r) = src1_reg {
                // vm_sp - 8 位置在当前帧之下（callee 不会触及），安全可用
                self.emit_mov_mem_reg(code_builder, vm_sp, -8, r);
            }
        }
        // 如果 dst 与 src2 冲突（且不是同一冲突），将 src2 保存到 [vm_sp - 16]
        if dst_conflicts_src2 {
            if let Some(r) = src2_reg {
                let save_offset: i32 = if dst_conflicts_src1 { -16 } else { -8 };
                self.emit_mov_mem_reg(code_builder, vm_sp, save_offset, r);
            }
        }

        // XOR dst, dst 清零（必须在 CMP 之前，否则 XOR 会破坏 CMP 的 flags）
        if dst_reg >= 8 {
            code_builder.emit_byte(0x4D); // REX.W + REX.R + REX.B
        } else {
            code_builder.emit_byte(0x48); // REX.W
        }
        code_builder.emit_byte(0x31); // XOR r/m, reg
        code_builder.emit_byte(0xC0 | ((dst_reg & 0x07) << 3) | (dst_reg & 0x07));

        // CMP 设置 flags，使用保存后的实际值
        match (src1, src2) {
            (Operand::Register { id: id1 }, Operand::Register { id: id2 }) => {
                let reg1 = self.get_physical_register(id1)?;
                let reg2 = self.get_physical_register(id2)?;
                // 如果 src1 与 dst 冲突，从临时位置加载原始值到 src1 寄存器
                // （XOR 后 dst_reg 已为 0，但我们需要原始 src1 值来做比较）
                // 注意：此时 src1 寄存器 = dst_reg = 0，需要恢复
                let actual_reg1 = if dst_conflicts_src1 {
                    // 将原始值从 [vm_sp - 8] 加载到临时位置
                    // 用 dst_reg 本身也可以，因为 XOR 已经完成
                    // 实际上不行——dst_reg 需要保持 0 用于后续 SETcc
                    // 需要用另一个临时寄存器
                    let tmp: u8 = 0; // RAX = 临时寄存器
                    self.emit_mov_reg_mem(code_builder, tmp, vm_sp, -8);
                    tmp
                } else {
                    reg1
                };
                let actual_reg2 = if dst_conflicts_src2 {
                    let save_offset: i32 = if dst_conflicts_src1 { -16 } else { -8 };
                    let tmp: u8 = 0; // RAX = 临时寄存器
                    // 如果 src1 也冲突，RAX 已被用于加载 src1 的值
                    // 需要用另一个临时寄存器
                    if dst_conflicts_src1 {
                        // src1 已加载到 RAX，现在需要 src2
                        // CMP RAX, reg2 — reg2 此时 = dst_reg = 0
                        // 需要把 src2 原始值放到一个可用寄存器
                        let tmp2: u8 = 1; // RCX = 临时寄存器
                        self.emit_mov_reg_mem(code_builder, tmp2, vm_sp, save_offset);
                        tmp2
                    } else {
                        self.emit_mov_reg_mem(code_builder, tmp, vm_sp, save_offset);
                        tmp
                    }
                } else {
                    reg2
                };
                self.emit_cmp_reg_reg(code_builder, actual_reg1, actual_reg2);
            }
            (Operand::Register { id }, Operand::Immediate { value }) => {
                let reg = self.get_physical_register(id)?;
                let lhs_reg = if dst_conflicts_src1 {
                    // src1 寄存器被 XOR 清零了，从临时位置加载原始值到 RAX
                    let tmp: u8 = 0; // RAX
                    self.emit_mov_reg_mem(code_builder, tmp, vm_sp, -8);
                    tmp
                } else {
                    reg
                };
                if *value >= i32::MIN as i64 && *value <= i32::MAX as i64 {
                    self.emit_cmp_reg_imm32(code_builder, lhs_reg, *value as i32);
                } else {
                    let imm_tmp: u8 = if lhs_reg == 1 { 2 } else { 1 }; // RCX or RDX
                    code_builder.emit_byte(0x50 + imm_tmp); // PUSH imm_tmp
                    self.emit_mov_reg_imm64(code_builder, imm_tmp, *value);
                    self.emit_cmp_reg_reg(code_builder, lhs_reg, imm_tmp);
                    code_builder.emit_byte(0x58 + imm_tmp); // POP imm_tmp (preserves flags)
                }
            }
            _ => {
                return Err(format!(
                    "setcc指令不支持的操作数组合: {:?}, {:?}",
                    src1, src2
                ).into());
            }
        }

        // SETcc dst_byte: 根据条件设置低位字节为 0 或 1
        let opcode2: u8 = match condition {
            ComparisonCondition::Equal => 0x94,        // SETE
            ComparisonCondition::NotEqual => 0x95,     // SETNE
            ComparisonCondition::LessThan => 0x9C,     // SETL
            ComparisonCondition::LessEqual => 0x9E,    // SETLE
            ComparisonCondition::GreaterThan => 0x9F,  // SETG
            ComparisonCondition::GreaterEqual => 0x9D, // SETGE
        };
        // x86-64 字节寄存器编码陷阱：
        // 无 REX 前缀时，r/m 字段 4-7 映射到 AH/CH/DH/BH（高字节）
        // 加 REX 前缀后，r/m 字段 4-7 映射到 SPL/BPL/SIL/DIL（低字节）
        // SETcc 操作数是字节寄存器，必须确保使用正确的低字节
        if dst_reg >= 8 {
            code_builder.emit_byte(0x41); // REX.B（扩展 R8-R15）
        } else if dst_reg >= 4 {
            code_builder.emit_byte(0x40); // REX（无扩展位，仅启用 SPL/BPL/SIL/DIL）
        }
        code_builder.emit_byte(0x0F);
        code_builder.emit_byte(opcode2);
        code_builder.emit_byte(0xC0 | (dst_reg & 0x07)); // ModRM: mod=11, reg=0, r/m=dst

        Ok(())
    }

    fn compile_jump(
        &self,
        target: &karte_lir::LabelId,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let label_name = format!("label_{}", target.0);
        code_builder.emit_jump(JumpType::Unconditional, &label_name);
        Ok(())
    }

    fn compile_conditional_jump(
        &self,
        jump_type: JumpType,
        target: &karte_lir::LabelId,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let label_name = format!("label_{}", target.0);
        code_builder.emit_jump(jump_type, &label_name);
        Ok(())
    }

    fn compile_call(
        &self,
        target: &karte_lir::LabelId,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let label_name = format!("label_{}", target.0);
        code_builder.emit_jump(JumpType::Call, &label_name);
        Ok(())
    }

    /// 编译间接跳转（无链接）：jmp reg
    fn compile_jump_indirect(
        &self,
        function_register: &Register,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let reg = self.get_physical_register(function_register)?;
        self.emit_jmp_reg(code_builder, reg);
        Ok(())
    }

    /// 编译寄存器跳转
    fn compile_jump_register(
        &self,
        target_register: &Register,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let reg = self.get_physical_register(target_register)?;
        self.emit_jmp_reg(code_builder, reg);
        Ok(())
    }

    fn compile_return(
        &self,
        value: Option<&Register>,
        code_builder: &mut CodeBuilder,
        is_main_function: bool,
    ) -> crate::Result<()> {
        // 将返回值移动到 RAX
        if let Some(reg) = value {
            let src_reg = self.get_physical_register(reg)?;
            if src_reg != 0 {
                // 0 = RAX
                self.emit_mov_reg_reg(code_builder, 0, src_reg);
            }
        } else {
            self.emit_mov_reg_imm64(code_builder, 0, 0);
        }

        if is_main_function {
            // Main函数尾声
            self.emit_main_function_epilogue(code_builder)?;
        } else {
            // 内部函数尾声：恢复 callee-saved，加载返回地址并跳转
            // 注意：与 AArch64 保持一致，callee 不弹出返回地址（caller 负责弹出）
            self.emit_internal_function_epilogue(code_builder)?;

            // 此时 vm_sp 指向返回地址所在的栈位置
            // 使用 RCX 作为临时寄存器加载返回地址（不能和 vm_sp 一样用 R10）
            let vm_sp: u8 = 10; // R10 = 虚拟栈指针
            let tmp_reg: u8 = 1;  // RCX = 临时寄存器
            // 先保存返回值（RAX），因为 RCX 可能被用作参数
            // 但返回值已经在 RAX 中了，RCX 可以安全使用
            self.emit_mov_reg_mem(code_builder, tmp_reg, vm_sp, 0);
            // 不弹出返回地址！caller 的 lower_call 会负责 add vm_sp, 16
            // 跳转到返回地址
            self.emit_jmp_reg(code_builder, tmp_reg);
        }

        Ok(())
    }

    /// 编译 LoadGlobal 指令 - 从 runtime 全局数据区加载值
    /// 生成: movabs rax, <global_addr>  (占位，AOT 修补)
    ///       mov dst, rax
    ///       mov dst, [dst]              (从地址加载值)
    fn compile_load_global(
        &self,
        dst: &Register,
        name: &str,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;

        // Wave 10: 零分配 0-arg 枚举单例（tag in 0..256）
        if let Some(tag_str) = name.strip_prefix("enum_singleton_") {
            if let Ok(tag) = tag_str.parse::<i64>() {
                if let Some(ptr) = karte_rt::zero_arg_singleton_ptr(tag) {
                    self.emit_mov_reg_imm64(code_builder, dst_reg, ptr as i64);
                    return Ok(());
                }
            }
            return Err(format!("无效的 0-arg 枚举单例全局符号: {}", name).into());
        }

        // vm_sp 是动态值（R10 寄存器），不是全局变量，需要特殊处理
        if name == "vm_sp" {
            // 直接 mov dst, R10 (vm_sp 寄存器)
            // R10 = vm_sp (x86_64 JIT 中 R10 固定为虚拟栈指针)
            self.emit_mov_reg_reg(code_builder, dst_reg, 10); // 10 = R10
            return Ok(());
        }

        // stack_top 也是动态值，等于 R12 (vstack_bottom) + 65520
        if name == "stack_top" {
            // mov dst, R12; add dst, 65520
            self.emit_mov_reg_reg(code_builder, dst_reg, 12); // R12 = vstack_bottom
            self.emit_add_reg_imm32(code_builder, dst_reg, 65520);
            return Ok(());
        }

        // 生成占位 movabs rax, <global_addr>
        let global_label = format!("__global_{}", name);
        code_builder.emit_movabs_to_rax_with_label(&global_label);
        // mov dst, rax (dst = 全局变量的地址)
        self.emit_mov_reg_reg(code_builder, dst_reg, 0);
        // mov dst, [dst] (从地址加载值)
        self.emit_mov_reg_mem(code_builder, dst_reg, dst_reg, 0);
        
        Ok(())
    }

    /// 编译 GC 寄存器保存/恢复指令
    /// gc_push_regs: 把所有 callee-saved 寄存器 dump 到虚拟栈
    /// gc_pop_regs: 从虚拟栈恢复所有 callee-saved 寄存器
    ///
    /// 保存的寄存器: RBX(3), RCX(1), RDX(2), RSI(6), RDI(7), R8(8), R9(9),
    ///              R12(12), R13(13), R14(14), R15(15) = 11 个 × 8 字节 = 88 字节
    /// 不保存: RAX(返回值), R10(vm_sp), R11(vm_fp), RBP/RSP(系统帧)
    fn compile_gc_reg_op(
        &self,
        is_push: bool,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        // 寄存器列表: [RBX, RCX, RDX, RSI, RDI, R8, R9, R12, R13, R14, R15]
        const REGS: [u8; 11] = [3, 1, 2, 6, 7, 8, 9, 12, 13, 14, 15];
        const NUM_REGS: i32 = 11;
        const FRAME_SIZE: i32 = NUM_REGS * 8; // 88

        if is_push {
            // sub r10, 88  (在虚拟栈上分配空间)
            self.emit_sub_reg_imm32(code_builder, 10, FRAME_SIZE);
            // 逐个保存寄存器
            for (i, &reg) in REGS.iter().enumerate() {
                let offset = (i as i32) * 8;
                self.emit_mov_mem_reg(code_builder, 10, offset, reg);
            }
        } else {
            // 逐个恢复寄存器
            for (i, &reg) in REGS.iter().enumerate() {
                let offset = (i as i32) * 8;
                self.emit_mov_reg_mem(code_builder, reg, 10, offset);
            }
            // add r10, 88  (释放虚拟栈空间)
            self.emit_add_reg_imm32(code_builder, 10, FRAME_SIZE);
        }

        Ok(())
    }

    fn compile_load64(
        &self,
        dst: &Register,
        addr: &Register,
        offset: i64,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let addr_reg = self.get_physical_register(addr)?;
        self.emit_mov_reg_mem(code_builder, dst_reg, addr_reg, offset as i32);
        Ok(())
    }

    fn compile_store64(
        &self,
        addr: &Register,
        offset: i64,
        src: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let addr_reg = self.get_physical_register(addr)?;

        match src {
            Operand::Register { id } => {
                let src_reg = self.get_physical_register(id)?;
                self.emit_mov_mem_reg(code_builder, addr_reg, offset as i32, src_reg);
            }
            Operand::Immediate { value } => {
                self.emit_mov_mem_imm32(code_builder, addr_reg, offset as i32, *value as i32);
            }
            Operand::Label { id } => {
                let label_name = format!("label_{}", id.0);
                code_builder.emit_movabs_to_rax_with_label(&label_name);
                self.emit_mov_mem_reg(code_builder, addr_reg, offset as i32, 0); // rax = 0
            }
            _ => {
                return Err(format!("store64指令不支持的src类型: {:?}", src).into());
            }
        }
        Ok(())
    }

    // === 位运算编译函数 ===

    fn compile_bitand(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        // 编译期常量折叠：两个都是 immediate 时直接算结果
        if let (Operand::Immediate { value: v1 }, Operand::Immediate { value: v2 }) = (src1, src2)
        {
            self.emit_mov_reg_imm64(code_builder, dst_reg, v1 & v2);
            return Ok(());
        }
        match src1 {
            Operand::Register { id } => {
                let src1_reg = self.get_physical_register(id)?;
                if dst_reg != src1_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src1_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => return Err(format!("bitand不支持的src1: {:?}", src1).into()),
        }
        match src2 {
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                // AND r64, r64: REX 0x21 ModRM — 使用 emit_rex_prefix 处理扩展寄存器
                self.emit_rex_prefix(code_builder, true, src2_reg, 0, dst_reg);
                code_builder.emit_byte(0x21);
                self.emit_modrm(code_builder, 0b11, src2_reg, dst_reg);
            }
            Operand::Immediate { value } => {
                // AND r64, imm32: REX 0x81 ModRM imm32
                self.emit_rex_prefix(code_builder, true, 0, 0, dst_reg);
                code_builder.emit_byte(0x81);
                self.emit_modrm(code_builder, 0b11, 4, dst_reg); // /4 = AND
                code_builder.emit_i32(*value as i32);
            }
            _ => return Err(format!("bitand不支持的src2: {:?}", src2).into()),
        }
        Ok(())
    }

    fn compile_bitor(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        if let (Operand::Immediate { value: v1 }, Operand::Immediate { value: v2 }) = (src1, src2)
        {
            self.emit_mov_reg_imm64(code_builder, dst_reg, v1 | v2);
            return Ok(());
        }
        match src1 {
            Operand::Register { id } => {
                let src1_reg = self.get_physical_register(id)?;
                if dst_reg != src1_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src1_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => return Err(format!("bitor不支持的src1: {:?}", src1).into()),
        }
        match src2 {
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                // OR r64, r64: REX 0x09 ModRM — 使用 emit_rex_prefix 处理扩展寄存器
                self.emit_rex_prefix(code_builder, true, src2_reg, 0, dst_reg);
                code_builder.emit_byte(0x09);
                self.emit_modrm(code_builder, 0b11, src2_reg, dst_reg);
            }
            Operand::Immediate { value } => {
                // OR r64, imm32: REX 0x81 ModRM imm32
                self.emit_rex_prefix(code_builder, true, 0, 0, dst_reg);
                code_builder.emit_byte(0x81);
                self.emit_modrm(code_builder, 0b11, 1, dst_reg); // /1 = OR
                code_builder.emit_i32(*value as i32);
            }
            _ => return Err(format!("bitor不支持的src2: {:?}", src2).into()),
        }
        Ok(())
    }

    fn compile_bitxor(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        if let (Operand::Immediate { value: v1 }, Operand::Immediate { value: v2 }) = (src1, src2)
        {
            self.emit_mov_reg_imm64(code_builder, dst_reg, v1 ^ v2);
            return Ok(());
        }
        match src1 {
            Operand::Register { id } => {
                let src1_reg = self.get_physical_register(id)?;
                if dst_reg != src1_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src1_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => return Err(format!("bitxor不支持的src1: {:?}", src1).into()),
        }
        match src2 {
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                // XOR r64, r64: REX 0x31 ModRM — 使用 emit_rex_prefix 处理扩展寄存器
                self.emit_rex_prefix(code_builder, true, src2_reg, 0, dst_reg);
                code_builder.emit_byte(0x31);
                self.emit_modrm(code_builder, 0b11, src2_reg, dst_reg);
            }
            Operand::Immediate { value } => {
                // XOR r64, imm32: REX 0x81 ModRM imm32
                self.emit_rex_prefix(code_builder, true, 0, 0, dst_reg);
                code_builder.emit_byte(0x81);
                self.emit_modrm(code_builder, 0b11, 6, dst_reg); // /6 = XOR
                code_builder.emit_i32(*value as i32);
            }
            _ => return Err(format!("bitxor不支持的src2: {:?}", src2).into()),
        }
        Ok(())
    }

    /// 编码 ModRM byte，处理扩展寄存器 (r8-r15) 的 REX.B 前缀
    /// base_modrm: 基础 ModRM byte（不含 rm 字段的低位）
    /// reg: 寄存器编号 (0-15)
    /// 返回 (rex_byte, modrm_byte)，rex_byte 为 0 表示不需要额外 REX 前缀
    fn encode_modrm_reg_extension(&self, base_modrm: u8, reg: u8) -> (u8, u8) {
        let modrm = base_modrm | (reg & 0x07);
        if reg >= 8 {
            // 需要 REX.B=1。由于外层已经有 0x48 (REX.W)，合并为 0x49 (REX.WB)
            // 返回 0x49 让调用者替换 0x48 为 0x49
            (0x49, modrm)
        } else {
            (0, modrm)
        }
    }

    fn compile_shift_left(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        if let (Operand::Immediate { value: v1 }, Operand::Immediate { value: v2 }) = (src1, src2)
        {
            self.emit_mov_reg_imm64(code_builder, dst_reg, v1 << (v2 & 63));
            return Ok(());
        }
        match src1 {
            Operand::Register { id } => {
                let src1_reg = self.get_physical_register(id)?;
                if dst_reg != src1_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src1_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => return Err(format!("shl不支持的src1: {:?}", src1).into()),
        }
        match src2 {
            Operand::Register { id } if *id == Register::Physical(1) || *id == Register::Physical(0) => {
                let src2_reg = self.get_physical_register(id)?;
                let (rex, modrm) = self.encode_modrm_reg_extension(0xE0, dst_reg);
                code_builder.emit_bytes(&[if rex != 0 { rex } else { 0x48 }, 0xD3, modrm]);
            }
            Operand::Immediate { value } => {
                let (rex, modrm) = self.encode_modrm_reg_extension(0xE0, dst_reg);
                code_builder.emit_bytes(&[if rex != 0 { rex } else { 0x48 }, 0xC1, modrm]);
                code_builder.emit_bytes(&[(*value as u8) & 0x3F]);
            }
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                if src2_reg != 1 {
                    self.emit_mov_reg_reg(code_builder, 1, src2_reg);
                }
                let (rex, modrm) = self.encode_modrm_reg_extension(0xE0, dst_reg);
                code_builder.emit_bytes(&[if rex != 0 { rex } else { 0x48 }, 0xD3, modrm]);
            }
            _ => return Err(format!("shl不支持的src2: {:?}", src2).into()),
        }
        Ok(())
    }

    fn compile_shift_right(
        &self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        if let (Operand::Immediate { value: v1 }, Operand::Immediate { value: v2 }) = (src1, src2)
        {
            // 无符号右移（逻辑右移）
            self.emit_mov_reg_imm64(code_builder, dst_reg, ((*v1 as u64) >> (*v2 as u64 & 63)) as i64);
            return Ok(());
        }
        match src1 {
            Operand::Register { id } => {
                let src1_reg = self.get_physical_register(id)?;
                if dst_reg != src1_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src1_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => return Err(format!("shr不支持的src1: {:?}", src1).into()),
        }
        match src2 {
            Operand::Immediate { value } => {
                let (rex, modrm) = self.encode_modrm_reg_extension(0xE8, dst_reg);
                code_builder.emit_bytes(&[if rex != 0 { rex } else { 0x48 }, 0xC1, modrm]);
                code_builder.emit_bytes(&[(*value as u8) & 0x3F]);
            }
            Operand::Register { id } => {
                let src2_reg = self.get_physical_register(id)?;
                if src2_reg != 1 {
                    self.emit_mov_reg_reg(code_builder, 1, src2_reg);
                }
                let (rex, modrm) = self.encode_modrm_reg_extension(0xE8, dst_reg);
                code_builder.emit_bytes(&[if rex != 0 { rex } else { 0x48 }, 0xD3, modrm]);
            }
            _ => return Err(format!("shr不支持的src2: {:?}", src2).into()),
        }
        Ok(())
    }

    fn compile_bitnot(
        &self,
        dst: &Register,
        src: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        if let Operand::Immediate { value } = src {
            self.emit_mov_reg_imm64(code_builder, dst_reg, !value);
            return Ok(());
        }
        match src {
            Operand::Register { id } => {
                let src_reg = self.get_physical_register(id)?;
                if dst_reg != src_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => return Err(format!("bitnot不支持的src: {:?}", src).into()),
        }
        // NOT r64: 0x48 0xF7 ModRM(0xD0 + reg)
        code_builder.emit_bytes(&[0x48, 0xF7, 0xD0 | dst_reg]);
        Ok(())
    }

    /// 编译整数类型转换指令（截断/零扩展/符号扩展）
    fn compile_intcast(
        &self,
        dst: &Register,
        src: &Operand,
        src_bits: u8,
        dst_bits: u8,
        signed: bool,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;

        // 将源操作数加载到目标寄存器
        match src {
            Operand::Register { id } => {
                let src_reg = self.get_physical_register(id)?;
                if dst_reg != src_reg {
                    self.emit_mov_reg_reg(code_builder, dst_reg, src_reg);
                }
            }
            Operand::Immediate { value } => {
                self.emit_mov_reg_imm64(code_builder, dst_reg, *value);
            }
            _ => return Err(format!("intcast不支持的src: {:?}", src).into()),
        }

        match (src_bits, dst_bits) {
            // 64 → 32：用 AND 掩码截断
            (64, 32) => {
                // AND r64, imm32: REX.W 0x81 /4 r imm32
                self.emit_rex_prefix(code_builder, true, 0, 0, dst_reg);
                code_builder.emit_byte(0x81);
                self.emit_modrm(code_builder, 0b11, 4, dst_reg); // /4 = AND
                code_builder.emit_i32(-1); // 0xFFFFFFFF as i32 = -1
            }
            // 64 → 16：用 AND 掩码截断
            (64, 16) => {
                self.emit_rex_prefix(code_builder, true, 0, 0, dst_reg);
                code_builder.emit_byte(0x81);
                self.emit_modrm(code_builder, 0b11, 4, dst_reg);
                code_builder.emit_i32(0xFFFF);
            }
            // 64 → 8：用 AND 掩码截断
            (64, 8) => {
                self.emit_rex_prefix(code_builder, true, 0, 0, dst_reg);
                code_builder.emit_byte(0x81);
                self.emit_modrm(code_builder, 0b11, 4, dst_reg);
                code_builder.emit_i32(0xFF);
            }
            // 32 → 64：零扩展（32位操作自动零扩展到64位）或符号扩展
            (32, 64) => {
                if signed {
                    // MOVSXD r64, r/m32: REX.W 0x63 /r
                    // 简化：通过先将值截断到32位再符号扩展
                    // 先 AND 0xFFFFFFFF 确保32位值
                    self.emit_rex_prefix(code_builder, true, 0, 0, dst_reg);
                    code_builder.emit_byte(0x63);
                    self.emit_modrm(code_builder, 0b11, dst_reg, dst_reg);
                }
                // 无符号：32位值存储在64位寄存器中已经是零扩展的
            }
            // 同位宽或不需要转换
            _ => {}
        }

        // 注意：signed 标志当前仅用于记录语义，64→N 截断都是 AND 掩码
        // 未来需要符号扩展时可根据 signed 字段生成不同的指令序列
        let _ = signed;
        Ok(())
    }

    // === Load/Store 变体 (32-bit, 8-bit) ===

    fn compile_load32(
        &self,
        dst: &Register,
        addr: &Register,
        offset: i64,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let addr_reg = self.get_physical_register(addr)?;
        // MOV r32, [addr + offset]: 使用 32-bit 操作数（自动零扩展到 64 位）
        // 0x8B ModRM(disp32) or REX prefix for extended regs
        let offset_bytes = (offset as i32).to_le_bytes();
        if dst_reg < 8 && addr_reg < 8 {
            code_builder.emit_bytes(&[
                0x8B,
                0x80 | (dst_reg << 3) | addr_reg,
            ]);
        } else {
            // REX prefix needed
            let rex = 0x48
                | if dst_reg >= 8 { 0x04 } else { 0 }
                | if addr_reg >= 8 { 0x01 } else { 0 };
            code_builder.emit_bytes(&[
                rex,
                0x8B,
                0x80 | ((dst_reg & 7) << 3) | (addr_reg & 7),
            ]);
        }
        code_builder.emit_bytes(&offset_bytes);
        Ok(())
    }

    fn compile_store32(
        &self,
        addr: &Register,
        offset: i64,
        src: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let addr_reg = self.get_physical_register(addr)?;
        match src {
            Operand::Register { id } => {
                let src_reg = self.get_physical_register(id)?;
                // MOV [addr + disp32], r32
                if src_reg < 8 && addr_reg < 8 {
                    code_builder.emit_bytes(&[
                        0x89,
                        0x80 | (src_reg << 3) | addr_reg,
                    ]);
                } else {
                    let rex = 0x48
                        | if src_reg >= 8 { 0x04 } else { 0 }
                        | if addr_reg >= 8 { 0x01 } else { 0 };
                    code_builder.emit_bytes(&[
                        rex,
                        0x89,
                        0x80 | ((src_reg & 7) << 3) | (addr_reg & 7),
                    ]);
                }
                code_builder.emit_i32(offset as i32);
            }
            Operand::Immediate { value } => {
                // MOV [addr + disp32], imm32
                if addr_reg < 8 {
                    code_builder.emit_bytes(&[0xC7, 0x80 | addr_reg]);
                } else {
                    code_builder.emit_bytes(&[0x41, 0xC7, 0x80 | (addr_reg & 7)]);
                }
                code_builder.emit_i32(offset as i32);
                code_builder.emit_i32(*value as i32);
            }
            _ => return Err(format!("store32不支持的src: {:?}", src).into()),
        }
        Ok(())
    }

    fn compile_load8(
        &self,
        dst: &Register,
        addr: &Register,
        offset: i64,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let addr_reg = self.get_physical_register(addr)?;
        // MOVZX r64, byte [addr + disp32]: 0x0F 0xB6 ModRM
        let offset_bytes = (offset as i32).to_le_bytes();
        if dst_reg < 8 && addr_reg < 8 {
            code_builder.emit_bytes(&[
                0x0F, 0xB6,
                0x80 | (dst_reg << 3) | addr_reg,
            ]);
        } else {
            let rex = 0x48
                | if dst_reg >= 8 { 0x04 } else { 0 }
                | if addr_reg >= 8 { 0x01 } else { 0 };
            code_builder.emit_bytes(&[
                rex, 0x0F, 0xB6,
                0x80 | ((dst_reg & 7) << 3) | (addr_reg & 7),
            ]);
        }
        code_builder.emit_bytes(&offset_bytes);
        Ok(())
    }

    fn compile_store8(
        &self,
        addr: &Register,
        offset: i64,
        src: &Operand,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let addr_reg = self.get_physical_register(addr)?;
        match src {
            Operand::Register { id } => {
                let src_reg = self.get_physical_register(id)?;
                // MOV byte [addr + disp32], r8
                // x86_64: SPL/BPL/SIL/DIL (reg 4-7) 需要 REX prefix
                // 没有 REX 时 reg 4-7 是 AH/CH/DH/BH，有 REX 时是 SPL/BPL/SIL/DIL
                let need_rex = src_reg >= 4 || addr_reg >= 8 || src_reg >= 8;
                if need_rex {
                    let rex = 0x40  // REX base (不需要 REX.W，byte 操作)
                        | if src_reg >= 8 { 0x04 } else { 0 }
                        | if addr_reg >= 8 { 0x01 } else { 0 };
                    code_builder.emit_bytes(&[
                        rex,
                        0x88,
                        0x80 | ((src_reg & 7) << 3) | (addr_reg & 7),
                    ]);
                } else {
                    code_builder.emit_bytes(&[
                        0x88,
                        0x80 | (src_reg << 3) | addr_reg,
                    ]);
                }
                code_builder.emit_i32(offset as i32);
            }
            Operand::Immediate { value } => {
                // MOV byte [addr + disp32], imm8
                if addr_reg < 8 {
                    code_builder.emit_bytes(&[0xC6, 0x80 | addr_reg]);
                } else {
                    code_builder.emit_bytes(&[0x41, 0xC6, 0x80 | (addr_reg & 7)]);
                }
                code_builder.emit_i32(offset as i32);
                code_builder.emit_bytes(&[(*value as u8) & 0xFF]);
            }
            _ => return Err(format!("store8不支持的src: {:?}", src).into()),
        }
        Ok(())
    }

    // ========================================================================
    // Runtime 委托函数：全部使用 JitCompiler trait 的 default method 实现
    // （alloc/free/retain/release/safepoint/string_*/print_*/to_string）
    // 这些函数的逻辑在所有平台完全相同：构造 RuntimeCall → emit_runtime_call
    //
    // emit_runtime_call 的实现在 impl JitCompiler for X86Compiler 块中
    // ========================================================================
}

// ============================================================================
// 函数序言和尾声
// ============================================================================
impl X86Compiler {
    /// 判断是否为入口函数（使用统一的 jit_utils 版本）
    fn is_entry_function(&self, name: &str, program: &LirProgram) -> bool {
        jit_utils::is_entry_function(name, program)
    }

    /// 获取当前函数使用的 callee-saved 寄存器（使用映射后的编号）
    fn get_callee_saved_registers(&self) -> Vec<u8> {
        let cc = CallingConvention::standard();
        self.current_function_used_regs
            .iter()
            .filter(|&&reg| {
                cc.is_callee_saved(reg)
                && reg != cc.stack_pointer  // RSP 特殊处理
                && reg != cc.frame_pointer  // RBP 特殊处理
            })
            .map(|&reg| self.map_register(reg))
            .collect()
    }

    /// 生成主函数序言
    fn emit_main_function_prologue(&self, code_builder: &mut CodeBuilder) -> crate::Result<()> {
        // x86-64 System V ABI 入口:
        // 参数通过 RDI(7), RSI(6) 传递
        // RDI = 虚拟栈顶地址, RSI = 虚拟栈底地址
        //
        // 虚拟栈架构（与 AArch64 设计相同）：
        // 1. 保存 callee-saved 到系统栈
        // 2. 将虚拟栈参数移动到虚拟栈指针寄存器
        // 3. 在虚拟栈上保存系统 RSP
        // 4. 为返回值槽分配空间

        let vm_sp: u8 = 10; // R10 = 虚拟栈指针 (Physical(10))
        let vm_fp: u8 = 11; // R11 = 虚拟帧指针 (Physical(11))

        // 保存 callee-saved 寄存器到系统栈
        // RBX(3), RBP(5), R12(12), R13(13), R14(14), R15(15)
        // 注意：必须保存 RBP 因为 System V ABI 要求
        //
        // 栈对齐计算：
        //   入口时 RSP % 16 == 8（caller 的 CALL 压入 8 字节返回地址）
        //   push rbx → RSP -= 8 → RSP % 16 == 0
        //   push rbp → RSP -= 8 → RSP % 16 == 8
        //   sub rsp, N → 需要 N % 16 == 8 才能使最终 RSP % 16 == 0
        //   所以 sub rsp, 40（总调整量 = 8+8+40 = 56，56%16 == 8 ✓）
        // push rbx
        code_builder.emit_byte(0x53);
        // push rbp
        code_builder.emit_byte(0x55);
        // 使用 sub rsp 预留空间保存 R12-R15（32 字节数据 + 8 字节对齐填充）
        self.emit_sub_reg_imm32(code_builder, 4, 40); // RSP -= 40
        // mov [rsp+0], r12
        self.emit_mov_mem_reg(code_builder, 4, 0, 12);
        // mov [rsp+8], r13
        self.emit_mov_mem_reg(code_builder, 4, 8, 13);
        // mov [rsp+16], r14
        self.emit_mov_mem_reg(code_builder, 4, 16, 14);
        // mov [rsp+24], r15
        self.emit_mov_mem_reg(code_builder, 4, 24, 15);

        // 将虚拟栈参数移动到虚拟栈寄存器
        // RDI(7) → R10(虚拟SP), RSI(6) → R11(虚拟FP)
        self.emit_mov_reg_reg(code_builder, vm_sp, 7); // R10 = RDI (虚拟栈顶)
        self.emit_mov_reg_reg(code_builder, vm_fp, 6); // R11 = RSI (虚拟栈底)

        // 在虚拟栈上保存系统 RSP
        // sub vm_sp, 16 (虚拟栈分配16字节)
        self.emit_sub_reg_imm32(code_builder, vm_sp, 16);
        // mov [vm_sp+0], rsp (保存系统SP)
        // 注意：这里需要用当前的硬件RSP值
        // lea rax, [rsp + 0] → mov [vm_sp], rax
        self.emit_mov_reg_reg(code_builder, 0, 4); // RAX = RSP
        self.emit_mov_mem_reg(code_builder, vm_sp, 0, 0); // [vm_sp+0] = RSP
        // mov [vm_sp+8], 0 (保留，16字节对齐)
        self.emit_mov_mem_imm32(code_builder, vm_sp, 8, 0);

        // 为返回值槽分配空间
        // sub vm_sp, 16
        self.emit_sub_reg_imm32(code_builder, vm_sp, 16);
        // mov [vm_sp+0], rax (返回值槽指针，暂时用0占位)
        self.emit_mov_mem_imm32(code_builder, vm_sp, 0, 0);
        self.emit_mov_mem_imm32(code_builder, vm_sp, 8, 0);

        // 设置帧指针：vm_fp = vm_sp + frame_size
        // StackFrameLayoutPass 使用 FP + 负偏移量访问栈槽
        // 分配栈帧空间后设置 FP，使得 FP - 8, FP - 16 等位于已分配区域
        if self.current_stack_frame_size > 0 {
            self.emit_sub_reg_imm32(code_builder, vm_sp, self.current_stack_frame_size as i32);
            self.emit_mov_reg_reg(code_builder, vm_fp, vm_sp);
            self.emit_add_reg_imm32(code_builder, vm_fp, self.current_stack_frame_size as i32);
        } else {
            self.emit_mov_reg_reg(code_builder, vm_fp, vm_sp);
        }

        if self.debug_mode {
            log::debug!("x86_64: 主函数序言生成完成");
        }

        Ok(())
    }

    /// 生成 One-shot Fiber body 入口序言（由 `karte_rt_fiber_create` 按 System V C ABI 调用，RDI = arg）
    fn emit_fiber_entry_prologue(&self, code_builder: &mut CodeBuilder) -> crate::Result<()> {
        let vm_sp: u8 = 10; // R10
        let vm_fp: u8 = 11; // R11

        // 1. 保存 RBP 与 callee-saved 寄存器（保持 16 字节对齐）
        self.emit_push(code_builder, 5); // push rbp
        self.emit_mov_reg_reg(code_builder, 5, 4); // mov rbp, rsp
        let callee_saved = self.get_callee_saved_registers();
        for &reg in &callee_saved {
            self.emit_push(code_builder, reg);
        }
        if callee_saved.len() % 2 != 0 {
            self.emit_sub_reg_imm32(code_builder, 4, 8);
        }

        // 2. 在当前硬件 RSP 处建立 Fiber 专属虚拟栈（RDI 保持 arg0，匹配 Karte 参数 0 约定）
        self.emit_mov_reg_reg(code_builder, vm_sp, 4); // R10 = RSP
        self.emit_sub_reg_imm32(code_builder, vm_sp, 16);
        self.emit_mov_reg_reg(code_builder, 0, 4); // RAX = original RSP
        self.emit_mov_mem_reg(code_builder, vm_sp, 0, 0); // [vm_sp+0] = original RSP
        self.emit_mov_mem_imm32(code_builder, vm_sp, 8, 0);

        // 3. 硬件 RSP 下移 32KB，留出高 32KB 给 Fiber 虚拟栈
        self.emit_sub_reg_imm32(code_builder, 4, 32768);

        // 4. 匹配 main epilogue 的 16 字节返回槽占位，设置 vm_fp = vm_sp
        self.emit_sub_reg_imm32(code_builder, vm_sp, 16);
        self.emit_mov_mem_imm32(code_builder, vm_sp, 0, 0);
        self.emit_mov_mem_imm32(code_builder, vm_sp, 8, 0);
        self.emit_mov_reg_reg(code_builder, vm_fp, vm_sp);

        Ok(())
    }

    // ==================== x86_64 硬件 SSE2 IEEE-754 浮点编译方法（基本块级 XMM 缓存） ====================

    fn ensure_operand_in_xmm(
        &mut self,
        op: &Operand,
        is_f32: bool,
        scratch_xmm: u8,
        pinned: &[u8],
        cb: &mut CodeBuilder,
    ) -> crate::Result<u8> {
        match op {
            Operand::Register { id } => {
                let gpr = self.get_physical_register(id)?;
                if let Some(slot) = &mut self.xmm_cache.slots[gpr as usize] {
                    if slot.is_f32 == is_f32 {
                        let xmm = slot.xmm;
                        let now = self.xmm_cache.tick();
                        if let Some(s) = &mut self.xmm_cache.slots[gpr as usize] {
                            s.last_use = now;
                        }
                        return Ok(xmm);
                    }
                    self.xmm_cache.flush_gpr(gpr, cb);
                    self.xmm_cache.invalidate_gpr(gpr);
                }
                let xmm = self.xmm_cache.alloc_xmm_for_gpr(gpr, is_f32, false, pinned, cb);
                X86XmmCache::emit_movq_gpr_to_xmm(xmm, gpr, is_f32, cb);
                Ok(xmm)
            }
            Operand::Immediate { value } => {
                // 使用 RAX(0) 暂存立即数，先确保 RAX 不在 dirty XMM 中
                self.xmm_cache.flush_gpr(0, cb);
                self.xmm_cache.invalidate_gpr(0);
                self.emit_mov_reg_imm64(cb, 0, *value);
                X86XmmCache::emit_movq_gpr_to_xmm(scratch_xmm, 0, is_f32, cb);
                Ok(scratch_xmm)
            }
            _ => Err(format!("x86_64 浮点指令不支持的操作数: {:?}", op).into()),
        }
    }

    fn emit_sse_op_xmm_xmm(opcode: u8, dst_xmm: u8, src_xmm: u8, is_f32: bool, cb: &mut CodeBuilder) {
        cb.emit_byte(if is_f32 { 0xF3 } else { 0xF2 });
        if dst_xmm >= 8 || src_xmm >= 8 {
            let rex = 0x40
                | if dst_xmm >= 8 { 0x04 } else { 0 }
                | if src_xmm >= 8 { 0x01 } else { 0 };
            cb.emit_byte(rex);
        }
        cb.emit_bytes(&[0x0F, opcode, 0xC0 | ((dst_xmm & 7) << 3) | (src_xmm & 7)]);
    }

    fn emit_ucomi_xmm_xmm(lhs_xmm: u8, rhs_xmm: u8, is_f32: bool, cb: &mut CodeBuilder) {
        if !is_f32 {
            cb.emit_byte(0x66);
        }
        if lhs_xmm >= 8 || rhs_xmm >= 8 {
            let rex = 0x40
                | if lhs_xmm >= 8 { 0x04 } else { 0 }
                | if rhs_xmm >= 8 { 0x01 } else { 0 };
            cb.emit_byte(rex);
        }
        cb.emit_bytes(&[0x0F, 0x2E, 0xC0 | ((lhs_xmm & 7) << 3) | (rhs_xmm & 7)]);
    }

    fn compile_float_binop(
        &mut self,
        dst: &Register,
        src1: &Operand,
        src2: &Operand,
        is_f32: bool,
        opcode: u8,
        cb: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let x1 = self.ensure_operand_in_xmm(src1, is_f32, 14, &[], cb)?;
        let x2 = self.ensure_operand_in_xmm(src2, is_f32, 15, &[x1], cb)?;
        let dst_xmm = self.xmm_cache.alloc_xmm_for_gpr(dst_reg, is_f32, true, &[x1, x2], cb);
        if dst_xmm == x2 && x1 != x2 {
            X86XmmCache::emit_movsd_xmm_to_xmm(14, x1, is_f32, cb);
            Self::emit_sse_op_xmm_xmm(opcode, 14, x2, is_f32, cb);
            X86XmmCache::emit_movsd_xmm_to_xmm(dst_xmm, 14, is_f32, cb);
        } else {
            X86XmmCache::emit_movsd_xmm_to_xmm(dst_xmm, x1, is_f32, cb);
            Self::emit_sse_op_xmm_xmm(opcode, dst_xmm, x2, is_f32, cb);
        }
        Ok(())
    }

    fn compile_float_neg(
        &mut self,
        dst: &Register,
        src: &Operand,
        is_f32: bool,
        cb: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let x_src = self.ensure_operand_in_xmm(src, is_f32, 15, &[], cb)?;
        let dst_xmm = self.xmm_cache.alloc_xmm_for_gpr(dst_reg, is_f32, true, &[x_src], cb);
        cb.emit_bytes(&[0x66, 0x45, 0x0F, 0x57, 0xF6]); // xorpd xmm14, xmm14
        Self::emit_sse_op_xmm_xmm(0x5C, 14, x_src, is_f32, cb);
        X86XmmCache::emit_movsd_xmm_to_xmm(dst_xmm, 14, is_f32, cb);
        Ok(())
    }

    fn compile_float_sqrt(
        &mut self,
        dst: &Register,
        src: &Operand,
        is_f32: bool,
        cb: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let x_src = self.ensure_operand_in_xmm(src, is_f32, 14, &[], cb)?;
        let dst_xmm = self.xmm_cache.alloc_xmm_for_gpr(dst_reg, is_f32, true, &[x_src], cb);
        Self::emit_sse_op_xmm_xmm(0x51, dst_xmm, x_src, is_f32, cb);
        Ok(())
    }

    fn compile_float_compare_set(
        &mut self,
        dst: &Register,
        condition: &ComparisonCondition,
        src1: &Operand,
        src2: &Operand,
        is_f32: bool,
        cb: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let x1 = self.ensure_operand_in_xmm(src1, is_f32, 14, &[], cb)?;
        let x2 = self.ensure_operand_in_xmm(src2, is_f32, 15, &[x1], cb)?;
        self.xmm_cache.invalidate_gpr(dst_reg);
        Self::emit_ucomi_xmm_xmm(x1, x2, is_f32, cb);
        self.emit_mov_reg_imm64(cb, dst_reg, 0);
        let emit_setcc = |cb: &mut CodeBuilder, cc: u8, reg: u8| {
            if reg >= 4 {
                cb.emit_byte(0x40 | if reg >= 8 { 0x01 } else { 0 });
            }
            cb.emit_bytes(&[0x0F, cc, 0xC0 | (reg & 7)]);
        };
        match condition {
            ComparisonCondition::GreaterThan => emit_setcc(cb, 0x97, dst_reg),
            ComparisonCondition::GreaterEqual => emit_setcc(cb, 0x93, dst_reg),
            ComparisonCondition::LessThan => {
                Self::emit_ucomi_xmm_xmm(x2, x1, is_f32, cb);
                emit_setcc(cb, 0x97, dst_reg);
            }
            ComparisonCondition::LessEqual => {
                Self::emit_ucomi_xmm_xmm(x2, x1, is_f32, cb);
                emit_setcc(cb, 0x93, dst_reg);
            }
            ComparisonCondition::Equal => {
                emit_setcc(cb, 0x94, dst_reg);
                cb.emit_bytes(&[0x7B, 0x03]);
                let rex = 0x48
                    | if dst_reg >= 8 { 0x04 } else { 0 }
                    | if dst_reg >= 8 { 0x01 } else { 0 };
                cb.emit_bytes(&[rex, 0x31, 0xC0 | ((dst_reg & 7) << 3) | (dst_reg & 7)]);
            }
            ComparisonCondition::NotEqual => {
                emit_setcc(cb, 0x95, dst_reg);
                cb.emit_bytes(&[0x7B, 0x04]);
                cb.emit_bytes(&[
                    0x48 | if dst_reg >= 8 { 0x01 } else { 0 },
                    0x83,
                    0xC8 | (dst_reg & 7),
                    0x01,
                ]);
            }
        }
        Ok(())
    }

    fn compile_float_branch(
        &mut self,
        condition: &ComparisonCondition,
        negate: bool,
        src1: &Operand,
        src2: &Operand,
        target: &karte_lir::LabelId,
        is_f32: bool,
        cb: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let label_name = format!("label_{}", target.0);
        let x1 = self.ensure_operand_in_xmm(src1, is_f32, 14, &[], cb)?;
        let x2 = self.ensure_operand_in_xmm(src2, is_f32, 15, &[x1], cb)?;
        self.xmm_cache.flush_all(cb);
        let swap = matches!(
            condition,
            ComparisonCondition::LessThan | ComparisonCondition::LessEqual
        );
        if swap {
            Self::emit_ucomi_xmm_xmm(x2, x1, is_f32, cb);
        } else {
            Self::emit_ucomi_xmm_xmm(x1, x2, is_f32, cb);
        }

        match (condition, negate) {
            (ComparisonCondition::GreaterThan, false)
            | (ComparisonCondition::LessThan, false) => {
                cb.emit_jump(JumpType::ConditionalUnsignedHigher, &label_name);
            }
            (ComparisonCondition::GreaterEqual, false)
            | (ComparisonCondition::LessEqual, false) => {
                cb.emit_jump(JumpType::ConditionalPlus, &label_name);
            }
            (ComparisonCondition::GreaterThan, true)
            | (ComparisonCondition::LessThan, true) => {
                cb.emit_jump(JumpType::ConditionalUnsignedLowerSame, &label_name);
            }
            (ComparisonCondition::GreaterEqual, true)
            | (ComparisonCondition::LessEqual, true) => {
                cb.emit_jump(JumpType::ConditionalMinus, &label_name);
            }
            (ComparisonCondition::Equal, false) | (ComparisonCondition::NotEqual, true) => {
                cb.emit_bytes(&[0x7A, 0x06]);
                cb.emit_jump(JumpType::ConditionalEqual, &label_name);
            }
            (ComparisonCondition::NotEqual, false) | (ComparisonCondition::Equal, true) => {
                cb.emit_jump(JumpType::ConditionalNotEqual, &label_name);
                cb.emit_bytes(&[0x7B, 0x05]);
                cb.emit_jump(JumpType::Unconditional, &label_name);
            }
        }
        Ok(())
    }

    fn compile_int_to_float(
        &mut self,
        dst: &Register,
        src: &Operand,
        to_f32: bool,
        cb: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let gpr = match src {
            Operand::Register { id } => {
                let r = self.get_physical_register(id)?;
                self.xmm_cache.flush_gpr(r, cb);
                r
            }
            Operand::Immediate { value } => {
                self.xmm_cache.flush_gpr(0, cb);
                self.xmm_cache.invalidate_gpr(0);
                self.emit_mov_reg_imm64(cb, 0, *value);
                0
            }
            _ => return Err(format!("x86_64 IntToFloat 不支持的操作数: {:?}", src).into()),
        };
        let dst_xmm = self.xmm_cache.alloc_xmm_for_gpr(dst_reg, to_f32, true, &[], cb);
        cb.emit_byte(if to_f32 { 0xF3 } else { 0xF2 });
        let rex = 0x48
            | if dst_xmm >= 8 { 0x04 } else { 0 }
            | if gpr >= 8 { 0x01 } else { 0 };
        cb.emit_byte(rex);
        cb.emit_bytes(&[0x0F, 0x2A, 0xC0 | ((dst_xmm & 7) << 3) | (gpr & 7)]);
        Ok(())
    }

    fn compile_float_to_int(
        &mut self,
        dst: &Register,
        src: &Operand,
        from_f32: bool,
        cb: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let x_src = self.ensure_operand_in_xmm(src, from_f32, 14, &[], cb)?;
        self.xmm_cache.invalidate_gpr(dst_reg);
        cb.emit_byte(if from_f32 { 0xF3 } else { 0xF2 });
        let rex = 0x48
            | if dst_reg >= 8 { 0x04 } else { 0 }
            | if x_src >= 8 { 0x01 } else { 0 };
        cb.emit_byte(rex);
        cb.emit_bytes(&[0x0F, 0x2C, 0xC0 | ((dst_reg & 7) << 3) | (x_src & 7)]);
        Ok(())
    }

    fn compile_float_cast(
        &mut self,
        dst: &Register,
        src: &Operand,
        from_f32: bool,
        to_f32: bool,
        cb: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let dst_reg = self.get_physical_register(dst)?;
        let x_src = self.ensure_operand_in_xmm(src, from_f32, 14, &[], cb)?;
        let dst_xmm = self.xmm_cache.alloc_xmm_for_gpr(dst_reg, to_f32, true, &[x_src], cb);
        if from_f32 == to_f32 {
            X86XmmCache::emit_movsd_xmm_to_xmm(dst_xmm, x_src, to_f32, cb);
            return Ok(());
        }
        Self::emit_sse_op_xmm_xmm(0x5A, dst_xmm, x_src, from_f32, cb);
        Ok(())
    }

    /// 生成内部函数序言（用于虚拟机内部函数调用）
    fn emit_internal_function_prologue(&self, code_builder: &mut CodeBuilder) -> crate::Result<()> {
        // 内部函数使用虚拟栈，保存 callee-saved 到虚拟栈
        let vm_sp: u8 = 10; // R10 = 虚拟栈指针
        let vm_fp: u8 = 11; // R11 = 虚拟帧指针
        let tmp: u8 = 0;    // RAX = 临时寄存器

        // 保存旧 vm_sp 值到临时寄存器
        self.emit_mov_reg_reg(code_builder, tmp, vm_sp);

        // 在虚拟栈上分配空间保存 FP 和 SP
        // sub vm_sp, 16
        self.emit_sub_reg_imm32(code_builder, vm_sp, 16);
        // mov [vm_sp + 8], vm_fp (保存帧指针)
        self.emit_mov_mem_reg(code_builder, vm_sp, 8, vm_fp);
        // mov [vm_sp + 0], tmp (保存旧的 SP)
        self.emit_mov_mem_reg(code_builder, vm_sp, 0, tmp);

        // 保存 callee-saved 寄存器（映射后）
        // 在 x86_64 上，callee-saved: RBX(3), R12(12), R13(13), R14(14), R15(15)
        // RSP(4) 和 RBP(5) 不需要保存（它们映射到 R10/R11，已经在上面保存了）
        let callee_saved = self.get_callee_saved_registers();
        for &reg in &callee_saved {
            self.emit_sub_reg_imm32(code_builder, vm_sp, 16);
            self.emit_mov_mem_reg(code_builder, vm_sp, 0, reg);
        }

        if self.debug_mode {
            log::debug!("x86_64: 内部函数序言保存了 {} 个 callee-saved 寄存器", callee_saved.len());
        }

        // 分配栈帧空间（用于 StackFrameLayoutPass 的 FP + 负偏移量访问）
        // StackFrameLayoutPass 生成 Add dst, FP, -offset 指令
        // 我们需要确保 FP - offset 位于虚拟栈的已分配区域，不会与函数调用的 push 冲突
        if self.current_stack_frame_size > 0 {
            self.emit_sub_reg_imm32(code_builder, vm_sp, self.current_stack_frame_size as i32);
        }

        // 设置帧指针：vm_fp = vm_sp + frame_size
        // 这样 FP - 8, FP - 16 等地址位于已分配的栈帧区域，不会被后续的 push 覆盖
        if self.current_stack_frame_size > 0 {
            self.emit_mov_reg_reg(code_builder, vm_fp, vm_sp);
            self.emit_add_reg_imm32(code_builder, vm_fp, self.current_stack_frame_size as i32);
        } else {
            self.emit_mov_reg_reg(code_builder, vm_fp, vm_sp);
        }

        Ok(())
    }

    /// 生成内部函数尾声
    fn emit_internal_function_epilogue(&self, code_builder: &mut CodeBuilder) -> crate::Result<()> {
        let vm_sp: u8 = 10; // R10 = 虚拟栈指针
        let tmp: u8 = 1;    // RCX = 临时寄存器

        // 内部函数的虚拟栈布局（从高地址到低地址）：
        //   [old_sp, old_fp]     ← prologue 保存
        //   [callee-saved]       ← prologue 保存
        //   ← vm_sp = vm_fp 在这里（prologue 后的位置）
        //   [帧空间]             ← LIR Sub/Add vm_sp, N 管理（LIR 自行恢复）
        //   ← vm_sp 当前位置（LIR 已恢复）
        //
        // LIR 指令中有配对的 Sub/Add vm_sp，Return 时 vm_sp 回到 prologue 后位置。
        // epilogue 直接恢复 callee-saved 和 old_sp/old_fp。

        // 恢复 callee-saved 寄存器（逆序）
        let callee_saved = self.get_callee_saved_registers();
        for &reg in callee_saved.iter().rev() {
            self.emit_mov_reg_mem(code_builder, reg, vm_sp, 0);
            self.emit_add_reg_imm32(code_builder, vm_sp, 16);
        }

        // 恢复 FP 和 SP
        self.emit_mov_reg_mem(code_builder, tmp, vm_sp, 8); // tmp = old_fp
        self.emit_mov_reg_mem(code_builder, vm_sp, vm_sp, 0); // vm_sp = old_sp
        self.emit_mov_reg_reg(code_builder, 11, tmp); // vm_fp(R11) = old_fp

        Ok(())
    }

    /// 生成主函数尾声（恢复系统栈并返回）
    fn emit_main_function_epilogue(&self, code_builder: &mut CodeBuilder) -> crate::Result<()> {
        let vm_sp: u8 = 10; // R10 = 虚拟栈指针

        // main 函数的虚拟栈布局（从高地址到低地址）：
        //   [系统RSP, 0]            ← prologue 保存，epilogue 目标位置
        //   [返回值槽, 16字节]      ← prologue 分配
        //   [栈帧空间, N字节]       ← LIR 的 Sub/Add vm_sp 管理（LIR 自行恢复）
        //   ← vm_sp 当前位置（LIR 已恢复帧空间）
        //
        // 注意：LIR 指令中有 Sub vm_sp, N 和对应的 Add vm_sp, N，
        // 所以到 Return 时 vm_sp 已经回到了返回值槽位置。
        // main epilogue 只需跳过返回值槽即可到达系统RSP保存位置。

        // 1. 弹出返回值槽
        self.emit_add_reg_imm32(code_builder, vm_sp, 16);

        // 2. 现在 vm_sp 指向保存系统 RSP 的位置
        self.emit_mov_mem_reg(code_builder, 4, 32, 0); // [rsp+32] = RAX (保存返回值)

        // 3. 从虚拟栈恢复系统 RSP
        self.emit_mov_reg_mem(code_builder, 1, vm_sp, 0); // RCX = [vm_sp+0] = 系统RSP
        self.emit_mov_reg_reg(code_builder, 4, 1); // RSP = RCX

        // 4. 恢复所有 callee-saved 寄存器（从系统栈）
        self.emit_mov_reg_mem(code_builder, 15, 4, 24); // R15 = [rsp+24]
        self.emit_mov_reg_mem(code_builder, 14, 4, 16); // R14 = [rsp+16]
        self.emit_mov_reg_mem(code_builder, 13, 4, 8);  // R13 = [rsp+8]
        self.emit_mov_reg_mem(code_builder, 12, 4, 0);  // R12 = [rsp+0]

        // 5. 从 padding 区域读回返回值
        self.emit_mov_reg_mem(code_builder, 0, 4, 32); // RAX = [rsp+32]

        // 6. 释放 sub rsp, 40 的空间
        self.emit_add_reg_imm32(code_builder, 4, 40);

        // 7. pop rbp
        code_builder.emit_byte(0x5D);

        // 8. pop rbx
        code_builder.emit_byte(0x5B);

        // 9. ret
        code_builder.emit_byte(0xC3);

        Ok(())
    }
}

// ============================================================================
// x86-64 指令编码
// ============================================================================
impl X86Compiler {
    /// 通过 C FFI 调用 raw_syscall6
    fn compile_syscall6_impl(
        &mut self,
        dst: &Register,
        sysno: &Register, a1: &Register, a2: &Register, a3: &Register,
        a4: &Register, a5: &Register, a6: &Register,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        use crate::vm::professional_executor::jit::ffi::{RuntimeCall, RuntimeIntrinsic, RuntimeArg};
        let call = RuntimeCall {
            intrinsic: RuntimeIntrinsic::RawSyscall6,
            args: vec![
                RuntimeArg::Register(*sysno),
                RuntimeArg::Register(*a1),
                RuntimeArg::Register(*a2),
                RuntimeArg::Register(*a3),
                RuntimeArg::Register(*a4),
                RuntimeArg::Register(*a5),
                RuntimeArg::Register(*a6),
            ],
        };
        self.emit_runtime_call(code_builder, call, Some(dst), None)
    }

    fn emit_rex_prefix(&self, code_builder: &mut CodeBuilder, w: bool, r: u8, x: u8, b: u8) {
        let rex = 0x40
            | (if w { 0x08 } else { 0x00 })
            | ((r & 0x08) >> 1)
            | ((x & 0x08) >> 2)
            | ((b & 0x08) >> 3);
        code_builder.emit_byte(rex);
    }

    fn emit_modrm(&self, code_builder: &mut CodeBuilder, mode: u8, reg: u8, rm: u8) {
        let modrm = (mode << 6) | ((reg & 0x07) << 3) | (rm & 0x07);
        code_builder.emit_byte(modrm);
    }


    /// push reg (64位)
    fn emit_push(&self, code_builder: &mut CodeBuilder, reg: u8) {
        if reg >= 8 {
            code_builder.emit_byte(0x41); // REX.B for R8-R15
        }
        code_builder.emit_byte(0x50 + (reg & 0x07));
    }

    /// pop reg (64位)
    fn emit_pop(&self, code_builder: &mut CodeBuilder, reg: u8) {
        if reg >= 8 {
            code_builder.emit_byte(0x41); // REX.B for R8-R15
        }
        code_builder.emit_byte(0x58 + (reg & 0x07));
    }

    /// mov reg, reg (64位)
    fn emit_mov_reg_reg(&self, code_builder: &mut CodeBuilder, dst: u8, src: u8) {
        self.emit_rex_prefix(code_builder, true, src, 0, dst);
        code_builder.emit_byte(0x89);
        self.emit_modrm(code_builder, 0b11, src, dst);
    }

    /// mov reg, imm64
    fn emit_mov_reg_imm64(&self, code_builder: &mut CodeBuilder, dst: u8, imm: i64) {
        self.emit_rex_prefix(code_builder, true, 0, 0, dst);
        code_builder.emit_byte(0xB8 + (dst & 0x07));
        code_builder.emit_i64(imm);
    }

    /// mov reg, [reg + offset] (64位)
    fn emit_mov_reg_mem(&self, code_builder: &mut CodeBuilder, dst: u8, base: u8, offset: i32) {
        // 如果 base 是 RSP(4) 或 R12(12)，需要 SIB 字节
        let base_low = base & 0x07;
        let needs_sib = base_low == 4; // RSP/R12 的低3位是 100

        self.emit_rex_prefix(code_builder, true, dst, 0, base);
        code_builder.emit_byte(0x8B); // MOV r64, r/m64

        if needs_sib {
            if offset == 0 {
                self.emit_modrm(code_builder, 0b00, dst, 4); // r/m=100 means SIB follows
                code_builder.emit_byte(0x24); // SIB: scale=00, index=100(none), base=100(RSP)
            } else if (-128..=127).contains(&offset) {
                self.emit_modrm(code_builder, 0b01, dst, 4);
                code_builder.emit_byte(0x24); // SIB
                code_builder.emit_byte(offset as u8);
            } else {
                self.emit_modrm(code_builder, 0b10, dst, 4);
                code_builder.emit_byte(0x24); // SIB
                code_builder.emit_i32(offset);
            }
        } else if base_low == 5 {
            // RBP/R13: 即使 offset=0 也需要 mod=01 + disp8=0
            if offset == 0 {
                self.emit_modrm(code_builder, 0b01, dst, base);
                code_builder.emit_byte(0);
            } else if (-128..=127).contains(&offset) {
                self.emit_modrm(code_builder, 0b01, dst, base);
                code_builder.emit_byte(offset as u8);
            } else {
                self.emit_modrm(code_builder, 0b10, dst, base);
                code_builder.emit_i32(offset);
            }
        } else {
            if offset == 0 {
                self.emit_modrm(code_builder, 0b00, dst, base);
            } else if (-128..=127).contains(&offset) {
                self.emit_modrm(code_builder, 0b01, dst, base);
                code_builder.emit_byte(offset as u8);
            } else {
                self.emit_modrm(code_builder, 0b10, dst, base);
                code_builder.emit_i32(offset);
            }
        }
    }

    /// mov [reg + offset], reg (64位)
    fn emit_mov_mem_reg(&self, code_builder: &mut CodeBuilder, base: u8, offset: i32, src: u8) {
        let base_low = base & 0x07;
        let needs_sib = base_low == 4;

        self.emit_rex_prefix(code_builder, true, src, 0, base);
        code_builder.emit_byte(0x89); // MOV r/m64, r64

        if needs_sib {
            if offset == 0 {
                self.emit_modrm(code_builder, 0b00, src, 4);
                code_builder.emit_byte(0x24);
            } else if (-128..=127).contains(&offset) {
                self.emit_modrm(code_builder, 0b01, src, 4);
                code_builder.emit_byte(0x24);
                code_builder.emit_byte(offset as u8);
            } else {
                self.emit_modrm(code_builder, 0b10, src, 4);
                code_builder.emit_byte(0x24);
                code_builder.emit_i32(offset);
            }
        } else if base_low == 5 {
            if offset == 0 {
                self.emit_modrm(code_builder, 0b01, src, base);
                code_builder.emit_byte(0);
            } else if (-128..=127).contains(&offset) {
                self.emit_modrm(code_builder, 0b01, src, base);
                code_builder.emit_byte(offset as u8);
            } else {
                self.emit_modrm(code_builder, 0b10, src, base);
                code_builder.emit_i32(offset);
            }
        } else {
            if offset == 0 {
                self.emit_modrm(code_builder, 0b00, src, base);
            } else if (-128..=127).contains(&offset) {
                self.emit_modrm(code_builder, 0b01, src, base);
                code_builder.emit_byte(offset as u8);
            } else {
                self.emit_modrm(code_builder, 0b10, src, base);
                code_builder.emit_i32(offset);
            }
        }
    }

    /// mov [reg + offset], imm32
    fn emit_mov_mem_imm32(&self, code_builder: &mut CodeBuilder, base: u8, offset: i32, imm: i32) {
        let base_low = base & 0x07;
        let needs_sib = base_low == 4;

        self.emit_rex_prefix(code_builder, true, 0, 0, base);
        code_builder.emit_byte(0xC7);

        if needs_sib {
            if offset == 0 {
                self.emit_modrm(code_builder, 0b00, 0, 4);
                code_builder.emit_byte(0x24);
            } else if (-128..=127).contains(&offset) {
                self.emit_modrm(code_builder, 0b01, 0, 4);
                code_builder.emit_byte(0x24);
                code_builder.emit_byte(offset as u8);
            } else {
                self.emit_modrm(code_builder, 0b10, 0, 4);
                code_builder.emit_byte(0x24);
                code_builder.emit_i32(offset);
            }
        } else if base_low == 5 {
            if offset == 0 {
                self.emit_modrm(code_builder, 0b01, 0, base);
                code_builder.emit_byte(0);
            } else if (-128..=127).contains(&offset) {
                self.emit_modrm(code_builder, 0b01, 0, base);
                code_builder.emit_byte(offset as u8);
            } else {
                self.emit_modrm(code_builder, 0b10, 0, base);
                code_builder.emit_i32(offset);
            }
        } else {
            if offset == 0 {
                self.emit_modrm(code_builder, 0b00, 0, base);
            } else if (-128..=127).contains(&offset) {
                self.emit_modrm(code_builder, 0b01, 0, base);
                code_builder.emit_byte(offset as u8);
            } else {
                self.emit_modrm(code_builder, 0b10, 0, base);
                code_builder.emit_i32(offset);
            }
        }
        code_builder.emit_i32(imm);
    }

    /// mov reg, [rip + offset]
    fn emit_mov_reg_rip_rel(&self, code_builder: &mut CodeBuilder, dst: u8, offset: i32) {
        self.emit_rex_prefix(code_builder, true, dst, 0, 0);
        code_builder.emit_byte(0x8B);
        let modrm = ((dst & 0x07) << 3) | 0x05; // mod=00, reg=dst, rm=101 (RIP-relative)
        code_builder.emit_byte(modrm);
        code_builder.emit_i32(offset);
    }

    /// add reg, reg
    fn emit_add_reg_reg(&self, code_builder: &mut CodeBuilder, dst: u8, src: u8) {
        self.emit_rex_prefix(code_builder, true, src, 0, dst);
        code_builder.emit_byte(0x01);
        self.emit_modrm(code_builder, 0b11, src, dst);
    }

    /// add reg, imm32
    fn emit_add_reg_imm32(&self, code_builder: &mut CodeBuilder, dst: u8, imm: i32) {
        self.emit_rex_prefix(code_builder, true, 0, 0, dst);
        code_builder.emit_byte(0x81);
        self.emit_modrm(code_builder, 0b11, 0, dst);
        code_builder.emit_i32(imm);
    }

    /// sub reg, reg
    fn emit_sub_reg_reg(&self, code_builder: &mut CodeBuilder, dst: u8, src: u8) {
        self.emit_rex_prefix(code_builder, true, src, 0, dst);
        code_builder.emit_byte(0x29);
        self.emit_modrm(code_builder, 0b11, src, dst);
    }

    /// sub reg, imm32
    fn emit_sub_reg_imm32(&self, code_builder: &mut CodeBuilder, dst: u8, imm: i32) {
        self.emit_rex_prefix(code_builder, true, 0, 0, dst);
        code_builder.emit_byte(0x81);
        self.emit_modrm(code_builder, 0b11, 5, dst);
        code_builder.emit_i32(imm);
    }

    /// imul reg, reg
    fn emit_imul_reg_reg(&self, code_builder: &mut CodeBuilder, dst: u8, src: u8) {
        self.emit_rex_prefix(code_builder, true, dst, 0, src);
        code_builder.emit_bytes(&[0x0F, 0xAF]);
        self.emit_modrm(code_builder, 0b11, dst, src);
    }

    /// imul reg, imm32
    fn emit_imul_reg_imm32(&self, code_builder: &mut CodeBuilder, dst: u8, imm: i32) {
        self.emit_rex_prefix(code_builder, true, dst, 0, dst);
        code_builder.emit_byte(0x69);
        self.emit_modrm(code_builder, 0b11, dst, dst);
        code_builder.emit_i32(imm);
    }

    /// idiv reg (有符号除法)
    fn emit_idiv_reg(&self, code_builder: &mut CodeBuilder, src: u8) {
        self.emit_rex_prefix(code_builder, true, 0, 0, src);
        code_builder.emit_byte(0xF7);
        self.emit_modrm(code_builder, 0b11, 7, src); // /7 = IDIV
    }

    /// cmp reg, reg
    fn emit_cmp_reg_reg(&self, code_builder: &mut CodeBuilder, reg1: u8, reg2: u8) {
        self.emit_rex_prefix(code_builder, true, reg2, 0, reg1);
        code_builder.emit_byte(0x39);
        self.emit_modrm(code_builder, 0b11, reg2, reg1);
    }

    /// cmp reg, imm32
    fn emit_cmp_reg_imm32(&self, code_builder: &mut CodeBuilder, reg: u8, imm: i32) {
        self.emit_rex_prefix(code_builder, true, 0, 0, reg);
        code_builder.emit_byte(0x81);
        self.emit_modrm(code_builder, 0b11, 7, reg);
        code_builder.emit_i32(imm);
    }

    /// jmp reg
    fn emit_jmp_reg(&self, code_builder: &mut CodeBuilder, reg: u8) {
        if reg >= 8 {
            code_builder.emit_byte(0x41); // REX.B
        }
        code_builder.emit_bytes(&[0xFF, 0xE0 | (reg & 0x07)]);
    }

    /// call absolute address (通过 rax 间接调用)
    fn emit_call_absolute(&self, code_builder: &mut CodeBuilder, func: u64) {
        let rax: u8 = 0;
        self.emit_mov_reg_imm64(code_builder, rax, func as i64);
        code_builder.emit_byte(0xFF);
        self.emit_modrm(code_builder, 0b11, 0b010, rax); // CALL r/m64
    }

    /// 保存 caller-saved 寄存器和 callee-saved 寄存器（用于运行时函数调用 / GC safepoint）
    ///
    /// 除了保存 C 函数调用约定要求的 caller-saved 寄存器外，
    /// 还保存当前函数使用的 callee-saved 寄存器。
    /// 这样 GC 在扫描虚拟栈时能发现所有寄存器中的堆指针，
    /// evacuation 后从虚拟栈恢复的值已经是更新后的新地址。
    fn save_call_clobbered_registers(
        &self,
        code_builder: &mut CodeBuilder,
        exclude: &[u8],
    ) -> (Vec<u8>, usize) {
        // x86-64 System V ABI caller-saved: RAX, RCX, RDX, RSI, RDI, R8, R9, R10, R11
        let caller_saved: Vec<u8> = [0u8, 1, 2, 6, 7, 8, 9, 10, 11]
            .into_iter()
            .filter(|reg| !exclude.contains(reg))
            .collect();

        // 也保存当前函数使用的 callee-saved 寄存器
        // GC evacuation 会搬移堆对象，所有持有堆指针的寄存器都必须在虚拟栈上可见
        // 排除 R10(vm_sp) 和 R11(vm_fp) — 它们已在 caller_saved 中
        // 保存所有 VM callee-saved 通用寄存器（RBX=3, R12..R15），确保上层调用者持有的 GC 根指针可见
        let callee_saved: Vec<u8> = [3u8, 12, 13, 14, 15]
            .into_iter()
            .filter(|reg| !exclude.contains(reg))
            .collect();

        // 合并寄存器列表（caller-saved 在前，callee-saved 在后）
        let mut regs = caller_saved;
        for reg in callee_saved {
            if !regs.contains(&reg) {
                regs.push(reg);
            }
        }

        if regs.is_empty() {
            return (regs, 0);
        }

        let stack_space = jit_utils::align_to(regs.len() * 8, 16);
        let vm_sp: u8 = 10;

        // 1. 在系统栈上保存 vm_sp（用于恢复 R10，因为 C 函数会破坏它）
        //    sub rsp, 16（保持对齐）
        self.emit_sub_reg_imm32(code_builder, 4, 16);
        //    mov [rsp], vm_sp
        self.emit_mov_mem_reg(code_builder, 4, 0, vm_sp);

        // 2. 保存所有 caller-saved 寄存器到虚拟栈（GC 可以扫描并更新）
        //    sub vm_sp, stack_space
        self.emit_sub_reg_imm32(code_builder, vm_sp, stack_space as i32);

        for (idx, reg) in regs.iter().enumerate() {
            self.emit_mov_mem_reg(code_builder, vm_sp, (idx * 8) as i32, *reg);
        }

        (regs, stack_space)
    }

    fn restore_call_clobbered_registers(
        &self,
        code_builder: &mut CodeBuilder,
        regs: &[u8],
        stack_space: usize,
    ) {
        if regs.is_empty() {
            return;
        }

        let vm_sp: u8 = 10;

        // 1. 从系统栈恢复 vm_sp（C 函数可能破坏了 R10）
        //    mov vm_sp, [rsp]
        self.emit_mov_reg_mem(code_builder, vm_sp, 4, 0);
        //    add rsp, 16（释放保存 vm_sp 的空间）
        self.emit_add_reg_imm32(code_builder, 4, 16);

        // 2. 此时 vm_sp 指向虚拟栈保存区域的起始位置之前（因为保存时 vm_sp 先 sub 了 stack_space，
        //    保存的值是 sub 之前的 vm_sp 值）。虚拟栈保存区在 vm_sp_saved - stack_space。
        //    所以需要 sub vm_sp, stack_space 来指向保存区。
        self.emit_sub_reg_imm32(code_builder, vm_sp, stack_space as i32);

        // 3. 从虚拟栈恢复所有寄存器（GC 可能已更新堆指针）
        for (idx, reg) in regs.iter().enumerate() {
            self.emit_mov_reg_mem(code_builder, *reg, vm_sp, (idx * 8) as i32);
        }

        // 4. add vm_sp, stack_space（恢复虚拟栈位置）
        self.emit_add_reg_imm32(code_builder, vm_sp, stack_space as i32);
    }

    /// 6 指令内联尾恢复 Evidence Stack 栈顶查找快路径 + C FFI 慢路径回退（x86-64）
    fn compile_evidence_lookup_fast_path(
        &mut self,
        tag: &Register,
        dst: &Register,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        let tag_reg = self.get_physical_register(tag)?;
        let dst_reg = self.get_physical_register(dst)?;

        self.xmm_cache.flush_gpr(tag_reg, code_builder);
        self.xmm_cache.invalidate_gpr(dst_reg);

        // 从 {RAX(0), RCX(1), RDX(2), RSI(6), RDI(7)} 选择两个与 dst_reg / tag_reg 均不冲突的临时寄存器
        let mut scratches = [0u8, 1u8, 2u8, 6u8, 7u8]
            .into_iter()
            .filter(|&r| r != dst_reg && r != tag_reg);
        let s1 = scratches.next().unwrap();
        let s2 = scratches.next().unwrap();

        let ev_ptr = karte_rt::evidence::evidence_stack_ptr() as i64;
        let slow_label = self.next_label("ev_lookup_slow");
        let done_label = self.next_label("ev_lookup_done");

        self.emit_push(code_builder, s1);
        self.emit_push(code_builder, s2);

        // 1. s1 = &EVIDENCE_STACK; s2 = depth; if depth == 0 -> slow_label
        self.emit_mov_reg_imm64(code_builder, s1, ev_ptr);
        self.emit_mov_reg_mem(code_builder, s2, s1, 0);
        // TEST s2, s2 (REX.W 85 /r)
        self.emit_rex_prefix(code_builder, true, s2, 0, s2);
        code_builder.emit_byte(0x85);
        self.emit_modrm(code_builder, 0b11, s2, s2);
        code_builder.emit_jump(JumpType::ConditionalEqual, &slow_label);

        // 2. s1 = ev_ptr + (depth << 4) = &entries[depth - 1].closure_ptr
        //    SHL s2, 4 (REX.W C1 /4 imm8)
        self.emit_rex_prefix(code_builder, true, 0, 0, s2);
        code_builder.emit_bytes(&[0xC1, 0xE0 | (s2 & 0x07), 4]);
        self.emit_add_reg_reg(code_builder, s1, s2);

        // 3. s2 = entries[depth - 1].tag = *(s1 - 8); if s2 != tag_reg -> slow_label
        self.emit_mov_reg_mem(code_builder, s2, s1, -8);
        self.emit_cmp_reg_reg(code_builder, s2, tag_reg);
        code_builder.emit_jump(JumpType::ConditionalNotEqual, &slow_label);

        // 4. 命中栈顶：dst_reg = *(s1 + 0)
        self.emit_mov_reg_mem(code_builder, dst_reg, s1, 0);
        self.emit_pop(code_builder, s2);
        self.emit_pop(code_builder, s1);
        code_builder.emit_jump(JumpType::Unconditional, &done_label);

        // 冷慢路径：恢复临时寄存器，保存活跃 XMM 缓存后调用完整扫描函数
        code_builder.define_label(&slow_label)?;
        self.emit_pop(code_builder, s2);
        self.emit_pop(code_builder, s1);
        self.xmm_cache.emit_flush_dirty_without_mutating(code_builder);
        let saved_xmms = self.xmm_cache.active_xmm_regs();
        let xmm_space = X86XmmCache::emit_save_active_xmms(&saved_xmms, code_builder);
        let call = RuntimeCall::extern_call(RuntimeIntrinsic::EvidenceLookup, &[*tag]);
        self.emit_runtime_call(code_builder, call, Some(dst), None)?;
        X86XmmCache::emit_restore_active_xmms(&saved_xmms, xmm_space, code_builder);

        code_builder.define_label(&done_label)?;
        Ok(())
    }
}

// ============================================================================
// JitCompiler trait 实现

/// 计算函数需要的栈帧空间（从 StackFrameLayoutPass 生成的 Add FP, offset 指令推断）
fn compute_stack_frame_size(function: &LirFunction, frame_pointer_reg: u8) -> usize {
    jit_utils::compute_stack_frame_size(function, frame_pointer_reg)
}

// ============================================================================
// 实现 JitCompiler trait
// ============================================================================
impl JitCompiler for X86Compiler {
    fn compile_function(
        &mut self,
        function: &LirFunction,
        program: &LirProgram,
    ) -> crate::Result<CompiledFunction> {
        if self.debug_mode {
            log::debug!("x86_64: 开始编译函数 '{}'", function.name);
        }

        // 缓存当前函数的 callee-saved 信息
        self.current_function_used_regs = function.get_used_regs().to_vec();
        self.current_function_name = function.name.clone();
        self.unique_label_counter = 0;

        // 计算栈帧大小
        // 注意：prologue 不分配帧空间——由 LIR 的 Sub vm_sp, N 指令分配
        // compute_stack_frame_size 从 Add dst, FP, offset 推断偏移量，
        // 但这个值不用于 prologue 分配（避免与 LIR 的 Sub vm_sp, N 双重分配）
        let cc = CallingConvention::standard();
        let computed_frame = compute_stack_frame_size(function, cc.frame_pointer);
        self.current_stack_frame_size = 0; // prologue 不分配帧空间

        // epilogue 需要知道帧大小来跳过帧区域
        // 使用 LIR 的 function.stack_frame_size（这是实际由 LIR 指令分配的量）
        self.stack_frame_size_for_epilogue = function.stack_frame_size as usize;

        let mut code_builder = CodeBuilder::new();

        // 生成函数标签
        let function_label = format!("func_{}", function.name);
        code_builder.define_label(&function_label)?;

        let is_main_function = self.is_entry_function(&function.name, program);
        let is_fiber_entry = jit_utils::is_fiber_entry_function(&function.name);
        let uses_c_abi_epilogue = is_main_function || is_fiber_entry;

        // 只有 main 函数在标签之前生成完整序言
        if is_main_function {
            self.emit_main_function_prologue(&mut code_builder)?;
        }

        // 内部函数和 Fiber 入口的第一个 Label 定义在序言之前（供标签地址直接调用）
        let has_first_label = matches!(function.instructions.first(), Some(Instruction::Label { .. }));
        if has_first_label {
            if let Some(Instruction::Label { id, .. }) = function.instructions.first() {
                code_builder.define_label(&format!("label_{}", id.0))?;
            }
        }

        if is_fiber_entry {
            self.emit_fiber_entry_prologue(&mut code_builder)?;
        } else if !is_main_function {
            self.emit_internal_function_prologue(&mut code_builder)?;
        }

        // 编译所有指令
        self.xmm_cache.clear();
        let skip = if has_first_label { 1 } else { 0 };
        for instruction in function.instructions.iter().skip(skip) {
            self.compile_instruction(instruction, &mut code_builder, program, uses_c_abi_epilogue)?;
        }
        self.xmm_cache.flush_and_clear_all(&mut code_builder);

        // 构建 CompiledFunction（通过共享宏统一 finalize 逻辑）
        let compiled_function = finalize_compiled_function!(code_builder, function.name, "x86_64");
        Ok(compiled_function)
    }

    fn target_architecture(&self) -> &'static str {
        "x86-64"
    }

    fn get_register_mapping(&self) -> &HashMap<Register, u8> {
        // 不再需要映射表，直接使用 calling_convention 的编号
        static EMPTY: std::sync::OnceLock<HashMap<Register, u8>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(HashMap::new)
    }

    fn supports_debug_info(&self) -> bool {
        true
    }

    fn get_calling_convention(&self) -> CallingConventionInfo {
        CallingConventionInfo {
            parameter_registers: vec![7, 6, 2, 1, 8, 9], // RDI, RSI, RDX, RCX, R8, R9
            return_register: 0,  // RAX
            stack_pointer: 4,    // RSP
            frame_pointer: 5,    // RBP
            caller_saved: vec![0, 1, 2, 6, 7, 8, 9, 10, 11],
            callee_saved: vec![3, 5, 12, 13, 14, 15],
        }
    }

    /// x86_64 平台的 runtime call 实现
    ///
    /// x86_64 使用系统栈中转（push/pop）来避免参数寄存器冲突，
    /// 返回值在 restore 之前从 RAX 移入 dst_reg（exclude 列表排除 dst_reg 而非 RAX），
    /// 从而即使调用指令标记为非破坏性（如内联 Alloc/evidence_lookup 冷慢路径），
    /// RAX 中活跃的调用者保存值也会被完整保存与恢复。
    fn emit_runtime_call(
        &mut self,
        code_builder: &mut CodeBuilder,
        call: RuntimeCall,
        result: Option<&Register>,
        _ctx: Option<super::compiler_trait::RuntimeCallContext<'_>>,
    ) -> crate::Result<()> {
        let return_reg: u8 = 0; // RAX
        let dst_phys = result.and_then(|r| self.get_physical_register(r).ok());
        let exclude: Vec<u8> = compute_exclude_dst_reg(&call, result, dst_phys);
        let (saved_regs, stack_space) =
            self.save_call_clobbered_registers(code_builder, &exclude);

        // System V ABI 参数寄存器: RDI, RSI, RDX, RCX, R8, R9
        let arg_regs = [7u8, 6, 2, 1, 8, 9]; // RDI=7, RSI=6, RDX=2, RCX=1, R8=8, R9=9
        // 第 7+ 个参数通过栈传递（C ABI）

        // 参数传递：使用系统栈中转，避免寄存器交换冲突
        // Phase 0: 如果有超过 6 个参数，先将第 7+ 个参数压入调用栈
        for (idx, arg) in call.args.iter().enumerate() {
            if idx >= arg_regs.len() {
                // 栈参数：按照 C ABI 从右到左压栈
                // 先跳过，Phase 0.5 后处理
            }
        }

        // Phase 1: 将前 6 个源寄存器值压入系统栈
        let mut reg_arg_count = 0usize;
        for (idx, arg) in call.args.iter().enumerate() {
            if idx >= arg_regs.len() { continue; } // 栈参数在后面处理
            if let RuntimeArg::Register(reg) = arg {
                let src_reg = self.get_physical_register(reg)?;
                self.emit_push(code_builder, src_reg);
                reg_arg_count += 1;
            }
        }

        // Phase 2: 从系统栈弹出到目标寄存器（逆序弹出，因为栈是 LIFO）
        let _pop_remaining = reg_arg_count;
        for (idx, arg) in call.args.iter().enumerate().rev() {
            if idx >= arg_regs.len() {
                continue; // 栈参数跳过
            }
            let target_reg = arg_regs[idx];
            match arg {
                RuntimeArg::Register(_) => {
                    self.emit_pop(code_builder, target_reg);
                }
                RuntimeArg::Immediate(_) => {
                    // 立即数参数不参与 push/pop，稍后设置
                }
            }
        }

        // Phase 2.5: 设置栈上的参数（第 7+ 个参数）
        // C ABI 中栈参数从右到左压入
        for (idx, arg) in call.args.iter().enumerate().rev() {
            if idx < arg_regs.len() { continue; }
            match arg {
                RuntimeArg::Register(reg) => {
                    let src_reg = self.get_physical_register(reg)?;
                    self.emit_push(code_builder, src_reg);
                }
                RuntimeArg::Immediate(value) => {
                    // 用 RAX 中转：mov rax, imm64; push rax
                    self.emit_mov_reg_imm64(code_builder, 0, *value); // RAX=0
                    self.emit_push(code_builder, 0);
                }
            }
        }

        // Phase 3: 设置立即数参数（寄存器参数已就位，不会被立即数覆盖）
        for (idx, arg) in call.args.iter().enumerate() {
            if let RuntimeArg::Immediate(value) = arg {
                let target_reg = arg_regs[idx];
                self.emit_mov_reg_imm64(code_builder, target_reg, *value);
            }
        }

        // 在可能触发 GC 的运行时调用前，将最新 vm_sp (R10) 写入线程本地槽位（此时 RAX 空闲）
        use super::ffi::RuntimeIntrinsic;
        let is_gc_safepoint = matches!(
            call.intrinsic,
            RuntimeIntrinsic::AllocAligned
                | RuntimeIntrinsic::AllocTyped
                | RuntimeIntrinsic::Free
                | RuntimeIntrinsic::GcSafepoint
                | RuntimeIntrinsic::GcAlloc
                | RuntimeIntrinsic::StringConcat
                | RuntimeIntrinsic::StringCharAt
                | RuntimeIntrinsic::StringSubstring
                | RuntimeIntrinsic::Trim
                | RuntimeIntrinsic::CharToString
                | RuntimeIntrinsic::ToString
                | RuntimeIntrinsic::FiberEnter
                | RuntimeIntrinsic::FiberSuspend
                | RuntimeIntrinsic::FiberResume
                | RuntimeIntrinsic::SbNew
                | RuntimeIntrinsic::SbPushStr
                | RuntimeIntrinsic::SbPushChar
                | RuntimeIntrinsic::SbPushInt
                | RuntimeIntrinsic::SbFinish
                | RuntimeIntrinsic::SysReadFile
                | RuntimeIntrinsic::SysEnvGet
        );
        if is_gc_safepoint {
            let vsp_slot = karte_gc::virtual_stack_top_slot_ptr() as i64;
            self.emit_mov_reg_imm64(code_builder, 0, vsp_slot); // RAX = &CURRENT_VIRTUAL_STACK_TOP
            self.emit_mov_mem_reg(code_builder, 0, 0, 10); // [RAX] = R10 (vm_sp)
        }

        self.emit_call_absolute(code_builder, call.intrinsic.symbol_ptr() as u64);

        // 清理栈参数（如果有超过 6 个参数的）
        let stack_arg_count = call.args.len().saturating_sub(arg_regs.len());
        if stack_arg_count > 0 {
            // add rsp, stack_arg_count * 8
            self.emit_add_reg_imm32(code_builder, 4, (stack_arg_count * 8) as i32); // RSP=4
        }

        // 在 restore 之前将返回值从 RAX 移到 dst_reg，随后 restore 会恢复包括 RAX 在内的所有其他活跃寄存器
        if let (Some(dst), true) = (result, call.expects_result()) {
            let dst_reg = self.get_physical_register(dst)?;
            if dst_reg != return_reg {
                self.emit_mov_reg_reg(code_builder, dst_reg, return_reg);
            }
        }

        self.restore_call_clobbered_registers(code_builder, &saved_regs, stack_space);

        Ok(())
    }

    /// x86-64 Immix 内联 bump-pointer 快路径 + FFI 慢路径回退
    fn compile_alloc(
        &mut self,
        dst: &Register,
        size: usize,
        _alignment: usize,
        allocation_type: &karte_lir::AllocationType,
        code_builder: &mut CodeBuilder,
        ctx: Option<super::compiler_trait::RuntimeCallContext<'_>>,
    ) -> crate::Result<()> {
        let obj_type: u8 = match allocation_type {
            karte_lir::AllocationType::Heap => karte_gc::ObjectType::Conservative as u8,
            karte_lir::AllocationType::HeapAtomic => karte_gc::ObjectType::Atomic as u8,
            _ => {
                return Err(format!(
                    "Alloc instruction with unsupported allocation type: {:?}",
                    allocation_type
                )
                .into());
            }
        };

        let req_size = size.max(8);
        let body_size = (req_size + 7) & !7;
        let total_size = body_size + 8;
        let dst_reg = self.get_physical_register(dst)?;

        if total_size <= karte_gc::LINE_SIZE {
            self.xmm_cache.invalidate_gpr(dst_reg);
            // 从 {RAX(0), RCX(1), RDX(2)} 选择两个与 dst_reg 不冲突的临时寄存器
            let mut scratches = [0u8, 1u8, 2u8].into_iter().filter(|&r| r != dst_reg);
            let s1 = scratches.next().unwrap();
            let s2 = scratches.next().unwrap();

            let curr_block_slot = karte_gc::fast_alloc_curr_block_slot() as i64;
            let slow_label = self.next_label("immix_slow");
            let done_label = self.next_label("immix_done");

            self.emit_push(code_builder, s1);
            self.emit_push(code_builder, s2);

            // 1. s1 = *(curr_block_slot); if null -> slow_label
            self.emit_mov_reg_imm64(code_builder, s1, curr_block_slot);
            self.emit_mov_reg_mem(code_builder, s1, s1, 0);
            self.emit_cmp_reg_imm32(code_builder, s1, 0);
            code_builder.emit_jump(JumpType::ConditionalEqual, &slow_label);

            // 2. dst_reg = curr_block->cursor (offset 0), s2 = curr_block->hole_end (offset 8)
            self.emit_mov_reg_mem(code_builder, dst_reg, s1, 0);
            self.emit_mov_reg_mem(code_builder, s2, s1, 8);

            // 3. 若 cursor + total_size >= hole_end -> slow_label
            self.emit_sub_reg_imm32(code_builder, s2, total_size as i32);
            self.emit_cmp_reg_reg(code_builder, dst_reg, s2);
            code_builder.emit_jump(JumpType::ConditionalGreaterEqual, &slow_label);

            // 4. 更新 curr_block->cursor = cursor + total_size
            self.emit_mov_reg_reg(code_builder, s2, dst_reg);
            self.emit_add_reg_imm32(code_builder, s2, total_size as i32);
            self.emit_mov_mem_reg(code_builder, s1, 0, s2);

            // 5. 写入 8 字节 ImmixObject 头部：((cursor as u32) << 32) | (total_size << 16) | (obj_type << 8)
            self.emit_mov_reg_reg(code_builder, s2, dst_reg);
            // SHL s2, 32 (REX.W + C1 /4 imm8)
            self.emit_rex_prefix(code_builder, true, 0, 0, s2);
            code_builder.emit_bytes(&[0xC1, 0xE0 | (s2 & 0x07), 32]);
            let hdr_lo32 = ((total_size as i64) << 16) | ((obj_type as i64) << 8);
            self.emit_mov_reg_imm64(code_builder, s1, hdr_lo32);
            // OR s2, s1 (REX.W + 09 /r)
            self.emit_rex_prefix(code_builder, true, s1, 0, s2);
            code_builder.emit_byte(0x09);
            self.emit_modrm(code_builder, 0b11, s1, s2);
            self.emit_mov_mem_reg(code_builder, dst_reg, 0, s2);

            // 6. 清零 payload 字
            self.emit_mov_reg_imm64(code_builder, s2, 0);
            for off in (8..total_size).step_by(8) {
                self.emit_mov_mem_reg(code_builder, dst_reg, off as i32, s2);
            }

            // 7. 返回 body 指针 = cursor + 8，恢复临时寄存器
            self.emit_add_reg_imm32(code_builder, dst_reg, 8);
            self.emit_pop(code_builder, s2);
            self.emit_pop(code_builder, s1);
            code_builder.emit_jump(JumpType::Unconditional, &done_label);

            // 慢路径：先恢复临时寄存器，再保存活跃 XMM 缓存并执行 FFI
            code_builder.define_label(&slow_label)?;
            self.emit_pop(code_builder, s2);
            self.emit_pop(code_builder, s1);
            self.xmm_cache.emit_flush_dirty_without_mutating(code_builder);
            let saved_xmms = self.xmm_cache.active_xmm_regs();
            let xmm_space = X86XmmCache::emit_save_active_xmms(&saved_xmms, code_builder);
            self.emit_runtime_call(
                code_builder,
                RuntimeCall::alloc_typed(req_size, obj_type),
                Some(dst),
                ctx,
            )?;
            X86XmmCache::emit_restore_active_xmms(&saved_xmms, xmm_space, code_builder);

            code_builder.define_label(&done_label)?;
            Ok(())
        } else {
            self.xmm_cache.flush_and_clear_all(code_builder);
            self.emit_runtime_call(
                code_builder,
                RuntimeCall::alloc_typed(req_size, obj_type),
                Some(dst),
                ctx,
            )
        }
    }

    fn compile_syscall6(
        &mut self,
        dst: &Register,
        sysno: &Register, a1: &Register, a2: &Register, a3: &Register,
        a4: &Register, a5: &Register, a6: &Register,
        code_builder: &mut CodeBuilder,
    ) -> crate::Result<()> {
        self.compile_syscall6_impl(dst, sysno, a1, a2, a3, a4, a5, a6, code_builder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karte_lir::{LirFunction, LirProgram, Register};

    #[test]
    fn test_basic_compilation() {
        let mut function = LirFunction::new("test_basic".to_string());
        let target_label = function.new_label();
        function.add_instruction(Instruction::Label {
            id: target_label,
            span: karte_diagnostics::Span::dummy(),
        });
        function.add_instruction(Instruction::Move {
            dst: Register::Physical(0),
            src: Operand::Immediate { value: 42 },
            span: karte_diagnostics::Span::dummy(),
        });
        function.add_instruction(Instruction::Return {
            value: Some(Register::Physical(0)),
            span: karte_diagnostics::Span::dummy(),
        });

        let mut program = LirProgram::new();
        program.add_function(function);

        let mut compiler = X86Compiler::new(true).unwrap();
        let result = compiler.compile_function(&program.functions["test_basic"], &program);
        assert!(result.is_ok(), "编译失败: {:?}", result.err());

        let compiled = result.unwrap();
        assert!(compiled.code_size() > 0, "编译后的机器码为空");
    }

    #[test]
    fn test_store_pair_compilation() {
        let mut function = LirFunction::new("test_store_pair".to_string());
        let target_label = function.new_label();
        function.add_instruction(Instruction::Label {
            id: target_label,
            span: karte_diagnostics::Span::dummy(),
        });
        function.add_instruction(Instruction::StorePair {
            addr: Register::Physical(4), // RSP
            offset: -16,
            src1: Register::Physical(0),
            src2: Register::Physical(1),
            span: karte_diagnostics::Span::dummy(),
        });
        function.add_instruction(Instruction::Return {
            value: None,
            span: karte_diagnostics::Span::dummy(),
        });

        let mut program = LirProgram::new();
        program.add_function(function);

        let mut compiler = X86Compiler::new(true).unwrap();
        let result = compiler.compile_function(&program.functions["test_store_pair"], &program);
        assert!(result.is_ok(), "StorePair编译失败: {:?}", result.err());
    }
}
