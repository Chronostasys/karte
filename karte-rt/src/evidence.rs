//! 尾恢复效应（Tail-Resumptive Effect）轻量线程本地 Evidence Stack
//!
//! 当 `handle body { Eff.op(...) => { ...; resume(v) } }` 的所有分支均为尾恢复时，
//! 无需创建或切换 Fiber 栈，只需在当前线程的 Evidence Stack 上压入 `(tag, closure_ptr)`；
//! `perform Eff.op(args)` 在 O(1) 时间内查找栈顶匹配闭包并直接发起普通函数调用。
//!
//! - 零堆分配、零 Fiber 上下文切换、零系统调用；
//! - 固定 TLS 槽位在首次压栈时注册到 Immix GC 根扫描器，并随 pop 清零，确保移动 GC 下 100% 安全；
//! - 嵌套非尾恢复 Fiber handler 压入 `closure_ptr = 0` 哨兵遮蔽外层同 tag 尾恢复 handler，
//!   并在 0-shot abort 时通过 `evidence_truncate` 精确回滚深度。

use std::cell::{Cell, UnsafeCell};

/// 单线程最大嵌套 Evidence 条目数
pub const MAX_EVIDENCE_DEPTH: usize = 256;

/// 单条 Evidence 记录（固定 C 布局，供 JIT 6 指令内联快路径直接按偏移加载）
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvidenceEntry {
    pub tag: i64,
    pub closure_ptr: u64,
}

impl EvidenceEntry {
    pub const EMPTY: Self = Self {
        tag: 0,
        closure_ptr: 0,
    };
}

/// 线程本地 Evidence Stack（固定 C 布局，供 JIT 内联快路径零 FFI 读取栈顶）
///
/// 布局不变量（由编译期 `offset_of!` 断言强制保证）：
/// - offset `0`: `depth: usize`（当前活跃深度）
/// - offset `8`: `entries: [EvidenceEntry; MAX_EVIDENCE_DEPTH]`（每项 16 字节：`tag @ +0`, `closure_ptr @ +8`）
#[repr(C, align(8))]
pub struct EvidenceStack {
    pub depth: Cell<usize>,
    pub entries: UnsafeCell<[EvidenceEntry; MAX_EVIDENCE_DEPTH]>,
    gc_scanner_id: Cell<u64>,
}

const _: () = {
    assert!(std::mem::size_of::<usize>() == 8);
    assert!(std::mem::size_of::<EvidenceEntry>() == 16);
    assert!(std::mem::offset_of!(EvidenceEntry, tag) == 0);
    assert!(std::mem::offset_of!(EvidenceEntry, closure_ptr) == 8);
    assert!(std::mem::offset_of!(EvidenceStack, depth) == 0);
    assert!(std::mem::offset_of!(EvidenceStack, entries) == 8);
};

impl EvidenceStack {
    const fn new() -> Self {
        Self {
            depth: Cell::new(0),
            entries: UnsafeCell::new([EvidenceEntry::EMPTY; MAX_EVIDENCE_DEPTH]),
            gc_scanner_id: Cell::new(0),
        }
    }

    #[inline(always)]
    fn ensure_gc_registered(&self) {
        if self.gc_scanner_id.get() == 0 {
            let base = self.entries.get() as *const u8;
            let end = unsafe { base.add(std::mem::size_of::<[EvidenceEntry; MAX_EVIDENCE_DEPTH]>()) };
            let id = unsafe { karte_gc::register_root_word_range(base, end) };
            self.gc_scanner_id.set(id);
        }
    }

    #[inline(always)]
    fn push(&self, tag: i64, closure_ptr: u64) -> i64 {
        self.ensure_gc_registered();
        let d = self.depth.get();
        if d >= MAX_EVIDENCE_DEPTH {
            eprintln!("runtime error: evidence stack overflow (max {})", MAX_EVIDENCE_DEPTH);
            std::process::abort();
        }
        unsafe {
            (*self.entries.get())[d] = EvidenceEntry { tag, closure_ptr };
        }
        self.depth.set(d + 1);
        d as i64
    }

    #[inline(always)]
    fn pop(&self, count: usize) -> i64 {
        let d = self.depth.get();
        let new_d = d.saturating_sub(count);
        unsafe {
            let arr = &mut *self.entries.get();
            for slot in &mut arr[new_d..d] {
                *slot = EvidenceEntry::EMPTY;
            }
        }
        self.depth.set(new_d);
        new_d as i64
    }

    #[inline(always)]
    fn truncate(&self, target_depth: usize) {
        let d = self.depth.get();
        if target_depth < d {
            unsafe {
                let arr = &mut *self.entries.get();
                for slot in &mut arr[target_depth..d] {
                    *slot = EvidenceEntry::EMPTY;
                }
            }
            self.depth.set(target_depth);
        }
    }

    #[inline(always)]
    fn lookup(&self, tag: i64) -> u64 {
        let d = self.depth.get();
        if d == 0 {
            return 0;
        }
        unsafe {
            let arr = &*self.entries.get();
            let mut i = d;
            while i > 0 {
                i -= 1;
                let e = arr[i];
                if e.tag == tag {
                    return e.closure_ptr;
                }
            }
        }
        0
    }
}

impl Drop for EvidenceStack {
    fn drop(&mut self) {
        let id = self.gc_scanner_id.get();
        if id != 0 {
            karte_gc::unregister_virtual_stack_range(id);
        }
    }
}

thread_local! {
    static EVIDENCE_STACK: EvidenceStack = const { EvidenceStack::new() };
}

/// 返回当前线程 `EvidenceStack` 的固定布局地址（供 JIT 内联 6 指令快路径直接读取）
///
/// 栈顶条目地址公式（当 `depth > 0`）：
/// - `top_ptr = ev_ptr + depth * 16`
/// - `top.tag = *(top_ptr - 8)`
/// - `top.closure_ptr = *(top_ptr)`
#[inline(always)]
pub fn evidence_stack_ptr() -> *const EvidenceStack {
    EVIDENCE_STACK.with(|s| s as *const EvidenceStack)
}

/// 获取当前线程 Evidence Stack 深度（供 Fiber 进入前保存快照）
#[inline(always)]
pub fn evidence_depth() -> usize {
    EVIDENCE_STACK.with(|s| s.depth.get())
}

/// 将当前线程 Evidence Stack 截断回指定深度（供 Fiber 0-shot abort 清理嵌套尾恢复 handler）
#[inline(always)]
pub fn evidence_truncate(target_depth: usize) {
    EVIDENCE_STACK.with(|s| s.truncate(target_depth));
}

/// 压入一条尾恢复效应处理闭包（`closure_ptr == 0` 表示非尾恢复 Fiber 遮蔽哨兵）
#[no_mangle]
pub extern "C" fn karte_rt_evidence_push(tag: i64, closure_ptr: u64) -> i64 {
    EVIDENCE_STACK.with(|s| s.push(tag, closure_ptr))
}

/// 弹出顶部 `count` 条 Evidence 记录并清零对应 GC 根槽位
#[no_mangle]
pub extern "C" fn karte_rt_evidence_pop(count: i64) -> i64 {
    if count <= 0 {
        return evidence_depth() as i64;
    }
    EVIDENCE_STACK.with(|s| s.pop(count as usize))
}

/// 自顶向下查找匹配 `tag` 的最新尾恢复处理闭包指针（未命中或被 Fiber 哨兵遮蔽返回 `0`）
#[no_mangle]
pub extern "C" fn karte_rt_evidence_lookup(tag: i64) -> u64 {
    EVIDENCE_STACK.with(|s| s.lookup(tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_push_lookup_shadow_and_pop() {
        let base = evidence_depth();
        assert_eq!(karte_rt_evidence_lookup(101), 0);

        karte_rt_evidence_push(101, 0x1000);
        karte_rt_evidence_push(202, 0x2000);
        assert_eq!(karte_rt_evidence_lookup(101), 0x1000);
        assert_eq!(karte_rt_evidence_lookup(202), 0x2000);

        // 内层遮蔽哨兵 (closure_ptr = 0) 应隐藏外层同 tag handler
        karte_rt_evidence_push(101, 0);
        assert_eq!(karte_rt_evidence_lookup(101), 0);
        assert_eq!(karte_rt_evidence_lookup(202), 0x2000);

        karte_rt_evidence_pop(1);
        assert_eq!(karte_rt_evidence_lookup(101), 0x1000);

        evidence_truncate(base);
        assert_eq!(evidence_depth(), base);
        assert_eq!(karte_rt_evidence_lookup(101), 0);
    }

    #[test]
    fn evidence_stack_ptr_matches_jit_fixed_offset_formula() {
        let base = evidence_depth();
        let ev_ptr = evidence_stack_ptr() as *const u8;
        assert!(!ev_ptr.is_null());

        karte_rt_evidence_push(777, 0xDEAD_BEEF_1234);
        karte_rt_evidence_push(888, 0xCAFE_BABE_5678);

        unsafe {
            let depth = *(ev_ptr as *const usize);
            assert_eq!(depth, base + 2);
            // JIT 公式: top_ptr = ev_ptr + depth * 16; tag @ top_ptr - 8; closure @ top_ptr
            let top_ptr = ev_ptr.add(depth * 16);
            let top_tag = *(top_ptr.sub(8) as *const i64);
            let top_closure = *(top_ptr as *const u64);
            assert_eq!(top_tag, 888);
            assert_eq!(top_closure, 0xCAFE_BABE_5678);
        }

        evidence_truncate(base);
        unsafe {
            assert_eq!(*(ev_ptr as *const usize), base);
        }
    }
}
