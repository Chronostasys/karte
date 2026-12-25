//! JIT 运行时辅助函数
//!
//! 该模块仅保留对 `karte-rt` 运行时 FFI 的再导出，便于历史代码逐步迁移。

pub use karte_rt::ffi::{
    karte_jit_runtime_alloc, karte_jit_runtime_alloc_aligned, karte_jit_runtime_alloc_typed,
    karte_jit_runtime_free,
    karte_jit_runtime_gc_safepoint, karte_jit_runtime_heap_stats, karte_jit_runtime_print_bool,
    karte_jit_runtime_print_number, karte_jit_runtime_print_string, karte_jit_runtime_panic,
    karte_jit_runtime_release,
    karte_jit_runtime_retain, karte_jit_runtime_string_char_at, karte_jit_runtime_string_concat,
    karte_jit_runtime_string_contains, karte_jit_runtime_string_equal, karte_jit_runtime_string_compare, karte_jit_runtime_string_substring,
    karte_jit_runtime_split_count,
    karte_jit_runtime_char_to_string,
    karte_jit_runtime_trim,
    karte_jit_runtime_to_string,
    karte_jit_runtime_update_stack_top,
    karte_jit_runtime_mem_load64, karte_jit_runtime_mem_store64, karte_jit_runtime_gc_alloc,
    karte_jit_runtime_raw_syscall6,
    karte_rt_fiber_create, karte_rt_fiber_enter, karte_rt_fiber_suspend, karte_rt_fiber_resume,
    karte_rt_fiber_abort, karte_rt_fiber_destroy, karte_rt_fiber_result,
    karte_rt_fiber_suspend_tag, karte_rt_fiber_suspend_payload,
};

pub use karte_rt::evidence::{
    evidence_stack_ptr, karte_rt_evidence_lookup, karte_rt_evidence_pop, karte_rt_evidence_push,
};
// Wave 8A: 跨平台 OS 系统原语与摊还 O(N) StringBuilder FFI 符号注册
pub use karte_rt::string_builder::{
    karte_rt_sb_finish, karte_rt_sb_len, karte_rt_sb_new, karte_rt_sb_push_char,
    karte_rt_sb_push_int, karte_rt_sb_push_str,
};
pub use karte_rt::sys::{
    karte_rt_sys_clock_monotonic_ns, karte_rt_sys_env_get, karte_rt_sys_eprintln,
    karte_rt_sys_file_exists, karte_rt_sys_read_file, karte_rt_sys_remove_file,
    karte_rt_sys_write_file,
};
