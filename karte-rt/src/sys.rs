//! 跨平台 OS 系统原语层（Wave 8A）
//!
//! 取代硬编码 Linux x86_64 系统调用号的旧实现，基于 Rust `std` 提供
//! macOS ARM64 / Linux x86_64 / Linux ARM64 统一的跨平台安全文件、环境、stderr 与单调时钟 FFI。
//! 所有返回字符串均按 Karte 字符串布局 `[len: i64][utf8 bytes...]` 在 Immix GC 堆上
//! 以 `ObjectType::Atomic` 分配（无指针，GC 不扫描字符串字节内容）。

use karte_gc::{gc_alloc, ObjectType};
use std::io::Write;
use std::sync::OnceLock;
use std::time::Instant;

/// 单调时钟基准点（进程生命周期内单调递增）
static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();

/// 从 Karte GC 字符串指针 `[len: i64][utf8 bytes...]` 复制出独立的 Rust `String`
/// （在任何 `gc_alloc` 前调用，保证在移动式 Immix GC 下完全安全）
pub(crate) unsafe fn read_karte_string_owned(ptr: u64) -> Option<String> {
    if ptr == 0 {
        return None;
    }
    let len = *(ptr as *const i64);
    if len < 0 {
        return None;
    }
    let slice = std::slice::from_raw_parts((ptr as *const u8).add(8), len as usize);
    String::from_utf8(slice.to_vec()).ok()
}

/// 从 Karte GC 字符串指针复制出原始字节 `Vec<u8>`（允许任意字节内容，GC 安全）
pub(crate) unsafe fn read_karte_bytes_owned(ptr: u64) -> Option<Vec<u8>> {
    if ptr == 0 {
        return None;
    }
    let len = *(ptr as *const i64);
    if len < 0 {
        return None;
    }
    let slice = std::slice::from_raw_parts((ptr as *const u8).add(8), len as usize);
    Some(slice.to_vec())
}

/// 在 Immix GC 堆上分配 `ObjectType::Atomic` 的 Karte 字符串 `[len: i64][bytes...][0-pad]`
pub(crate) unsafe fn alloc_karte_atomic_string(bytes: &[u8]) -> u64 {
    let byte_len = bytes.len();
    let padded_data = (byte_len + 7) & !7;
    let total_size = 8 + padded_data.max(8);
    let ptr = gc_alloc(total_size, ObjectType::Atomic);
    if ptr.is_null() {
        return 0;
    }
    *(ptr as *mut i64) = byte_len as i64;
    let dst = ptr.add(8);
    if byte_len > 0 {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, byte_len);
    }
    let zero_start = byte_len;
    let zero_len = total_size - 8 - zero_start;
    if zero_len > 0 {
        std::ptr::write_bytes(dst.add(zero_start), 0, zero_len);
    }
    ptr as u64
}

/// 读取任意大小文件的全部内容，返回 `ObjectType::Atomic` GC 字符串；失败返回 `0`。
/// 无 64KB 上限，无缓冲区溢出风险。
#[no_mangle]
pub extern "C" fn karte_rt_sys_read_file(path_ptr: u64) -> u64 {
    let Some(path) = (unsafe { read_karte_string_owned(path_ptr) }) else {
        return 0;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return 0;
    };
    unsafe { alloc_karte_atomic_string(&bytes) }
}

/// 将完整内容写入文件（覆盖/创建）；成功返回 `0`，失败返回 `-1`。
#[no_mangle]
pub extern "C" fn karte_rt_sys_write_file(path_ptr: u64, content_ptr: u64) -> i64 {
    let Some(path) = (unsafe { read_karte_string_owned(path_ptr) }) else {
        return -1;
    };
    let Some(content) = (unsafe { read_karte_bytes_owned(content_ptr) }) else {
        return -1;
    };
    match std::fs::write(&path, &content) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// 检查路径是否存在；存在返回 `1`，否则返回 `0`。
#[no_mangle]
pub extern "C" fn karte_rt_sys_file_exists(path_ptr: u64) -> i64 {
    let Some(path) = (unsafe { read_karte_string_owned(path_ptr) }) else {
        return 0;
    };
    if std::path::Path::new(&path).exists() {
        1
    } else {
        0
    }
}

/// 删除文件；成功返回 `0`，失败返回 `-1`。
#[no_mangle]
pub extern "C" fn karte_rt_sys_remove_file(path_ptr: u64) -> i64 {
    let Some(path) = (unsafe { read_karte_string_owned(path_ptr) }) else {
        return -1;
    };
    match std::fs::remove_file(&path) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// 向标准错误输出（stderr）打印一条消息并换行。
#[no_mangle]
pub extern "C" fn karte_rt_sys_eprintln(msg_ptr: u64) {
    let mut stderr = std::io::stderr();
    if let Some(bytes) = unsafe { read_karte_bytes_owned(msg_ptr) } {
        let _ = stderr.write_all(&bytes);
    }
    let _ = stderr.write_all(b"\n");
    let _ = stderr.flush();
}

/// 读取环境变量值，返回 `ObjectType::Atomic` GC 字符串；未设置或无效返回 `0`。
#[no_mangle]
pub extern "C" fn karte_rt_sys_env_get(name_ptr: u64) -> u64 {
    let Some(name) = (unsafe { read_karte_string_owned(name_ptr) }) else {
        return 0;
    };
    let Ok(val) = std::env::var(&name) else {
        return 0;
    };
    unsafe { alloc_karte_atomic_string(val.as_bytes()) }
}

/// 返回自进程首次调用以来的单调时钟纳秒数（严格非负、跨平台单调递增）。
#[no_mangle]
pub extern "C" fn karte_rt_sys_clock_monotonic_ns() -> i64 {
    let epoch = MONOTONIC_EPOCH.get_or_init(Instant::now);
    let nanos = epoch.elapsed().as_nanos();
    nanos.min(i64::MAX as u128) as i64
}
