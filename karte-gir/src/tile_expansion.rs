//! 统一 Tile 展开 Pass — 将高级 Tile 指令展开为线程级 SIMT 指令
//!
//! 关键不变量：
//! - 所有循环使用正确的条件方向（`i < total` 跳向循环体，`i >= total` 跳向退出标签）
//! - `TileZeros` 使用 `* elem_size` 计算共享内存字节偏移，并做 16 字节对齐
//! - `TileMatmul` 累加到已有 `acc`（共享内存中的 C tile），**绝不**清零 `acc`（由 K 循环前的 `TileZeros` 显式清零）
//! - 显式配置 `TileConfig` (`tile_rows`, `tile_cols`, `tile_k`) 时在展开中生效，驱动 `AutoTuner`
//! - 包含线程越界保护（`i < total`）与矩阵列越界保护（`global_col < stride`），越界加载填 0、越界存储跳过
//! - 展开后的 GIR 满足 `verify_gir_function` 全部不变量

use crate::ir::*;
use std::collections::HashMap;

/// Tile 展开配置
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileConfig {
    pub tile_rows: usize,
    pub tile_cols: usize,
    pub tile_k: usize,
}

impl Default for TileConfig {
    fn default() -> Self {
        Self {
            tile_rows: 16,
            tile_cols: 16,
            tile_k: 16,
        }
    }
}

/// 共享内存中的 Tile 元信息
#[derive(Debug, Clone, Copy)]
struct TileSmemInfo {
    offset: usize,
    rows: usize,
    cols: usize,
    byte_size: usize,
}

/// Tile 在矩阵乘法中的角色（用于应用 TileConfig 覆盖）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TileRole {
    MatrixA,
    MatrixB,
    MatrixC,
}

fn align16(n: usize) -> usize {
    (n + 15) & !15
}

/// 统一的 Tile 展开器
#[derive(Debug, Clone)]
pub struct TileExpander {
    /// 可选显式块大小（None 时从 kernel.block_dim 或 config 推导）
    block_size: Option<usize>,
    /// 可选显式 TileConfig（Some 时覆盖 Tile 维度以支持 AutoTuner）
    override_config: Option<TileConfig>,
}

impl TileExpander {
    /// 按指定线程块大小构造展开器（保持与 `karte-cli` 的兼容 API）
    pub fn new(block_size: usize) -> Self {
        Self {
            block_size: Some(block_size.max(1)),
            override_config: None,
        }
    }

    /// 使用显式 `TileConfig` 构造展开器（在展开时实际应用 `tile_rows`/`tile_cols`/`tile_k`）
    pub fn with_config(config: TileConfig) -> Self {
        let m = config.tile_rows.max(1);
        let n = config.tile_cols.max(1);
        let k = config.tile_k.max(1);
        let bs = (m * n).clamp(1, 1024);
        Self {
            block_size: Some(bs),
            override_config: Some(TileConfig {
                tile_rows: m,
                tile_cols: n,
                tile_k: k,
            }),
        }
    }

    /// 使用默认配置构造展开器（保留指令自带的 tile 维度）
    pub fn with_default() -> Self {
        Self {
            block_size: None,
            override_config: None,
        }
    }

    /// 获取当前生效的 TileConfig（未显式设置时返回默认值）
    pub fn config(&self) -> TileConfig {
        self.override_config.unwrap_or_default()
    }

    /// 函数式展开单个 kernel（返回新 GirFunction）
    pub fn expand_kernel(&self, func: &GirFunction) -> GirFunction {
        let mut cloned = func.clone();
        let mut expander = self.clone();
        expander.expand(&mut cloned);
        cloned
    }

    /// 函数式展开整个 GIR 程序
    pub fn expand_program(&self, prog: &GirProgram) -> GirProgram {
        let mut new_prog = GirProgram::new();
        for kernel in &prog.kernels {
            new_prog.add_kernel(self.expand_kernel(kernel));
        }
        new_prog
    }

    /// 原地展开单个 GIR kernel
    pub fn expand(&mut self, func: &mut GirFunction) {
        // 检查是否存在需要展开的 Tile/SharedAlloc 指令
        let has_tile_ops = func.instructions.iter().any(|i| {
            matches!(
                i,
                GirInstruction::SharedAlloc { .. }
                    | GirInstruction::TileZeros { .. }
                    | GirInstruction::TileLoad { .. }
                    | GirInstruction::TileStore { .. }
                    | GirInstruction::TileMatmul { .. }
            )
        });
        if !has_tile_ops {
            return;
        }

        // 确保新分配的寄存器和标签绝不与已有 ID 冲突
        func.sync_alloc_counters();

        // 确定块大小
        let func_threads = (func.block_dim.0 * func.block_dim.1 * func.block_dim.2).max(1);
        let block_size = self.block_size.unwrap_or(func_threads).max(1);
        if self.override_config.is_some() {
            func.block_dim = (block_size, 1, 1);
        }

        // 若设置了 override_config，预扫描 TileMatmul 确定每个 tile 寄存器的角色 (A / B / C)
        let mut tile_roles: HashMap<usize, TileRole> = HashMap::new();
        for instr in &func.instructions {
            if let GirInstruction::TileMatmul { dst, a, b, .. } = instr {
                tile_roles.insert(*a, TileRole::MatrixA);
                tile_roles.insert(*b, TileRole::MatrixB);
                tile_roles.insert(*dst, TileRole::MatrixC);
            }
        }

        let resolve_dims = |reg: usize, orig_r: usize, orig_c: usize| -> (usize, usize) {
            if let Some(cfg) = self.override_config {
                match tile_roles.get(&reg) {
                    Some(TileRole::MatrixA) => (cfg.tile_rows, cfg.tile_k),
                    Some(TileRole::MatrixB) => (cfg.tile_k, cfg.tile_cols),
                    Some(TileRole::MatrixC) | None => (cfg.tile_rows, cfg.tile_cols),
                }
            } else {
                let def = TileConfig::default();
                (
                    if orig_r == 0 { def.tile_rows } else { orig_r },
                    if orig_c == 0 { def.tile_cols } else { orig_c },
                )
            }
        };

        let orig_instrs = std::mem::take(&mut func.instructions);
        let mut expanded: Vec<GirInstruction> = Vec::with_capacity(orig_instrs.len() * 4);
        let mut smem_offset: usize = 0;
        let mut tile_smem_map: HashMap<usize, TileSmemInfo> = HashMap::new();

        for instr in &orig_instrs {
            match instr {
                GirInstruction::SharedAlloc { dst, size, .. } => {
                    let off = align16(smem_offset);
                    let alloc_size = (*size).max(16);
                    tile_smem_map.insert(
                        *dst,
                        TileSmemInfo {
                            offset: off,
                            rows: alloc_size,
                            cols: 1,
                            byte_size: alloc_size,
                        },
                    );
                    smem_offset = align16(off + alloc_size);
                    // 定义 dst 寄存器为共享内存偏移（确保后续引用或验证通过）
                    expanded.push(GirInstruction::Move {
                        dst: *dst,
                        src: GirOperand::Imm(off as i64),
                    });
                }

                GirInstruction::TileZeros {
                    dst,
                    tile_rows,
                    tile_cols,
                    dtype,
                } => {
                    let (rows, cols) = resolve_dims(*dst, *tile_rows, *tile_cols);
                    let total = rows * cols;
                    let elem_size = dtype.size_in_bytes();
                    let byte_size = total * elem_size;

                    let smem_off = if let Some(existing) = tile_smem_map.get(dst) {
                        if existing.byte_size >= byte_size {
                            existing.offset
                        } else {
                            let off = align16(smem_offset);
                            smem_offset = align16(off + byte_size);
                            off
                        }
                    } else {
                        let off = align16(smem_offset);
                        smem_offset = align16(off + byte_size);
                        off
                    };

                    tile_smem_map.insert(
                        *dst,
                        TileSmemInfo {
                            offset: smem_off,
                            rows,
                            cols,
                            byte_size,
                        },
                    );

                    // 定义 dst 寄存器（作为 tile 句柄 / 共享内存基偏移）
                    expanded.push(GirInstruction::Move {
                        dst: *dst,
                        src: GirOperand::Imm(smem_off as i64),
                    });

                    // 每个线程协作清零 [tid, total) 步长 block_size
                    let tid_reg = func.alloc_reg();
                    let i_reg = func.alloc_reg();
                    expanded.push(GirInstruction::ThreadId {
                        dst: tid_reg,
                        dim: ThreadDim::X,
                    });
                    expanded.push(GirInstruction::Move {
                        dst: i_reg,
                        src: GirOperand::Reg(tid_reg),
                    });

                    let loop_head = func.alloc_label();
                    let loop_body = func.alloc_label();
                    let loop_end = func.alloc_label();

                    expanded.push(GirInstruction::Label { id: loop_head });
                    let cmp_reg = func.alloc_reg();
                    expanded.push(GirInstruction::Cmp {
                        dst: cmp_reg,
                        op: CmpOp::Lt,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(total as i64),
                        dtype: GirDType::I32,
                    });
                    // 正确方向：i < total → 进入循环体，否则退出
                    expanded.push(GirInstruction::BranchIf {
                        cond: GirOperand::Reg(cmp_reg),
                        then_label: loop_body,
                        else_label: loop_end,
                    });

                    expanded.push(GirInstruction::Label { id: loop_body });
                    // 正确计算字节偏移: smem_off + i * elem_size
                    let byte_off = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: byte_off,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(elem_size as i64),
                        dtype: GirDType::I64,
                    });
                    let addr_reg = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: addr_reg,
                        src1: GirOperand::Imm(smem_off as i64),
                        src2: GirOperand::Reg(byte_off),
                        dtype: GirDType::I64,
                    });
                    expanded.push(GirInstruction::SharedStore {
                        addr: GirOperand::Reg(addr_reg),
                        src: GirOperand::Imm(0),
                        dtype: *dtype,
                    });

                    expanded.push(GirInstruction::Add {
                        dst: i_reg,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(block_size as i64),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::Jump { target: loop_head });

                    expanded.push(GirInstruction::Label { id: loop_end });
                    expanded.push(GirInstruction::Barrier);
                }

                GirInstruction::TileLoad {
                    dst,
                    base,
                    row,
                    col,
                    tile_rows,
                    tile_cols,
                    stride,
                    dtype,
                } => {
                    let (rows, cols) = resolve_dims(*dst, *tile_rows, *tile_cols);
                    let total = rows * cols;
                    let elem_size = dtype.size_in_bytes();
                    let byte_size = total * elem_size;

                    let smem_off = if let Some(existing) = tile_smem_map.get(dst) {
                        if existing.byte_size >= byte_size {
                            existing.offset
                        } else {
                            let off = align16(smem_offset);
                            smem_offset = align16(off + byte_size);
                            off
                        }
                    } else {
                        let off = align16(smem_offset);
                        smem_offset = align16(off + byte_size);
                        off
                    };

                    tile_smem_map.insert(
                        *dst,
                        TileSmemInfo {
                            offset: smem_off,
                            rows,
                            cols,
                            byte_size,
                        },
                    );

                    expanded.push(GirInstruction::Move {
                        dst: *dst,
                        src: GirOperand::Imm(smem_off as i64),
                    });

                    let tid_reg = func.alloc_reg();
                    let i_reg = func.alloc_reg();
                    expanded.push(GirInstruction::ThreadId {
                        dst: tid_reg,
                        dim: ThreadDim::X,
                    });
                    expanded.push(GirInstruction::Move {
                        dst: i_reg,
                        src: GirOperand::Reg(tid_reg),
                    });

                    let loop_head = func.alloc_label();
                    let loop_body = func.alloc_label();
                    let load_ok = func.alloc_label();
                    let load_oob = func.alloc_label();
                    let load_done = func.alloc_label();
                    let loop_end = func.alloc_label();

                    expanded.push(GirInstruction::Label { id: loop_head });
                    let cmp_reg = func.alloc_reg();
                    expanded.push(GirInstruction::Cmp {
                        dst: cmp_reg,
                        op: CmpOp::Lt,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(total as i64),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::BranchIf {
                        cond: GirOperand::Reg(cmp_reg),
                        then_label: loop_body,
                        else_label: loop_end,
                    });

                    expanded.push(GirInstruction::Label { id: loop_body });
                    let local_row = func.alloc_reg();
                    let local_col = func.alloc_reg();
                    expanded.push(GirInstruction::Div {
                        dst: local_row,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(cols as i64),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::Mod {
                        dst: local_col,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(cols as i64),
                        dtype: GirDType::I32,
                    });

                    let global_row = func.alloc_reg();
                    let global_col = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: global_row,
                        src1: row.clone(),
                        src2: GirOperand::Reg(local_row),
                        dtype: GirDType::I64,
                    });
                    expanded.push(GirInstruction::Add {
                        dst: global_col,
                        src1: col.clone(),
                        src2: GirOperand::Reg(local_col),
                        dtype: GirDType::I64,
                    });

                    // 计算共享内存目标地址（两个分支共用）
                    let smem_byte_off = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: smem_byte_off,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(elem_size as i64),
                        dtype: GirDType::I64,
                    });
                    let smem_addr = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: smem_addr,
                        src1: GirOperand::Imm(smem_off as i64),
                        src2: GirOperand::Reg(smem_byte_off),
                        dtype: GirDType::I64,
                    });

                    // 边界检查：global_col < stride 时安全加载，否则填 0
                    let in_bounds = func.alloc_reg();
                    expanded.push(GirInstruction::Cmp {
                        dst: in_bounds,
                        op: CmpOp::Lt,
                        src1: GirOperand::Reg(global_col),
                        src2: stride.clone(),
                        dtype: GirDType::I64,
                    });
                    expanded.push(GirInstruction::BranchIf {
                        cond: GirOperand::Reg(in_bounds),
                        then_label: load_ok,
                        else_label: load_oob,
                    });

                    expanded.push(GirInstruction::Label { id: load_ok });
                    let row_offset = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: row_offset,
                        src1: GirOperand::Reg(global_row),
                        src2: stride.clone(),
                        dtype: GirDType::I64,
                    });
                    let elem_idx = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: elem_idx,
                        src1: GirOperand::Reg(row_offset),
                        src2: GirOperand::Reg(global_col),
                        dtype: GirDType::I64,
                    });
                    let byte_addr = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: byte_addr,
                        src1: GirOperand::Reg(elem_idx),
                        src2: GirOperand::Imm(elem_size as i64),
                        dtype: GirDType::I64,
                    });
                    let full_addr = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: full_addr,
                        src1: base.clone(),
                        src2: GirOperand::Reg(byte_addr),
                        dtype: GirDType::I64,
                    });
                    let val_reg = func.alloc_reg();
                    expanded.push(GirInstruction::GlobalLoad {
                        dst: val_reg,
                        addr: GirOperand::Reg(full_addr),
                        dtype: *dtype,
                    });
                    expanded.push(GirInstruction::SharedStore {
                        addr: GirOperand::Reg(smem_addr),
                        src: GirOperand::Reg(val_reg),
                        dtype: *dtype,
                    });
                    expanded.push(GirInstruction::Jump { target: load_done });

                    expanded.push(GirInstruction::Label { id: load_oob });
                    expanded.push(GirInstruction::SharedStore {
                        addr: GirOperand::Reg(smem_addr),
                        src: GirOperand::Imm(0),
                        dtype: *dtype,
                    });
                    expanded.push(GirInstruction::Jump { target: load_done });

                    expanded.push(GirInstruction::Label { id: load_done });
                    expanded.push(GirInstruction::Add {
                        dst: i_reg,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(block_size as i64),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::Jump { target: loop_head });

                    expanded.push(GirInstruction::Label { id: loop_end });
                    expanded.push(GirInstruction::Barrier);
                }

                GirInstruction::TileStore {
                    base,
                    row,
                    col,
                    src,
                    tile_rows,
                    tile_cols,
                    stride,
                    dtype,
                } => {
                    let (rows, cols) = if let Some(info) = tile_smem_map.get(src) {
                        (info.rows, info.cols)
                    } else {
                        resolve_dims(*src, *tile_rows, *tile_cols)
                    };
                    let smem_off = tile_smem_map.get(src).map(|v| v.offset).unwrap_or(0);
                    let total = rows * cols;
                    let elem_size = dtype.size_in_bytes();

                    let tid_reg = func.alloc_reg();
                    let i_reg = func.alloc_reg();
                    expanded.push(GirInstruction::ThreadId {
                        dst: tid_reg,
                        dim: ThreadDim::X,
                    });
                    expanded.push(GirInstruction::Move {
                        dst: i_reg,
                        src: GirOperand::Reg(tid_reg),
                    });

                    let loop_head = func.alloc_label();
                    let loop_body = func.alloc_label();
                    let store_ok = func.alloc_label();
                    let store_done = func.alloc_label();
                    let loop_end = func.alloc_label();

                    expanded.push(GirInstruction::Label { id: loop_head });
                    let cmp_reg = func.alloc_reg();
                    expanded.push(GirInstruction::Cmp {
                        dst: cmp_reg,
                        op: CmpOp::Lt,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(total as i64),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::BranchIf {
                        cond: GirOperand::Reg(cmp_reg),
                        then_label: loop_body,
                        else_label: loop_end,
                    });

                    expanded.push(GirInstruction::Label { id: loop_body });
                    let local_row = func.alloc_reg();
                    let local_col = func.alloc_reg();
                    expanded.push(GirInstruction::Div {
                        dst: local_row,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(cols as i64),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::Mod {
                        dst: local_col,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(cols as i64),
                        dtype: GirDType::I32,
                    });
                    let global_row = func.alloc_reg();
                    let global_col = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: global_row,
                        src1: row.clone(),
                        src2: GirOperand::Reg(local_row),
                        dtype: GirDType::I64,
                    });
                    expanded.push(GirInstruction::Add {
                        dst: global_col,
                        src1: col.clone(),
                        src2: GirOperand::Reg(local_col),
                        dtype: GirDType::I64,
                    });

                    // 边界检查：global_col < stride 时才写入全局内存
                    let in_bounds = func.alloc_reg();
                    expanded.push(GirInstruction::Cmp {
                        dst: in_bounds,
                        op: CmpOp::Lt,
                        src1: GirOperand::Reg(global_col),
                        src2: stride.clone(),
                        dtype: GirDType::I64,
                    });
                    expanded.push(GirInstruction::BranchIf {
                        cond: GirOperand::Reg(in_bounds),
                        then_label: store_ok,
                        else_label: store_done,
                    });

                    expanded.push(GirInstruction::Label { id: store_ok });
                    let smem_byte_off = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: smem_byte_off,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(elem_size as i64),
                        dtype: GirDType::I64,
                    });
                    let smem_addr = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: smem_addr,
                        src1: GirOperand::Imm(smem_off as i64),
                        src2: GirOperand::Reg(smem_byte_off),
                        dtype: GirDType::I64,
                    });
                    let val_reg = func.alloc_reg();
                    expanded.push(GirInstruction::SharedLoad {
                        dst: val_reg,
                        addr: GirOperand::Reg(smem_addr),
                        dtype: *dtype,
                    });

                    let row_offset = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: row_offset,
                        src1: GirOperand::Reg(global_row),
                        src2: stride.clone(),
                        dtype: GirDType::I64,
                    });
                    let elem_idx = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: elem_idx,
                        src1: GirOperand::Reg(row_offset),
                        src2: GirOperand::Reg(global_col),
                        dtype: GirDType::I64,
                    });
                    let byte_addr = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: byte_addr,
                        src1: GirOperand::Reg(elem_idx),
                        src2: GirOperand::Imm(elem_size as i64),
                        dtype: GirDType::I64,
                    });
                    let full_addr = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: full_addr,
                        src1: base.clone(),
                        src2: GirOperand::Reg(byte_addr),
                        dtype: GirDType::I64,
                    });
                    expanded.push(GirInstruction::GlobalStore {
                        addr: GirOperand::Reg(full_addr),
                        src: GirOperand::Reg(val_reg),
                        dtype: *dtype,
                    });
                    expanded.push(GirInstruction::Jump { target: store_done });

                    expanded.push(GirInstruction::Label { id: store_done });
                    expanded.push(GirInstruction::Add {
                        dst: i_reg,
                        src1: GirOperand::Reg(i_reg),
                        src2: GirOperand::Imm(block_size as i64),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::Jump { target: loop_head });

                    expanded.push(GirInstruction::Label { id: loop_end });
                    expanded.push(GirInstruction::Barrier);
                }

                GirInstruction::TileMatmul {
                    dst,
                    a,
                    b,
                    m,
                    k,
                    n,
                    dtype_a,
                    dtype_b,
                    dtype_c,
                } => {
                    let (eff_m, eff_k, eff_n) = if let Some(cfg) = self.override_config {
                        (cfg.tile_rows, cfg.tile_k, cfg.tile_cols)
                    } else {
                        (*m, *k, *n)
                    };

                    let elem_size_a = dtype_a.size_in_bytes();
                    let elem_size_b = dtype_b.size_in_bytes();
                    let elem_size_c = dtype_c.size_in_bytes();

                    let a_info = tile_smem_map.get(a).copied();
                    let b_info = tile_smem_map.get(b).copied();
                    let a_off = a_info.map(|v| v.offset).unwrap_or(0);
                    let a_cols = a_info.map(|v| v.cols).unwrap_or(eff_k);
                    let b_off = b_info.map(|v| v.offset).unwrap_or(0);
                    let b_cols = b_info.map(|v| v.cols).unwrap_or(eff_n);

                    // 如果 dst 尚未由 TileZeros 分配，为其分配共享内存（但绝不在 TileMatmul 内部清零！）
                    let c_off = if let Some(existing) = tile_smem_map.get(dst) {
                        existing.offset
                    } else {
                        let off = align16(smem_offset);
                        let byte_size = eff_m * eff_n * elem_size_c;
                        smem_offset = align16(off + byte_size);
                        tile_smem_map.insert(
                            *dst,
                            TileSmemInfo {
                                offset: off,
                                rows: eff_m,
                                cols: eff_n,
                                byte_size,
                            },
                        );
                        expanded.push(GirInstruction::Move {
                            dst: *dst,
                            src: GirOperand::Imm(off as i64),
                        });
                        off
                    };

                    let total = eff_m * eff_n;
                    let tid_reg = func.alloc_reg();
                    let ci_reg = func.alloc_reg();
                    expanded.push(GirInstruction::ThreadId {
                        dst: tid_reg,
                        dim: ThreadDim::X,
                    });
                    expanded.push(GirInstruction::Move {
                        dst: ci_reg,
                        src: GirOperand::Reg(tid_reg),
                    });

                    let outer_head = func.alloc_label();
                    let outer_body = func.alloc_label();
                    let outer_end = func.alloc_label();

                    expanded.push(GirInstruction::Label { id: outer_head });
                    let cmp_reg = func.alloc_reg();
                    expanded.push(GirInstruction::Cmp {
                        dst: cmp_reg,
                        op: CmpOp::Lt,
                        src1: GirOperand::Reg(ci_reg),
                        src2: GirOperand::Imm(total as i64),
                        dtype: GirDType::I32,
                    });
                    // 正确方向：ci < m * n → 进入计算体，否则退出
                    expanded.push(GirInstruction::BranchIf {
                        cond: GirOperand::Reg(cmp_reg),
                        then_label: outer_body,
                        else_label: outer_end,
                    });

                    expanded.push(GirInstruction::Label { id: outer_body });
                    let cm_reg = func.alloc_reg();
                    let cn_reg = func.alloc_reg();
                    expanded.push(GirInstruction::Div {
                        dst: cm_reg,
                        src1: GirOperand::Reg(ci_reg),
                        src2: GirOperand::Imm(eff_n as i64),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::Mod {
                        dst: cn_reg,
                        src1: GirOperand::Reg(ci_reg),
                        src2: GirOperand::Imm(eff_n as i64),
                        dtype: GirDType::I32,
                    });

                    // 读取已有累加器 C[cm][cn]（保留 K 循环前序累加结果，绝不清零！）
                    let c_byte = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: c_byte,
                        src1: GirOperand::Reg(ci_reg),
                        src2: GirOperand::Imm(elem_size_c as i64),
                        dtype: GirDType::I64,
                    });
                    let c_addr = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: c_addr,
                        src1: GirOperand::Imm(c_off as i64),
                        src2: GirOperand::Reg(c_byte),
                        dtype: GirDType::I64,
                    });
                    let acc_reg = func.alloc_reg();
                    expanded.push(GirInstruction::SharedLoad {
                        dst: acc_reg,
                        addr: GirOperand::Reg(c_addr),
                        dtype: *dtype_c,
                    });

                    // 内层循环: for kk in 0..eff_k: acc = fma(A[cm][kk], B[kk][cn], acc)
                    let kk_reg = func.alloc_reg();
                    expanded.push(GirInstruction::Move {
                        dst: kk_reg,
                        src: GirOperand::Imm(0),
                    });
                    let inner_head = func.alloc_label();
                    let inner_body = func.alloc_label();
                    let inner_end = func.alloc_label();

                    expanded.push(GirInstruction::Label { id: inner_head });
                    let kk_cmp = func.alloc_reg();
                    expanded.push(GirInstruction::Cmp {
                        dst: kk_cmp,
                        op: CmpOp::Lt,
                        src1: GirOperand::Reg(kk_reg),
                        src2: GirOperand::Imm(eff_k as i64),
                        dtype: GirDType::I32,
                    });
                    // 正确方向：kk < eff_k → 进入内层循环体，否则退出
                    expanded.push(GirInstruction::BranchIf {
                        cond: GirOperand::Reg(kk_cmp),
                        then_label: inner_body,
                        else_label: inner_end,
                    });

                    expanded.push(GirInstruction::Label { id: inner_body });
                    // 加载 A[cm][kk]
                    let a_row_off = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: a_row_off,
                        src1: GirOperand::Reg(cm_reg),
                        src2: GirOperand::Imm(a_cols as i64),
                        dtype: GirDType::I32,
                    });
                    let a_idx = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: a_idx,
                        src1: GirOperand::Reg(a_row_off),
                        src2: GirOperand::Reg(kk_reg),
                        dtype: GirDType::I32,
                    });
                    let a_byte = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: a_byte,
                        src1: GirOperand::Reg(a_idx),
                        src2: GirOperand::Imm(elem_size_a as i64),
                        dtype: GirDType::I64,
                    });
                    let a_addr = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: a_addr,
                        src1: GirOperand::Imm(a_off as i64),
                        src2: GirOperand::Reg(a_byte),
                        dtype: GirDType::I64,
                    });
                    let a_val = func.alloc_reg();
                    expanded.push(GirInstruction::SharedLoad {
                        dst: a_val,
                        addr: GirOperand::Reg(a_addr),
                        dtype: *dtype_a,
                    });

                    // 加载 B[kk][cn]
                    let b_row_off = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: b_row_off,
                        src1: GirOperand::Reg(kk_reg),
                        src2: GirOperand::Imm(b_cols as i64),
                        dtype: GirDType::I32,
                    });
                    let b_idx = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: b_idx,
                        src1: GirOperand::Reg(b_row_off),
                        src2: GirOperand::Reg(cn_reg),
                        dtype: GirDType::I32,
                    });
                    let b_byte = func.alloc_reg();
                    expanded.push(GirInstruction::Mul {
                        dst: b_byte,
                        src1: GirOperand::Reg(b_idx),
                        src2: GirOperand::Imm(elem_size_b as i64),
                        dtype: GirDType::I64,
                    });
                    let b_addr = func.alloc_reg();
                    expanded.push(GirInstruction::Add {
                        dst: b_addr,
                        src1: GirOperand::Imm(b_off as i64),
                        src2: GirOperand::Reg(b_byte),
                        dtype: GirDType::I64,
                    });
                    let b_val = func.alloc_reg();
                    expanded.push(GirInstruction::SharedLoad {
                        dst: b_val,
                        addr: GirOperand::Reg(b_addr),
                        dtype: *dtype_b,
                    });

                    // acc += a_val * b_val
                    expanded.push(GirInstruction::Fma {
                        dst: acc_reg,
                        src1: GirOperand::Reg(a_val),
                        src2: GirOperand::Reg(b_val),
                        src3: GirOperand::Reg(acc_reg),
                        dtype: *dtype_c,
                    });

                    expanded.push(GirInstruction::Add {
                        dst: kk_reg,
                        src1: GirOperand::Reg(kk_reg),
                        src2: GirOperand::Imm(1),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::Jump { target: inner_head });

                    expanded.push(GirInstruction::Label { id: inner_end });
                    // 写回累加后的 C[cm][cn]
                    expanded.push(GirInstruction::SharedStore {
                        addr: GirOperand::Reg(c_addr),
                        src: GirOperand::Reg(acc_reg),
                        dtype: *dtype_c,
                    });

                    expanded.push(GirInstruction::Add {
                        dst: ci_reg,
                        src1: GirOperand::Reg(ci_reg),
                        src2: GirOperand::Imm(block_size as i64),
                        dtype: GirDType::I32,
                    });
                    expanded.push(GirInstruction::Jump { target: outer_head });

                    expanded.push(GirInstruction::Label { id: outer_end });
                    expanded.push(GirInstruction::Barrier);
                }

                _ => {
                    expanded.push(instr.clone());
                }
            }
        }

        func.instructions = expanded;
        func.shared_mem_size = func.shared_mem_size.max(smem_offset);
    }
}

/// 对 GIR 程序中的所有 kernel 执行 tile 展开
pub fn expand_tiles(gir: &mut GirProgram, block_size: usize) {
    for kernel in &mut gir.kernels {
        TileExpander::new(block_size).expand(kernel);
    }
}
