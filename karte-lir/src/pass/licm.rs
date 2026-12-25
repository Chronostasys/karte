//! 循环不变代码外提 Pass (`licm` — Loop-Invariant Code Motion)
//!
//! 在 `Memory2RegPass` + `CopyPropagation` + `SsaDeadCodeElimination` 之后、
//! `PhiEliminationPass` 之前（纯 SSA 形式下）运行：
//! 1. 基于 `ControlFlowGraph` 与 `DominanceInfo::compute` 识别自然循环（回边 `latch -> header` 且 `header` 支配 `latch`）；
//! 2. 按循环体规模从小到大（由内层到外层）迭代处理拥有唯一专用前驱块（preheader）的自然循环；
//! 3. 将纯无陷阱循环不变计算（整数/浮点算术、位运算、转换、比较置位、`StructFieldAddr`、`LoadGlobal` 等，
//!    严格排除会除零陷阱的整数 `Div`/`Mod`）外提至 preheader；
//! 4. 当循环体内完全无内存写入或内存破坏指令（`!writes_memory && !clobbers_memory`）时，
//!    将循环头中或基址在循环入口前已证实合法（`Alloc` 或在支配 preheader 的块中已被解引用）的
//!    只读循环不变 `Load64`/`Load32`/`Load8`/`StructFieldLoad` 一并外提至 preheader。
//!
//! 复杂度：单轮 O(N + L·B)，最多迭代 4 轮（覆盖 4 层嵌套循环外提），绝不修改 Phi 标签。

use super::analysis::{ControlFlowAnalysis, ControlFlowGraph};
use super::instruction_info;
use super::instruction_transformer::IndexInstructionTransformer;
use super::ssa_construction::DominanceInfo;
use super::{AnalysisManager, AnalysisPass, FunctionPass, PassResult};
use crate::{Instruction, LirFunction, Operand, Register};
use log::{debug, info};
use std::collections::{HashMap, HashSet};

/// 最大迭代轮次（支持多层嵌套循环由内向外逐层外提）
const MAX_LICM_ROUNDS: usize = 4;

/// 循环不变代码外提 Pass
#[derive(Debug, Default)]
pub struct LicmPass;

#[derive(Debug)]
struct NaturalLoop {
    header: usize,
    preheader: usize,
    body: HashSet<usize>,
}

impl LicmPass {
    pub fn new() -> Self {
        Self
    }

    /// 识别当前 CFG 中所有拥有唯一专用 preheader 的自然循环（按循环体大小升序排列）
    fn find_natural_loops(
        cfg: &ControlFlowGraph,
        dom: &DominanceInfo,
    ) -> Vec<NaturalLoop> {
        let mut block_preds: HashMap<usize, &[usize]> = HashMap::with_capacity(cfg.nodes.len());
        let mut block_succs: HashMap<usize, &[usize]> = HashMap::with_capacity(cfg.nodes.len());
        for node in &cfg.nodes {
            block_preds.insert(node.block_id, &node.predecessors);
            block_succs.insert(node.block_id, &node.successors);
        }

        // 收集所有回边：latch -> header，其中 header 支配 latch
        let mut header_latches: HashMap<usize, Vec<usize>> = HashMap::new();
        for node in &cfg.nodes {
            let latch = node.block_id;
            if !dom.dominators.contains_key(&latch) {
                continue;
            }
            for &succ in &node.successors {
                if dom.dominates(succ, latch) {
                    header_latches.entry(succ).or_default().push(latch);
                }
            }
        }

        let mut loops = Vec::new();
        let mut headers: Vec<usize> = header_latches.keys().copied().collect();
        headers.sort_unstable();

        for header in headers {
            let latches = &header_latches[&header];
            // 反向 DFS 收集自然循环体
            let mut body: HashSet<usize> = HashSet::new();
            body.insert(header);
            let mut stack: Vec<usize> = Vec::new();
            for &latch in latches {
                if body.insert(latch) {
                    stack.push(latch);
                }
            }
            while let Some(b) = stack.pop() {
                if let Some(preds) = block_preds.get(&b) {
                    for &p in *preds {
                        if dom.dominators.contains_key(&p) && body.insert(p) {
                            stack.push(p);
                        }
                    }
                }
            }

            // 寻找唯一专用 preheader：header 仅有一个循环外可达前驱，且该前驱只有 header 一个后继
            let outside_preds: Vec<usize> = block_preds
                .get(&header)
                .map(|preds| {
                    preds
                        .iter()
                        .copied()
                        .filter(|p| dom.dominators.contains_key(p) && !body.contains(p))
                        .collect()
                })
                .unwrap_or_default();

            if outside_preds.len() != 1 {
                continue;
            }
            let preheader = outside_preds[0];
            let preheader_succs = block_succs.get(&preheader).copied().unwrap_or(&[]);
            // 去重检查：preheader 的后继必须全部指向 header
            if preheader_succs.is_empty() || preheader_succs.iter().any(|&s| s != header) {
                continue;
            }

            loops.push(NaturalLoop {
                header,
                preheader,
                body,
            });
        }

        // 内层循环优先（body 更小），相同大小按 header 排序以保证确定性
        loops.sort_by_key(|l| (l.body.len(), l.header));
        loops
    }

    /// 指令是否为纯无陷阱且值得外提的计算指令
    ///
    /// 注意：刻意排除 `Instruction::Move`（常量如 `0`/`0.0`/`1.0` 或寄存器拷贝），
    /// 避免将廉价可重物质化常量外提后人为拉长整个循环的活跃区间、挤爆寄存器导致 `[fp-off]` 溢出。
    fn is_pure_hoistable(instr: &Instruction) -> bool {
        matches!(
            instr,
            Instruction::Add { .. }
                | Instruction::Sub { .. }
                | Instruction::Mul { .. }
                | Instruction::BitAnd { .. }
                | Instruction::BitOr { .. }
                | Instruction::BitXor { .. }
                | Instruction::ShiftLeft { .. }
                | Instruction::ShiftRight { .. }
                | Instruction::BitNot { .. }
                | Instruction::IntCast { .. }
                | Instruction::CompareSet { .. }
                | Instruction::FloatAdd { .. }
                | Instruction::FloatSub { .. }
                | Instruction::FloatMul { .. }
                | Instruction::FloatDiv { .. }
                | Instruction::FloatNeg { .. }
                | Instruction::FloatSqrt { .. }
                | Instruction::FloatCompareSet { .. }
                | Instruction::IntToFloat { .. }
                | Instruction::FloatToInt { .. }
                | Instruction::FloatCast { .. }
                | Instruction::StructFieldAddr { .. }
                | Instruction::LoadGlobal { .. }
        )
    }

    /// 判断指令是否为可被 `PeepholeOptimizer` 规则 9 零开销折叠进内存偏移的廉价地址计算
    fn is_cheap_address_offset(instr: &Instruction) -> bool {
        match instr {
            Instruction::Add {
                src1: Operand::Register { .. },
                src2: Operand::Immediate { value: off },
                ..
            }
            | Instruction::Add {
                src1: Operand::Immediate { value: off },
                src2: Operand::Register { .. },
                ..
            } => (-256..=2040).contains(off),
            Instruction::Sub {
                src1: Operand::Register { .. },
                src2: Operand::Immediate { value: off },
                ..
            } => off.checked_neg().map_or(false, |neg| (-256..=2040).contains(&neg)),
            Instruction::StructFieldAddr { field_offset, .. } => *field_offset <= 2040,
            _ => false,
        }
    }

    /// 若指令为只读内存加载，返回其基址寄存器
    fn readonly_load_base(instr: &Instruction) -> Option<Register> {
        match instr {
            Instruction::Load64 { addr, .. }
            | Instruction::Load32 { addr, .. }
            | Instruction::Load8 { addr, .. } => Some(*addr),
            Instruction::StructFieldLoad { struct_addr, .. } => Some(*struct_addr),
            _ => None,
        }
    }

    /// 执行单轮 LICM（返回本轮是否外提了任意指令）
    fn run_one_round(&self, function: &mut LirFunction, cfg: &ControlFlowGraph) -> bool {
        let dom = DominanceInfo::compute(cfg);
        let loops = Self::find_natural_loops(cfg, &dom);
        if loops.is_empty() {
            return false;
        }

        // 统计全函数寄存器定义次数、Alloc 寄存器集合、常量偏移指针父链、以及每个块已解引用的基址集合
        let mut def_counts: HashMap<Register, usize> = HashMap::new();
        let mut alloc_regs: HashSet<Register> = HashSet::new();
        // 单定义指针派生映射：derived -> base（追踪 Move / Add(#k) / Sub(#k) / StructFieldAddr）
        let mut ptr_parent: HashMap<Register, Register> = HashMap::new();
        // 单定义 Load64 嵌套结构体字段映射：loaded_ptr -> source_base（用于验证如 ray.orig 来自已解引用的 ray）
        let mut loaded_from_base: HashMap<Register, (Register, usize)> = HashMap::new();

        for instr in &function.instructions {
            for d in instruction_info::defined_registers(instr) {
                *def_counts.entry(d).or_insert(0) += 1;
            }
            if let Instruction::Alloc { dst, .. } | Instruction::StructAlloc { dst, .. } = instr {
                alloc_regs.insert(*dst);
            }
        }

        for instr in &function.instructions {
            match instr {
                Instruction::Move {
                    dst,
                    src: Operand::Register { id: base },
                    ..
                }
                | Instruction::Add {
                    dst,
                    src1: Operand::Register { id: base },
                    src2: Operand::Immediate { .. },
                    ..
                }
                | Instruction::Add {
                    dst,
                    src1: Operand::Immediate { .. },
                    src2: Operand::Register { id: base },
                    ..
                }
                | Instruction::Sub {
                    dst,
                    src1: Operand::Register { id: base },
                    src2: Operand::Immediate { .. },
                    ..
                }
                | Instruction::StructFieldAddr {
                    dst,
                    struct_addr: base,
                    ..
                } => {
                    if dst.is_virtual()
                        && def_counts.get(dst).copied().unwrap_or(0) == 1
                        && dst != base
                    {
                        ptr_parent.insert(*dst, *base);
                    }
                }
                _ => {}
            }
        }

        // 沿常量偏移指针链追溯根基址寄存器
        let trace_root = |mut r: Register| -> Register {
            let mut steps = 0usize;
            while steps < 16 {
                match ptr_parent.get(&r) {
                    Some(&parent) if parent != r => {
                        r = parent;
                        steps += 1;
                    }
                    _ => break,
                }
            }
            r
        };

        let mut block_ranges: HashMap<usize, (usize, usize)> =
            HashMap::with_capacity(cfg.nodes.len());
        let mut block_deref_bases: HashMap<usize, HashSet<Register>> =
            HashMap::with_capacity(cfg.nodes.len());
        for node in &cfg.nodes {
            let (s, e) = (
                node.instruction_range.0,
                node.instruction_range.1.min(function.instructions.len()),
            );
            block_ranges.insert(node.block_id, (s, e));
            let mut bases = HashSet::new();
            for idx in s..e {
                match &function.instructions[idx] {
                    Instruction::Load64 { dst, addr, .. } => {
                        bases.insert(*addr);
                        bases.insert(trace_root(*addr));
                        if dst.is_virtual() && def_counts.get(dst).copied().unwrap_or(0) == 1 {
                            loaded_from_base.insert(*dst, (trace_root(*addr), node.block_id));
                        }
                    }
                    Instruction::Load32 { addr, .. }
                    | Instruction::Load8 { addr, .. }
                    | Instruction::LoadPair { addr, .. }
                    | Instruction::Store64 { addr, .. }
                    | Instruction::Store32 { addr, .. }
                    | Instruction::Store8 { addr, .. }
                    | Instruction::StorePair { addr, .. } => {
                        bases.insert(*addr);
                        bases.insert(trace_root(*addr));
                    }
                    Instruction::StructFieldLoad { struct_addr, .. }
                    | Instruction::StructFieldStore { struct_addr, .. } => {
                        bases.insert(*struct_addr);
                        bases.insert(trace_root(*struct_addr));
                    }
                    _ => {}
                }
            }
            block_deref_bases.insert(node.block_id, bases);
        }

        let mut transformer = IndexInstructionTransformer::new();
        // 记录已被某个循环外提的指令，避免同轮内外层循环重复外提同一条指令
        let mut globally_hoisted: HashSet<usize> = HashSet::new();
        let mut total_hoisted = 0usize;

        for lp in &loops {
            let Some(&(pre_start, pre_end)) = block_ranges.get(&lp.preheader) else {
                continue;
            };
            if pre_start >= pre_end {
                continue;
            }

            // 计算 preheader 的安全插入点（位于 Jump 终结指令之前、Label/Phi 之后）
            let last_idx = pre_end - 1;
            let insert_pos = if instruction_info::is_terminator(&function.instructions[last_idx]) {
                last_idx
            } else {
                pre_end
            };
            // 若 preheader 以 Label/Phi 结尾且 insert_pos 会落在 Label 之前，跳过
            if insert_pos == pre_start
                && matches!(
                    function.instructions[pre_start],
                    Instruction::Label { .. } | Instruction::Phi { .. }
                )
            {
                continue;
            }

            // 收集循环体内定义的所有寄存器与循环内新鲜 Alloc 集合，并检查内存写别名安全性：
            // - 若循环内无任何内存写/破坏 (`!loop_has_mem_write`)，所有循环不变只读加载均可安全外提；
            // - 若循环内唯一的内存写/破坏是循环内新鲜 `Alloc`/`StructAlloc` 及其字段初始化写入
            //   (`loop_writes_only_fresh_allocs`)，因为新分配对象绝不可能与任何循环外已有指针（如函数参数
            //   `ray` / `world` 及其嵌套字段指针）发生别名冲突，循环不变只读加载同样 100% 可安全外提！
            let mut defs_in_loop: HashSet<Register> = HashSet::new();
            let mut fresh_allocs_in_loop: HashSet<Register> = HashSet::new();
            let mut sorted_body: Vec<usize> = lp.body.iter().copied().collect();
            sorted_body.sort_unstable();

            for &bb in &sorted_body {
                let Some(&(s, e)) = block_ranges.get(&bb) else {
                    continue;
                };
                for idx in s..e {
                    if globally_hoisted.contains(&idx) {
                        continue;
                    }
                    let instr = &function.instructions[idx];
                    for d in instruction_info::defined_registers(instr) {
                        defs_in_loop.insert(d);
                    }
                    if let Instruction::Alloc { dst, .. } | Instruction::StructAlloc { dst, .. } =
                        instr
                    {
                        if dst.is_virtual() && def_counts.get(dst).copied().unwrap_or(0) == 1 {
                            fresh_allocs_in_loop.insert(*dst);
                        }
                    }
                }
            }

            let mut loop_has_mem_write = false;
            let mut loop_writes_only_fresh_allocs = true;
            for &bb in &sorted_body {
                let Some(&(s, e)) = block_ranges.get(&bb) else {
                    continue;
                };
                for idx in s..e {
                    if globally_hoisted.contains(&idx) {
                        continue;
                    }
                    let instr = &function.instructions[idx];
                    if instruction_info::writes_memory(instr)
                        || instruction_info::clobbers_memory(instr)
                    {
                        loop_has_mem_write = true;
                        let is_fresh_alloc_op = match instr {
                            Instruction::Alloc { .. } | Instruction::StructAlloc { .. } => true,
                            Instruction::Store64 { addr, .. }
                            | Instruction::Store32 { addr, .. }
                            | Instruction::Store8 { addr, .. }
                            | Instruction::StorePair { addr, .. } => {
                                fresh_allocs_in_loop.contains(&trace_root(*addr))
                            }
                            Instruction::StructFieldStore { struct_addr, .. } => {
                                fresh_allocs_in_loop.contains(&trace_root(*struct_addr))
                            }
                            _ => false,
                        };
                        if !is_fresh_alloc_op {
                            loop_writes_only_fresh_allocs = false;
                        }
                    }
                }
            }

            let can_hoist_readonly_loads = !loop_has_mem_write || loop_writes_only_fresh_allocs;

            // 若循环只读外存（或仅写入循环内新鲜 Alloc），预计算在循环入口前已证实可安全解引用的基址集合：
            // 1. Alloc 寄存器
            // 2. 在支配 preheader 的块中已解引用过的基址（及其指针链根基址）
            // 3. 在支配 preheader 的块中通过 `Load64` 从上述安全基址加载出的嵌套结构体指针（如 `ray.orig = [ray+0]`）
            let mut safe_deref_bases: HashSet<Register> = HashSet::new();
            if can_hoist_readonly_loads {
                safe_deref_bases.extend(alloc_regs.iter().copied());
                if let Some(pre_doms) = dom.dominators.get(&lp.preheader) {
                    for &d_bb in pre_doms {
                        if let Some(bases) = block_deref_bases.get(&d_bb) {
                            safe_deref_bases.extend(bases.iter().copied());
                        }
                    }
                    // 迭代传播嵌套结构体字段指针（仅限 Load64，绝不包含可能为空的 MemLoad64 裸指针）
                    let mut nested_changed = true;
                    while nested_changed {
                        nested_changed = false;
                        for (&loaded_reg, &(src_root, def_bb)) in &loaded_from_base {
                            if pre_doms.contains(&def_bb)
                                && safe_deref_bases.contains(&src_root)
                                && safe_deref_bases.insert(loaded_reg)
                            {
                                nested_changed = true;
                            }
                        }
                    }
                }
            }

            // 迭代寻找可外提指令（支持链式循环不变计算按拓扑序逐条外提）
            let mut hoisted_in_loop: Vec<usize> = Vec::new();
            let mut hoisted_set: HashSet<usize> = HashSet::new();
            let mut progress = true;

            while progress {
                progress = false;
                for &bb in &sorted_body {
                    let Some(&(s, e)) = block_ranges.get(&bb) else {
                        continue;
                    };
                    for idx in s..e {
                        if globally_hoisted.contains(&idx) || hoisted_set.contains(&idx) {
                            continue;
                        }
                        let instr = &function.instructions[idx];

                        // 永不外提 Label / Phi / 终结指令
                        if matches!(instr, Instruction::Label { .. } | Instruction::Phi { .. })
                            || instruction_info::is_terminator(instr)
                        {
                            continue;
                        }

                        // 必须定义恰好 1 个单定义 SSA 虚拟寄存器
                        let defs = instruction_info::defined_registers(instr);
                        if defs.len() != 1 {
                            continue;
                        }
                        let dst = defs[0];
                        if !dst.is_virtual() || def_counts.get(&dst).copied().unwrap_or(0) != 1 {
                            continue;
                        }

                        // 检查所有使用寄存器：仅虚拟寄存器，且均定义在循环之外（或已被外提）
                        let uses = instruction_info::used_registers(instr);
                        if uses
                            .iter()
                            .any(|u| !u.is_virtual() || defs_in_loop.contains(u))
                        {
                            continue;
                        }

                        let can_hoist = if Self::is_pure_hoistable(instr) {
                            true
                        } else if can_hoist_readonly_loads {
                            if let Some(base) = Self::readonly_load_base(instr) {
                                let root = trace_root(base);
                                // 循环头必执行一次（且外提后证实 base/root 非空），
                                // 或基址/根基址已在循环入口前证实可安全解引用
                                if bb == lp.header {
                                    safe_deref_bases.insert(base);
                                    safe_deref_bases.insert(root);
                                    true
                                } else {
                                    safe_deref_bases.contains(&base)
                                        || safe_deref_bases.contains(&root)
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        };

                        if can_hoist {
                            defs_in_loop.remove(&dst);
                            hoisted_set.insert(idx);
                            hoisted_in_loop.push(idx);
                            progress = true;
                        }
                    }
                }
            }

            // 寄存器压力保护：若某条廉价地址偏移计算（如 `add tmp, ray_orig, #8`）外提后
            // 其结果仍在循环体内被未外提的指令使用，则不外提它，留给 PeepholeOptimizer 规则 9
            // 直接零寄存器折叠为 `[ray_orig + 8]`，避免额外占用跨循环物理寄存器引发溢出。
            if !hoisted_in_loop.is_empty() {
                let mut used_in_remaining_body: HashSet<Register> = HashSet::new();
                for &bb in &sorted_body {
                    let Some(&(s, e)) = block_ranges.get(&bb) else {
                        continue;
                    };
                    for idx in s..e {
                        if globally_hoisted.contains(&idx) || hoisted_set.contains(&idx) {
                            continue;
                        }
                        for u in instruction_info::used_registers(&function.instructions[idx]) {
                            used_in_remaining_body.insert(u);
                        }
                    }
                }

                // 若某外提指令依赖于一条我们即将撤销的廉价地址计算，不能撤销该地址计算
                let mut used_by_other_hoisted: HashSet<Register> = HashSet::new();
                for &idx in &hoisted_in_loop {
                    for u in instruction_info::used_registers(&function.instructions[idx]) {
                        used_by_other_hoisted.insert(u);
                    }
                }

                hoisted_in_loop.retain(|&idx| {
                    let instr = &function.instructions[idx];
                    if Self::is_cheap_address_offset(instr) {
                        let defs = instruction_info::defined_registers(instr);
                        if let Some(&dst) = defs.first() {
                            if used_in_remaining_body.contains(&dst)
                                && !used_by_other_hoisted.contains(&dst)
                            {
                                hoisted_set.remove(&idx);
                                return false;
                            }
                        }
                    }
                    true
                });
            }

            if !hoisted_in_loop.is_empty() {
                debug!(
                    "LICM({}): 从 header={} (body={}块) 外提 {} 条指令至 preheader={}",
                    function.name,
                    lp.header,
                    lp.body.len(),
                    hoisted_in_loop.len(),
                    lp.preheader
                );
                for idx in hoisted_in_loop {
                    let cloned = function.instructions[idx].clone();
                    transformer.remove(idx);
                    transformer.insert(insert_pos, cloned);
                    globally_hoisted.insert(idx);
                    total_hoisted += 1;
                }
            }
        }

        if total_hoisted == 0 {
            return false;
        }

        let (changed, ..) = transformer.apply_to_function(function);
        if changed {
            info!(
                "LICM({}): 本轮外提 {} 条循环不变指令",
                function.name, total_hoisted
            );
        }
        changed
    }
}

impl FunctionPass for LicmPass {
    fn name(&self) -> &str {
        "licm"
    }

    fn description(&self) -> &str {
        "循环不变代码外提 - 在 SSA 形式下将循环不变纯计算与只读不变加载外提至循环前驱块"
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
        for round in 0..MAX_LICM_ROUNDS {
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
