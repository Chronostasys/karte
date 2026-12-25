use super::analysis::{
    ControlFlowAnalysis, DefUseAnalysis, LivenessAnalysis, LivenessAnalysisPass,
};
use super::instruction_info;
use super::instruction_transformer::IndexInstructionTransformer;
use super::{AnalysisManager, AnalysisPass, FunctionPass, PassResult};
use crate::{Instruction, LirFunction, Operand, Register};
use karte_common::calling_convention::CallingConvention;
use karte_diagnostics::Span;
use log::{debug, info};
use std::collections::{HashMap, HashSet};

/// 死代码消除 Pass
///
/// 移除未使用的指令和寄存器定义
#[derive(Debug)]
pub struct DeadCodeElimination;

impl Default for DeadCodeElimination {
    fn default() -> Self {
        Self::new()
    }
}

impl DeadCodeElimination {
    pub fn new() -> Self {
        Self
    }

    /// 运行死代码消除（O(N) 工作队列传播，无 O(N^2) 重复全扫）
    fn eliminate_dead_code(&self, function: &mut LirFunction) -> bool {
        info!("🧹 开始死代码消除");

        let n = function.instructions.len();
        if n == 0 {
            return false;
        }

        let mut used_registers = HashSet::new();
        let mut worklist: Vec<Register> = Vec::new();
        let mut def_to_instrs: HashMap<Register, Vec<usize>> = HashMap::new();
        let mut instr_uses: Vec<Vec<Register>> = Vec::with_capacity(n);
        let mut instr_defs: Vec<Vec<Register>> = Vec::with_capacity(n);

        for (i, instruction) in function.instructions.iter().enumerate() {
            let defs = self.get_defined_registers(instruction);
            let uses = self.get_used_registers(instruction);

            if self.has_side_effects(instruction) {
                for &reg in &uses {
                    if used_registers.insert(reg) {
                        worklist.push(reg);
                    }
                }
            }

            for &def_reg in &defs {
                def_to_instrs.entry(def_reg).or_default().push(i);
            }

            instr_defs.push(defs);
            instr_uses.push(uses);
        }

        let mut visited_instr = vec![false; n];
        while let Some(reg) = worklist.pop() {
            if let Some(def_indices) = def_to_instrs.get(&reg) {
                for &idx in def_indices {
                    if visited_instr[idx] {
                        continue;
                    }
                    visited_instr[idx] = true;
                    for &u in &instr_uses[idx] {
                        if used_registers.insert(u) {
                            worklist.push(u);
                        }
                    }
                }
            }
        }

        let mut transformer = IndexInstructionTransformer::new();
        for (i, instruction) in function.instructions.iter().enumerate() {
            if !self.has_side_effects(instruction) {
                let defs = &instr_defs[i];
                if !defs.is_empty() && defs.iter().all(|r| !used_registers.contains(r)) {
                    transformer.remove(i);
                    debug!("🧹 移除死代码 [{}]: {:?}", i, instruction);
                }
            }
        }
        let (changed, _, _, _) = transformer.apply_to_function(function);
        changed
    }

    /// 检查指令是否有副作用（委托至权威的 `instruction_info`）
    pub(crate) fn instruction_has_side_effects(instruction: &Instruction) -> bool {
        instruction_info::has_side_effects(instruction)
    }

    fn has_side_effects(&self, instruction: &Instruction) -> bool {
        Self::instruction_has_side_effects(instruction)
    }

    /// 获取指令使用的寄存器（委托至权威的 `instruction_info`）
    fn get_used_registers(&self, instruction: &Instruction) -> Vec<Register> {
        let mut used = instruction_info::used_registers(instruction);
        // JumpRegister 在效果恢复路径上隐式依赖调用约定中的返回值/临时物理寄存器
        if matches!(instruction, Instruction::JumpRegister { .. }) {
            for p in 0..=4 {
                used.push(Register::Physical(p));
            }
        }
        used
    }

    /// 获取指令定义的所有寄存器（委托至权威的 `instruction_info`）
    pub(crate) fn instruction_defined_registers(instruction: &Instruction) -> Vec<Register> {
        instruction_info::defined_registers(instruction)
    }

    fn get_defined_registers(&self, instruction: &Instruction) -> Vec<Register> {
        Self::instruction_defined_registers(instruction)
    }
}

/// SSA 阶段死代码消除 Pass（基于 CFG 迭代后向活跃分析）
///
/// 在 `PhiEliminationPass` / 寄存器分配之前运行（虚拟寄存器阶段）：
/// - 基于 CFG 做后向迭代活跃度分析，天然支持多基本块、循环回边与 Phi 节点
/// - 保留所有有副作用的指令（包括 `Div`/`Mod`、内存写入、调用、控制流、效果指令等）
/// - 保守保留所有写入物理寄存器的指令（如 ABI/effect 设定）
/// - 消除结果在所有后继路径上均不活跃的纯虚拟寄存器指令及死 Phi 节点
#[derive(Debug)]
pub struct SsaDeadCodeElimination;

impl Default for SsaDeadCodeElimination {
    fn default() -> Self {
        Self::new()
    }
}

impl SsaDeadCodeElimination {
    pub fn new() -> Self {
        Self
    }

    fn eliminate_dead_code(&self, function: &mut LirFunction) -> bool {
        if function.instructions.is_empty() {
            return false;
        }

        // 1. 划分基本块并建立 CFG 边
        let n = function.instructions.len();
        let mut is_leader = vec![false; n];
        is_leader[0] = true;
        for (i, instr) in function.instructions.iter().enumerate() {
            match instr {
                Instruction::Label { .. } => is_leader[i] = true,
                Instruction::Jump { .. }
                | Instruction::JumpEqual { .. }
                | Instruction::JumpNotEqual { .. }
                | Instruction::JumpLess { .. }
                | Instruction::JumpLessEqual { .. }
                | Instruction::JumpGreater { .. }
                | Instruction::JumpGreaterEqual { .. }
                | Instruction::FloatBranch { .. }
                | Instruction::Return { .. }
                | Instruction::Panic { .. } => {
                    if i + 1 < n {
                        is_leader[i + 1] = true;
                    }
                }
                _ => {}
            }
        }

        let starts: Vec<usize> = (0..n).filter(|&i| is_leader[i]).collect();
        let num_blocks = starts.len();
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(num_blocks);
        let mut block_labels: Vec<Option<crate::LabelId>> = vec![None; num_blocks];
        let mut label_to_block: HashMap<crate::LabelId, usize> = HashMap::new();

        for (b, &start) in starts.iter().enumerate() {
            let end = if b + 1 < num_blocks { starts[b + 1] } else { n };
            ranges.push((start, end));
            if let Instruction::Label { id, .. } = &function.instructions[start] {
                block_labels[b] = Some(*id);
                label_to_block.insert(*id, b);
            }
        }

        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];
        for b in 0..num_blocks {
            let (start, end) = ranges[b];
            if start >= end {
                continue;
            }
            match &function.instructions[end - 1] {
                Instruction::Jump { target, .. } => {
                    if let Some(&tb) = label_to_block.get(target) {
                        succs[b].push(tb);
                    }
                }
                Instruction::JumpEqual { target, .. }
                | Instruction::JumpNotEqual { target, .. }
                | Instruction::JumpLess { target, .. }
                | Instruction::JumpLessEqual { target, .. }
                | Instruction::JumpGreater { target, .. }
                | Instruction::JumpGreaterEqual { target, .. }
                | Instruction::FloatBranch { target, .. } => {
                    if let Some(&tb) = label_to_block.get(target) {
                        succs[b].push(tb);
                    }
                    if b + 1 < num_blocks {
                        succs[b].push(b + 1);
                    }
                }
                Instruction::Return { .. } | Instruction::Panic { .. } => {}
                _ => {
                    if b + 1 < num_blocks {
                        succs[b].push(b + 1);
                    }
                }
            }
            succs[b].sort_unstable();
            succs[b].dedup();
            for &s in &succs[b] {
                preds[s].push(b);
            }
        }

        // 2. 紧凑密集位图（Vec<u64>）后向迭代不动点：避免大函数循环内 HashSet 克隆
        let dce_helper = DeadCodeElimination::new();

        let mut reg_to_bit: HashMap<Register, usize> = HashMap::new();
        let mut intern = |r: Register| -> usize {
            let next = reg_to_bit.len();
            *reg_to_bit.entry(r).or_insert(next)
        };

        let mut instr_side_effect = vec![false; n];
        let mut instr_defs: Vec<Vec<(usize, bool)>> = Vec::with_capacity(n);
        let mut instr_uses: Vec<Vec<usize>> = Vec::with_capacity(n);
        let mut phi_incoming_bits: HashMap<usize, Vec<(Vec<usize>, Vec<usize>)>> = HashMap::new();

        for (idx, instr) in function.instructions.iter().enumerate() {
            if let Instruction::Phi { dst, incoming, .. } = instr {
                let d_bit = intern(*dst);
                instr_defs.push(vec![(d_bit, dst.is_physical())]);
                instr_uses.push(Vec::new());
                let mut edges = Vec::with_capacity(incoming.len());
                for (pred_label, op) in incoming {
                    let op_bits: Vec<usize> = instruction_info::operand_registers(op)
                        .into_iter()
                        .map(&mut intern)
                        .collect();
                    let targets = if let Some(&pb) = label_to_block.get(pred_label) {
                        vec![pb]
                    } else {
                        Vec::new()
                    };
                    edges.push((targets, op_bits));
                }
                phi_incoming_bits.insert(idx, edges);
                continue;
            }
            instr_side_effect[idx] = DeadCodeElimination::instruction_has_side_effects(instr);
            let defs: Vec<(usize, bool)> = DeadCodeElimination::instruction_defined_registers(instr)
                .into_iter()
                .map(|r| (intern(r), r.is_physical()))
                .collect();
            let uses: Vec<usize> = dce_helper
                .get_used_registers(instr)
                .into_iter()
                .map(&mut intern)
                .collect();
            instr_defs.push(defs);
            instr_uses.push(uses);
        }

        let words = reg_to_bit.len().div_ceil(64);
        let mut live_in: Vec<Vec<u64>> = vec![vec![0u64; words]; num_blocks];
        let mut live_out: Vec<Vec<u64>> = vec![vec![0u64; words]; num_blocks];
        let mut phi_pred_live: Vec<Vec<u64>> = vec![vec![0u64; words]; num_blocks];
        let mut next_phi_pred_live: Vec<Vec<u64>> = vec![vec![0u64; words]; num_blocks];
        let mut live_buf = vec![0u64; words];
        let mut out_buf = vec![0u64; words];

        #[inline]
        fn bset(bits: &mut [u64], idx: usize) {
            bits[idx >> 6] |= 1u64 << (idx & 63);
        }
        #[inline]
        fn bclear(bits: &mut [u64], idx: usize) {
            bits[idx >> 6] &= !(1u64 << (idx & 63));
        }
        #[inline]
        fn bget(bits: &[u64], idx: usize) -> bool {
            (bits[idx >> 6] & (1u64 << (idx & 63))) != 0
        }

        let mut changed = true;
        while changed {
            changed = false;
            for v in &mut next_phi_pred_live {
                v.fill(0);
            }

            for b in (0..num_blocks).rev() {
                for w in 0..words {
                    let mut ow = phi_pred_live[b][w];
                    for &s in &succs[b] {
                        ow |= live_in[s][w];
                    }
                    out_buf[w] = ow;
                    live_buf[w] = ow;
                }

                let (start, end) = ranges[b];
                for idx in (start..end).rev() {
                    if let Some(edges) = phi_incoming_bits.get(&idx) {
                        let (d_bit, is_phys) = instr_defs[idx][0];
                        let is_live = is_phys || bget(&live_buf, d_bit);
                        bclear(&mut live_buf, d_bit);
                        if is_live {
                            for (targets, op_bits) in edges {
                                if !targets.is_empty() {
                                    for &pb in targets {
                                        for &ob in op_bits {
                                            bset(&mut next_phi_pred_live[pb], ob);
                                        }
                                    }
                                } else {
                                    for &pb in &preds[b] {
                                        for &ob in op_bits {
                                            bset(&mut next_phi_pred_live[pb], ob);
                                        }
                                    }
                                }
                            }
                        }
                        continue;
                    }

                    let defs = &instr_defs[idx];
                    let is_live = instr_side_effect[idx]
                        || defs.is_empty()
                        || defs.iter().any(|&(d, is_phys)| is_phys || bget(&live_buf, d));

                    if is_live {
                        for &(d, _) in defs {
                            bclear(&mut live_buf, d);
                        }
                        for &u in &instr_uses[idx] {
                            bset(&mut live_buf, u);
                        }
                    }
                }

                if out_buf != live_out[b] {
                    live_out[b].copy_from_slice(&out_buf);
                    changed = true;
                }
                if live_buf != live_in[b] {
                    live_in[b].copy_from_slice(&live_buf);
                    changed = true;
                }
            }

            if next_phi_pred_live != phi_pred_live {
                for b in 0..num_blocks {
                    phi_pred_live[b].copy_from_slice(&next_phi_pred_live[b]);
                }
                changed = true;
            }
        }

        // 3. 单趟收集所有死指令并删除
        let mut transformer = IndexInstructionTransformer::new();
        for b in 0..num_blocks {
            live_buf.copy_from_slice(&live_out[b]);
            let (start, end) = ranges[b];
            for idx in (start..end).rev() {
                if phi_incoming_bits.contains_key(&idx) {
                    let (d_bit, is_phys) = instr_defs[idx][0];
                    let is_live = is_phys || bget(&live_buf, d_bit);
                    bclear(&mut live_buf, d_bit);
                    if !is_live {
                        transformer.remove(idx);
                    }
                    continue;
                }

                let defs = &instr_defs[idx];
                let is_live = instr_side_effect[idx]
                    || defs.is_empty()
                    || defs.iter().any(|&(d, is_phys)| is_phys || bget(&live_buf, d));

                if is_live {
                    for &(d, _) in defs {
                        bclear(&mut live_buf, d);
                    }
                    for &u in &instr_uses[idx] {
                        bset(&mut live_buf, u);
                    }
                } else {
                    transformer.remove(idx);
                }
            }
        }

        let (applied, _, _, _) = transformer.apply_to_function(function);
        applied
    }
}

impl FunctionPass for SsaDeadCodeElimination {
    fn name(&self) -> &str {
        "ssa-dce"
    }

    fn description(&self) -> &str {
        "SSA 阶段死代码消除 - 基于 CFG 后向活跃分析移除未使用的纯虚拟寄存器指令与死 Phi"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        _analyses: &mut AnalysisManager,
    ) -> PassResult {
        if self.eliminate_dead_code(function) {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["cfg", "def-use", "liveness"]
    }
}

impl FunctionPass for DeadCodeElimination {
    fn name(&self) -> &str {
        "dce"
    }

    fn description(&self) -> &str {
        "死代码消除 - 移除未使用的指令和寄存器定义"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        _analyses: &mut AnalysisManager,
    ) -> PassResult {
        if self.eliminate_dead_code(function) {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }
    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["cfg", "def-use"]
    }
}

/// 常量折叠 Pass
///
/// 计算编译时可确定的常量表达式
#[derive(Debug)]
pub struct ConstantFolding;

impl Default for ConstantFolding {
    fn default() -> Self {
        Self::new()
    }
}

impl ConstantFolding {
    pub fn new() -> Self {
        Self
    }

    /// 运行常量折叠（严格基本块局部、溢出安全、全定义失效）
    fn fold_constants(&self, function: &mut LirFunction) -> bool {
        let mut changed = false;
        let mut constant_values: HashMap<Register, i64> = HashMap::new();

        for instruction in function.instructions.iter_mut() {
            // 控制流边界（Label/Jump/Return/Effect/Fiber 切换）清空所有常量映射，
            // 防止跨基本块/循环回边错误传播过期的常量值。
            if instruction_info::is_control_flow_boundary(instruction) {
                constant_values.clear();
                continue;
            }
            // 调用/运行时指令可能破坏调用者保存物理寄存器，并覆盖其定义寄存器。
            if instruction_info::clobbers_caller_saved_registers(instruction) {
                constant_values.retain(|r, _| !r.is_physical());
            }

            match instruction {
                Instruction::Move { dst, src, .. } => {
                    let dst_reg = *dst;
                    match src {
                        Operand::Immediate { value } => {
                            constant_values.insert(dst_reg, *value);
                        }
                        Operand::Register { id } => {
                            if let Some(&v) = constant_values.get(id) {
                                constant_values.insert(dst_reg, v);
                            } else {
                                constant_values.remove(&dst_reg);
                            }
                        }
                        _ => {
                            constant_values.remove(&dst_reg);
                        }
                    }
                }
                Instruction::Add {
                    dst,
                    src1,
                    src2,
                    span,
                } => {
                    let dst_reg = *dst;
                    let span_copy = *span;
                    if let (Some(&val1), Some(&val2)) = (
                        self.get_constant_value(src1, &constant_values),
                        self.get_constant_value(src2, &constant_values),
                    ) {
                        if let Some(result) = val1.checked_add(val2) {
                            *instruction = Instruction::Move {
                                dst: dst_reg,
                                src: Operand::Immediate { value: result },
                                span: span_copy,
                            };
                            constant_values.insert(dst_reg, result);
                            changed = true;
                        } else {
                            constant_values.remove(&dst_reg);
                        }
                    } else {
                        constant_values.remove(&dst_reg);
                    }
                }
                Instruction::Sub {
                    dst,
                    src1,
                    src2,
                    span,
                } => {
                    let dst_reg = *dst;
                    let span_copy = *span;
                    if let (Some(&val1), Some(&val2)) = (
                        self.get_constant_value(src1, &constant_values),
                        self.get_constant_value(src2, &constant_values),
                    ) {
                        if let Some(result) = val1.checked_sub(val2) {
                            *instruction = Instruction::Move {
                                dst: dst_reg,
                                src: Operand::Immediate { value: result },
                                span: span_copy,
                            };
                            constant_values.insert(dst_reg, result);
                            changed = true;
                        } else {
                            constant_values.remove(&dst_reg);
                        }
                    } else {
                        constant_values.remove(&dst_reg);
                    }
                }
                Instruction::Mul {
                    dst,
                    src1,
                    src2,
                    span,
                } => {
                    let dst_reg = *dst;
                    let span_copy = *span;
                    if let (Some(&val1), Some(&val2)) = (
                        self.get_constant_value(src1, &constant_values),
                        self.get_constant_value(src2, &constant_values),
                    ) {
                        if let Some(result) = val1.checked_mul(val2) {
                            *instruction = Instruction::Move {
                                dst: dst_reg,
                                src: Operand::Immediate { value: result },
                                span: span_copy,
                            };
                            constant_values.insert(dst_reg, result);
                            changed = true;
                        } else {
                            constant_values.remove(&dst_reg);
                        }
                    } else {
                        constant_values.remove(&dst_reg);
                    }
                }
                Instruction::Div {
                    dst,
                    src1,
                    src2,
                    span,
                } => {
                    let dst_reg = *dst;
                    let span_copy = *span;
                    if let (Some(&val1), Some(&val2)) = (
                        self.get_constant_value(src1, &constant_values),
                        self.get_constant_value(src2, &constant_values),
                    ) {
                        if let Some(result) = val1.checked_div(val2) {
                            *instruction = Instruction::Move {
                                dst: dst_reg,
                                src: Operand::Immediate { value: result },
                                span: span_copy,
                            };
                            constant_values.insert(dst_reg, result);
                            changed = true;
                        } else {
                            constant_values.remove(&dst_reg);
                        }
                    } else {
                        constant_values.remove(&dst_reg);
                    }
                }
                Instruction::Mod {
                    dst,
                    src1,
                    src2,
                    span,
                } => {
                    let dst_reg = *dst;
                    let span_copy = *span;
                    if let (Some(&val1), Some(&val2)) = (
                        self.get_constant_value(src1, &constant_values),
                        self.get_constant_value(src2, &constant_values),
                    ) {
                        if let Some(result) = val1.checked_rem(val2) {
                            *instruction = Instruction::Move {
                                dst: dst_reg,
                                src: Operand::Immediate { value: result },
                                span: span_copy,
                            };
                            constant_values.insert(dst_reg, result);
                            changed = true;
                        } else {
                            constant_values.remove(&dst_reg);
                        }
                    } else {
                        constant_values.remove(&dst_reg);
                    }
                }
                Instruction::BitAnd {
                    dst,
                    src1,
                    src2,
                    span,
                } => {
                    let dst_reg = *dst;
                    let span_copy = *span;
                    let v1 = self.get_constant_value(src1, &constant_values);
                    let v2 = self.get_constant_value(src2, &constant_values);
                    if let (Some(&val1), Some(&val2)) = (v1, v2) {
                        let result = val1 & val2;
                        *instruction = Instruction::Move {
                            dst: dst_reg,
                            src: Operand::Immediate { value: result },
                            span: span_copy,
                        };
                        constant_values.insert(dst_reg, result);
                        changed = true;
                    } else {
                        constant_values.remove(&dst_reg);
                    }
                }
                Instruction::BitOr {
                    dst,
                    src1,
                    src2,
                    span,
                }
                | Instruction::BitXor {
                    dst,
                    src1,
                    src2,
                    span,
                }
                | Instruction::ShiftLeft {
                    dst,
                    src1,
                    src2,
                    span,
                }
                | Instruction::ShiftRight {
                    dst,
                    src1,
                    src2,
                    span,
                } => {
                    let dst_reg = *dst;
                    let span_copy = *span;
                    if let (Some(&val1), Some(&val2)) = (
                        self.get_constant_value(src1, &constant_values),
                        self.get_constant_value(src2, &constant_values),
                    ) {
                        let result = match instruction {
                            Instruction::BitOr { .. } => val1 | val2,
                            Instruction::BitXor { .. } => val1 ^ val2,
                            Instruction::ShiftLeft { .. } => {
                                val1.wrapping_shl((val2 & 63) as u32)
                            }
                            Instruction::ShiftRight { .. } => {
                                ((val1 as u64).wrapping_shr((val2 & 63) as u32)) as i64
                            }
                            _ => unreachable!(),
                        };
                        *instruction = Instruction::Move {
                            dst: dst_reg,
                            src: Operand::Immediate { value: result },
                            span: span_copy,
                        };
                        constant_values.insert(dst_reg, result);
                        changed = true;
                    } else {
                        constant_values.remove(&dst_reg);
                    }
                }
                Instruction::BitNot { dst, src, span } => {
                    let dst_reg = *dst;
                    let span_copy = *span;
                    if let Some(&val) = self.get_constant_value(src, &constant_values) {
                        let result = !val;
                        *instruction = Instruction::Move {
                            dst: dst_reg,
                            src: Operand::Immediate { value: result },
                            span: span_copy,
                        };
                        constant_values.insert(dst_reg, result);
                        changed = true;
                    } else {
                        constant_values.remove(&dst_reg);
                    }
                }
                _ => {
                    // 所有其他指令定义的全部寄存器均需从常量表失效
                    for def_reg in instruction_info::defined_registers(instruction) {
                        constant_values.remove(&def_reg);
                    }
                }
            }
        }

        changed
    }

    /// 获取操作数的常量值
    fn get_constant_value<'a>(
        &self,
        operand: &'a Operand,
        constants: &'a HashMap<Register, i64>,
    ) -> Option<&'a i64> {
        match operand {
            Operand::Immediate { value } => Some(value),
            Operand::Register { id } => constants.get(id),
            _ => None,
        }
    }
}

impl FunctionPass for ConstantFolding {
    fn name(&self) -> &str {
        "const-fold"
    }

    fn description(&self) -> &str {
        "常量折叠 - 计算编译时可确定的常量表达式"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        _analyses: &mut AnalysisManager,
    ) -> PassResult {
        if self.fold_constants(function) {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }
    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["cfg", "def-use"]
    }
}

/// 窥孔优化 Pass
///
/// 安全、局部的指令级简化：
/// - 折叠 push/pop 模式：`sub sp,sp,#8; store [sp], Rx; load Ry, [sp]; add sp,sp,#8` -> `mov Ry, Rx`
/// - 去重相邻重复 `mov`
/// - `add dst, src, #0` => `mov dst, src`
/// - 移除 `mov dst, dst`
#[derive(Debug)]
pub struct PeepholeOptimizer(CallingConvention);

impl Default for PeepholeOptimizer {
    fn default() -> Self {
        Self::new()
    }
}

impl PeepholeOptimizer {
    pub fn new() -> Self {
        Self(CallingConvention::default())
    }

    fn optimize_function(&self, function: &mut LirFunction) -> bool {
        let mut changed = false;
        let mut transformer = IndexInstructionTransformer::new();

        let sp = Register::Physical(self.0.stack_pointer); // 约定的 SP
        let fp = Register::Physical(self.0.frame_pointer); // 约定的 FP

        // 预先基于紧凑位图 CFG 计算一次精确活跃度，用于安全折叠 `add tmp, base, imm; load/store [tmp+off]`
        let liveness: Option<LivenessAnalysis> = {
            let empty_am = AnalysisManager::new();
            let cfg_res = ControlFlowAnalysis::new().analyze_function(function, &empty_am);
            let du_res = DefUseAnalysis::new().analyze_function(function, &empty_am);
            if let (Ok(cfg_box), Ok(du_box)) = (cfg_res, du_res) {
                let mut local_am = AnalysisManager::new();
                local_am.store_calling_convention(self.0.clone());
                local_am.store_result("cfg".to_string(), cfg_box);
                local_am.store_result("def-use".to_string(), du_box);
                LivenessAnalysisPass::new()
                    .analyze_function(function, &local_am)
                    .ok()
                    .and_then(|b| {
                        b.as_any().downcast_ref::<LivenessAnalysis>().map(|l| {
                            LivenessAnalysis {
                                live_in: l.live_in.clone(),
                                live_out: l.live_out.clone(),
                                live_at_instruction: HashMap::new(),
                                register_live_instructions: l.register_live_instructions.clone(),
                            }
                        })
                    })
            } else {
                None
            }
        };

        // 判断寄存器 `reg` 在指令索引 `pos` 执行后是否仍活跃（无活跃度结果时保守视为活跃）
        let is_live_after = |reg: Register, pos: usize| -> bool {
            match &liveness {
                Some(l) => l
                    .register_live_instructions
                    .get(&reg)
                    .map_or(false, |v| v.binary_search(&pos).is_ok()),
                None => true,
            }
        };

        // 小工具：判断操作数是否为指定寄存器
        let is_reg = |op: &Operand, reg: Register| -> bool {
            match op {
                Operand::Register { id } => *id == reg,
                _ => false,
            }
        };

        let len = function.instructions.len();
        let mut i = 0usize;
        while i < len {
            // 规则10：融合比较与分支
            // 10a) FloatCompareSet(b, cond, s1, s2, is_f32); Compare(b, 0); JumpNotEqual/JumpEqual(target)
            //      当 b 在跳转后不再活跃 -> 单条 FloatBranch(cond, negate = is_je, s1, s2, target, is_f32)
            //      （100% 精确保留 IEEE-754 NaN 语义：negate=true 对应 JumpEqual，NaN 对 Eq/Lt/Le/Gt/Ge 跳转、对 Ne 不跳转）
            // 10b) CompareSet(b, cond, s1, s2); Compare(b, 0); JumpNotEqual/JumpEqual(target)
            //      当 b 在跳转后不再活跃 -> Compare(s1, s2); Jump<cond 或 取反后的 cond>(target)
            if i + 2 < function.instructions.len() {
                let cmp_against_zero = |cmp_instr: &Instruction, reg: Register| -> bool {
                    matches!(
                        cmp_instr,
                        Instruction::Compare {
                            src1: Operand::Register { id },
                            src2: Operand::Immediate { value: 0 },
                            ..
                        } if *id == reg
                    ) || matches!(
                        cmp_instr,
                        Instruction::Compare {
                            src1: Operand::Immediate { value: 0 },
                            src2: Operand::Register { id },
                            ..
                        } if *id == reg
                    )
                };

                let next_is_cond_jump = function
                    .instructions
                    .get(i + 3)
                    .map_or(false, instruction_info::is_conditional_jump);

                if !next_is_cond_jump {
                    if let (
                        Instruction::FloatCompareSet {
                            dst: b,
                            condition,
                            src1,
                            src2,
                            is_f32,
                            span,
                        },
                        cmp_instr,
                        jmp_instr,
                    ) = (
                        &function.instructions[i],
                        &function.instructions[i + 1],
                        &function.instructions[i + 2],
                    ) {
                        if cmp_against_zero(cmp_instr, *b) && !is_live_after(*b, i + 2) {
                            let branch_info = match jmp_instr {
                                Instruction::JumpNotEqual { target, .. } => Some((*target, false)),
                                Instruction::JumpEqual { target, .. } => Some((*target, true)),
                                _ => None,
                            };
                            if let Some((target, negate)) = branch_info {
                                transformer.replace(
                                    i,
                                    Instruction::FloatBranch {
                                        condition: condition.clone(),
                                        negate,
                                        src1: src1.clone(),
                                        src2: src2.clone(),
                                        target,
                                        is_f32: *is_f32,
                                        span: *span,
                                    },
                                );
                                transformer.remove(i + 1);
                                transformer.remove(i + 2);
                                changed = true;
                                i += 3;
                                continue;
                            }
                        }
                    }

                    if let (
                        Instruction::CompareSet {
                            dst: b,
                            condition,
                            src1,
                            src2,
                            span,
                        },
                        cmp_instr,
                        jmp_instr,
                    ) = (
                        &function.instructions[i],
                        &function.instructions[i + 1],
                        &function.instructions[i + 2],
                    ) {
                        if cmp_against_zero(cmp_instr, *b) && !is_live_after(*b, i + 2) {
                            let branch_info = match jmp_instr {
                                Instruction::JumpNotEqual { target, span: jspan } => {
                                    Some((*target, false, *jspan))
                                }
                                Instruction::JumpEqual { target, span: jspan } => {
                                    Some((*target, true, *jspan))
                                }
                                _ => None,
                            };
                            if let Some((target, invert, jspan)) = branch_info {
                                use crate::ComparisonCondition;
                                // 确保 Compare.src1 为寄存器（满足 x86_64/AArch64 Compare 约束）
                                let normalized: Option<(Operand, Operand, ComparisonCondition)> =
                                    match (src1, src2) {
                                        (Operand::Register { .. }, _) => {
                                            Some((src1.clone(), src2.clone(), condition.clone()))
                                        }
                                        (Operand::Immediate { .. }, Operand::Register { .. }) => {
                                            let swapped_cond = match condition {
                                                ComparisonCondition::Equal => {
                                                    ComparisonCondition::Equal
                                                }
                                                ComparisonCondition::NotEqual => {
                                                    ComparisonCondition::NotEqual
                                                }
                                                ComparisonCondition::LessThan => {
                                                    ComparisonCondition::GreaterThan
                                                }
                                                ComparisonCondition::LessEqual => {
                                                    ComparisonCondition::GreaterEqual
                                                }
                                                ComparisonCondition::GreaterThan => {
                                                    ComparisonCondition::LessThan
                                                }
                                                ComparisonCondition::GreaterEqual => {
                                                    ComparisonCondition::LessEqual
                                                }
                                            };
                                            Some((src2.clone(), src1.clone(), swapped_cond))
                                        }
                                        _ => None,
                                    };

                                if let Some((cmp_s1, cmp_s2, base_cond)) = normalized {
                                    let eff_cond = if invert {
                                        match base_cond {
                                            ComparisonCondition::Equal => {
                                                ComparisonCondition::NotEqual
                                            }
                                            ComparisonCondition::NotEqual => {
                                                ComparisonCondition::Equal
                                            }
                                            ComparisonCondition::LessThan => {
                                                ComparisonCondition::GreaterEqual
                                            }
                                            ComparisonCondition::LessEqual => {
                                                ComparisonCondition::GreaterThan
                                            }
                                            ComparisonCondition::GreaterThan => {
                                                ComparisonCondition::LessEqual
                                            }
                                            ComparisonCondition::GreaterEqual => {
                                                ComparisonCondition::LessThan
                                            }
                                        }
                                    } else {
                                        base_cond
                                    };

                                    let fused_jump = match eff_cond {
                                        ComparisonCondition::Equal => Instruction::JumpEqual {
                                            target,
                                            span: jspan,
                                        },
                                        ComparisonCondition::NotEqual => {
                                            Instruction::JumpNotEqual {
                                                target,
                                                span: jspan,
                                            }
                                        }
                                        ComparisonCondition::LessThan => Instruction::JumpLess {
                                            target,
                                            span: jspan,
                                        },
                                        ComparisonCondition::LessEqual => {
                                            Instruction::JumpLessEqual {
                                                target,
                                                span: jspan,
                                            }
                                        }
                                        ComparisonCondition::GreaterThan => Instruction::JumpGreater {
                                            target,
                                            span: jspan,
                                        },
                                        ComparisonCondition::GreaterEqual => {
                                            Instruction::JumpGreaterEqual {
                                                target,
                                                span: jspan,
                                            }
                                        }
                                    };

                                    transformer.replace(
                                        i,
                                        Instruction::Compare {
                                            src1: cmp_s1,
                                            src2: cmp_s2,
                                            span: *span,
                                        },
                                    );
                                    transformer.remove(i + 1);
                                    transformer.replace(i + 2, fused_jump);
                                    changed = true;
                                    i += 3;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }

            // 规则11：浮点 0.0 常量代数化简
            // 11a) Move tmp, #0; FloatAdd dst, tmp, x (或 x, tmp) -> Move dst, x（若 dst == x 则整对消除）
            // 11b) Move tmp, #0; FloatSub dst, tmp, x -> FloatNeg dst, x
            // 11c) Move tmp, #0; FloatSub dst, x, tmp -> Move dst, x（若 dst == x 则整对消除）
            if i + 1 < function.instructions.len() {
                if let Instruction::Move {
                    dst: tmp,
                    src: Operand::Immediate { value: 0 },
                    ..
                } = &function.instructions[i]
                {
                    let tmp_dead_or_overwritten = |dst: Register| -> bool {
                        dst == *tmp || !is_live_after(*tmp, i + 1)
                    };
                    let folded_fp: Option<Option<Instruction>> = match &function.instructions[i + 1]
                    {
                        Instruction::FloatAdd {
                            dst,
                            src1: Operand::Register { id: s1 },
                            src2,
                            span,
                            ..
                        } if *s1 == *tmp
                            && !instruction_info::operand_registers(src2).contains(tmp)
                            && tmp_dead_or_overwritten(*dst) =>
                        {
                            if matches!(src2, Operand::Register { id } if *id == *dst) {
                                Some(None)
                            } else {
                                Some(Some(Instruction::Move {
                                    dst: *dst,
                                    src: src2.clone(),
                                    span: *span,
                                }))
                            }
                        }
                        Instruction::FloatAdd {
                            dst,
                            src1,
                            src2: Operand::Register { id: s2 },
                            span,
                            ..
                        } if *s2 == *tmp
                            && !instruction_info::operand_registers(src1).contains(tmp)
                            && tmp_dead_or_overwritten(*dst) =>
                        {
                            if matches!(src1, Operand::Register { id } if *id == *dst) {
                                Some(None)
                            } else {
                                Some(Some(Instruction::Move {
                                    dst: *dst,
                                    src: src1.clone(),
                                    span: *span,
                                }))
                            }
                        }
                        Instruction::FloatSub {
                            dst,
                            src1: Operand::Register { id: s1 },
                            src2,
                            is_f32,
                            span,
                        } if *s1 == *tmp
                            && !instruction_info::operand_registers(src2).contains(tmp)
                            && tmp_dead_or_overwritten(*dst) =>
                        {
                            Some(Some(Instruction::FloatNeg {
                                dst: *dst,
                                src: src2.clone(),
                                is_f32: *is_f32,
                                span: *span,
                            }))
                        }
                        Instruction::FloatSub {
                            dst,
                            src1,
                            src2: Operand::Register { id: s2 },
                            span,
                            ..
                        } if *s2 == *tmp
                            && !instruction_info::operand_registers(src1).contains(tmp)
                            && tmp_dead_or_overwritten(*dst) =>
                        {
                            if matches!(src1, Operand::Register { id } if *id == *dst) {
                                Some(None)
                            } else {
                                Some(Some(Instruction::Move {
                                    dst: *dst,
                                    src: src1.clone(),
                                    span: *span,
                                }))
                            }
                        }
                        _ => None,
                    };

                    if let Some(replacement_opt) = folded_fp {
                        transformer.remove(i);
                        match replacement_opt {
                            Some(new_instr) => transformer.replace(i + 1, new_instr),
                            None => transformer.remove(i + 1),
                        }
                        changed = true;
                        i += 2;
                        continue;
                    }
                }
            }

            // 规则11d：单条直接带立即数 #0 的浮点加/减折叠
            match &function.instructions[i] {
                Instruction::FloatAdd {
                    dst,
                    src1: Operand::Immediate { value: 0 },
                    src2,
                    span,
                    ..
                } => {
                    if matches!(src2, Operand::Register { id } if *id == *dst) {
                        transformer.remove(i);
                    } else {
                        transformer.replace(
                            i,
                            Instruction::Move {
                                dst: *dst,
                                src: src2.clone(),
                                span: *span,
                            },
                        );
                    }
                    changed = true;
                    i += 1;
                    continue;
                }
                Instruction::FloatAdd {
                    dst,
                    src1,
                    src2: Operand::Immediate { value: 0 },
                    span,
                    ..
                }
                | Instruction::FloatSub {
                    dst,
                    src1,
                    src2: Operand::Immediate { value: 0 },
                    span,
                    ..
                } => {
                    if matches!(src1, Operand::Register { id } if *id == *dst) {
                        transformer.remove(i);
                    } else {
                        transformer.replace(
                            i,
                            Instruction::Move {
                                dst: *dst,
                                src: src1.clone(),
                                span: *span,
                            },
                        );
                    }
                    changed = true;
                    i += 1;
                    continue;
                }
                Instruction::FloatSub {
                    dst,
                    src1: Operand::Immediate { value: 0 },
                    src2,
                    is_f32,
                    span,
                } => {
                    transformer.replace(
                        i,
                        Instruction::FloatNeg {
                            dst: *dst,
                            src: src2.clone(),
                            is_f32: *is_f32,
                            span: *span,
                        },
                    );
                    changed = true;
                    i += 1;
                    continue;
                }
                _ => {}
            }

            // 规则1：push/pop 折叠
            if i + 3 < function.instructions.len() {
                if let (
                    Instruction::Sub {
                        dst: d1,
                        src1: s1,
                        src2: Operand::Immediate { value: off1 },
                        ..
                    },
                    Instruction::Store64 {
                        addr: a1,
                        offset: off_st,
                        src: Operand::Register { id: src_saved },
                        ..
                    },
                    Instruction::Load64 {
                        dst: dst_restored,
                        addr: a2,
                        offset: off_ld,
                        ..
                    },
                    Instruction::Add {
                        dst: d2,
                        src1: s2,
                        src2: Operand::Immediate { value: off2 },
                        ..
                    },
                ) = (
                    &function.instructions[i],
                    &function.instructions[i + 1],
                    &function.instructions[i + 2],
                    &function.instructions[i + 3],
                ) {
                    if *d1 == sp
                        && is_reg(s1, sp)
                        && *off1 == 8
                        && *a1 == sp
                        && *off_st == 0
                        && *a2 == sp
                        && *off_ld == 0
                        && *d2 == sp
                        && is_reg(s2, sp)
                        && *off2 == 8
                    {
                        // sub sp; store [sp], src_saved; load dst_restored, [sp]; add sp
                        // => mov dst_restored, src_saved
                        transformer.replace(
                            i,
                            Instruction::Move {
                                dst: *dst_restored,
                                src: Operand::Register { id: *src_saved },
                                span: Span::dummy(),
                            },
                        );
                        transformer.remove(i + 1);
                        transformer.remove(i + 2);
                        transformer.remove(i + 3);
                        changed = true;
                        i += 4;
                        continue;
                    }
                }
            }

            // 规则9：地址偏移折叠（`add/sub tmp, base, #off1; load/store [tmp + #off2]` -> `load/store [base + #(off1+off2)]`）
            // 以及 `mov tmp, base; load/store [tmp + #off]` -> `load/store [base + #off]`
            if i + 1 < function.instructions.len() {
                let addr_def: Option<(Register, Register, i64)> = match &function.instructions[i] {
                    Instruction::Add {
                        dst,
                        src1: Operand::Register { id: base },
                        src2: Operand::Immediate { value: off },
                        ..
                    } => Some((*dst, *base, *off)),
                    Instruction::Sub {
                        dst,
                        src1: Operand::Register { id: base },
                        src2: Operand::Immediate { value: off },
                        ..
                    } => off.checked_neg().map(|neg| (*dst, *base, neg)),
                    Instruction::Move {
                        dst,
                        src: Operand::Register { id: base },
                        ..
                    } => Some((*dst, *base, 0)),
                    _ => None,
                };

                if let Some((tmp, base, off1)) = addr_def {
                    if tmp != sp && tmp != fp {
                        let folded: Option<Instruction> = match &function.instructions[i + 1] {
                            Instruction::Load64 {
                                dst,
                                addr,
                                offset,
                                span,
                            } if *addr == tmp && (*dst == tmp || !is_live_after(tmp, i + 1)) => {
                                off1.checked_add(*offset)
                                    .filter(|c| (-256..=2040).contains(c))
                                    .map(|combined| Instruction::Load64 {
                                        dst: *dst,
                                        addr: base,
                                        offset: combined,
                                        span: *span,
                                    })
                            }
                            Instruction::Load32 {
                                dst,
                                addr,
                                offset,
                                span,
                            } if *addr == tmp && (*dst == tmp || !is_live_after(tmp, i + 1)) => {
                                off1.checked_add(*offset)
                                    .filter(|c| (-256..=2040).contains(c))
                                    .map(|combined| Instruction::Load32 {
                                        dst: *dst,
                                        addr: base,
                                        offset: combined,
                                        span: *span,
                                    })
                            }
                            Instruction::Load8 {
                                dst,
                                addr,
                                offset,
                                span,
                            } if *addr == tmp && (*dst == tmp || !is_live_after(tmp, i + 1)) => {
                                off1.checked_add(*offset)
                                    .filter(|c| (-256..=2040).contains(c))
                                    .map(|combined| Instruction::Load8 {
                                        dst: *dst,
                                        addr: base,
                                        offset: combined,
                                        span: *span,
                                    })
                            }
                            Instruction::Store64 {
                                addr,
                                offset,
                                src,
                                span,
                            } if *addr == tmp
                                && !instruction_info::operand_registers(src).contains(&tmp)
                                && !is_live_after(tmp, i + 1) =>
                            {
                                off1.checked_add(*offset)
                                    .filter(|c| (-256..=2040).contains(c))
                                    .map(|combined| Instruction::Store64 {
                                        addr: base,
                                        offset: combined,
                                        src: src.clone(),
                                        span: *span,
                                    })
                            }
                            Instruction::Store32 {
                                addr,
                                offset,
                                src,
                                span,
                            } if *addr == tmp
                                && !instruction_info::operand_registers(src).contains(&tmp)
                                && !is_live_after(tmp, i + 1) =>
                            {
                                off1.checked_add(*offset)
                                    .filter(|c| (-256..=2040).contains(c))
                                    .map(|combined| Instruction::Store32 {
                                        addr: base,
                                        offset: combined,
                                        src: src.clone(),
                                        span: *span,
                                    })
                            }
                            Instruction::Store8 {
                                addr,
                                offset,
                                src,
                                span,
                            } if *addr == tmp
                                && !instruction_info::operand_registers(src).contains(&tmp)
                                && !is_live_after(tmp, i + 1) =>
                            {
                                off1.checked_add(*offset)
                                    .filter(|c| (-256..=2040).contains(c))
                                    .map(|combined| Instruction::Store8 {
                                        addr: base,
                                        offset: combined,
                                        src: src.clone(),
                                        span: *span,
                                    })
                            }
                            _ => None,
                        };

                        if let Some(new_mem_instr) = folded {
                            transformer.remove(i);
                            transformer.replace(i + 1, new_mem_instr);
                            changed = true;
                            i += 2;
                            continue;
                        }
                    }
                }
            }

            // 规则2：add dst, src, #0 -> mov dst, src
            if let Instruction::Add {
                dst,
                src1,
                src2: Operand::Immediate { value: val },
                span,
            } = &function.instructions[i]
            {
                if *val == 0 {
                    if let Operand::Register { id: reg } = src1 {
                        transformer.replace(
                            i,
                            Instruction::Move {
                                dst: *dst,
                                src: Operand::Register { id: *reg },
                                span: *span,
                            },
                        );
                        changed = true;
                        i += 1;
                        continue;
                    }
                }
            }

            // 规则3：移除 mov dst, dst
            if let Instruction::Move { dst, src, .. } = &function.instructions[i] {
                if let Operand::Register { id } = src {
                    if *id == *dst {
                        transformer.remove(i);
                        changed = true;
                        i += 1;
                        continue;
                    }
                }
            }

            // 规则4：相邻重复 mov 去重（删除后一个）
            if i + 1 < function.instructions.len() {
                if let (
                    Instruction::Move {
                        dst: d1, src: s1, ..
                    },
                    Instruction::Move {
                        dst: d2, src: s2, ..
                    },
                ) = (&function.instructions[i], &function.instructions[i + 1])
                {
                    if d1 == d2 && s1 == s2 {
                        transformer.remove(i + 1);
                        changed = true;
                        i += 2;
                        continue;
                    }
                }
            }

            // 规则5：相邻同地址双重store，保留后者（覆盖前者）
            if i + 1 < function.instructions.len() {
                if let (
                    Instruction::Store64 {
                        addr: a1,
                        offset: o1,
                        ..
                    },
                    Instruction::Store64 {
                        addr: a2,
                        offset: o2,
                        ..
                    },
                ) = (&function.instructions[i], &function.instructions[i + 1])
                {
                    if a1 == a2 && o1 == o2 {
                        transformer.remove(i); // 删除前一个store
                        changed = true;
                        i += 1;
                        continue;
                    }
                }
            }

            // 规则6：相邻同地址双重load，第二个改为mov（若自赋值则直接删除第二个）
            // 注意：若 d1 == a1，第一条 load 覆写了基址寄存器（指针追踪），两条 load 读取的不是同一地址
            if i + 1 < function.instructions.len() {
                if let (
                    Instruction::Load64 {
                        dst: d1,
                        addr: a1,
                        offset: o1,
                        ..
                    },
                    Instruction::Load64 {
                        dst: d2,
                        addr: a2,
                        offset: o2,
                        span,
                    },
                ) = (&function.instructions[i], &function.instructions[i + 1])
                {
                    if a1 == a2 && o1 == o2 && *d1 != *a1 {
                        if *d1 == *d2 {
                            // load同一地址两次且写同一寄存器，删除第二个
                            transformer.remove(i + 1);
                        } else {
                            transformer.replace(
                                i + 1,
                                Instruction::Move {
                                    dst: *d2,
                                    src: Operand::Register { id: *d1 },
                                    span: *span,
                                },
                            );
                        }
                        changed = true;
                        i += 2;
                        continue;
                    }
                }
            }

            // 规则7：load到寄存器后，立即写回同一地址：移除store（值未变更；须保证 d1 != a1）
            if i + 1 < function.instructions.len() {
                if let (
                    Instruction::Load64 {
                        dst: d1,
                        addr: a1,
                        offset: o1,
                        ..
                    },
                    Instruction::Store64 {
                        addr: a2,
                        offset: o2,
                        src: Operand::Register { id: sreg },
                        ..
                    },
                ) = (&function.instructions[i], &function.instructions[i + 1])
                {
                    if a1 == a2 && o1 == o2 && *d1 == *sreg && *d1 != *a1 {
                        transformer.remove(i + 1);
                        changed = true;
                        i += 1;
                        continue;
                    }
                }
            }

            // 规则8：store后紧跟同地址load，用mov替换load（若自赋值则直接删除load）
            if i + 1 < function.instructions.len() {
                if let (
                    Instruction::Store64 {
                        addr: a1,
                        offset: o1,
                        src: Operand::Register { id: sreg },
                        ..
                    },
                    Instruction::Load64 {
                        dst: d2,
                        addr: a2,
                        offset: o2,
                        span,
                    },
                ) = (&function.instructions[i], &function.instructions[i + 1])
                {
                    if a1 == a2 && o1 == o2 {
                        if *d2 == *sreg {
                            transformer.remove(i + 1);
                        } else {
                            transformer.replace(
                                i + 1,
                                Instruction::Move {
                                    dst: *d2,
                                    src: Operand::Register { id: *sreg },
                                    span: *span,
                                },
                            );
                        }
                        changed = true;
                        i += 2;
                        continue;
                    }
                }
            }

            i += 1;
        }

        let (applied, ..) = transformer.apply_to_function(function);
        let dead_fp_removed = self.eliminate_dead_fp_slot_stores(function);
        changed || applied || dead_fp_removed
    }

    /// 消除函数内从未被任何 Load 读取且未地址逃逸的死 `[FP + offset]` 局部栈槽写入。
    ///
    /// 在 `StackFrameLayoutPass` + `MemoryOptimizationPass`（Store-Load 转发）之后，
    /// 大量 Stack-First 临时栈槽的所有读取已被转发为寄存器 `Move`，留下无人再读的死 `Store64 [FP - k]`。
    /// 本方法以 O(N) 单趟精确验证并安全清除这些死写。
    fn eliminate_dead_fp_slot_stores(&self, function: &mut LirFunction) -> bool {
        if function.stack_frame_size == 0 || function.instructions.is_empty() {
            return false;
        }
        let fp = Register::Physical(self.0.frame_pointer);

        // 1. 收集所有已登记栈槽的偏移区间 (base_off, end_off)
        let mut slot_ranges_by_base: HashMap<i64, i64> = HashMap::new();
        for (_, entry) in function.stack_slots.iter() {
            if let Some(off) = entry.fp_offset {
                let sz = entry.size.max(8) as i64;
                slot_ranges_by_base
                    .entry(off)
                    .and_modify(|e| *e = (*e).max(off + sz))
                    .or_insert(off + sz);
            }
        }

        // 2. 扫描所有指令：
        //    - 记录所有被读取的 [FP + off, off + width) 区间
        //    - 记录所有地址逃逸的 [FP + base_off, end_off) 区间
        //    - 若存在无法静态确定偏移的 FP 使用（例如 `mov r, fp` 或 `add r, fp, reg`），保守退出
        let mut read_ranges: Vec<(i64, i64)> = Vec::new();
        let mut escaped_ranges: Vec<(i64, i64)> = Vec::new();
        let mut candidate_stores: Vec<(usize, i64, i64)> = Vec::new();

        // 所有 spill_slot_offsets 可能在 InstructionLoweringPass 中被读取（例如栈传参 / Call arg_operands）
        for &spill_off in function.spill_slot_offsets.values() {
            read_ranges.push((spill_off, spill_off + 8));
        }

        for (i, instr) in function.instructions.iter().enumerate() {
            match instr {
                Instruction::Load64 { addr, offset, .. } if *addr == fp => {
                    read_ranges.push((*offset, *offset + 8));
                }
                Instruction::Load32 { addr, offset, .. } if *addr == fp => {
                    read_ranges.push((*offset, *offset + 4));
                }
                Instruction::Load8 { addr, offset, .. } if *addr == fp => {
                    read_ranges.push((*offset, *offset + 1));
                }
                Instruction::LoadPair { addr, offset, .. } if *addr == fp => {
                    read_ranges.push((*offset, *offset + 16));
                }
                Instruction::Store64 { addr, offset, src, .. } if *addr == fp => {
                    if instruction_info::operand_registers(src).contains(&fp) {
                        return false;
                    }
                    // 仅对负偏移（本函数局部栈帧内）做死写消除，绝不触碰正偏移（调用方栈传参区域）
                    if *offset < 0 {
                        candidate_stores.push((i, *offset, *offset + 8));
                    }
                }
                Instruction::Store32 { addr, offset, src, .. } if *addr == fp => {
                    if instruction_info::operand_registers(src).contains(&fp) {
                        return false;
                    }
                    if *offset < 0 {
                        candidate_stores.push((i, *offset, *offset + 4));
                    }
                }
                Instruction::Store8 { addr, offset, src, .. } if *addr == fp => {
                    if instruction_info::operand_registers(src).contains(&fp) {
                        return false;
                    }
                    if *offset < 0 {
                        candidate_stores.push((i, *offset, *offset + 1));
                    }
                }
                Instruction::StorePair { addr, src1, src2, .. } if *addr == fp => {
                    if *src1 == fp || *src2 == fp {
                        return false;
                    }
                }
                Instruction::Add {
                    dst,
                    src1: Operand::Register { id: s1 },
                    src2: Operand::Immediate { value: base_off },
                    ..
                } if *s1 == fp && *dst != fp => {
                    if let Some(&end) = slot_ranges_by_base.get(base_off) {
                        escaped_ranges.push((*base_off, end));
                    } else {
                        // 未知大小的逃逸栈偏移（例如未登记 stack_slots 的手工 IR）：保守退出
                        return false;
                    }
                }
                Instruction::Move { dst, .. } if *dst == fp => {
                    // 序言 `mov fp, sp` 正常定义 fp，不是逃逸
                }
                _ => {
                    // 若任何其它指令读取了 fp（例如 `mov r, fp`、`sub r, fp, reg`），保守放弃
                    if instruction_info::used_registers(instr).contains(&fp) {
                        return false;
                    }
                }
            }
        }

        if candidate_stores.is_empty() {
            return false;
        }

        let overlaps_any = |s: i64, e: i64, ranges: &[(i64, i64)]| -> bool {
            ranges.iter().any(|&(rs, re)| s < re && rs < e)
        };

        let mut transformer = IndexInstructionTransformer::new();
        for (idx, s, e) in candidate_stores {
            if !overlaps_any(s, e, &read_ranges) && !overlaps_any(s, e, &escaped_ranges) {
                transformer.remove(idx);
            }
        }

        let (applied, ..) = transformer.apply_to_function(function);
        applied
    }
}

impl FunctionPass for PeepholeOptimizer {
    fn name(&self) -> &str {
        "peephole"
    }

    fn description(&self) -> &str {
        "窥孔优化 - 局部指令级优化(消除冗余mov/load/store等)"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        analyses: &mut AnalysisManager,
    ) -> PassResult {
        self.0 = analyses.get_calling_convention();
        if self.optimize_function(function) {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["cfg", "def-use"]
    }
}
