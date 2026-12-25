//! 综合内存优化 Pass
//!
//! 在单个基本块内执行以下优化，减少虚拟栈上的冗余 Load64/Store64：
//!
//! 1. **Store-Load Forwarding (SLF)**: `Store64 [addr+off] = val` 后续
//!    `Load64 r, [addr+off]` → `Move r, val`。
//! 2. **Redundant Load Elimination (RLE)**: 如果同一地址最近被 `Load64`/`LoadPair` 过
//!    且中间没有可能别名的写入，直接复用之前加载的结果寄存器。
//! 3. **Dead Store Elimination (DSE)**: 如果 `Store64` 的值在被同一地址再次
//!    `Store64` 之前没有被任何可能别名的读操作观察到，删除前一条 `Store64`。
//! 4. **Basic-Block-Local Value Propagation**: 基本块内跟踪 `Move` 建立的值映射。
//!
//! 安全性保证：
//! - 严格基本块局部：任何 `instruction_info::is_control_flow_boundary` 均清空
//!   `store_map`、`load_cache` 和 `value_map`
//! - 任何 `instruction_info::clobbers_memory` 清空 `store_map` 和 `load_cache`
//! - 任何 `instruction_info::clobbers_caller_saved_registers` 清理物理寄存器映射
//! - 跨基址别名保守：向 `addr` 写入 `Store64` 会失效所有其他基址的 `store_map`/`load_cache`，
//!   而读内存指令会保守标记其他基址的 `store_map` 为 `read = true`
//! - `LoadPair` 绝不降级为单目标 `Move`（保护 `dst2`）
//! - 所有指令定义均通过权威的 `instruction_info::defined_registers` 失效

use super::instruction_info;
use super::instruction_transformer::IndexInstructionTransformer;
use super::{AnalysisManager, FunctionPass, PassResult};
use crate::{Instruction, LirFunction, Operand, Register};
use std::collections::HashMap;

/// 判断寄存器是否为物理寄存器
fn is_physical(reg: Register) -> bool {
    matches!(reg, Register::Physical(_))
}

/// 获取操作数中的直接寄存器
fn op_reg(op: &Operand) -> Option<Register> {
    match op {
        Operand::Register { id } => Some(*id),
        _ => None,
    }
}

/// 内存位置标识
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MemLoc {
    addr: Register,
    offset: i64,
}

/// Store 信息
struct StoreInfo {
    value: Operand,
    idx: usize,
    read: bool,
}

pub struct MemoryOptimizationPass;

impl MemoryOptimizationPass {
    pub fn new() -> Self {
        Self
    }

    fn optimize_function(&self, function: &mut LirFunction) -> bool {
        let mut any_changed = false;

        // 多轮迭代直到不动点（最多 5 轮）
        for _iteration in 0..5 {
            let mut transformer = IndexInstructionTransformer::new();

            // (addr, offset) -> Store 信息
            let mut store_map: HashMap<MemLoc, StoreInfo> = HashMap::new();
            // (addr, offset) -> Load 结果寄存器
            let mut load_cache: HashMap<MemLoc, Register> = HashMap::new();
            // 严格基本块内的值传播：Register -> Operand
            let mut value_map: HashMap<Register, Operand> = HashMap::new();
            // 已确认死掉的 Store 索引集合
            let mut dead_stores: Vec<usize> = Vec::new();

            let mut changed_this_round = false;

            for (i, instr) in function.instructions.iter().enumerate() {
                // 严格基本块局部：遇到任何控制流边界（Label/Jump/Return/Effect/Fiber 切换）
                // 必须清空所有三个状态表（含 value_map）
                if instruction_info::is_control_flow_boundary(instr) {
                    store_map.clear();
                    load_cache.clear();
                    value_map.clear();
                    continue;
                }

                // 可能改写任意内存的指令（Call/Syscall/Store8/Store32/StorePair/MemStore64/StructFieldStore/Fiber* 等）
                if instruction_info::clobbers_memory(instr) {
                    store_map.clear();
                    load_cache.clear();
                    if instruction_info::clobbers_caller_saved_registers(instr) {
                        value_map.retain(|r, v| {
                            !is_physical(*r)
                                && !op_reg(v).map_or(false, is_physical)
                        });
                    }
                    // 同步清除本指令定义的寄存器
                    Self::invalidate_defs(instr, &mut store_map, &mut load_cache, &mut value_map);
                    continue;
                }

                match instr {
                    // ======== Store64 处理 ========
                    Instruction::Store64 {
                        addr,
                        offset,
                        src,
                        span,
                    } => {
                        let loc = MemLoc {
                            addr: *addr,
                            offset: *offset,
                        };

                        // DSE: 同地址前一个 Store 没被任何可能别名的读操作观察到 -> 删除前一个
                        if let Some(old_store) = store_map.get(&loc) {
                            if !old_store.read {
                                dead_stores.push(old_store.idx);
                                changed_this_round = true;
                            }
                        }

                        // 用 value_map 传播 src（仅安全传播寄存器/立即数，不传播内存操作数）
                        let effective_src = if let Some(reg) = op_reg(src) {
                            if let Some(replacement) = value_map.get(&reg) {
                                if !matches!(
                                    replacement,
                                    Operand::Memory { .. } | Operand::StructField { .. }
                                ) && replacement != src
                                {
                                    transformer.replace(
                                        i,
                                        Instruction::Store64 {
                                            addr: *addr,
                                            offset: *offset,
                                            src: replacement.clone(),
                                            span: *span,
                                        },
                                    );
                                    changed_this_round = true;
                                    replacement.clone()
                                } else {
                                    src.clone()
                                }
                            } else {
                                src.clone()
                            }
                        } else {
                            src.clone()
                        };

                        // 跨基址别名保守失效：不同基址寄存器可能指向同一内存，
                        // 仅保留同基址不同偏移的缓存记录
                        store_map.retain(|k, _| k.addr == *addr && k.offset != *offset);
                        load_cache.retain(|k, _| k.addr == *addr && k.offset != *offset);

                        if !matches!(
                            effective_src,
                            Operand::Memory { .. } | Operand::StructField { .. }
                        ) {
                            store_map.insert(
                                loc,
                                StoreInfo {
                                    value: effective_src,
                                    idx: i,
                                    read: false,
                                },
                            );
                        }
                    }

                    // ======== Load64 处理 ========
                    Instruction::Load64 {
                        dst,
                        addr,
                        offset,
                        span,
                    } => {
                        let loc = MemLoc {
                            addr: *addr,
                            offset: *offset,
                        };

                        // 跨基址别名保守性：本次 Load 可能读取其他基址的未观察 Store
                        for (k, info) in store_map.iter_mut() {
                            if k.addr != *addr || k.offset == *offset {
                                info.read = true;
                            }
                        }

                        // SLF: Store->Load 转发
                        if let Some(store_info) = store_map.get(&loc) {
                            if *dst != *addr {
                                let forwarded = store_info.value.clone();
                                transformer.replace(
                                    i,
                                    Instruction::Move {
                                        dst: *dst,
                                        src: forwarded.clone(),
                                        span: *span,
                                    },
                                );
                                // 下面 invalidate_defs 会先清理旧的 *dst，之后重新写入 value_map
                                Self::invalidate_defs(
                                    instr,
                                    &mut store_map,
                                    &mut load_cache,
                                    &mut value_map,
                                );
                                if op_reg(&forwarded) != Some(*dst) {
                                    value_map.insert(*dst, forwarded);
                                }
                                changed_this_round = true;
                                continue;
                            }
                        }
                        // RLE: 同地址重复 Load
                        else if let Some(&cached_dst) = load_cache.get(&loc) {
                            if *dst != *addr && *dst != cached_dst {
                                transformer.replace(
                                    i,
                                    Instruction::Move {
                                        dst: *dst,
                                        src: Operand::Register { id: cached_dst },
                                        span: *span,
                                    },
                                );
                                Self::invalidate_defs(
                                    instr,
                                    &mut store_map,
                                    &mut load_cache,
                                    &mut value_map,
                                );
                                value_map.insert(*dst, Operand::Register { id: cached_dst });
                                changed_this_round = true;
                                continue;
                            }
                        } else {
                            // 第一次 Load 该地址：先失效 dst，再缓存（须保证 dst != addr）
                            Self::invalidate_defs(
                                instr,
                                &mut store_map,
                                &mut load_cache,
                                &mut value_map,
                            );
                            if *dst != *addr {
                                load_cache.insert(loc, *dst);
                            }
                            continue;
                        }
                    }

                    // ======== LoadPair：绝不可替换为单目标 Move（保护 dst2） ========
                    Instruction::LoadPair {
                        dst1,
                        dst2,
                        addr,
                        offset,
                        ..
                    } => {
                        // 保守标记所有可能别名的 store 为已读
                        for info in store_map.values_mut() {
                            info.read = true;
                        }
                        Self::invalidate_defs(
                            instr,
                            &mut store_map,
                            &mut load_cache,
                            &mut value_map,
                        );
                        // 仅当两个目标寄存器彼此不同且均不覆写基址寄存器时才安全缓存
                        if *dst1 != *addr && *dst2 != *addr && *dst1 != *dst2 {
                            load_cache.insert(
                                MemLoc {
                                    addr: *addr,
                                    offset: *offset,
                                },
                                *dst1,
                            );
                            load_cache.insert(
                                MemLoc {
                                    addr: *addr,
                                    offset: *offset + 8,
                                },
                                *dst2,
                            );
                        }
                        continue;
                    }

                    // ======== Move: 基本块内值传播 ========
                    Instruction::Move { dst, src, span } => {
                        let effective_src = if let Some(reg) = op_reg(src) {
                            value_map.get(&reg).cloned().unwrap_or_else(|| src.clone())
                        } else {
                            src.clone()
                        };

                        let replaced = effective_src != *src
                            && !matches!(
                                effective_src,
                                Operand::Memory { .. } | Operand::StructField { .. }
                            );
                        if replaced {
                            transformer.replace(
                                i,
                                Instruction::Move {
                                    dst: *dst,
                                    src: effective_src.clone(),
                                    span: *span,
                                },
                            );
                            changed_this_round = true;
                        }

                        // 先失效旧的 *dst 映射，再写入新映射
                        Self::invalidate_defs(
                            instr,
                            &mut store_map,
                            &mut load_cache,
                            &mut value_map,
                        );

                        if replaced {
                            if op_reg(&effective_src) != Some(*dst) {
                                value_map.insert(*dst, effective_src);
                            }
                        } else if let Operand::Register { id } = src {
                            if *id != *dst {
                                let root = value_map
                                    .get(id)
                                    .cloned()
                                    .unwrap_or_else(|| src.clone());
                                if op_reg(&root) != Some(*dst) {
                                    value_map.insert(*dst, root);
                                }
                            }
                        }
                        continue;
                    }

                    // ======== 其他指令 ========
                    _ => {
                        // 任何其他读内存指令（Load32/Load8/StructFieldLoad/MemLoad64 等）
                        // 都可能观察到之前未读的 Store64，保守标记为已读
                        if instruction_info::reads_memory(instr) {
                            for info in store_map.values_mut() {
                                info.read = true;
                            }
                        }
                    }
                }

                // 统一清除本指令定义的所有寄存器
                Self::invalidate_defs(instr, &mut store_map, &mut load_cache, &mut value_map);
            }

            // 删除确认死掉的 Store64
            for idx in dead_stores {
                transformer.remove(idx);
            }

            let (applied, ..) = transformer.apply_to_function(function);
            if changed_this_round || applied {
                any_changed = true;
            } else {
                break;
            }
        }

        any_changed
    }

    /// 清除因寄存器重定义而失效的所有映射
    fn invalidate_defs(
        instr: &Instruction,
        store_map: &mut HashMap<MemLoc, StoreInfo>,
        load_cache: &mut HashMap<MemLoc, Register>,
        value_map: &mut HashMap<Register, Operand>,
    ) {
        for def_reg in instruction_info::defined_registers(instr) {
            store_map.retain(|k, v| {
                k.addr != def_reg && !instruction_info::operand_registers(&v.value).contains(&def_reg)
            });
            load_cache.retain(|k, &mut dst| k.addr != def_reg && dst != def_reg);
            value_map.remove(&def_reg);
            value_map.retain(|_, v| !instruction_info::operand_registers(v).contains(&def_reg));
        }
    }
}

impl Default for MemoryOptimizationPass {
    fn default() -> Self {
        Self::new()
    }
}

impl FunctionPass for MemoryOptimizationPass {
    fn name(&self) -> &str {
        "memory_optimization"
    }
    fn description(&self) -> &str {
        "综合内存优化: 基本块内安全 SLF + RLE + DSE + Value Propagation"
    }
    fn run_on_function(&mut self, f: &mut LirFunction, _: &mut AnalysisManager) -> PassResult {
        if self.optimize_function(f) {
            PassResult::Changed
        } else {
            PassResult::Unchanged
        }
    }
    fn invalidated_analyses(&self) -> Vec<&'static str> {
        vec!["def-use", "liveness", "memory"]
    }
}
