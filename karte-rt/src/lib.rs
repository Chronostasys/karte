//! Karte 运行时支持库
//!
//! 提供供 JIT 代码复用的 FFI 入口与堆统计快照结构。

pub mod evidence;
pub mod ffi;
pub mod fiber;
pub mod fiber_asm;
pub mod stats;
pub mod string_builder;
pub mod sys;

pub use evidence::{
    evidence_depth, evidence_stack_ptr, evidence_truncate, karte_rt_evidence_lookup,
    karte_rt_evidence_pop, karte_rt_evidence_push, EvidenceEntry, EvidenceStack,
    MAX_EVIDENCE_DEPTH,
};
pub use ffi::{zero_arg_singleton_ptr, ZeroArgEnumSingleton, ZERO_ARG_ENUM_SINGLETONS};

pub use fiber::{
    acquire_fiber_stack, defer_c_on_current_fiber, defer_on_current_fiber,
    fiber_pool_cached_count, fiber_pool_clear, is_in_fiber, os_page_size, release_fiber_stack,
    suspend_current, ContinuationState, FiberDeferFn, FiberEntryFn, FiberError, FiberPool,
    FiberStack, FiberStep, OneShotContinuation, ResumeToken, DEFAULT_FIBER_POOL_CAP,
    DEFAULT_FIBER_STACK_SIZE, FIBER_STATUS_COMPLETED, FIBER_STATUS_ERROR, FIBER_STATUS_SUSPENDED,
};
pub use fiber_asm::{karte_fiber_switch, FiberContext};
pub use stats::HeapStats;
pub use string_builder::{
    karte_rt_sb_finish, karte_rt_sb_len, karte_rt_sb_new, karte_rt_sb_push_char,
    karte_rt_sb_push_int, karte_rt_sb_push_str,
};
pub use sys::{
    karte_rt_sys_clock_monotonic_ns, karte_rt_sys_env_get, karte_rt_sys_eprintln,
    karte_rt_sys_file_exists, karte_rt_sys_read_file, karte_rt_sys_remove_file,
    karte_rt_sys_write_file,
};

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    /// 固定布局的测试用 Karte 字符串对象 `[length: i64][bytes...]`
    /// 放在非 GC 堆上，避免 debug 模式 auto-GC 在多次测试调用之间移动源对象指针
    #[repr(C, align(8))]
    struct StaticKarteString {
        len: i64,
        bytes: [u8; 16],
    }

    impl StaticKarteString {
        fn new(s: &str) -> Self {
            assert!(s.len() <= 16);
            let mut bytes = [0u8; 16];
            bytes[..s.len()].copy_from_slice(s.as_bytes());
            Self {
                len: s.len() as i64,
                bytes,
            }
        }

        fn as_u64_ptr(&self) -> u64 {
            (self as *const Self) as u64
        }
    }

    /// 读取 Karte 字符串内容
    unsafe fn read_karte_string(ptr: u64) -> String {
        assert_ne!(ptr, 0);
        let len = *(ptr as *const i64);
        assert!(len >= 0);
        let slice = std::slice::from_raw_parts((ptr as *const u8).add(8), len as usize);
        String::from_utf8(slice.to_vec()).expect("valid utf8")
    }

    #[test]
    #[serial]
    fn alloc_and_free_through_ffi() {
        // 初始化 GC
        unsafe {
            karte_gc::initialize_gc();
        }

        let ptr = ffi::karte_jit_runtime_alloc_aligned(32, 16);
        assert_ne!(ptr, 0);

        // free 在 GC 模式下是 no-op，但不应崩溃
        ffi::karte_jit_runtime_free(ptr);

        // 验证指针仍然有效（GC 还未回收）
        unsafe {
            let byte_ptr = ptr as *mut u8;
            assert_eq!(*byte_ptr, 0); // 应该是已清零的内存
        }
    }

    #[test]
    #[serial]
    fn gc_alloc_basic() {
        unsafe {
            karte_gc::initialize_gc();
        }

        // 测试多次分配都成功
        for i in 0..10 {
            let size = 64 + i * 8;
            let ptr = ffi::karte_jit_runtime_alloc(size);
            assert_ne!(ptr, 0, "分配 {} 字节失败", size);

            // 验证内存可写
            unsafe {
                let byte_ptr = ptr as *mut u8;
                *byte_ptr = i as u8;
                assert_eq!(*byte_ptr, i as u8);
            }
        }
    }

    #[test]
    #[serial]
    fn gc_alloc_zeroed() {
        unsafe {
            karte_gc::initialize_gc();
        }

        let ptr = ffi::karte_jit_runtime_alloc(128);
        assert_ne!(ptr, 0);

        // 验证内存已清零
        unsafe {
            let byte_ptr = ptr as *mut u8;
            for i in 0..128 {
                assert_eq!(*byte_ptr.add(i), 0, "字节 {} 应该为 0", i);
            }
        }
    }

    #[test]
    #[serial]
    fn retain_and_release_are_noop() {
        unsafe {
            karte_gc::initialize_gc();
        }

        let ptr = ffi::karte_jit_runtime_alloc(8);
        assert_ne!(ptr, 0);

        // retain 和 release 在 GC 模式下是 no-op
        // 它们不应崩溃
        ffi::karte_jit_runtime_retain(ptr);
        ffi::karte_jit_runtime_release(ptr);
        ffi::karte_jit_runtime_release(ptr);

        // 指针仍然有效（GC 管理）
        unsafe {
            let byte_ptr = ptr as *mut u8;
            *byte_ptr = 42;
            assert_eq!(*byte_ptr, 42);
        }
    }

    #[test]
    #[serial]
    fn string_char_at_valid_and_oob_bounds() {
        unsafe {
            karte_gc::initialize_gc();

            let s_obj = StaticKarteString::new("hello");
            let s = s_obj.as_u64_ptr();

            // 合法边界：首字符与末字符
            let c0 = ffi::karte_jit_runtime_string_char_at(s, 0);
            assert_eq!(read_karte_string(c0), "h");
            let c4 = ffi::karte_jit_runtime_string_char_at(s, 4);
            assert_eq!(read_karte_string(c4), "o");

            // 越界：index == len 和 index > len 返回空字符串，无 OOB 读取
            let oob_eq = ffi::karte_jit_runtime_string_char_at(s, 5);
            assert_eq!(read_karte_string(oob_eq), "");
            let oob_far = ffi::karte_jit_runtime_string_char_at(s, 9999);
            assert_eq!(read_karte_string(oob_far), "");

            // 负索引（i64::MIN / -1 转为 u64）返回空字符串
            let neg_one = ffi::karte_jit_runtime_string_char_at(s, (-1i64) as u64);
            assert_eq!(read_karte_string(neg_one), "");
            let neg_min = ffi::karte_jit_runtime_string_char_at(s, i64::MIN as u64);
            assert_eq!(read_karte_string(neg_min), "");

            // 空字符串任意索引返回空字符串
            let empty_obj = StaticKarteString::new("");
            let empty_c0 = ffi::karte_jit_runtime_string_char_at(empty_obj.as_u64_ptr(), 0);
            assert_eq!(read_karte_string(empty_c0), "");

            // 空指针返回 0
            assert_eq!(ffi::karte_jit_runtime_string_char_at(0, 0), 0);
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn raw_syscall6_non_linux_returns_error_without_trapping() {
        let ret = ffi::karte_jit_runtime_raw_syscall6(0, 0, 0, 0, 0, 0, 0);
        assert_eq!(ret as i64, -1);
    }

    /// 在非 GC 堆上构造任意长度的 Karte 字符串（用于 FFI 单元测试输入）
    fn make_pinned_karte_string(s: &str) -> Vec<u8> {
        let bytes = s.as_bytes();
        let mut buf = vec![0u8; 8 + ((bytes.len() + 7) & !7).max(8)];
        buf[..8].copy_from_slice(&(bytes.len() as i64).to_le_bytes());
        buf[8..8 + bytes.len()].copy_from_slice(bytes);
        buf
    }

    #[test]
    #[serial]
    fn sys_file_io_over_100kb_exists_remove_env_and_clock() {
        unsafe {
            karte_gc::initialize_gc();
        }

        // 1. 超过 100KB 文件读写、存在性检查与删除（无 64KB 截断上限）
        let tmp_path = std::env::temp_dir().join(format!(
            "karte_rt_sys_test_{}.txt",
            std::process::id()
        ));
        let path_str = tmp_path.to_string_lossy().to_string();
        let path_buf = make_pinned_karte_string(&path_str);
        let path_ptr = path_buf.as_ptr() as u64;

        let large_payload = "Karte-Wave8A-Syslib-Payload-0123456789\n".repeat(3200); // ~124KB
        assert!(large_payload.len() > 100_000);
        let content_buf = make_pinned_karte_string(&large_payload);

        assert_eq!(
            sys::karte_rt_sys_write_file(path_ptr, content_buf.as_ptr() as u64),
            0
        );
        assert_eq!(sys::karte_rt_sys_file_exists(path_ptr), 1);

        let read_ptr = sys::karte_rt_sys_read_file(path_ptr);
        assert_ne!(read_ptr, 0);
        let read_back = unsafe { read_karte_string(read_ptr) };
        assert_eq!(read_back.len(), large_payload.len());
        assert_eq!(read_back, large_payload);

        assert_eq!(sys::karte_rt_sys_remove_file(path_ptr), 0);
        assert_eq!(sys::karte_rt_sys_file_exists(path_ptr), 0);
        assert_eq!(sys::karte_rt_sys_read_file(path_ptr), 0);

        // 2. 环境变量读取（存在与不存在）
        let env_key = "KARTE_RT_SYS_TEST_VAR_WAVE8A";
        std::env::set_var(env_key, "hello_karte_env");
        let key_buf = make_pinned_karte_string(env_key);
        let val_ptr = sys::karte_rt_sys_env_get(key_buf.as_ptr() as u64);
        assert_ne!(val_ptr, 0);
        assert_eq!(unsafe { read_karte_string(val_ptr) }, "hello_karte_env");
        std::env::remove_var(env_key);
        assert_eq!(sys::karte_rt_sys_env_get(key_buf.as_ptr() as u64), 0);

        // 3. 单调时钟与 stderr 输出
        let t1 = sys::karte_rt_sys_clock_monotonic_ns();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let t2 = sys::karte_rt_sys_clock_monotonic_ns();
        assert!(t1 >= 0);
        assert!(t2 > t1, "monotonic clock must advance: t1={}, t2={}", t1, t2);

        let msg_buf = make_pinned_karte_string("");
        sys::karte_rt_sys_eprintln(msg_buf.as_ptr() as u64);
    }

    #[test]
    #[serial]
    fn string_builder_100k_appends_fast_and_exact() {
        unsafe {
            karte_gc::initialize_gc();
        }
        let chunk_buf = make_pinned_karte_string("ab");
        let chunk_ptr = chunk_buf.as_ptr() as u64;

        let t0 = std::time::Instant::now();
        let mut sb = string_builder::karte_rt_sb_new(32);
        assert_ne!(sb, 0);
        assert_eq!(string_builder::karte_rt_sb_len(sb), 0);

        // 100,000 次追加（混合 push_str / push_char / push_int），摊还 O(N) 应在毫秒级完成
        for i in 0..50_000i64 {
            sb = string_builder::karte_rt_sb_push_str(sb, chunk_ptr);
            sb = string_builder::karte_rt_sb_push_char(sb, b':' as i64);
            if i == 0 || i == 49_999 {
                sb = string_builder::karte_rt_sb_push_int(sb, -i);
            }
        }
        let elapsed = t0.elapsed();
        let expected_len = 50_000 * 3 + 1 + 6; // "0" (1B) + "-49999" (6B)
        assert_eq!(string_builder::karte_rt_sb_len(sb), expected_len);

        let out_ptr = string_builder::karte_rt_sb_finish(sb);
        assert_ne!(out_ptr, 0);
        let result = unsafe { read_karte_string(out_ptr) };
        assert_eq!(result.len(), expected_len as usize);
        assert!(result.starts_with("ab:0ab:"));
        assert!(result.ends_with("ab:-49999"));
        assert!(
            elapsed.as_millis() < 500,
            "100k StringBuilder appends should be O(N) ms-scale, took {:?}",
            elapsed
        );
    }
}
