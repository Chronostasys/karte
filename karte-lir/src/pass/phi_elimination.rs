//! φ指令消除 Pass
//!
//! 将 SSA 形式的 `Phi` 指令降级为正确的并行复制序列：
//! 1. **Parallel Copy Resolver**：同一前驱边上所有目标 Phi 视为同步赋值，
//!    先发射目标不被剩余复制读取的 Move，遇到纯置换环（如 `a, b = b, a`）时
//!    自动分配临时虚拟寄存器破环，彻底消除 lost-copy 与 swap 污染。
//! 2. **Critical Edge Splitting**：当前驱基本块拥有多个后继（以条件跳转结尾）时，
//!    为被跳转命中的关键边拆分独立 trampoline 块（`Label(split) -> moves -> Jump(succ)`），
//!    为 fallthrough 关键边在条件跳转后、`Label(succ)` 之前插入专属移动序列，
//!    避免把某条出边的 Phi 赋值污染到另一条出边。
//!
//! 运行时机：Memory2Reg 之后、寄存器分配与指令降级之前。

use super::analysis::{ControlFlowGraph, ControlFlowNode};
use super::instruction_info;
use super::instruction_transformer::IndexInstructionTransformer;
use super::{AnalysisManager, FunctionPass, PassResult};
use crate::{Instruction, LabelId, LirFunction, Operand, Register};
use karte_diagnostics::Span;
use log::{debug, error, info};
use std::collections::{BTreeMap, HashSet};

/// φ指令消除 Pass
#[derive(Debug)]
pub struct PhiEliminationPass;

impl Default for PhiEliminationPass {
    fn default() -> Self {
        Self::new()
    }
}

/// 替换操作数中的指定寄存器
fn replace_reg_in_operand(op: &mut Operand, from: Register, to: Register) {
    match op {
        Operand::Register { id } => {
            if *id == from {
                *id = to;
            }
        }
        Operand::Memory { base, .. } => {
            if *base == from {
                *base = to;
            }
        }
        Operand::StructField { struct_addr, .. } => {
            if *struct_addr == from {
                *struct_addr = to;
            }
        }
        Operand::Immediate { .. } | Operand::Label { .. } | Operand::MemoryRef { .. } => {}
    }
}

/// 重定向条件跳转的目标标签，返回原目标标签（若该指令是条件跳转）
fn retarget_conditional_jump(instr: &Instruction, new_target: LabelId) -> Option<(Instruction, LabelId)> {
    match instr {
        Instruction::JumpEqual { target, span } => Some((
            Instruction::JumpEqual {
                target: new_target,
                span: *span,
            },
            *target,
        )),
        Instruction::JumpNotEqual { target, span } => Some((
            Instruction::JumpNotEqual {
                target: new_target,
                span: *span,
            },
            *target,
        )),
        Instruction::JumpLess { target, span } => Some((
            Instruction::JumpLess {
                target: new_target,
                span: *span,
            },
            *target,
        )),
        Instruction::JumpLessEqual { target, span } => Some((
            Instruction::JumpLessEqual {
                target: new_target,
                span: *span,
            },
            *target,
        )),
        Instruction::JumpGreater { target, span } => Some((
            Instruction::JumpGreater {
                target: new_target,
                span: *span,
            },
            *target,
        )),
        Instruction::JumpGreaterEqual { target, span } => Some((
            Instruction::JumpGreaterEqual {
                target: new_target,
                span: *span,
            },
            *target,
        )),
        Instruction::FloatBranch {
            condition,
            negate,
            src1,
            src2,
            target,
            is_f32,
            span,
        } => Some((
            Instruction::FloatBranch {
                condition: condition.clone(),
                negate: *negate,
                src1: src1.clone(),
                src2: src2.clone(),
                target: new_target,
                is_f32: *is_f32,
                span: *span,
            },
            *target,
        )),
        _ => None,
    }
}

/// 将同步并行复制 `dst_i := src_i` 线性化为顺序 `Move` 指令序列。
///
/// 算法：
/// 1. 过滤平凡自复制（`dst := Reg(dst)`）。
/// 2. 迭代寻找目标 `dst` 不被其他任何未发射复制读取的项，直接发射。
/// 3. 若剩余项全部构成置换环（例如 `a := b; b := a`），分配一个新虚拟寄存器 `tmp`，
///    发射 `mov tmp, dst0`，并将剩余复制源操作数中的 `dst0` 全部替换为 `tmp`，从而打破环。
pub(crate) fn resolve_parallel_copies(
    copies: &[(Register, Operand, Span)],
    function: &mut LirFunction,
) -> Vec<Instruction> {
    let mut pending: Vec<(Register, Operand, Span)> = copies
        .iter()
        .filter(|(dst, src, _)| !matches!(src, Operand::Register { id } if *id == *dst))
        .cloned()
        .collect();

    let mut result = Vec::with_capacity(pending.len() + 2);

    while !pending.is_empty() {
        // 寻找一个 dst 不被其他任何待发射复制读取的项
        let ready_idx = pending.iter().enumerate().find_map(|(idx, (dst, _, _))| {
            let is_read_by_other = pending.iter().enumerate().any(|(other_idx, (_, src, _))| {
                other_idx != idx && instruction_info::operand_registers(src).contains(dst)
            });
            if !is_read_by_other {
                Some(idx)
            } else {
                None
            }
        });

        if let Some(idx) = ready_idx {
            let (dst, src, span) = pending.remove(idx);
            result.push(Instruction::Move { dst, src, span });
        } else {
            // 纯置换环：保存 pending[0].dst 到临时虚拟寄存器以破环
            let dst0 = pending[0].0;
            let span0 = pending[0].2;
            let tmp = function.new_register();
            result.push(Instruction::Move {
                dst: tmp,
                src: Operand::Register { id: dst0 },
                span: span0,
            });
            for (_, src, _) in &mut pending {
                replace_reg_in_operand(src, dst0, tmp);
            }
        }
    }

    result
}

impl PhiEliminationPass {
    pub fn new() -> Self {
        Self
    }

    /// 消除函数中的所有 φ 指令，返回是否有修改
    fn eliminate_phi_instructions(
        &self,
        function: &mut LirFunction,
        cfg: &ControlFlowGraph,
    ) -> crate::Result<bool> {
        let mut transformer = IndexInstructionTransformer::new();

        // 预计算所有 Alloc 目标寄存器集合
        let alloc_regs: HashSet<Register> = function
            .instructions
            .iter()
            .filter_map(|instr| {
                if let Instruction::Alloc { dst, .. } = instr {
                    Some(*dst)
                } else {
                    None
                }
            })
            .collect();

        // 按 (pred_block_id, succ_block_id) 聚合同一条 CFG 边上的并行复制
        // 使用 BTreeMap 保证输出顺序完全确定
        let mut edge_copies: BTreeMap<(usize, usize), Vec<(Register, Operand, Span)>> =
            BTreeMap::new();
        let mut saw_any_phi = false;

        for node in &cfg.nodes {
            let (start, end) = node.instruction_range;
            let succ_block_id = node.block_id;

            for i in start..end {
                if i >= function.instructions.len() {
                    continue;
                }
                if let Instruction::Phi {
                    dst,
                    incoming,
                    span: _,
                } = &function.instructions[i]
                {
                    saw_any_phi = true;
                    debug!(
                        "🔧 处理φ指令 {} (block {}): dst={:?}, incoming={:?}",
                        i, succ_block_id, dst, incoming
                    );

                    // 移除 Phi 指令本身
                    transformer.remove(i);

                    // 跳过栈地址 Phi（值已由 lower.rs 的 phi_store_map Store64 传递）
                    if alloc_regs.contains(dst) {
                        debug!("🔧 跳过栈地址 Phi: dst={:?}", dst);
                        continue;
                    }

                    let phi_span = Span {
                        start: usize::MAX,
                        end: usize::MAX,
                    };

                    for (source_label, operand) in incoming {
                        if let Some(&pred_block_id) = cfg.label_to_block.get(source_label) {
                            edge_copies
                                .entry((pred_block_id, succ_block_id))
                                .or_default()
                                .push((*dst, operand.clone(), phi_span));
                        }
                    }
                }
            }
        }

        if !saw_any_phi {
            return Ok(false);
        }

        // 需要追加到函数末尾的关键边 trampoline 基本块
        let mut trampolines: Vec<Instruction> = Vec::new();
        let phi_span = Span {
            start: usize::MAX,
            end: usize::MAX,
        };

        for ((pred_block_id, succ_block_id), copies) in edge_copies {
            let pred_block = match cfg.get_node_by_id(pred_block_id) {
                Some(b) => b,
                None => continue,
            };
            let succ_block = match cfg.get_node_by_id(succ_block_id) {
                Some(b) => b,
                None => continue,
            };

            let resolved_moves = resolve_parallel_copies(&copies, function);
            if resolved_moves.is_empty() {
                continue;
            }

            let (pred_start, pred_end) = pred_block.instruction_range;
            let last_idx = if pred_end > pred_start && pred_end <= function.instructions.len() {
                Some(pred_end - 1)
            } else {
                None
            };

            let is_conditional_pred = last_idx
                .map(|idx| instruction_info::is_conditional_jump(&function.instructions[idx]))
                .unwrap_or(false);

            if pred_block.successors.len() > 1 && is_conditional_pred {
                // 关键边拆分：前驱以条件跳转结束且有多个后继
                let cond_idx = last_idx.unwrap();
                let cond_instr = function.instructions[cond_idx].clone();
                let taken_target = instruction_info::jump_target(&cond_instr);
                let taken_goes_to_succ = taken_target
                    .and_then(|lbl| cfg.label_to_block.get(&lbl).copied())
                    == Some(succ_block_id);
                let fallthrough_goes_to_succ = pred_block_id + 1 == succ_block_id;

                if taken_goes_to_succ {
                    // 拆分条件跳转的 taken 边 -> trampoline 块
                    let succ_label = taken_target.unwrap();
                    let split_label = function.new_label();
                    if let Some((retargeted, _)) =
                        retarget_conditional_jump(&cond_instr, split_label)
                    {
                        transformer.replace(cond_idx, retargeted);
                        trampolines.push(Instruction::Label {
                            id: split_label,
                            span: phi_span,
                        });
                        trampolines.extend(resolved_moves.iter().cloned());
                        trampolines.push(Instruction::Jump {
                            target: succ_label,
                            span: phi_span,
                        });
                        debug!(
                            "🔧 拆分关键边 (taken) block {} -> block {} via L{}",
                            pred_block_id, succ_block_id, split_label.0
                        );
                    }
                }

                if fallthrough_goes_to_succ {
                    // fallthrough 边：直接在条件跳转之后、succ 块标签之前插入，仅在 fallthrough 时执行
                    for mv in &resolved_moves {
                        transformer.insert(pred_end, mv.clone());
                    }
                    debug!(
                        "🔧 拆分关键边 (fallthrough) block {} -> block {} at pos {}",
                        pred_block_id, succ_block_id, pred_end
                    );
                }

                if !taken_goes_to_succ && !fallthrough_goes_to_succ {
                    // 兜底：非预期 CFG 拓扑，退回前驱末尾安全位置
                    let insert_pos = self.find_insertion_point(function, pred_block);
                    for mv in &resolved_moves {
                        transformer.insert(insert_pos, mv.clone());
                    }
                }
            } else {
                // 非关键边（前驱仅有一个后继，或无条件跳转/顺序流向 succ）
                let insert_pos = self.find_insertion_point(function, pred_block);
                debug!(
                    "🔧 在块 {} 末尾位置 {} 插入 {} 条并行复制降级 Move (目标块 {:?})",
                    pred_block_id,
                    insert_pos,
                    resolved_moves.len(),
                    succ_block.label
                );
                for mv in resolved_moves {
                    transformer.insert(insert_pos, mv);
                }
            }
        }

        // 应用所有原地删除/替换/插入
        let (applied, _, _, _) = transformer.apply_to_function(function);

        // 追加关键边 trampoline 块
        let added_trampolines = !trampolines.is_empty();
        function.instructions.extend(trampolines);

        Ok(applied || added_trampolines || saw_any_phi)
    }

    /// 找到在非关键边前驱基本块末尾插入指令的位置（所有终结控制流指令之前）
    fn find_insertion_point(
        &self,
        function: &LirFunction,
        block: &ControlFlowNode,
    ) -> usize {
        let (start, end) = block.instruction_range;
        let mut last_non_control = end;
        let mut control_flow_pos = end;
        for i in (start..end).rev() {
            if i >= function.instructions.len() {
                continue;
            }
            if instruction_info::is_terminator(&function.instructions[i]) {
                control_flow_pos = i;
            } else {
                last_non_control = i + 1;
                break;
            }
        }

        if last_non_control <= control_flow_pos {
            last_non_control
        } else {
            control_flow_pos
        }
    }
}

impl FunctionPass for PhiEliminationPass {
    fn name(&self) -> &str {
        "phi-elimination"
    }

    fn description(&self) -> &str {
        "Phi节点消除 - 支持关键边拆分与并行复制破环的Phi降级"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        analyses: &mut AnalysisManager,
    ) -> PassResult {
        info!("🔧 运行φ指令消除Pass");
        let cfg = match analyses.get_result::<ControlFlowGraph>("cfg") {
            Some(cfg) => cfg,
            None => {
                error!("❌ φ指令消除失败：没有CFG分析结果");
                return PassResult::Failed("Missing CFG analysis".to_string());
            }
        };

        match self.eliminate_phi_instructions(function, cfg) {
            Ok(true) => {
                info!("✅ φ指令消除完成");
                PassResult::Changed
            }
            Ok(false) => PassResult::Unchanged,
            Err(e) => {
                error!("❌ φ指令消除失败: {}", e);
                PassResult::Failed(e.to_string())
            }
        }
    }

    fn required_analyses(&self) -> Vec<&'static str> {
        vec!["cfg"]
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["def-use", "cfg", "liveness", "lifetime-analysis"]
    }
}
