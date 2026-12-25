//! 常量单例跳转穿透 Pass (`jump-threading`)
//!
//! 在 SSA 形式下（`Memory2Reg` + `CopyPropagation` + `SsaDeadCodeElimination` 之后、
//! `LicmPass` / `PhiEliminationPass` 之前）运行：
//! 1. **已知标签跳转穿透**：当前驱块将已知标签的枚举单例（`LoadGlobal("enum_singleton_<tag>")`）
//!    或单次初始化的堆/栈标记对象（`Alloc` + `Store64 [ptr+0], #<tag>`）传入以 `Phi` 开头、
//!    仅执行纯 `[ptr+0]` 标签分派（`Load64` + `Compare`/`CompareSet` + 条件跳转链）的分派块时，
//!    直接将前驱块的跳转穿透至匹配的分支目标（例如 `Option::None` 零拷贝直达 miss 分支），
//!    同时剔除对应 `Phi` 的旧前驱边。
//! 2. **平凡 Phi 化简**：当 `Phi` 仅剩单一非自引用输入（或所有非自引用输入完全一致）时，
//!    直接化简为 `Move`。
//! 3. **空转发块折叠**：清理变成死代码的 `LoadGlobal("enum_singleton_*")`，并将无副作用的
//!    空转发块 `[Label(E), Jump(T)]` 直接折叠（绝不引入新的 Phi 关键边）。
//!
//! 复杂度：单轮 O(N + B)，最多迭代 4 轮，严格保持所有 SSA / `LirVerifier` 不变量。

use super::analysis::{ControlFlowAnalysis, ControlFlowGraph};
use super::instruction_info;
use super::{AnalysisManager, AnalysisPass, FunctionPass, PassResult};
use crate::{AllocationType, ComparisonCondition, Instruction, LabelId, LirFunction, Operand, Register};
use log::{debug, info};
use std::collections::{HashMap, HashSet};

/// 最大迭代轮次（覆盖 穿透 -> 死单例清理 -> 空转发折叠 -> 剩余单前驱分派穿透）
const MAX_THREADING_ROUNDS: usize = 4;

/// 常量单例跳转穿透 Pass
#[derive(Debug, Default)]
pub struct JumpThreadingPass;

impl JumpThreadingPass {
    pub fn new() -> Self {
        Self
    }

    /// 计算全函数单定义虚拟寄存器的已知标签表 (`reg -> tag_value`)
    fn collect_known_tags(
        function: &LirFunction,
        cfg: &ControlFlowGraph,
    ) -> HashMap<Register, i64> {
        let mut def_counts: HashMap<Register, usize> = HashMap::new();
        let mut offset0_store_counts: HashMap<Register, usize> = HashMap::new();
        let mut addr_escaped_or_written: HashSet<Register> = HashSet::new();

        for instr in &function.instructions {
            for d in instruction_info::defined_registers(instr) {
                *def_counts.entry(d).or_insert(0) += 1;
            }
            match instr {
                Instruction::Store64 { addr, offset: 0, .. } => {
                    *offset0_store_counts.entry(*addr).or_insert(0) += 1;
                }
                Instruction::Store32 { addr, offset: 0, .. }
                | Instruction::Store8 { addr, offset: 0, .. }
                | Instruction::StorePair { addr, .. } => {
                    addr_escaped_or_written.insert(*addr);
                }
                Instruction::MemCopy { dst, .. } => {
                    addr_escaped_or_written.insert(*dst);
                }
                _ => {}
            }
        }

        let mut known_tags: HashMap<Register, i64> = HashMap::new();

        // 1. 不可变全局 0-arg 枚举单例：`LoadGlobal { dst, name: "enum_singleton_<tag>" }`
        for instr in &function.instructions {
            if let Instruction::LoadGlobal { dst, name, .. } = instr {
                if dst.is_virtual() && def_counts.get(dst).copied().unwrap_or(0) == 1 {
                    if let Some(tag_str) = name.strip_prefix("enum_singleton_") {
                        if let Ok(tag) = tag_str.parse::<i64>() {
                            known_tags.insert(*dst, tag);
                        }
                    }
                }
            }
        }

        // 2. 同基本块内单次初始化标签的 Alloc：`Alloc(dst, size>=8)` 后紧跟 `Store64 [dst+0], #tag`
        for node in &cfg.nodes {
            let s = node.instruction_range.0;
            let e = node.instruction_range.1.min(function.instructions.len());
            for idx in s..e {
                if let Instruction::Alloc {
                    dst,
                    size,
                    allocation_type:
                        AllocationType::Heap | AllocationType::HeapAtomic | AllocationType::Stack,
                    ..
                } = &function.instructions[idx]
                {
                    if !dst.is_virtual()
                        || *size < 8
                        || def_counts.get(dst).copied().unwrap_or(0) != 1
                        || offset0_store_counts.get(dst).copied().unwrap_or(0) != 1
                        || addr_escaped_or_written.contains(dst)
                    {
                        continue;
                    }
                    // 在同一基本块内向前扫描至多 8 条指令寻找 `[dst + 0] = #tag`（期间无调用/分支）
                    for k in (idx + 1)..e.min(idx + 9) {
                        let next_instr = &function.instructions[k];
                        if instruction_info::is_terminator(next_instr)
                            || instruction_info::clobbers_memory(next_instr)
                        {
                            break;
                        }
                        if let Instruction::Store64 {
                            addr,
                            offset: 0,
                            src: Operand::Immediate { value: tag },
                            ..
                        } = next_instr
                        {
                            if addr == dst {
                                known_tags.insert(*dst, *tag);
                                break;
                            }
                        }
                    }
                }
            }
        }

        // 3. 沿单定义 Move 传播已知标签
        let mut changed = true;
        while changed {
            changed = false;
            for instr in &function.instructions {
                if let Instruction::Move {
                    dst,
                    src: Operand::Register { id: src_reg },
                    ..
                } = instr
                {
                    if dst.is_virtual()
                        && def_counts.get(dst).copied().unwrap_or(0) == 1
                        && !known_tags.contains_key(dst)
                    {
                        if let Some(&tag) = known_tags.get(src_reg) {
                            known_tags.insert(*dst, tag);
                            changed = true;
                        }
                    }
                }
            }
        }

        known_tags
    }

    fn eval_cmp(cond: &ComparisonCondition, a: i64, b: i64) -> bool {
        match cond {
            ComparisonCondition::Equal => a == b,
            ComparisonCondition::NotEqual => a != b,
            ComparisonCondition::LessThan => a < b,
            ComparisonCondition::LessEqual => a <= b,
            ComparisonCondition::GreaterThan => a > b,
            ComparisonCondition::GreaterEqual => a >= b,
        }
    }

    /// 模拟从 `start_bb` 开始的纯标签分派链（仅读取 `[v_ptr + 0] == known_tag` 并条件跳转）。
    ///
    /// 若在经过至少 1 次条件分派后抵达一个目标基本块 `target_bb`，返回
    /// `Some((target_bb, skipped_blocks, chain_defs))`。
    fn simulate_tag_dispatch(
        function: &LirFunction,
        cfg: &ControlFlowGraph,
        block_map: &HashMap<usize, usize>, // block_id -> index in cfg.nodes
        start_bb: usize,
        v_ptr: Register,
        known_tag: i64,
    ) -> Option<(usize, HashSet<usize>, HashSet<Register>)> {
        let mut cur_bb = start_bb;
        let mut ptr_aliases: HashSet<Register> = HashSet::new();
        ptr_aliases.insert(v_ptr);
        let mut local_consts: HashMap<Register, i64> = HashMap::new();
        let mut skipped_blocks: HashSet<usize> = HashSet::new();
        let mut chain_defs: HashSet<Register> = HashSet::new();
        let mut crossed_branch = false;

        let resolve_const =
            |op: &Operand, consts: &HashMap<Register, i64>| -> Option<i64> {
                match op {
                    Operand::Immediate { value } => Some(*value),
                    Operand::Register { id } => consts.get(id).copied(),
                    _ => None,
                }
            };

        for _step in 0..12 {
            let &node_idx = block_map.get(&cur_bb)?;
            let node = &cfg.nodes[node_idx];
            let s = node.instruction_range.0;
            let e = node.instruction_range.1.min(function.instructions.len());
            if s >= e {
                return None;
            }

            // 若已经过至少一次条件分派，且当前块含 Phi 或含非纯标签分派指令，则 cur_bb 即为目标分支块！
            let mut last_cmp: Option<(i64, i64)> = None;
            let mut block_next: Option<(usize, bool)> = None; // (next_bb, is_cond_branch)
            let mut block_local_defs: Vec<Register> = Vec::new();
            let mut is_pure_dispatch_block = true;

            for idx in s..e {
                let instr = &function.instructions[idx];
                match instr {
                    Instruction::Label { .. } | Instruction::Nop { .. } => {}
                    Instruction::Phi { dst, .. } if cur_bb == start_bb && *dst == v_ptr => {}
                    Instruction::Add {
                        dst,
                        src1: Operand::Register { id },
                        src2: Operand::Immediate { value: 0 },
                        ..
                    }
                    | Instruction::Add {
                        dst,
                        src1: Operand::Immediate { value: 0 },
                        src2: Operand::Register { id },
                        ..
                    } if ptr_aliases.contains(id) => {
                        ptr_aliases.insert(*dst);
                        block_local_defs.push(*dst);
                    }
                    Instruction::Move {
                        dst,
                        src: Operand::Register { id },
                        ..
                    } if ptr_aliases.contains(id) => {
                        ptr_aliases.insert(*dst);
                        block_local_defs.push(*dst);
                    }
                    Instruction::Move { dst, src, .. }
                        if resolve_const(src, &local_consts).is_some() =>
                    {
                        let v = resolve_const(src, &local_consts).unwrap();
                        local_consts.insert(*dst, v);
                        block_local_defs.push(*dst);
                    }
                    Instruction::Load64 {
                        dst,
                        addr,
                        offset: 0,
                        ..
                    } if ptr_aliases.contains(addr) => {
                        local_consts.insert(*dst, known_tag);
                        block_local_defs.push(*dst);
                    }
                    Instruction::CompareSet {
                        dst,
                        condition,
                        src1,
                        src2,
                        ..
                    } => {
                        if let (Some(c1), Some(c2)) = (
                            resolve_const(src1, &local_consts),
                            resolve_const(src2, &local_consts),
                        ) {
                            let res = if Self::eval_cmp(condition, c1, c2) { 1 } else { 0 };
                            local_consts.insert(*dst, res);
                            block_local_defs.push(*dst);
                        } else {
                            is_pure_dispatch_block = false;
                            break;
                        }
                    }
                    Instruction::Compare { src1, src2, .. } => {
                        if let (Some(c1), Some(c2)) = (
                            resolve_const(src1, &local_consts),
                            resolve_const(src2, &local_consts),
                        ) {
                            last_cmp = Some((c1, c2));
                        } else {
                            is_pure_dispatch_block = false;
                            break;
                        }
                    }
                    Instruction::Jump { target, .. } => {
                        if let Some(&t_bb) = cfg.label_to_block.get(target) {
                            block_next = Some((t_bb, false));
                        } else {
                            is_pure_dispatch_block = false;
                        }
                        break;
                    }
                    Instruction::JumpEqual { target, .. }
                    | Instruction::JumpNotEqual { target, .. }
                    | Instruction::JumpLess { target, .. }
                    | Instruction::JumpLessEqual { target, .. }
                    | Instruction::JumpGreater { target, .. }
                    | Instruction::JumpGreaterEqual { target, .. } => {
                        let Some((c1, c2)) = last_cmp else {
                            is_pure_dispatch_block = false;
                            break;
                        };
                        let cond = match instr {
                            Instruction::JumpEqual { .. } => ComparisonCondition::Equal,
                            Instruction::JumpNotEqual { .. } => ComparisonCondition::NotEqual,
                            Instruction::JumpLess { .. } => ComparisonCondition::LessThan,
                            Instruction::JumpLessEqual { .. } => ComparisonCondition::LessEqual,
                            Instruction::JumpGreater { .. } => ComparisonCondition::GreaterThan,
                            Instruction::JumpGreaterEqual { .. } => {
                                ComparisonCondition::GreaterEqual
                            }
                            _ => unreachable!(),
                        };
                        let taken = Self::eval_cmp(&cond, c1, c2);
                        if taken {
                            if let Some(&t_bb) = cfg.label_to_block.get(target) {
                                block_next = Some((t_bb, true));
                            } else {
                                is_pure_dispatch_block = false;
                            }
                        } else {
                            // Fallthrough：CFG 中的下一个紧邻顺序基本块
                            if let Some(fallthrough_node) = cfg.nodes.get(node_idx + 1) {
                                block_next = Some((fallthrough_node.block_id, true));
                            } else {
                                is_pure_dispatch_block = false;
                            }
                        }
                        break;
                    }
                    _ => {
                        is_pure_dispatch_block = false;
                        break;
                    }
                }
            }

            if !is_pure_dispatch_block {
                if crossed_branch {
                    return Some((cur_bb, skipped_blocks, chain_defs));
                }
                return None;
            }

            let Some((next_bb, is_cond)) = block_next else {
                // 隐式 fallthrough 的纯标签检查块
                if let Some(fallthrough_node) = cfg.nodes.get(node_idx + 1) {
                    if !skipped_blocks.insert(cur_bb) {
                        return None;
                    }
                    chain_defs.extend(block_local_defs);
                    cur_bb = fallthrough_node.block_id;
                    continue;
                }
                return None;
            };

            if !skipped_blocks.insert(cur_bb) {
                return None;
            }
            chain_defs.extend(block_local_defs);
            if is_cond {
                crossed_branch = true;
            }
            cur_bb = next_bb;
        }

        if crossed_branch {
            Some((cur_bb, skipped_blocks, chain_defs))
        } else {
            None
        }
    }

    /// 检查从 `start_bb` 出发、在不经过 `stop_bb` 的前提下，是否能到达任何使用了 `reg` 的基本块
    fn is_reg_used_reachable_without(
        cfg: &ControlFlowGraph,
        block_map: &HashMap<usize, usize>,
        reg_use_blocks: &HashSet<usize>,
        start_bb: usize,
        stop_bb: usize,
    ) -> bool {
        let mut visited: HashSet<usize> = HashSet::new();
        let mut stack = vec![start_bb];
        while let Some(bb) = stack.pop() {
            if bb == stop_bb || !visited.insert(bb) {
                continue;
            }
            if reg_use_blocks.contains(&bb) {
                return true;
            }
            if let Some(&idx) = block_map.get(&bb) {
                for &succ in &cfg.nodes[idx].successors {
                    if succ != stop_bb && !visited.contains(&succ) {
                        stack.push(succ);
                    }
                }
            }
        }
        false
    }

    /// 尝试改写指令的跳转目标（仅当原目标等于 `old_target` 时改写为 `new_target`）
    fn retarget_jump_if_matches(
        instr: &mut Instruction,
        old_target: LabelId,
        new_target: LabelId,
        allow_conditional: bool,
    ) -> bool {
        match instr {
            Instruction::Jump { target, .. } if *target == old_target => {
                *target = new_target;
                true
            }
            Instruction::JumpEqual { target, .. }
            | Instruction::JumpNotEqual { target, .. }
            | Instruction::JumpLess { target, .. }
            | Instruction::JumpLessEqual { target, .. }
            | Instruction::JumpGreater { target, .. }
            | Instruction::JumpGreaterEqual { target, .. }
            | Instruction::FloatBranch { target, .. }
                if allow_conditional && *target == old_target =>
            {
                *target = new_target;
                true
            }
            _ => false,
        }
    }

    /// 单轮常量单例穿透 + 平凡 Phi 化简 + 死单例清理与空转发块折叠
    fn run_one_round(&self, function: &mut LirFunction, cfg: &ControlFlowGraph) -> bool {
        let mut changed = false;

        let mut block_map: HashMap<usize, usize> = HashMap::with_capacity(cfg.nodes.len());
        for (i, node) in cfg.nodes.iter().enumerate() {
            block_map.insert(node.block_id, i);
        }

        // 统计每个寄存器在哪些基本块中被使用
        let mut reg_use_blocks: HashMap<Register, HashSet<usize>> = HashMap::new();
        for node in &cfg.nodes {
            let s = node.instruction_range.0;
            let e = node.instruction_range.1.min(function.instructions.len());
            for idx in s..e {
                for u in instruction_info::used_registers(&function.instructions[idx]) {
                    reg_use_blocks.entry(u).or_default().insert(node.block_id);
                }
            }
        }

        let known_tags = Self::collect_known_tags(function, cfg);

        // === 阶段 1：已知标签 Phi 跳转穿透 ===
        let mut jump_retargets: Vec<(usize, LabelId, LabelId)> = Vec::new(); // (term_idx, old_lbl, new_lbl)
        let mut phi_removals: HashMap<usize, HashSet<LabelId>> = HashMap::new(); // phi_instr_idx -> pred_labels to drop

        for node in &cfg.nodes {
            let phi_bb = node.block_id;
            let Some(phi_label) = node.label else {
                continue;
            };
            let s = node.instruction_range.0;
            let e = node.instruction_range.1.min(function.instructions.len());

            // 查找本块的所有 Phi（仅处理单 Phi 块，确保穿透不会遗漏其它 Phi）
            let mut phi_indices: Vec<usize> = Vec::new();
            for idx in s..e {
                if matches!(function.instructions[idx], Instruction::Phi { .. }) {
                    phi_indices.push(idx);
                }
            }
            if phi_indices.len() != 1 {
                continue;
            }
            let phi_idx = phi_indices[0];
            let Instruction::Phi { dst: v_ptr, incoming, .. } = &function.instructions[phi_idx] else {
                continue;
            };
            let v_ptr = *v_ptr;
            if !v_ptr.is_virtual() {
                continue;
            }

            // 确认是否能直接从 phi_bb 或其唯一跳转目标开始模拟纯标签分派
            let v_ptr_uses = reg_use_blocks.get(&v_ptr);

            for (pred_label, op) in incoming {
                let Operand::Register { id: src_reg } = op else {
                    continue;
                };
                let Some(&tag) = known_tags.get(src_reg) else {
                    continue;
                };
                let Some(&pred_bb) = cfg.label_to_block.get(pred_label) else {
                    continue;
                };
                if pred_bb == phi_bb {
                    continue;
                }
                let Some(&pred_node_idx) = block_map.get(&pred_bb) else {
                    continue;
                };
                let pred_node = &cfg.nodes[pred_node_idx];
                let p_end = pred_node
                    .instruction_range
                    .1
                    .min(function.instructions.len());
                if p_end <= pred_node.instruction_range.0 {
                    continue;
                }
                let term_idx = p_end - 1;
                // 仅穿透无条件 Jump(phi_label) 前驱（保证前驱只去往 phi_bb，绝不误改条件分支）
                if !matches!(
                    function.instructions[term_idx],
                    Instruction::Jump { target, .. } if target == phi_label
                ) {
                    continue;
                }

                let Some((target_bb, skipped_blocks, chain_defs)) = Self::simulate_tag_dispatch(
                    function, cfg, &block_map, phi_bb, v_ptr, tag,
                ) else {
                    continue;
                };

                if target_bb == phi_bb {
                    continue;
                }
                let Some(&target_node_idx) = block_map.get(&target_bb) else {
                    continue;
                };
                let target_node = &cfg.nodes[target_node_idx];
                let Some(target_label) = target_node.label else {
                    continue;
                };

                // 安全性检查 1：target_bb 本身不含 Phi（避免破坏 Phi 前驱匹配）
                let t_s = target_node.instruction_range.0;
                let t_e = target_node
                    .instruction_range
                    .1
                    .min(function.instructions.len());
                let target_has_phi = (t_s..t_e)
                    .any(|idx| matches!(function.instructions[idx], Instruction::Phi { .. }));
                if target_has_phi {
                    continue;
                }

                // 安全性检查 2：被跳过的标签分派链中定义的临时寄存器不在链外被使用
                let defs_escape = chain_defs.iter().any(|r| {
                    *r != v_ptr
                        && reg_use_blocks
                            .get(r)
                            .map_or(false, |ubs| ubs.iter().any(|b| !skipped_blocks.contains(b)))
                });
                if defs_escape {
                    continue;
                }

                // 安全性检查 3：v_ptr 本身在 target_bb 及其不经由 phi_bb 可达的任何块中均不再被使用
                if let Some(ubs) = v_ptr_uses {
                    if Self::is_reg_used_reachable_without(
                        cfg, &block_map, ubs, target_bb, phi_bb,
                    ) {
                        continue;
                    }
                }

                debug!(
                    "JumpThreading({}): 穿透前驱 {:?} (tag={}) 跳过 {:?} 直达 {:?}",
                    function.name, pred_label, tag, phi_label, target_label
                );
                jump_retargets.push((term_idx, phi_label, target_label));
                phi_removals.entry(phi_idx).or_default().insert(*pred_label);
            }
        }

        if !jump_retargets.is_empty() {
            for (term_idx, old_lbl, new_lbl) in jump_retargets {
                if Self::retarget_jump_if_matches(
                    &mut function.instructions[term_idx],
                    old_lbl,
                    new_lbl,
                    false,
                ) {
                    changed = true;
                }
            }
            for (phi_idx, removed_preds) in phi_removals {
                if let Instruction::Phi { incoming, .. } = &mut function.instructions[phi_idx] {
                    let before = incoming.len();
                    incoming.retain(|(lbl, _)| !removed_preds.contains(lbl));
                    if incoming.len() != before {
                        changed = true;
                    }
                }
            }
        }

        // === 阶段 2：平凡 Phi 化简（含穿透后仅剩单一非自引用输入的 Phi） ===
        for instr in &mut function.instructions {
            if let Instruction::Phi {
                dst,
                incoming,
                span,
            } = instr
            {
                let mut unique_non_self: Option<&Operand> = None;
                let mut all_same = true;
                for (_, op) in incoming.iter() {
                    if matches!(op, Operand::Register { id } if id == dst) {
                        continue;
                    }
                    match unique_non_self {
                        None => unique_non_self = Some(op),
                        Some(prev) if prev == op => {}
                        Some(_) => {
                            all_same = false;
                            break;
                        }
                    }
                }
                if all_same {
                    if let Some(op) = unique_non_self.cloned() {
                        *instr = Instruction::Move {
                            dst: *dst,
                            src: op,
                            span: *span,
                        };
                        changed = true;
                    }
                }
            }
        }

        // === 阶段 3：清理死 `LoadGlobal("enum_singleton_*")` 并折叠无副作用空转发块 ===
        // 仅在阶段 1/2 未改 CFG 或本轮结束后立即清理死单例加载
        let mut live_uses: HashSet<Register> = HashSet::new();
        for instr in &function.instructions {
            for u in instruction_info::used_registers(instr) {
                live_uses.insert(u);
            }
        }
        let mut removed_dead_singleton = false;
        function.instructions.retain(|instr| {
            if let Instruction::LoadGlobal { dst, name, .. } = instr {
                if dst.is_virtual()
                    && name.starts_with("enum_singleton_")
                    && !live_uses.contains(dst)
                {
                    removed_dead_singleton = true;
                    return false;
                }
            }
            true
        });
        if removed_dead_singleton {
            changed = true;
            // 指令索引已变，留给下一轮重新构造精确 CFG 再做空块折叠
            return changed;
        }

        if changed {
            return true;
        }

        // 识别纯空转发块：[Label(L_E), Jump(L_T)]（无 Phi、无任何其它指令）
        let mut empty_forward: HashMap<LabelId, (usize, LabelId, usize)> = HashMap::new(); // L_E -> (bb_E, L_T, bb_T)
        let mut block_has_phi: HashSet<usize> = HashSet::new();
        for node in &cfg.nodes {
            let s = node.instruction_range.0;
            let e = node.instruction_range.1.min(function.instructions.len());
            if (s..e).any(|idx| matches!(function.instructions[idx], Instruction::Phi { .. })) {
                block_has_phi.insert(node.block_id);
                continue;
            }
            if e == s + 2 {
                if let (
                    Instruction::Label { id: l_e, .. },
                    Instruction::Jump { target: l_t, .. },
                ) = (&function.instructions[s], &function.instructions[s + 1])
                {
                    if l_e != l_t {
                        if let Some(&t_bb) = cfg.label_to_block.get(l_t) {
                            empty_forward.insert(*l_e, (node.block_id, *l_t, t_bb));
                        }
                    }
                }
            }
        }

        if empty_forward.is_empty() {
            return false;
        }

        // 将跳转至空转发块 E 的前驱直接重定向到 T：
        // - 若 T 不含 Phi：允许重定向任意无条件/条件跳转；
        // - 若 T 含 Phi：仅重定向无条件 Jump 且前驱尚非 T 的前驱（不制造新的 Phi 关键边，同步更新 T 的 Phi）。
        let mut phi_additions: HashMap<usize, Vec<(LabelId, LabelId)>> = HashMap::new(); // t_bb -> Vec<(new_pred_lbl, from_e_lbl)>
        let mut redirected_preds_per_target: HashMap<usize, HashSet<LabelId>> = HashMap::new();

        for node in &cfg.nodes {
            let p_bb = node.block_id;
            let s = node.instruction_range.0;
            let e = node.instruction_range.1.min(function.instructions.len());
            if e <= s {
                continue;
            }
            let term_idx = e - 1;
            let Some(orig_target) = instruction_info::jump_target(&function.instructions[term_idx])
            else {
                continue;
            };
            let Some(&(e_bb, t_lbl, t_bb)) = empty_forward.get(&orig_target) else {
                continue;
            };
            if p_bb == e_bb || p_bb == t_bb {
                continue;
            }

            if !block_has_phi.contains(&t_bb) {
                if Self::retarget_jump_if_matches(
                    &mut function.instructions[term_idx],
                    orig_target,
                    t_lbl,
                    true,
                ) {
                    changed = true;
                }
            } else {
                // T 含 Phi：仅处理无条件 Jump 前驱，避免制造新的关键边
                if !matches!(function.instructions[term_idx], Instruction::Jump { .. }) {
                    continue;
                }
                let Some(p_lbl) = node.label else {
                    continue;
                };
                let Some(&t_node_idx) = block_map.get(&t_bb) else {
                    continue;
                };
                let t_node = &cfg.nodes[t_node_idx];
                if t_node.predecessors.contains(&p_bb) {
                    continue;
                }
                if !redirected_preds_per_target
                    .entry(t_bb)
                    .or_default()
                    .insert(p_lbl)
                {
                    continue;
                }

                // 确认 T 的每个 Phi 均包含 orig_target 对应项，且尚未包含 p_lbl
                let t_s = t_node.instruction_range.0;
                let t_e = t_node
                    .instruction_range
                    .1
                    .min(function.instructions.len());
                let phi_compatible = (t_s..t_e).all(|idx| match &function.instructions[idx] {
                    Instruction::Phi { incoming, .. } => {
                        incoming.iter().any(|(l, _)| *l == orig_target)
                            && !incoming.iter().any(|(l, _)| *l == p_lbl)
                    }
                    _ => true,
                });
                if !phi_compatible {
                    continue;
                }

                if Self::retarget_jump_if_matches(
                    &mut function.instructions[term_idx],
                    orig_target,
                    t_lbl,
                    false,
                ) {
                    phi_additions.entry(t_bb).or_default().push((p_lbl, orig_target));
                    changed = true;
                }
            }
        }

        // 同步向目标块的 Phi 补充重定向后的前驱项
        for (t_bb, adds) in phi_additions {
            if let Some(&t_node_idx) = block_map.get(&t_bb) {
                let t_node = &cfg.nodes[t_node_idx];
                let t_s = t_node.instruction_range.0;
                let t_e = t_node
                    .instruction_range
                    .1
                    .min(function.instructions.len());
                for idx in t_s..t_e {
                    if let Instruction::Phi { incoming, .. } = &mut function.instructions[idx] {
                        for &(new_pred_lbl, from_e_lbl) in &adds {
                            if let Some((_, val)) =
                                incoming.iter().find(|(l, _)| *l == from_e_lbl).cloned()
                            {
                                if !incoming.iter().any(|(l, _)| *l == new_pred_lbl) {
                                    incoming.push((new_pred_lbl, val));
                                }
                            }
                        }
                    }
                }
            }
        }

        changed
    }
}

impl FunctionPass for JumpThreadingPass {
    fn name(&self) -> &str {
        "jump-threading"
    }

    fn description(&self) -> &str {
        "常量单例跳转穿透 - 穿透已知枚举标签的 Phi 分派链并折叠空转发块"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        analyses: &mut AnalysisManager,
    ) -> PassResult {
        if function.instructions.is_empty() {
            return PassResult::Unchanged;
        }

        let mut any_changed = false;
        for round in 0..MAX_THREADING_ROUNDS {
            let cfg_owned: Option<ControlFlowGraph> = if round == 0 {
                analyses.get_result::<ControlFlowGraph>("cfg").cloned()
            } else {
                None
            };

            let cfg = match cfg_owned {
                Some(c) => c,
                None => {
                    let empty_am = AnalysisManager::new();
                    match ControlFlowAnalysis::new().analyze_function(function, &empty_am) {
                        Ok(boxed) => match boxed.as_any().downcast_ref::<ControlFlowGraph>() {
                            Some(c) => c.clone(),
                            None => break,
                        },
                        Err(_) => break,
                    }
                }
            };

            if self.run_one_round(function, &cfg) {
                any_changed = true;
            } else {
                break;
            }
        }

        if any_changed {
            info!("JumpThreading({}): 完成跳转穿透与空块折叠", function.name);
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }

    fn required_analyses(&self) -> Vec<&'static str> {
        vec!["cfg"]
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["cfg", "def-use", "liveness", "lifetime-analysis"]
    }
}
