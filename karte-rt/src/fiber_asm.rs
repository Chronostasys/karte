//! 底层 Fiber 上下文切换汇编原语（AArch64 / x86_64）
//!
//! 实现零分配的 callee-saved 寄存器保存/恢复与栈切换：
//! - AArch64 (AAPCS64 / macOS ARM64 & Linux ARM64):
//!   保存/恢复 `x19..x28`, `x29(fp)`, `x30(lr)`, `sp`, `d8..d15`。
//!   严格不触碰 `x18`（Apple Silicon 平台保留寄存器）。
//! - x86_64 (System V AMD64 ABI):
//!   保存/恢复 `rbx`, `rbp`, `r12..r15`, `rsp`, `rip`。

use std::mem::offset_of;

/// AArch64 平台保存的 Fiber 执行上下文
#[cfg(target_arch = "aarch64")]
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, Default)]
pub struct FiberContext {
    /// callee-saved 通用寄存器: x19..x28 (offset 0..80)
    pub gpr: [u64; 10],
    /// 帧指针 x29 (offset 80)
    pub fp: u64,
    /// 链接寄存器 / 返回地址 x30 (offset 88)
    pub lr: u64,
    /// 栈指针 sp (offset 96)
    pub sp: u64,
    /// 16 字节对齐填充 (offset 104)
    pub _pad: u64,
    /// callee-saved 浮点寄存器: d8..d15 (offset 112..176)
    pub fpr: [u64; 8],
}

/// x86_64 平台保存的 Fiber 执行上下文
#[cfg(target_arch = "x86_64")]
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, Default)]
pub struct FiberContext {
    /// offset 0
    pub rbx: u64,
    /// offset 8
    pub rbp: u64,
    /// offset 16
    pub r12: u64,
    /// offset 24
    pub r13: u64,
    /// offset 32
    pub r14: u64,
    /// offset 40
    pub r15: u64,
    /// offset 48
    pub rsp: u64,
    /// offset 56
    pub rip: u64,
}

/// 其他不支持平台的占位上下文（仅用于保持编译）
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, Default)]
pub struct FiberContext {
    pub sp: u64,
    pub pc: u64,
}

#[cfg(target_arch = "aarch64")]
const _: () = {
    assert!(offset_of!(FiberContext, gpr) == 0);
    assert!(offset_of!(FiberContext, fp) == 80);
    assert!(offset_of!(FiberContext, lr) == 88);
    assert!(offset_of!(FiberContext, sp) == 96);
    assert!(offset_of!(FiberContext, fpr) == 112);
};

#[cfg(target_arch = "x86_64")]
const _: () = {
    assert!(offset_of!(FiberContext, rbx) == 0);
    assert!(offset_of!(FiberContext, rbp) == 8);
    assert!(offset_of!(FiberContext, r12) == 16);
    assert!(offset_of!(FiberContext, r13) == 24);
    assert!(offset_of!(FiberContext, r14) == 32);
    assert!(offset_of!(FiberContext, r15) == 40);
    assert!(offset_of!(FiberContext, rsp) == 48);
    assert!(offset_of!(FiberContext, rip) == 56);
};

impl FiberContext {
    /// 返回保存的栈指针（用于 GC 精确扫描 `[sp, stack_top]`）
    #[inline]
    pub fn stack_pointer(&self) -> *const u8 {
        #[cfg(target_arch = "aarch64")]
        {
            self.sp as *const u8
        }
        #[cfg(target_arch = "x86_64")]
        {
            self.rsp as *const u8
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            self.sp as *const u8
        }
    }

    /// 返回保存的 callee-saved 通用寄存器字节区间（供 GC 挂起扫描并更新被移动的堆指针）
    #[inline]
    pub fn callee_saved_regs_range(&self) -> (*const u8, *const u8) {
        #[cfg(target_arch = "aarch64")]
        {
            let start = self.gpr.as_ptr() as *const u8;
            let end = unsafe { start.add(std::mem::size_of_val(&self.gpr)) };
            (start, end)
        }
        #[cfg(target_arch = "x86_64")]
        {
            // rbx, rbp, r12, r13, r14, r15 共 6 个连续 u64（offset 0..48）
            let start = (&self.rbx as *const u64) as *const u8;
            let end = unsafe { start.add(6 * std::mem::size_of::<u64>()) };
            (start, end)
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            (std::ptr::null(), std::ptr::null())
        }
    }

    /// 初始化一个全新的 Fiber 上下文，首次切换时跳转到 `karte_fiber_trampoline`，
    /// 再由其调用 `entry_trampoline(cont_ptr)`。
    ///
    /// # Safety
    /// - `stack_top` 必须 16 字节对齐且指向有效可写栈的顶端。
    /// - `entry_trampoline` 和 `cont_ptr` 必须在首次切换时有效。
    pub unsafe fn init_for_entry(
        &mut self,
        stack_top: *mut u8,
        entry_trampoline: extern "C" fn(*mut std::ffi::c_void) -> !,
        cont_ptr: *mut std::ffi::c_void,
    ) {
        debug_assert_eq!(
            (stack_top as usize) % 16,
            0,
            "Fiber stack_top must be 16-byte aligned"
        );
        *self = Self::default();

        #[cfg(target_arch = "aarch64")]
        {
            self.gpr[0] = entry_trampoline as usize as u64; // x19
            self.gpr[1] = cont_ptr as usize as u64; // x20
            self.fp = 0;
            self.lr = karte_fiber_trampoline as usize as u64;
            self.sp = stack_top as usize as u64;
        }

        #[cfg(target_arch = "x86_64")]
        {
            self.r12 = entry_trampoline as usize as u64;
            self.r13 = cont_ptr as usize as u64;
            self.rbp = 0;
            self.rsp = stack_top as usize as u64;
            self.rip = karte_fiber_trampoline as usize as u64;
        }

        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            let _ = (entry_trampoline, cont_ptr);
            self.sp = stack_top as usize as u64;
        }
    }
}

/// 切换执行上下文：保存当前 callee-saved 寄存器与栈到 `from`，从 `to` 恢复并跳转执行。
///
/// # Safety
/// - `from` 必须指向有效可写的 `FiberContext`。
/// - `to` 必须指向此前由 `karte_fiber_switch` 保存或 `FiberContext::init_for_entry` 初始化的有效 `FiberContext`。
/// - 不可在持有指向栈上对象的跨线程共享引用时切换。
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
#[no_mangle]
pub unsafe extern "C" fn karte_fiber_switch(from: *mut FiberContext, to: *const FiberContext) {
    core::arch::naked_asm!(
        // 保存当前上下文到 x0 (from)
        "stp x19, x20, [x0, #0]",
        "stp x21, x22, [x0, #16]",
        "stp x23, x24, [x0, #32]",
        "stp x25, x26, [x0, #48]",
        "stp x27, x28, [x0, #64]",
        "stp x29, x30, [x0, #80]",
        "mov x9, sp",
        "str x9, [x0, #96]",
        "stp d8, d9, [x0, #112]",
        "stp d10, d11, [x0, #128]",
        "stp d12, d13, [x0, #144]",
        "stp d14, d15, [x0, #160]",
        // 从 x1 (to) 恢复目标上下文
        "ldp x19, x20, [x1, #0]",
        "ldp x21, x22, [x1, #16]",
        "ldp x23, x24, [x1, #32]",
        "ldp x25, x26, [x1, #48]",
        "ldp x27, x28, [x1, #64]",
        "ldp x29, x30, [x1, #80]",
        "ldr x9, [x1, #96]",
        "mov sp, x9",
        "ldp d8, d9, [x1, #112]",
        "ldp d10, d11, [x1, #128]",
        "ldp d12, d13, [x1, #144]",
        "ldp d14, d15, [x1, #160]",
        "ret",
    );
}

/// 首次进入新 Fiber 的汇编跳板（AArch64）
///
/// 约定：`x19` = Rust 入口跳板函数指针，`x20` = `cont_ptr`，`sp` = 16 字节对齐的栈顶。
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
#[no_mangle]
pub unsafe extern "C" fn karte_fiber_trampoline() -> ! {
    core::arch::naked_asm!(
        "mov x0, x20",
        "mov x29, #0",
        "mov x30, #0",
        "blr x19",
        "brk #0",
    );
}

/// 切换执行上下文（x86_64 System V AMD64 ABI）
///
/// `rdi` = `from`, `rsi` = `to`
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[no_mangle]
pub unsafe extern "C" fn karte_fiber_switch(from: *mut FiberContext, to: *const FiberContext) {
    core::arch::naked_asm!(
        // 保存 callee-saved 寄存器到 rdi (from)
        "mov [rdi + 0], rbx",
        "mov [rdi + 8], rbp",
        "mov [rdi + 16], r12",
        "mov [rdi + 24], r13",
        "mov [rdi + 32], r14",
        "mov [rdi + 40], r15",
        "lea rax, [rsp + 8]",
        "mov [rdi + 48], rax",
        "mov rax, [rsp]",
        "mov [rdi + 56], rax",
        // 从 rsi (to) 恢复目标上下文并跳转
        "mov rbx, [rsi + 0]",
        "mov rbp, [rsi + 8]",
        "mov r12, [rsi + 16]",
        "mov r13, [rsi + 24]",
        "mov r14, [rsi + 32]",
        "mov r15, [rsi + 40]",
        "mov rsp, [rsi + 48]",
        "jmp qword ptr [rsi + 56]",
    );
}

/// 首次进入新 Fiber 的汇编跳板（x86_64）
///
/// 约定：`r12` = Rust 入口跳板函数指针，`r13` = `cont_ptr`，`rsp` = 16 字节对齐的栈顶。
/// `call r12` 压入 8 字节返回地址后，`rsp` 满足 System V AMD64 函数入口 `16n + 8` 对齐要求。
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[no_mangle]
pub unsafe extern "C" fn karte_fiber_trampoline() -> ! {
    core::arch::naked_asm!(
        "mov rdi, r13",
        "xor rbp, rbp",
        "call r12",
        "ud2",
    );
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
#[no_mangle]
pub unsafe extern "C" fn karte_fiber_switch(_from: *mut FiberContext, _to: *const FiberContext) {
    panic!("karte_fiber_switch is only implemented for aarch64 and x86_64");
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
#[no_mangle]
pub unsafe extern "C" fn karte_fiber_trampoline() -> ! {
    panic!("karte_fiber_trampoline is only implemented for aarch64 and x86_64");
}
