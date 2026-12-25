//! Strict GIR Verifier — 静态验证 GIR 函数与程序的结构、CFG 与数据流不变量
//!
//! 检查项目：
//! 1. `block_dim` 各维度非零（以及 `grid_dim` 各维度非零）
//! 2. 无重复 `Label` ID
//! 3. 所有跳转/分支/操作数引用的 `Label` 均存在
//! 4. 所有 `Param(idx)` 均在 `func.params.len()` 范围内
//! 5. 寄存器定义先于使用（基于 CFG 前向必达定义数据流，正确处理分支与循环）
//! 6. 内存/类型/Tile/向量指令不变量（如浮点专用数学指令要求浮点 dtype、非零 tile/MMA 维度、非 Label 算术/地址操作数）

use crate::ir::*;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;

/// GIR 验证错误
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GirVerifyError {
    /// block_dim 含零维度
    InvalidBlockDim {
        kernel: String,
        block_dim: (usize, usize, usize),
    },
    /// grid_dim 含零维度
    InvalidGridDim {
        kernel: String,
        grid_dim: (usize, usize, usize),
    },
    /// 重复定义 Label ID
    DuplicateLabel {
        kernel: String,
        label_id: usize,
        first_idx: usize,
        dup_idx: usize,
    },
    /// 引用未定义的 Label ID
    UndefinedLabel {
        kernel: String,
        instr_idx: usize,
        label_id: usize,
    },
    /// Param(idx) 越界
    ParamOutOfBounds {
        kernel: String,
        instr_idx: usize,
        param_idx: usize,
        param_count: usize,
    },
    /// 寄存器在未定义前被使用
    UseBeforeDef {
        kernel: String,
        instr_idx: usize,
        reg: usize,
    },
    /// 非法的内存或类型不变量
    InvalidInvariant {
        kernel: String,
        instr_idx: usize,
        message: String,
    },
}

impl fmt::Display for GirVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GirVerifyError::InvalidBlockDim { kernel, block_dim } => {
                write!(f, "[{}] invalid block_dim {:?}: all dimensions must be > 0", kernel, block_dim)
            }
            GirVerifyError::InvalidGridDim { kernel, grid_dim } => {
                write!(f, "[{}] invalid grid_dim {:?}: all dimensions must be > 0", kernel, grid_dim)
            }
            GirVerifyError::DuplicateLabel { kernel, label_id, first_idx, dup_idx } => {
                write!(
                    f,
                    "[{}] duplicate Label({}) at instr {} (first defined at {})",
                    kernel, label_id, dup_idx, first_idx
                )
            }
            GirVerifyError::UndefinedLabel { kernel, instr_idx, label_id } => {
                write!(f, "[{}] instr {} references undefined Label({})", kernel, instr_idx, label_id)
            }
            GirVerifyError::ParamOutOfBounds { kernel, instr_idx, param_idx, param_count } => {
                write!(
                    f,
                    "[{}] instr {} references Param({}) out of bounds (len={})",
                    kernel, instr_idx, param_idx, param_count
                )
            }
            GirVerifyError::UseBeforeDef { kernel, instr_idx, reg } => {
                write!(f, "[{}] instr {} uses Reg({}) before definition", kernel, instr_idx, reg)
            }
            GirVerifyError::InvalidInvariant { kernel, instr_idx, message } => {
                write!(f, "[{}] instr {} invariant violation: {}", kernel, instr_idx, message)
            }
        }
    }
}

impl std::error::Error for GirVerifyError {}

/// 基本块结构（用于 CFG 构建与数据流分析，供验证器和优化 pass 复用）
#[derive(Debug, Clone)]
pub struct GirBasicBlock {
    pub id: usize,
    /// 指令在 func.instructions 中的范围 [start, end)
    pub start: usize,
    pub end: usize,
    pub succs: Vec<usize>,
    pub preds: Vec<usize>,
}

/// 从 GIR 指令列表构建 CFG
pub fn build_gir_cfg(instrs: &[GirInstruction]) -> (Vec<GirBasicBlock>, HashMap<usize, usize>) {
    if instrs.is_empty() {
        return (Vec::new(), HashMap::new());
    }

    // 1. 收集 leader 指令索引
    let mut leaders: BTreeSet<usize> = BTreeSet::new();
    leaders.insert(0);
    for (i, instr) in instrs.iter().enumerate() {
        match instr {
            GirInstruction::Label { .. } => {
                leaders.insert(i);
            }
            GirInstruction::BranchIf { .. }
            | GirInstruction::Jump { .. }
            | GirInstruction::Return => {
                if i + 1 < instrs.len() {
                    leaders.insert(i + 1);
                }
            }
            _ => {}
        }
    }

    let leader_vec: Vec<usize> = leaders.into_iter().collect();
    let mut blocks: Vec<GirBasicBlock> = Vec::with_capacity(leader_vec.len());
    let mut label_to_block: HashMap<usize, usize> = HashMap::new();

    for (bi, &start) in leader_vec.iter().enumerate() {
        let end = if bi + 1 < leader_vec.len() {
            leader_vec[bi + 1]
        } else {
            instrs.len()
        };
        if let GirInstruction::Label { id } = instrs[start] {
            label_to_block.entry(id).or_insert(bi);
        }
        blocks.push(GirBasicBlock {
            id: bi,
            start,
            end,
            succs: Vec::new(),
            preds: Vec::new(),
        });
    }

    // 2. 构建边
    let num_blocks = blocks.len();
    for bi in 0..num_blocks {
        let last_idx = blocks[bi].end - 1;
        let mut succs = Vec::new();
        match &instrs[last_idx] {
            GirInstruction::Jump { target } => {
                if let Some(&tb) = label_to_block.get(target) {
                    succs.push(tb);
                }
            }
            GirInstruction::BranchIf { then_label, else_label, .. } => {
                if let Some(&tb) = label_to_block.get(then_label) {
                    succs.push(tb);
                }
                if let Some(&eb) = label_to_block.get(else_label) {
                    if !succs.contains(&eb) {
                        succs.push(eb);
                    }
                }
            }
            GirInstruction::Return => {}
            _ => {
                if bi + 1 < num_blocks {
                    succs.push(bi + 1);
                }
            }
        }
        blocks[bi].succs = succs;
    }

    for bi in 0..num_blocks {
        let succs = blocks[bi].succs.clone();
        for s in succs {
            if !blocks[s].preds.contains(&bi) {
                blocks[s].preds.push(bi);
            }
        }
    }

    (blocks, label_to_block)
}

/// 验证单个 GIR 函数
pub fn verify_gir_function(func: &GirFunction) -> Result<(), Vec<GirVerifyError>> {
    let mut errors: Vec<GirVerifyError> = Vec::new();
    let kname = &func.name;

    // 1. 检查 block_dim 和 grid_dim 非零
    if func.block_dim.0 == 0 || func.block_dim.1 == 0 || func.block_dim.2 == 0 {
        errors.push(GirVerifyError::InvalidBlockDim {
            kernel: kname.clone(),
            block_dim: func.block_dim,
        });
    }
    if func.grid_dim.0 == 0 || func.grid_dim.1 == 0 || func.grid_dim.2 == 0 {
        errors.push(GirVerifyError::InvalidGridDim {
            kernel: kname.clone(),
            grid_dim: func.grid_dim,
        });
    }

    // 2. 收集 Label 定义并检查重复
    let mut defined_labels: HashMap<usize, usize> = HashMap::new();
    for (idx, instr) in func.instructions.iter().enumerate() {
        if let GirInstruction::Label { id } = instr {
            if let Some(&first_idx) = defined_labels.get(id) {
                errors.push(GirVerifyError::DuplicateLabel {
                    kernel: kname.clone(),
                    label_id: *id,
                    first_idx,
                    dup_idx: idx,
                });
            } else {
                defined_labels.insert(*id, idx);
            }
        }
    }

    // 3. 检查 Label 引用、Param 边界、内存/dtype/操作数不变量
    let param_count = func.params.len();
    for (idx, instr) in func.instructions.iter().enumerate() {
        // 检查跳转和分支目标
        match instr {
            GirInstruction::Jump { target } => {
                if !defined_labels.contains_key(target) {
                    errors.push(GirVerifyError::UndefinedLabel {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        label_id: *target,
                    });
                }
            }
            GirInstruction::BranchIf { then_label, else_label, .. } => {
                if !defined_labels.contains_key(then_label) {
                    errors.push(GirVerifyError::UndefinedLabel {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        label_id: *then_label,
                    });
                }
                if !defined_labels.contains_key(else_label) {
                    errors.push(GirVerifyError::UndefinedLabel {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        label_id: *else_label,
                    });
                }
            }
            _ => {}
        }

        // 检查所有操作数中的 Param 边界与 Label 合法性
        instr.visit_operands(|op| match op {
            GirOperand::Param(pidx) => {
                if *pidx >= param_count {
                    errors.push(GirVerifyError::ParamOutOfBounds {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        param_idx: *pidx,
                        param_count,
                    });
                }
            }
            GirOperand::Label(lid) => {
                if !defined_labels.contains_key(lid) {
                    errors.push(GirVerifyError::UndefinedLabel {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        label_id: *lid,
                    });
                }
                // Label 不应作为算术或内存操作数使用
                errors.push(GirVerifyError::InvalidInvariant {
                    kernel: kname.clone(),
                    instr_idx: idx,
                    message: format!("unexpected Label({}) used as value/address operand", lid),
                });
            }
            _ => {}
        });

        // 检查内存/dtype/tile/MMA 不变量
        match instr {
            GirInstruction::Exp { dtype, .. }
            | GirInstruction::Recip { dtype, .. }
            | GirInstruction::Sqrt { dtype, .. }
            | GirInstruction::Log { dtype, .. }
            | GirInstruction::Rsqrt { dtype, .. }
            | GirInstruction::Tanh { dtype, .. }
            | GirInstruction::Cos { dtype, .. }
            | GirInstruction::Sin { dtype, .. }
            | GirInstruction::Lerp { dtype, .. }
            | GirInstruction::Ceil { dtype, .. }
            | GirInstruction::Floor { dtype, .. }
            | GirInstruction::Pow { dtype, .. } => {
                if !dtype.is_float() {
                    errors.push(GirVerifyError::InvalidInvariant {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        message: format!("floating-point math op requires float dtype, got {:?}", dtype),
                    });
                }
            }
            GirInstruction::GlobalLoadV4 { dtype, .. }
            | GirInstruction::GlobalStoreV4 { dtype, .. } => {
                if dtype.is_64bit() {
                    errors.push(GirVerifyError::InvalidInvariant {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        message: format!("V4 vector memory op does not support 64-bit dtype {:?}", dtype),
                    });
                }
            }
            GirInstruction::SharedAlloc { size, .. } => {
                if *size == 0 {
                    errors.push(GirVerifyError::InvalidInvariant {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        message: "SharedAlloc size must be > 0".to_string(),
                    });
                }
            }
            GirInstruction::TileLoad { tile_rows, tile_cols, .. }
            | GirInstruction::TileStore { tile_rows, tile_cols, .. }
            | GirInstruction::TileZeros { tile_rows, tile_cols, .. } => {
                if *tile_rows == 0 || *tile_cols == 0 {
                    errors.push(GirVerifyError::InvalidInvariant {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        message: format!("tile dimensions ({}x{}) must be > 0", tile_rows, tile_cols),
                    });
                }
            }
            GirInstruction::TileMatmul { m, k, n, .. }
            | GirInstruction::Mma { m, k, n, .. } => {
                if *m == 0 || *k == 0 || *n == 0 {
                    errors.push(GirVerifyError::InvalidInvariant {
                        kernel: kname.clone(),
                        instr_idx: idx,
                        message: format!("matrix dimensions ({}x{}x{}) must be > 0", m, k, n),
                    });
                }
            }
            _ => {}
        }
    }

    // 4. CFG 必达定义（definite assignment）数据流分析：验证寄存器先定义后使用
    if !func.instructions.is_empty() {
        let (blocks, _) = build_gir_cfg(&func.instructions);
        let num_blocks = blocks.len();

        // 计算从入口块 0 可达的所有基本块
        let mut reachable = vec![false; num_blocks];
        let mut queue = VecDeque::new();
        reachable[0] = true;
        queue.push_back(0);
        while let Some(b) = queue.pop_front() {
            for &s in &blocks[b].succs {
                if !reachable[s] {
                    reachable[s] = true;
                    queue.push_back(s);
                }
            }
        }

        // 收集所有被定义的寄存器集合（交集格的 TOP）
        let mut all_defs: HashSet<usize> = HashSet::new();
        let mut block_defs: Vec<HashSet<usize>> = vec![HashSet::new(); num_blocks];
        for (bi, blk) in blocks.iter().enumerate() {
            for i in blk.start..blk.end {
                for r in func.instructions[i].defined_regs() {
                    block_defs[bi].insert(r);
                    all_defs.insert(r);
                }
            }
        }

        // 前向必达定义不动点迭代:
        // IN[0] = ∅
        // IN[b] = ⋂_{p ∈ reachable_preds(b)} OUT[p]
        // OUT[b] = IN[b] ∪ DEF[b]
        let mut in_sets: Vec<HashSet<usize>> = vec![all_defs.clone(); num_blocks];
        let mut out_sets: Vec<HashSet<usize>> = vec![all_defs.clone(); num_blocks];
        in_sets[0] = HashSet::new();
        out_sets[0] = block_defs[0].clone();

        let mut changed = true;
        while changed {
            changed = false;
            for bi in 1..num_blocks {
                if !reachable[bi] {
                    continue;
                }
                let reach_preds: Vec<usize> = blocks[bi]
                    .preds
                    .iter()
                    .copied()
                    .filter(|&p| reachable[p])
                    .collect();
                let new_in: HashSet<usize> = if reach_preds.is_empty() {
                    HashSet::new()
                } else {
                    let mut iter = reach_preds.into_iter();
                    let first = iter.next().unwrap();
                    let mut acc = out_sets[first].clone();
                    for p in iter {
                        acc.retain(|r| out_sets[p].contains(r));
                    }
                    acc
                };
                let mut new_out = new_in.clone();
                new_out.extend(&block_defs[bi]);
                if new_in != in_sets[bi] || new_out != out_sets[bi] {
                    in_sets[bi] = new_in;
                    out_sets[bi] = new_out;
                    changed = true;
                }
            }
        }

        // 在每个可达基本块内逐条检查：先检查 used_regs，再加入 defined_regs
        for (bi, blk) in blocks.iter().enumerate() {
            if !reachable[bi] {
                continue;
            }
            let mut defined = in_sets[bi].clone();
            for i in blk.start..blk.end {
                let instr = &func.instructions[i];
                for reg in instr.used_regs() {
                    if !defined.contains(&reg) {
                        errors.push(GirVerifyError::UseBeforeDef {
                            kernel: kname.clone(),
                            instr_idx: i,
                            reg,
                        });
                    }
                }
                for reg in instr.defined_regs() {
                    defined.insert(reg);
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

/// 验证整个 GIR 程序
pub fn verify_gir_program(prog: &GirProgram) -> Result<(), Vec<GirVerifyError>> {
    let mut all_errors = Vec::new();
    for kernel in &prog.kernels {
        if let Err(errs) = verify_gir_function(kernel) {
            all_errors.extend(errs);
        }
    }
    if all_errors.is_empty() {
        Ok(())
    } else {
        Err(all_errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_loop_func() -> GirFunction {
        let mut f = GirFunction::new("loop_kernel".to_string());
        f.params = vec![
            GirParam { name: "x".to_string(), dtype: GirDType::F32, is_ptr: true },
        ];
        f.block_dim = (64, 1, 1);
        f.emit(GirInstruction::Move { dst: 0, src: GirOperand::Imm(0) });
        f.emit(GirInstruction::Label { id: 0 });
        f.emit(GirInstruction::Cmp {
            dst: 1, op: CmpOp::Lt, src1: GirOperand::Reg(0), src2: GirOperand::Imm(10), dtype: GirDType::I32,
        });
        f.emit(GirInstruction::BranchIf { cond: GirOperand::Reg(1), then_label: 1, else_label: 2 });
        f.emit(GirInstruction::Label { id: 1 });
        f.emit(GirInstruction::Add {
            dst: 0, src1: GirOperand::Reg(0), src2: GirOperand::Imm(1), dtype: GirDType::I32,
        });
        f.emit(GirInstruction::Jump { target: 0 });
        f.emit(GirInstruction::Label { id: 2 });
        f.emit(GirInstruction::Return);
        f
    }

    #[test]
    fn test_verify_valid_loop_passes() {
        let f = valid_loop_func();
        assert!(verify_gir_function(&f).is_ok());
    }

    #[test]
    fn test_verify_catches_undefined_label() {
        let mut f = GirFunction::new("bad_lbl".to_string());
        f.emit(GirInstruction::Jump { target: 99 });
        let errs = verify_gir_function(&f).unwrap_err();
        assert!(errs.iter().any(|e| matches!(e, GirVerifyError::UndefinedLabel { label_id: 99, .. })));
    }

    #[test]
    fn test_verify_catches_duplicate_label() {
        let mut f = GirFunction::new("dup_lbl".to_string());
        f.emit(GirInstruction::Label { id: 5 });
        f.emit(GirInstruction::Label { id: 5 });
        f.emit(GirInstruction::Return);
        let errs = verify_gir_function(&f).unwrap_err();
        assert!(errs.iter().any(|e| matches!(e, GirVerifyError::DuplicateLabel { label_id: 5, .. })));
    }

    #[test]
    fn test_verify_catches_param_out_of_bounds() {
        let mut f = GirFunction::new("bad_param".to_string());
        f.emit(GirInstruction::GlobalLoad { dst: 0, addr: GirOperand::Param(2), dtype: GirDType::F32 });
        f.emit(GirInstruction::Return);
        let errs = verify_gir_function(&f).unwrap_err();
        assert!(errs.iter().any(|e| matches!(e, GirVerifyError::ParamOutOfBounds { param_idx: 2, param_count: 0, .. })));
    }

    #[test]
    fn test_verify_catches_use_before_def() {
        let mut f = GirFunction::new("ubd".to_string());
        f.emit(GirInstruction::Add {
            dst: 1, src1: GirOperand::Reg(0), src2: GirOperand::Imm(1), dtype: GirDType::I32,
        });
        f.emit(GirInstruction::Return);
        let errs = verify_gir_function(&f).unwrap_err();
        assert!(errs.iter().any(|e| matches!(e, GirVerifyError::UseBeforeDef { reg: 0, .. })));
    }

    #[test]
    fn test_verify_catches_zero_block_dim() {
        let mut f = GirFunction::new("zero_bdim".to_string());
        f.block_dim = (0, 1, 1);
        f.emit(GirInstruction::Return);
        let errs = verify_gir_function(&f).unwrap_err();
        assert!(errs.iter().any(|e| matches!(e, GirVerifyError::InvalidBlockDim { .. })));
    }

    #[test]
    fn test_verify_catches_conditional_uninitialized_reg() {
        let mut f = GirFunction::new("cond_ubd".to_string());
        f.emit(GirInstruction::ThreadId { dst: 0, dim: ThreadDim::X });
        f.emit(GirInstruction::Cmp { dst: 1, op: CmpOp::Lt, src1: GirOperand::Reg(0), src2: GirOperand::Imm(10), dtype: GirDType::I32 });
        f.emit(GirInstruction::BranchIf { cond: GirOperand::Reg(1), then_label: 1, else_label: 2 });
        f.emit(GirInstruction::Label { id: 1 });
        f.emit(GirInstruction::Move { dst: 2, src: GirOperand::Imm(1) });
        f.emit(GirInstruction::Jump { target: 2 });
        f.emit(GirInstruction::Label { id: 2 });
        // reg 2 only defined on then-branch, NOT else-branch!
        f.emit(GirInstruction::Add { dst: 3, src1: GirOperand::Reg(2), src2: GirOperand::Imm(1), dtype: GirDType::I32 });
        f.emit(GirInstruction::Return);
        let errs = verify_gir_function(&f).unwrap_err();
        assert!(errs.iter().any(|e| matches!(e, GirVerifyError::UseBeforeDef { reg: 2, .. })));
    }
}
