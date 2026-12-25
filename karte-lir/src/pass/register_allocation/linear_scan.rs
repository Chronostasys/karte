//! 线性扫描寄存器分配算法
//!
//! 实现工业级线性扫描寄存器分配，支持：
//! - 基于 CFG 数据流计算的精确分段活跃区间 (`live_ranges`) 冲突检测（允许在生命周期空洞处共享物理寄存器）
//! - 循环深度加权溢出成本模型 + Poletto-Sarkar 最远结束点启发式
//! - 简单复制合并（`Move` 两端互为偏好提示，冲突安全时优先分配同一物理寄存器）
//! - 每寄存器禁用物理寄存器约束（如 x86_64 跨越 `Div`/`Mod` 时的 `RDX`）与固定预分配约束
//! - 强制不变量：`RegisterType::StackAddress` 永不溢出

use super::types::{
    AllocationStats, AllocationTargetInfo, CallingConvention, RegisterAllocationResult,
    RegisterLifetime, RegisterType, SpillSlot,
};
use crate::Register;
use log::debug;
use std::collections::{HashMap, HashSet};

/// 线性扫描分配器的扩展约束与启发式选项
#[derive(Debug, Clone, Default)]
pub struct LinearScanOptions {
    /// 特定虚拟寄存器禁止分配的物理寄存器集合（例如 x86_64 跨越 Div/Mod 时的 RDX=2）
    pub forbidden_regs: HashMap<Register, HashSet<u8>>,
    /// 固定预分配（虚拟寄存器 -> 物理寄存器，如参数寄存器、CallIndirect 函数寄存器等）
    pub fixed_regs: HashMap<Register, u8>,
    /// 固定溢出槽预分配（如超出寄存器传参上限的栈传参）
    pub fixed_spills: HashMap<Register, usize>,
    /// 软偏好物理寄存器（例如未跨调用的返回值寄存器优先分配 return_register）
    pub preferred_regs: HashMap<Register, u8>,
    /// 复制合并提示：`Move` 两端虚拟寄存器互为偏好伙伴
    pub move_hints: HashMap<Register, Vec<Register>>,
    /// 循环深度加权溢出成本（值越大越不愿溢出）；为空时退化为纯 Poletto-Sarkar 最远结束点启发式
    pub spill_weights: HashMap<Register, f64>,
    /// 受保护寄存器集合：禁止其他虚拟寄存器复用其占用的物理寄存器（例如 Call 参数传递链）
    pub protected_no_reuse: HashSet<Register>,
    /// 跳过分配的寄存器集合（如纯地址用途的 StackAddress，由 StackFrameLayout 直接下沉为 [FP+off]）
    pub skip_registers: HashSet<Register>,
    /// 跨越函数调用/运行时 clobber 的虚拟寄存器集合（优先分配 callee-saved 寄存器）
    pub crosses_call: HashSet<Register>,
    /// 起始溢出槽编号（直接调用 `allocate` 默认从 0 开始，Pass 管道使用 1-based）
    pub first_spill_slot_id: usize,
}

/// 线性扫描分配器
///
/// 封装了线性扫描算法的核心实现。
pub struct LinearScanAllocator {
    calling_convention: CallingConvention,
    allocatable_list: Vec<u8>,
    allocatable_registers: HashSet<u8>,
    reserved_registers: HashSet<u8>,
}

impl LinearScanAllocator {
    /// 创建新的线性扫描分配器
    pub fn new(calling_convention: CallingConvention) -> Self {
        let allocatable_list = calling_convention.get_allocatable_registers();
        let allocatable_registers: HashSet<u8> = allocatable_list.iter().copied().collect();

        let mut reserved = HashSet::new();
        reserved.insert(calling_convention.stack_pointer);
        reserved.insert(calling_convention.frame_pointer);
        reserved.insert(calling_convention.return_register);
        reserved.insert(calling_convention.effect_stack_pointer);

        // 根据调用约定的可分配寄存器集合反推架构保留寄存器，避免硬编码架构检测
        let max_reg = calling_convention
            .caller_saved
            .iter()
            .chain(calling_convention.callee_saved.iter())
            .chain(calling_convention.temp_registers.iter())
            .chain(calling_convention.argument_registers.iter())
            .copied()
            .max()
            .unwrap_or(15);
        for reg in 0..=max_reg {
            if !allocatable_registers.contains(&reg) {
                reserved.insert(reg);
            }
        }

        Self {
            calling_convention,
            allocatable_list,
            allocatable_registers,
            reserved_registers: reserved,
        }
    }

    /// 执行线性扫描寄存器分配（默认选项，向后兼容旧签名）
    pub fn allocate(
        &mut self,
        lifetimes: Vec<RegisterLifetime>,
        register_types: HashMap<Register, RegisterType>,
    ) -> RegisterAllocationResult {
        self.allocate_with_options(lifetimes, register_types, LinearScanOptions::default())
    }

    /// 执行带完整约束与启发式的线性扫描寄存器分配
    pub fn allocate_with_options(
        &mut self,
        mut lifetimes: Vec<RegisterLifetime>,
        register_types: HashMap<Register, RegisterType>,
        options: LinearScanOptions,
    ) -> RegisterAllocationResult {
        // 按起始位置排序，起始位置相同时按寄存器 ID 排序以保证完全确定性
        lifetimes.sort_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then_with(|| a.end.cmp(&b.end))
                .then_with(|| a.register.id().cmp(&b.register.id()))
        });

        let mut register_mapping: HashMap<Register, u8> = HashMap::new();
        let mut spilled_registers: HashMap<Register, SpillSlot> = HashMap::new();
        let mut active_intervals: Vec<RegisterLifetime> = Vec::new();
        // 每个物理寄存器上**当前仍未过期**（end >= current.start）的活跃生命周期。
        // 每次推进 current.start 时同步过期 end < current.start 的区间，
        // 确保每个物理寄存器上活跃区间数为 O(1)，总体复杂度严格 O(V log V)。
        let mut active_by_reg: HashMap<u8, Vec<RegisterLifetime>> = HashMap::new();
        // 已曾被分配过的物理寄存器集合（用于优先挑选未用寄存器）
        let mut ever_used_phys: HashSet<u8> = HashSet::new();
        // 包含受保护寄存器（protected_no_reuse）的物理寄存器集合，O(1) 判定禁止复用
        let mut protected_phys: HashSet<u8> = HashSet::new();

        // 确定下一个可用的溢出槽编号（避开 fixed_spills 已占用的槽号）
        let mut spill_slot_counter = options
            .fixed_spills
            .values()
            .copied()
            .max()
            .map(|m| m + 1)
            .unwrap_or(options.first_spill_slot_id);
        let mut max_register_pressure = 0;

        // 1. 预分配：固定物理寄存器、固定溢出槽、显式 Physical 寄存器、函数参数
        for lifetime in &lifetimes {
            let reg = lifetime.register;

            if options.skip_registers.contains(&reg) {
                continue;
            }

            if let Some(&slot_id) = options.fixed_spills.get(&reg) {
                spilled_registers.insert(reg, SpillSlot { slot_id });
                continue;
            }

            if let Some(&phys) = options.fixed_regs.get(&reg) {
                register_mapping.insert(reg, phys);
                ever_used_phys.insert(phys);
                if options.protected_no_reuse.contains(&reg) {
                    protected_phys.insert(phys);
                }
                active_by_reg
                    .entry(phys)
                    .or_default()
                    .push(lifetime.clone());
                active_intervals.push(lifetime.clone());
                debug!(
                    "固定预分配: {:?} -> r{} (lifetime: [{}, {}])",
                    reg, phys, lifetime.start, lifetime.end
                );
                continue;
            }

            if let Register::Physical(p) = reg {
                register_mapping.insert(reg, p);
                ever_used_phys.insert(p);
                active_by_reg
                    .entry(p)
                    .or_default()
                    .push(lifetime.clone());
                active_intervals.push(lifetime.clone());
                debug!("预分配物理寄存器: {:?} -> r{}", reg, p);
                continue;
            }

            if lifetime.is_function_parameter {
                if let Some(param_index) = lifetime.parameter_index {
                    if let Some(&physical_reg) =
                        self.calling_convention.argument_registers.get(param_index)
                    {
                        register_mapping.insert(reg, physical_reg);
                        ever_used_phys.insert(physical_reg);
                        if options.protected_no_reuse.contains(&reg) {
                            protected_phys.insert(physical_reg);
                        }
                        active_by_reg
                            .entry(physical_reg)
                            .or_default()
                            .push(lifetime.clone());
                        active_intervals.push(lifetime.clone());
                        debug!(
                            "预分配参数: {:?} -> r{} (lifetime: [{}, {}])",
                            reg, physical_reg, lifetime.start, lifetime.end
                        );
                    }
                }
            }
        }

        let use_weighted_cost = !options.spill_weights.is_empty();

        // 2. 主线性扫描循环
        for current_lifetime in &lifetimes {
            let reg = current_lifetime.register;

            if options.skip_registers.contains(&reg)
                || register_mapping.contains_key(&reg)
                || spilled_registers.contains_key(&reg)
                || reg.is_physical()
            {
                continue;
            }

            if current_lifetime.register_type != RegisterType::Data
                && current_lifetime.register_type != RegisterType::StackAddress
            {
                continue;
            }

            // 过期已结束的活跃区间（因已按 start 排序，end < current.start 的区间永不与后续任何区间重叠）
            let cur_start = current_lifetime.start;
            active_intervals.retain(|lt| {
                if lt.end < cur_start {
                    if let Some(&p) = register_mapping.get(&lt.register) {
                        if let Some(list) = active_by_reg.get_mut(&p) {
                            list.retain(|x| x.register != lt.register);
                        }
                    }
                    false
                } else {
                    true
                }
            });
            max_register_pressure = max_register_pressure.max(active_intervals.len() + 1);

            // 按优先级选择无冲突的物理寄存器：
            // (a) 软偏好寄存器（如未跨调用的返回值寄存器）
            // (b) 复制合并提示（Move 伙伴已分配的物理寄存器）
            // (c) 通用可分配寄存器（优先选择从未被占用过的空闲寄存器，其次选择已无重叠冲突的可复用寄存器）
            let chosen_reg = self.pick_free_register(
                current_lifetime,
                &register_mapping,
                &active_by_reg,
                &ever_used_phys,
                &protected_phys,
                &options,
            );

            if let Some(physical_reg) = chosen_reg {
                register_mapping.insert(reg, physical_reg);
                ever_used_phys.insert(physical_reg);
                if options.protected_no_reuse.contains(&reg) {
                    protected_phys.insert(physical_reg);
                }
                active_by_reg
                    .entry(physical_reg)
                    .or_default()
                    .push(current_lifetime.clone());
                active_intervals.push(current_lifetime.clone());
                continue;
            }

            // 3. 无可用寄存器 -> 溢出决策
            // 优先寻找可驱逐的活跃受害者（永不驱逐 StackAddress / 固定预分配 / 参数 / 受保护寄存器）
            let victim_info = self.select_spill_victim(
                current_lifetime,
                &active_intervals,
                &register_mapping,
                &active_by_reg,
                &protected_phys,
                &options,
                use_weighted_cost,
            );

            let current_can_spill = current_lifetime.can_spill();

            if let Some((victim_reg, victim_phys, victim_end, victim_cost)) = victim_info {
                let current_cost =
                    Self::spill_cost(current_lifetime, current_lifetime.start, &options);
                let should_evict_victim = if !current_can_spill {
                    // StackAddress 绝不允许溢出：必须驱逐一个可溢出的 Data 活跃寄存器
                    true
                } else if use_weighted_cost {
                    victim_cost < current_cost
                        || ((victim_cost - current_cost).abs() < 1e-9
                            && victim_end > current_lifetime.end)
                } else {
                    victim_end > current_lifetime.end
                };

                if should_evict_victim {
                    register_mapping.remove(&victim_reg);
                    if let Some(list) = active_by_reg.get_mut(&victim_phys) {
                        list.retain(|lt| lt.register != victim_reg);
                    }
                    active_intervals.retain(|lt| lt.register != victim_reg);

                    spilled_registers.insert(
                        victim_reg,
                        SpillSlot {
                            slot_id: spill_slot_counter,
                        },
                    );
                    spill_slot_counter += 1;

                    register_mapping.insert(reg, victim_phys);
                    ever_used_phys.insert(victim_phys);
                    if options.protected_no_reuse.contains(&reg) {
                        protected_phys.insert(victim_phys);
                    }
                    active_by_reg
                        .entry(victim_phys)
                        .or_default()
                        .push(current_lifetime.clone());
                    active_intervals.push(current_lifetime.clone());
                    debug!(
                        "驱逐 {:?} (r{}, end={}) 改由 {:?} (end={}) 占用",
                        victim_reg, victim_phys, victim_end, reg, current_lifetime.end
                    );
                    continue;
                }
            }

            if !current_can_spill {
                // 极端保护：所有活跃寄存器均为不可溢出或受保护，但仍必须避免溢出 StackAddress。
                // 尝试扫描任何可分配的、非禁用的物理寄存器并驱逐其上重叠的普通虚拟寄存器。
                if let Some((fallback_phys, evicted_regs)) = self.force_evict_for_unspillable(
                    current_lifetime,
                    &active_by_reg,
                    &protected_phys,
                    &options,
                ) {
                    for evicted_reg in evicted_regs {
                        register_mapping.remove(&evicted_reg);
                        active_intervals.retain(|lt| lt.register != evicted_reg);
                        if let Some(list) = active_by_reg.get_mut(&fallback_phys) {
                            list.retain(|lt| lt.register != evicted_reg);
                        }
                        spilled_registers.insert(
                            evicted_reg,
                            SpillSlot {
                                slot_id: spill_slot_counter,
                            },
                        );
                        spill_slot_counter += 1;
                    }
                    register_mapping.insert(reg, fallback_phys);
                    ever_used_phys.insert(fallback_phys);
                    if options.protected_no_reuse.contains(&reg) {
                        protected_phys.insert(fallback_phys);
                    }
                    active_by_reg
                        .entry(fallback_phys)
                        .or_default()
                        .push(current_lifetime.clone());
                    active_intervals.push(current_lifetime.clone());
                    continue;
                }
            }

            // 溢出当前区间
            spilled_registers.insert(
                reg,
                SpillSlot {
                    slot_id: spill_slot_counter,
                },
            );
            spill_slot_counter += 1;
            debug!(
                "溢出当前寄存器 {:?} -> slot {}",
                reg,
                spill_slot_counter - 1
            );
        }

        // 不变量检查：绝不允许出现 255 哨兵物理寄存器
        for (&reg, &phys) in &register_mapping {
            if phys == 255 {
                panic!(
                    "分配结果中出现非法物理寄存器255: {:?}，这是分配器的bug！",
                    reg
                );
            }
        }

        // 构建完整 allocation_map 视图
        let mut allocation_map = HashMap::new();
        for (&reg, &phys) in &register_mapping {
            allocation_map.insert(reg, AllocationTargetInfo::Register(phys));
        }
        for (&reg, slot) in &spilled_registers {
            allocation_map.insert(reg, AllocationTargetInfo::Spill(slot.slot_id));
        }

        RegisterAllocationResult {
            stats: AllocationStats {
                total_virtual_registers: lifetimes.len(),
                allocated_physical_registers: register_mapping.len(),
                spilled_registers: spilled_registers.len(),
                register_pressure: max_register_pressure,
            },
            register_mapping,
            spilled_registers,
            register_types,
            allocation_map,
        }
    }

    /// 检查 `current` 是否可以安全分配到 `phys`（O(1) 保护判定 + 活跃区间精确 `live_ranges` 重叠判定）
    fn can_assign_to(
        &self,
        current: &RegisterLifetime,
        phys: u8,
        active_by_reg: &HashMap<u8, Vec<RegisterLifetime>>,
        ever_used_phys: &HashSet<u8>,
        protected_phys: &HashSet<u8>,
        options: &LinearScanOptions,
    ) -> bool {
        if let Some(forbidden) = options.forbidden_regs.get(&current.register) {
            if forbidden.contains(&phys) {
                return false;
            }
        }
        if protected_phys.contains(&phys) {
            return false;
        }
        if options.protected_no_reuse.contains(&current.register) && ever_used_phys.contains(&phys) {
            return false;
        }

        let Some(existing) = active_by_reg.get(&phys) else {
            return true;
        };
        for other in existing {
            if current.overlaps(other) {
                return false;
            }
        }
        true
    }

    /// 按优先级挑选无冲突的物理寄存器（偏好 -> Move 合并 -> 未用物理寄存器 -> 可复用物理寄存器）
    fn pick_free_register(
        &self,
        current: &RegisterLifetime,
        register_mapping: &HashMap<Register, u8>,
        active_by_reg: &HashMap<u8, Vec<RegisterLifetime>>,
        ever_used_phys: &HashSet<u8>,
        protected_phys: &HashSet<u8>,
        options: &LinearScanOptions,
    ) -> Option<u8> {
        // 1. 软偏好寄存器（例如函数返回值寄存器）
        if let Some(&pref) = options.preferred_regs.get(&current.register) {
            if self.can_assign_to(
                current,
                pref,
                active_by_reg,
                ever_used_phys,
                protected_phys,
                options,
            ) {
                return Some(pref);
            }
        }

        // 2. 简单复制合并：尝试复用 Move 伙伴已分配的可分配物理寄存器
        if let Some(partners) = options.move_hints.get(&current.register) {
            for partner in partners {
                if let Some(&partner_phys) = register_mapping.get(partner) {
                    if self.allocatable_registers.contains(&partner_phys)
                        && !self.reserved_registers.contains(&partner_phys)
                        && self.can_assign_to(
                            current,
                            partner_phys,
                            active_by_reg,
                            ever_used_phys,
                            protected_phys,
                            options,
                        )
                    {
                        debug!(
                            "复制合并成功: {:?} 与 {:?} 共享 r{}",
                            current.register, partner, partner_phys
                        );
                        return Some(partner_phys);
                    }
                }
            }
        }

        // 3 & 4. 通用寄存器选择：按是否跨调用分层优先
        //    - 跨调用寄存器：优先分配 callee-saved（避免循环内每次调用反复 push/pop），再回退 caller-saved
        //    - 非跨调用寄存器：优先分配 caller-saved（避免无谓的 callee-saved 序言/尾声保存），再回退 callee-saved
        let prefer_callee_saved = options.crosses_call.contains(&current.register);
        let first_tier = |phys: u8| -> bool {
            let is_callee = self.calling_convention.callee_saved.contains(&phys);
            if prefer_callee_saved {
                is_callee
            } else {
                !is_callee
            }
        };

        // 3a. 第一梯队中优先未用过的空闲寄存器，再复用已过期寄存器
        for &phys in &self.allocatable_list {
            if first_tier(phys)
                && !ever_used_phys.contains(&phys)
                && self.can_assign_to(
                    current,
                    phys,
                    active_by_reg,
                    ever_used_phys,
                    protected_phys,
                    options,
                )
            {
                return Some(phys);
            }
        }
        for &phys in &self.allocatable_list {
            if first_tier(phys)
                && self.can_assign_to(
                    current,
                    phys,
                    active_by_reg,
                    ever_used_phys,
                    protected_phys,
                    options,
                )
            {
                return Some(phys);
            }
        }

        // 4. 第二梯队：先未用再复用
        for &phys in &self.allocatable_list {
            if !first_tier(phys)
                && !ever_used_phys.contains(&phys)
                && self.can_assign_to(
                    current,
                    phys,
                    active_by_reg,
                    ever_used_phys,
                    protected_phys,
                    options,
                )
            {
                return Some(phys);
            }
        }
        for &phys in &self.allocatable_list {
            if !first_tier(phys)
                && self.can_assign_to(
                    current,
                    phys,
                    active_by_reg,
                    ever_used_phys,
                    protected_phys,
                    options,
                )
            {
                return Some(phys);
            }
        }

        None
    }

    /// 计算循环深度加权溢出成本：`spill_weight / remaining_length`（成本越低越适合溢出）
    fn spill_cost(
        lt: &RegisterLifetime,
        current_pos: usize,
        options: &LinearScanOptions,
    ) -> f64 {
        let weight = options
            .spill_weights
            .get(&lt.register)
            .copied()
            .unwrap_or(1.0);
        let remaining = lt.end.saturating_sub(current_pos).max(1) as f64;
        weight / remaining
    }

    /// 在活跃区间中选择最佳驱逐候选者
    ///
    /// 返回 `(victim_reg, victim_phys, victim_end, victim_cost)`。
    fn select_spill_victim(
        &self,
        current: &RegisterLifetime,
        active_intervals: &[RegisterLifetime],
        register_mapping: &HashMap<Register, u8>,
        active_by_reg: &HashMap<u8, Vec<RegisterLifetime>>,
        protected_phys: &HashSet<u8>,
        options: &LinearScanOptions,
        use_weighted_cost: bool,
    ) -> Option<(Register, u8, usize, f64)> {
        let forbidden = options.forbidden_regs.get(&current.register);
        let current_protected = options.protected_no_reuse.contains(&current.register);

        let mut best: Option<(Register, u8, usize, f64)> = None;

        for lt in active_intervals {
            if !lt.can_spill()
                || lt.register.is_physical()
                || lt.is_function_parameter
                || options.fixed_regs.contains_key(&lt.register)
                || options.protected_no_reuse.contains(&lt.register)
            {
                continue;
            }
            let Some(&phys) = register_mapping.get(&lt.register) else {
                continue;
            };
            if !self.allocatable_registers.contains(&phys)
                || self.reserved_registers.contains(&phys)
                || protected_phys.contains(&phys)
            {
                continue;
            }
            if forbidden.map_or(false, |f| f.contains(&phys)) {
                continue;
            }

            // 确认驱逐 `lt` 之后，`phys` 上不再有其它与 `current` 冲突的活跃区间
            let still_conflicts = active_by_reg.get(&phys).map_or(false, |list| {
                list.iter().any(|other| {
                    if other.register == lt.register {
                        return false;
                    }
                    if current_protected || options.protected_no_reuse.contains(&other.register) {
                        return true;
                    }
                    current.overlaps(other)
                })
            });
            if still_conflicts {
                continue;
            }

            let cost = Self::spill_cost(lt, current.start, options);
            let is_better = match best {
                None => true,
                Some((best_reg, _, best_end, best_cost)) => {
                    if use_weighted_cost {
                        cost < best_cost
                            || ((cost - best_cost).abs() < 1e-9
                                && (lt.end > best_end
                                    || (lt.end == best_end
                                        && lt.register.id() > best_reg.id())))
                    } else {
                        lt.end > best_end
                            || (lt.end == best_end && lt.register.id() > best_reg.id())
                    }
                }
            };
            if is_better {
                best = Some((lt.register, phys, lt.end, cost));
            }
        }

        best
    }

    /// 当不可溢出的寄存器（如 `StackAddress`）需要腾挪空间时，寻找一个仅被可溢出寄存器冲突的物理寄存器
    fn force_evict_for_unspillable(
        &self,
        current: &RegisterLifetime,
        active_by_reg: &HashMap<u8, Vec<RegisterLifetime>>,
        protected_phys: &HashSet<u8>,
        options: &LinearScanOptions,
    ) -> Option<(u8, Vec<Register>)> {
        let forbidden = options.forbidden_regs.get(&current.register);
        let mut best: Option<(u8, Vec<Register>)> = None;

        for &phys in &self.allocatable_list {
            if forbidden.map_or(false, |f| f.contains(&phys)) || protected_phys.contains(&phys) {
                continue;
            }
            let Some(list) = active_by_reg.get(&phys) else {
                return Some((phys, Vec::new()));
            };
            let mut to_evict = Vec::new();
            let mut blocked = false;
            for other in list {
                if current.overlaps(other) {
                    if !other.can_spill()
                        || other.register.is_physical()
                        || other.is_function_parameter
                        || options.fixed_regs.contains_key(&other.register)
                    {
                        blocked = true;
                        break;
                    }
                    to_evict.push(other.register);
                }
            }
            if !blocked {
                if best
                    .as_ref()
                    .map_or(true, |(_, prev)| to_evict.len() < prev.len())
                {
                    best = Some((phys, to_evict));
                }
            }
        }

        best
    }
}
