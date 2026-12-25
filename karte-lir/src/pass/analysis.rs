use super::instruction_info;
use super::{AnalysisManager, AnalysisPass, AnalysisResult};
use crate::{Instruction, LabelId, LirFunction, Register};
use log::debug;
use std::any::Any;
use std::collections::{HashMap, HashSet};

/// 控制流图节点
#[derive(Debug, Clone)]
pub struct ControlFlowNode {
    /// 基本块ID
    pub block_id: usize,
    /// 指令范围 [start, end)
    pub instruction_range: (usize, usize),
    /// 前驱节点
    pub predecessors: Vec<usize>,
    /// 后继节点
    pub successors: Vec<usize>,
    /// 标签（如果有）
    pub label: Option<LabelId>,
}

/// 控制流图分析结果
#[derive(Debug, Clone)]
pub struct ControlFlowGraph {
    /// 所有基本块
    pub nodes: Vec<ControlFlowNode>,
    /// 入口块
    pub entry_block: usize,
    /// 出口块
    pub exit_blocks: Vec<usize>,
    /// 标签到块ID的映射
    pub label_to_block: HashMap<LabelId, usize>,
    /// block_id 到数组索引的映射
    id_to_index: HashMap<usize, usize>,
}

impl ControlFlowGraph {
    /// 根据 block_id 获取节点
    ///
    /// 注意：不要直接使用 `cfg.nodes[block_id]`，因为 block_id 可能不等于数组索引
    /// （特别是在 block 重排之后）
    pub fn get_node_by_id(&self, block_id: usize) -> Option<&ControlFlowNode> {
        self.id_to_index
            .get(&block_id)
            .and_then(|&idx| self.nodes.get(idx))
    }

    /// 根据 block_id 获取节点的可变引用
    pub fn get_node_by_id_mut(&mut self, block_id: usize) -> Option<&mut ControlFlowNode> {
        self.id_to_index
            .get(&block_id)
            .copied()
            .and_then(|idx| self.nodes.get_mut(idx))
    }

    /// 构建 id_to_index ��射
    fn build_id_to_index_map(&mut self) {
        self.id_to_index.clear();
        for (idx, node) in self.nodes.iter().enumerate() {
            self.id_to_index.insert(node.block_id, idx);
        }
    }
}

impl AnalysisResult for ControlFlowGraph {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 定义-使用链分析结果
#[derive(Debug)]
pub struct DefUseChains {
    /// 每个寄存器的定义位置 (寄存器ID -> 指令位置列表)
    pub definitions: HashMap<Register, Vec<usize>>,
    /// 每个寄存器的使用位置 (寄存器ID -> 指令位置列表)
    pub uses: HashMap<Register, Vec<usize>>,
    /// 每个指令定义的寄存器
    pub instruction_defs: HashMap<usize, Vec<Register>>,
    /// 每个指令使用的寄存器
    pub instruction_uses: HashMap<usize, Vec<Register>>,
}

impl AnalysisResult for DefUseChains {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 活跃变量分析结果
#[derive(Debug)]
pub struct LivenessAnalysis {
    /// 每个基本块入口处的活跃变量
    pub live_in: HashMap<usize, HashSet<Register>>,
    /// 每个基本块出口处的活跃变量
    pub live_out: HashMap<usize, HashSet<Register>>,
    /// 每个指令位置的活跃变量
    pub live_at_instruction: HashMap<usize, HashSet<Register>>,
    /// 反向索引：register → 该寄存器活跃的指令位置列表（已排序去重）
    pub register_live_instructions: HashMap<Register, Vec<usize>>,
}

impl LivenessAnalysis {
    /// 从反向索引重建指定指令位置的活跃寄存器集合
    ///
    /// 遍历 register_live_instructions，找出在该指令位置活跃的寄存器。
    /// 由于 live_at_instruction 不再逐指令 clone 存储，测试代码应使用此方法。
    pub fn get_live_at(&self, instr_idx: usize) -> HashSet<Register> {
        let mut live = HashSet::new();
        for (&reg, instrs) in &self.register_live_instructions {
            // instrs 已排序，用二分查找
            if instrs.binary_search(&instr_idx).is_ok() {
                live.insert(reg);
            }
        }
        live
    }
}

impl AnalysisResult for LivenessAnalysis {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 控制流图分析 Pass
#[derive(Debug)]
pub struct ControlFlowAnalysis;

impl Default for ControlFlowAnalysis {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlFlowAnalysis {
    pub fn new() -> Self {
        Self
    }

    /// 构建控制流图
    fn build_cfg(&self, function: &LirFunction) -> crate::Result<ControlFlowGraph> {
        let mut nodes = Vec::new();
        let mut label_to_block = HashMap::new();

        // 第一阶段：识别基本块边界
        let block_starts = self.find_basic_block_starts(function);

        // 第二阶段：创建基本块节点
        for (i, &start) in block_starts.iter().enumerate() {
            let end = if i + 1 < block_starts.len() {
                block_starts[i + 1]
            } else {
                function.instructions.len()
            };

            let mut node = ControlFlowNode {
                block_id: i,
                instruction_range: (start, end),
                predecessors: Vec::new(),
                successors: Vec::new(),
                label: None,
            };

            // 检查是否有标签
            if start < function.instructions.len() {
                if let Instruction::Label { id, .. } = &function.instructions[start] {
                    node.label = Some(*id);
                    label_to_block.insert(*id, i);
                }
            }

            nodes.push(node);
        }

        // 第三阶段：建立控制流边
        self.build_control_flow_edges(&mut nodes, function, &label_to_block)?;

        // 确定入口和出口块
        let entry_block = 0; // 第一个块是入口
        let exit_blocks = self.find_exit_blocks(&nodes, function);
        debug!("lir: \n{:?}", function);
        debug!("🔍 控制流图分析结果: {:?}", nodes);

        // 构建 id_to_index 映射
        let mut id_to_index = HashMap::new();
        for (idx, node) in nodes.iter().enumerate() {
            id_to_index.insert(node.block_id, idx);
        }

        Ok(ControlFlowGraph {
            nodes,
            entry_block,
            exit_blocks,
            label_to_block,
            id_to_index,
        })
    }

    /// 找到基本块的起始位置
    fn find_basic_block_starts(&self, function: &LirFunction) -> Vec<usize> {
        let mut starts = vec![0]; // 函数开始总是一个基本块
        let mut is_leader = vec![false; function.instructions.len()];
        is_leader[0] = true;

        for (i, instruction) in function.instructions.iter().enumerate() {
            match instruction {
                // 标签是基本块的开始
                Instruction::Label { .. } => {
                    is_leader[i] = true;
                }
                // 跳转指令的目标是基本块的开始
                Instruction::Jump { .. }
                | Instruction::JumpEqual { .. }
                | Instruction::JumpNotEqual { .. }
                | Instruction::JumpLess { .. }
                | Instruction::JumpLessEqual { .. }
                | Instruction::JumpGreater { .. }
                | Instruction::JumpGreaterEqual { .. }
                | Instruction::FloatBranch { .. } => {
                    // 标记跳转目标为基本块开始（稍后处理）
                    // 跳转指令的下一条指令也是基本块开始
                    if i + 1 < function.instructions.len() {
                        is_leader[i + 1] = true;
                    }
                }
                // 返回/不可达/间接跳转指令的下一条指令是基本块开始
                Instruction::Return { .. }
                | Instruction::Panic { .. }
                | Instruction::JumpIndirect { .. }
                | Instruction::JumpRegister { .. } => {
                    if i + 1 < function.instructions.len() {
                        is_leader[i + 1] = true;
                    }
                }
                _ => {}
            }
        }

        // 收集所有基本块开始位置
        for (i, &is_start) in is_leader.iter().enumerate() {
            if is_start && i > 0 {
                starts.push(i);
            }
        }

        starts.sort();
        starts.dedup();
        starts
    }

    /// 建立控制流边
    fn build_control_flow_edges(
        &self,
        nodes: &mut [ControlFlowNode],
        function: &LirFunction,
        label_to_block: &HashMap<LabelId, usize>,
    ) -> crate::Result<()> {
        let nodes_len = nodes.len();

        for (block_id, node) in nodes.iter_mut().enumerate() {
            let (start, end) = node.instruction_range;

            if start >= end {
                continue;
            }

            // 查看基本块的最后一条指令
            let last_instruction_idx = end - 1;
            if last_instruction_idx >= function.instructions.len() {
                continue;
            }

            let last_instruction = &function.instructions[last_instruction_idx];

            match last_instruction {
                // 无条件跳转
                Instruction::Jump { target, .. } => {
                    if let Some(&target_block) = label_to_block.get(target) {
                        node.successors.push(target_block);
                    }
                }
                // 条件跳转
                Instruction::JumpEqual { target, .. }
                | Instruction::JumpNotEqual { target, .. }
                | Instruction::JumpLess { target, .. }
                | Instruction::JumpLessEqual { target, .. }
                | Instruction::JumpGreater { target, .. }
                | Instruction::JumpGreaterEqual { target, .. }
                | Instruction::FloatBranch { target, .. } => {
                    // 跳转目标
                    if let Some(&target_block) = label_to_block.get(target) {
                        node.successors.push(target_block);
                    }
                    // 顺序执行到下一个基本块
                    if block_id + 1 < nodes_len {
                        node.successors.push(block_id + 1);
                    }
                }
                // 返回/不可达/间接跳转指令没有 fallthrough 后继
                Instruction::Return { .. }
                | Instruction::Panic { .. }
                | Instruction::JumpIndirect { .. }
                | Instruction::JumpRegister { .. } => {
                    // 没有后继
                }
                // 其他指令：顺序执行到下一个基本块
                _ => {
                    if block_id + 1 < nodes_len {
                        node.successors.push(block_id + 1);
                    }
                }
            }
        }

        // 建立前驱关系
        for block_id in 0..nodes_len {
            let successors = nodes[block_id].successors.clone();
            for &successor in &successors {
                if successor < nodes_len {
                    nodes[successor].predecessors.push(block_id);
                }
            }
        }

        Ok(())
    }

    /// 找到出口块
    fn find_exit_blocks(&self, nodes: &[ControlFlowNode], function: &LirFunction) -> Vec<usize> {
        let mut exit_blocks = Vec::new();

        for (block_id, node) in nodes.iter().enumerate() {
            // 没有后继的块是出口块
            if node.successors.is_empty() {
                exit_blocks.push(block_id);
            } else {
                // 或者包含返回指令的块
                let (start, end) = node.instruction_range;
                for i in start..end {
                    if i < function.instructions.len()
                        && matches!(function.instructions[i], Instruction::Return { .. } | Instruction::Panic { .. })
                    {
                        exit_blocks.push(block_id);
                        break;
                    }
                }
            }
        }

        exit_blocks
    }
}

impl AnalysisPass for ControlFlowAnalysis {
    fn name(&self) -> &str {
        "cfg"
    }

    fn description(&self) -> &str {
        "控制流图分析 - 构建基本块和控制流信息"
    }

    fn analyze_function(
        &mut self,
        function: &LirFunction,
        _analyses: &AnalysisManager,
    ) -> crate::Result<Box<dyn AnalysisResult>> {
        let cfg = self.build_cfg(function)?;
        Ok(Box::new(cfg))
    }
}

/// 定义-使用链分析 Pass
#[derive(Debug)]
pub struct DefUseAnalysis;

impl Default for DefUseAnalysis {
    fn default() -> Self {
        Self::new()
    }
}

impl DefUseAnalysis {
    pub fn new() -> Self {
        Self
    }

    /// 构建定义-使用链
    fn build_def_use_chains(&self, function: &LirFunction) -> crate::Result<DefUseChains> {
        let mut definitions = HashMap::new();
        let mut uses = HashMap::new();
        let mut instruction_defs = HashMap::new();
        let mut instruction_uses = HashMap::new();

        for (instruction_index, instruction) in function.instructions.iter().enumerate() {
            let (defs, used) = self.analyze_instruction(instruction);

            // 记录指令的定义和使用
            instruction_defs.insert(instruction_index, defs.clone());
            instruction_uses.insert(instruction_index, used.clone());

            // 记录每个寄存器的定义位置
            for def_reg in defs {
                definitions
                    .entry(def_reg)
                    .or_insert_with(Vec::new)
                    .push(instruction_index);
            }

            // 记录每个寄存器的使用位置
            for use_reg in used {
                uses.entry(use_reg)
                    .or_insert_with(Vec::new)
                    .push(instruction_index);
            }
        }

        Ok(DefUseChains {
            definitions,
            uses,
            instruction_defs,
            instruction_uses,
        })
    }

    /// 分析单条指令的定义和使用（委托至权威的 `instruction_info` 模块）
    fn analyze_instruction(&self, instruction: &Instruction) -> (Vec<Register>, Vec<Register>) {
        (
            instruction_info::defined_registers(instruction),
            instruction_info::used_registers(instruction),
        )
    }
}

impl AnalysisPass for DefUseAnalysis {
    fn name(&self) -> &str {
        "def-use"
    }

    fn description(&self) -> &str {
        "定义-使用链分析 - 跟踪每个寄存器的定义和使用位置"
    }

    fn analyze_function(
        &mut self,
        function: &LirFunction,
        _analyses: &AnalysisManager,
    ) -> crate::Result<Box<dyn AnalysisResult>> {
        let def_use = self.build_def_use_chains(function)?;
        Ok(Box::new(def_use))
    }
}

/// 活跃变量分析 Pass
///
/// 实现标准的向后数据流分析算法，正确处理 Phi 指令的特殊语义。
///
/// ## 算法
/// 使用迭代数据流方程求解：
/// - live_out[B] = ∪(live_in[S] for S in successors(B))
/// - live_in[B] = use[B] ∪ (live_out[B] - def[B])
///
/// ## Phi 指令处理
/// Phi 指令 `dst = φ(val1 from pred1, val2 from pred2, ...)` 的语义：
/// - dst 在当前块入口被定义
/// - val1 在 pred1 块出口被使用
/// - val2 在 pred2 块出口被使用
#[derive(Debug)]
pub struct LivenessAnalysisPass;

impl Default for LivenessAnalysisPass {
    fn default() -> Self {
        Self::new()
    }
}

impl LivenessAnalysisPass {
    pub fn new() -> Self {
        Self
    }

    /// 执行活跃度分析（紧凑密集位图 `Vec<u64>` 实现，零循环内 HashSet 克隆）
    fn analyze_liveness(
        &self,
        function: &LirFunction,
        cfg: &ControlFlowGraph,
        def_use: &DefUseChains,
    ) -> crate::Result<LivenessAnalysis> {
        debug!("🔍 开始密集位图活跃度分析");

        // 0. 为函数中涉及的所有寄存器建立紧凑的稠密编号 [0..num_regs)
        let mut reg_to_bit: HashMap<Register, usize> =
            HashMap::with_capacity(def_use.definitions.len() + def_use.uses.len());
        let mut bit_to_reg: Vec<Register> = Vec::with_capacity(reg_to_bit.capacity());
        let mut intern = |reg: Register| -> usize {
            if let Some(&idx) = reg_to_bit.get(&reg) {
                idx
            } else {
                let idx = bit_to_reg.len();
                reg_to_bit.insert(reg, idx);
                bit_to_reg.push(reg);
                idx
            }
        };
        for &r in def_use.definitions.keys() {
            intern(r);
        }
        for &r in def_use.uses.keys() {
            intern(r);
        }

        let num_regs = bit_to_reg.len();
        let words = num_regs.div_ceil(64);
        let num_blocks = cfg.nodes.len();

        #[inline]
        fn bit_set(bits: &mut [u64], idx: usize) {
            bits[idx >> 6] |= 1u64 << (idx & 63);
        }
        #[inline]
        fn bit_clear(bits: &mut [u64], idx: usize) {
            bits[idx >> 6] &= !(1u64 << (idx & 63));
        }
        #[inline]
        fn bit_contains(bits: &[u64], idx: usize) -> bool {
            (bits[idx >> 6] & (1u64 << (idx & 63))) != 0
        }

        // 建立 block_id -> dense node index 映射，避免循环内 HashMap 查找
        let mut block_id_to_dense: HashMap<usize, usize> = HashMap::with_capacity(num_blocks);
        for (dense_idx, node) in cfg.nodes.iter().enumerate() {
            block_id_to_dense.insert(node.block_id, dense_idx);
        }

        // 1. 计算每个基本块的 dense use / def 位图与 Phi 前驱边附加活跃位图
        let mut block_use: Vec<Vec<u64>> = vec![vec![0u64; words]; num_blocks];
        let mut block_def: Vec<Vec<u64>> = vec![vec![0u64; words]; num_blocks];
        // phi_edge_use[pred_dense]：后继块 Phi 从 pred 边读取的寄存器集合
        let mut phi_edge_use: Vec<Vec<u64>> = vec![vec![0u64; words]; num_blocks];

        for (b, node) in cfg.nodes.iter().enumerate() {
            let (start, end) = node.instruction_range;
            let use_bits = &mut block_use[b];
            let def_bits = &mut block_def[b];

            for instr_idx in start..end {
                if instr_idx >= function.instructions.len() {
                    continue;
                }
                let instruction = &function.instructions[instr_idx];

                if let Instruction::Phi { dst, incoming, .. } = instruction {
                    if let Some(&dst_bit) = reg_to_bit.get(dst) {
                        bit_set(def_bits, dst_bit);
                    }
                    for (pred_label, operand) in incoming {
                        if let Some(&pred_block_id) = cfg.label_to_block.get(pred_label) {
                            if let Some(&pred_dense) = block_id_to_dense.get(&pred_block_id) {
                                for reg in instruction_info::operand_registers(operand) {
                                    if let Some(&bit) = reg_to_bit.get(&reg) {
                                        bit_set(&mut phi_edge_use[pred_dense], bit);
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }

                if let Some(uses) = def_use.instruction_uses.get(&instr_idx) {
                    for &reg in uses {
                        if let Some(&bit) = reg_to_bit.get(&reg) {
                            if !bit_contains(def_bits, bit) {
                                bit_set(use_bits, bit);
                            }
                        }
                    }
                }
                if let Some(defs) = def_use.instruction_defs.get(&instr_idx) {
                    for &reg in defs {
                        if let Some(&bit) = reg_to_bit.get(&reg) {
                            bit_set(def_bits, bit);
                        }
                    }
                }
            }
        }

        // 预解析后继的 dense 索引
        let succs_dense: Vec<Vec<usize>> = cfg
            .nodes
            .iter()
            .map(|node| {
                node.successors
                    .iter()
                    .filter_map(|sid| block_id_to_dense.get(sid).copied())
                    .collect()
            })
            .collect();

        // 2. 纯位运算迭代不动点求解 block live_in / live_out
        let mut live_in_bits: Vec<Vec<u64>> = vec![vec![0u64; words]; num_blocks];
        let mut live_out_bits: Vec<Vec<u64>> = vec![vec![0u64; words]; num_blocks];

        let mut changed = true;
        let mut iteration = 0usize;
        while changed {
            changed = false;
            iteration += 1;

            for b in (0..num_blocks).rev() {
                for w in 0..words {
                    let mut out_w = phi_edge_use[b][w];
                    for &s in &succs_dense[b] {
                        out_w |= live_in_bits[s][w];
                    }
                    let in_w = block_use[b][w] | (out_w & !block_def[b][w]);
                    if out_w != live_out_bits[b][w] {
                        live_out_bits[b][w] = out_w;
                        changed = true;
                    }
                    if in_w != live_in_bits[b][w] {
                        live_in_bits[b][w] = in_w;
                        changed = true;
                    }
                }
            }
        }
        debug!("活跃度位图分析迭代次数: {}", iteration);

        // 3. 单趟反向扫描每个基本块，生成反向索引 register_live_instructions（零逐指令克隆）
        let mut register_live_by_bit: Vec<Vec<usize>> = vec![Vec::new(); num_regs];
        let mut current_live = vec![0u64; words];

        for (b, node) in cfg.nodes.iter().enumerate() {
            let (start, end) = node.instruction_range;
            current_live.copy_from_slice(&live_out_bits[b]);

            for instr_idx in (start..end).rev() {
                if instr_idx >= function.instructions.len() {
                    continue;
                }

                // 遍历当前置位比特（利用 trailing_zeros 仅访问置位比特）
                for (w, &word) in current_live.iter().enumerate() {
                    let mut bits = word;
                    let base = w << 6;
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        register_live_by_bit[base + tz].push(instr_idx);
                        bits &= bits - 1;
                    }
                }

                let instruction = &function.instructions[instr_idx];
                if let Instruction::Phi { dst, .. } = instruction {
                    if let Some(&dst_bit) = reg_to_bit.get(dst) {
                        bit_clear(&mut current_live, dst_bit);
                    }
                    continue;
                }

                if let Some(defs) = def_use.instruction_defs.get(&instr_idx) {
                    for &reg in defs {
                        if let Some(&bit) = reg_to_bit.get(&reg) {
                            bit_clear(&mut current_live, bit);
                        }
                    }
                }
                if let Some(uses) = def_use.instruction_uses.get(&instr_idx) {
                    for &reg in uses {
                        if let Some(&bit) = reg_to_bit.get(&reg) {
                            bit_set(&mut current_live, bit);
                        }
                    }
                }
            }
        }

        // 4. 转换输出为公共 LivenessAnalysis 结构
        let mut register_live_instructions: HashMap<Register, Vec<usize>> =
            HashMap::with_capacity(num_regs);
        for (bit, mut instrs) in register_live_by_bit.into_iter().enumerate() {
            if !instrs.is_empty() {
                instrs.sort_unstable();
                instrs.dedup();
                register_live_instructions.insert(bit_to_reg[bit], instrs);
            }
        }

        let decode_bits = |bits: &[u64]| -> HashSet<Register> {
            let mut set = HashSet::new();
            for (w, &word) in bits.iter().enumerate() {
                let mut rem = word;
                let base = w << 6;
                while rem != 0 {
                    let tz = rem.trailing_zeros() as usize;
                    set.insert(bit_to_reg[base + tz]);
                    rem &= rem - 1;
                }
            }
            set
        };

        let mut live_in = HashMap::with_capacity(num_blocks);
        let mut live_out = HashMap::with_capacity(num_blocks);
        for (b, node) in cfg.nodes.iter().enumerate() {
            live_in.insert(node.block_id, decode_bits(&live_in_bits[b]));
            live_out.insert(node.block_id, decode_bits(&live_out_bits[b]));
        }

        debug!("✅ 密集位图活跃度分析完成");
        Ok(LivenessAnalysis {
            live_in,
            live_out,
            live_at_instruction: HashMap::new(),
            register_live_instructions,
        })
    }
}

impl AnalysisPass for LivenessAnalysisPass {
    fn name(&self) -> &str {
        "liveness"
    }

    fn description(&self) -> &str {
        "活跃变量分析 - 计算每个程序点的活跃变量集合（支持 Phi 指令）"
    }

    fn analyze_function(
        &mut self,
        function: &LirFunction,
        analyses: &AnalysisManager,
    ) -> crate::Result<Box<dyn AnalysisResult>> {
        // 获取 CFG 分析结果
        let cfg = analyses
            .get_result::<ControlFlowGraph>("cfg")
            .ok_or_else(|| "需要先运行 CFG 分析".to_string())?;

        // 获取 DefUse 分析结果
        let def_use = analyses
            .get_result::<DefUseChains>("def-use")
            .ok_or_else(|| "需要先运行 DefUse 分析".to_string())?;

        // 执行活跃度分析
        let liveness = self.analyze_liveness(function, cfg, def_use)?;

        Ok(Box::new(liveness))
    }

    fn required_analyses(&self) -> Vec<&'static str> {
        vec!["cfg", "def-use"]
    }
}
