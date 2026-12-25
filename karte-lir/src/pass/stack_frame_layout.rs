use super::analysis::{
    ControlFlowAnalysis, ControlFlowGraph, DefUseAnalysis, DefUseChains, LivenessAnalysis,
    LivenessAnalysisPass,
};
use super::instruction_info;
use super::instruction_transformer::IndexInstructionTransformer;
use super::{AnalysisManager, AnalysisPass, FunctionPass, PassResult};
use crate::pass::register_allocation::lifetime_analysis::LifetimeAnalyzer;
use crate::pass::register_allocation::RegisterLifetime;
use crate::{Instruction, LirFunction, Operand, Register, StackSlotKind};
use karte_common::calling_convention::CallingConvention;
use karte_diagnostics::Span;
use log::{debug, info};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

#[derive(Debug, Clone)]
struct StackSlotInfo {
    alloc_index: usize,
    addr_reg: Register,
    size: usize,
    alignment: usize,
    /// 使用区间闭区间 [start, end]
    start: Option<usize>,
    end: Option<usize>,
    /// 是否是寄存器分配器创建的 Spill 槽（即使在当前阶段尚无显式 Load/Store，
    /// 后续 InstructionLoweringPass 仍可能查询其 FP 偏移）
    is_spill_slot: bool,
}

/// 栈槽扫描线偏移分配器（最小堆过期 + 按 `(size, align)` 分桶 O(1) 空闲列表复用，总复杂度 O(S log S)）
#[derive(Debug, Default)]
struct SlotAllocator {
    /// 最小堆按 end 排序: Reverse<(end, base_offset, aligned_size, align)>
    active: BinaryHeap<Reverse<(usize, i64, usize, usize)>>,
    /// 按 (aligned_size, align) 分桶的 O(1) 空闲列表
    free_list: HashMap<(usize, usize), Vec<i64>>,
    /// 当前最负的偏移（负数，向下增长）
    current_neg_offset: i64,
}

impl SlotAllocator {
    fn expire_old_intervals(&mut self, position: usize) {
        while let Some(&Reverse((end, base, aligned_size, align))) = self.active.peek() {
            if end < position {
                self.active.pop();
                self.free_list
                    .entry((aligned_size, align))
                    .or_default()
                    .push(base);
            } else {
                break;
            }
        }
    }

    fn allocate(&mut self, size: usize, alignment: usize) -> i64 {
        let align = alignment.max(8);
        let aligned_size = size.div_ceil(align) * align;

        // O(1) 从对应 (aligned_size, align) 桶复用空闲槽
        if let Some(bucket) = self.free_list.get_mut(&(aligned_size, align)) {
            if let Some(base) = bucket.pop() {
                return base;
            }
        }

        // 负向增长新分配，并确保偏移按 align 对齐
        let mut next_neg = self.current_neg_offset - aligned_size as i64;
        let rem = (-next_neg) as usize % align;
        if rem != 0 {
            next_neg -= (align - rem) as i64;
        }
        self.current_neg_offset = next_neg;
        self.current_neg_offset
    }

    fn add_active(&mut self, _reg: Register, end: usize, base: i64, size: usize, alignment: usize) {
        let align = alignment.max(8);
        let aligned_size = size.div_ceil(align) * align;
        self.active.push(Reverse((end, base, aligned_size, align)));
    }
}

pub struct StackFrameLayoutPass(CallingConvention);

impl Default for StackFrameLayoutPass {
    fn default() -> Self {
        Self::new()
    }
}

impl StackFrameLayoutPass {
    pub fn new() -> Self {
        Self(CallingConvention::default())
    }

    fn collect_stack_slots(&self, function: &LirFunction) -> Vec<StackSlotInfo> {
        let mut slots = vec![];
        for (i, instr) in function.instructions.iter().enumerate() {
            if let Instruction::Alloc {
                dst,
                size,
                alignment,
                allocation_type,
                ..
            } = instr
            {
                if allocation_type.is_stack() {
                    let is_spill_slot = function
                        .stack_slots
                        .get(dst)
                        .map(|e| matches!(e.kind, StackSlotKind::Spill(_)))
                        .unwrap_or_else(|| {
                            // 兼容旧测试手动构造的 1_000_000+slot_id
                            matches!(dst, Register::Virtual(id) if *id >= 1_000_000 && *id < 2_000_000)
                        });
                    info!(
                        "🔍 StackFrameLayout发现栈槽: 寄存器 {:?}, 大小 {}, spill={}",
                        dst, size, is_spill_slot
                    );
                    slots.push(StackSlotInfo {
                        alloc_index: i,
                        addr_reg: *dst,
                        size: *size,
                        alignment: *alignment,
                        start: None,
                        end: None,
                        is_spill_slot,
                    });
                }
            }
        }
        info!("🔍 StackFrameLayout收集到 {} 个栈槽", slots.len());
        slots
    }

    /// 使用 CFG + DefUse + Liveness 数据流分析计算精确生命周期
    fn compute_dataflow_lifetimes(
        &self,
        function: &LirFunction,
    ) -> (Vec<RegisterLifetime>, Option<DefUseChains>) {
        let analyzer = LifetimeAnalyzer::new(self.0.clone());
        let dummy_analyses = AnalysisManager::new();

        let cfg_box = ControlFlowAnalysis::new().analyze_function(function, &dummy_analyses);
        let def_use_box = DefUseAnalysis::new().analyze_function(function, &dummy_analyses);

        if let (Ok(cfg_res), Ok(def_use_res)) = (cfg_box, def_use_box) {
            let mut local_am = AnalysisManager::new();
            local_am.store_calling_convention(self.0.clone());
            local_am.store_result("cfg".to_string(), cfg_res);
            local_am.store_result("def-use".to_string(), def_use_res);

            if let Ok(liveness_res) = LivenessAnalysisPass::new().analyze_function(function, &local_am) {
                let cfg = local_am.get_result::<ControlFlowGraph>("cfg").unwrap();
                let def_use = local_am.get_result::<DefUseChains>("def-use").unwrap();
                let liveness = liveness_res
                    .as_any()
                    .downcast_ref::<LivenessAnalysis>()
                    .unwrap();
                let (lifetimes, _) =
                    analyzer.analyze_with_liveness(function, cfg, def_use, liveness);
                // 取出克隆的 def_use（或直接返回 uses 判断所需信息）
                let def_use_owned = DefUseChains {
                    definitions: def_use.definitions.clone(),
                    uses: def_use.uses.clone(),
                    instruction_defs: def_use.instruction_defs.clone(),
                    instruction_uses: def_use.instruction_uses.clone(),
                };
                return (lifetimes, Some(def_use_owned));
            }
        }

        let (lifetimes, _) = analyzer.analyze_simple(function);
        (lifetimes, None)
    }

    /// 从精确生命周期与 DefUse 填充每个栈槽的生存期；
    /// 没有任何显式使用的非 Spill 槽保留 `start = None, end = None` 以便识别为死 Alloc。
    fn compute_live_ranges_from_lifetimes(
        &self,
        function: &LirFunction,
        slots: &mut [StackSlotInfo],
        lifetimes: &[RegisterLifetime],
        def_use: Option<&DefUseChains>,
    ) {
        let last_idx = function.instructions.len().saturating_sub(1);
        // O(V) 预建索引表，避免每个 slot O(V) 线性查找
        let lifetime_index: HashMap<Register, (usize, usize)> = lifetimes
            .iter()
            .map(|lt| (lt.register, (lt.start, lt.end)))
            .collect();
        let fallback_used: Option<HashSet<Register>> = if def_use.is_none() {
            let mut set = HashSet::new();
            for instr in &function.instructions {
                for r in instruction_info::used_registers(instr) {
                    set.insert(r);
                }
            }
            Some(set)
        } else {
            None
        };

        for slot in slots.iter_mut() {
            let has_explicit_use = if let Some(du) = def_use {
                du.uses
                    .get(&slot.addr_reg)
                    .map(|u| !u.is_empty())
                    .unwrap_or(false)
            } else {
                fallback_used
                    .as_ref()
                    .map_or(false, |s| s.contains(&slot.addr_reg))
            };

            if !has_explicit_use {
                if slot.is_spill_slot {
                    // Spill 槽可能仅由后续 InstructionLoweringPass 通过 spill_slot_offsets 访问，
                    // 给予保守全函数生存期以防止被复用覆写
                    slot.start = Some(0);
                    slot.end = Some(last_idx);
                } else {
                    slot.start = None;
                    slot.end = None;
                    debug!(
                        "栈槽 {:?} (idx {}) 无任何使用，标记为死 Alloc",
                        slot.addr_reg, slot.alloc_index
                    );
                }
                continue;
            }

            if let Some(&(lt_start, lt_end)) = lifetime_index.get(&slot.addr_reg) {
                slot.start = Some(lt_start.min(slot.alloc_index));
                slot.end = Some(lt_end.max(slot.alloc_index));
                debug!(
                    "栈槽 {:?} 生存期: [{}, {}]",
                    slot.addr_reg,
                    slot.start.unwrap(),
                    slot.end.unwrap()
                );
            } else {
                slot.start = Some(slot.alloc_index);
                slot.end = Some(last_idx);
            }
        }
    }

    fn lower_to_fp_offsets(
        &self,
        function: &mut LirFunction,
        slot_offset_map: &HashMap<Register, i64>,
        alloc_offset_map: &HashMap<usize, i64>,
    ) {
        let fp = Register::Physical(self.0.frame_pointer);

        // 先分析每个地址寄存器是否仅用于内存寻址（涵盖 Load64/32/8, Store64/32/8, LoadPair, StorePair）
        let mut address_only_use: HashMap<Register, bool> = slot_offset_map
            .keys()
            .map(|&addr_reg| (addr_reg, true))
            .collect();

        for instr in &function.instructions {
            match instr {
                Instruction::Load64 { dst, addr: _, .. }
                | Instruction::Load32 { dst, addr: _, .. }
                | Instruction::Load8 { dst, addr: _, .. } => {
                    if let Some(flag) = address_only_use.get_mut(dst) {
                        *flag = false;
                    }
                }
                Instruction::LoadPair {
                    dst1,
                    dst2,
                    addr: _,
                    ..
                } => {
                    if let Some(flag) = address_only_use.get_mut(dst1) {
                        *flag = false;
                    }
                    if let Some(flag) = address_only_use.get_mut(dst2) {
                        *flag = false;
                    }
                }
                Instruction::Store64 { addr: _, src, .. }
                | Instruction::Store32 { addr: _, src, .. }
                | Instruction::Store8 { addr: _, src, .. } => {
                    // 若 src 引用了栈地址寄存器，说明地址值逃逸（被当作数据存储）
                    for reg in instruction_info::operand_registers(src) {
                        if let Some(flag) = address_only_use.get_mut(&reg) {
                            *flag = false;
                        }
                    }
                }
                Instruction::StorePair {
                    addr: _,
                    src1,
                    src2,
                    ..
                } => {
                    if let Some(flag) = address_only_use.get_mut(src1) {
                        *flag = false;
                    }
                    if let Some(flag) = address_only_use.get_mut(src2) {
                        *flag = false;
                    }
                }
                Instruction::Alloc { .. } => {
                    // Alloc 定义地址寄存器本身，不视为非地址用途
                }
                _ => {
                    for reg in instruction_info::used_registers(instr)
                        .into_iter()
                        .chain(instruction_info::defined_registers(instr))
                    {
                        if let Some(flag) = address_only_use.get_mut(&reg) {
                            *flag = false;
                        }
                    }
                }
            }
        }

        let mut transformer = IndexInstructionTransformer::new();

        // 1) 改写所有 8 种 Load/Store 指令的 addr 字段（针对 address_only_use=true 的寄存器）
        for (i, instr) in function.instructions.iter().enumerate() {
            let mut rewritten: Option<Instruction> = None;
            match instr {
                Instruction::Load64 { addr, .. } => {
                    if let Some(&base_off) = slot_offset_map.get(addr) {
                        if address_only_use.get(addr).copied().unwrap_or(false) {
                            let mut new_i = instr.clone();
                            if let Instruction::Load64 {
                                addr: a,
                                offset: off,
                                ..
                            } = &mut new_i
                            {
                                *a = fp;
                                *off += base_off;
                            }
                            rewritten = Some(new_i);
                        }
                    }
                }
                Instruction::Load32 { addr, .. } => {
                    if let Some(&base_off) = slot_offset_map.get(addr) {
                        if address_only_use.get(addr).copied().unwrap_or(false) {
                            let mut new_i = instr.clone();
                            if let Instruction::Load32 {
                                addr: a,
                                offset: off,
                                ..
                            } = &mut new_i
                            {
                                *a = fp;
                                *off += base_off;
                            }
                            rewritten = Some(new_i);
                        }
                    }
                }
                Instruction::Load8 { addr, .. } => {
                    if let Some(&base_off) = slot_offset_map.get(addr) {
                        if address_only_use.get(addr).copied().unwrap_or(false) {
                            let mut new_i = instr.clone();
                            if let Instruction::Load8 {
                                addr: a,
                                offset: off,
                                ..
                            } = &mut new_i
                            {
                                *a = fp;
                                *off += base_off;
                            }
                            rewritten = Some(new_i);
                        }
                    }
                }
                Instruction::Store64 { addr, .. } => {
                    if let Some(&base_off) = slot_offset_map.get(addr) {
                        if address_only_use.get(addr).copied().unwrap_or(false) {
                            let mut new_i = instr.clone();
                            if let Instruction::Store64 {
                                addr: a,
                                offset: off,
                                ..
                            } = &mut new_i
                            {
                                *a = fp;
                                *off += base_off;
                            }
                            rewritten = Some(new_i);
                        }
                    }
                }
                Instruction::Store32 { addr, .. } => {
                    if let Some(&base_off) = slot_offset_map.get(addr) {
                        if address_only_use.get(addr).copied().unwrap_or(false) {
                            let mut new_i = instr.clone();
                            if let Instruction::Store32 {
                                addr: a,
                                offset: off,
                                ..
                            } = &mut new_i
                            {
                                *a = fp;
                                *off += base_off;
                            }
                            rewritten = Some(new_i);
                        }
                    }
                }
                Instruction::Store8 { addr, .. } => {
                    if let Some(&base_off) = slot_offset_map.get(addr) {
                        if address_only_use.get(addr).copied().unwrap_or(false) {
                            let mut new_i = instr.clone();
                            if let Instruction::Store8 {
                                addr: a,
                                offset: off,
                                ..
                            } = &mut new_i
                            {
                                *a = fp;
                                *off += base_off;
                            }
                            rewritten = Some(new_i);
                        }
                    }
                }
                Instruction::LoadPair { addr, .. } => {
                    if let Some(&base_off) = slot_offset_map.get(addr) {
                        if address_only_use.get(addr).copied().unwrap_or(false) {
                            let mut new_i = instr.clone();
                            if let Instruction::LoadPair {
                                addr: a,
                                offset: off,
                                ..
                            } = &mut new_i
                            {
                                *a = fp;
                                *off += base_off;
                            }
                            rewritten = Some(new_i);
                        }
                    }
                }
                Instruction::StorePair { addr, .. } => {
                    if let Some(&base_off) = slot_offset_map.get(addr) {
                        if address_only_use.get(addr).copied().unwrap_or(false) {
                            let mut new_i = instr.clone();
                            if let Instruction::StorePair {
                                addr: a,
                                offset: off,
                                ..
                            } = &mut new_i
                            {
                                *a = fp;
                                *off += base_off;
                            }
                            rewritten = Some(new_i);
                        }
                    }
                }
                _ => {}
            }
            if let Some(new_i) = rewritten {
                transformer.replace(i, new_i);
            }
        }

        // 2) 将地址逃逸的 Alloc 替换为 `Add dst, FP, base_off`；移除纯寻址 Alloc
        let mut alloc_indices_to_remove: Vec<usize> = vec![];
        for (i, instr) in function.instructions.iter().enumerate() {
            if let Instruction::Alloc {
                dst,
                allocation_type,
                ..
            } = instr
            {
                if allocation_type.is_stack() {
                    if let Some(&base_off) = alloc_offset_map.get(&i) {
                        if address_only_use.get(dst).copied().unwrap_or(false) {
                            alloc_indices_to_remove.push(i);
                        } else {
                            transformer.replace(
                                i,
                                Instruction::Add {
                                    dst: *dst,
                                    src1: Operand::Register { id: fp },
                                    src2: Operand::Immediate { value: base_off },
                                    span: Span::dummy(),
                                },
                            );
                        }
                    }
                }
            }
        }

        alloc_indices_to_remove.sort_unstable_by(|a, b| b.cmp(a));
        for idx in alloc_indices_to_remove {
            transformer.remove(idx);
        }

        transformer.apply_to_function(function);
    }
}

impl FunctionPass for StackFrameLayoutPass {
    fn name(&self) -> &str {
        "stack-frame-layout"
    }

    fn description(&self) -> &str {
        "栈帧布局 - 统一栈帧管理和优化栈槽复用"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        analyses: &mut AnalysisManager,
    ) -> PassResult {
        // 总是同步目标架构的 CallingConvention（支持交叉编译）
        self.0 = analyses.get_calling_convention();
        info!("🎯 StackFrameLayout: 函数 {}", function.name);

        // 1) 收集所有栈槽
        let mut slots = self.collect_stack_slots(function);
        if slots.is_empty() {
            return PassResult::Unchanged;
        }

        // 2) 基于 CFG + DefUse + Liveness 计算精确生存期
        let (lifetimes, def_use) = self.compute_dataflow_lifetimes(function);
        self.compute_live_ranges_from_lifetimes(function, &mut slots, &lifetimes, def_use.as_ref());

        // 3) 先移除死 Alloc；若有移除，立即重新收集 slots 与 lifetimes，彻底消除 stale alloc_index 问题
        let dead_allocs: Vec<usize> = slots
            .iter()
            .filter(|s| s.start.is_none() || s.end.is_none())
            .map(|s| s.alloc_index)
            .collect();

        if !dead_allocs.is_empty() {
            let mut transformer = IndexInstructionTransformer::new();
            let mut sorted_dead = dead_allocs;
            sorted_dead.sort_unstable_by(|a, b| b.cmp(a));
            for idx in sorted_dead {
                transformer.remove(idx);
            }
            transformer.apply_to_function(function);

            // 重新收集并重算生存期，保证每个 alloc_index 与当前指令数组严格一致
            slots = self.collect_stack_slots(function);
            if slots.is_empty() {
                function.stack_frame_size = 0;
                return PassResult::Changed;
            }
            let (lifetimes_after, def_use_after) = self.compute_dataflow_lifetimes(function);
            self.compute_live_ranges_from_lifetimes(
                function,
                &mut slots,
                &lifetimes_after,
                def_use_after.as_ref(),
            );
        }

        let mut used_slots: Vec<_> = slots
            .into_iter()
            .filter(|s| s.start.is_some() && s.end.is_some())
            .collect();

        if used_slots.is_empty() {
            function.stack_frame_size = 0;
            return PassResult::Changed;
        }

        // 4) 线性扫描分配负偏移（相对 FP），按 (start, alloc_index) 确定性排序
        used_slots.sort_by_key(|s| (s.start.unwrap(), s.alloc_index));
        let mut allocator = SlotAllocator::default();
        let mut offset_map: HashMap<Register, i64> = HashMap::new();
        let mut alloc_offset_map: HashMap<usize, i64> = HashMap::new();

        // 若同一寄存器存在多个 Alloc（理论上极少），记录每个 Alloc 的独立偏移；
        // 对有唯一 Alloc 的寄存器写入 offset_map。
        let mut seen_regs: HashSet<Register> = HashSet::new();
        for slot in &used_slots {
            let start = slot.start.unwrap();
            let end = slot.end.unwrap();

            allocator.expire_old_intervals(start);
            let offset = allocator.allocate(slot.size, slot.alignment);
            allocator.add_active(slot.addr_reg, end, offset, slot.size, slot.alignment);

            // 确保该栈槽在 StackSlotTable 中有记录，并写入计算好的 FP 偏移
            if function.stack_slots.get(&slot.addr_reg).is_none() {
                let kind = if let Register::Virtual(id) = slot.addr_reg {
                    if id >= 1_000_000 && id < 2_000_000 {
                        StackSlotKind::Spill(id - 1_000_000)
                    } else {
                        StackSlotKind::Local
                    }
                } else {
                    StackSlotKind::Local
                };
                function
                    .stack_slots
                    .register(slot.addr_reg, kind, slot.size, slot.alignment);
            }
            function
                .stack_slots
                .set_fp_offset(slot.addr_reg, offset, slot.size, slot.alignment);

            if seen_regs.insert(slot.addr_reg) {
                offset_map.insert(slot.addr_reg, offset);
            }
            alloc_offset_map.insert(slot.alloc_index, offset);
            debug!(
                "  - 分配槽 {:?} (idx {}): offset {}, range [{}-{}]",
                slot.addr_reg, slot.alloc_index, offset, start, end
            );
        }

        // 5) 一次性计算对齐后的 stack_frame_size（至少 16 字节对齐）
        let raw_frame_size = (-allocator.current_neg_offset) as usize;
        let frame_align = self.0.stack_alignment.max(16);
        function.stack_frame_size = raw_frame_size.div_ceil(frame_align) * frame_align;

        // 6) 将所有栈槽引用下沉为 [FP + offset] 或 Add dst, FP, offset
        self.lower_to_fp_offsets(function, &offset_map, &alloc_offset_map);

        // 7) 通过 StackSlotTable 将所有 Spill 槽偏移同步至 function.spill_slot_offsets
        for (_, entry) in function.stack_slots.iter() {
            if let (StackSlotKind::Spill(slot_id), Some(fp_offset)) = (entry.kind, entry.fp_offset)
            {
                function.spill_slot_offsets.insert(slot_id, fp_offset);
                info!("  - Spill slot {} -> FP offset {}", slot_id, fp_offset);
            }
        }

        info!(
            "✅ StackFrameLayout 完成，frame_size={}，槽数量={}",
            function.stack_frame_size,
            alloc_offset_map.len()
        );
        PassResult::Changed
    }

    fn required_analyses(&self) -> Vec<&'static str> {
        vec![]
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["cfg", "def-use", "liveness", "lifetime-analysis"]
    }
}

trait AllocationTypeExt {
    fn is_stack(&self) -> bool;
}

impl AllocationTypeExt for crate::AllocationType {
    fn is_stack(&self) -> bool {
        matches!(self, crate::AllocationType::Stack)
    }
}
