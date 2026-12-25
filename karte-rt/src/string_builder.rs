//! 摊还 O(N)、GC 安全的 `ObjectType::Atomic` StringBuilder 运行时原语（Wave 8A）
//!
//! 内存布局（单个 Immix `ObjectType::Atomic` 堆对象，无内部指针，GC 零扫描开销且永不泄漏）：
//! ```text
//! offset 0:  len: i64   (当前已写入字节数)
//! offset 8:  cap: i64   (数据区容量字节数)
//! offset 16: data: [u8; cap]
//! ```
//!
//! - 容量充足时原地追加（零分配、零 GC 触发）；
//! - 容量不足时先将旧内容与待追加内容拷贝至 Rust 栈/堆缓冲（移动式 GC 安全），
//!   再按几何倍增（`cap * 2`）分配新的 `ObjectType::Atomic` 缓冲并返回新句柄；
//! - `karte_rt_sb_finish` 生成不可变的 Karte 字符串 `[len: i64][utf8 bytes...]`（同样为 `ObjectType::Atomic`）。

use crate::sys::{alloc_karte_atomic_string, read_karte_bytes_owned};
use karte_gc::{gc_alloc, ObjectType};

const SB_HEADER_SIZE: usize = 16;
const SB_MIN_CAP: usize = 32;

/// 分配一个新的 `ObjectType::Atomic` StringBuilder 对象
unsafe fn alloc_sb_raw(cap: usize) -> u64 {
    let actual_cap = cap.max(SB_MIN_CAP);
    let padded_cap = (actual_cap + 7) & !7;
    let total_size = SB_HEADER_SIZE + padded_cap;
    let ptr = gc_alloc(total_size, ObjectType::Atomic);
    if ptr.is_null() {
        return 0;
    }
    *(ptr as *mut i64) = 0;
    *(ptr.add(8) as *mut i64) = padded_cap as i64;
    ptr as u64
}

/// 将任意字节切片 `extra` 摊还 O(1) 追加到 `sb`，必要时几何倍增扩容并返回更新后的句柄。
unsafe fn sb_push_bytes(sb: u64, extra: &[u8]) -> u64 {
    if sb == 0 {
        let cap = extra.len().max(SB_MIN_CAP);
        let new_sb = alloc_sb_raw(cap);
        if new_sb == 0 {
            return 0;
        }
        if !extra.is_empty() {
            std::ptr::copy_nonoverlapping(
                extra.as_ptr(),
                (new_sb as *mut u8).add(SB_HEADER_SIZE),
                extra.len(),
            );
            *(new_sb as *mut i64) = extra.len() as i64;
        }
        return new_sb;
    }

    let cur_len = (*(sb as *const i64)).max(0) as usize;
    let cur_cap = (*(sb as *const i64).add(1)).max(0) as usize;
    let new_len = cur_len.saturating_add(extra.len());

    // 快路径：容量足够，原地追加（无 gc_alloc、无移动式 GC 风险）
    if new_len <= cur_cap {
        if !extra.is_empty() {
            let dst = (sb as *mut u8).add(SB_HEADER_SIZE + cur_len);
            std::ptr::copy_nonoverlapping(extra.as_ptr(), dst, extra.len());
            *(sb as *mut i64) = new_len as i64;
        }
        return sb;
    }

    // 扩容慢路径：先将旧数据拷贝到 Rust 缓冲区，再触发 gc_alloc（对移动式 GC 完全安全）
    let mut staged = Vec::with_capacity(new_len);
    if cur_len > 0 {
        let old_slice = std::slice::from_raw_parts((sb as *const u8).add(SB_HEADER_SIZE), cur_len);
        staged.extend_from_slice(old_slice);
    }
    staged.extend_from_slice(extra);

    let next_cap = cur_cap
        .saturating_mul(2)
        .max(new_len)
        .max(SB_MIN_CAP);
    let new_sb = alloc_sb_raw(next_cap);
    if new_sb == 0 {
        return 0;
    }
    if !staged.is_empty() {
        std::ptr::copy_nonoverlapping(
            staged.as_ptr(),
            (new_sb as *mut u8).add(SB_HEADER_SIZE),
            staged.len(),
        );
    }
    *(new_sb as *mut i64) = staged.len() as i64;
    new_sb
}

/// 创建新的 StringBuilder，初始容量为 `initial_cap`（小于最小容量时自动取 32B）。
#[no_mangle]
pub extern "C" fn karte_rt_sb_new(initial_cap: i64) -> u64 {
    let cap = if initial_cap <= 0 {
        SB_MIN_CAP
    } else {
        initial_cap as usize
    };
    unsafe { alloc_sb_raw(cap) }
}

/// 追加一个 Karte 字符串 `[len: i64][bytes...]`，返回（可能已扩容的）StringBuilder 句柄。
#[no_mangle]
pub extern "C" fn karte_rt_sb_push_str(sb: u64, s: u64) -> u64 {
    if s == 0 {
        return sb;
    }
    unsafe {
        let s_len = *(s as *const i64);
        if s_len <= 0 {
            return sb;
        }
        let s_len = s_len as usize;
        // 快路径：若容量足够，直接无拷贝追加（不触发 gc_alloc）
        if sb != 0 {
            let cur_len = (*(sb as *const i64)).max(0) as usize;
            let cur_cap = (*(sb as *const i64).add(1)).max(0) as usize;
            if cur_len.saturating_add(s_len) <= cur_cap {
                let src = (s as *const u8).add(8);
                let dst = (sb as *mut u8).add(SB_HEADER_SIZE + cur_len);
                std::ptr::copy_nonoverlapping(src, dst, s_len);
                *(sb as *mut i64) = (cur_len + s_len) as i64;
                return sb;
            }
        }
        // 扩容路径：先拷贝源串到 Rust Vec，防止 gc_alloc 驱逐 s 或 sb
        let Some(bytes) = read_karte_bytes_owned(s) else {
            return sb;
        };
        sb_push_bytes(sb, &bytes)
    }
}

/// 追加单个字节 / ASCII 字符（或有效 Unicode 标量值的 UTF-8 编码），返回 StringBuilder 句柄。
#[no_mangle]
pub extern "C" fn karte_rt_sb_push_char(sb: u64, ch: i64) -> u64 {
    unsafe {
        if (0..=0x7F).contains(&ch) {
            let byte = [ch as u8];
            sb_push_bytes(sb, &byte)
        } else if let Some(c) = u32::try_from(ch).ok().and_then(char::from_u32) {
            let mut buf = [0u8; 4];
            let encoded = c.encode_utf8(&mut buf);
            sb_push_bytes(sb, encoded.as_bytes())
        } else {
            let byte = [(ch & 0xFF) as u8];
            sb_push_bytes(sb, &byte)
        }
    }
}

/// 追加 64 位有符号整数的十进制文本表示，返回 StringBuilder 句柄。
#[no_mangle]
pub extern "C" fn karte_rt_sb_push_int(sb: u64, val: i64) -> u64 {
    // 使用栈上 24 字节缓冲格式化十进制整数，避免堆分配
    let mut buf = [0u8; 24];
    let mut pos = buf.len();
    let negative = val < 0;
    let mut mag: u64 = val.unsigned_abs();
    if mag == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while mag > 0 {
            pos -= 1;
            buf[pos] = b'0' + (mag % 10) as u8;
            mag /= 10;
        }
    }
    if negative {
        pos -= 1;
        buf[pos] = b'-';
    }
    unsafe { sb_push_bytes(sb, &buf[pos..]) }
}

/// 返回当前 StringBuilder 的字节长度。
#[no_mangle]
pub extern "C" fn karte_rt_sb_len(sb: u64) -> i64 {
    if sb == 0 {
        return 0;
    }
    unsafe { (*(sb as *const i64)).max(0) }
}

/// 将 StringBuilder 内容封存为不可变的 `ObjectType::Atomic` Karte 字符串 `[len: i64][utf8 bytes...]`。
#[no_mangle]
pub extern "C" fn karte_rt_sb_finish(sb: u64) -> u64 {
    unsafe {
        if sb == 0 {
            return alloc_karte_atomic_string(&[]);
        }
        let len = (*(sb as *const i64)).max(0) as usize;
        if len == 0 {
            return alloc_karte_atomic_string(&[]);
        }
        // 先复制到 Rust 缓冲区，避免 alloc_karte_atomic_string 触发 GC 移动 sb
        let slice = std::slice::from_raw_parts((sb as *const u8).add(SB_HEADER_SIZE), len);
        let owned = slice.to_vec();
        alloc_karte_atomic_string(&owned)
    }
}
