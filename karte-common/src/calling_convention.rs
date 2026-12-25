//! Karte 虚拟机调用约定
//!
//! 定义了函数调用时的寄存器使用规范，遵循现代编译器的最佳实践。
//! 支持多目标架构：AArch64 (AAPCS64) 和 x86_64 (System V ABI)。

use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, karte_ir_derive::IrCodec)]
pub enum Register {
    #[ir_codec(token = "#v")]
    Virtual(#[ir_codec(args)] usize),

    #[ir_codec(token = "#p")]
    Physical(#[ir_codec(args)] u8),
}

impl Register {
    pub fn is_virtual(&self) -> bool {
        matches!(self, Register::Virtual(_))
    }
    pub fn is_physical(&self) -> bool {
        matches!(self, Register::Physical(_))
    }
    pub fn id(&self) -> usize {
        match self {
            Register::Virtual(id) => *id,
            Register::Physical(id) => *id as usize,
        }
    }

    pub fn as_physical(&self) -> Register {
        match self {
            Register::Virtual(id) => Register::Physical(*id as _),
            Register::Physical(_) => *self,
        }
    }
}

impl Default for Register {
    fn default() -> Self {
        Register::Virtual(0)
    }
}

/// 物理寄存器编号
pub type PhysicalRegister = u8;

// ============================================================================
// 架构相关的寄存器定义
// ============================================================================

#[cfg(target_arch = "aarch64")]
mod arch_regs {
    use super::PhysicalRegister;

    // ARM64 AAPCS64 寄存器命名约定
    pub const REG_X0: PhysicalRegister = 0;
    pub const REG_X1: PhysicalRegister = 1;
    pub const REG_X2: PhysicalRegister = 2;
    pub const REG_X3: PhysicalRegister = 3;
    pub const REG_X4: PhysicalRegister = 4;
    pub const REG_X5: PhysicalRegister = 5;
    pub const REG_X6: PhysicalRegister = 6;
    pub const REG_X7: PhysicalRegister = 7;
    pub const REG_X8: PhysicalRegister = 8;
    pub const REG_X9: PhysicalRegister = 9;
    pub const REG_X10: PhysicalRegister = 10;
    pub const REG_X11: PhysicalRegister = 11;
    pub const REG_X12: PhysicalRegister = 12;
    pub const REG_X13: PhysicalRegister = 13;
    pub const REG_X14: PhysicalRegister = 14;
    pub const REG_X15: PhysicalRegister = 15;
    pub const REG_X16: PhysicalRegister = 16;
    pub const REG_X17: PhysicalRegister = 17;
    pub const REG_X18: PhysicalRegister = 18;
    pub const REG_X19: PhysicalRegister = 19;
    pub const REG_X20: PhysicalRegister = 20;
    pub const REG_X21: PhysicalRegister = 21;
    pub const REG_X22: PhysicalRegister = 22;
    pub const REG_X23: PhysicalRegister = 23;
    pub const REG_X24: PhysicalRegister = 24;
    pub const REG_X25: PhysicalRegister = 25;
    pub const REG_X26: PhysicalRegister = 26;
    pub const REG_X27: PhysicalRegister = 27;
    pub const REG_X28: PhysicalRegister = 28;
    pub const REG_X29: PhysicalRegister = 29;
    pub const REG_X30: PhysicalRegister = 30;
    pub const REG_SP: PhysicalRegister = 31;

    pub const TOTAL_REGISTERS: usize = 32;

    pub const REG_RETURN: PhysicalRegister = REG_X0;
    pub const REG_ARG0: PhysicalRegister = REG_X0;
    pub const REG_ARG1: PhysicalRegister = REG_X1;
    pub const REG_ARG2: PhysicalRegister = REG_X2;
    pub const REG_ARG3: PhysicalRegister = REG_X3;
    pub const REG_RETURN_ADDRESS: PhysicalRegister = REG_X30;
    pub const REG_STACK_POINTER: PhysicalRegister = REG_SP;
    pub const REG_FRAME_POINTER: PhysicalRegister = REG_X29;
    pub const REG_EFFECT_STACK_POINTER: PhysicalRegister = REG_X12;
    pub const REG_EFFECT_PAYLOAD: PhysicalRegister = REG_X0;
    pub const REG_EFFECT_TAG: PhysicalRegister = REG_X10;
    pub const REG_EFFECT_RESUME_TMP: PhysicalRegister = REG_X15;
}

#[cfg(target_arch = "x86_64")]
mod arch_regs {
    use super::PhysicalRegister;

    // x86-64 System V ABI 寄存器编号（与 x86_compiler.rs 中的 X86Register 枚举一致）
    // 编号方式：RAX=0, RCX=1, RDX=2, RBX=3, RSP=4, RBP=5, RSI=6, RDI=7, R8-R15=8-15
    //
    // 但为了与 Karte 虚拟栈架构兼容，我们使用一种映射策略：
    // Karte 虚拟机使用自己的寄存器编号，x86_compiler 负责映射到实际硬件寄存器。
    //
    // 为了最小化改动并保持与 AArch64 的兼容性，我们使用与 AAPCS64 相同的编号体系，
    // 但限制可分配寄存器数量为 x86_64 实际可用的 16 个。
    //
    // 寄存器编号映射（Karte 虚拟编号 → x86_64 硬件寄存器）：
    // 0  → RAX  (返回值)
    // 1  → RCX  (参数4 / 临时)
    // 2  → RDX  (参数3 / 临时)
    // 3  → RBX  (callee-saved)
    // 4  → RSP  (栈指针)
    // 5  → RBP  (帧指针)
    // 6  → RSI  (参数2)
    // 7  → RDI  (参数1)
    // 8  → R8   (参数5)
    // 9  → R9   (参数6)
    // 10 → R10  (临时)
    // 11 → R11  (临时)
    // 12 → R12  (callee-saved) → effect 栈指针
    // 13 → R13  (callee-saved)
    // 14 → R14  (callee-saved)
    // 15 → R15  (callee-saved)
    //
    // 注意：x86_64 的参数传递使用 RDI, RSI, RDX, RCX, R8, R9 (System V ABI)
    // 而 Karte 的虚拟参数寄存器按顺序 0, 1, 2, 3, 4, 5 映射
    // 所以 argument_registers 使用 [7, 6, 2, 1, 8, 9] (RDI, RSI, RDX, RCX, R8, R9)

    pub const REG_RAX: PhysicalRegister = 0;
    pub const REG_RCX: PhysicalRegister = 1;
    pub const REG_RDX: PhysicalRegister = 2;
    pub const REG_RBX: PhysicalRegister = 3;
    pub const REG_RSP: PhysicalRegister = 4;
    pub const REG_RBP: PhysicalRegister = 5;
    pub const REG_RSI: PhysicalRegister = 6;
    pub const REG_RDI: PhysicalRegister = 7;
    pub const REG_R8: PhysicalRegister = 8;
    pub const REG_R9: PhysicalRegister = 9;
    pub const REG_R10: PhysicalRegister = 10;
    pub const REG_R11: PhysicalRegister = 11;
    pub const REG_R12: PhysicalRegister = 12;
    pub const REG_R13: PhysicalRegister = 13;
    pub const REG_R14: PhysicalRegister = 14;
    pub const REG_R15: PhysicalRegister = 15;

    pub const TOTAL_REGISTERS: usize = 16;

    // 语义化别名 — 与 AArch64 版本保持接口一致
    // 返回值寄存器
    pub const REG_RETURN: PhysicalRegister = REG_RAX;
    // 参数寄存器（按 System V ABI 顺序）
    pub const REG_ARG0: PhysicalRegister = REG_RDI; // 参数1
    pub const REG_ARG1: PhysicalRegister = REG_RSI; // 参数2
    pub const REG_ARG2: PhysicalRegister = REG_RDX; // 参数3
    pub const REG_ARG3: PhysicalRegister = REG_RCX; // 参数4
    // 返回地址：x86 用栈存，这里用一个 callee-saved 寄存器暂存
    pub const REG_RETURN_ADDRESS: PhysicalRegister = REG_R10; // 临时寄存器
    // 栈指针
    pub const REG_STACK_POINTER: PhysicalRegister = REG_RSP;
    // 帧指针
    pub const REG_FRAME_POINTER: PhysicalRegister = REG_RBP;
    // Effect 栈指针：使用 callee-saved 寄存器 R12
    pub const REG_EFFECT_STACK_POINTER: PhysicalRegister = REG_R12;
    // Effect payload：使用 RAX
    pub const REG_EFFECT_PAYLOAD: PhysicalRegister = REG_RAX;
    // Effect tag：使用 R10
    pub const REG_EFFECT_TAG: PhysicalRegister = REG_R10;
    // Effect resume 临时寄存器：使用 R11
    pub const REG_EFFECT_RESUME_TMP: PhysicalRegister = REG_R11;

    // 兼容别名（保持与 AArch64 代码的兼容性）
    pub const REG_X0: PhysicalRegister = REG_RAX;
    pub const REG_X1: PhysicalRegister = REG_RCX;
    pub const REG_X2: PhysicalRegister = REG_RDX;
    pub const REG_X3: PhysicalRegister = REG_RBX;
    pub const REG_X4: PhysicalRegister = REG_RSP;
    pub const REG_X5: PhysicalRegister = REG_RBP;
    pub const REG_X6: PhysicalRegister = REG_RSI;
    pub const REG_X7: PhysicalRegister = REG_RDI;
    pub const REG_X8: PhysicalRegister = REG_R8;
    pub const REG_X9: PhysicalRegister = REG_R9;
    pub const REG_X10: PhysicalRegister = REG_R10;
    pub const REG_X11: PhysicalRegister = REG_R11;
    pub const REG_X12: PhysicalRegister = REG_R12;
    pub const REG_X13: PhysicalRegister = REG_R13;
    pub const REG_X14: PhysicalRegister = REG_R14;
    pub const REG_X15: PhysicalRegister = REG_R15;
    pub const REG_X16: PhysicalRegister = 16; // 不存在，保留编号
    pub const REG_X17: PhysicalRegister = 17;
    pub const REG_X18: PhysicalRegister = 18;
    pub const REG_X19: PhysicalRegister = 19;
    pub const REG_X20: PhysicalRegister = 20;
    pub const REG_X21: PhysicalRegister = 21;
    pub const REG_X22: PhysicalRegister = 22;
    pub const REG_X23: PhysicalRegister = 23;
    pub const REG_X24: PhysicalRegister = 24;
    pub const REG_X25: PhysicalRegister = 25;
    pub const REG_X26: PhysicalRegister = 26;
    pub const REG_X27: PhysicalRegister = 27;
    pub const REG_X28: PhysicalRegister = 28;
    pub const REG_X29: PhysicalRegister = REG_RBP; // 帧指针 (兼容别名)
    pub const REG_X30: PhysicalRegister = 30; // LR 不存在，保留编号
    pub const REG_SP: PhysicalRegister = REG_RSP;
}

// 导出架构相关的常量
#[cfg(target_arch = "aarch64")]
pub use arch_regs::*;
#[cfg(target_arch = "x86_64")]
pub use arch_regs::*;

pub trait CC {
    fn is_caller_saved(&self, reg: PhysicalRegister) -> bool;
    fn is_callee_saved(&self, reg: PhysicalRegister) -> bool;
    /// 获取函数调用需要保存的寄存器列表
    fn get_caller_save_registers(
        &self,
        live_registers: &[PhysicalRegister],
    ) -> Vec<PhysicalRegister> {
        live_registers
            .iter()
            .filter(|&&reg| self.is_caller_saved(reg))
            .copied()
            .collect()
    }

    /// 获取函数需要保存的callee-saved寄存器
    fn get_callee_save_registers(
        &self,
        used_registers: &[PhysicalRegister],
    ) -> Vec<PhysicalRegister> {
        used_registers
            .iter()
            .filter(|&&reg| self.is_callee_saved(reg))
            .copied()
            .collect()
    }
}

/// 调用约定配置
#[derive(Debug, Clone)]
pub struct CallingConvention {
    /// 参数传递寄存器 (按顺序使用)
    pub argument_registers: Vec<PhysicalRegister>,
    /// 返回值寄存器
    pub return_register: PhysicalRegister,
    /// Caller-saved 寄存器 (调用者负责保存)
    pub caller_saved: HashSet<PhysicalRegister>,
    /// Callee-saved 寄存器 (被调用者负责保存)
    pub callee_saved: HashSet<PhysicalRegister>,
    /// 栈指针寄存器
    pub stack_pointer: PhysicalRegister,
    /// 帧指针寄存器
    pub frame_pointer: PhysicalRegister,
    /// 返回地址寄存器 (用于存储返回地址)
    pub return_address: PhysicalRegister,
    /// 代数效应栈指针寄存器
    pub effect_stack_pointer: PhysicalRegister,
    /// 代数效应 payload 寄存器（用于 resume/perform 传递值）
    pub effect_payload_register: PhysicalRegister,
    /// 代数效应 handler 匹配时保存 tag 的寄存器
    pub effect_tag_register: PhysicalRegister,
    /// 代数效应 resume 时保存跳转目标的寄存器
    pub effect_resume_temp: PhysicalRegister,
    /// 临时寄存器 (可以自由使用)
    pub temp_registers: Vec<PhysicalRegister>,
    /// 栈对齐要求（字节）
    pub stack_alignment: usize,
    /// 是否使用系统SP（需要硬件对齐）
    pub use_system_stack_pointer: bool,
}

impl CC for CallingConvention {
    fn is_caller_saved(&self, reg: PhysicalRegister) -> bool {
        self.caller_saved.contains(&reg)
    }

    fn is_callee_saved(&self, reg: PhysicalRegister) -> bool {
        self.callee_saved.contains(&reg)
    }
}

impl Default for CallingConvention {
    fn default() -> Self {
        Self::standard()
    }
}

impl CallingConvention {
    /// 根据目标架构名称返回对应的调用约定
    ///
    /// 支持的目标: "x86_64", "riscv64", "aarch64"
    /// 对于未知目标，回退到 standard()（编译时决定）
    pub fn for_target(target: &str) -> Self {
        match target {
            "x86_64" | "x86" => Self::standard_x86_64(),
            "riscv64" | "rv64" => Self::standard_riscv64(),
            "aarch64" | "arm64" => Self::standard(),
            _ => Self::standard(),
        }
    }

    /// 创建当前目标架构的标准调用约定
    #[cfg(target_arch = "aarch64")]
    pub fn standard() -> Self {
        let mut caller_saved = HashSet::new();
        // x0-x9, x12-x15 是 caller-saved
        // x10(vm_sp), x11(vm_fp) 作为 callee-saved，与 x86_64 的 R10/R11 一致
        // x16/x17 是 JIT 内部 scratch (IP0/IP1)，x18 是 macOS/Apple Silicon 平台保留寄存器，
        // 均不可参与寄存器分配或 caller-saved 集合
        for reg in 0..=9u8 {
            caller_saved.insert(reg);
        }
        for reg in 12..=15u8 {
            caller_saved.insert(reg);
        }

        let mut callee_saved = HashSet::new();
        // x10(vm_sp), x11(vm_fp), x19-x28 是 callee-saved
        callee_saved.insert(REG_X10);
        callee_saved.insert(REG_X11);
        for reg in 19..=28u8 {
            callee_saved.insert(reg);
        }

        Self {
            // 参数传递使用 X0-X7（AAPCS64），但 X0 也是返回值寄存器。
            // 将 X0 从 argument_registers 中移除，避免参数 pop 阶段与返回值冲突。
            // 实际函数调用参数传递仍使用 X0-X7（通过 LIR CallIndirect 的 arg_regs）。
            // 移除后：第1个参数映射 X1, 第2个映射 X2, ...，第7个映射 X7。
            // 这意味着参数寄存器从 X1 开始，最多 7 个（X1-X7），与 x86_64 类似（
            // x86_64 的 argument_registers 是 [7,6,2,1,8,9]，不包含返回值寄存器 RAX=0）。
            argument_registers: vec![
                REG_X1, REG_X2, REG_X3, REG_X4, REG_X5, REG_X6, REG_X7,
            ],
            return_register: REG_X0,
            caller_saved,
            callee_saved,
            stack_pointer: REG_X10,   // vm_sp（与 x86_64 的 R10 一致）
            frame_pointer: REG_X11,    // vm_fp（与 x86_64 的 R11 一致）
            return_address: REG_X30,
            effect_stack_pointer: REG_X12,
            effect_payload_register: REG_X0,
            effect_tag_register: REG_X9,   // 改用 X9（之前 X10 与 vm_sp 冲突）
            effect_resume_temp: REG_X15,
            temp_registers: {
                let mut temps = Vec::new();
                temps.extend_from_slice(&[
                    REG_X0, REG_X1, REG_X2, REG_X3, REG_X4, REG_X5, REG_X6, REG_X7,
                ]);
                temps.extend_from_slice(&[
                    REG_X8, REG_X9, REG_X12, REG_X13, REG_X14, REG_X15,
                ]);
                // 排除 X16/X17 (JIT scratch) 与 X18 (Apple Silicon 平台保留寄存器)
                for reg in 19..=28u8 {
                    temps.push(reg);
                }
                temps
            },
            stack_alignment: 16,
            use_system_stack_pointer: true,
        }
    }

    /// 创建当前目标架构的标准调用约定 (x86-64 System V ABI)
    #[cfg(target_arch = "x86_64")]
    pub fn standard() -> Self {
        Self::standard_x86_64()
    }

    /// x86-64 System V ABI 调用约定（不依赖 cfg(target_arch)，可跨平台调用）
    pub fn standard_x86_64() -> Self {
        // x86-64 System V ABI:
        // Caller-saved (易失): RAX, RCX, RDX, RSI, RDI, R8, R9
        // 注意：R10 和 R11 被 x86 JIT 用作 vm_sp 和 vm_fp，不能作为通用寄存器
        // Callee-saved (非易失): RBX, RSP, RBP, R10(vm_sp), R11(vm_fp), R12, R13, R14, R15
        // 参数传递: RDI, RSI, RDX, RCX, R8, R9
        // 返回值: RAX
        //
        // 寄存器编号映射（Karte 虚拟编号 → x86_64 硬件寄存器）：
        // 0→RAX, 1→RCX, 2→RDX, 3→RBX, 4→RSP, 5→RBP, 6→RSI, 7→RDI, 8→R8, 9→R9, 10→R10, 11→R11, 12→R12, 13→R13, 14→R14, 15→R15

        let caller_saved: HashSet<PhysicalRegister> = [
            0u8,  // RAX - 返回值
            1u8,  // RCX - 参数4
            2u8,  // RDX - 参数3
            6u8,  // RSI - 参数2
            7u8,  // RDI - 参数1
            8u8,  // R8  - 参数5
            9u8,  // R9  - 参数6
        ].into_iter().collect();

        let callee_saved: HashSet<PhysicalRegister> = [
            3u8,   // RBX - callee-saved
            10u8,  // R10 - vm_sp
            11u8,  // R11 - vm_fp
            12u8,  // R12 - callee-saved (effect 栈指针)
            13u8,  // R13 - callee-saved
            14u8,  // R14 - callee-saved
            15u8,  // R15 - callee-saved
        ].into_iter().collect();

        Self {
            // System V ABI: RDI, RSI, RDX, RCX, R8, R9
            argument_registers: vec![7, 6, 2, 1, 8, 9],
            return_register: 0,
            caller_saved,
            callee_saved,
            stack_pointer: 10,  // R10 (vm_sp)
            frame_pointer: 11,  // R11 (vm_fp)
            return_address: 9,  // R9
            effect_stack_pointer: 12,  // R12
            effect_payload_register: 0,  // RAX
            effect_tag_register: 8,  // R8
            effect_resume_temp: 5,  // RBP — callee-saved，不参与溢出参数传递，专门用于 CallIndirect 函数指针
            temp_registers: vec![7, 6, 2, 1, 8, 9, 0, 3, 13, 14, 15],
            stack_alignment: 16,
            use_system_stack_pointer: true,
        }
    }

    /// RISC-V 64-bit 调用约定（Karte 虚拟编号体系）
    ///
    /// Karte 虚拟编号 → RISC-V 硬件寄存器映射（见 riscv_compiler.rs 的 map_register）：
    ///   0→a0(x10), 1→a1(x11), 2→a2(x12), 3→a3(x13), 4→a4(x14),
    ///   5→a5(x15), 6→a6(x16), 7→a7(x17), 8→t0(x5), 9→t1(x6),
    ///   10→sp(x2)=vm_sp, 11→s0/fp(x8)=vm_fp, 12→s1(x9)=effect_sp,
    ///   13-22→s2-s11(x18-x27)=callee-saved, 23-26→t3-t6(x28-x31)=temp,
    ///   27→ra(x1)=return_address
    ///
    /// RISC-V ABI 参数传递: a0-a7 (Karte 编号 0-7)
    /// 返回值: a0 (Karte 编号 0)
    /// Callee-saved: s0-s11 (Karte 编号 11, 12, 13-22)
    /// Caller-saved: a0-a7, t0-t6, ra (Karte 编号 0-9, 23-27)
    pub fn standard_riscv64() -> Self {
        // Caller-saved (易失): a0-a7, t0-t6, ra
        let caller_saved: HashSet<PhysicalRegister> = [
            0u8,  // a0 (参数1/返回值)
            1u8,  // a1 (参数2)
            2u8,  // a2 (参数3)
            3u8,  // a3 (参数4)
            4u8,  // a4 (参数5)
            5u8,  // a5 (参数6)
            6u8,  // a6 (参数7)
            7u8,  // a7 (参数8)
            8u8,  // t0
            9u8,  // t1
            23u8, // t3
            24u8, // t4
            25u8, // t5
            26u8, // t6
            27u8, // ra
        ].into_iter().collect();

        // Callee-saved (非易失): s1-s11
        // 注意: s0=11(vm_fp) 和 sp=10(vm_sp) 是虚拟栈指针，不作为 callee-saved
        // s1=12(effect_stack_pointer), s2-s11=13-22
        let callee_saved: HashSet<PhysicalRegister> = [
            12u8,  // s1 (effect_stack_pointer)
            13u8,  // s2
            14u8,  // s3
            15u8,  // s4
            16u8,  // s5
            17u8,  // s6
            18u8,  // s7
            19u8,  // s8
            20u8,  // s9
            21u8,  // s10
            22u8,  // s11
        ].into_iter().collect();

        Self {
            // RISC-V ABI: a0-a7 (Karte 虚拟编号 0-7)
            argument_registers: vec![0, 1, 2, 3, 4, 5, 6, 7],
            return_register: 0,  // a0
            caller_saved,
            callee_saved,
            stack_pointer: 10,   // sp (vm_sp)
            frame_pointer: 11,   // s0/fp (vm_fp)
            return_address: 27,  // ra
            effect_stack_pointer: 12,  // s1
            effect_payload_register: 0,  // a0
            effect_tag_register: 8,  // t0
            effect_resume_temp: 9,  // t1
            temp_registers: vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 23, 24, 25, 26],
            stack_alignment: 16,
            use_system_stack_pointer: true,
        }
    }

    /// 获取指定数量的参数寄存器
    pub fn get_argument_registers(&self, count: usize) -> Vec<PhysicalRegister> {
        self.argument_registers
            .iter()
            .take(count)
            .copied()
            .collect()
    }

    /// 检查是否是特殊寄存器（SP、FP、RA）
    pub fn is_special_register(&self, reg: Register) -> bool {
        matches!(reg, Register::Physical(_))
    }

    /// 获取可用于寄存器分配的通用寄存器
    pub fn get_allocatable_registers(&self) -> Vec<PhysicalRegister> {
        // 🔧 精简保留列表：释放不需要全局保留的寄存器
        //
        // 全局保留:
        // - R0(return_register/RAX): 函数返回值
        // - R10(stack_pointer/vm_sp): 虚拟栈指针
        // - R11(frame_pointer/vm_fp): 虚拟帧指针
        // - R12(effect_stack_pointer): effect 栈指针
        //   虽然 EffectLoweringPass 在 regalloc 前生成了 Physical(12) 使用，
        //   但 lifetime analysis 对 Physical 寄存器的处理不够完善，
        //   在部分函数中 R12 被错误分配给其他变量
        //
        // 不全局保留（按需占用）:
        // - R8(effect_tag_register): 只在含 effect 操作的函数中使用
        //   EffectLoweringPass 在 regalloc 前运行，Physical(8) 被自动预分配
        // - R9(return_address): 只在 Call lowering 时临时使用
        // - R0(effect_payload_register): 与 return_register 相同
        //
        // 效果: 可分配寄存器从 8 个增加到 10 个（+25%）
        let reserved = [
            self.return_register,
            self.stack_pointer,
            self.frame_pointer,
            self.effect_stack_pointer,
        ];

        // 额外排除（架构特定）：
        // x86_64: RSP(4) 和 RBP(5) 是 x86 硬件栈指针和帧指针
        // RISC-V: ra(27) 硬件返回地址，t0(8)/t1(9) 是 codegen 隐式临时寄存器
        //   riscv_compiler.rs 在返回、比较等操作中使用 Karte #8(t0) 作为临时寄存器
        //   （不在 LIR 中体现，但编译器隐式依赖）
        // AArch64: X16(IP0) 和 X17(IP1) 被 codegen 用作临时寄存器，
        //   X18 是 Apple Silicon/macOS OS 保留的平台寄存器
        let extra_reserved: &[PhysicalRegister] =
            if self.argument_registers == vec![7u8, 6, 2, 1, 8, 9] {
                &[4, 5] // x86_64 的 RSP, RBP
            } else if self.argument_registers == vec![0u8, 1, 2, 3, 4, 5, 6, 7] {
                &[8, 9, 27] // RISC-V 的 t0, t1(隐式临时), ra
            } else {
                &[16, 17, 18] // AArch64 的 X16(IP0), X17(IP1), X18(平台保留)
            };

        // 确定最大的寄存器编号：从 callee_saved + caller_saved + temp_registers 中取最大值
        let max_reg = self.caller_saved.iter()
            .chain(self.callee_saved.iter())
            .chain(self.temp_registers.iter())
            .chain(self.argument_registers.iter())
            .copied()
            .max()
            .unwrap_or(15);

        (0..=max_reg)
            .filter(|&reg| {
                !reserved.contains(&reg) && !extra_reserved.contains(&reg)
            })
            .collect()
    }

    /// 获取溢出参数寄存器列表（callee-saved，用于传递超过 argument_registers 的参数）
    ///
    /// 使用 callee-saved 寄存器传递溢出参数：R13, R14, R15, RBX, R12（共 5 个）。
    /// 所有溢出寄存器都会被 callee prologue 保存/恢复，因此可以安全地用于参数传递。
    ///
    /// 排除的 callee-saved：
    /// - R10(10): vm_sp（虚拟栈指针）
    /// - R11(11): vm_fp（虚拟帧指针）
    /// - RBP(5):  effect_resume_temp（CallIndirect 函数指针临时寄存器）
    pub fn overflow_argument_registers(&self) -> Vec<PhysicalRegister> {
        #[cfg(target_arch = "x86_64")]
        {
            // x86_64 callee-saved 寄存器（排除 vm_sp/R10, vm_fp/R11）
            // R13, R14, R15, RBX, R12 — 5 个溢出寄存器
            vec![13, 14, 15, 3, 12]
        }
        #[cfg(target_arch = "aarch64")]
        {
            // AArch64 callee-saved 寄存器（X19-X28）作为溢出参数寄存器
            // 排除 vm_sp(当前是 SP=31，不在 callee-saved 中) 和 vm_fp(X29)
            // X19-X28 共 10 个 callee-saved，去掉 X29(FP) = 9 个可用
            vec![19, 20, 21, 22, 23, 24, 25, 26, 27, 28]
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            vec![]
        }
    }

    /// 获取通过寄存器传递的参数总数（argument_registers + overflow_argument_registers）
    ///
    /// 超过此数量的参数通过虚拟栈传递。
    pub fn register_passing_limit(&self) -> usize {
        self.argument_registers.len() + self.overflow_argument_registers().len()
    }
}

/// 函数调用上下文
#[derive(Debug, Clone)]
pub struct CallContext {
    /// 调用约定
    pub convention: CallingConvention,
    /// 参数数量
    pub arg_count: usize,
    /// 是否有返回值
    pub has_return_value: bool,
    /// 调用前需要保存的寄存器
    pub registers_to_save: Vec<PhysicalRegister>,
}

impl CallContext {
    /// 创建函数调用上下文
    pub fn new(convention: CallingConvention, arg_count: usize, has_return_value: bool) -> Self {
        Self {
            convention,
            arg_count,
            has_return_value,
            registers_to_save: Vec::new(),
        }
    }

    /// 设置需要保存的寄存器
    pub fn set_registers_to_save(&mut self, live_registers: &[PhysicalRegister]) {
        self.registers_to_save = self.convention.get_caller_save_registers(live_registers);
    }

    /// 获取参数传递的寄存器分配
    pub fn get_argument_allocation(&self) -> Vec<PhysicalRegister> {
        self.convention.get_argument_registers(self.arg_count)
    }

    /// 获取返回值寄存器
    pub fn get_return_register(&self) -> Option<PhysicalRegister> {
        if self.has_return_value {
            Some(self.convention.return_register)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_standard_calling_convention() {
        let cc = CallingConvention::standard();

        // 验证特殊寄存器不被分配
        let allocatable = cc.get_allocatable_registers();
        assert!(!allocatable.contains(&cc.return_register), "返回值寄存器不应被分配");
        assert!(!allocatable.contains(&cc.stack_pointer), "栈指针不应被分配");
        assert!(!allocatable.contains(&cc.frame_pointer), "帧指针不应被分配");
        // R8/R9/R12 不再全局保留——EffectLoweringPass 在 regalloc 前运行，
        // 含 effect 操作的函数会自动占用这些寄存器

        // aarch64 特有检查
        #[cfg(target_arch = "aarch64")]
        {
            // X16/X17 是 JIT 内部 scratch 寄存器，X18 是 Apple Silicon/macOS 平台保留寄存器
            for &(reg, name) in &[
                (REG_X16, "X16 (JIT scratch)"),
                (REG_X17, "X17 (JIT scratch)"),
                (REG_X18, "X18 (platform reserved)"),
            ] {
                assert!(
                    !allocatable.contains(&reg),
                    "{} 不应在可分配寄存器中",
                    name
                );
                assert!(
                    !cc.temp_registers.contains(&reg),
                    "{} 不应在 temp_registers 中",
                    name
                );
                assert!(
                    !cc.caller_saved.contains(&reg),
                    "{} 不应在 caller_saved 中",
                    name
                );
            }
        }

        // x86_64 特有检查
        #[cfg(target_arch = "x86_64")]
        {
            // vm_sp (R10) 和 vm_fp (R11) 不应被分配
            assert!(!allocatable.contains(&10), "R10(vm_sp) 不应被分配");
            assert!(!allocatable.contains(&11), "R11(vm_fp) 不应被分配");
            // 硬件 RSP 和 RBP 也不能分配
            assert!(!allocatable.contains(&4), "RSP 不应被分配");
            assert!(!allocatable.contains(&5), "RBP 不应被分配");
        }

        // 验证有足够的可分配寄存器
        assert!(allocatable.len() > 3, "应该包含更多可分配寄存器");
    }

    #[test]
    fn test_call_context() {
        let cc = CallingConvention::standard();
        let mut ctx = CallContext::new(cc.clone(), 2, true);

        // 验证参数分配
        let arg_regs = ctx.get_argument_allocation();
        assert_eq!(arg_regs.len(), 2);

        // 验证返回值寄存器
        assert!(ctx.get_return_register().is_some());
    }

    #[test]
    fn test_caller_callee_classification() {
        let cc = CallingConvention::standard();

        // 返回值寄存器应该是 caller-saved
        assert!(cc.is_caller_saved(cc.return_register));

        // 栈指针应该是 callee-saved
        assert!(cc.is_callee_saved(cc.stack_pointer));

        // 帧指针应该是 callee-saved
        assert!(cc.is_callee_saved(cc.frame_pointer));
    }
}
