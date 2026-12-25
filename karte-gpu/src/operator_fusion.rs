//! 算子融合 — 自动将连续的 element-wise kernel 合并为单个 kernel
//!
//! 修复要点：
//! 1. 同时支持直接 `Param(idx)` 和索引地址 `Add(offset, Param(idx))` / `Add(Param(idx), offset)` 内存访问
//! 2. 完整重映射 `second` 的所有寄存器 ID、Label ID 与 Param ID，彻底避免与 `first` 冲突
//! 3. 移除 `first` 末尾的 `Return`（并将中间提前 `Return` 改写为跳转到 `second` 入口标签），确保 `second` 可达且通过 `verify_gir_function`

use karte_gir::*;
use std::collections::{HashMap, HashSet};

/// 融合模式
#[derive(Debug, Clone, PartialEq)]
pub enum FusionPattern {
    /// 两个 element-wise kernel 串联
    ElementWiseChain,
    /// GEMM + 后续 element-wise (如 GEMM + Bias + GELU)
    GemmPostFusion,
    /// 不可融合
    NotFusable,
}

/// 算子融合器
pub struct OperatorFusion {
    /// 融合是否启用
    enabled: bool,
}

impl OperatorFusion {
    pub fn new() -> Self {
        Self { enabled: true }
    }

    pub fn disabled() -> Self {
        Self { enabled: false }
    }

    /// 分析 kernel 是否可融合
    pub fn analyze_kernel(kernel: &GirFunction) -> FusionPattern {
        let has_reduce = kernel
            .instructions
            .iter()
            .any(|i| matches!(i, GirInstruction::Reduce { .. }));

        let has_gemm = kernel
            .instructions
            .iter()
            .any(|i| matches!(i, GirInstruction::TileMatmul { .. } | GirInstruction::Mma { .. }));

        let has_sync = kernel
            .instructions
            .iter()
            .any(|i| matches!(i, GirInstruction::Barrier | GirInstruction::WarpShuffle { .. }));

        if has_reduce || has_sync {
            if has_gemm {
                return FusionPattern::GemmPostFusion;
            }
            return FusionPattern::NotFusable;
        }

        if has_gemm {
            return FusionPattern::GemmPostFusion;
        }

        FusionPattern::ElementWiseChain
    }

    /// 尝试融合程序中的连续 kernel，返回融合后的新程序
    pub fn fuse(&self, prog: &GirProgram) -> GirProgram {
        if !self.enabled || prog.kernels.len() <= 1 {
            return prog.clone();
        }

        let mut fused = GirProgram::new();
        let mut i = 0;

        while i < prog.kernels.len() {
            let current = &prog.kernels[i];

            if i + 1 < prog.kernels.len() {
                let next = &prog.kernels[i + 1];
                if let Some(fused_kernel) = self.try_fuse_pair(current, next) {
                    fused.add_kernel(fused_kernel);
                    i += 2;
                    continue;
                }
            }

            fused.add_kernel(current.clone());
            i += 1;
        }

        fused
    }

    /// 尝试融合两个 kernel
    fn try_fuse_pair(&self, first: &GirFunction, second: &GirFunction) -> Option<GirFunction> {
        let pat1 = Self::analyze_kernel(first);
        let pat2 = Self::analyze_kernel(second);

        if pat1 != FusionPattern::ElementWiseChain || pat2 != FusionPattern::ElementWiseChain {
            return None;
        }

        if first.block_dim != second.block_dim {
            return None;
        }

        // 追踪每个 kernel 中寄存器派生自哪个指针参数 (包括 Add(offset, Param(idx)) 与 Move)
        let first_addr_origins = Self::trace_addr_param_origins(first);
        let second_addr_origins = Self::trace_addr_param_origins(second);

        let first_outputs = Self::find_output_params(first, &first_addr_origins);
        let second_inputs = Self::find_input_params(second, &second_addr_origins);

        let mut shared_params: Vec<(usize, usize)> = Vec::new();
        for &out_idx in &first_outputs {
            for &in_idx in &second_inputs {
                if first.params[out_idx].name == second.params[in_idx].name {
                    shared_params.push((out_idx, in_idx));
                }
            }
        }

        if shared_params.is_empty() {
            return None;
        }

        let mut fused = GirFunction::new(format!("{}_{}_fused", first.name, second.name));

        // 合并参数列表：first 的所有参数 + second 中非共享参数
        let mut param_map_second: HashMap<usize, usize> = HashMap::new();
        for p in &first.params {
            fused.params.push(p.clone());
        }
        for (i, p) in second.params.iter().enumerate() {
            if let Some((first_idx, _)) = shared_params.iter().find(|(_, si)| *si == i) {
                param_map_second.insert(i, *first_idx);
            } else {
                let new_idx = fused.params.len();
                fused.params.push(p.clone());
                param_map_second.insert(i, new_idx);
            }
        }

        // 计算 first 的最大寄存器与标签 ID，为 second 生成无冲突偏移
        let first_max_reg = first
            .instructions
            .iter()
            .filter_map(|ins| ins.max_reg_id())
            .max()
            .map(|m| m + 1)
            .unwrap_or(0)
            .max(first.next_reg);
        let first_max_label = first
            .instructions
            .iter()
            .filter_map(|ins| ins.max_label_id())
            .max()
            .map(|m| m + 1)
            .unwrap_or(0)
            .max(first.next_label);

        let second_max_reg = second
            .instructions
            .iter()
            .filter_map(|ins| ins.max_reg_id())
            .max()
            .map(|m| m + 1)
            .unwrap_or(0)
            .max(second.next_reg);
        let second_max_label = second
            .instructions
            .iter()
            .filter_map(|ins| ins.max_label_id())
            .max()
            .map(|m| m + 1)
            .unwrap_or(0)
            .max(second.next_label);

        let reg_offset = first_max_reg;
        let label_offset = first_max_label;
        let mut next_reg = reg_offset + second_max_reg;
        let mut next_label = label_offset + second_max_label;

        // 为每个共享中间参数分配独立临时寄存器（不与 first/second 任何寄存器冲突）
        let mut intermediate_regs: HashMap<usize, usize> = HashMap::new(); // first_param_idx -> tmp_reg
        for &(out_idx, _) in &shared_params {
            let reg = next_reg;
            next_reg += 1;
            intermediate_regs.insert(out_idx, reg);
        }

        let shared_first_outs: HashSet<usize> = shared_params.iter().map(|(o, _)| *o).collect();
        let shared_second_ins: HashSet<usize> = shared_params.iter().map(|(_, s)| *s).collect();

        // 判断 first 是否有非末尾的提前 Return（若有则改写为跳到 second 入口标签）
        let first_len = first.instructions.len();
        let trailing_ret = first_len > 0 && matches!(first.instructions[first_len - 1], GirInstruction::Return);
        let first_end = if trailing_ret { first_len - 1 } else { first_len };
        let has_early_return = first.instructions[..first_end]
            .iter()
            .any(|ins| matches!(ins, GirInstruction::Return));
        let second_entry_label = if has_early_return {
            let l = next_label;
            next_label += 1;
            Some(l)
        } else {
            None
        };

        // 1. 复制 first 指令：
        //    - 移除末尾 Return（并将提前 Return 改写为 Jump(second_entry_label)）
        //    - 将写入共享中间参数的 GlobalStore（无论直接 Param 还是 Add(offset, Param)）改为 Move 到临时寄存器
        for (idx, instr) in first.instructions[..first_end].iter().enumerate() {
            match instr {
                GirInstruction::Return => {
                    if let Some(entry_lbl) = second_entry_label {
                        fused.instructions.push(GirInstruction::Jump { target: entry_lbl });
                    }
                }
                GirInstruction::GlobalStore { addr, src, .. } => {
                    if let Some(pidx) = Self::resolve_addr_param(addr, idx, &first_addr_origins) {
                        if shared_first_outs.contains(&pidx) {
                            if let Some(&tmp_reg) = intermediate_regs.get(&pidx) {
                                fused.instructions.push(GirInstruction::Move {
                                    dst: tmp_reg,
                                    src: src.clone(),
                                });
                                continue;
                            }
                        }
                    }
                    fused.instructions.push(instr.clone());
                }
                _ => fused.instructions.push(instr.clone()),
            }
        }

        if let Some(entry_lbl) = second_entry_label {
            fused.instructions.push(GirInstruction::Label { id: entry_lbl });
        }

        // 2. 复制 second 指令：
        //    - 重映射全部寄存器 (+ reg_offset)、标签 (+ label_offset)、参数 (param_map_second)
        //    - 将读取共享中间参数的 GlobalLoad（无论直接 Param 还是 Add(offset, Param)）改为 Move 从临时寄存器
        for (idx, instr) in second.instructions.iter().enumerate() {
            if let GirInstruction::GlobalLoad { dst, addr, .. } = instr {
                if let Some(pidx) = Self::resolve_addr_param(addr, idx, &second_addr_origins) {
                    if shared_second_ins.contains(&pidx) {
                        if let Some(&first_param_idx) = param_map_second.get(&pidx) {
                            if let Some(&tmp_reg) = intermediate_regs.get(&first_param_idx) {
                                fused.instructions.push(GirInstruction::Move {
                                    dst: *dst + reg_offset,
                                    src: GirOperand::Reg(tmp_reg),
                                });
                                continue;
                            }
                        }
                    }
                }
            }

            let mut cloned = instr.clone();
            cloned.remap_regs_with(|r| r + reg_offset);
            cloned.remap_labels_with(|l| l + label_offset);
            cloned.remap_params_with(|p| *param_map_second.get(&p).unwrap_or(&p));
            fused.instructions.push(cloned);
        }

        fused.next_reg = next_reg;
        fused.next_label = next_label;
        fused.block_dim = first.block_dim;
        fused.grid_dim = first.grid_dim;
        fused.shared_mem_size = first.shared_mem_size.max(second.shared_mem_size);
        fused.sync_alloc_counters();

        Some(fused)
    }

    /// 逐指令追踪每个寄存器派生自哪个指针参数索引
    /// 返回 `origins[instr_idx]` 表示执行第 `instr_idx` 条指令前 `reg -> param_idx` 的映射
    fn trace_addr_param_origins(kernel: &GirFunction) -> Vec<HashMap<usize, usize>> {
        let mut snapshots = Vec::with_capacity(kernel.instructions.len());
        let mut cur: HashMap<usize, usize> = HashMap::new();

        for instr in &kernel.instructions {
            snapshots.push(cur.clone());
            match instr {
                GirInstruction::Label { .. }
                | GirInstruction::BranchIf { .. }
                | GirInstruction::Jump { .. } => {
                    // 控制流合并点不跨块误传（但保持保守）
                }
                GirInstruction::Move { dst, src } => match src {
                    GirOperand::Param(p) => {
                        cur.insert(*dst, *p);
                    }
                    GirOperand::Reg(r) => {
                        if let Some(&p) = cur.get(r) {
                            cur.insert(*dst, p);
                        } else {
                            cur.remove(dst);
                        }
                    }
                    _ => {
                        cur.remove(dst);
                    }
                },
                GirInstruction::Add { dst, src1, src2, .. }
                | GirInstruction::Sub { dst, src1, src2, .. } => {
                    let from_op = |op: &GirOperand, map: &HashMap<usize, usize>| -> Option<usize> {
                        match op {
                            GirOperand::Param(p) => Some(*p),
                            GirOperand::Reg(r) => map.get(r).copied(),
                            _ => None,
                        }
                    };
                    if let Some(p) = from_op(src1, &cur).or_else(|| from_op(src2, &cur)) {
                        cur.insert(*dst, p);
                    } else {
                        cur.remove(dst);
                    }
                }
                _ => {
                    for d in instr.defined_regs() {
                        cur.remove(&d);
                    }
                }
            }
        }
        snapshots
    }

    /// 解析内存访问地址对应的参数索引（支持直接 Param(idx) 和 Add(offset, Param(idx))）
    fn resolve_addr_param(
        addr: &GirOperand,
        instr_idx: usize,
        origins: &[HashMap<usize, usize>],
    ) -> Option<usize> {
        match addr {
            GirOperand::Param(idx) => Some(*idx),
            GirOperand::Reg(rid) => origins.get(instr_idx).and_then(|m| m.get(rid).copied()),
            _ => None,
        }
    }

    /// 找到 kernel 写入的指针参数索引
    fn find_output_params(
        kernel: &GirFunction,
        origins: &[HashMap<usize, usize>],
    ) -> Vec<usize> {
        let mut result = Vec::new();
        for (idx, instr) in kernel.instructions.iter().enumerate() {
            if let GirInstruction::GlobalStore { addr, .. } = instr {
                if let Some(pidx) = Self::resolve_addr_param(addr, idx, origins) {
                    if pidx < kernel.params.len() && !result.contains(&pidx) {
                        result.push(pidx);
                    }
                }
            }
        }
        result
    }

    /// 找到 kernel 读取的指针参数索引
    fn find_input_params(
        kernel: &GirFunction,
        origins: &[HashMap<usize, usize>],
    ) -> Vec<usize> {
        let mut result = Vec::new();
        for (idx, instr) in kernel.instructions.iter().enumerate() {
            if let GirInstruction::GlobalLoad { addr, .. } = instr {
                if let Some(pidx) = Self::resolve_addr_param(addr, idx, origins) {
                    if pidx < kernel.params.len() && !result.contains(&pidx) {
                        result.push(pidx);
                    }
                }
            }
        }
        result
    }
}

impl Default for OperatorFusion {
    fn default() -> Self {
        Self::new()
    }
}
