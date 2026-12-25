//! 过程内堆到栈逃逸提升 Pass (`escape-promotion`)
//!
//! 识别生命周期完全局限于当前函数内部、绝不逃逸（不返回、不传入函数调用/闭包/Fiber/Effect、
//! 不写入堆或全局/参数指针）且不跨循环迭代存活的 `Alloc { allocation_type: Heap | HeapAtomic }`，
//! 将其安全提升为 `AllocationType::Stack`。
//!
//! 收益：
//! - 配合 MIR 内联后，临时结构体（如 `Vec3` 中间值）不再触发 GC 堆分配；
//! - 提升为 `Stack` 后，后续 `Memory2RegPass` 与 `StackFrameLayoutPass` 可进一步将其寄存器化或复用栈槽。
//!
//! 复杂度：O(N + A·E) 单函数线性级分析，使用紧凑位图 CFG 活跃度验证循环回边安全性。

use super::analysis::{
    ControlFlowAnalysis, ControlFlowGraph, DefUseAnalysis, LivenessAnalysis, LivenessAnalysisPass,
};
use super::instruction_info;
use super::{AnalysisManager, AnalysisPass, FunctionPass, PassResult};
use crate::{AllocationType, Instruction, LirFunction, Operand, Register};
use log::{debug, info};
use std::collections::{HashMap, HashSet};

/// 提升到栈上的最大单对象字节数（防止超大缓冲区撑爆虚拟栈帧）
const MAX_PROMOTABLE_ALLOC_BYTES: usize = 256;

/// 过程内堆到栈逃逸提升 Pass
#[derive(Debug, Default)]
pub struct EscapePromotionPass;

impl EscapePromotionPass {
    pub fn new() -> Self {
        Self
    }

    fn promote_function(&self, function: &mut LirFunction, analyses: &AnalysisManager) -> bool {
        let n = function.instructions.len();
        if n == 0 {
            return false;
        }

        // 1. 快速扫描：收集所有可考虑的 Heap / HeapAtomic Alloc 候选
        let mut candidates: Vec<(usize, Register)> = Vec::new();
        let mut stack_alloc_regs: HashSet<Register> = HashSet::new();
        let mut def_counts: HashMap<Register, usize> = HashMap::new();

        for (i, instr) in function.instructions.iter().enumerate() {
            for d in instruction_info::defined_registers(instr) {
                *def_counts.entry(d).or_insert(0) += 1;
            }
            if let Instruction::Alloc {
                dst,
                size,
                allocation_type,
                ..
            } = instr
            {
                if !dst.is_virtual() {
                    continue;
                }
                match allocation_type {
                    AllocationType::Heap | AllocationType::HeapAtomic => {
                        if *size > 0 && *size <= MAX_PROMOTABLE_ALLOC_BYTES {
                            candidates.push((i, *dst));
                        }
                    }
                    AllocationType::Stack => {
                        stack_alloc_regs.insert(*dst);
                    }
                    AllocationType::Static => {}
                }
            }
        }

        if candidates.is_empty() {
            return false;
        }

        // 2. 识别所有“纯局部栈槽”（仅在 Load64/Store64 offset=0 的 addr 位置使用，且只被 Alloc 定义一次）
        //    允许被提升对象的指针暂存进这些局部临时栈槽（Stack-First MIR->LIR 降级的典型模式）
        let mut pure_local_stack_slots: HashSet<Register> = stack_alloc_regs
            .into_iter()
            .filter(|r| def_counts.get(r).copied().unwrap_or(0) == 1)
            .collect();

        for instr in &function.instructions {
            match instr {
                Instruction::Alloc { .. } => {}
                Instruction::Load64 {
                    dst, addr, offset, ..
                } => {
                    pure_local_stack_slots.remove(dst);
                    if *offset != 0 {
                        pure_local_stack_slots.remove(addr);
                    }
                }
                Instruction::Store64 {
                    addr, offset, src, ..
                } => {
                    if *offset != 0 {
                        pure_local_stack_slots.remove(addr);
                    }
                    for r in instruction_info::operand_registers(src) {
                        pure_local_stack_slots.remove(&r);
                    }
                }
                _ => {
                    for r in instruction_info::used_registers(instr) {
                        pure_local_stack_slots.remove(&r);
                    }
                    for r in instruction_info::defined_registers(instr) {
                        pure_local_stack_slots.remove(&r);
                    }
                }
            }
        }

        // 3. 构建寄存器 -> 出现指令索引的倒排表，实现按候选局部 O(uses) 别名追踪（无 O(C·N) 全扫）
        let mut reg_to_instrs: HashMap<Register, Vec<usize>> = HashMap::new();
        for (i, instr) in function.instructions.iter().enumerate() {
            let mut touched = instruction_info::used_registers(instr);
            touched.extend(instruction_info::defined_registers(instr));
            touched.sort_unstable_by_key(|r| r.id());
            touched.dedup();
            for r in touched {
                reg_to_instrs.entry(r).or_default().push(i);
            }
        }

        // 4. 识别循环回边区间 [target_pos, jump_pos]，并在需要时计算精确 CFG Liveness
        let mut label_pos: HashMap<usize, usize> = HashMap::new();
        for (i, instr) in function.instructions.iter().enumerate() {
            if let Instruction::Label { id, .. } = instr {
                label_pos.insert(id.0, i);
            }
        }
        let mut back_edges: Vec<(usize, usize)> = Vec::new();
        for (i, instr) in function.instructions.iter().enumerate() {
            if let Some(target) = instruction_info::jump_target(instr) {
                if let Some(&tpos) = label_pos.get(&target.0) {
                    if tpos <= i {
                        back_edges.push((tpos, i));
                    }
                }
            }
        }

        let needs_liveness = !back_edges.is_empty()
            && candidates
                .iter()
                .any(|&(pos, _)| back_edges.iter().any(|&(s, e)| s <= pos && pos <= e));

        let cfg_and_liveness: Option<(ControlFlowGraph, LivenessAnalysis)> = if needs_liveness {
            let empty_am = AnalysisManager::new();
            let cfg_res = ControlFlowAnalysis::new().analyze_function(function, &empty_am);
            let du_res = DefUseAnalysis::new().analyze_function(function, &empty_am);
            if let (Ok(cfg_box), Ok(du_box)) = (cfg_res, du_res) {
                let mut local_am = AnalysisManager::new();
                local_am.store_calling_convention(analyses.get_calling_convention());
                local_am.store_result("cfg".to_string(), cfg_box);
                local_am.store_result("def-use".to_string(), du_box);
                if let Ok(live_box) =
                    LivenessAnalysisPass::new().analyze_function(function, &local_am)
                {
                    let cfg = local_am
                        .get_result::<ControlFlowGraph>("cfg")
                        .unwrap()
                        .clone();
                    let live = live_box
                        .as_any()
                        .downcast_ref::<LivenessAnalysis>()
                        .unwrap();
                    let live_owned = LivenessAnalysis {
                        live_in: live.live_in.clone(),
                        live_out: live.live_out.clone(),
                        live_at_instruction: HashMap::new(),
                        register_live_instructions: live.register_live_instructions.clone(),
                    };
                    Some((cfg, live_owned))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // 5. 逐个候选验证非逃逸 + 循环安全性
        let mut to_promote: Vec<usize> = Vec::new();

        for (alloc_idx, alloc_dst) in candidates {
            // 若 dst 被多次定义（非 SSA），保守跳过
            if def_counts.get(&alloc_dst).copied().unwrap_or(0) != 1 {
                continue;
            }

            let mut aliases: HashSet<Register> = HashSet::new();
            let mut holding_slots: HashSet<Register> = HashSet::new();
            let mut worklist: Vec<Register> = Vec::new();
            aliases.insert(alloc_dst);
            worklist.push(alloc_dst);

            let mut escapes = false;

            while let Some(reg) = worklist.pop() {
                let is_slot = holding_slots.contains(&reg);
                let Some(indices) = reg_to_instrs.get(&reg) else {
                    continue;
                };

                for &idx in indices {
                    if idx == alloc_idx {
                        continue;
                    }
                    // 注意：如果后续有新的别名加入导致同一指令再次相关，需要重新检查；
                    // 这里对 holding_slots 的 Load64 需要把 dst 加入 aliases。
                    let instr = &function.instructions[idx];

                    if is_slot {
                        // 纯局部栈槽：仅允许 Alloc(本身)、Store64 [slot+0] = val、Load64 dst = [slot+0]
                        match instr {
                            Instruction::Alloc { dst, .. } if *dst == reg => {}
                            Instruction::Store64 { addr, offset: 0, .. } if *addr == reg => {}
                            Instruction::Load64 {
                                dst,
                                addr,
                                offset: 0,
                                ..
                            } if *addr == reg => {
                                if !dst.is_virtual() {
                                    escapes = true;
                                    break;
                                }
                                if aliases.insert(*dst) {
                                    worklist.push(*dst);
                                }
                            }
                            _ => {
                                escapes = true;
                                break;
                            }
                        }
                        continue;
                    }

                    match instr {
                        // 字段读取：安全；从 holding_slots[offset=0] 读回别名指针本身亦安全
                        Instruction::Load64 {
                            dst, addr, offset, ..
                        } => {
                            if aliases.contains(dst)
                                && !aliases.contains(addr)
                                && !(*offset == 0 && holding_slots.contains(addr))
                            {
                                // 重定义了别名寄存器（非 SSA 危险）
                                escapes = true;
                                break;
                            }
                        }
                        Instruction::Load32 { dst, addr, .. }
                        | Instruction::Load8 { dst, addr, .. } => {
                            if aliases.contains(dst) && !aliases.contains(addr) {
                                // 重定义了别名寄存器（非 SSA 危险）
                                escapes = true;
                                break;
                            }
                        }
                        Instruction::LoadPair {
                            dst1, dst2, addr, ..
                        } => {
                            if (aliases.contains(dst1) || aliases.contains(dst2))
                                && !aliases.contains(addr)
                            {
                                escapes = true;
                                break;
                            }
                        }
                        // 字段写入：addr 为别名且 src 不含别名 -> 写入自身字段，安全；
                        // 若 src 含别名 -> 仅当 addr 是纯局部栈槽且 offset=0 时不逃逸
                        Instruction::Store64 {
                            addr, offset, src, ..
                        } => {
                            let src_has_alias = instruction_info::operand_registers(src)
                                .iter()
                                .any(|r| aliases.contains(r));
                            if src_has_alias {
                                if *offset == 0 && pure_local_stack_slots.contains(addr) {
                                    if holding_slots.insert(*addr) {
                                        worklist.push(*addr);
                                    }
                                } else {
                                    escapes = true;
                                    break;
                                }
                            }
                        }
                        Instruction::Store32 { src, .. } | Instruction::Store8 { src, .. } => {
                            let src_has_alias = instruction_info::operand_registers(src)
                                .iter()
                                .any(|r| aliases.contains(r));
                            if src_has_alias {
                                escapes = true;
                                break;
                            }
                        }
                        Instruction::StorePair { src1, src2, .. } => {
                            if aliases.contains(src1) || aliases.contains(src2) {
                                escapes = true;
                                break;
                            }
                        }
                        Instruction::StructFieldLoad {
                            dst, struct_addr, ..
                        } => {
                            if aliases.contains(dst) && !aliases.contains(struct_addr) {
                                escapes = true;
                                break;
                            }
                        }
                        Instruction::StructFieldStore { src, .. } => {
                            if instruction_info::operand_registers(src)
                                .iter()
                                .any(|r| aliases.contains(r))
                            {
                                escapes = true;
                                break;
                            }
                        }
                        Instruction::StructFieldAddr {
                            dst, struct_addr, ..
                        } => {
                            if aliases.contains(struct_addr) {
                                if !dst.is_virtual() {
                                    escapes = true;
                                    break;
                                }
                                if aliases.insert(*dst) {
                                    worklist.push(*dst);
                                }
                            }
                        }
                        // 复制与常量偏移地址计算：传播别名
                        Instruction::Move { dst, src, .. } => {
                            if instruction_info::operand_registers(src)
                                .iter()
                                .any(|r| aliases.contains(r))
                            {
                                if !dst.is_virtual() {
                                    escapes = true;
                                    break;
                                }
                                if aliases.insert(*dst) {
                                    worklist.push(*dst);
                                }
                            } else if aliases.contains(dst) {
                                escapes = true;
                                break;
                            }
                        }
                        Instruction::Add {
                            dst, src1, src2, ..
                        }
                        | Instruction::Sub {
                            dst, src1, src2, ..
                        } => {
                            let s1_alias = matches!(src1, Operand::Register { id } if aliases.contains(id));
                            let s2_imm = matches!(src2, Operand::Immediate { .. });
                            if s1_alias && s2_imm {
                                if !dst.is_virtual() {
                                    escapes = true;
                                    break;
                                }
                                if aliases.insert(*dst) {
                                    worklist.push(*dst);
                                }
                            } else {
                                escapes = true;
                                break;
                            }
                        }
                        // 仅比较指针值本身不逃逸
                        Instruction::Compare { .. } => {}
                        // 其它任何指令（Return, Call, CallIndirect, ExternCall, Phi, Fiber*, Effect*, Syscall6 等）均保守视为逃逸
                        _ => {
                            escapes = true;
                            break;
                        }
                    }
                }

                if escapes {
                    break;
                }
            }

            if escapes {
                continue;
            }

            // 6. 循环安全性验证：若 Alloc 位于任何回边覆盖区间内，确认无任何别名或承载槽在 alloc_idx 入口处活跃
            let in_loop = back_edges
                .iter()
                .any(|&(s, e)| s <= alloc_idx && alloc_idx <= e);
            if in_loop {
                let Some((cfg, live)) = cfg_and_liveness.as_ref() else {
                    continue;
                };
                // 找到 alloc_idx 所在基本块，检查 alloc_idx 执行前的活跃集合
                let block = cfg.nodes.iter().find(|node| {
                    let (s, e) = node.instruction_range;
                    alloc_idx >= s && alloc_idx < e
                });
                let Some(block) = block else {
                    continue;
                };
                let live_before_alloc = |r: Register| -> bool {
                    if alloc_idx == block.instruction_range.0 {
                        live.live_in
                            .get(&block.block_id)
                            .map_or(false, |set| set.contains(&r))
                    } else {
                        live.register_live_instructions
                            .get(&r)
                            .map_or(false, |v| v.binary_search(&(alloc_idx - 1)).is_ok())
                    }
                };
                if aliases.iter().any(|&r| live_before_alloc(r))
                    || holding_slots.iter().any(|&r| live_before_alloc(r))
                {
                    continue;
                }
            }

            to_promote.push(alloc_idx);
        }

        if to_promote.is_empty() {
            return false;
        }

        for idx in &to_promote {
            if let Instruction::Alloc {
                dst,
                size,
                allocation_type,
                ..
            } = &mut function.instructions[*idx]
            {
                debug!(
                    "🚀 EscapePromotion: 提升 {} 中的 {:?} ({}B, {:?} -> Stack)",
                    function.name, dst, size, allocation_type
                );
                *allocation_type = AllocationType::Stack;
            }
        }

        info!(
            "🚀 EscapePromotion ({}): 提升 {} 个非逃逸堆分配至栈上",
            function.name,
            to_promote.len()
        );
        true
    }
}

impl FunctionPass for EscapePromotionPass {
    fn name(&self) -> &str {
        "escape-promotion"
    }

    fn description(&self) -> &str {
        "过程内堆到栈逃逸提升 - 将不逃逸且不跨循环存活的 Heap/HeapAtomic Alloc 提升为 Stack"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        analyses: &mut AnalysisManager,
    ) -> PassResult {
        if self.promote_function(function, analyses) {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["lifetime-analysis"]
    }
}
