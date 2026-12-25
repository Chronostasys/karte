pub mod lifetime_analysis;
pub mod linear_scan;
pub mod types;

// 重新导出主要类型，方便外部使用
pub use lifetime_analysis::LifetimeAnalyzer;
pub use linear_scan::{LinearScanAllocator, LinearScanOptions};
pub use types::*;

use super::analysis::{
    ControlFlowAnalysis, ControlFlowGraph, DefUseAnalysis, DefUseChains, LivenessAnalysis,
    LivenessAnalysisPass,
};
use super::instruction_info;
use super::{AnalysisManager, AnalysisPass, FunctionPass, PassResult};
use crate::{
    AllocationType, IndexInstructionTransformer, Instruction, LirFunction, Operand, Register,
    StackSlotKind,
};
use karte_common::calling_convention::PhysicalRegister;
use karte_diagnostics::Span;
use log::{debug, info};
use std::collections::{HashMap, HashSet};

/// 判断调用约定是否为 x86_64 System V ABI（只有 x86_64 的 `idiv` 会隐式破坏 RDX=2）
#[inline]
fn is_x86_64_cc(cc: &CallingConvention) -> bool {
    cc.argument_registers == [7u8, 6, 2, 1, 8, 9]
}

/// x86_64 RDX 物理寄存器编号（仅在 `is_x86_64_cc` 为真时有效）
const X86_64_RDX: PhysicalRegister = 2;

/// 分配目标
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllocationTarget {
    /// 分配到物理寄存器
    Register(u8),
    /// 溢出到栈槽（1-based slot_id）
    Spill(usize),
}

/// 扫描线活跃度跟踪器（O(N + V log V) 替代 O(N * V) 逐指令 HashSet 克隆）
struct SweepLineLiveness {
    /// 已按 `(pos, !is_start)` 排序的事件：`(pos, is_start, reg)`
    events: Vec<(usize, bool, Register)>,
    cursor: usize,
    /// 当前活跃的虚拟寄存器集合
    active_vregs: HashSet<Register>,
    /// 每个物理寄存器当前被多少活跃虚拟寄存器占用（O(1) 冲突查询）
    active_phys_counts: HashMap<PhysicalRegister, usize>,
    /// 每个寄存器的最大活跃结束位置（O(1) 判断后续是否还会被使用）
    max_end: HashMap<Register, usize>,
}

impl SweepLineLiveness {
    fn new(
        lifetimes: &[RegisterLifetime],
        allocation_map: &HashMap<Register, AllocationTarget>,
    ) -> Self {
        let mut events: Vec<(usize, bool, Register)> = Vec::with_capacity(lifetimes.len() * 2);
        let mut max_end: HashMap<Register, usize> = HashMap::with_capacity(lifetimes.len());

        for lt in lifetimes {
            max_end
                .entry(lt.register)
                .and_modify(|e| *e = (*e).max(lt.end))
                .or_insert(lt.end);

            if !lt.live_ranges.is_empty() {
                for &(s, e) in &lt.live_ranges {
                    events.push((s, true, lt.register));
                    events.push((e.saturating_add(1), false, lt.register));
                }
            } else {
                events.push((lt.start, true, lt.register));
                events.push((lt.end.saturating_add(1), false, lt.register));
            }
        }

        // 同一位置先处理 start，再处理 end（保留闭区间边界语义）
        events.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));

        let _ = allocation_map;
        Self {
            events,
            cursor: 0,
            active_vregs: HashSet::new(),
            active_phys_counts: HashMap::new(),
            max_end,
        }
    }

    /// 推进扫描线到指定指令位置 `pos`（均摊 O(1)）
    fn advance_to(
        &mut self,
        pos: usize,
        allocation_map: &HashMap<Register, AllocationTarget>,
    ) {
        while self.cursor < self.events.len() && self.events[self.cursor].0 <= pos {
            let (_, is_start, reg) = self.events[self.cursor];
            self.cursor += 1;

            if is_start {
                if self.active_vregs.insert(reg) {
                    if let Some(AllocationTarget::Register(phys)) = allocation_map.get(&reg) {
                        *self.active_phys_counts.entry(*phys).or_insert(0) += 1;
                    } else if let Register::Physical(phys) = reg {
                        *self.active_phys_counts.entry(phys).or_insert(0) += 1;
                    }
                }
            } else if self.active_vregs.remove(&reg) {
                if let Some(AllocationTarget::Register(phys)) = allocation_map.get(&reg) {
                    if let Some(c) = self.active_phys_counts.get_mut(phys) {
                        *c = c.saturating_sub(1);
                    }
                } else if let Register::Physical(phys) = reg {
                    if let Some(c) = self.active_phys_counts.get_mut(&phys) {
                        *c = c.saturating_sub(1);
                    }
                }
            }
        }
    }

    #[inline]
    fn is_vreg_live(&self, reg: Register) -> bool {
        self.active_vregs.contains(&reg)
    }

    #[inline]
    fn is_phys_live(&self, phys: PhysicalRegister) -> bool {
        self.active_phys_counts
            .get(&phys)
            .copied()
            .unwrap_or(0)
            > 0
    }

    #[inline]
    fn is_used_after(&self, reg: Register, instruction_index: usize) -> bool {
        self.max_end
            .get(&reg)
            .copied()
            .map(|end| end > instruction_index)
            .unwrap_or(false)
    }
}

/// 遵循调用约定的栈式/基础寄存器分配 Pass（同时为 `LinearScanRegisterAllocation` 提供溢出重写与栈槽管理基础设施）
pub struct SimpleStackRegisterAllocation {
    /// 调用约定
    calling_convention: CallingConvention,
    /// 当前溢出的寄存器计数
    spill_counter: usize,
    /// 溢出槽 id -> 槽地址寄存器（通过 `function.new_register()` + `StackSlotTable` 创建）
    spill_slot_addr_map: HashMap<usize, Register>,
    /// 临时物理寄存器 -> scratch 槽地址寄存器（用于保存/恢复临时寄存器）
    scratch_slot_addr_map: HashMap<PhysicalRegister, Register>,
    /// 本次分配中识别出的栈地址寄存器集合（用于重写阶段区分地址与数据）
    stack_address_registers: HashSet<Register>,
    /// 溢出重加载阶段实际动用过的所有临时物理寄存器（必须计入 `function.used_regs` 以确保 callee-saved 正确保存）
    used_scratch_regs: HashSet<PhysicalRegister>,
}

impl Default for SimpleStackRegisterAllocation {
    fn default() -> Self {
        Self::new()
    }
}

impl SimpleStackRegisterAllocation {
    pub fn new() -> Self {
        Self {
            calling_convention: CallingConvention::standard(),
            spill_counter: 0,
            spill_slot_addr_map: HashMap::new(),
            scratch_slot_addr_map: HashMap::new(),
            stack_address_registers: HashSet::new(),
            used_scratch_regs: HashSet::new(),
        }
    }

    /// 获取当前使用的调用约定
    pub fn calling_convention(&self) -> &CallingConvention {
        &self.calling_convention
    }

    fn reset_state(&mut self) {
        self.spill_counter = 0;
        self.spill_slot_addr_map.clear();
        self.scratch_slot_addr_map.clear();
        self.stack_address_registers.clear();
        self.used_scratch_regs.clear();
    }
}

impl FunctionPass for SimpleStackRegisterAllocation {
    fn name(&self) -> &str {
        "simple-stack-register-allocation"
    }

    fn description(&self) -> &str {
        "简单栈寄存器分配 - 将虚拟寄存器映射到物理寄存器或栈位置"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        analyses: &mut AnalysisManager,
    ) -> PassResult {
        self.calling_convention = analyses.get_calling_convention();
        info!("🎯 开始遵循调用约定的寄存器分配：{}", function.name);
        self.reset_state();

        // 预处理：x86_64 下若含 Div/Mod，先把 RDX 传参（参数 index=2）在生命周期分析前移出
        let rdx_moved_param = self.pre_move_x86_rdx_param_if_needed(function);

        let virtual_registers = self.collect_virtual_registers(function);
        let (lifetimes, register_types) = self.compute_dataflow_lifetimes(function);

        self.stack_address_registers = register_types
            .iter()
            .filter_map(|(&reg, &ty)| {
                if ty == RegisterType::StackAddress {
                    Some(reg)
                } else {
                    None
                }
            })
            .collect();

        let allocation_map = self.build_calling_convention_allocation_map(
            function,
            &virtual_registers,
            &lifetimes,
            &register_types,
            rdx_moved_param,
        );

        let result =
            self.apply_allocation_with_spilling(function, &allocation_map, &lifetimes);

        match result {
            PassResult::Unchanged | PassResult::Changed => {
                let used_registers = self.analyze_register_usage(function, &allocation_map);
                function.set_used_regs(used_registers);

                let allocation_result = self.build_allocation_result(
                    &allocation_map,
                    &virtual_registers,
                    &register_types,
                );
                analyses.store_result(
                    "register-allocation".to_string(),
                    Box::new(allocation_result),
                );
                result
            }
            PassResult::Failed(_) => result,
        }
    }

    fn required_analyses(&self) -> Vec<&'static str> {
        vec![]
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["def-use", "liveness", "lifetime-analysis"]
    }
}

impl SimpleStackRegisterAllocation {
    /// 在生命周期分析**之前**处理 x86_64 `Div`/`Mod` 隐式破坏 RDX(r2) 的参数冲突。
    ///
    /// - 仅在 `is_x86_64_cc(&self.calling_convention)` 为真且函数含 `Div`/`Mod` 时生效；
    ///   AArch64 (`X2`) 与 RISC-V (`a2`) 绝不触碰寄存器 2。
    /// - 绝不在生命周期计算之后修改 `function.instructions`。
    fn pre_move_x86_rdx_param_if_needed(&self, function: &mut LirFunction) -> Option<Register> {
        if !is_x86_64_cc(&self.calling_convention) {
            return None;
        }
        let has_div_mod = function
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Div { .. } | Instruction::Mod { .. }));
        if !has_div_mod {
            return None;
        }

        // 在 x86_64 System V ABI ([7, 6, 2, 1, 8, 9]) 中，参数索引 2 位于 RDX(2)
        let rdx_param_idx = self
            .calling_convention
            .argument_registers
            .iter()
            .position(|&r| r == X86_64_RDX)?;
        let param_reg = *function.parameter_registers.get(rdx_param_idx)?;
        if !param_reg.is_virtual() {
            return None;
        }

        // 在函数入口第一个 Label 之后插入 `mov param_reg, Physical(RDX)`，
        // 使后续生命周期分析与线性扫描以精确的指令索引为 param_reg 分配安全的非 RDX 寄存器（或溢出）
        let insert_pos = function
            .instructions
            .iter()
            .position(|inst| matches!(inst, Instruction::Label { .. }))
            .map(|p| p + 1)
            .unwrap_or(0);
        function.instructions.insert(
            insert_pos,
            Instruction::Move {
                dst: param_reg,
                src: Operand::Register {
                    id: Register::Physical(X86_64_RDX),
                },
                span: Span::dummy(),
            },
        );
        info!(
            "  ⚠️ x86_64 Div/Mod 预处理：在入口 pos={} 插入 {:?} <- RDX(r2) Move",
            insert_pos, param_reg
        );
        Some(param_reg)
    }

    /// 计算 CFG + DefUse + Liveness 数据流精确生命周期（失败时自动回退至 `analyze_simple`）
    fn compute_dataflow_lifetimes(
        &self,
        function: &LirFunction,
    ) -> (Vec<RegisterLifetime>, HashMap<Register, RegisterType>) {
        let analyzer = LifetimeAnalyzer::new(self.calling_convention.clone());
        let empty_am = AnalysisManager::new();

        let cfg_res = ControlFlowAnalysis::new().analyze_function(function, &empty_am);
        let def_use_res = DefUseAnalysis::new().analyze_function(function, &empty_am);

        if let (Ok(cfg_box), Ok(du_box)) = (cfg_res, def_use_res) {
            let mut local_am = AnalysisManager::new();
            local_am.store_calling_convention(self.calling_convention.clone());
            local_am.store_result("cfg".to_string(), cfg_box);
            local_am.store_result("def-use".to_string(), du_box);

            if let Ok(live_box) =
                LivenessAnalysisPass::new().analyze_function(function, &local_am)
            {
                let cfg = local_am.get_result::<ControlFlowGraph>("cfg").unwrap();
                let def_use = local_am.get_result::<DefUseChains>("def-use").unwrap();
                let liveness = live_box
                    .as_any()
                    .downcast_ref::<LivenessAnalysis>()
                    .unwrap();
                return analyzer.analyze_with_liveness(function, cfg, def_use, liveness);
            }
        }

        analyzer.analyze_simple(function)
    }

    /// 收集函数中所有出现的虚拟寄存器（基于权威的 `instruction_info`）
    fn collect_virtual_registers(&self, function: &LirFunction) -> Vec<Register> {
        let mut registers = HashSet::new();

        for &param in &function.parameter_registers {
            if !self.calling_convention.is_special_register(param) {
                registers.insert(param);
            }
        }

        for instruction in &function.instructions {
            for def_reg in instruction_info::defined_registers(instruction) {
                if !self.calling_convention.is_special_register(def_reg) {
                    registers.insert(def_reg);
                }
            }
            for used_reg in instruction_info::used_registers(instruction) {
                if !self.calling_convention.is_special_register(used_reg) {
                    registers.insert(used_reg);
                }
            }
        }

        let mut sorted_registers: Vec<Register> = registers.into_iter().collect();
        sorted_registers.sort_unstable_by_key(|reg| reg.id());
        sorted_registers
    }

    /// 单趟 O(N) 识别所有存在“非纯内存寻址用途”的寄存器集合（支持全部 8 种 Load/Store 宽度）
    fn collect_non_address_used_regs(&self, function: &LirFunction) -> HashSet<Register> {
        let mut non_addr = HashSet::new();
        for instruction in &function.instructions {
            match instruction {
                Instruction::Load64 { dst, .. }
                | Instruction::Load32 { dst, .. }
                | Instruction::Load8 { dst, .. } => {
                    non_addr.insert(*dst);
                }
                Instruction::LoadPair { dst1, dst2, .. } => {
                    non_addr.insert(*dst1);
                    non_addr.insert(*dst2);
                }
                Instruction::Store64 { src, .. }
                | Instruction::Store32 { src, .. }
                | Instruction::Store8 { src, .. } => {
                    for reg in instruction_info::operand_registers(src) {
                        non_addr.insert(reg);
                    }
                }
                Instruction::StorePair { src1, src2, .. } => {
                    non_addr.insert(*src1);
                    non_addr.insert(*src2);
                }
                Instruction::Alloc { .. } => {
                    // Alloc 定义栈槽地址本身，不是非地址用途
                }
                _ => {
                    for reg in instruction_info::used_registers(instruction) {
                        non_addr.insert(reg);
                    }
                    for reg in instruction_info::defined_registers(instruction) {
                        non_addr.insert(reg);
                    }
                }
            }
        }
        non_addr
    }

    /// 收集 Call/CallIndirect 参数传递链上的虚拟寄存器（与 InstructionLoweringPass 配合，避免被复用覆盖）
    fn collect_call_arg_operand_registers(&self, function: &LirFunction) -> HashSet<Register> {
        let mut protected: HashSet<Register> = HashSet::new();
        let mut worklist: Vec<Register> = Vec::new();

        // 反向邻接表：dst -> Vec<src>（仅跟踪 Move 与 Load64），O(N) 一次构建，避免 O(N^2) 不动点扫描
        let mut move_load_srcs: HashMap<Register, Vec<Register>> = HashMap::new();

        for inst in &function.instructions {
            match inst {
                Instruction::Call {
                    args, arg_operands, ..
                }
                | Instruction::CallIndirect {
                    args, arg_operands, ..
                } => {
                    for op in arg_operands {
                        if let Operand::Register { id } = op {
                            if id.is_virtual() && protected.insert(*id) {
                                worklist.push(*id);
                            }
                        }
                    }
                    for reg in args {
                        if reg.is_virtual() && protected.insert(*reg) {
                            worklist.push(*reg);
                        }
                    }
                }
                Instruction::Move { dst, src, .. } => {
                    if dst.is_virtual() {
                        if let Operand::Register { id } = src {
                            if id.is_virtual() {
                                move_load_srcs.entry(*dst).or_default().push(*id);
                            }
                        }
                    }
                }
                Instruction::Load64 { dst, addr, .. } => {
                    if dst.is_virtual() && addr.is_virtual() {
                        move_load_srcs.entry(*dst).or_default().push(*addr);
                    }
                }
                _ => {}
            }
        }

        while let Some(reg) = worklist.pop() {
            if let Some(srcs) = move_load_srcs.get(&reg) {
                for &s in srcs {
                    if protected.insert(s) {
                        worklist.push(s);
                    }
                }
            }
        }

        protected
    }

    /// 查找函数的返回值虚拟寄存器
    fn find_return_register(&self, function: &LirFunction) -> Option<Register> {
        for instruction in &function.instructions {
            if let Instruction::Return {
                value: Some(reg), ..
            } = instruction
            {
                if reg.is_virtual() {
                    return Some(*reg);
                }
            }
        }
        None
    }

    /// SimpleStackRegisterAllocation 的基础分配映射（委托给 `LinearScanAllocator` 的确定性路径，避免重复维护两套有 bug 的分配器）
    fn build_calling_convention_allocation_map(
        &mut self,
        function: &LirFunction,
        virtual_registers: &[Register],
        lifetimes: &[RegisterLifetime],
        register_types: &HashMap<Register, RegisterType>,
        rdx_moved_param: Option<Register>,
    ) -> HashMap<Register, AllocationTarget> {
        let mut options = self.build_linear_scan_options(
            function,
            lifetimes,
            register_types,
            rdx_moved_param,
            false,
        );
        // SimpleStack 模式下仍使用 LinearScanAllocator，但使用默认无权重策略
        options.spill_weights.clear();

        let mut adjusted_lifetimes = lifetimes.to_vec();
        if let Some(moved) = rdx_moved_param {
            for lt in &mut adjusted_lifetimes {
                if lt.register == moved {
                    lt.is_function_parameter = false;
                    lt.parameter_index = None;
                    lt.register_type = RegisterType::Data;
                }
            }
        }

        let mut allocator = LinearScanAllocator::new(self.calling_convention.clone());
        let ra_res =
            allocator.allocate_with_options(adjusted_lifetimes, register_types.clone(), options);
        let mut allocation_map = HashMap::with_capacity(virtual_registers.len());
        for (&reg, &phys) in &ra_res.register_mapping {
            if reg.is_virtual() {
                allocation_map.insert(reg, AllocationTarget::Register(phys));
            }
        }
        for (&reg, slot) in &ra_res.spilled_registers {
            if reg.is_virtual() {
                allocation_map.insert(reg, AllocationTarget::Spill(slot.slot_id));
            }
        }
        allocation_map
    }

    /// 构建 `LinearScanOptions`：包含 ABI 固定约束、x86_64 RDX 禁令、纯栈地址跳过、
    /// Move 复制合并提示、以及基于 CFG 回边的循环深度加权溢出成本。
    fn build_linear_scan_options(
        &self,
        function: &LirFunction,
        lifetimes: &[RegisterLifetime],
        register_types: &HashMap<Register, RegisterType>,
        rdx_moved_param: Option<Register>,
        enable_loop_weights_and_coalescing: bool,
    ) -> LinearScanOptions {
        let mut options = LinearScanOptions {
            first_spill_slot_id: 1,
            ..Default::default()
        };

        // 1. 函数参数预分配（寄存器传递 vs 虚拟栈传递）
        let overflow_regs = self.calling_convention.overflow_argument_registers();
        let register_limit = self.calling_convention.register_passing_limit();
        let mut next_fixed_spill = 1usize;

        for (i, &param_reg) in function.parameter_registers.iter().enumerate() {
            if Some(param_reg) == rdx_moved_param {
                // 已在入口通过 Move 从 RDX 移出：禁止再分配回 RDX(2)
                options
                    .forbidden_regs
                    .entry(param_reg)
                    .or_default()
                    .insert(X86_64_RDX);
                continue;
            }
            if i < register_limit {
                let physical_reg = if i < self.calling_convention.argument_registers.len() {
                    self.calling_convention.argument_registers[i]
                } else {
                    overflow_regs[i - self.calling_convention.argument_registers.len()]
                };
                options.fixed_regs.insert(param_reg, physical_reg);
            } else {
                options.fixed_spills.insert(param_reg, next_fixed_spill);
                next_fixed_spill += 1;
            }
        }

        // 2. CallIndirect.function_register & JumpRegister.target_register 固定约束
        let mut clobber_positions: Vec<usize> = Vec::new();
        let mut div_mod_positions: Vec<usize> = Vec::new();
        let is_x86 = is_x86_64_cc(&self.calling_convention);

        for (idx, inst) in function.instructions.iter().enumerate() {
            if instruction_info::clobbers_caller_saved_registers(inst) {
                clobber_positions.push(idx);
            }
            if is_x86 && matches!(inst, Instruction::Div { .. } | Instruction::Mod { .. }) {
                div_mod_positions.push(idx);
            }
            match inst {
                Instruction::CallIndirect {
                    function_register, ..
                } => {
                    if function_register.is_virtual()
                        && !options.fixed_regs.contains_key(function_register)
                        && !options.fixed_spills.contains_key(function_register)
                    {
                        options.fixed_regs.insert(
                            *function_register,
                            self.calling_convention.effect_resume_temp,
                        );
                    }
                }
                Instruction::JumpRegister {
                    target_register, ..
                } => {
                    if target_register.is_virtual()
                        && !options.fixed_regs.contains_key(target_register)
                        && !options.fixed_spills.contains_key(target_register)
                    {
                        options.fixed_regs.insert(
                            *target_register,
                            self.calling_convention.effect_resume_temp,
                        );
                    }
                }
                _ => {}
            }
        }

        // 3. 返回值寄存器软偏好（仅当未跨调用/运行时 clobber 时优先分配 return_register）
        if let Some(return_reg) = self.find_return_register(function) {
            if !options.fixed_regs.contains_key(&return_reg)
                && !options.fixed_spills.contains_key(&return_reg)
            {
                let crosses_clobber = lifetimes
                    .iter()
                    .find(|lt| lt.register == return_reg)
                    .map(|lt| {
                        clobber_positions
                            .iter()
                            .any(|&pos| pos >= lt.start && pos <= lt.end)
                    })
                    .unwrap_or(true);
                if !crosses_clobber {
                    options
                        .preferred_regs
                        .insert(return_reg, self.calling_convention.return_register);
                }
            }
        }

        // 4. x86_64 专用：跨越 Div/Mod 的虚拟寄存器禁止分配到 RDX(2)
        if is_x86 && !div_mod_positions.is_empty() {
            for lt in lifetimes {
                if !lt.register.is_virtual() {
                    continue;
                }
                // 二分查找第一个 >= lt.start 的 Div/Mod 位置，O(log D)
                let idx = div_mod_positions.partition_point(|&p| p < lt.start);
                let mut crosses = false;
                for &pos in &div_mod_positions[idx..] {
                    if pos > lt.end {
                        break;
                    }
                    if lt.is_live_at(pos) {
                        crosses = true;
                        break;
                    }
                }
                if crosses {
                    options
                        .forbidden_regs
                        .entry(lt.register)
                        .or_default()
                        .insert(X86_64_RDX);
                }
            }
        }

        // 5. 标记严格跨越函数调用/运行时 clobber 的虚拟寄存器（引导分配器优先分配 callee-saved，避免循环内反复保存/恢复）
        //    注：由于 LivenessAnalysis 与 LifetimeAnalyzer 已通过 instruction_info::used_registers 精确包含
        //    Call/CallIndirect 的所有 arg_operands，不再使用会永久锁死物理寄存器的 legacy `protected_no_reuse`。
        if !clobber_positions.is_empty() {
            for lt in lifetimes {
                if !lt.register.is_virtual() {
                    continue;
                }
                // 仅当某 clobber 严格位于 (lt.start, lt.end) 内部且 lt 在该点活跃时才视为跨调用
                let idx = clobber_positions.partition_point(|&p| p <= lt.start);
                for &pos in &clobber_positions[idx..] {
                    if pos >= lt.end {
                        break;
                    }
                    if lt.is_live_at(pos) {
                        options.crosses_call.insert(lt.register);
                        break;
                    }
                }
            }
        }

        // 6. 纯地址用途的 StackAddress 跳过寄存器分配（直接由 StackFrameLayout 下沉为 [FP+off]）
        let non_addr_used = self.collect_non_address_used_regs(function);
        for (&reg, &ty) in register_types {
            if ty == RegisterType::StackAddress && !non_addr_used.contains(&reg) {
                options.skip_registers.insert(reg);
            }
        }

        // 7. 循环深度加权溢出成本 & Move 复制合并提示
        if enable_loop_weights_and_coalescing {
            let n = function.instructions.len();
            // 扫描回边并用差分数组 O(N) 计算每条指令的循环嵌套深度
            let mut label_pos: HashMap<usize, usize> = HashMap::new();
            for (i, inst) in function.instructions.iter().enumerate() {
                if let Instruction::Label { id, .. } = inst {
                    label_pos.insert(id.0, i);
                }
            }
            let mut depth_diff = vec![0i32; n + 1];
            for (i, inst) in function.instructions.iter().enumerate() {
                if let Some(target) = instruction_info::jump_target(inst) {
                    if let Some(&tpos) = label_pos.get(&target.0) {
                        if tpos <= i {
                            depth_diff[tpos] += 1;
                            if i + 1 < depth_diff.len() {
                                depth_diff[i + 1] -= 1;
                            }
                        }
                    }
                }
            }
            let mut instr_weight = vec![1.0f64; n];
            let mut cur_depth = 0i32;
            for i in 0..n {
                cur_depth += depth_diff[i];
                let d = cur_depth.clamp(0, 6);
                instr_weight[i] = 10.0f64.powi(d);
            }

            // 单趟 O(N) 累加每个虚拟寄存器的循环加权引用成本并收集 Move 合并提示
            for (i, inst) in function.instructions.iter().enumerate() {
                let w = instr_weight[i];
                for reg in instruction_info::defined_registers(inst) {
                    if reg.is_virtual() {
                        *options.spill_weights.entry(reg).or_insert(0.0) += w;
                    }
                }
                for reg in instruction_info::used_registers(inst) {
                    if reg.is_virtual() {
                        *options.spill_weights.entry(reg).or_insert(0.0) += w;
                    }
                }
                if let Instruction::Move {
                    dst,
                    src: Operand::Register { id: src_reg },
                    ..
                } = inst
                {
                    if dst.is_virtual() && src_reg.is_virtual() && dst != src_reg {
                        options.move_hints.entry(*dst).or_default().push(*src_reg);
                        options.move_hints.entry(*src_reg).or_default().push(*dst);
                    }
                }
            }
        }

        options
    }

    /// O(N + V log V) 应用寄存器分配结果与溢出重加载重写
    fn apply_allocation_with_spilling(
        &mut self,
        function: &mut LirFunction,
        allocation_map: &HashMap<Register, AllocationTarget>,
        lifetimes: &[RegisterLifetime],
    ) -> PassResult {
        info!("🔧 开始基于精确扫描线的寄存器重写与溢出插入");

        self.spill_slot_addr_map.clear();
        self.scratch_slot_addr_map.clear();
        self.used_scratch_regs.clear();

        let alloc_insert_pos = if matches!(function.instructions.first(), Some(Instruction::Label { .. }))
        {
            1
        } else {
            0
        };

        let mut sweep = SweepLineLiveness::new(lifetimes, allocation_map);
        let mut transformer = IndexInstructionTransformer::new();
        let mut pending_replacements: Vec<(usize, Vec<(Register, Register)>)> = Vec::new();

        // 单趟 O(N) 扫描指令并生成溢出加载/存储与临时寄存器保存/恢复
        let num_insts = function.instructions.len();
        for i in 0..num_insts {
            sweep.advance_to(i, allocation_map);
            let instruction = function.instructions[i].clone();
            self.handle_instruction_with_liveness(
                &mut transformer,
                &mut pending_replacements,
                i,
                &instruction,
                function,
                allocation_map,
                &sweep,
                alloc_insert_pos,
            );
        }

        // 确保每个被分配到溢出槽的虚拟寄存器（包含栈传参和 Call arg_operands 中跳过的寄存器）
        // 都在 function.stack_slots 中拥有对应的 StackSlotKind::Spill(slot_id) 与 Alloc(Stack)，
        // 以便 StackFrameLayoutPass 为 InstructionLoweringPass 写入完整的 spill_slot_offsets。
        let mut all_spill_slots: Vec<usize> = allocation_map
            .values()
            .filter_map(|target| match target {
                AllocationTarget::Spill(slot_id) => Some(*slot_id),
                AllocationTarget::Register(_) => None,
            })
            .collect();
        all_spill_slots.sort_unstable();
        all_spill_slots.dedup();
        for slot_id in all_spill_slots {
            self.ensure_spill_slot_addr(function, &mut transformer, slot_id, alloc_insert_pos);
        }

        // 应用溢出操作数的局部寄存器替换
        for (index, mut replacements) in pending_replacements {
            if let Some(instruction) = function.instructions.get_mut(index) {
                replacements.sort_unstable_by_key(|(old, _)| old.id());
                for (old_reg, new_reg) in replacements {
                    instruction.replace_register(old_reg, new_reg);
                }
            }
        }

        // 单趟 O(N + T) 应用所有插入/替换变换
        transformer.apply_to_function(function);

        // 单趟 O(N) 重写所有非溢出虚拟寄存器为物理寄存器
        self.rewrite_registers(function, allocation_map);

        info!("✅ 寄存器分配与溢出重写完成");
        PassResult::Changed
    }

    /// 单趟 O(N) 重写指令中的非溢出虚拟寄存器为物理寄存器
    fn rewrite_registers(
        &self,
        function: &mut LirFunction,
        allocation_map: &HashMap<Register, AllocationTarget>,
    ) {
        let non_addr_used = self.collect_non_address_used_regs(function);
        let mut replacements: HashMap<Register, Register> =
            HashMap::with_capacity(allocation_map.len());

        for (&virtual_reg, &target) in allocation_map {
            if self.stack_address_registers.contains(&virtual_reg)
                && !non_addr_used.contains(&virtual_reg)
            {
                continue;
            }
            if let AllocationTarget::Register(physical_reg) = target {
                replacements.insert(virtual_reg, Register::Physical(physical_reg));
            }
        }

        if replacements.is_empty() {
            return;
        }

        for instruction in &mut function.instructions {
            // O(1) 仅查看当前指令实际包含的寄存器，彻底避免 O(N * V) 扫描
            let mut local_regs = instruction_info::defined_registers(instruction);
            local_regs.extend(instruction_info::used_registers(instruction));
            local_regs.sort_unstable_by_key(|r| r.id());
            local_regs.dedup();

            for reg in local_regs {
                if let Some(&new_reg) = replacements.get(&reg) {
                    instruction.replace_register(reg, new_reg);
                }
            }
        }
    }

    /// 基于扫描线活跃度处理单条指令中的溢出操作数（支持多定义 `LoadPair` 与 7 输入 `Syscall6`）
    #[allow(clippy::too_many_arguments)]
    fn handle_instruction_with_liveness(
        &mut self,
        transformer: &mut IndexInstructionTransformer,
        pending_replacements: &mut Vec<(usize, Vec<(Register, Register)>)>,
        instruction_index: usize,
        instruction: &Instruction,
        function: &mut LirFunction,
        allocation_map: &HashMap<Register, AllocationTarget>,
        sweep: &SweepLineLiveness,
        alloc_insert_pos: usize,
    ) {
        let used_registers = instruction_info::used_registers(instruction);
        let def_registers = instruction_info::defined_registers(instruction);

        // Call/CallIndirect 的 args 与溢出的 arg_operands 由 InstructionLoweringPass 直接从 spill_slot_offsets 处理
        let (args_registers, arg_operand_registers): (HashSet<Register>, HashSet<Register>) =
            match instruction {
                Instruction::Call {
                    args, arg_operands, ..
                }
                | Instruction::CallIndirect {
                    args, arg_operands, ..
                } => {
                    let args_set: HashSet<Register> = args.iter().copied().collect();
                    let arg_op_set: HashSet<Register> = arg_operands
                        .iter()
                        .filter_map(|op| match op {
                            Operand::Register { id } if id.is_virtual() => Some(*id),
                            _ => None,
                        })
                        .collect();
                    (args_set, arg_op_set)
                }
                _ => (HashSet::new(), HashSet::new()),
            };

        let mut spilled_uses: Vec<Register> = Vec::new();
        let mut spilled_defs: Vec<Register> = Vec::new();
        let mut current_replacements: Vec<(Register, Register)> = Vec::new();
        let mut unavailable_registers: HashSet<PhysicalRegister> = HashSet::new();

        // 1. 分离溢出的输入操作数与非溢出输入占用的物理寄存器
        let mut seen_used: HashSet<Register> = HashSet::new();
        for &reg in &used_registers {
            if !seen_used.insert(reg) {
                continue;
            }
            if args_registers.contains(&reg) {
                if let Some(AllocationTarget::Spill(_)) = allocation_map.get(&reg) {
                    current_replacements.push((reg, Register::Physical(0)));
                }
                continue;
            }
            if arg_operand_registers.contains(&reg) {
                if let Some(AllocationTarget::Spill(_)) = allocation_map.get(&reg) {
                    // 保留虚拟寄存器给 InstructionLoweringPass 从 spill_slot_offsets 加载
                    continue;
                }
            }
            match allocation_map.get(&reg) {
                Some(AllocationTarget::Spill(_)) => {
                    spilled_uses.push(reg);
                }
                Some(AllocationTarget::Register(phys)) => {
                    unavailable_registers.insert(*phys);
                }
                None => {
                    if let Register::Physical(phys) = reg {
                        unavailable_registers.insert(phys);
                    }
                }
            }
        }

        // 2. 收集溢出的输出操作数（支持 LoadPair 双定义）与非溢出输出占用的物理寄存器
        let mut def_physical_regs: HashSet<PhysicalRegister> = HashSet::new();
        let mut seen_def: HashSet<Register> = HashSet::new();
        for &reg in &def_registers {
            if !seen_def.insert(reg) {
                continue;
            }
            match allocation_map.get(&reg) {
                Some(AllocationTarget::Spill(_)) => {
                    spilled_defs.push(reg);
                }
                Some(AllocationTarget::Register(phys)) => {
                    def_physical_regs.insert(*phys);
                }
                None => {
                    if let Register::Physical(phys) = reg {
                        def_physical_regs.insert(phys);
                    }
                }
            }
        }

        if spilled_uses.is_empty() && spilled_defs.is_empty() {
            if !current_replacements.is_empty() {
                pending_replacements.push((instruction_index, current_replacements));
            }
            return;
        }

        spilled_uses.sort_unstable_by_key(|r| r.id());
        spilled_defs.sort_unstable_by_key(|r| r.id());

        // 3. 安全分配互不冲突的临时物理寄存器（绝不覆写任何非溢出输入，允许溢出 dst 复用溢出 input 的临时寄存器）
        let temp_assignments = self.allocate_temp_registers_for_inst(
            &spilled_uses,
            &spilled_defs,
            &unavailable_registers,
            &def_physical_regs,
            sweep,
        );

        let mut spill_loads: Vec<(Register, usize, PhysicalRegister)> = Vec::new();
        let mut def_spills: Vec<(Register, usize, PhysicalRegister)> = Vec::new();
        let mut temp_registers_to_save: Vec<PhysicalRegister> = Vec::new();

        // 4. 安排输入重载
        for &used_reg in &spilled_uses {
            if let Some(AllocationTarget::Spill(slot_id)) = allocation_map.get(&used_reg) {
                let temp_phys = *temp_assignments.get(&used_reg).unwrap();
                self.used_scratch_regs.insert(temp_phys);
                spill_loads.push((used_reg, *slot_id, temp_phys));
                current_replacements.push((used_reg, Register::Physical(temp_phys)));

                if sweep.is_phys_live(temp_phys)
                    && !def_physical_regs.contains(&temp_phys)
                    && !temp_registers_to_save.contains(&temp_phys)
                {
                    temp_registers_to_save.push(temp_phys);
                }
            }
        }

        // 5. 安排输出写回（同时支持 def == use 同一寄存器的自增类指令与 LoadPair 双输出）
        for &def_reg in &spilled_defs {
            if let Some(AllocationTarget::Spill(slot_id)) = allocation_map.get(&def_reg) {
                let temp_phys = *temp_assignments.get(&def_reg).unwrap();
                self.used_scratch_regs.insert(temp_phys);
                if !current_replacements.iter().any(|(r, _)| *r == def_reg) {
                    current_replacements.push((def_reg, Register::Physical(temp_phys)));
                }

                if sweep.is_phys_live(temp_phys) && !temp_registers_to_save.contains(&temp_phys) {
                    temp_registers_to_save.push(temp_phys);
                }

                if sweep.is_used_after(def_reg, instruction_index) || !sweep.is_vreg_live(def_reg) {
                    // 若后续会被使用则必须写回溢出槽
                    if sweep.is_used_after(def_reg, instruction_index) {
                        def_spills.push((def_reg, *slot_id, temp_phys));
                    }
                }
            }
        }

        if !current_replacements.is_empty() {
            pending_replacements.push((instruction_index, current_replacements));
        }

        // 6. 指令前：保存活跃临时寄存器 -> 从溢出槽加载输入
        for &temp_reg in &temp_registers_to_save {
            let scratch_addr =
                self.ensure_scratch_slot_addr(function, transformer, temp_reg, alloc_insert_pos);
            transformer.insert(
                instruction_index,
                Instruction::Store64 {
                    addr: scratch_addr,
                    offset: 0,
                    src: Operand::Register {
                        id: Register::Physical(temp_reg),
                    },
                    span: Span::dummy(),
                },
            );
        }

        for (_used_reg, slot_id, temp_phys) in &spill_loads {
            let spill_addr =
                self.ensure_spill_slot_addr(function, transformer, *slot_id, alloc_insert_pos);
            transformer.insert(
                instruction_index,
                Instruction::Load64 {
                    dst: Register::Physical(*temp_phys),
                    addr: spill_addr,
                    offset: 0,
                    span: Span::dummy(),
                },
            );
        }

        // 7. 指令后：写回溢出输出 -> 按 LIFO 逆序恢复临时寄存器
        let after_idx = instruction_index + 1;
        for (_def_reg, slot_id, temp_phys) in &def_spills {
            let spill_addr =
                self.ensure_spill_slot_addr(function, transformer, *slot_id, alloc_insert_pos);
            transformer.insert(
                after_idx,
                Instruction::Store64 {
                    addr: spill_addr,
                    offset: 0,
                    src: Operand::Register {
                        id: Register::Physical(*temp_phys),
                    },
                    span: Span::dummy(),
                },
            );
        }

        for &temp_reg in temp_registers_to_save.iter().rev() {
            let scratch_addr =
                self.ensure_scratch_slot_addr(function, transformer, temp_reg, alloc_insert_pos);
            transformer.insert(
                after_idx,
                Instruction::Load64 {
                    dst: Register::Physical(temp_reg),
                    addr: scratch_addr,
                    offset: 0,
                    span: Span::dummy(),
                },
            );
        }
    }

    /// 为当前指令的溢出输入与输出安全分配互不冲突的临时物理寄存器
    ///
    /// 策略：
    /// 1. 候选池来自全部 `calling_convention.get_allocatable_registers()` 减去 `unavailable_registers`
    ///    （绝不回退到正在被非溢出输入占用的物理寄存器，彻底杜绝静默覆盖输入）。
    /// 2. 优先挑选当前指令位置不活跃（dead）的寄存器，避免多余的 scratch 保存/恢复。
    /// 3. 先为每个 `spilled_use` 分配互异的临时寄存器；再为尚未分配的 `spilled_def` 分配：
    ///    优先取未使用的空闲临时寄存器，若压力极高（例如 8 操作数全部溢出的 `Syscall6`）
    ///    则安全复用某个 `spilled_use` 的临时寄存器（指令执行先读输入再写输出）。
    fn allocate_temp_registers_for_inst(
        &self,
        spilled_uses: &[Register],
        spilled_defs: &[Register],
        unavailable_registers: &HashSet<PhysicalRegister>,
        def_physical_regs: &HashSet<PhysicalRegister>,
        sweep: &SweepLineLiveness,
    ) -> HashMap<Register, PhysicalRegister> {
        let mut assignments: HashMap<Register, PhysicalRegister> = HashMap::new();

        // 从全量可分配寄存器构建候选池，排除所有非溢出输入占用的物理寄存器
        let mut candidates: Vec<PhysicalRegister> = self
            .calling_convention
            .get_allocatable_registers()
            .into_iter()
            .filter(|r| !unavailable_registers.contains(r))
            .collect();

        // 优先使用 dead 寄存器（无需保存/恢复），其次使用 live 寄存器
        candidates.sort_by_key(|&r| (sweep.is_phys_live(r), def_physical_regs.contains(&r), r));

        assert!(
            spilled_uses.len() <= candidates.len(),
            "溢出输入操作数数量（{}）超过可用安全临时寄存器数量（{}），无法无冲突加载",
            spilled_uses.len(),
            candidates.len()
        );

        let mut used_for_inputs: Vec<PhysicalRegister> = Vec::with_capacity(spilled_uses.len());
        for (i, &reg) in spilled_uses.iter().enumerate() {
            let phys = candidates[i];
            assignments.insert(reg, phys);
            used_for_inputs.push(phys);
        }

        // 为输出寄存器分配：先跳过已被 spilled_uses 覆盖的（同一寄存器同时是 use 和 def 时直接复用）
        let mut used_for_defs: HashSet<PhysicalRegister> = HashSet::new();
        for &reg in spilled_defs {
            if let Some(&existing) = assignments.get(&reg) {
                used_for_defs.insert(existing);
            }
        }

        let mut next_fresh = spilled_uses.len();
        let mut reuse_cursor = 0usize;
        for &reg in spilled_defs {
            if assignments.contains_key(&reg) {
                continue;
            }
            // 1) 优先找尚未被输入和输出使用的候选寄存器
            let mut chosen = None;
            while next_fresh < candidates.len() {
                let phys = candidates[next_fresh];
                next_fresh += 1;
                if !used_for_defs.contains(&phys) && !def_physical_regs.contains(&phys) {
                    chosen = Some(phys);
                    break;
                }
            }
            // 2) 若候选耗尽，复用某个 spilled_use 的临时寄存器（指令先读输入后写输出）
            if chosen.is_none() {
                while reuse_cursor < used_for_inputs.len() {
                    let phys = used_for_inputs[reuse_cursor];
                    reuse_cursor += 1;
                    if !used_for_defs.contains(&phys) && !def_physical_regs.contains(&phys) {
                        chosen = Some(phys);
                        break;
                    }
                }
            }
            // 3) 极端兜底：允许非重叠的任意可分配寄存器（会经由 temp_registers_to_save 自动保存/恢复）
            if chosen.is_none() {
                chosen = self
                    .calling_convention
                    .get_allocatable_registers()
                    .into_iter()
                    .find(|r| !used_for_defs.contains(r) && !def_physical_regs.contains(r));
            }
            let phys = chosen.expect("无可用物理寄存器承载溢出输出操作数");
            used_for_defs.insert(phys);
            assignments.insert(reg, phys);
        }

        assignments
    }

    /// 为 spill 槽分配无碰撞的新虚拟地址寄存器，并登记到 `function.stack_slots`（彻底消除 `1_000_000` 魔数）
    fn ensure_spill_slot_addr(
        &mut self,
        function: &mut LirFunction,
        transformer: &mut IndexInstructionTransformer,
        slot_id: usize,
        insert_pos: usize,
    ) -> Register {
        if let Some(&reg) = self.spill_slot_addr_map.get(&slot_id) {
            return reg;
        }
        let addr_reg = function.new_register();
        function
            .stack_slots
            .register(addr_reg, StackSlotKind::Spill(slot_id), 8, 8);
        transformer.insert(
            insert_pos,
            Instruction::Alloc {
                dst: addr_reg,
                size: 8,
                alignment: 8,
                allocation_type: AllocationType::Stack,
                span: Span::dummy(),
            },
        );
        self.spill_slot_addr_map.insert(slot_id, addr_reg);
        addr_reg
    }

    /// 为临时物理寄存器分配无碰撞的 scratch 槽地址寄存器，并登记到 `function.stack_slots`（彻底消除 `2_000_000` 魔数）
    fn ensure_scratch_slot_addr(
        &mut self,
        function: &mut LirFunction,
        transformer: &mut IndexInstructionTransformer,
        temp_reg: PhysicalRegister,
        insert_pos: usize,
    ) -> Register {
        if let Some(&reg) = self.scratch_slot_addr_map.get(&temp_reg) {
            return reg;
        }
        let addr_reg = function.new_register();
        function
            .stack_slots
            .register(addr_reg, StackSlotKind::Scratch(temp_reg), 8, 8);
        transformer.insert(
            insert_pos,
            Instruction::Alloc {
                dst: addr_reg,
                size: 8,
                alignment: 8,
                allocation_type: AllocationType::Stack,
                span: Span::dummy(),
            },
        );
        self.scratch_slot_addr_map.insert(temp_reg, addr_reg);
        addr_reg
    }

    /// 汇总函数实际使用的所有物理寄存器（包含分配结果 + 溢出临时 scratch 寄存器 + 指令内显式定义的物理寄存器）
    fn analyze_register_usage(
        &self,
        function: &LirFunction,
        allocation_map: &HashMap<Register, AllocationTarget>,
    ) -> Vec<PhysicalRegister> {
        let mut used: HashSet<PhysicalRegister> = HashSet::new();

        for target in allocation_map.values() {
            if let AllocationTarget::Register(phys_reg) = target {
                used.insert(*phys_reg);
            }
        }

        // 计入溢出重写期间动用的所有临时物理寄存器（防止 callee-saved 寄存器未保存即被覆写）
        for &scratch in &self.used_scratch_regs {
            used.insert(scratch);
        }

        // 计入指令中已存在的显式物理寄存器定义
        for instr in &function.instructions {
            for def in instruction_info::defined_registers(instr) {
                if let Register::Physical(p) = def {
                    used.insert(p);
                }
            }
        }

        let mut result: Vec<_> = used.into_iter().collect();
        result.sort_unstable();
        result
    }

    /// 从 allocation_map 构建 `RegisterAllocationResult`
    fn build_allocation_result(
        &self,
        allocation_map: &HashMap<Register, AllocationTarget>,
        virtual_registers: &[Register],
        register_types_in: &HashMap<Register, RegisterType>,
    ) -> RegisterAllocationResult {
        let mut register_mapping = HashMap::new();
        let mut spilled_registers = HashMap::new();
        let mut register_types = HashMap::new();
        let mut full_allocation_map = HashMap::new();

        for &reg in virtual_registers {
            let rty = register_types_in
                .get(&reg)
                .copied()
                .unwrap_or(RegisterType::Data);
            if let Some(&target) = allocation_map.get(&reg) {
                match target {
                    AllocationTarget::Register(phys_reg) => {
                        register_mapping.insert(reg, phys_reg);
                        register_types.insert(reg, rty);
                        full_allocation_map.insert(reg, AllocationTargetInfo::Register(phys_reg));
                    }
                    AllocationTarget::Spill(slot_id) => {
                        spilled_registers.insert(reg, SpillSlot { slot_id });
                        register_types.insert(reg, rty);
                        full_allocation_map.insert(reg, AllocationTargetInfo::Spill(slot_id));
                    }
                }
            }
        }

        let stats = AllocationStats {
            total_virtual_registers: virtual_registers.len(),
            allocated_physical_registers: register_mapping.len(),
            spilled_registers: spilled_registers.len(),
            register_pressure: register_mapping.len(),
        };

        RegisterAllocationResult {
            register_mapping,
            spilled_registers,
            register_types,
            stats,
            allocation_map: full_allocation_map,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod simple_stack_tests;

/// 线性扫描寄存器分配 Pass
///
/// 真正调用 `LinearScanAllocator::allocate_with_options` 执行基于 CFG 数据流 `live_ranges`、
/// 循环深度加权溢出成本与简单复制合并的线性扫描分配，再交由统一的 O(N) 扫描线溢出重写器落盘。
pub struct LinearScanRegisterAllocation {
    /// 内部重写与栈槽管理辅助结构
    helper: SimpleStackRegisterAllocation,
    /// 目标架构的调用约定
    calling_convention: CallingConvention,
}

impl Default for LinearScanRegisterAllocation {
    fn default() -> Self {
        Self::new()
    }
}

impl LinearScanRegisterAllocation {
    pub fn new() -> Self {
        Self {
            helper: SimpleStackRegisterAllocation::new(),
            calling_convention: CallingConvention::standard(),
        }
    }

    /// 执行线性扫描寄存器分配
    fn run_linear_scan(
        &mut self,
        function: &mut LirFunction,
        analyses: &mut AnalysisManager,
    ) -> PassResult {
        info!("🎯 开始线性扫描寄存器分配：{}", function.name);

        self.helper.reset_state();

        // 第零步：x86_64 专用 Div/Mod RDX 预处理（必须在 CFG/Liveness/Lifetime 计算前执行）
        let rdx_moved_param = self.helper.pre_move_x86_rdx_param_if_needed(function);

        // 第一步：基于 CFG + DefUse + 密集位图 Liveness 计算精确分段生命周期
        let (mut lifetimes, register_types) = self.helper.compute_dataflow_lifetimes(function);

        if let Some(moved) = rdx_moved_param {
            for lt in &mut lifetimes {
                if lt.register == moved {
                    lt.is_function_parameter = false;
                    lt.parameter_index = None;
                    lt.register_type = RegisterType::Data;
                }
            }
        }

        // 记录所有栈地址寄存器，供后续重写阶段使用
        self.helper.stack_address_registers = register_types
            .iter()
            .filter_map(|(&reg, &ty)| {
                if ty == RegisterType::StackAddress {
                    Some(reg)
                } else {
                    None
                }
            })
            .collect();

        // 第二步：构建 ABI 约束、循环深度加权成本、Move 合并提示与 x86 RDX 禁令
        let options = self.helper.build_linear_scan_options(
            function,
            &lifetimes,
            &register_types,
            rdx_moved_param,
            true,
        );

        // 第三步：真正调用 LinearScanAllocator 执行 O(V log V) 线性扫描分配
        let mut allocator = LinearScanAllocator::new(self.calling_convention.clone());
        let mut ra_result =
            allocator.allocate_with_options(lifetimes.clone(), register_types.clone(), options);

        // 将分配结果转换为内部 allocation_map
        let mut allocation_map: HashMap<Register, AllocationTarget> =
            HashMap::with_capacity(ra_result.allocation_map.len());
        for (&reg, &phys) in &ra_result.register_mapping {
            if reg.is_virtual() {
                allocation_map.insert(reg, AllocationTarget::Register(phys));
            }
        }
        for (&reg, slot) in &ra_result.spilled_registers {
            if reg.is_virtual() {
                allocation_map.insert(reg, AllocationTarget::Spill(slot.slot_id));
            }
        }

        // 调试输出
        debug!("🎯 LinearScanAllocator 分配完成: {:?}", ra_result.stats);

        // 第四步：应用分配与 O(N) 扫描线溢出重写
        let result = self
            .helper
            .apply_allocation_with_spilling(function, &allocation_map, &lifetimes);

        match result {
            PassResult::Unchanged | PassResult::Changed => {
                let used_registers = self
                    .helper
                    .analyze_register_usage(function, &allocation_map);
                function.set_used_regs(used_registers);

                // 确保 allocation_map 完整同步到 RegisterAllocationResult 中
                ra_result.allocation_map.clear();
                for (&reg, &target) in &allocation_map {
                    match target {
                        AllocationTarget::Register(p) => {
                            ra_result
                                .allocation_map
                                .insert(reg, AllocationTargetInfo::Register(p));
                        }
                        AllocationTarget::Spill(slot_id) => {
                            ra_result
                                .allocation_map
                                .insert(reg, AllocationTargetInfo::Spill(slot_id));
                        }
                    }
                }
                analyses.store_result(
                    "register-allocation".to_string(),
                    Box::new(ra_result),
                );
                result
            }
            PassResult::Failed(_) => result,
        }
    }
}

impl FunctionPass for LinearScanRegisterAllocation {
    fn name(&self) -> &str {
        "linear-scan-register-allocation"
    }

    fn description(&self) -> &str {
        "线性扫描寄存器分配 - 基于 CFG 数据流 live_ranges、循环深度权重与复制合并的 O(V log V) 分配器"
    }

    fn run_on_function(
        &mut self,
        function: &mut LirFunction,
        analyses: &mut AnalysisManager,
    ) -> PassResult {
        info!("🎯 开始线性扫描寄存器分配：{}", function.name);

        self.calling_convention = analyses.get_calling_convention();
        self.helper.calling_convention = self.calling_convention.clone();

        self.run_linear_scan(function, analyses)
    }

    fn required_analyses(&self) -> Vec<&'static str> {
        vec![]
    }

    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["def-use", "liveness", "lifetime-analysis"]
    }
}

/// 运行简单栈式寄存器分配的公共函数
pub fn run_simple_stack_register_allocation(function: &mut LirFunction) -> PassResult {
    let mut pass = SimpleStackRegisterAllocation::new();
    let mut analyses = AnalysisManager::new();
    pass.run_on_function(function, &mut analyses)
}

#[cfg(test)]
mod file_test;
