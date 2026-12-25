use crate::pass::analysis::ControlFlowGraph;
use crate::pass::instruction_info;
#[cfg(test)]
use crate::pass::instruction_transformer::HistoryBasedTransformer;
use crate::pass::instruction_transformer::IndexInstructionTransformer;
use crate::pass::ssa_construction::{DominanceInfo, SsaConstructionResult};
use crate::pass::{AnalysisManager, AnalysisResult, FunctionPass, PassResult};
use crate::{AllocationType, Instruction, LabelId, LirFunction, Operand, Register};
use karte_diagnostics::Span;
use log::{debug, info, trace, warn};
use std::any::Any;
use std::collections::{HashMap, HashSet};

/// 栈槽信息
#[derive(Debug, Clone)]
pub struct StackSlot {
    /// 分配指令的位置
    pub alloc_instruction: usize,
    /// 分配的栈地址寄存器
    pub address_register: Register,
    /// 栈槽大小
    pub size: usize,
    /// 是否可以提升为寄存器
    pub promotable: bool,
    /// 加载指令位置列表
    pub loads: Vec<usize>,
    /// 存储指令位置列表
    pub stores: Vec<usize>,
    /// 存储指令到基本块的映射
    pub store_to_block: HashMap<usize, usize>,
    /// 加载指令到基本块的映射
    pub load_to_block: HashMap<usize, usize>,
    /// 反向索引：哪些基本块包含对该栈槽的 load
    pub load_blocks: HashSet<usize>,
    /// 反向索引：哪些基本块包含对该栈槽的 store
    pub store_blocks: HashSet<usize>,
}

/// 基本块信息（从 CFG 获取）
#[derive(Debug, Clone)]
pub struct BasicBlock {
    pub id: usize,
    pub label: Option<LabelId>,
    pub start: usize,
    pub end: usize,
    pub predecessors: Vec<usize>,
    pub successors: Vec<usize>,
}

/// Memory2Reg 分析结果
#[derive(Debug, Clone)]
pub struct Memory2RegAnalysis {
    /// 栈槽信息
    pub stack_slots: HashMap<Register, StackSlot>,
    /// 可提升的栈槽
    pub promotable_slots: Vec<Register>,
    /// 基本块信息（从 CFG 获取）
    pub basic_blocks: HashMap<usize, BasicBlock>,
    /// 需要插入 φ 节点的位置
    pub phi_insertions: Vec<PhiInsertion>,
    /// 支配信息
    pub dominance_info: Option<DominanceInfo>,
}

/// φ 节点插入信息
#[derive(Debug, Clone)]
pub struct PhiInsertion {
    pub block_id: usize,
    pub variable: Register,
    pub dst_register: Register,
    pub incoming: Vec<(LabelId, Operand)>,
    /// 实际分配的 φ 节点结果寄存器
    pub actual_dst_register: Option<Register>,
    pub bb: BasicBlock,
}

impl AnalysisResult for Memory2RegAnalysis {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Memory2Reg Pass - 基于标准 Cytron et al. 剪枝 SSA 算法（Cooper-Harvey-Kennedy 支配树 +
/// 迭代支配边界 IDF + 支配树 DFS 重命名）将非逃逸标量栈槽彻底提升为 SSA 虚拟寄存器与 Phi 节点。
#[derive(Debug)]
pub struct Memory2RegPass;

impl Default for Memory2RegPass {
    fn default() -> Self {
        Self::new()
    }
}

impl Memory2RegPass {
    pub fn new() -> Self {
        Self
    }

    /// 将 CFG 转换为 BasicBlock 映射
    fn convert_cfg_to_basic_blocks(&self, cfg: &ControlFlowGraph) -> HashMap<usize, BasicBlock> {
        let mut basic_blocks = HashMap::with_capacity(cfg.nodes.len());
        for node in &cfg.nodes {
            basic_blocks.insert(
                node.block_id,
                BasicBlock {
                    id: node.block_id,
                    label: node.label,
                    start: node.instruction_range.0,
                    end: node.instruction_range.1,
                    predecessors: node.predecessors.clone(),
                    successors: node.successors.clone(),
                },
            );
        }
        basic_blocks
    }

    /// 计算入口基本块 ID（兼容 `Memory2RegAnalysis` 单元测试中未传 CFG 的场景）
    fn find_entry_block(basic_blocks: &HashMap<usize, BasicBlock>) -> Option<usize> {
        basic_blocks
            .values()
            .filter(|b| b.predecessors.is_empty())
            .map(|b| b.id)
            .min()
            .or_else(|| basic_blocks.keys().copied().min())
    }

    /// 确保拥有完整的 `DominanceInfo`（若传入的支配信息为空则按需从基本块图现场计算）
    fn ensure_dominance_info(
        basic_blocks: &HashMap<usize, BasicBlock>,
        entry_block: usize,
        provided: &DominanceInfo,
    ) -> DominanceInfo {
        if !provided.dominators.is_empty() && !provided.dominance_frontiers.is_empty() {
            return provided.clone();
        }
        let mut adj: HashMap<usize, (Vec<usize>, Vec<usize>)> =
            HashMap::with_capacity(basic_blocks.len());
        for (&id, bb) in basic_blocks {
            adj.insert(id, (bb.predecessors.clone(), bb.successors.clone()));
        }
        DominanceInfo::compute_from_adjacency(entry_block, &adj)
    }

    /// 统计函数中每个寄存器的定义次数（用于判定 `Store64` 的源寄存器是否已是单定义 SSA）
    fn count_register_definitions(function: &LirFunction) -> HashMap<Register, usize> {
        let mut counts: HashMap<Register, usize> = HashMap::new();
        for instr in &function.instructions {
            for def in instruction_info::defined_registers(instr) {
                *counts.entry(def).or_insert(0) += 1;
            }
        }
        counts
    }

    /// 分析函数内所有栈分配与使用模式（穷尽检查全部 LIR 指令，确保 100% 逃逸安全）
    fn analyze_stack_slots(
        &self,
        function: &LirFunction,
        cfg: &ControlFlowGraph,
    ) -> Memory2RegAnalysis {
        let basic_blocks = self.convert_cfg_to_basic_blocks(cfg);
        let instr_count = function.instructions.len();
        let mut instruction_to_block: Vec<Option<usize>> = vec![None; instr_count];
        for node in &cfg.nodes {
            for idx in node.instruction_range.0..node.instruction_range.1.min(instr_count) {
                instruction_to_block[idx] = Some(node.block_id);
            }
        }

        let def_counts = Self::count_register_definitions(function);
        let mut stack_slots: HashMap<Register, StackSlot> = HashMap::new();

        // 1. 收集所有单定义虚拟栈槽分配
        for (i, instr) in function.instructions.iter().enumerate() {
            if let Instruction::Alloc {
                dst,
                size,
                allocation_type: AllocationType::Stack,
                ..
            } = instr
            {
                if !dst.is_virtual() || def_counts.get(dst).copied().unwrap_or(0) != 1 {
                    continue;
                }
                stack_slots.insert(
                    *dst,
                    StackSlot {
                        alloc_instruction: i,
                        address_register: *dst,
                        size: *size,
                        promotable: true,
                        loads: Vec::new(),
                        stores: Vec::new(),
                        store_to_block: HashMap::new(),
                        load_to_block: HashMap::new(),
                        load_blocks: HashSet::new(),
                        store_blocks: HashSet::new(),
                    },
                );
            }
        }

        // 2. 穷尽扫描所有指令：仅当栈槽地址只用于 offset==0 的 Load64 / Store64.addr 时才可提升
        //    注意：若 `Store64 [s], q` 将另一栈槽地址 `q` 存入 `s`，逃逸的是 `q` 的地址（`q` 不可提升），
        //    而 `s` 本身只是存放 64 位标量/指针值的普通局部槽，完全可以安全提升至寄存器。
        for (i, instr) in function.instructions.iter().enumerate() {
            let current_block = instruction_to_block.get(i).copied().flatten();

            match instr {
                Instruction::Alloc { dst, .. }
                    if stack_slots
                        .get(dst)
                        .map_or(false, |s| s.alloc_instruction == i) => {}
                Instruction::Load64 {
                    addr, offset, ..
                } => {
                    if let Some(slot) = stack_slots.get_mut(addr) {
                        if *offset == 0 {
                            slot.loads.push(i);
                            if let Some(block_id) = current_block {
                                slot.load_to_block.insert(i, block_id);
                                slot.load_blocks.insert(block_id);
                            }
                        } else {
                            slot.promotable = false;
                        }
                    }
                }
                Instruction::Store64 {
                    addr,
                    offset,
                    src,
                    ..
                } => {
                    // 源操作数引用了某栈槽地址 => 该栈槽地址被存入内存（取址逃逸），不可提升
                    for r in instruction_info::operand_registers(src) {
                        if let Some(escaped_slot) = stack_slots.get_mut(&r) {
                            escaped_slot.promotable = false;
                        }
                    }
                    if let Some(slot) = stack_slots.get_mut(addr) {
                        // 仅排除非零偏移访问；MIR Phi 降级的 Store64（span={MAX,MAX}）现由标准
                        // Cytron 剪枝 SSA 算法（精确支配树 + IDF + 并行复制 Phi 消除）完全安全提升，
                        // 解锁所有循环变量（i/closest/best 等）与分支合流变量的寄存器化
                        if *offset != 0 {
                            slot.promotable = false;
                        } else {
                            slot.stores.push(i);
                            if let Some(block_id) = current_block {
                                slot.store_to_block.insert(i, block_id);
                                slot.store_blocks.insert(block_id);
                            }
                        }
                    }
                }
                other => {
                    // 任何其它指令读取栈槽地址（Move/Add/Sub/Call/CallIndirect/Return/Load32/Store32/
                    // Load8/Store8/LoadPair/StorePair/StructField*/MemCopy/Free/Phi/Syscall6 等）均视为逃逸或非标量访问
                    for r in instruction_info::used_registers(other) {
                        if let Some(slot) = stack_slots.get_mut(&r) {
                            slot.promotable = false;
                        }
                    }
                }
            }
        }

        let mut addr_regs: Vec<Register> = stack_slots.keys().copied().collect();
        addr_regs.sort_by_key(|r| r.id());

        let mut promotable_slots = Vec::new();
        for addr_reg in addr_regs {
            if let Some(slot) = stack_slots.get(&addr_reg) {
                if slot.promotable && !slot.stores.is_empty() {
                    promotable_slots.push(addr_reg);
                }
            }
        }

        Memory2RegAnalysis {
            stack_slots,
            promotable_slots,
            basic_blocks,
            phi_insertions: Vec::new(),
            dominance_info: None,
        }
    }

    /// 为单个栈槽计算基本块级入口活跃集合 (`live_in`)，用于 Pruned SSA 避免插入死 Phi
    fn compute_slot_live_in(
        slot: &StackSlot,
        basic_blocks: &HashMap<usize, BasicBlock>,
        reachable_blocks: &HashSet<usize>,
    ) -> HashSet<usize> {
        // 统计每个基本块中最早的 load 与最早的 store 位置
        let mut first_load: HashMap<usize, usize> = HashMap::new();
        for (&idx, &bb) in &slot.load_to_block {
            if reachable_blocks.contains(&bb) {
                first_load
                    .entry(bb)
                    .and_modify(|m| *m = (*m).min(idx))
                    .or_insert(idx);
            }
        }
        let mut first_store: HashMap<usize, usize> = HashMap::new();
        for (&idx, &bb) in &slot.store_to_block {
            if reachable_blocks.contains(&bb) {
                first_store
                    .entry(bb)
                    .and_modify(|m| *m = (*m).min(idx))
                    .or_insert(idx);
            }
        }

        let mut live_in: HashSet<usize> = HashSet::new();
        let mut worklist: Vec<usize> = Vec::new();

        for (&bb, &ld_pos) in &first_load {
            let exposed_use = match first_store.get(&bb) {
                None => true,
                Some(&st_pos) => ld_pos < st_pos,
            };
            if exposed_use && live_in.insert(bb) {
                worklist.push(bb);
            }
        }

        while let Some(bb) = worklist.pop() {
            if let Some(block) = basic_blocks.get(&bb) {
                for &pred in &block.predecessors {
                    if !reachable_blocks.contains(&pred) {
                        continue;
                    }
                    // 若前驱块在定义前未覆盖，则向前继续传播活跃性；若前驱块覆盖了该槽，则截断于前驱块内部
                    let pred_has_def = first_store.contains_key(&pred);
                    if !pred_has_def && live_in.insert(pred) {
                        worklist.push(pred);
                    }
                }
            }
        }

        live_in
    }

    /// 为单个栈槽计算剪枝 SSA 迭代支配边界 (IDF) 需要插入 Phi 的基本块集合
    fn compute_slot_phi_blocks(
        slot: &StackSlot,
        basic_blocks: &HashMap<usize, BasicBlock>,
        dom_info: &DominanceInfo,
        reachable_blocks: &HashSet<usize>,
    ) -> Vec<usize> {
        if slot.loads.is_empty() || slot.stores.is_empty() {
            return Vec::new();
        }

        let live_in = Self::compute_slot_live_in(slot, basic_blocks, reachable_blocks);
        if live_in.is_empty() {
            return Vec::new();
        }

        let mut worklist: Vec<usize> = slot
            .store_blocks
            .iter()
            .copied()
            .filter(|b| reachable_blocks.contains(b))
            .collect();
        worklist.sort_unstable();

        let mut ever_on_worklist: HashSet<usize> = worklist.iter().copied().collect();
        let mut phi_blocks: HashSet<usize> = HashSet::new();

        while let Some(b) = worklist.pop() {
            if let Some(df) = dom_info.dominance_frontiers.get(&b) {
                let mut df_sorted: Vec<usize> = df.iter().copied().collect();
                df_sorted.sort_unstable();
                for y in df_sorted {
                    if !live_in.contains(&y) {
                        continue;
                    }
                    // 仅在真正拥有 >=2 条可达前驱边的合流块插入 Phi
                    let reachable_pred_count = basic_blocks
                        .get(&y)
                        .map(|bb| {
                            bb.predecessors
                                .iter()
                                .filter(|p| reachable_blocks.contains(p))
                                .count()
                        })
                        .unwrap_or(0);
                    if reachable_pred_count < 2 {
                        continue;
                    }
                    if phi_blocks.insert(y) && ever_on_worklist.insert(y) {
                        worklist.push(y);
                    }
                }
            }
        }

        let mut sorted: Vec<usize> = phi_blocks.into_iter().collect();
        sorted.sort_unstable();
        sorted
    }

    /// 检查针对 `phi_blocks` 插入 `Instruction::Phi` 是否满足所有 `LirVerifier` 标签不变量
    fn phi_blocks_have_valid_labels(
        phi_blocks: &[usize],
        basic_blocks: &HashMap<usize, BasicBlock>,
        reachable_blocks: &HashSet<usize>,
        function: &LirFunction,
    ) -> bool {
        for &bb_id in phi_blocks {
            let Some(bb) = basic_blocks.get(&bb_id) else {
                return false;
            };
            // 目标块开头必须是 Label，保证 Phi 紧随其后处于块首区域
            if !matches!(
                function.instructions.get(bb.start),
                Some(Instruction::Label { .. })
            ) {
                return false;
            }
            // 所有可达前驱必须拥有合法标签
            for &pred_id in &bb.predecessors {
                if !reachable_blocks.contains(&pred_id) {
                    continue;
                }
                if basic_blocks.get(&pred_id).and_then(|p| p.label).is_none() {
                    return false;
                }
            }
        }
        true
    }

    /// 基于支配边界 + 支配树 DFS 计算 φ 节点插入位置与精确 incoming（供测试与内部复用）
    fn compute_phi_insertions(
        &self,
        function: &mut LirFunction,
        analysis: &Memory2RegAnalysis,
        dominance_info: &DominanceInfo,
    ) -> Vec<PhiInsertion> {
        let Some(entry_block) = Self::find_entry_block(&analysis.basic_blocks) else {
            return Vec::new();
        };
        let dom_info = Self::ensure_dominance_info(&analysis.basic_blocks, entry_block, dominance_info);
        let reachable_blocks: HashSet<usize> = dom_info.dominators.keys().copied().collect();

        // 1. 计算每个可提升槽位需要的 Phi 块并分配目标寄存器
        let mut phi_dst_map: HashMap<(Register, usize), Register> = HashMap::new();
        let mut block_phis: HashMap<usize, Vec<(Register, Register)>> = HashMap::new();
        let mut slot_list: Vec<Register> = Vec::new();

        for &slot_reg in &analysis.promotable_slots {
            let Some(slot) = analysis.stack_slots.get(&slot_reg) else {
                continue;
            };
            let phi_blocks =
                Self::compute_slot_phi_blocks(slot, &analysis.basic_blocks, &dom_info, &reachable_blocks);
            if phi_blocks.is_empty() {
                continue;
            }
            slot_list.push(slot_reg);
            for bb_id in phi_blocks {
                let dst = function.new_register();
                phi_dst_map.insert((slot_reg, bb_id), dst);
                block_phis.entry(bb_id).or_default().push((slot_reg, dst));
            }
        }

        if phi_dst_map.is_empty() {
            return Vec::new();
        }

        // 2. 通过支配树 DFS 精确填充每个 Phi 的 incoming 列表
        let slot_set: HashSet<Register> = slot_list.iter().copied().collect();
        let mut current_def: HashMap<Register, Vec<Operand>> = HashMap::new();
        let mut phi_incoming: HashMap<(Register, usize), Vec<(LabelId, Operand)>> = HashMap::new();

        enum DfsStep {
            Enter(usize),
            Exit(Vec<Register>),
        }
        let mut dfs_stack: Vec<DfsStep> = vec![DfsStep::Enter(entry_block)];
        while let Some(step) = dfs_stack.pop() {
            match step {
                DfsStep::Exit(pushed) => {
                    for s in pushed {
                        if let Some(st) = current_def.get_mut(&s) {
                            st.pop();
                        }
                    }
                }
                DfsStep::Enter(bb_id) => {
                    let mut pushed: Vec<Register> = Vec::new();
                    if let Some(phis) = block_phis.get(&bb_id) {
                        for &(slot_reg, phi_dst) in phis {
                            current_def
                                .entry(slot_reg)
                                .or_default()
                                .push(Operand::Register { id: phi_dst });
                            pushed.push(slot_reg);
                        }
                    }

                    if let Some(bb) = analysis.basic_blocks.get(&bb_id) {
                        for idx in bb.start..bb.end.min(function.instructions.len()) {
                            if let Instruction::Store64 {
                                addr,
                                offset: 0,
                                src,
                                ..
                            } = &function.instructions[idx]
                            {
                                if slot_set.contains(addr) {
                                    current_def.entry(*addr).or_default().push(src.clone());
                                    pushed.push(*addr);
                                }
                            }
                        }

                        let pred_label = bb.label.unwrap_or(LabelId(bb_id));
                        let mut seen_succs: HashSet<usize> = HashSet::new();
                        for &succ_id in &bb.successors {
                            if !reachable_blocks.contains(&succ_id) || !seen_succs.insert(succ_id) {
                                continue;
                            }
                            if let Some(succ_phis) = block_phis.get(&succ_id) {
                                for &(slot_reg, _) in succ_phis {
                                    let val = current_def
                                        .get(&slot_reg)
                                        .and_then(|st| st.last())
                                        .cloned()
                                        .unwrap_or(Operand::Immediate { value: 0 });
                                    let entries = phi_incoming.entry((slot_reg, succ_id)).or_default();
                                    if !entries.iter().any(|(l, _)| *l == pred_label) {
                                        entries.push((pred_label, val));
                                    }
                                }
                            }
                        }
                    }

                    dfs_stack.push(DfsStep::Exit(pushed));
                    if let Some(children) = dom_info.dom_tree_children.get(&bb_id) {
                        for &child in children.iter().rev() {
                            dfs_stack.push(DfsStep::Enter(child));
                        }
                    }
                }
            }
        }

        // 3. 按确定性顺序组装 PhiInsertion 结果
        let mut result = Vec::with_capacity(phi_dst_map.len());
        let mut keys: Vec<(Register, usize)> = phi_dst_map.keys().copied().collect();
        keys.sort_by_key(|&(reg, bb)| (reg.id(), bb));

        for (slot_reg, bb_id) in keys {
            let dst = phi_dst_map[&(slot_reg, bb_id)];
            let mut incoming = phi_incoming.remove(&(slot_reg, bb_id)).unwrap_or_default();
            incoming.sort_by_key(|(lbl, _)| lbl.0);
            if !incoming.is_empty() {
                if let Some(bb) = analysis.basic_blocks.get(&bb_id) {
                    result.push(PhiInsertion {
                        block_id: bb_id,
                        variable: slot_reg,
                        dst_register: dst,
                        incoming,
                        actual_dst_register: Some(dst),
                        bb: bb.clone(),
                    });
                }
            }
        }

        result
    }

    /// 一次性执行剪枝 SSA Phi 放置 + 支配树 DFS 重命名 + 单趟指令变换
    fn promote_promotable_slots(
        &self,
        function: &mut LirFunction,
        analysis: &mut Memory2RegAnalysis,
        entry_block: usize,
        dom_info: &DominanceInfo,
    ) -> bool {
        let reachable_blocks: HashSet<usize> = dom_info.dominators.keys().copied().collect();
        let def_counts = Self::count_register_definitions(function);

        // 1. 过滤可安全提升的槽位并计算其 Phi 节点
        let mut active_slots: HashSet<Register> = HashSet::new();
        let mut dead_store_only_slots: Vec<Register> = Vec::new();
        let mut phi_dst_map: HashMap<(Register, usize), Register> = HashMap::new();
        let mut block_phis: HashMap<usize, Vec<(Register, Register)>> = HashMap::new();

        for &slot_reg in &analysis.promotable_slots {
            let Some(slot) = analysis.stack_slots.get(&slot_reg) else {
                continue;
            };
            if slot.loads.is_empty() {
                // 仅在全部 store 均位于可达块时清理死栈槽（避免误删 Effect handler 间接跳转块的写入）
                if slot.store_blocks.iter().all(|b| reachable_blocks.contains(b)) {
                    dead_store_only_slots.push(slot_reg);
                }
                continue;
            }
            // 若栈槽的任何 load 或 store 位于 CFG 不可达块（如 Effect handler / resume 经由 JumpRegister 间接进入的块），
            // 绝不可提升，以免破坏跨间接控制流边界的真实栈槽读写
            if slot
                .load_blocks
                .iter()
                .any(|b| !reachable_blocks.contains(b))
                || slot
                    .store_blocks
                    .iter()
                    .any(|b| !reachable_blocks.contains(b))
            {
                continue;
            }
            let phi_blocks = Self::compute_slot_phi_blocks(
                slot,
                &analysis.basic_blocks,
                dom_info,
                &reachable_blocks,
            );
            if !Self::phi_blocks_have_valid_labels(
                &phi_blocks,
                &analysis.basic_blocks,
                &reachable_blocks,
                function,
            ) {
                warn!(
                    "⚠️ 栈槽 {:?} 所需 Phi 块缺少合法标签，跳过提升以确保 Verifier 不变量",
                    slot_reg
                );
                continue;
            }
            active_slots.insert(slot_reg);
            for bb_id in phi_blocks {
                let dst = function.new_register();
                phi_dst_map.insert((slot_reg, bb_id), dst);
                block_phis.entry(bb_id).or_default().push((slot_reg, dst));
            }
        }

        // 确保每个块内的 Phi 顺序确定
        for phis in block_phis.values_mut() {
            phis.sort_by_key(|(slot_reg, _)| slot_reg.id());
        }

        if active_slots.is_empty() && dead_store_only_slots.is_empty() {
            return false;
        }

        let mut transformer = IndexInstructionTransformer::new();

        // 2. 清理仅有死存储的栈槽
        for slot_reg in dead_store_only_slots {
            if let Some(slot) = analysis.stack_slots.get(&slot_reg) {
                transformer.remove(slot.alloc_instruction);
                for &st_idx in &slot.stores {
                    transformer.remove(st_idx);
                }
            }
        }

        // 3. 对所有活跃可提升槽位执行支配树 DFS 重命名（迭代式，避免深 CFG 栈溢出）
        let mut current_def: HashMap<Register, Vec<Operand>> = HashMap::new();
        let mut phi_incoming: HashMap<(Register, usize), Vec<(LabelId, Operand)>> = HashMap::new();

        enum DfsStep {
            Enter(usize),
            Exit(Vec<Register>),
        }

        if !active_slots.is_empty() {
            let mut dfs_stack: Vec<DfsStep> = vec![DfsStep::Enter(entry_block)];
            while let Some(step) = dfs_stack.pop() {
                match step {
                    DfsStep::Exit(pushed) => {
                        for s in pushed {
                            if let Some(st) = current_def.get_mut(&s) {
                                st.pop();
                            }
                        }
                    }
                    DfsStep::Enter(bb_id) => {
                        let mut pushed: Vec<Register> = Vec::new();

                        // 3a. 块入口 Phi 定义压栈
                        if let Some(phis) = block_phis.get(&bb_id) {
                            for &(slot_reg, phi_dst) in phis {
                                current_def
                                    .entry(slot_reg)
                                    .or_default()
                                    .push(Operand::Register { id: phi_dst });
                                pushed.push(slot_reg);
                            }
                        }

                        // 3b. 按指令顺序重命名本块内的 Alloc / Store64 / Load64
                        if let Some(bb) = analysis.basic_blocks.get(&bb_id) {
                            let end = bb.end.min(function.instructions.len());
                            for idx in bb.start..end {
                                match &function.instructions[idx] {
                                    Instruction::Alloc { dst, .. }
                                        if active_slots.contains(dst) =>
                                    {
                                        transformer.remove(idx);
                                        if current_def.get(dst).map_or(false, |st| !st.is_empty()) {
                                            current_def
                                                .entry(*dst)
                                                .or_default()
                                                .push(Operand::Immediate { value: 0 });
                                            pushed.push(*dst);
                                        }
                                    }
                                    Instruction::Store64 {
                                        addr,
                                        offset: 0,
                                        src,
                                        span,
                                    } if active_slots.contains(addr) => {
                                        let addr_reg = *addr;
                                        let src_cloned = src.clone();
                                        let span_copy = *span;
                                        // 若 src 为物理寄存器或非单定义虚拟寄存器，先快照到新鲜 SSA 虚拟寄存器
                                        // 以保证后续跨块传播绝不读到被覆写的旧寄存器值
                                        let needs_snapshot = match &src_cloned {
                                            Operand::Register { id } => {
                                                id.is_physical()
                                                    || def_counts.get(id).copied().unwrap_or(0) > 1
                                            }
                                            Operand::Immediate { .. } | Operand::Label { .. } => {
                                                false
                                            }
                                            _ => true,
                                        };
                                        let val = if needs_snapshot {
                                            let fresh = function.new_register();
                                            transformer.replace(
                                                idx,
                                                Instruction::Move {
                                                    dst: fresh,
                                                    src: src_cloned,
                                                    span: span_copy,
                                                },
                                            );
                                            Operand::Register { id: fresh }
                                        } else {
                                            transformer.remove(idx);
                                            src_cloned
                                        };
                                        current_def.entry(addr_reg).or_default().push(val);
                                        pushed.push(addr_reg);
                                    }
                                    Instruction::Load64 {
                                        dst,
                                        addr,
                                        offset: 0,
                                        span,
                                    } if active_slots.contains(addr) => {
                                        let val = current_def
                                            .get(addr)
                                            .and_then(|st| st.last())
                                            .cloned()
                                            .unwrap_or(Operand::Immediate { value: 0 });
                                        transformer.replace(
                                            idx,
                                            Instruction::Move {
                                                dst: *dst,
                                                src: val,
                                                span: *span,
                                            },
                                        );
                                    }
                                    _ => {}
                                }
                            }

                            // 3c. 为所有可达后继块的 Phi 节点填充本块出边 incoming
                            if let Some(pred_label) = bb.label {
                                let mut seen_succs: HashSet<usize> = HashSet::new();
                                for &succ_id in &bb.successors {
                                    if !reachable_blocks.contains(&succ_id)
                                        || !seen_succs.insert(succ_id)
                                    {
                                        continue;
                                    }
                                    if let Some(succ_phis) = block_phis.get(&succ_id) {
                                        for &(slot_reg, _) in succ_phis {
                                            let val = current_def
                                                .get(&slot_reg)
                                                .and_then(|st| st.last())
                                                .cloned()
                                                .unwrap_or(Operand::Immediate { value: 0 });
                                            let entries =
                                                phi_incoming.entry((slot_reg, succ_id)).or_default();
                                            if !entries.iter().any(|(l, _)| *l == pred_label) {
                                                entries.push((pred_label, val));
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // 3d. 先压入 Exit，再逆序压入支配树子节点以保证正序 DFS 遍历
                        dfs_stack.push(DfsStep::Exit(pushed));
                        if let Some(children) = dom_info.dom_tree_children.get(&bb_id) {
                            for &child in children.iter().rev() {
                                dfs_stack.push(DfsStep::Enter(child));
                            }
                        }
                    }
                }
            }

            // 4. 清理不可达死块中对已提升栈槽的残留引用，确保无悬空 Alloc 使用
            for (&bb_id, bb) in &analysis.basic_blocks {
                if reachable_blocks.contains(&bb_id) {
                    continue;
                }
                let end = bb.end.min(function.instructions.len());
                for idx in bb.start..end {
                    match &function.instructions[idx] {
                        Instruction::Alloc { dst, .. } if active_slots.contains(dst) => {
                            transformer.remove(idx);
                        }
                        Instruction::Store64 {
                            addr, offset: 0, ..
                        } if active_slots.contains(addr) => {
                            transformer.remove(idx);
                        }
                        Instruction::Load64 {
                            dst,
                            addr,
                            offset: 0,
                            span,
                        } if active_slots.contains(addr) => {
                            transformer.replace(
                                idx,
                                Instruction::Move {
                                    dst: *dst,
                                    src: Operand::Immediate { value: 0 },
                                    span: *span,
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }

            // 5. 在每个 Phi 块的 Label 之后立即插入 Instruction::Phi，并同步记录到 analysis.phi_insertions
            let mut sorted_phi_blocks: Vec<usize> = block_phis.keys().copied().collect();
            sorted_phi_blocks.sort_unstable();

            for bb_id in sorted_phi_blocks {
                let Some(bb) = analysis.basic_blocks.get(&bb_id) else {
                    continue;
                };
                let insert_pos = bb.start + 1;
                if let Some(phis) = block_phis.get(&bb_id) {
                    for &(slot_reg, phi_dst) in phis {
                        let mut incoming =
                            phi_incoming.remove(&(slot_reg, bb_id)).unwrap_or_default();
                        incoming.sort_by_key(|(lbl, _)| lbl.0);
                        transformer.insert(
                            insert_pos,
                            Instruction::Phi {
                                dst: phi_dst,
                                incoming: incoming.clone(),
                                span: Span::dummy(),
                            },
                        );
                        analysis.phi_insertions.push(PhiInsertion {
                            block_id: bb_id,
                            variable: slot_reg,
                            dst_register: phi_dst,
                            incoming,
                            actual_dst_register: Some(phi_dst),
                            bb: bb.clone(),
                        });
                    }
                }
            }
        }

        let (changed, ..) = transformer.apply_to_function(function);
        debug!(
            "Memory2Reg({}) 提升 {} 个栈槽, 插入 {} 个 Phi, changed={}",
            function.name,
            active_slots.len(),
            analysis.phi_insertions.len(),
            changed
        );
        changed
    }
}

impl FunctionPass for Memory2RegPass {
    fn name(&self) -> &str {
        "mem2reg"
    }

    fn description(&self) -> &str {
        "Memory2Reg优化 - 基于剪枝 SSA 支配树将标量栈槽提升为寄存器与 Phi"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        analyses: &mut AnalysisManager,
    ) -> PassResult {
        let cfg = match analyses.get_result::<ControlFlowGraph>("cfg") {
            Some(cfg) => cfg.clone(),
            None => {
                info!("❌ Memory2Reg失败：没有CFG分析结果");
                return PassResult::Failed("Missing CFG analysis".to_string());
            }
        };

        // 优先使用精确 CFG 支配信息（确保 immediate_dominators / dom_tree_children / DF 始终与当前 CFG 完全同步）
        let _ssa_hint = analyses.get_result::<SsaConstructionResult>("ssa-construction");
        let dom_info = DominanceInfo::compute(&cfg);

        let mut analysis = self.analyze_stack_slots(function, &cfg);
        analysis.dominance_info = Some(dom_info.clone());

        if analysis.promotable_slots.is_empty() {
            trace!("Memory2Reg({}): 没有可提升的栈槽", function.name);
            analyses.store_result(self.name().to_string(), Box::new(analysis));
            return PassResult::Unchanged;
        }

        let changed =
            self.promote_promotable_slots(function, &mut analysis, cfg.entry_block, &dom_info);

        analyses.store_result(self.name().to_string(), Box::new(analysis));

        if changed {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }

    fn required_analyses(&self) -> Vec<&'static str> {
        vec!["cfg", "ssa-construction"]
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["def-use", "cfg"]
    }
}

#[cfg(test)]
mod tests;
