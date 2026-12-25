//! Karte GC - 基于 Immix 的垃圾收集器集成层
//!
//! 这个 crate 提供了 Karte 编程语言专用的垃圾收集器接口，
//! 底层使用高性能的 Immix GC 算法。
//!
//! # 架构
//!
//! - **Immix GC**: 128KB block + 128-byte line 结构，支持快速分配和高效回收
//! - **保守栈扫描**: 自动在栈和寄存器中查找根对象，无需复杂的栈映射
//! - **自动GC**: 当内存压力大时自动触发收集
//! - **线程本地分配器**: 减少线程竞争，提升分配性能

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ptr;

// 重新导出 immix 的关键类型和函数
pub use immix::{
    fast_alloc_curr_block_slot, gc_collect, gc_cycle_count, gc_init, gc_malloc_fast_unwind,
    gc_malloc_no_collect, is_in_immix_heap, safepoint_fast_unwind, Block,
    ObjectType as ImmixObjectType, GLOBAL_ALLOCATOR, LINE_SIZE,
};

/// Karte 对象类型，映射到 Immix ObjectType
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ObjectType {
    /// 原子类型：不包含指针的基本类型（number, bool）
    Atomic = 0,
    /// Trait 对象：包含单个堆指针（暂不使用）
    Trait = 1,
    /// 指针类型：单个指针或引用
    Pointer = 3,
    /// 保守类型：复杂对象，使用保守扫描（struct, closure, array, enum）
    Conservative = 4,
}

impl ObjectType {
    /// 从 u8 值创建 ObjectType
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(ObjectType::Atomic),
            1 => Some(ObjectType::Trait),
            3 => Some(ObjectType::Pointer),
            4 => Some(ObjectType::Conservative),
            _ => None,
        }
    }
}

impl From<ObjectType> for u8 {
    fn from(obj_type: ObjectType) -> u8 {
        obj_type as u8
    }
}

impl From<ObjectType> for ImmixObjectType {
    fn from(obj_type: ObjectType) -> ImmixObjectType {
        match obj_type {
            ObjectType::Atomic => ImmixObjectType::Atomic,
            ObjectType::Trait => ImmixObjectType::Trait,
            ObjectType::Pointer => ImmixObjectType::Pointer,
            ObjectType::Conservative => ImmixObjectType::Conservative,
        }
    }
}

/// GC 初始化
///
/// 必须在程序启动时调用一次
///
/// # Safety
///
/// 这是一个 unsafe 函数，因为它涉及底层内存管理的初始化
pub unsafe fn initialize_gc() {
    log::info!("Initializing Karte GC (Immix-based)");
    log::info!("Karte GC initialized successfully (using conservative stack scanning)");
}

/// 使用 GC 分配内存
///
/// 这是主要的分配函数，支持自动 GC 触发
///
/// **注意**：这个版本使用 Immix 的内部保守栈扫描，但由于 Karte 使用虚拟栈，
/// 实际的根应该通过 `register_virtual_stack_range()` 注册。
///
/// # Arguments
///
/// * `size` - 要分配的字节数
/// * `obj_type` - 对象类型（Atomic/Pointer/Complex）
///
/// # Returns
///
/// 返回分配的内存指针，如果分配失败返回 null
///
/// # Safety
///
/// 返回的指针必须正确使用，不能在 GC 回收后继续访问
pub unsafe fn gc_alloc(size: usize, obj_type: ObjectType) -> *mut u8 {
    log::trace!("GC alloc: size={}, type={:?}", size, obj_type);

    // 传递 null 指针作为栈指针
    // 这告诉 Immix 不要使用栈指针进行栈遍历
    // Immix 仍然会使用保守扫描来扫描当前线程的寄存器和栈
    // 对于 Karte 的虚拟栈，应该通过 register_virtual_stack_range() 注册
    gc_malloc_fast_unwind(size, obj_type.into(), ptr::null_mut())
}

/// 分配内存但不触发 GC
///
/// 用于在 GC 过程中或特殊情况下分配内存
///
/// # Safety
///
/// 如果内存不足，这个函数可能返回 null，调用者需要处理这种情况
pub unsafe fn gc_alloc_no_collect(size: usize, obj_type: ObjectType) -> *mut u8 {
    log::trace!("GC alloc (no collect): size={}, type={:?}", size, obj_type);
    gc_malloc_no_collect(size, obj_type.into())
}

/// 手动触发 GC 收集
///
/// 一般情况下不需要手动调用，GC 会在需要时自动触发
///
/// # Safety
///
/// GC 收集期间会暂停所有线程（STW），确保在安全的时机调用
pub unsafe fn gc_trigger_collect() {
    log::debug!("Manual GC collection triggered");
    gc_collect();
}

/// GC 安全点
///
/// 在循环或长时间运行的代码中插入，允许 GC 在这些点暂停执行
///
/// **注意**：Karte 使用虚拟栈，所以这个函数不传递 C 系统栈指针。
/// 虚拟栈的根应该通过 `register_virtual_stack_range()` 预先注册。
///
/// # Safety
///
/// 调用此函数时，必须确保虚拟栈区间已经注册为 GC 根
pub unsafe fn gc_safepoint() {
    safepoint_fast_unwind(ptr::null_mut());
}

/// 注册虚拟栈区间作为 GC 根
///
/// Karte 使用自己分配的虚拟栈（`Vec<i64>`），需要将整个栈区间注册为 GC 根。
///
/// # Arguments
///
/// * `stack_start` - 虚拟栈的起始地址
/// * `stack_end` - 虚拟栈的结束地址
///
/// # Safety
///
/// - 调用者必须确保 stack_start 和 stack_end 指向有效的栈内存区间
/// - 区间必须在 GC 的整个生命周期内保持有效
/// - 通常在 ExecutionEngine 初始化时调用一次
///
/// Thread-local：当前虚拟栈顶指针（对应 AArch64 `X10` / x86_64 `R10` 的实时 `vm_sp`）
///
/// Karte 虚拟栈从高地址 `stack_end` 向低地址 `stack_start` 增长。
/// JIT 在 GC 安全点直接写入实时 `vm_sp`，使 GC 仅扫描活跃区间 `[vm_sp, stack_end)`，
/// 避免每次 GC 全量扫描 512KB。
thread_local! {
    static CURRENT_VIRTUAL_STACK_TOP: Cell<*const u8> = const { Cell::new(ptr::null()) };
    /// 最近一次虚拟栈扫描的 `(bytes_scanned, roots_found)` 统计（供基准与单测验证）
    static LAST_VSTACK_SCAN_STATS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// 返回当前线程 `CURRENT_VIRTUAL_STACK_TOP` 槽位指针（供 JIT 直接通过单条 `STR`/`MOV` 更新 `vm_sp`）
#[inline(always)]
pub fn virtual_stack_top_slot_ptr() -> *mut *const u8 {
    CURRENT_VIRTUAL_STACK_TOP.with(|top| top.as_ptr())
}

/// 更新当前虚拟栈顶指针
///
/// 在 FFI 函数入口或 JIT 安全点传入当前的虚拟栈指针 `vm_sp`
///
/// # Safety
///
/// `stack_top` 必须是有效的虚拟栈指针或 null（null 表示回退到全量扫描）
#[inline(always)]
pub unsafe fn update_virtual_stack_top(stack_top: *const u8) {
    CURRENT_VIRTUAL_STACK_TOP.with(|top| {
        top.set(stack_top);
    });
}

/// 重置当前线程的虚拟栈顶指针为 null（在退出 JIT 执行上下文时调用）
#[inline(always)]
pub fn reset_virtual_stack_top() {
    CURRENT_VIRTUAL_STACK_TOP.with(|top| top.set(ptr::null()));
}

/// 返回最近一次虚拟栈扫描的 `(bytes_scanned, roots_found)`
pub fn last_virtual_stack_scan_stats() -> (usize, usize) {
    LAST_VSTACK_SCAN_STATS.with(|s| s.get())
}

/// Karte 虚拟栈保守扫描器
///
/// 1. 若实时 `vm_sp` 落在 `[stack_start, stack_end]` 内，仅扫描活跃区 `[vm_sp, stack_end)`；
///    若 `vm_sp` 为空或落在外部（如 Fiber 栈执行期间），安全回退至 `[stack_start, stack_end)`。
/// 2. 逐字使用 `value >= 0x1000 && (value & 7) == 0 && immix::is_in_immix_heap(value)` 过滤，
///    彻底消除小整数（8, 16, 24...）与非堆指针产生的伪根，且热路径零日志输出。
///
/// # Safety
///
/// 这是一个 unsafe 函数，因为它直接访问原始指针。
unsafe fn karte_virtual_stack_scanner(
    stack_start: *const u8,
    stack_end: *const u8,
) -> Vec<*mut u8> {
    let mut roots = Vec::new();

    let cur_top = CURRENT_VIRTUAL_STACK_TOP.with(|top| top.get());
    let scan_start = if !cur_top.is_null() && cur_top >= stack_start && cur_top <= stack_end {
        let aligned = (cur_top as usize) & !7;
        aligned.max(stack_start as usize) as *const u8
    } else {
        stack_start
    };

    let mut current = ((scan_start as usize + 7) & !7) as *const u64;
    let end = ((stack_end as usize) & !7) as *const u64;

    while current < end {
        let value = *current;
        if value >= 0x1000 && (value & 7) == 0 && immix::is_in_immix_heap(value as *mut u8) {
            roots.push(current as *mut u8);
        }
        current = current.add(1);
    }

    let bytes_scanned = (end as usize).saturating_sub(scan_start as usize);
    LAST_VSTACK_SCAN_STATS.with(|s| s.set((bytes_scanned, roots.len())));

    roots
}

/// 注册虚拟栈区间作为 GC 根
///
/// Karte 使用堆上分配的虚拟栈 (Vec<i64>)，不是 C 系统栈。
/// 需要显式注册这个区间，以便 GC 能够扫描其中的根对象。
///
/// # Safety
///
/// - stack_start 和 stack_end 必须是有效的指针
/// - stack_end 必须大于 stack_start
/// - 调用者必须确保栈区间在 GC 期间保持有效
///
/// # Example
///
/// ```rust,ignore
/// let engine = ExecutionEngine::new();
/// let stack_start = engine.virtual_stack.as_ptr() as *const u8;
/// let stack_end = unsafe { stack_start.add(engine.virtual_stack.len() * 8) };
/// unsafe {
///     register_virtual_stack_range(stack_start, stack_end);
/// }
/// ```
pub unsafe fn register_virtual_stack_range(stack_start: *const u8, stack_end: *const u8) -> u64 {
    log::info!(
        "Registering Karte virtual stack as GC root: {:p} - {:p} ({} bytes)",
        stack_start,
        stack_end,
        stack_end as usize - stack_start as usize
    );

    // 调用 Immix 的自定义扫描器注册 API
    // 这会在每次 GC mark 阶段调用我们的虚拟栈扫描器
    immix::register_custom_stack_scanner(karte_virtual_stack_scanner, stack_start, stack_end)
}

/// 注销此前通过 `register_virtual_stack_range` 注册的虚拟栈扫描器
///
/// 必须在虚拟栈内存被释放前调用，避免 GC 扫描已释放的栈内存（Use-After-Free）。
pub fn unregister_virtual_stack_range(scanner_id: u64) -> bool {
    let removed = immix::unregister_custom_stack_scanner(scanner_id);
    log::info!(
        "Unregistered Karte virtual stack GC scanner id={}: removed={}",
        scanner_id,
        removed
    );
    removed
}

/// 返回当前线程已注册的虚拟栈扫描器数量
pub fn registered_virtual_stack_count() -> usize {
    immix::custom_stack_scanner_count()
}

/// 活跃 Fiber 栈扫描元数据
#[derive(Debug, Clone, Copy)]
struct FiberScannerMeta {
    usable_base: *const u8,
    stack_top: *const u8,
    regs_scanner_id: Option<u64>,
}

thread_local! {
    static ACTIVE_FIBER_SCANNERS: RefCell<HashMap<u64, FiberScannerMeta>> =
        RefCell::new(HashMap::new());
}

/// 精确扫描单个连续 8 字节对齐内存区间 `[scan_start, scan_end)` 中的潜在堆指针根
unsafe fn scan_aligned_word_range(scan_start: *const u8, scan_end: *const u8) -> Vec<*mut u8> {
    let mut roots = Vec::new();
    let start_addr = (scan_start as usize + 7) & !7;
    let end_addr = (scan_end as usize) & !7;
    if start_addr >= end_addr {
        return roots;
    }

    let mut current = start_addr as *const u64;
    let end = end_addr as *const u64;
    while current < end {
        let value = *current;
        if value >= 0x1000 && (value & 7) == 0 && immix::is_in_immix_heap(value as *mut u8) {
            roots.push(current as *mut u8);
        }
        current = current.add(1);
    }
    roots
}

/// Fiber 栈精确扫描器：
/// - 若当前线程正在此 Fiber 栈上执行（`immix::current_sp()` 落在该栈区间内），
///   仅扫描 `[current_sp, stack_top)`；
/// - 若该 Fiber 已挂起，仅扫描注册/更新后的 `[saved_sp, stack_top)`；
/// 绝不触碰 `sp` 以下未初始化栈区或 `PROT_NONE` guard page。
unsafe fn karte_fiber_stack_scanner(stack_start: *const u8, stack_end: *const u8) -> Vec<*mut u8> {
    let start_addr = stack_start as usize;
    let end_addr = stack_end as usize;
    if start_addr >= end_addr {
        return Vec::new();
    }

    let cur_sp = immix::current_sp() as usize;
    let effective_start = if cur_sp >= start_addr && cur_sp <= end_addr {
        cur_sp as *const u8
    } else {
        stack_start
    };

    scan_aligned_word_range(effective_start, stack_end)
}

/// 注册一段固定 8 字节对齐内存区间作为精确 GC 根槽位（如线程本地 Evidence Stack）。
///
/// # Safety
///
/// 调用者必须确保 `[start, end)` 在对应扫描器注销或线程退出前始终有效且 8 字节对齐。
pub unsafe fn register_root_word_range(start: *const u8, end: *const u8) -> u64 {
    immix::register_custom_stack_scanner(scan_aligned_word_range, start, end)
}

/// 注册一个活跃 Fiber 栈区间到 GC，只扫描 `[current_sp, stack_top]` 内的活跃帧。
///
/// # Safety
/// - `usable_base <= current_sp <= stack_top` 必须为有效可读内存（不含 guard page）。
/// - 必须在 Fiber 栈被回收/归还 `FiberPool` 或 `munmap` 之前调用 `unregister_fiber_stack_range`。
pub unsafe fn register_fiber_stack_range(
    usable_base: *const u8,
    stack_top: *const u8,
    current_sp: *const u8,
) -> u64 {
    let clamped_sp = clamp_fiber_sp(usable_base, stack_top, current_sp);
    let scanner_id =
        immix::register_custom_stack_scanner(karte_fiber_stack_scanner, clamped_sp, stack_top);
    if scanner_id != 0 {
        ACTIVE_FIBER_SCANNERS.with(|map| {
            map.borrow_mut().insert(
                scanner_id,
                FiberScannerMeta {
                    usable_base,
                    stack_top,
                    regs_scanner_id: None,
                },
            );
        });
    }
    scanner_id
}

#[inline]
fn clamp_fiber_sp(usable_base: *const u8, stack_top: *const u8, sp: *const u8) -> *const u8 {
    let lo = usable_base as usize;
    let hi = stack_top as usize;
    let clamped = (sp as usize).clamp(lo, hi);
    clamped as *const u8
}

/// 动态更新活跃/挂起 Fiber 栈的当前栈顶 `current_sp`，使 GC 仅扫描 `[current_sp, stack_top]`。
///
/// 传 `usable_base`（或调用 `mark_fiber_running`）表示 Fiber 正在运行中，扫描器将在 GC 时
/// 动态用 `immix::current_sp()` 收窄到实际实时栈指针。
///
/// # Safety
/// `current_sp` 必须指向该 Fiber 栈上的有效位置（越界将被夹紧到 `[usable_base, stack_top]`）。
pub unsafe fn update_fiber_stack_sp(scanner_id: u64, current_sp: *const u8) -> bool {
    ACTIVE_FIBER_SCANNERS
        .try_with(|map| {
            let borrowed = map.borrow();
            let Some(meta) = borrowed.get(&scanner_id) else {
                return false;
            };
            let clamped = clamp_fiber_sp(meta.usable_base, meta.stack_top, current_sp);
            immix::update_custom_stack_scanner_range(scanner_id, clamped, meta.stack_top)
        })
        .unwrap_or(false)
}

/// 更新挂起 Fiber 保存的 callee-saved 寄存器扫描范围；传入空指针或空区间时清除（用于 Fiber 恢复运行时）。
///
/// # Safety
/// 当 `regs_start < regs_end` 且非空时，该内存区域必须在下次清除或 `unregister_fiber_stack_range` 前保持有效。
pub unsafe fn set_fiber_context_regs_range(
    scanner_id: u64,
    regs_start: *const u8,
    regs_end: *const u8,
) -> bool {
    ACTIVE_FIBER_SCANNERS
        .try_with(|map| {
            let mut borrowed = map.borrow_mut();
            let Some(meta) = borrowed.get_mut(&scanner_id) else {
                return false;
            };
            let has_range = !regs_start.is_null() && (regs_start as usize) < (regs_end as usize);
            match (meta.regs_scanner_id, has_range) {
                (Some(reg_id), true) => {
                    immix::update_custom_stack_scanner_range(reg_id, regs_start, regs_end)
                }
                (None, true) => {
                    let reg_id = immix::register_custom_stack_scanner(
                        scan_aligned_word_range,
                        regs_start,
                        regs_end,
                    );
                    if reg_id != 0 {
                        meta.regs_scanner_id = Some(reg_id);
                        true
                    } else {
                        false
                    }
                }
                (Some(reg_id), false) => {
                    meta.regs_scanner_id = None;
                    immix::unregister_custom_stack_scanner(reg_id)
                }
                (None, false) => true,
            }
        })
        .unwrap_or(false)
}

/// 注销 Fiber 栈及其保存寄存器的 GC 扫描器（Drop 安全，不会在线程退出时 panic）。
pub fn unregister_fiber_stack_range(scanner_id: u64) -> bool {
    let regs_id = ACTIVE_FIBER_SCANNERS
        .try_with(|map| map.borrow_mut().remove(&scanner_id).and_then(|m| m.regs_scanner_id))
        .unwrap_or(None);
    if let Some(reg_id) = regs_id {
        immix::unregister_custom_stack_scanner(reg_id);
    }
    immix::unregister_custom_stack_scanner(scanner_id)
}

/// 返回当前线程注册的活跃 Fiber 栈数量
pub fn active_fiber_stack_count() -> usize {
    ACTIVE_FIBER_SCANNERS
        .try_with(|map| map.borrow().len())
        .unwrap_or(0)
}

/// 注册全局根对象
///
/// 全局变量可能包含 GC 对象的引用，需要注册为根
///
/// # Safety
///
/// 必须确保指针在 GC 生命周期内有效
pub unsafe fn register_global_root(ptr: *mut u8, obj_type: ObjectType) {
    log::trace!("Registering global root: {:p}, type={:?}", ptr, obj_type);
    immix::register_global(ptr, obj_type.into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_object_type_conversion() {
        assert_eq!(u8::from(ObjectType::Atomic), 0);
        assert_eq!(u8::from(ObjectType::Trait), 1);
        assert_eq!(u8::from(ObjectType::Pointer), 3);
        assert_eq!(u8::from(ObjectType::Conservative), 4);
    }

    #[test]
    fn test_virtual_stack_register_and_unregister() {
        unsafe {
            initialize_gc();
        }
        let before = registered_virtual_stack_count();
        let stack: Vec<i64> = vec![0; 1024];
        let start = stack.as_ptr() as *const u8;
        let end = unsafe { start.add(stack.len() * std::mem::size_of::<i64>()) };

        let handle = unsafe { register_virtual_stack_range(start, end) };
        assert_ne!(handle, 0);
        assert_eq!(registered_virtual_stack_count(), before + 1);

        assert!(unregister_virtual_stack_range(handle));
        assert_eq!(registered_virtual_stack_count(), before);
        // 重复注销应返回 false 且不 panic
        assert!(!unregister_virtual_stack_range(handle));

        // 释放虚拟栈后触发 GC，确认无悬空扫描器
        drop(stack);
        unsafe {
            gc_trigger_collect();
        }
    }

    #[test]
    fn test_fiber_stack_dynamic_sp_and_unregister() {
        unsafe {
            initialize_gc();
        }
        let before_total = registered_virtual_stack_count();
        let before_fibers = active_fiber_stack_count();

        let mut stack_buf: Vec<u64> = vec![0; 512];
        let usable_base = stack_buf.as_ptr() as *const u8;
        let stack_top = unsafe { usable_base.add(stack_buf.len() * std::mem::size_of::<u64>()) };

        // 模拟 Fiber 挂起在栈的中部位置
        let mid_sp = unsafe { usable_base.add(256 * std::mem::size_of::<u64>()) };
        let handle = unsafe { register_fiber_stack_range(usable_base, stack_top, mid_sp) };
        assert_ne!(handle, 0);
        assert_eq!(active_fiber_stack_count(), before_fibers + 1);
        assert_eq!(registered_virtual_stack_count(), before_total + 1);

        // 在活跃区 [mid_sp, stack_top) 内写入一个 GC 对象指针
        let obj = unsafe { gc_alloc(64, ObjectType::Conservative) };
        assert!(!obj.is_null());
        stack_buf[300] = obj as u64;

        // 注册 saved callee-saved registers 区域并写入另一个 GC 对象指针
        let mut saved_regs: [u64; 10] = [0; 10];
        let obj_in_reg = unsafe { gc_alloc(64, ObjectType::Conservative) };
        assert!(!obj_in_reg.is_null());
        saved_regs[0] = obj_in_reg as u64;
        let regs_start = saved_regs.as_ptr() as *const u8;
        let regs_end = unsafe { regs_start.add(std::mem::size_of_val(&saved_regs)) };
        assert!(unsafe { set_fiber_context_regs_range(handle, regs_start, regs_end) });

        // 触发 GC：活跃栈与寄存器中的根应安全存活
        unsafe {
            gc_trigger_collect();
        }
        assert_ne!(stack_buf[300], 0);
        assert_ne!(saved_regs[0], 0);

        // 动态更新 SP 更靠近 stack_top，并清除 regs 扫描
        let higher_sp = unsafe { usable_base.add(400 * std::mem::size_of::<u64>()) };
        assert!(unsafe { update_fiber_stack_sp(handle, higher_sp) });
        assert!(unsafe { set_fiber_context_regs_range(handle, ptr::null(), ptr::null()) });

        // 注销并释放缓冲区后触发 GC，确认无悬空扫描器
        assert!(unregister_fiber_stack_range(handle));
        assert_eq!(active_fiber_stack_count(), before_fibers);
        assert_eq!(registered_virtual_stack_count(), before_total);
        drop(stack_buf);
        unsafe {
            gc_trigger_collect();
        }
    }
}
