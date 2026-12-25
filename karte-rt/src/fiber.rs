//! One-shot Fiber 栈分配器（含 `PROT_NONE` guard page）、线程本地 `FiberPool`
//! 与 `OneShotContinuation` 上下文切换运行时。
//!
//! 设计目标：
//! 1. **内存安全**：每条 `FiberStack` 在低地址溢出端设置 1 页 `PROT_NONE` guard page；
//!    析构或池清理时精确 `munmap`，无泄漏。
//! 2. **严格 One-shot 语义**：每次挂起仅允许 resume 一次；对已完成/已中止/已消费的
//!    continuation 再次 resume 返回 `Err(FiberError::AlreadyResumed)`（FFI 层直接带错误中止）。
//! 3. **完整支持三种 One-shot 模式**：
//!    - 立即 1-shot resume（嵌套调用、外层 `fp`/`sp` 与局部变量完整恢复）
//!    - 延迟 1-shot resume（可存储/移动 handle、与其它 fiber 交错执行后再恢复）
//!    - 0-shot abort（不调用 resume，自动 LIFO 执行已注册的 `defer` 清理并回收栈到 `FiberPool`）
//! 4. **精确 GC 集成**：向 `karte-gc` 注册动态 `[current_sp, stack_top]` 与挂起时的
//!    callee-saved 寄存器集合，完成/中止/析构前注销，杜绝悬空指针与 guard page 误扫。

use crate::fiber_asm::{karte_fiber_switch, FiberContext};
use std::any::Any;
use std::cell::RefCell;
use std::ffi::c_void;
use std::fmt;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::ptr::{self, addr_of, addr_of_mut};

/// 默认可用 Fiber 栈大小：64 KB
pub const DEFAULT_FIBER_STACK_SIZE: usize = 64 * 1024;

/// 线程本地 `FiberPool` 默认最大缓存栈数量
pub const DEFAULT_FIBER_POOL_CAP: usize = 16;

/// C FFI 入口函数签名：`extern "C" fn(arg: i64) -> i64`
pub type FiberEntryFn = extern "C" fn(i64) -> i64;

/// C FFI `defer` 清理回调签名
pub type FiberDeferFn = extern "C" fn(*mut c_void);

/// Fiber FFI 返回状态码
pub const FIBER_STATUS_COMPLETED: i64 = 0;
pub const FIBER_STATUS_SUSPENDED: i64 = 1;
pub const FIBER_STATUS_ERROR: i64 = -1;

/// Fiber 运行时错误类型
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FiberError {
    /// `mmap` 分配栈失败（附带 errno）
    MmapFailed(i32),
    /// `mprotect` 设置 `PROT_NONE` guard page 失败（附带 errno）
    GuardPageFailed(i32),
    /// 试图 resume 一个已被消费/完成/中止的 one-shot continuation
    AlreadyResumed,
    /// 试图在尚未 `enter()` 的 continuation 上调用 `resume()`
    NotStarted,
    /// 试图重复 `enter()` 一个已经启动过的 continuation
    AlreadyStarted,
    /// 在非 Fiber 上下文中调用了 `suspend` 或 `defer` 注册
    NotInFiber,
    /// 无效的句柄或空入口函数指针
    InvalidArgument(&'static str),
}

impl fmt::Display for FiberError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FiberError::MmapFailed(errno) => write!(f, "fiber stack mmap failed (errno={})", errno),
            FiberError::GuardPageFailed(errno) => {
                write!(f, "fiber guard page mprotect failed (errno={})", errno)
            }
            FiberError::AlreadyResumed => {
                write!(f, "one-shot continuation already resumed or consumed")
            }
            FiberError::NotStarted => write!(f, "fiber has not been entered yet"),
            FiberError::AlreadyStarted => write!(f, "fiber has already been started"),
            FiberError::NotInFiber => write!(f, "operation called outside an active fiber"),
            FiberError::InvalidArgument(msg) => write!(f, "invalid fiber argument: {}", msg),
        }
    }
}

impl std::error::Error for FiberError {}

/// 查询操作系统页大小（macOS ARM64 为 16KB，Linux x86_64 通常为 4KB）
pub fn os_page_size() -> usize {
    #[cfg(unix)]
    {
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if size > 0 {
            return size as usize;
        }
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        16 * 1024
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        4 * 1024
    }
}

#[inline]
fn round_up_to_page(size: usize, page_size: usize) -> usize {
    let min_size = size.max(page_size);
    (min_size + page_size - 1) & !(page_size - 1)
}

#[cfg(unix)]
fn last_os_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
}

/// 带 `PROT_NONE` 低地址 guard page 的独立 Fiber 栈
///
/// 内存布局（低地址 -> 高地址）：
/// ```text
/// [ base .. base + guard_size )         PROT_NONE guard page（栈溢出时立即触发 SIGSEGV/SIGBUS）
/// [ usable_base .. stack_top  )         PROT_READ | PROT_WRITE 可用栈体（16 字节对齐栈顶）
/// ```
#[derive(Debug)]
pub struct FiberStack {
    base: *mut u8,
    guard_size: usize,
    usable_size: usize,
    total_size: usize,
    stack_top: *mut u8,
}

impl FiberStack {
    /// 通过 `mmap` 分配带 `PROT_NONE` guard page 的 Fiber 栈
    pub fn allocate(requested_usable_size: usize) -> Result<Self, FiberError> {
        #[cfg(unix)]
        {
            let page_size = os_page_size();
            let guard_size = page_size;
            let usable_size = round_up_to_page(requested_usable_size, page_size);
            let total_size = guard_size
                .checked_add(usable_size)
                .ok_or(FiberError::InvalidArgument("stack size overflow"))?;

            let raw = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    total_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            if raw == libc::MAP_FAILED || raw.is_null() {
                return Err(FiberError::MmapFailed(last_os_errno()));
            }

            let mprotect_res = unsafe { libc::mprotect(raw, guard_size, libc::PROT_NONE) };
            if mprotect_res != 0 {
                let err = last_os_errno();
                unsafe {
                    libc::munmap(raw, total_size);
                }
                return Err(FiberError::GuardPageFailed(err));
            }

            let base = raw as *mut u8;
            let raw_top = unsafe { base.add(total_size) } as usize;
            let stack_top = (raw_top & !15) as *mut u8;

            Ok(Self {
                base,
                guard_size,
                usable_size,
                total_size,
                stack_top,
            })
        }

        #[cfg(not(unix))]
        {
            let _ = requested_usable_size;
            Err(FiberError::MmapFailed(-1))
        }
    }

    /// 整个 mmap 区域基址（guard page 起始地址）
    #[inline]
    pub fn base(&self) -> *mut u8 {
        self.base
    }

    /// guard page 字节大小
    #[inline]
    pub fn guard_size(&self) -> usize {
        self.guard_size
    }

    /// 可用栈体字节大小（不含 guard page）
    #[inline]
    pub fn usable_size(&self) -> usize {
        self.usable_size
    }

    /// 可用栈体低地址边界（`base + guard_size`，位于 guard page 之上）
    #[inline]
    pub fn usable_base(&self) -> *mut u8 {
        unsafe { self.base.add(self.guard_size) }
    }

    /// 16 字节对齐的栈顶地址（高地址端）
    #[inline]
    pub fn stack_top(&self) -> *mut u8 {
        self.stack_top
    }
}

impl Drop for FiberStack {
    fn drop(&mut self) {
        #[cfg(unix)]
        if !self.base.is_null() && self.total_size > 0 {
            unsafe {
                libc::munmap(self.base as *mut c_void, self.total_size);
            }
            self.base = ptr::null_mut();
            self.total_size = 0;
        }
    }
}

/// 线程本地 Fiber 栈复用池（减少高频 `handle` 下的 `mmap`/`munmap` 系统调用）
pub struct FiberPool {
    max_cached: usize,
    cached: Vec<FiberStack>,
}

impl FiberPool {
    /// 创建指定最大缓存容量的 `FiberPool`
    pub fn new(max_cached: usize) -> Self {
        Self {
            max_cached,
            cached: Vec::with_capacity(max_cached),
        }
    }

    /// 从池中获取一块至少满足 `requested_size` 的 `FiberStack`；若无合适缓存则新分配
    pub fn acquire(&mut self, requested_size: usize) -> Result<FiberStack, FiberError> {
        let page_size = os_page_size();
        let target_usable = round_up_to_page(requested_size, page_size);
        if let Some(pos) = self
            .cached
            .iter()
            .position(|stack| stack.usable_size() == target_usable)
        {
            return Ok(self.cached.swap_remove(pos));
        }
        FiberStack::allocate(target_usable)
    }

    /// 归还 `FiberStack` 到池中；超过上限或非标准大栈则直接 `Drop` (`munmap`)
    pub fn release(&mut self, stack: FiberStack) {
        let default_usable = round_up_to_page(DEFAULT_FIBER_STACK_SIZE, os_page_size());
        if stack.usable_size() == default_usable && self.cached.len() < self.max_cached {
            self.cached.push(stack);
        } else {
            drop(stack);
        }
    }

    /// 当前池中缓存的栈数量
    pub fn cached_count(&self) -> usize {
        self.cached.len()
    }

    /// 清空池中所有缓存的栈（立即 `munmap`）
    pub fn clear(&mut self) {
        self.cached.clear();
    }
}

thread_local! {
    static THREAD_FIBER_POOL: RefCell<FiberPool> =
        RefCell::new(FiberPool::new(DEFAULT_FIBER_POOL_CAP));

    /// 当前线程活跃 Fiber 调用链（栈顶为正在执行的 Fiber，支持嵌套 `handle`）
    static ACTIVE_FIBER_STACK: RefCell<Vec<*mut OneShotContinuation>> =
        const { RefCell::new(Vec::new()) };
}

/// 从当前线程本地 `FiberPool` 获取一块 `FiberStack`
pub fn acquire_fiber_stack(requested_size: usize) -> Result<FiberStack, FiberError> {
    let size = if requested_size == 0 {
        DEFAULT_FIBER_STACK_SIZE
    } else {
        requested_size
    };
    THREAD_FIBER_POOL
        .try_with(|pool| pool.borrow_mut().acquire(size))
        .unwrap_or_else(|_| FiberStack::allocate(size))
}

/// 将 `FiberStack` 归还给当前线程本地 `FiberPool`（线程退出时自动退化为直接 `munmap`）
pub fn release_fiber_stack(stack: FiberStack) {
    let _ = THREAD_FIBER_POOL.try_with(|pool| {
        pool.borrow_mut().release(stack);
    });
}

/// 查询当前线程 `FiberPool` 缓存的栈数量
pub fn fiber_pool_cached_count() -> usize {
    THREAD_FIBER_POOL
        .try_with(|pool| pool.borrow().cached_count())
        .unwrap_or(0)
}

/// 清空当前线程 `FiberPool` 中所有缓存的栈
pub fn fiber_pool_clear() {
    let _ = THREAD_FIBER_POOL.try_with(|pool| pool.borrow_mut().clear());
}

/// `OneShotContinuation` 状态机
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationState {
    /// 已分配栈并初始化入口，尚未首次 `enter()`
    Created,
    /// 正在 Fiber 栈上执行 body
    Running,
    /// 已通过 `suspend` 挂起，等待一次性 `resume` 或 `abort`
    Suspended,
    /// Fiber body 已正常返回完成
    Completed,
    /// 已被 0-shot abort 或销毁（不可再 resume）
    Aborted,
}

/// 单次挂起的唯一 One-shot 令牌：防止同一挂起点被重复 resume
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeToken {
    epoch: u64,
}

/// `enter()` / `resume()` 的步进结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FiberStep {
    /// Fiber 触发了一次 effect/suspend，等待 handler 处理
    Suspended {
        tag: i64,
        payload: i64,
        token: ResumeToken,
    },
    /// Fiber body 正常执行完毕并返回最终值
    Completed(i64),
}

enum FiberEntry {
    Extern { func: FiberEntryFn, arg: i64 },
    Closure(Box<dyn FnOnce() -> i64>),
}

/// 一次性（One-shot）Continuation：封装独立 Fiber 栈、双上下文、状态机、
/// `defer` 清理栈与精确 GC 扫描句柄。
///
/// 始终通过 `Box<OneShotContinuation>` 堆分配以保证内部上下文指针地址稳定。
pub struct OneShotContinuation {
    body_ctx: FiberContext,
    handler_ctx: FiberContext,
    stack: Option<FiberStack>,
    gc_scanner_id: Option<u64>,
    state: ContinuationState,
    entry: Option<FiberEntry>,
    suspend_tag: i64,
    payload: i64,
    resume_val: i64,
    result: i64,
    suspension_epoch: u64,
    defers: Vec<Box<dyn FnOnce()>>,
    panic_payload: Option<Box<dyn Any + Send>>,
}

impl OneShotContinuation {
    /// 使用 C ABI 入口函数创建一个新的 `OneShotContinuation`
    pub fn new_extern(
        entry_fn: FiberEntryFn,
        arg: i64,
        stack_size: Option<usize>,
    ) -> Result<Box<Self>, FiberError> {
        Self::create_with_entry(
            FiberEntry::Extern {
                func: entry_fn,
                arg,
            },
            stack_size.unwrap_or(DEFAULT_FIBER_STACK_SIZE),
        )
    }

    /// 使用 Rust 闭包创建一个新的 `OneShotContinuation`
    pub fn new_closure<F>(f: F, stack_size: Option<usize>) -> Result<Box<Self>, FiberError>
    where
        F: FnOnce() -> i64 + 'static,
    {
        Self::create_with_entry(
            FiberEntry::Closure(Box::new(f)),
            stack_size.unwrap_or(DEFAULT_FIBER_STACK_SIZE),
        )
    }

    fn create_with_entry(
        entry: FiberEntry,
        requested_stack_size: usize,
    ) -> Result<Box<Self>, FiberError> {
        let stack = acquire_fiber_stack(requested_stack_size)?;
        let usable_base = stack.usable_base();
        let stack_top = stack.stack_top();

        // 注册精确 Fiber 栈 GC 扫描器（初始 current_sp == stack_top，扫描 0 字节）
        let gc_scanner_id = unsafe {
            let id = karte_gc::register_fiber_stack_range(usable_base, stack_top, stack_top);
            if id != 0 {
                Some(id)
            } else {
                None
            }
        };

        let mut cont = Box::new(Self {
            body_ctx: FiberContext::default(),
            handler_ctx: FiberContext::default(),
            stack: Some(stack),
            gc_scanner_id,
            state: ContinuationState::Created,
            entry: Some(entry),
            suspend_tag: 0,
            payload: 0,
            resume_val: 0,
            result: 0,
            suspension_epoch: 0,
            defers: Vec::new(),
            panic_payload: None,
        });

        let cont_ptr = (&mut *cont as *mut OneShotContinuation) as *mut c_void;
        unsafe {
            cont.body_ctx
                .init_for_entry(stack_top, fiber_entry_trampoline, cont_ptr);
        }

        Ok(cont)
    }

    /// 当前 continuation 状态
    #[inline]
    pub fn state(&self) -> ContinuationState {
        self.state
    }

    /// 最近一次挂起的 effect tag
    #[inline]
    pub fn suspend_tag(&self) -> i64 {
        self.suspend_tag
    }

    /// 最近一次挂起的 payload
    #[inline]
    pub fn suspend_payload(&self) -> i64 {
        self.payload
    }

    /// Fiber 完成后的返回值
    #[inline]
    pub fn result(&self) -> i64 {
        self.result
    }

    /// 获取底层 `FiberStack` 引用（若尚未释放回池）
    #[inline]
    pub fn stack(&self) -> Option<&FiberStack> {
        self.stack.as_ref()
    }

    /// 向此 continuation 注册一条 LIFO `defer` 清理回调（在正常完成或 0-shot abort 时执行）
    pub fn push_defer<F>(&mut self, cleanup: F)
    where
        F: FnOnce() + 'static,
    {
        self.defers.push(Box::new(cleanup));
    }

    /// 首次进入 Fiber 执行，直到其第一次 `suspend` 或正常完成
    pub fn enter(&mut self) -> Result<FiberStep, FiberError> {
        if self.state != ContinuationState::Created {
            return Err(FiberError::AlreadyStarted);
        }
        let saved_ev_depth = crate::evidence::evidence_depth();
        self.push_defer(move || {
            crate::evidence::evidence_truncate(saved_ev_depth);
        });
        let cont_ptr: *mut OneShotContinuation = self as *mut OneShotContinuation;
        unsafe { Self::switch_into_fiber(cont_ptr) }
    }

    /// 一次性恢复当前挂起的 Fiber，传递 `resume_val` 作为 `suspend` 的返回值。
    ///
    /// 若 continuation 已完成、已中止或尚未启动，拒绝恢复并返回错误。
    pub fn resume(&mut self, resume_val: i64) -> Result<FiberStep, FiberError> {
        match self.state {
            ContinuationState::Suspended => {}
            ContinuationState::Created => return Err(FiberError::NotStarted),
            ContinuationState::Running
            | ContinuationState::Completed
            | ContinuationState::Aborted => return Err(FiberError::AlreadyResumed),
        }
        let cont_ptr: *mut OneShotContinuation = self as *mut OneShotContinuation;
        unsafe {
            (*cont_ptr).resume_val = resume_val;
            Self::switch_into_fiber(cont_ptr)
        }
    }

    /// 使用指定挂起点的 `ResumeToken` 恢复，确保同一挂起点绝不被重复 resume
    pub fn resume_with_token(
        &mut self,
        token: ResumeToken,
        resume_val: i64,
    ) -> Result<FiberStep, FiberError> {
        if self.state != ContinuationState::Suspended || token.epoch != self.suspension_epoch {
            return Err(FiberError::AlreadyResumed);
        }
        self.resume(resume_val)
    }

    /// 0-shot abort：不恢复 Fiber，按 LIFO 执行所有 `defer` 清理，注销 GC 扫描器并归还栈到 `FiberPool`
    pub fn abort(&mut self) {
        if matches!(
            self.state,
            ContinuationState::Created | ContinuationState::Suspended
        ) {
            self.state = ContinuationState::Aborted;
            self.cleanup_resources();
        }
    }

    unsafe fn switch_into_fiber(cont_ptr: *mut OneShotContinuation) -> Result<FiberStep, FiberError> {
        // 运行前：清除挂起寄存器扫描并将栈扫描下界设为 usable_base（运行中由 current_sp 动态收窄）
        if let Some(scanner_id) = (*cont_ptr).gc_scanner_id {
            karte_gc::set_fiber_context_regs_range(scanner_id, ptr::null(), ptr::null());
            if let Some(ref stack) = (*cont_ptr).stack {
                karte_gc::update_fiber_stack_sp(scanner_id, stack.usable_base());
            }
        }

        (*cont_ptr).state = ContinuationState::Running;
        ACTIVE_FIBER_STACK.with(|stack| stack.borrow_mut().push(cont_ptr));

        // 切换到 Fiber 栈执行
        karte_fiber_switch(
            addr_of_mut!((*cont_ptr).handler_ctx),
            addr_of!((*cont_ptr).body_ctx),
        );

        // 切回外层 handler 栈后检查是否因 panic 退出
        if let Some(panic_payload) = (*cont_ptr).panic_payload.take() {
            (*cont_ptr).state = ContinuationState::Aborted;
            (*cont_ptr).cleanup_resources();
            resume_unwind(panic_payload);
        }

        match (*cont_ptr).state {
            ContinuationState::Suspended => {
                // 挂起后：精确收缩 GC 扫描范围为 [body_ctx.sp, stack_top] + saved callee-saved regs
                if let Some(scanner_id) = (*cont_ptr).gc_scanner_id {
                    let saved_sp = (*cont_ptr).body_ctx.stack_pointer();
                    karte_gc::update_fiber_stack_sp(scanner_id, saved_sp);
                    let (regs_start, regs_end) = (*cont_ptr).body_ctx.callee_saved_regs_range();
                    karte_gc::set_fiber_context_regs_range(scanner_id, regs_start, regs_end);
                }
                Ok(FiberStep::Suspended {
                    tag: (*cont_ptr).suspend_tag,
                    payload: (*cont_ptr).payload,
                    token: ResumeToken {
                        epoch: (*cont_ptr).suspension_epoch,
                    },
                })
            }
            ContinuationState::Completed => {
                let res = (*cont_ptr).result;
                (*cont_ptr).cleanup_resources();
                Ok(FiberStep::Completed(res))
            }
            _ => Err(FiberError::AlreadyResumed),
        }
    }

    fn cleanup_resources(&mut self) {
        // 先丢弃未执行的入口闭包（例如在 Created 状态下直接 abort）
        self.entry.take();

        // LIFO 执行所有已注册的 defer 清理回调
        while let Some(cleanup) = self.defers.pop() {
            cleanup();
        }

        // 在归还/释放栈之前注销 GC 扫描器，杜绝悬空指针
        if let Some(scanner_id) = self.gc_scanner_id.take() {
            karte_gc::unregister_fiber_stack_range(scanner_id);
        }

        // 将 FiberStack 归还给线程本地 FiberPool
        if let Some(stack) = self.stack.take() {
            release_fiber_stack(stack);
        }
    }
}

impl Drop for OneShotContinuation {
    fn drop(&mut self) {
        if matches!(
            self.state,
            ContinuationState::Created | ContinuationState::Suspended
        ) {
            self.state = ContinuationState::Aborted;
        }
        self.cleanup_resources();
    }
}

/// 挂起当前正在执行的 Fiber，向最近的外层 handler 传递 `(tag, payload)`，
/// 待 handler 调用 `resume(v)` 后恢复执行并返回 `v`。
pub fn suspend_current(tag: i64, payload: i64) -> Result<i64, FiberError> {
    let cont_ptr = ACTIVE_FIBER_STACK.with(|stack| stack.borrow_mut().pop());
    let Some(cont_ptr) = cont_ptr else {
        return Err(FiberError::NotInFiber);
    };

    unsafe {
        (*cont_ptr).suspend_tag = tag;
        (*cont_ptr).payload = payload;
        (*cont_ptr).suspension_epoch = (*cont_ptr).suspension_epoch.wrapping_add(1);
        (*cont_ptr).state = ContinuationState::Suspended;

        // 切回 handler 上下文
        karte_fiber_switch(
            addr_of_mut!((*cont_ptr).body_ctx),
            addr_of!((*cont_ptr).handler_ctx),
        );

        // resume 后在此处继续执行
        Ok((*cont_ptr).resume_val)
    }
}

/// 在当前正在执行的 Fiber 上注册一条 `defer` 清理回调（0-shot abort 或正常退出时按 LIFO 执行）
pub fn defer_on_current_fiber<F>(cleanup: F) -> Result<(), FiberError>
where
    F: FnOnce() + 'static,
{
    let cont_ptr = ACTIVE_FIBER_STACK.with(|stack| stack.borrow().last().copied());
    let Some(cont_ptr) = cont_ptr else {
        return Err(FiberError::NotInFiber);
    };
    unsafe {
        (*cont_ptr).push_defer(cleanup);
    }
    Ok(())
}

/// 在当前正在执行的 Fiber 上注册一条 C FFI `defer` 清理回调
pub fn defer_c_on_current_fiber(func: FiberDeferFn, arg: *mut c_void) -> Result<(), FiberError> {
    let arg_addr = arg as usize;
    defer_on_current_fiber(move || {
        func(arg_addr as *mut c_void);
    })
}

/// 返回当前是否正在某条 Fiber 栈上执行
pub fn is_in_fiber() -> bool {
    ACTIVE_FIBER_STACK.with(|stack| !stack.borrow().is_empty())
}

/// 由汇编跳板 `karte_fiber_trampoline` 调用的 Rust 入口函数
extern "C" fn fiber_entry_trampoline(raw_cont: *mut c_void) -> ! {
    let cont_ptr = raw_cont as *mut OneShotContinuation;
    unsafe {
        let entry = (*cont_ptr)
            .entry
            .take()
            .expect("fiber entry missing on first start");

        let outcome = catch_unwind(AssertUnwindSafe(move || match entry {
            FiberEntry::Extern { func, arg } => func(arg),
            FiberEntry::Closure(f) => f(),
        }));

        // 弹出活跃 Fiber 栈记录
        let popped = ACTIVE_FIBER_STACK.with(|stack| stack.borrow_mut().pop());
        debug_assert_eq!(popped, Some(cont_ptr));

        match outcome {
            Ok(val) => {
                (*cont_ptr).result = val;
                (*cont_ptr).state = ContinuationState::Completed;
            }
            Err(payload) => {
                (*cont_ptr).panic_payload = Some(payload);
                (*cont_ptr).state = ContinuationState::Aborted;
            }
        }

        // 切回外层 handler；之后绝不再恢复到此点
        karte_fiber_switch(
            addr_of_mut!((*cont_ptr).body_ctx),
            addr_of!((*cont_ptr).handler_ctx),
        );
    }

    unreachable!("completed fiber must never be resumed")
}
