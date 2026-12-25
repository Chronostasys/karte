//! 结构体标量替换 Pass (`sroa` — Scalar Replacement of Aggregates)
//!
//! 在 `EscapePromotionPass` 之后、`SsaConstructionPass` / `Memory2RegPass` 之前运行：
//! 将函数内部未逃逸、仅按常量 8 字节对齐偏移访问的 `AllocationType::Stack` 聚合体
//! （如内联后的 `Vec3` 24B、`Ray` 48B、`HitRecord` 56B 等，16 <= size <= 128）
//! 拆解为按字段独立的 8 字节标量 `Alloc(8, Stack)` 栈槽，并改写所有字段加载/存储
//! （包含经由 `Move`、`Add(ptr, #off)`、`Sub(ptr, #off)`、`StructFieldAddr` 以及
//! 单写入纯局部指针临时槽转发的访问）。
//!
//! 拆解后紧接着的 `SsaConstructionPass` + `Memory2RegPass` 会自动将每个字段提升为
//! 跨分支与跨循环的 SSA 虚拟寄存器与 Phi 节点，彻底消除栈帧内存往返。
//!
//! 复杂度：O(N + C·U) 局部倒排表别名追踪，单趟 `IndexInstructionTransformer` 改写。

use super::instruction_info;
use super::instruction_transformer::IndexInstructionTransformer;
use super::{AnalysisManager, FunctionPass, PassResult};
use crate::{AllocationType, Instruction, LirFunction, Operand, Register};
use karte_diagnostics::Span;
use log::{debug, info};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

/// SROA 处理的最大栈聚合体大小（字节）
const MAX_SROA_STRUCT_BYTES: usize = 128;

/// 结构体标量替换 Pass
#[derive(Debug, Default)]
pub struct SroaPass;

#[derive(Debug)]
enum FieldRewrite {
    Load64 {
        instr_idx: usize,
        dst: Register,
        eff_off: i64,
        span: Span,
    },
    Store64 {
        instr_idx: usize,
        src: Operand,
        eff_off: i64,
        span: Span,
    },
}

#[derive(Debug)]
struct SroaPlan {
    alloc_idx: usize,
    span: Span,
    used_offsets: BTreeSet<i64>,
    rewrites: Vec<FieldRewrite>,
    dead_instrs: Vec<usize>,
}

impl SroaPass {
    pub fn new() -> Self {
        Self
    }

    fn run_sroa(&self, function: &mut LirFunction) -> bool {
        let n = function.instructions.len();
        if n == 0 {
            return false;
        }

        // 1. 单趟收集：定义计数、候选 Stack Alloc、纯局部指针暂存槽、寄存器倒排表
        let mut def_counts: HashMap<Register, usize> = HashMap::new();
        let mut candidates: Vec<(usize, Register, usize, Span)> = Vec::new();
        let mut stack_alloc_idx: HashMap<Register, usize> = HashMap::new();
        let mut reg_to_instrs: HashMap<Register, Vec<usize>> = HashMap::new();

        for (i, instr) in function.instructions.iter().enumerate() {
            let defs = instruction_info::defined_registers(instr);
            let uses = instruction_info::used_registers(instr);

            for &d in &defs {
                *def_counts.entry(d).or_insert(0) += 1;
            }

            if let Instruction::Alloc {
                dst,
                size,
                allocation_type: AllocationType::Stack,
                span,
                ..
            } = instr
            {
                if dst.is_virtual() {
                    stack_alloc_idx.insert(*dst, i);
                    if *size >= 16 && *size <= MAX_SROA_STRUCT_BYTES && *size % 8 == 0 {
                        candidates.push((i, *dst, *size, *span));
                    }
                }
            }

            let mut touched: Vec<Register> = Vec::with_capacity(defs.len() + uses.len());
            touched.extend_from_slice(&defs);
            touched.extend_from_slice(&uses);
            touched.sort_unstable_by_key(|r| (r.is_virtual(), r.id()));
            touched.dedup();
            for r in touched {
                reg_to_instrs.entry(r).or_default().push(i);
            }
        }

        if candidates.is_empty() {
            return false;
        }

        // 2. 识别所有“单写纯局部指针暂存槽”：
        //    - 单定义 Alloc(Stack)
        //    - 仅以 offset==0 出现在 Load64.addr 与 Store64.addr
        //    - 整个函数中恰好只有 1 条 Store64 写入它（保证该槽永远只持有同一个指针别名）
        let mut single_store_local_slots: HashMap<Register, (usize, usize)> = HashMap::new(); // slot_reg -> (alloc_idx, store_idx)
        for (&slot_reg, &alloc_idx) in &stack_alloc_idx {
            if def_counts.get(&slot_reg).copied().unwrap_or(0) != 1 {
                continue;
            }
            let Some(uses) = reg_to_instrs.get(&slot_reg) else {
                continue;
            };
            let mut valid = true;
            let mut store_indices = Vec::new();
            for &idx in uses {
                if idx == alloc_idx {
                    continue;
                }
                match &function.instructions[idx] {
                    Instruction::Load64 {
                        dst, addr, offset, ..
                    } if *addr == slot_reg && *dst != slot_reg && *offset == 0 => {}
                    Instruction::Store64 {
                        addr,
                        offset,
                        src,
                        ..
                    } if *addr == slot_reg
                        && *offset == 0
                        && !instruction_info::operand_registers(src).contains(&slot_reg) =>
                    {
                        store_indices.push(idx);
                    }
                    _ => {
                        valid = false;
                        break;
                    }
                }
            }
            if valid && store_indices.len() == 1 {
                single_store_local_slots.insert(slot_reg, (alloc_idx, store_indices[0]));
            }
        }

        // 3. 逐候选分析别名闭包与访问合法性（避免不同候选共享任何寄存器或指令）
        let mut claimed_regs: HashSet<Register> = HashSet::new();
        let mut plans: Vec<SroaPlan> = Vec::new();

        for (alloc_idx, base_reg, size, span) in candidates {
            if def_counts.get(&base_reg).copied().unwrap_or(0) != 1
                || claimed_regs.contains(&base_reg)
            {
                continue;
            }

            if let Some((plan, touched_regs)) = self.analyze_candidate(
                function,
                alloc_idx,
                base_reg,
                size,
                span,
                &def_counts,
                &reg_to_instrs,
                &single_store_local_slots,
                &claimed_regs,
            ) {
                claimed_regs.extend(touched_regs);
                plans.push(plan);
            }
        }

        if plans.is_empty() {
            return false;
        }

        // 4. 统一通过单趟 IndexInstructionTransformer 应用全部 SROA 改写
        let mut transformer = IndexInstructionTransformer::new();
        let mut total_decomposed = 0usize;
        let mut total_fields = 0usize;

        for plan in plans {
            total_decomposed += 1;
            let mut field_slots: HashMap<i64, Register> = HashMap::new();
            for &off in &plan.used_offsets {
                let field_reg = function.new_register();
                field_slots.insert(off, field_reg);
                total_fields += 1;
            }

            // 移除原聚合体 Alloc，并在同位置插入按字段独立的 8 字节 Stack Alloc
            transformer.remove(plan.alloc_idx);
            for &off in &plan.used_offsets {
                let field_reg = field_slots[&off];
                transformer.insert(
                    plan.alloc_idx,
                    Instruction::Alloc {
                        dst: field_reg,
                        size: 8,
                        alignment: 8,
                        allocation_type: AllocationType::Stack,
                        span: plan.span,
                    },
                );
            }

            // 移除所有纯别名派生指令与局部指针暂存槽指令
            for dead_idx in plan.dead_instrs {
                transformer.remove(dead_idx);
            }

            // 将所有字段 Load/Store 改写到对应标量字段栈槽 (offset = 0)
            for rw in plan.rewrites {
                match rw {
                    FieldRewrite::Load64 {
                        instr_idx,
                        dst,
                        eff_off,
                        span,
                    } => {
                        let field_reg = field_slots[&eff_off];
                        transformer.replace(
                            instr_idx,
                            Instruction::Load64 {
                                dst,
                                addr: field_reg,
                                offset: 0,
                                span,
                            },
                        );
                    }
                    FieldRewrite::Store64 {
                        instr_idx,
                        src,
                        eff_off,
                        span,
                    } => {
                        let field_reg = field_slots[&eff_off];
                        transformer.replace(
                            instr_idx,
                            Instruction::Store64 {
                                addr: field_reg,
                                offset: 0,
                                src,
                                span,
                            },
                        );
                    }
                }
            }
        }

        let (changed, ..) = transformer.apply_to_function(function);
        if changed {
            info!(
                "SROA({}): 拆解 {} 个栈聚合体为 {} 个标量字段栈槽",
                function.name, total_decomposed, total_fields
            );
        }
        changed
    }

    #[allow(clippy::too_many_arguments)]
    fn analyze_candidate(
        &self,
        function: &LirFunction,
        alloc_idx: usize,
        base_reg: Register,
        size: usize,
        span: Span,
        def_counts: &HashMap<Register, usize>,
        reg_to_instrs: &HashMap<Register, Vec<usize>>,
        single_store_local_slots: &HashMap<Register, (usize, usize)>,
        claimed_regs: &HashSet<Register>,
    ) -> Option<(SroaPlan, HashSet<Register>)> {
        let size_i64 = size as i64;
        // 别名寄存器 -> 相对 base_reg 的常量字节偏移
        let mut alias_offset: HashMap<Register, i64> = HashMap::new();
        // 纯局部单写指针槽 -> 所存指针相对 base_reg 的常量字节偏移
        let mut holding_slots: HashMap<Register, i64> = HashMap::new();
        // 已确认可删除的别名派生 / 暂存槽指令
        let mut dead_instrs: HashSet<usize> = HashSet::new();
        // 字段读写改写计划
        let mut rewrites: Vec<FieldRewrite> = Vec::new();
        let mut rewritten_instrs: HashSet<usize> = HashSet::new();
        let mut used_offsets: BTreeSet<i64> = BTreeSet::new();

        alias_offset.insert(base_reg, 0);
        let mut worklist: VecDeque<Register> = VecDeque::new();
        worklist.push_back(base_reg);

        let check_field_off = |eff_off: i64| -> bool {
            eff_off >= 0 && eff_off % 8 == 0 && eff_off + 8 <= size_i64
        };

        // 阶段 A：BFS 构造精确别名闭包（同时检查是否存在非法逃逸）
        while let Some(alias) = worklist.pop_front() {
            let off_a = alias_offset[&alias];
            let Some(instr_indices) = reg_to_instrs.get(&alias) else {
                continue;
            };

            for &idx in instr_indices {
                if idx == alloc_idx {
                    continue;
                }
                let instr = &function.instructions[idx];

                // 若当前指令定义了 alias 本身（如 Move/Add/Sub/StructFieldAddr/Load64 from holding_slot），
                // 已在发现它的前驱别名时验证过，跳过即可（但若是 Load64/Store64 的 addr 也用了 alias 则继续检查）
                let defs = instruction_info::defined_registers(instr);
                let uses = instruction_info::used_registers(instr);
                if defs.contains(&alias) && !uses.contains(&alias) {
                    continue;
                }

                match instr {
                    // 别名传播：Move d, alias
                    Instruction::Move {
                        dst,
                        src: Operand::Register { id },
                        ..
                    } if *id == alias && *dst != alias => {
                        if !dst.is_virtual()
                            || def_counts.get(dst).copied().unwrap_or(0) != 1
                            || claimed_regs.contains(dst)
                        {
                            return None;
                        }
                        if let Some(&prev) = alias_offset.get(dst) {
                            if prev != off_a {
                                return None;
                            }
                        } else {
                            alias_offset.insert(*dst, off_a);
                            worklist.push_back(*dst);
                        }
                        dead_instrs.insert(idx);
                    }

                    // 别名传播：Add d, alias, #k 或 Add d, #k, alias
                    Instruction::Add {
                        dst,
                        src1: Operand::Register { id },
                        src2: Operand::Immediate { value: k },
                        ..
                    }
                    | Instruction::Add {
                        dst,
                        src1: Operand::Immediate { value: k },
                        src2: Operand::Register { id },
                        ..
                    } if *id == alias && *dst != alias => {
                        let new_off = off_a.checked_add(*k)?;
                        if !dst.is_virtual()
                            || def_counts.get(dst).copied().unwrap_or(0) != 1
                            || claimed_regs.contains(dst)
                        {
                            return None;
                        }
                        if let Some(&prev) = alias_offset.get(dst) {
                            if prev != new_off {
                                return None;
                            }
                        } else {
                            alias_offset.insert(*dst, new_off);
                            worklist.push_back(*dst);
                        }
                        dead_instrs.insert(idx);
                    }

                    // 别名传播：Sub d, alias, #k
                    Instruction::Sub {
                        dst,
                        src1: Operand::Register { id },
                        src2: Operand::Immediate { value: k },
                        ..
                    } if *id == alias && *dst != alias => {
                        let new_off = off_a.checked_sub(*k)?;
                        if !dst.is_virtual()
                            || def_counts.get(dst).copied().unwrap_or(0) != 1
                            || claimed_regs.contains(dst)
                        {
                            return None;
                        }
                        if let Some(&prev) = alias_offset.get(dst) {
                            if prev != new_off {
                                return None;
                            }
                        } else {
                            alias_offset.insert(*dst, new_off);
                            worklist.push_back(*dst);
                        }
                        dead_instrs.insert(idx);
                    }

                    // 别名传播：StructFieldAddr d, alias, field_offset
                    Instruction::StructFieldAddr {
                        dst,
                        struct_addr,
                        field_offset,
                        ..
                    } if *struct_addr == alias && *dst != alias => {
                        let new_off = off_a.checked_add(*field_offset as i64)?;
                        if !dst.is_virtual()
                            || def_counts.get(dst).copied().unwrap_or(0) != 1
                            || claimed_regs.contains(dst)
                        {
                            return None;
                        }
                        if let Some(&prev) = alias_offset.get(dst) {
                            if prev != new_off {
                                return None;
                            }
                        } else {
                            alias_offset.insert(*dst, new_off);
                            worklist.push_back(*dst);
                        }
                        dead_instrs.insert(idx);
                    }

                    // 经由单写纯局部指针槽暂存：Store64 [slot + 0], alias
                    Instruction::Store64 {
                        addr: slot,
                        offset: 0,
                        src: Operand::Register { id },
                        ..
                    } if *id == alias
                        && *slot != alias
                        && single_store_local_slots.contains_key(slot)
                        && !claimed_regs.contains(slot)
                        && !alias_offset.contains_key(slot) =>
                    {
                        if let Some(&prev) = holding_slots.get(slot) {
                            if prev != off_a {
                                return None;
                            }
                        } else {
                            let &(slot_alloc_idx, slot_store_idx) = &single_store_local_slots[slot];
                            if slot_store_idx != idx {
                                return None;
                            }
                            holding_slots.insert(*slot, off_a);
                            dead_instrs.insert(slot_alloc_idx);
                            dead_instrs.insert(slot_store_idx);

                            // 将该槽的所有 Load64 结果加入别名工作表
                            if let Some(slot_uses) = reg_to_instrs.get(slot) {
                                for &s_idx in slot_uses {
                                    if s_idx == slot_alloc_idx || s_idx == slot_store_idx {
                                        continue;
                                    }
                                    match &function.instructions[s_idx] {
                                        Instruction::Load64 {
                                            dst,
                                            addr,
                                            offset: 0,
                                            ..
                                        } if *addr == *slot => {
                                            if !dst.is_virtual()
                                                || def_counts.get(dst).copied().unwrap_or(0) != 1
                                                || claimed_regs.contains(dst)
                                                || holding_slots.contains_key(dst)
                                            {
                                                return None;
                                            }
                                            if let Some(&prev) = alias_offset.get(dst) {
                                                if prev != off_a {
                                                    return None;
                                                }
                                            } else {
                                                alias_offset.insert(*dst, off_a);
                                                worklist.push_back(*dst);
                                            }
                                            dead_instrs.insert(s_idx);
                                        }
                                        _ => return None,
                                    }
                                }
                            }
                        }
                    }

                    // 字段读：Load64 dst, [alias + offset]
                    Instruction::Load64 {
                        dst,
                        addr,
                        offset,
                        span: load_span,
                    } if *addr == alias => {
                        let eff_off = off_a.checked_add(*offset)?;
                        if !check_field_off(eff_off) {
                            return None;
                        }
                        if rewritten_instrs.insert(idx) {
                            used_offsets.insert(eff_off);
                            rewrites.push(FieldRewrite::Load64 {
                                instr_idx: idx,
                                dst: *dst,
                                eff_off,
                                span: *load_span,
                            });
                        }
                    }

                    // 字段写：Store64 [alias + offset], src
                    Instruction::Store64 {
                        addr,
                        offset,
                        src,
                        span: store_span,
                    } if *addr == alias => {
                        // src 绝不能引用本聚合体的任何别名（否则地址逃逸至字段内）
                        if instruction_info::operand_registers(src).contains(&alias) {
                            return None;
                        }
                        let eff_off = off_a.checked_add(*offset)?;
                        if !check_field_off(eff_off) {
                            return None;
                        }
                        if rewritten_instrs.insert(idx) {
                            used_offsets.insert(eff_off);
                            rewrites.push(FieldRewrite::Store64 {
                                instr_idx: idx,
                                src: src.clone(),
                                eff_off,
                                span: *store_span,
                            });
                        }
                    }

                    // 结构体字段读：StructFieldLoad dst, alias, field_offset
                    Instruction::StructFieldLoad {
                        dst,
                        struct_addr,
                        field_offset,
                        span: load_span,
                    } if *struct_addr == alias => {
                        let eff_off = off_a.checked_add(*field_offset as i64)?;
                        if !check_field_off(eff_off) {
                            return None;
                        }
                        if rewritten_instrs.insert(idx) {
                            used_offsets.insert(eff_off);
                            rewrites.push(FieldRewrite::Load64 {
                                instr_idx: idx,
                                dst: *dst,
                                eff_off,
                                span: *load_span,
                            });
                        }
                    }

                    // 结构体字段写：StructFieldStore alias, field_offset, src
                    Instruction::StructFieldStore {
                        struct_addr,
                        field_offset,
                        src,
                        span: store_span,
                    } if *struct_addr == alias => {
                        if instruction_info::operand_registers(src).contains(&alias) {
                            return None;
                        }
                        let eff_off = off_a.checked_add(*field_offset as i64)?;
                        if !check_field_off(eff_off) {
                            return None;
                        }
                        if rewritten_instrs.insert(idx) {
                            used_offsets.insert(eff_off);
                            rewrites.push(FieldRewrite::Store64 {
                                instr_idx: idx,
                                src: src.clone(),
                                eff_off,
                                span: *store_span,
                            });
                        }
                    }

                    // 任何其它使用（Call/CallIndirect/Return/Load32/Load8/Store32/Store8/
                    // LoadPair/StorePair/MemCopy/Free/Phi/Compare/未知指针算术等）均视为逃逸或非标量访问
                    _ => {
                        debug!(
                            "SROA: 候选 {:?} 在指令 [{}] {:?} 逃逸或非标量访问，放弃拆解",
                            base_reg, idx, instr
                        );
                        return None;
                    }
                }
            }
        }

        // 阶段 B：二次交叉校验——确保改写后的 Store64.src 不引用本候选的任何别名/暂存槽，
        // 且 Load64.dst 不与别名集合冲突
        for rw in &rewrites {
            match rw {
                FieldRewrite::Load64 { dst, .. } => {
                    if alias_offset.contains_key(dst) || holding_slots.contains_key(dst) {
                        return None;
                    }
                }
                FieldRewrite::Store64 { src, .. } => {
                    for r in instruction_info::operand_registers(src) {
                        if alias_offset.contains_key(&r) || holding_slots.contains_key(&r) {
                            return None;
                        }
                    }
                }
            }
        }

        let mut touched_regs: HashSet<Register> = alias_offset.keys().copied().collect();
        touched_regs.extend(holding_slots.keys().copied());

        let mut dead_vec: Vec<usize> = dead_instrs.into_iter().collect();
        dead_vec.sort_unstable();

        Some((
            SroaPlan {
                alloc_idx,
                span,
                used_offsets,
                rewrites,
                dead_instrs: dead_vec,
            },
            touched_regs,
        ))
    }
}

impl FunctionPass for SroaPass {
    fn name(&self) -> &str {
        "sroa"
    }

    fn description(&self) -> &str {
        "结构体标量替换 - 将非逃逸栈聚合体拆解为独立 8 字节标量栈槽以供 Memory2Reg 寄存器化"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        _analyses: &mut AnalysisManager,
    ) -> PassResult {
        if self.run_sroa(function) {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["cfg", "def-use", "liveness", "lifetime-analysis"]
    }
}
