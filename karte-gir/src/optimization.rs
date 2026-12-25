//! GIR 优化 Pass — 向量化加载/存储、循环展开、软件流水线、CSE、DCE
//!
//! 所有优化 pass 均保持 CFG 与数据流健全性，满足 `verify_gir_function` 不变量。

use crate::ir::*;
use crate::verify::build_gir_cfg;
use std::collections::{BTreeMap, HashMap, HashSet};

// ============================================================
// 1. 向量化加载/存储 Pass（真实仿射地址分析）
// ============================================================

/// 仿射地址项（带 SSA 版本号以防止寄存器重定义导致的误别名）
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum AddrTerm {
    Param(usize),
    Reg(usize, usize), // (reg_id, def_version)
}

/// 仿射表达式：sum(coeff_i * term_i) + offset
#[derive(Debug, Clone, PartialEq, Eq)]
struct AffineExpr {
    terms: BTreeMap<AddrTerm, i64>,
    offset: i64,
}

impl AffineExpr {
    fn constant(c: i64) -> Self {
        Self {
            terms: BTreeMap::new(),
            offset: c,
        }
    }

    fn single(term: AddrTerm) -> Self {
        let mut terms = BTreeMap::new();
        terms.insert(term, 1);
        Self { terms, offset: 0 }
    }

    fn as_const(&self) -> Option<i64> {
        if self.terms.is_empty() {
            Some(self.offset)
        } else {
            None
        }
    }

    fn add(&self, other: &Self) -> Self {
        let mut terms = self.terms.clone();
        for (k, &v) in &other.terms {
            let entry = terms.entry(k.clone()).or_insert(0);
            *entry += v;
            if *entry == 0 {
                terms.remove(k);
            }
        }
        Self {
            terms,
            offset: self.offset.wrapping_add(other.offset),
        }
    }

    fn sub(&self, other: &Self) -> Self {
        let mut terms = self.terms.clone();
        for (k, &v) in &other.terms {
            let entry = terms.entry(k.clone()).or_insert(0);
            *entry -= v;
            if *entry == 0 {
                terms.remove(k);
            }
        }
        Self {
            terms,
            offset: self.offset.wrapping_sub(other.offset),
        }
    }

    fn scale(&self, factor: i64) -> Self {
        if factor == 0 {
            return Self::constant(0);
        }
        let mut terms = BTreeMap::new();
        for (k, &v) in &self.terms {
            let nv = v.wrapping_mul(factor);
            if nv != 0 {
                terms.insert(k.clone(), nv);
            }
        }
        Self {
            terms,
            offset: self.offset.wrapping_mul(factor),
        }
    }

    /// 检查 `other` 是否恰好比 `self` 大 `delta` 字节且线性项完全一致
    fn is_consecutive(&self, other: &Self, delta: i64) -> bool {
        self.terms == other.terms && self.offset.checked_add(delta) == Some(other.offset)
    }
}

/// 基本块内仿射地址环境
struct AffineEnv {
    exprs: HashMap<usize, AffineExpr>,
    versions: HashMap<usize, usize>,
}

impl AffineEnv {
    fn new() -> Self {
        Self {
            exprs: HashMap::new(),
            versions: HashMap::new(),
        }
    }

    fn clear(&mut self) {
        self.exprs.clear();
        self.versions.clear();
    }

    fn eval(&self, op: &GirOperand) -> Option<AffineExpr> {
        match op {
            GirOperand::Imm(v) => Some(AffineExpr::constant(*v)),
            GirOperand::Param(p) => Some(AffineExpr::single(AddrTerm::Param(*p))),
            GirOperand::Reg(r) => {
                if let Some(e) = self.exprs.get(r) {
                    Some(e.clone())
                } else {
                    let ver = self.versions.get(r).copied().unwrap_or(0);
                    Some(AffineExpr::single(AddrTerm::Reg(*r, ver)))
                }
            }
            GirOperand::Label(_) => None,
        }
    }

    fn bump_version(&mut self, reg: usize) -> usize {
        let v = self.versions.entry(reg).or_insert(0);
        *v += 1;
        *v
    }

    fn update(&mut self, instr: &GirInstruction) {
        match instr {
            GirInstruction::Label { .. }
            | GirInstruction::BranchIf { .. }
            | GirInstruction::Jump { .. }
            | GirInstruction::Return => {
                self.clear();
            }
            GirInstruction::Move { dst, src } => {
                let val = self.eval(src);
                let ver = self.bump_version(*dst);
                let expr = val.unwrap_or_else(|| AffineExpr::single(AddrTerm::Reg(*dst, ver)));
                self.exprs.insert(*dst, expr);
            }
            GirInstruction::Add { dst, src1, src2, dtype } if !dtype.is_float() => {
                let val = match (self.eval(src1), self.eval(src2)) {
                    (Some(a), Some(b)) => Some(a.add(&b)),
                    _ => None,
                };
                let ver = self.bump_version(*dst);
                let expr = val.unwrap_or_else(|| AffineExpr::single(AddrTerm::Reg(*dst, ver)));
                self.exprs.insert(*dst, expr);
            }
            GirInstruction::Sub { dst, src1, src2, dtype } if !dtype.is_float() => {
                let val = match (self.eval(src1), self.eval(src2)) {
                    (Some(a), Some(b)) => Some(a.sub(&b)),
                    _ => None,
                };
                let ver = self.bump_version(*dst);
                let expr = val.unwrap_or_else(|| AffineExpr::single(AddrTerm::Reg(*dst, ver)));
                self.exprs.insert(*dst, expr);
            }
            GirInstruction::Mul { dst, src1, src2, dtype } if !dtype.is_float() => {
                let val = match (self.eval(src1), self.eval(src2)) {
                    (Some(a), Some(b)) => {
                        if let Some(c) = b.as_const() {
                            Some(a.scale(c))
                        } else if let Some(c) = a.as_const() {
                            Some(b.scale(c))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let ver = self.bump_version(*dst);
                let expr = val.unwrap_or_else(|| AffineExpr::single(AddrTerm::Reg(*dst, ver)));
                self.exprs.insert(*dst, expr);
            }
            _ => {
                for r in instr.defined_regs() {
                    let ver = self.bump_version(r);
                    self.exprs.insert(r, AffineExpr::single(AddrTerm::Reg(r, ver)));
                }
            }
        }
    }
}

fn is_pure_addr_arith(instr: &GirInstruction) -> bool {
    matches!(
        instr,
        GirInstruction::Move { .. }
            | GirInstruction::Add { .. }
            | GirInstruction::Sub { .. }
            | GirInstruction::Mul { .. }
    )
}

/// 向量化加载/存储 Pass — 通过仿射地址分解将连续 4/2 个 F32 加载/存储合并为 V4/V2
pub struct VectorizePass;

impl VectorizePass {
    pub fn new() -> Self {
        Self
    }

    pub fn optimize(&self, func: &mut GirFunction) {
        let instrs = std::mem::take(&mut func.instructions);
        let n = instrs.len();

        // 预计算每条指令执行前的仿射地址（针对 GlobalLoad / GlobalStore）
        let mut env = AffineEnv::new();
        let mut addr_exprs: Vec<Option<AffineExpr>> = vec![None; n];
        for (i, instr) in instrs.iter().enumerate() {
            match instr {
                GirInstruction::GlobalLoad { addr, .. }
                | GirInstruction::GlobalStore { addr, .. } => {
                    addr_exprs[i] = env.eval(addr);
                }
                _ => {}
            }
            env.update(instr);
        }

        let mut result: Vec<GirInstruction> = Vec::with_capacity(n);
        let mut i = 0;

        while i < n {
            // 尝试合并 GlobalLoad -> GlobalLoadV4 (允许中间夹杂纯地址计算)
            if let GirInstruction::GlobalLoad { dst: d0, addr: a0, dtype: GirDType::F32 } = &instrs[i] {
                if let Some(ref e0) = addr_exprs[i] {
                    if let Some((end_idx, intervening)) =
                        Self::match_vector_loads(&instrs, &addr_exprs, i, *d0, a0, e0, 4)
                    {
                        result.push(GirInstruction::GlobalLoadV4 {
                            dst_base: *d0,
                            addr: a0.clone(),
                            dtype: GirDType::F32,
                        });
                        result.extend(intervening);
                        i = end_idx + 1;
                        continue;
                    }
                    if let Some((end_idx, intervening)) =
                        Self::match_vector_loads(&instrs, &addr_exprs, i, *d0, a0, e0, 2)
                    {
                        result.push(GirInstruction::GlobalLoadV2 {
                            dst_base: *d0,
                            addr: a0.clone(),
                            dtype: GirDType::F32,
                        });
                        result.extend(intervening);
                        i = end_idx + 1;
                        continue;
                    }
                }
            }

            // 尝试合并 GlobalStore -> GlobalStoreV4 / GlobalStoreV2
            if let GirInstruction::GlobalStore {
                addr: a0,
                src: GirOperand::Reg(s0),
                dtype: GirDType::F32,
            } = &instrs[i]
            {
                if let Some(ref e0) = addr_exprs[i] {
                    if let Some((end_idx, intervening)) =
                        Self::match_vector_stores(&instrs, &addr_exprs, i, *s0, a0, e0, 4)
                    {
                        result.extend(intervening);
                        result.push(GirInstruction::GlobalStoreV4 {
                            addr: a0.clone(),
                            src_base: *s0,
                            dtype: GirDType::F32,
                        });
                        i = end_idx + 1;
                        continue;
                    }
                    if let Some((end_idx, intervening)) =
                        Self::match_vector_stores(&instrs, &addr_exprs, i, *s0, a0, e0, 2)
                    {
                        result.extend(intervening);
                        result.push(GirInstruction::GlobalStoreV2 {
                            addr: a0.clone(),
                            src_base: *s0,
                            dtype: GirDType::F32,
                        });
                        i = end_idx + 1;
                        continue;
                    }
                }
            }

            result.push(instrs[i].clone());
            i += 1;
        }

        func.instructions = result;
    }

    /// 从位置 `start` 开始向前匹配 `width` (4 或 2) 个连续的 F32 GlobalLoad
    /// 中间仅允许纯地址算术指令，且不得读取尚未加载的 dst 寄存器，也不得覆写 a0
    fn match_vector_loads(
        instrs: &[GirInstruction],
        addr_exprs: &[Option<AffineExpr>],
        start: usize,
        d0: usize,
        a0: &GirOperand,
        e0: &AffineExpr,
        width: usize,
    ) -> Option<(usize, Vec<GirInstruction>)> {
        let mut matched = 1usize;
        let mut intervening: Vec<GirInstruction> = Vec::new();
        let mut j = start + 1;
        let a0_reg = match a0 {
            GirOperand::Reg(r) => Some(*r),
            _ => None,
        };

        while j < instrs.len() && matched < width {
            match &instrs[j] {
                GirInstruction::GlobalLoad {
                    dst,
                    dtype: GirDType::F32,
                    ..
                } => {
                    let expected_dst = d0 + matched;
                    let expected_delta = (matched as i64) * 4;
                    if *dst == expected_dst {
                        if let Some(ref ej) = addr_exprs[j] {
                            if e0.is_consecutive(ej, expected_delta) {
                                matched += 1;
                                if matched == width {
                                    return Some((j, intervening));
                                }
                                j += 1;
                                continue;
                            }
                        }
                    }
                    return None;
                }
                other if is_pure_addr_arith(other) => {
                    // 纯地址计算不可读取 d0..d0+width，也不可覆写 d0..d0+width 或 a0
                    let uses_dst = other
                        .used_regs()
                        .iter()
                        .any(|&r| r >= d0 && r < d0 + width);
                    let writes_dst_or_a0 = other.defined_regs().iter().any(|&r| {
                        (r >= d0 && r < d0 + width) || a0_reg == Some(r)
                    });
                    if uses_dst || writes_dst_or_a0 {
                        return None;
                    }
                    intervening.push(other.clone());
                    j += 1;
                }
                _ => return None,
            }
        }
        None
    }

    /// 从位置 `start` 开始向前匹配 `width` (4 或 2) 个连续的 F32 GlobalStore
    fn match_vector_stores(
        instrs: &[GirInstruction],
        addr_exprs: &[Option<AffineExpr>],
        start: usize,
        s0: usize,
        a0: &GirOperand,
        e0: &AffineExpr,
        width: usize,
    ) -> Option<(usize, Vec<GirInstruction>)> {
        let mut matched = 1usize;
        let mut intervening: Vec<GirInstruction> = Vec::new();
        let mut j = start + 1;
        let a0_reg = match a0 {
            GirOperand::Reg(r) => Some(*r),
            _ => None,
        };

        while j < instrs.len() && matched < width {
            match &instrs[j] {
                GirInstruction::GlobalStore {
                    src: GirOperand::Reg(sj),
                    dtype: GirDType::F32,
                    ..
                } => {
                    let expected_src = s0 + matched;
                    let expected_delta = (matched as i64) * 4;
                    if *sj == expected_src {
                        if let Some(ref ej) = addr_exprs[j] {
                            if e0.is_consecutive(ej, expected_delta) {
                                matched += 1;
                                if matched == width {
                                    return Some((j, intervening));
                                }
                                j += 1;
                                continue;
                            }
                        }
                    }
                    return None;
                }
                other if is_pure_addr_arith(other) => {
                    // 中间纯指令不可覆写 a0 或 s0..s0+width（因为 store 移到了最后执行）
                    let clobbers = other.defined_regs().iter().any(|&r| {
                        (r >= s0 && r < s0 + width) || a0_reg == Some(r)
                    });
                    if clobbers {
                        return None;
                    }
                    intervening.push(other.clone());
                    j += 1;
                }
                _ => return None,
            }
        }
        None
    }
}

impl Default for VectorizePass {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================
// 2. 循环展开 Pass（唯一 Label + 保留退出检查与归纳变量推进）
// ============================================================

/// 循环展开 Pass — 识别自然循环并将循环体展开 `factor` 份，为每份生成全新唯一 Label ID
pub struct LoopUnroller {
    factor: usize,
}

impl LoopUnroller {
    pub fn new(factor: usize) -> Self {
        Self { factor }
    }

    pub fn unroll(&self, func: &mut GirFunction) {
        if self.factor <= 1 {
            return;
        }
        func.sync_alloc_counters();

        let instrs = std::mem::take(&mut func.instructions);

        let mut label_pos: HashMap<usize, usize> = HashMap::new();
        for (i, instr) in instrs.iter().enumerate() {
            if let GirInstruction::Label { id } = instr {
                label_pos.insert(*id, i);
            }
        }

        // 查找所有自然回边 (jump_pos, loop_start, head_label_id)
        let mut back_edges: Vec<(usize, usize, usize)> = Vec::new();
        for (i, instr) in instrs.iter().enumerate() {
            if let GirInstruction::Jump { target } = instr {
                if let Some(&lp) = label_pos.get(target) {
                    if lp < i {
                        back_edges.push((i, lp, *target));
                    }
                }
            }
        }

        if back_edges.is_empty() {
            func.instructions = instrs;
            return;
        }

        // 筛选单入口循环（外部不跳入循环内部标签）
        let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
        for &(jump_pos, loop_start, head_label) in &back_edges {
            if jump_pos <= loop_start + 1 {
                continue;
            }
            let internal_labels: HashSet<usize> = instrs[loop_start + 1..jump_pos]
                .iter()
                .filter_map(|ins| match ins {
                    GirInstruction::Label { id } => Some(*id),
                    _ => None,
                })
                .collect();

            // 检查循环外部是否有跳转进入 internal_labels
            let external_entry = instrs.iter().enumerate().any(|(idx, ins)| {
                if idx >= loop_start && idx <= jump_pos {
                    return false;
                }
                match ins {
                    GirInstruction::Jump { target } => internal_labels.contains(target),
                    GirInstruction::BranchIf {
                        then_label,
                        else_label,
                        ..
                    } => {
                        internal_labels.contains(then_label)
                            || internal_labels.contains(else_label)
                    }
                    _ => false,
                }
            });
            if !external_entry {
                candidates.push((jump_pos, loop_start, head_label));
            }
        }

        if candidates.is_empty() {
            func.instructions = instrs;
            return;
        }

        // 优先选择最内层（体量最小且不含内嵌回边）的循环；若都嵌套则选最长的
        let chosen = candidates
            .iter()
            .filter(|&&(jp, lp, _)| {
                !candidates
                    .iter()
                    .any(|&(jp2, lp2, _)| lp2 > lp && jp2 < jp)
            })
            .max_by_key(|&&(jp, lp, _)| jp - lp)
            .copied()
            .unwrap_or_else(|| {
                *candidates.iter().max_by_key(|&&(jp, lp, _)| jp - lp).unwrap()
            });

        let (jump_pos, loop_start, head_label) = chosen;
        let body = &instrs[loop_start + 1..jump_pos];

        // 收集循环体内部定义的所有 Label ID（不含循环头 head_label）
        let internal_labels: Vec<usize> = body
            .iter()
            .filter_map(|ins| match ins {
                GirInstruction::Label { id } => Some(*id),
                _ => None,
            })
            .collect();

        // 检查循环体内是否有直接跳回 head_label 的 continue 边
        let has_internal_head_jump = body.iter().any(|ins| match ins {
            GirInstruction::Jump { target } => *target == head_label,
            GirInstruction::BranchIf {
                then_label,
                else_label,
                ..
            } => *then_label == head_label || *else_label == head_label,
            _ => false,
        });

        let mut result: Vec<GirInstruction> = Vec::with_capacity(instrs.len() + body.len() * self.factor);

        // 循环前指令 + 循环头 Label（仅发射一次！）
        result.extend_from_slice(&instrs[..=loop_start]);

        // 展开 factor 份循环体，每份分配全新唯一内部 Label
        for copy_idx in 0..self.factor {
            let mut label_remap: HashMap<usize, usize> = HashMap::new();
            if copy_idx > 0 {
                for &lid in &internal_labels {
                    label_remap.insert(lid, func.alloc_label());
                }
            }
            let next_copy_label = if copy_idx + 1 < self.factor && has_internal_head_jump {
                let nl = func.alloc_label();
                label_remap.insert(head_label, nl);
                Some(nl)
            } else {
                None
            };

            for ins in body {
                let mut cloned = ins.clone();
                if !label_remap.is_empty() {
                    cloned.remap_labels_with(|l| *label_remap.get(&l).unwrap_or(&l));
                }
                result.push(cloned);
            }

            if let Some(nl) = next_copy_label {
                result.push(GirInstruction::Label { id: nl });
            }
        }

        // 回边 + 循环后指令
        result.push(instrs[jump_pos].clone());
        result.extend_from_slice(&instrs[jump_pos + 1..]);

        func.instructions = result;
    }
}

// ============================================================
// 3. 软件流水线 Pass（真实双缓冲：Prologue / Pipelined Kernel / Epilogue）
// ============================================================

/// 软件流水线 Pass — 双缓冲隐藏全局内存加载延迟
///
/// 对单主体结构化循环：
///   Label(L_head): cmp; BranchIf(cmp, L_body, L_exit)
///   Label(L_body): [load_stage] [compute_stage] [iv += step] Jump(L_head)
///
/// 变换为：
///   Prologue:  load(iter 0 -> cur_buf); cur_iv = iv; iv += step; Jump(L_pipe_head)
///   Kernel:    if iv < bound { load(next iter -> next_buf); compute(cur_buf, cur_iv); cur_buf = next_buf; cur_iv = iv; iv += step; Jump(L_pipe_head) }
///   Epilogue:  compute(cur_buf, cur_iv); Jump(L_exit)
pub struct SoftwarePipelinePass;

impl SoftwarePipelinePass {
    pub fn new() -> Self {
        Self
    }

    pub fn optimize(&self, func: &mut GirFunction) {
        func.sync_alloc_counters();
        let instrs = std::mem::take(&mut func.instructions);

        let mut label_pos: HashMap<usize, usize> = HashMap::new();
        for (i, instr) in instrs.iter().enumerate() {
            if let GirInstruction::Label { id } = instr {
                label_pos.insert(*id, i);
            }
        }

        // 查找符合安全前置条件的循环
        for (jump_pos, instr) in instrs.iter().enumerate() {
            let GirInstruction::Jump { target: head_label } = instr else {
                continue;
            };
            let Some(&head_pos) = label_pos.get(head_label) else {
                continue;
            };
            if head_pos >= jump_pos || jump_pos - head_pos < 6 {
                continue;
            }

            // 在循环头寻找条件分支: BranchIf { cond, then_label: body_label, else_label: exit_label }
            let branch_rel = instrs[head_pos + 1..jump_pos]
                .iter()
                .position(|ins| matches!(ins, GirInstruction::BranchIf { .. }));
            let Some(branch_rel) = branch_rel else {
                continue;
            };
            let branch_pos = head_pos + 1 + branch_rel;

            let GirInstruction::BranchIf {
                cond: _,
                then_label: body_label,
                else_label: exit_label,
            } = &instrs[branch_pos]
            else {
                continue;
            };
            let body_label = *body_label;
            let exit_label = *exit_label;

            // 要求 body_label 紧跟 BranchIf，且 exit_label 在循环外
            let body_label_pos = branch_pos + 1;
            if body_label_pos >= jump_pos {
                continue;
            }
            if !matches!(instrs[body_label_pos], GirInstruction::Label { id } if id == body_label) {
                continue;
            }
            if let Some(&ep) = label_pos.get(&exit_label) {
                if ep >= head_pos && ep <= jump_pos {
                    continue;
                }
            } else {
                continue;
            }

            // 检查循环体内部无控制流/屏障，且最后一条指令是归纳变量更新 iv = Add(iv, Imm(step))
            let body_instrs = &instrs[body_label_pos + 1..jump_pos];
            if body_instrs.len() < 3 {
                continue;
            }
            let has_inner_cf = body_instrs.iter().any(|ins| {
                matches!(
                    ins,
                    GirInstruction::Label { .. }
                        | GirInstruction::BranchIf { .. }
                        | GirInstruction::Jump { .. }
                        | GirInstruction::Barrier
                        | GirInstruction::Return
                )
            });
            if has_inner_cf {
                continue;
            }

            let iv_update = body_instrs.last().unwrap();
            let (iv_reg, _step_imm) = match iv_update {
                GirInstruction::Add {
                    dst,
                    src1: GirOperand::Reg(s1),
                    src2: GirOperand::Imm(step),
                    dtype,
                } if *dst == *s1 && !dtype.is_float() => (*dst, *step),
                _ => continue,
            };

            let core_body = &body_instrs[..body_instrs.len() - 1];

            // 找到最后一个 GlobalLoad/GlobalLoadV4/GlobalLoadV2 作为 load_stage 终点
            let last_load_idx = core_body.iter().rposition(|ins| {
                matches!(
                    ins,
                    GirInstruction::GlobalLoad { .. }
                        | GirInstruction::GlobalLoadV4 { .. }
                        | GirInstruction::GlobalLoadV2 { .. }
                )
            });
            let Some(last_load_idx) = last_load_idx else {
                continue;
            };
            let load_stage = &core_body[..=last_load_idx];
            let compute_stage = &core_body[last_load_idx + 1..];
            if compute_stage.is_empty() {
                continue;
            }

            // 要求 load_stage 不含 Store，且 compute_stage 含算术/存储指令
            let load_has_store = load_stage.iter().any(|ins| {
                matches!(
                    ins,
                    GirInstruction::GlobalStore { .. }
                        | GirInstruction::GlobalStoreV4 { .. }
                        | GirInstruction::GlobalStoreV2 { .. }
                        | GirInstruction::SharedStore { .. }
                        | GirInstruction::MaskedGlobalStore { .. }
                )
            });
            if load_has_store {
                continue;
            }

            // 安全检查：compute_stage 不得覆写 iv_reg 或 load_stage 读取的任何循环不变量寄存器
            let load_defs: HashSet<usize> = load_stage
                .iter()
                .flat_map(|ins| ins.defined_regs())
                .collect();
            let load_external_uses: HashSet<usize> = load_stage
                .iter()
                .flat_map(|ins| ins.used_regs())
                .filter(|r| !load_defs.contains(r))
                .collect();
            let compute_defs: HashSet<usize> = compute_stage
                .iter()
                .flat_map(|ins| ins.defined_regs())
                .collect();
            if compute_defs.contains(&iv_reg)
                || compute_defs.iter().any(|r| load_external_uses.contains(r))
                || load_defs.contains(&iv_reg)
            {
                continue;
            }

            // 找出 load_stage 定义且在 compute_stage 中使用的寄存器（需要双缓冲的值）
            let compute_uses: HashSet<usize> = compute_stage
                .iter()
                .flat_map(|ins| ins.used_regs())
                .collect();
            let mut handed_off_regs: Vec<usize> = load_defs
                .iter()
                .copied()
                .filter(|r| compute_uses.contains(r))
                .collect();
            handed_off_regs.sort_unstable();
            if handed_off_regs.is_empty() {
                continue;
            }

            // 为预取阶段（steady-state 中的 next_load）分配全新不冲突寄存器
            let mut prefetch_remap: HashMap<usize, usize> = HashMap::new();
            for ins in load_stage {
                match ins {
                    GirInstruction::GlobalLoadV4 { dst_base, .. } => {
                        let base = func.alloc_regs(4);
                        for k in 0..4 {
                            prefetch_remap.insert(*dst_base + k, base + k);
                        }
                    }
                    GirInstruction::GlobalLoadV2 { dst_base, .. } => {
                        let base = func.alloc_regs(2);
                        for k in 0..2 {
                            prefetch_remap.insert(*dst_base + k, base + k);
                        }
                    }
                    _ => {
                        for d in ins.defined_regs() {
                            prefetch_remap.entry(d).or_insert_with(|| func.alloc_reg());
                        }
                    }
                }
            }

            // 若 compute_stage 读取了 iv_reg，保存当前迭代的 cur_iv
            let compute_uses_iv = compute_uses.contains(&iv_reg);
            let cur_iv_reg = if compute_uses_iv {
                Some(func.alloc_reg())
            } else {
                None
            };

            // 准备循环头条件计算（克隆并重映射其内部定义的临时寄存器）
            let header_cmp = &instrs[head_pos + 1..branch_pos];
            let mut hdr2_remap: HashMap<usize, usize> = HashMap::new();
            for ins in header_cmp {
                for d in ins.defined_regs() {
                    hdr2_remap.entry(d).or_insert_with(|| func.alloc_reg());
                }
            }

            let pipe_head = func.alloc_label();
            let pipe_body = func.alloc_label();
            let epilogue_label = func.alloc_label();

            // 构造 compute_stage（若使用了 iv_reg 则重映射为 cur_iv_reg）
            let make_compute = || -> Vec<GirInstruction> {
                compute_stage
                    .iter()
                    .map(|ins| {
                        let mut c = ins.clone();
                        if let Some(civ) = cur_iv_reg {
                            c.remap_src_regs_with(|r| if r == iv_reg { civ } else { r });
                        }
                        c
                    })
                    .collect()
            };

            let mut result: Vec<GirInstruction> = Vec::with_capacity(instrs.len() * 2);

            // 1. 循环前指令
            result.extend_from_slice(&instrs[..head_pos]);

            // 2. Prologue：检查首轮条件 -> 加载第 0 轮 -> 推进 iv -> 跳入 pipe_head
            result.push(GirInstruction::Label { id: *head_label });
            result.extend_from_slice(header_cmp);
            result.push(instrs[branch_pos].clone()); // BranchIf(cond, body_label, exit_label)
            result.push(GirInstruction::Label { id: body_label });
            result.extend_from_slice(load_stage);
            if let Some(civ) = cur_iv_reg {
                result.push(GirInstruction::Move {
                    dst: civ,
                    src: GirOperand::Reg(iv_reg),
                });
            }
            result.push(iv_update.clone());
            result.push(GirInstruction::Jump { target: pipe_head });

            // 3. Steady-state 流水线循环头
            result.push(GirInstruction::Label { id: pipe_head });
            for ins in header_cmp {
                let mut cloned = ins.clone();
                cloned.remap_regs_with(|r| *hdr2_remap.get(&r).unwrap_or(&r));
                result.push(cloned);
            }
            let mut pipe_branch = instrs[branch_pos].clone();
            pipe_branch.remap_regs_with(|r| *hdr2_remap.get(&r).unwrap_or(&r));
            pipe_branch.remap_labels_with(|l| {
                if l == body_label {
                    pipe_body
                } else if l == exit_label {
                    epilogue_label
                } else {
                    l
                }
            });
            result.push(pipe_branch);

            // 4. Steady-state 流水线体：预取下一轮到双缓冲 -> 计算当前轮 -> 轮换缓冲 -> 推进 iv
            result.push(GirInstruction::Label { id: pipe_body });
            for ins in load_stage {
                let mut cloned = ins.clone();
                cloned.remap_regs_with(|r| *prefetch_remap.get(&r).unwrap_or(&r));
                result.push(cloned);
            }
            result.extend(make_compute());
            for &buf_reg in &handed_off_regs {
                let next_reg = prefetch_remap[&buf_reg];
                result.push(GirInstruction::Move {
                    dst: buf_reg,
                    src: GirOperand::Reg(next_reg),
                });
            }
            if let Some(civ) = cur_iv_reg {
                result.push(GirInstruction::Move {
                    dst: civ,
                    src: GirOperand::Reg(iv_reg),
                });
            }
            result.push(iv_update.clone());
            result.push(GirInstruction::Jump { target: pipe_head });

            // 5. Epilogue：排空最后一轮计算并跳至 exit_label
            result.push(GirInstruction::Label { id: epilogue_label });
            result.extend(make_compute());
            result.push(GirInstruction::Jump { target: exit_label });

            // 6. 循环后指令
            result.extend_from_slice(&instrs[jump_pos + 1..]);

            func.instructions = result;
            return;
        }

        // 未找到可安全流水线化的循环，原样保留
        func.instructions = instrs;
    }
}

impl Default for SoftwarePipelinePass {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================
// 4. 公共子表达式消除 (CSE) Pass（基本块边界 + 内存失效 + 读依赖失效）
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CseExprKind {
    Pure,
    GlobalLoad,
    SharedLoad,
}

#[derive(Debug, Clone)]
struct CseEntry {
    dst: usize,
    used_regs: Vec<usize>,
    kind: CseExprKind,
}

/// CSE Pass — 基本块内健全公共子表达式消除
pub struct CsePass;

impl CsePass {
    pub fn new() -> Self {
        Self
    }

    pub fn optimize(&self, func: &mut GirFunction) {
        let instrs = std::mem::take(&mut func.instructions);
        if instrs.is_empty() {
            return;
        }

        let (blocks, _) = build_gir_cfg(&instrs);

        // 统计每个寄存器在哪些基本块中被读取（用于判断能否彻底删除定义还是替换为 Move）
        let mut reg_read_blocks: HashMap<usize, HashSet<usize>> = HashMap::new();
        for (bi, blk) in blocks.iter().enumerate() {
            for i in blk.start..blk.end {
                for r in instrs[i].used_regs() {
                    reg_read_blocks.entry(r).or_default().insert(bi);
                }
            }
        }

        let mut result: Vec<GirInstruction> = Vec::with_capacity(instrs.len());

        for (bi, blk) in blocks.iter().enumerate() {
            let block_slice = &instrs[blk.start..blk.end];
            let blen = block_slice.len();

            // 预计算本基本块内每个寄存器每次定义的位置，判断 existing_dst 后续是否被覆写
            let mut reg_def_positions: HashMap<usize, Vec<usize>> = HashMap::new();
            for (local_i, ins) in block_slice.iter().enumerate() {
                for d in ins.defined_regs() {
                    reg_def_positions.entry(d).or_default().push(local_i);
                }
            }

            let mut expr_map: HashMap<String, CseEntry> = HashMap::new();
            let mut reg_remap: HashMap<usize, usize> = HashMap::new();

            for (local_i, orig_instr) in block_slice.iter().enumerate() {
                let mut instr = orig_instr.clone();

                // 遇到控制流边界/Label 清空表（基本块首尾保护）
                if matches!(instr, GirInstruction::Label { .. }) {
                    expr_map.clear();
                    reg_remap.clear();
                    result.push(instr);
                    continue;
                }

                // 1. 先对源操作数应用当前基本块内的寄存器重映射
                if !reg_remap.is_empty() {
                    instr.remap_src_regs_with(|r| *reg_remap.get(&r).unwrap_or(&r));
                }

                // 2. 尝试匹配可 CSE 的表达式
                let mut replaced_by_move = false;
                if let Some((key, kind, dst)) = self.expr_key(&instr) {
                    if let Some(existing) = expr_map.get(&key).cloned() {
                        // 检查是否可安全彻底删除指令并重映射 dst -> existing.dst：
                        // (a) dst 未在其他基本块中被使用
                        // (b) existing.dst 在本基本块后续位置不再被覆写
                        // (c) dst != existing.dst
                        let used_elsewhere = reg_read_blocks
                            .get(&dst)
                            .map(|bs| bs.iter().any(|&b| b != bi))
                            .unwrap_or(false);
                        let existing_overwritten_later = reg_def_positions
                            .get(&existing.dst)
                            .map(|ps| ps.iter().any(|&p| p > local_i))
                            .unwrap_or(false);

                        if !used_elsewhere && !existing_overwritten_later && dst != existing.dst {
                            // 彻底消除重复指令，记录重映射并清理依赖旧 dst 的缓存条目
                            Self::invalidate_defined_reg(&mut expr_map, &mut reg_remap, dst);
                            reg_remap.insert(dst, existing.dst);
                            continue;
                        } else {
                            // 替换为轻量 Move（消除冗余计算/访存，同时保持跨块或后续覆写安全）
                            instr = GirInstruction::Move {
                                dst,
                                src: GirOperand::Reg(existing.dst),
                            };
                            replaced_by_move = true;
                        }
                    } else {
                        let used_regs = instr.used_regs();
                        // 若是自更新（如 r1 = r1 + 1），覆写自身后表达式不再等价于 dst
                        let self_update = used_regs.contains(&dst);
                        // 失效所有受 dst 覆写影响的旧条目
                        Self::invalidate_defined_reg(&mut expr_map, &mut reg_remap, dst);
                        if !self_update {
                            expr_map.insert(
                                key,
                                CseEntry {
                                    dst,
                                    used_regs,
                                    kind,
                                },
                            );
                        }
                        result.push(instr);
                        continue;
                    }
                }

                // 3. 内存写入 / 屏障失效规则
                match &instr {
                    GirInstruction::GlobalStore { .. }
                    | GirInstruction::GlobalStoreV4 { .. }
                    | GirInstruction::GlobalStoreV2 { .. }
                    | GirInstruction::MaskedGlobalStore { .. }
                    | GirInstruction::TileStore { .. } => {
                        expr_map.retain(|_, e| e.kind != CseExprKind::GlobalLoad);
                    }
                    GirInstruction::SharedStore { .. }
                    | GirInstruction::TileZeros { .. }
                    | GirInstruction::TileLoad { .. }
                    | GirInstruction::TileMatmul { .. } => {
                        expr_map.retain(|_, e| e.kind != CseExprKind::SharedLoad);
                    }
                    GirInstruction::Barrier => {
                        expr_map.retain(|_, e| e.kind == CseExprKind::Pure);
                    }
                    _ => {}
                }

                // 4. 所有被本指令覆写的寄存器必须同时失效：
                //    - 写入 dst 的条目
                //    - 读取 dst 作为操作数的条目！
                //    - reg_remap 中以 dst 为键或为值的条目
                for d in instr.defined_regs() {
                    Self::invalidate_defined_reg(&mut expr_map, &mut reg_remap, d);
                }

                // 控制流终结指令在末尾清空表
                let is_term = matches!(
                    instr,
                    GirInstruction::BranchIf { .. }
                        | GirInstruction::Jump { .. }
                        | GirInstruction::Return
                );
                result.push(instr);
                let _ = replaced_by_move;
                if is_term || local_i + 1 == blen {
                    expr_map.clear();
                    reg_remap.clear();
                }
            }
        }

        func.instructions = result;
    }

    /// 当寄存器 `d` 被重新定义时，失效所有写入或读取 `d` 的缓存条目和重映射
    fn invalidate_defined_reg(
        expr_map: &mut HashMap<String, CseEntry>,
        reg_remap: &mut HashMap<usize, usize>,
        d: usize,
    ) {
        reg_remap.retain(|&k, &mut v| k != d && v != d);
        expr_map.retain(|_, entry| entry.dst != d && !entry.used_regs.contains(&d));
    }

    /// 为标量纯计算或可缓存访存生成表达式 key
    fn expr_key(&self, instr: &GirInstruction) -> Option<(String, CseExprKind, usize)> {
        match instr {
            GirInstruction::Add { dst, src1, src2, dtype } => Some((
                format!("Add({:?},{:?},{:?})", src1, src2, dtype),
                CseExprKind::Pure,
                *dst,
            )),
            GirInstruction::Sub { dst, src1, src2, dtype } => Some((
                format!("Sub({:?},{:?},{:?})", src1, src2, dtype),
                CseExprKind::Pure,
                *dst,
            )),
            GirInstruction::Mul { dst, src1, src2, dtype } => Some((
                format!("Mul({:?},{:?},{:?})", src1, src2, dtype),
                CseExprKind::Pure,
                *dst,
            )),
            GirInstruction::Div { dst, src1, src2, dtype } => Some((
                format!("Div({:?},{:?},{:?})", src1, src2, dtype),
                CseExprKind::Pure,
                *dst,
            )),
            GirInstruction::GlobalLoad { dst, addr, dtype } => Some((
                format!("GLoad({:?},{:?})", addr, dtype),
                CseExprKind::GlobalLoad,
                *dst,
            )),
            GirInstruction::SharedLoad { dst, addr, dtype } => Some((
                format!("SLoad({:?},{:?})", addr, dtype),
                CseExprKind::SharedLoad,
                *dst,
            )),
            _ => None,
        }
    }
}

impl Default for CsePass {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================
// 5. 死代码消除 (DCE) Pass（迭代后向 CFG 活跃变量分析）
// ============================================================

/// DCE Pass — 基于 CFG 迭代后向活跃分析的健全死代码消除
///
/// 正确保留循环回边活跃的归纳变量/累加器更新，以及 `GlobalStoreV4`/`GlobalStoreV2` 全部源寄存器。
pub struct DcePass;

impl DcePass {
    pub fn new() -> Self {
        Self
    }

    pub fn optimize(&self, func: &mut GirFunction) {
        let instrs = std::mem::take(&mut func.instructions);
        if instrs.is_empty() {
            return;
        }

        let (blocks, _) = build_gir_cfg(&instrs);
        let num_blocks = blocks.len();

        let mut live_in: Vec<HashSet<usize>> = vec![HashSet::new(); num_blocks];
        let mut kept: Vec<bool> = vec![true; instrs.len()];

        // 迭代后向活跃分析至不动点
        let mut changed = true;
        while changed {
            changed = false;
            for bi in (0..num_blocks).rev() {
                let blk = &blocks[bi];
                let mut live: HashSet<usize> = HashSet::new();
                for &succ in &blk.succs {
                    live.extend(&live_in[succ]);
                }

                for i in (blk.start..blk.end).rev() {
                    let instr = &instrs[i];
                    let defs = instr.defined_regs();
                    let side_effect = self.has_side_effect(instr);

                    let is_live_instr = side_effect
                        || defs.is_empty()
                        || defs.iter().any(|d| live.contains(d));

                    if kept[i] != is_live_instr {
                        kept[i] = is_live_instr;
                        changed = true;
                    }

                    if is_live_instr {
                        for d in &defs {
                            live.remove(d);
                        }
                        for u in instr.used_regs() {
                            live.insert(u);
                        }
                        // Mma 读取累加器 4 个寄存器（dst..dst+4）
                        if let GirInstruction::Mma { dst, .. } = instr {
                            for k in 0..4 {
                                live.insert(*dst + k);
                            }
                        }
                    }
                }

                if live != live_in[bi] {
                    live_in[bi] = live;
                    changed = true;
                }
            }
        }

        func.instructions = instrs
            .into_iter()
            .zip(kept.into_iter())
            .filter_map(|(instr, keep)| if keep { Some(instr) } else { None })
            .collect();
    }

    fn has_side_effect(&self, instr: &GirInstruction) -> bool {
        matches!(
            instr,
            GirInstruction::GlobalStore { .. }
                | GirInstruction::GlobalStoreV4 { .. }
                | GirInstruction::GlobalStoreV2 { .. }
                | GirInstruction::SharedStore { .. }
                | GirInstruction::MaskedGlobalStore { .. }
                | GirInstruction::TileStore { .. }
                | GirInstruction::TileZeros { .. }
                | GirInstruction::TileLoad { .. }
                | GirInstruction::TileMatmul { .. }
                | GirInstruction::SharedAlloc { .. }
                | GirInstruction::Barrier
                | GirInstruction::Return
                | GirInstruction::Label { .. }
                | GirInstruction::BranchIf { .. }
                | GirInstruction::Jump { .. }
        )
    }
}

impl Default for DcePass {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================
// 辅助函数
// ============================================================

/// 自动 Grid/Block 配置
pub fn auto_config(tile_m: usize, tile_n: usize, m: usize, n: usize) -> (usize, usize, usize) {
    let blocks_m = (m + tile_m - 1) / tile_m;
    let blocks_n = (n + tile_n - 1) / tile_n;
    (blocks_m * blocks_n, 1, 1)
}

/// 根据寄存器使用量估算最优 block 大小
pub fn estimate_block_size(num_regs: usize, shared_mem: usize) -> usize {
    let max_threads_by_regs = if num_regs > 0 { 65536 / num_regs.max(1) } else { 1024 };
    let max_threads_by_smem = if shared_mem > 0 { 48 * 1024 / shared_mem.max(1) * 256 } else { 1024 };
    let max_threads = max_threads_by_regs.min(max_threads_by_smem).min(1024);
    let aligned = (max_threads / 32) * 32;
    if aligned >= 256 { 256 } else if aligned >= 128 { 128 } else if aligned >= 64 { 64 } else { 32 }
}
