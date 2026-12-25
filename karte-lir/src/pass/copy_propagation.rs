//! Copy Propagation + Store-Load Forwarding Pass
//!
//! Copy Propagation: `Move rX, rY` 后续使用 rX 的地方替换为 rY
//! Store-Load Forwarding: Store64 [addr+offset] = val 后续 Load64 rX, [addr+offset] 替换为 Move rX, val
//!
//! 安全性保证：
//! - 仅传播虚拟寄存器（Physical 寄存器不传播）
//! - 所有可能定义寄存器的指令均触发精确失效
//! - 不向 Phi 指令传播（Phi 操作数属于前驱基本块）
//! - 控制流标签、跳转、Effect 指令处清空映射（保守安全）
//! - Store-Load 转发在 Call/Syscall/Effect/非同类 Store 处清空，并在不同基址 Store64 时按别名保守失效

use super::instruction_info;
use super::instruction_transformer::IndexInstructionTransformer;
use super::{AnalysisManager, FunctionPass, PassResult};
use crate::{Instruction, LirFunction, Operand, Register};

/// 判断寄存器是否为物理寄存器
fn is_physical(reg: Register) -> bool {
    matches!(reg, Register::Physical(_))
}

/// 获取指令中所有被定义（写入）的寄存器（委托至权威的 `instruction_info`）
fn defs(instr: &Instruction) -> Vec<Register> {
    instruction_info::defined_registers(instr)
}

/// 替换操作数中的寄存器引用
fn replace_op(op: &mut Operand, from: Register, to: &Operand) -> bool {
    if let Operand::Register { id } = op {
        if *id == from {
            *op = to.clone();
            return true;
        }
    }
    false
}

/// 替换指令中安全的 src Operand（不碰 dst，不碰 Phi，不破坏 Call args/arg_operands 一致性）
fn replace_uses(instr: &mut Instruction, from: Register, to: &Operand) -> bool {
    let mut c = false;
    match instr {
        Instruction::Move { src, .. } => c |= replace_op(src, from, to),
        Instruction::Store64 { src, .. }
        | Instruction::Store32 { src, .. }
        | Instruction::Store8 { src, .. } => c |= replace_op(src, from, to),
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
        | Instruction::CompareSet { src1, src2, .. } => {
            c |= replace_op(src1, from, to);
            c |= replace_op(src2, from, to);
        }
        Instruction::BitNot { src, .. }
        | Instruction::IntCast { src, .. }
        | Instruction::FloatNeg { src, .. }
        | Instruction::FloatSqrt { src, .. }
        | Instruction::IntToFloat { src, .. }
        | Instruction::FloatToInt { src, .. }
        | Instruction::FloatCast { src, .. } => {
            c |= replace_op(src, from, to)
        }
        Instruction::FloatAdd { src1, src2, .. }
        | Instruction::FloatSub { src1, src2, .. }
        | Instruction::FloatMul { src1, src2, .. }
        | Instruction::FloatDiv { src1, src2, .. }
        | Instruction::FloatCompareSet { src1, src2, .. }
        | Instruction::FloatBranch { src1, src2, .. } => {
            c |= replace_op(src1, from, to);
            c |= replace_op(src2, from, to);
        }
        Instruction::Call {
            args, arg_operands, ..
        }
        | Instruction::CallIndirect {
            args, arg_operands, ..
        } => {
            // 仅在 args 为空（降级前纯 arg_operands 形式）时传播，避免与 args 失步
            if args.is_empty() {
                for a in arg_operands {
                    c |= replace_op(a, from, to);
                }
            }
        }
        Instruction::Return { value, .. } => {
            if let Some(r) = value {
                if *r == from {
                    if let Operand::Register { id } = to {
                        if !is_physical(*id) {
                            *value = Some(*id);
                            c = true;
                        }
                    }
                }
            }
        }
        Instruction::StructFieldStore { src, .. } => c |= replace_op(src, from, to),
        // Phi 的 incoming 属于前驱块，不能使用当前块的 copy_map 替换
        Instruction::Phi { .. } => {}
        _ => {}
    }
    c
}

/// 判断指令是否是控制流边界（委托至权威的 `instruction_info`）
fn is_control_flow_boundary(instr: &Instruction) -> bool {
    instruction_info::is_control_flow_boundary(instr)
}

// ============================================================
// CopyPropagation
// ============================================================

pub struct CopyPropagation;

impl CopyPropagation {
    pub fn new() -> Self {
        Self
    }

    fn optimize_function(&self, function: &mut LirFunction) -> bool {
        use std::collections::HashMap;
        let mut changed = false;
        let mut transformer = IndexInstructionTransformer::new();
        let mut copy_map: HashMap<Register, Operand> = HashMap::new();
        // 反向索引：src_reg -> 引用该 src_reg 的 dst_reg 列表，使 def 失效达到均摊 O(1)
        let mut rev_map: HashMap<Register, Vec<Register>> = HashMap::new();

        for (i, instr) in function.instructions.iter().enumerate() {
            if is_control_flow_boundary(instr) {
                copy_map.clear();
                rev_map.clear();
                continue;
            }

            // O(1) 仅查询当前指令实际使用的寄存器（不修改 Phi）
            let mut new_instr = instr.clone();
            let mut instr_changed = false;
            if !matches!(instr, Instruction::Phi { .. }) && !copy_map.is_empty() {
                let mut used = instruction_info::used_registers(&new_instr);
                used.sort_by_key(|r| r.id());
                used.dedup();
                for from_reg in used {
                    if let Some(to_op) = copy_map.get(&from_reg) {
                        instr_changed |= replace_uses(&mut new_instr, from_reg, to_op);
                    }
                }
            }
            if instr_changed {
                transformer.replace(i, new_instr.clone());
                changed = true;
            }

            // 均摊 O(1) 清除被重定义的寄存器及其反向引用
            for def_reg in defs(&new_instr) {
                copy_map.remove(&def_reg);
                if let Some(dependents) = rev_map.remove(&def_reg) {
                    for dep in dependents {
                        if let Some(Operand::Register { id }) = copy_map.get(&dep) {
                            if *id == def_reg {
                                copy_map.remove(&dep);
                            }
                        }
                    }
                }
            }

            // Move: 仅建立虚拟寄存器到虚拟寄存器的复制映射。
            // 不直接传播 Immediate 到算术/比较指令，避免在 x86/AArch64 上破坏
            // `Compare(Reg, _)` 约束或截断超过 i32 范围的 64 位立即数（常量折叠由 ConstantFolding 负责）。
            if let Instruction::Move { dst, src, .. } = &new_instr {
                if !is_physical(*dst) {
                    if let Operand::Register { id } = src {
                        let eff = copy_map.get(id).cloned().unwrap_or_else(|| src.clone());
                        if let Operand::Register { id: eff_id } = eff {
                            if !is_physical(eff_id) && eff_id != *dst {
                                copy_map.insert(*dst, eff);
                                rev_map.entry(eff_id).or_default().push(*dst);
                            }
                        }
                    }
                }
            }

            // copy_map 仅含虚拟寄存器，调用/运行时指令无需清理虚拟->虚拟映射
            let _ = instruction_info::clobbers_caller_saved_registers(&new_instr);
        }

        let (applied, ..) = transformer.apply_to_function(function);
        changed || applied
    }
}

impl Default for CopyPropagation {
    fn default() -> Self {
        Self::new()
    }
}

impl FunctionPass for CopyPropagation {
    fn name(&self) -> &str {
        "copy_propagation"
    }
    fn description(&self) -> &str {
        "Copy Propagation - 基本块内安全的虚拟寄存器复制传播"
    }
    fn run_on_function(&mut self, f: &mut LirFunction, _: &mut AnalysisManager) -> PassResult {
        if self.optimize_function(f) {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }
    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["def-use", "liveness"]
    }
}

// ============================================================
// Store-Load Forwarding
// ============================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MemLoc {
    addr: Register,
    offset: i64,
}

pub struct StoreLoadForwarding;

impl StoreLoadForwarding {
    pub fn new() -> Self {
        Self
    }

    fn clobbers_memory(instr: &Instruction) -> bool {
        instruction_info::clobbers_memory(instr)
    }

    fn optimize_function(&self, function: &mut LirFunction) -> bool {
        use std::collections::HashMap;
        let mut changed = false;
        let mut transformer = IndexInstructionTransformer::new();
        let mut store_map: HashMap<MemLoc, Operand> = HashMap::new();

        for (i, instr) in function.instructions.iter().enumerate() {
            if is_control_flow_boundary(instr) {
                store_map.clear();
                continue;
            }

            if Self::clobbers_memory(instr) {
                store_map.clear();
                continue;
            }

            match instr {
                Instruction::Store64 {
                    addr, offset, src, ..
                } => {
                    // 别名保守性：向不同基址寄存器写入可能与其它基址别名，仅保留同基址下不同偏移的记录
                    store_map.retain(|k, _| k.addr == *addr && k.offset != *offset);
                    if !matches!(src, Operand::Memory { .. } | Operand::StructField { .. }) {
                        store_map.insert(
                            MemLoc {
                                addr: *addr,
                                offset: *offset,
                            },
                            src.clone(),
                        );
                    }
                }
                Instruction::Load64 {
                    dst,
                    addr,
                    offset,
                    span,
                } => {
                    let loc = MemLoc {
                        addr: *addr,
                        offset: *offset,
                    };
                    if let Some(val) = store_map.get(&loc) {
                        if *dst != *addr {
                            transformer.replace(
                                i,
                                Instruction::Move {
                                    dst: *dst,
                                    src: val.clone(),
                                    span: *span,
                                },
                            );
                            changed = true;
                        }
                    }
                }
                _ => {}
            }

            // 清除因重定义而失效的映射
            for def_reg in defs(instr) {
                store_map.retain(|k, v| {
                    if k.addr == def_reg {
                        return false;
                    }
                    if let Operand::Register { id } = v {
                        if *id == def_reg {
                            return false;
                        }
                    }
                    true
                });
            }
        }

        let (applied, ..) = transformer.apply_to_function(function);
        changed || applied
    }
}

impl Default for StoreLoadForwarding {
    fn default() -> Self {
        Self::new()
    }
}

impl FunctionPass for StoreLoadForwarding {
    fn name(&self) -> &str {
        "store_load_forwarding"
    }
    fn description(&self) -> &str {
        "Store-Load Forwarding - 基本块内别名保守的 Store64 到 Load64 转发"
    }
    fn run_on_function(&mut self, f: &mut LirFunction, _: &mut AnalysisManager) -> PassResult {
        if self.optimize_function(f) {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }
    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["def-use", "liveness", "memory"]
    }
}
