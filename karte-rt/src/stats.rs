/// 运行时堆统计快照（保留给 CLI `--heap-stats` 接口兼容）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeapStats {
    pub total_allocations: u64,
    pub active_allocations: u64,
    pub bytes_in_use: usize,
    pub peak_bytes: usize,
    /// 当前跟踪的 RC 对象数量（GC 模式下为 0）
    pub rc_tracked_objects: u64,
    /// retain/release 调用次数（GC 模式下为 0）
    pub total_retain_ops: u64,
    pub total_release_ops: u64,
    /// 强引用变为 0 的 release 次数（GC 模式下为 0）
    pub rc_zero_releases: u64,
}

pub fn current_stats() -> HeapStats {
    HeapStats::default()
}
