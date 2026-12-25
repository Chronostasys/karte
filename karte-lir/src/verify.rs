//! 严格 LIR 验证器
//!
//! 在各编译/优化阶段验证 LIR 函数与程序的结构完整性：
//! - 函数内无重复 `LabelId` 定义
//! - 所有跳转指令目标 `LabelId` 均指向本函数内标签或程序内已知函数标签
//! - SSA 阶段检查 `Phi` 节点位置与前驱标签合法性
//! - `PhiEliminationPass` 之后禁止残留 `Phi` 指令
//! - 寄存器分配之后禁止残留 `Register::Virtual` 操作数

use crate::pass::instruction_info;
use crate::{Instruction, LabelId, LirFunction, LirProgram, Register};
use std::collections::{HashMap, HashSet};
use std::fmt;

/// LIR 验证阶段
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyStage {
    /// SSA 之前（基础控制流和标签结构检查）
    PreSsa,
    /// SSA 阶段（额外检查 Phi 节点结构与放置位置）
    Ssa,
    /// Phi 消除之后（禁止残留 Phi 指令）
    PostPhiElimination,
    /// 寄存器分配与栈帧降级之后（禁止残留 Phi 指令与虚拟寄存器）
    PostRegisterAllocation,
}

/// LIR 验证错误
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LirVerifyError {
    /// 同一函数内存在重复标签定义
    DuplicateLabel {
        function: String,
        label: LabelId,
        first_index: usize,
        duplicate_index: usize,
    },
    /// 跳转指令引用了未定义的标签
    UndefinedJumpTarget {
        function: String,
        instruction_index: usize,
        target: LabelId,
    },
    /// 在不允许 Phi 的阶段残留了 Phi 指令
    StrayPhiInstruction {
        function: String,
        instruction_index: usize,
        stage: VerifyStage,
    },
    /// Phi 指令未放置在基本块起始处（仅允许位于 Label 或其它 Phi 之后）
    InvalidPhiPlacement {
        function: String,
        instruction_index: usize,
    },
    /// Phi 指令的 incoming 列表为空
    EmptyPhiIncoming {
        function: String,
        instruction_index: usize,
        dst: Register,
    },
    /// Phi 指令引用了未定义的前驱块标签
    UndefinedPhiPredecessorLabel {
        function: String,
        instruction_index: usize,
        label: LabelId,
    },
    /// Phi 指令包含重复的前驱块标签
    DuplicatePhiPredecessorLabel {
        function: String,
        instruction_index: usize,
        label: LabelId,
    },
    /// 在寄存器分配后仍然残留虚拟寄存器
    StrayVirtualRegister {
        function: String,
        instruction_index: usize,
        register: Register,
    },
}

impl fmt::Display for LirVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LirVerifyError::DuplicateLabel {
                function,
                label,
                first_index,
                duplicate_index,
            } => write!(
                f,
                "function `{}`: duplicate label {:?} at instruction {} (first defined at {})",
                function, label, duplicate_index, first_index
            ),
            LirVerifyError::UndefinedJumpTarget {
                function,
                instruction_index,
                target,
            } => write!(
                f,
                "function `{}`: instruction {} jumps to undefined label {:?}",
                function, instruction_index, target
            ),
            LirVerifyError::StrayPhiInstruction {
                function,
                instruction_index,
                stage,
            } => write!(
                f,
                "function `{}`: stray Phi instruction at index {} in stage {:?}",
                function, instruction_index, stage
            ),
            LirVerifyError::InvalidPhiPlacement {
                function,
                instruction_index,
            } => write!(
                f,
                "function `{}`: Phi instruction at index {} is not at basic block header",
                function, instruction_index
            ),
            LirVerifyError::EmptyPhiIncoming {
                function,
                instruction_index,
                dst,
            } => write!(
                f,
                "function `{}`: Phi instruction at index {} for {:?} has empty incoming list",
                function, instruction_index, dst
            ),
            LirVerifyError::UndefinedPhiPredecessorLabel {
                function,
                instruction_index,
                label,
            } => write!(
                f,
                "function `{}`: Phi instruction at index {} references undefined predecessor label {:?}",
                function, instruction_index, label
            ),
            LirVerifyError::DuplicatePhiPredecessorLabel {
                function,
                instruction_index,
                label,
            } => write!(
                f,
                "function `{}`: Phi instruction at index {} has duplicate predecessor label {:?}",
                function, instruction_index, label
            ),
            LirVerifyError::StrayVirtualRegister {
                function,
                instruction_index,
                register,
            } => write!(
                f,
                "function `{}`: stray virtual register {:?} at instruction {} after register allocation",
                function, register, instruction_index
            ),
        }
    }
}

impl std::error::Error for LirVerifyError {}

/// 提取跳转指令的目标标签（委托至权威的 `instruction_info`）
fn jump_target(instr: &Instruction) -> Option<LabelId> {
    instruction_info::jump_target(instr)
}

/// 收集单条指令中出现的所有寄存器（委托至权威的 `instruction_info`）
fn collect_all_instruction_registers(instr: &Instruction) -> Vec<Register> {
    let mut regs = instruction_info::defined_registers(instr);
    regs.extend(instruction_info::used_registers(instr));
    regs
}

/// 在给定已知跨函数标签集合的情况下验证单个 LIR 函数
pub fn verify_lir_function_with_known_labels(
    function: &LirFunction,
    stage: VerifyStage,
    known_function_labels: &HashSet<LabelId>,
) -> std::result::Result<(), Vec<LirVerifyError>> {
    let mut errors = Vec::new();
    let mut local_labels: HashMap<LabelId, usize> = HashMap::new();

    // 第一遍：收集所有本函数标签并检查重复定义
    for (idx, instr) in function.instructions.iter().enumerate() {
        if let Instruction::Label { id, .. } = instr {
            if let Some(&first_index) = local_labels.get(id) {
                errors.push(LirVerifyError::DuplicateLabel {
                    function: function.name.clone(),
                    label: *id,
                    first_index,
                    duplicate_index: idx,
                });
            } else {
                local_labels.insert(*id, idx);
            }
        }
    }

    // 第二遍：检查跳转目标、Phi 结构/放置位置，以及寄存器分配后的虚拟寄存器残留
    let mut in_block_header = true;
    for (idx, instr) in function.instructions.iter().enumerate() {
        // 1. 跳转目标检查
        if let Some(target) = jump_target(instr) {
            if !local_labels.contains_key(&target) && !known_function_labels.contains(&target) {
                errors.push(LirVerifyError::UndefinedJumpTarget {
                    function: function.name.clone(),
                    instruction_index: idx,
                    target,
                });
            }
        }

        // 2. Phi 检查
        match instr {
            Instruction::Label { .. } => {
                in_block_header = true;
            }
            Instruction::Phi { dst, incoming, .. } => match stage {
                VerifyStage::PreSsa => {
                    // PreSsa 阶段不禁止或强制 Phi，若存在则检查基本结构
                    if incoming.is_empty() {
                        errors.push(LirVerifyError::EmptyPhiIncoming {
                            function: function.name.clone(),
                            instruction_index: idx,
                            dst: *dst,
                        });
                    }
                }
                VerifyStage::Ssa => {
                    if !in_block_header {
                        errors.push(LirVerifyError::InvalidPhiPlacement {
                            function: function.name.clone(),
                            instruction_index: idx,
                        });
                    }
                    if incoming.is_empty() {
                        errors.push(LirVerifyError::EmptyPhiIncoming {
                            function: function.name.clone(),
                            instruction_index: idx,
                            dst: *dst,
                        });
                    }
                    let mut seen_preds = HashSet::new();
                    for (pred_label, _) in incoming {
                        if !seen_preds.insert(*pred_label) {
                            errors.push(LirVerifyError::DuplicatePhiPredecessorLabel {
                                function: function.name.clone(),
                                instruction_index: idx,
                                label: *pred_label,
                            });
                        }
                        if !local_labels.contains_key(pred_label) {
                            errors.push(LirVerifyError::UndefinedPhiPredecessorLabel {
                                function: function.name.clone(),
                                instruction_index: idx,
                                label: *pred_label,
                            });
                        }
                    }
                }
                VerifyStage::PostPhiElimination | VerifyStage::PostRegisterAllocation => {
                    errors.push(LirVerifyError::StrayPhiInstruction {
                        function: function.name.clone(),
                        instruction_index: idx,
                        stage,
                    });
                }
            },
            Instruction::Jump { .. }
            | Instruction::JumpEqual { .. }
            | Instruction::JumpNotEqual { .. }
            | Instruction::JumpGreater { .. }
            | Instruction::JumpLess { .. }
            | Instruction::JumpGreaterEqual { .. }
            | Instruction::JumpLessEqual { .. }
            | Instruction::FloatBranch { .. }
            | Instruction::Return { .. }
            | Instruction::Panic { .. } => {
                // 终结指令之后开启新基本块
                in_block_header = true;
            }
            _ => {
                in_block_header = false;
            }
        }

        // 3. 寄存器分配后检查是否残留虚拟寄存器
        if stage == VerifyStage::PostRegisterAllocation {
            for reg in collect_all_instruction_registers(instr) {
                if reg.is_virtual() {
                    errors.push(LirVerifyError::StrayVirtualRegister {
                        function: function.name.clone(),
                        instruction_index: idx,
                        register: reg,
                    });
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 验证单个 LIR 函数
pub fn verify_lir_function(
    function: &LirFunction,
    stage: VerifyStage,
) -> std::result::Result<(), Vec<LirVerifyError>> {
    verify_lir_function_with_known_labels(function, stage, &HashSet::new())
}

/// 在指定阶段验证整个 LIR 程序
pub fn verify_lir_program_at_stage(
    program: &LirProgram,
    stage: VerifyStage,
) -> std::result::Result<(), Vec<LirVerifyError>> {
    // 收集程序中所有函数的已知标签（入口标签用于降级后的跨函数 Call/Jump 目标）
    let mut known_function_labels = HashSet::new();
    for func in program.functions.values() {
        for instr in &func.instructions {
            if let Instruction::Label { id, .. } = instr {
                known_function_labels.insert(*id);
                break;
            }
        }
    }

    // 确定性顺序遍历函数
    let mut func_names: Vec<&String> = program.functions.keys().collect();
    func_names.sort();

    let mut all_errors = Vec::new();
    for name in func_names {
        let func = &program.functions[name];
        if let Err(errs) =
            verify_lir_function_with_known_labels(func, stage, &known_function_labels)
        {
            all_errors.extend(errs);
        }
    }

    if all_errors.is_empty() {
        Ok(())
    } else {
        Err(all_errors)
    }
}

/// 验证整个 LIR 程序（默认执行寄存器分配后完整验证，涵盖标签、跳转目标、无残留 Phi 及无残留虚拟寄存器）
pub fn verify_lir_program(program: &LirProgram) -> std::result::Result<(), Vec<LirVerifyError>> {
    verify_lir_program_at_stage(program, VerifyStage::PostRegisterAllocation)
}
