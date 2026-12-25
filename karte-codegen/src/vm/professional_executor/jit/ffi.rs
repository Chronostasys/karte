use super::runtime;
use karte_lir::Register;

/// 运行时固有函数
#[derive(Debug, Clone, Copy)]
pub enum RuntimeIntrinsic {
    AllocAligned,
    AllocTyped,
    Free,
    Retain,
    Release,
    GcSafepoint,
    StringConcat,
    StringEqual,
    StringCompare,
    StringCharAt,
    StringSubstring,
    StringContains,
    SplitCount,
    Trim,
    CharToString,
    ToString,
    PrintString,
    PrintNumber,
    PrintBool,
    Panic,
    MemLoad64,
    MemStore64,
    GcAlloc,
    RawSyscall6,
    FiberCreate,
    FiberEnter,
    FiberSuspend,
    FiberResume,
    FiberAbort,
    FiberDestroy,
    FiberResult,
    FiberSuspendTag,
    FiberSuspendPayload,
    SysReadFile,
    SysWriteFile,
    SysFileExists,
    SysRemoveFile,
    SysEprintln,
    SysEnvGet,
    SysClockMonotonicNs,
    SbNew,
    SbPushStr,
    SbPushChar,
    SbPushInt,
    SbLen,
    SbFinish,
    EvidencePush,
    EvidencePop,
    EvidenceLookup,
}

impl RuntimeIntrinsic {
    pub fn symbol_ptr(self) -> *const () {
        match self {
            RuntimeIntrinsic::AllocAligned => runtime::karte_jit_runtime_alloc_aligned as *const (),
            RuntimeIntrinsic::AllocTyped => runtime::karte_jit_runtime_alloc_typed as *const (),
            RuntimeIntrinsic::Free => runtime::karte_jit_runtime_free as *const (),
            RuntimeIntrinsic::Retain => runtime::karte_jit_runtime_retain as *const (),
            RuntimeIntrinsic::Release => runtime::karte_jit_runtime_release as *const (),
            RuntimeIntrinsic::GcSafepoint => runtime::karte_jit_runtime_gc_safepoint as *const (),
            RuntimeIntrinsic::StringConcat => {
                runtime::karte_jit_runtime_string_concat as *const ()
            }
            RuntimeIntrinsic::StringEqual => {
                runtime::karte_jit_runtime_string_equal as *const ()
            }
            RuntimeIntrinsic::StringCompare => {
                runtime::karte_jit_runtime_string_compare as *const ()
            }
            RuntimeIntrinsic::StringCharAt => {
                runtime::karte_jit_runtime_string_char_at as *const ()
            }
            RuntimeIntrinsic::StringSubstring => {
                runtime::karte_jit_runtime_string_substring as *const ()
            }
            RuntimeIntrinsic::StringContains => {
                runtime::karte_jit_runtime_string_contains as *const ()
            }
            RuntimeIntrinsic::SplitCount => {
                runtime::karte_jit_runtime_split_count as *const ()
            }
            RuntimeIntrinsic::Trim => {
                runtime::karte_jit_runtime_trim as *const ()
            }
            RuntimeIntrinsic::CharToString => {
                runtime::karte_jit_runtime_char_to_string as *const ()
            }
            RuntimeIntrinsic::ToString => {
                runtime::karte_jit_runtime_to_string as *const ()
            }
            RuntimeIntrinsic::PrintString => {
                runtime::karte_jit_runtime_print_string as *const ()
            }
            RuntimeIntrinsic::PrintNumber => {
                runtime::karte_jit_runtime_print_number as *const ()
            }
            RuntimeIntrinsic::PrintBool => {
                runtime::karte_jit_runtime_print_bool as *const ()
            }
            RuntimeIntrinsic::Panic => runtime::karte_jit_runtime_panic as *const (),
            RuntimeIntrinsic::MemLoad64 => {
                runtime::karte_jit_runtime_mem_load64 as *const ()
            }
            RuntimeIntrinsic::MemStore64 => {
                runtime::karte_jit_runtime_mem_store64 as *const ()
            }
            RuntimeIntrinsic::GcAlloc => {
                runtime::karte_jit_runtime_gc_alloc as *const ()
            }
            RuntimeIntrinsic::RawSyscall6 => {
                runtime::karte_jit_runtime_raw_syscall6 as *const ()
            }
            RuntimeIntrinsic::FiberCreate => runtime::karte_rt_fiber_create as *const (),
            RuntimeIntrinsic::FiberEnter => runtime::karte_rt_fiber_enter as *const (),
            RuntimeIntrinsic::FiberSuspend => runtime::karte_rt_fiber_suspend as *const (),
            RuntimeIntrinsic::FiberResume => runtime::karte_rt_fiber_resume as *const (),
            RuntimeIntrinsic::FiberAbort => runtime::karte_rt_fiber_abort as *const (),
            RuntimeIntrinsic::FiberDestroy => runtime::karte_rt_fiber_destroy as *const (),
            RuntimeIntrinsic::FiberResult => runtime::karte_rt_fiber_result as *const (),
            RuntimeIntrinsic::FiberSuspendTag => runtime::karte_rt_fiber_suspend_tag as *const (),
            RuntimeIntrinsic::FiberSuspendPayload => {
                runtime::karte_rt_fiber_suspend_payload as *const ()
            }
            RuntimeIntrinsic::SysReadFile => runtime::karte_rt_sys_read_file as *const (),
            RuntimeIntrinsic::SysWriteFile => runtime::karte_rt_sys_write_file as *const (),
            RuntimeIntrinsic::SysFileExists => runtime::karte_rt_sys_file_exists as *const (),
            RuntimeIntrinsic::SysRemoveFile => runtime::karte_rt_sys_remove_file as *const (),
            RuntimeIntrinsic::SysEprintln => runtime::karte_rt_sys_eprintln as *const (),
            RuntimeIntrinsic::SysEnvGet => runtime::karte_rt_sys_env_get as *const (),
            RuntimeIntrinsic::SysClockMonotonicNs => {
                runtime::karte_rt_sys_clock_monotonic_ns as *const ()
            }
            RuntimeIntrinsic::SbNew => runtime::karte_rt_sb_new as *const (),
            RuntimeIntrinsic::SbPushStr => runtime::karte_rt_sb_push_str as *const (),
            RuntimeIntrinsic::SbPushChar => runtime::karte_rt_sb_push_char as *const (),
            RuntimeIntrinsic::SbPushInt => runtime::karte_rt_sb_push_int as *const (),
            RuntimeIntrinsic::SbLen => runtime::karte_rt_sb_len as *const (),
            RuntimeIntrinsic::SbFinish => runtime::karte_rt_sb_finish as *const (),
            RuntimeIntrinsic::EvidencePush => runtime::karte_rt_evidence_push as *const (),
            RuntimeIntrinsic::EvidencePop => runtime::karte_rt_evidence_pop as *const (),
            RuntimeIntrinsic::EvidenceLookup => runtime::karte_rt_evidence_lookup as *const (),
        }
    }

    /// 根据符号名解析外部运行时原语（供 `Instruction::ExternCall` 使用）
    pub fn from_symbol_name(name: &str) -> Option<Self> {
        match name {
            "karte_rt_sys_read_file" => Some(Self::SysReadFile),
            "karte_rt_sys_write_file" => Some(Self::SysWriteFile),
            "karte_rt_sys_file_exists" => Some(Self::SysFileExists),
            "karte_rt_sys_remove_file" => Some(Self::SysRemoveFile),
            "karte_rt_sys_eprintln" => Some(Self::SysEprintln),
            "karte_rt_sys_env_get" => Some(Self::SysEnvGet),
            "karte_rt_sys_clock_monotonic_ns" => Some(Self::SysClockMonotonicNs),
            "karte_rt_sb_new" => Some(Self::SbNew),
            "karte_rt_sb_push_str" => Some(Self::SbPushStr),
            "karte_rt_sb_push_char" => Some(Self::SbPushChar),
            "karte_rt_sb_push_int" => Some(Self::SbPushInt),
            "karte_rt_sb_len" => Some(Self::SbLen),
            "karte_rt_sb_finish" => Some(Self::SbFinish),
            "karte_rt_evidence_push" => Some(Self::EvidencePush),
            "karte_rt_evidence_pop" => Some(Self::EvidencePop),
            "karte_rt_evidence_lookup" => Some(Self::EvidenceLookup),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            RuntimeIntrinsic::AllocAligned => "karte_jit_runtime_alloc_aligned",
            RuntimeIntrinsic::AllocTyped => "karte_jit_runtime_alloc_typed",
            RuntimeIntrinsic::Free => "karte_jit_runtime_free",
            RuntimeIntrinsic::Retain => "karte_jit_runtime_retain",
            RuntimeIntrinsic::Release => "karte_jit_runtime_release",
            RuntimeIntrinsic::GcSafepoint => "karte_jit_runtime_gc_safepoint",
            RuntimeIntrinsic::StringConcat => "karte_jit_runtime_string_concat",
            RuntimeIntrinsic::StringEqual => "karte_jit_runtime_string_equal",
            RuntimeIntrinsic::StringCompare => "karte_jit_runtime_string_compare",
            RuntimeIntrinsic::StringCharAt => "karte_jit_runtime_string_char_at",
            RuntimeIntrinsic::StringSubstring => "karte_jit_runtime_string_substring",
            RuntimeIntrinsic::StringContains => "karte_jit_runtime_string_contains",
            RuntimeIntrinsic::SplitCount => "karte_jit_runtime_split_count",
            RuntimeIntrinsic::Trim => "karte_jit_runtime_trim",
            RuntimeIntrinsic::CharToString => "karte_jit_runtime_char_to_string",
            RuntimeIntrinsic::ToString => "karte_jit_runtime_to_string",
            RuntimeIntrinsic::PrintString => "karte_jit_runtime_print_string",
            RuntimeIntrinsic::PrintNumber => "karte_jit_runtime_print_number",
            RuntimeIntrinsic::PrintBool => "karte_jit_runtime_print_bool",
            RuntimeIntrinsic::Panic => "karte_jit_runtime_panic",
            RuntimeIntrinsic::MemLoad64 => "karte_jit_runtime_mem_load64",
            RuntimeIntrinsic::MemStore64 => "karte_jit_runtime_mem_store64",
            RuntimeIntrinsic::GcAlloc => "karte_jit_runtime_gc_alloc",
            RuntimeIntrinsic::RawSyscall6 => "karte_jit_runtime_raw_syscall6",
            RuntimeIntrinsic::FiberCreate => "karte_rt_fiber_create",
            RuntimeIntrinsic::FiberEnter => "karte_rt_fiber_enter",
            RuntimeIntrinsic::FiberSuspend => "karte_rt_fiber_suspend",
            RuntimeIntrinsic::FiberResume => "karte_rt_fiber_resume",
            RuntimeIntrinsic::FiberAbort => "karte_rt_fiber_abort",
            RuntimeIntrinsic::FiberDestroy => "karte_rt_fiber_destroy",
            RuntimeIntrinsic::FiberResult => "karte_rt_fiber_result",
            RuntimeIntrinsic::FiberSuspendTag => "karte_rt_fiber_suspend_tag",
            RuntimeIntrinsic::FiberSuspendPayload => "karte_rt_fiber_suspend_payload",
            RuntimeIntrinsic::SysReadFile => "karte_rt_sys_read_file",
            RuntimeIntrinsic::SysWriteFile => "karte_rt_sys_write_file",
            RuntimeIntrinsic::SysFileExists => "karte_rt_sys_file_exists",
            RuntimeIntrinsic::SysRemoveFile => "karte_rt_sys_remove_file",
            RuntimeIntrinsic::SysEprintln => "karte_rt_sys_eprintln",
            RuntimeIntrinsic::SysEnvGet => "karte_rt_sys_env_get",
            RuntimeIntrinsic::SysClockMonotonicNs => "karte_rt_sys_clock_monotonic_ns",
            RuntimeIntrinsic::SbNew => "karte_rt_sb_new",
            RuntimeIntrinsic::SbPushStr => "karte_rt_sb_push_str",
            RuntimeIntrinsic::SbPushChar => "karte_rt_sb_push_char",
            RuntimeIntrinsic::SbPushInt => "karte_rt_sb_push_int",
            RuntimeIntrinsic::SbLen => "karte_rt_sb_len",
            RuntimeIntrinsic::SbFinish => "karte_rt_sb_finish",
            RuntimeIntrinsic::EvidencePush => "karte_rt_evidence_push",
            RuntimeIntrinsic::EvidencePop => "karte_rt_evidence_pop",
            RuntimeIntrinsic::EvidenceLookup => "karte_rt_evidence_lookup",
        }
    }

    pub fn has_result(self) -> bool {
        matches!(
            self,
            RuntimeIntrinsic::AllocAligned
                | RuntimeIntrinsic::AllocTyped
                | RuntimeIntrinsic::StringConcat
                | RuntimeIntrinsic::StringEqual
                | RuntimeIntrinsic::StringCompare
                | RuntimeIntrinsic::StringCharAt
                | RuntimeIntrinsic::StringSubstring
                | RuntimeIntrinsic::StringContains
                | RuntimeIntrinsic::SplitCount
                | RuntimeIntrinsic::Trim
                | RuntimeIntrinsic::CharToString
                | RuntimeIntrinsic::ToString
                | RuntimeIntrinsic::MemLoad64
                | RuntimeIntrinsic::GcAlloc
                | RuntimeIntrinsic::RawSyscall6
                | RuntimeIntrinsic::FiberCreate
                | RuntimeIntrinsic::FiberEnter
                | RuntimeIntrinsic::FiberSuspend
                | RuntimeIntrinsic::FiberResume
                | RuntimeIntrinsic::FiberResult
                | RuntimeIntrinsic::FiberSuspendTag
                | RuntimeIntrinsic::FiberSuspendPayload
                | RuntimeIntrinsic::SysReadFile
                | RuntimeIntrinsic::SysWriteFile
                | RuntimeIntrinsic::SysFileExists
                | RuntimeIntrinsic::SysRemoveFile
                | RuntimeIntrinsic::SysEnvGet
                | RuntimeIntrinsic::SysClockMonotonicNs
                | RuntimeIntrinsic::SbNew
                | RuntimeIntrinsic::SbPushStr
                | RuntimeIntrinsic::SbPushChar
                | RuntimeIntrinsic::SbPushInt
                | RuntimeIntrinsic::SbLen
                | RuntimeIntrinsic::SbFinish
                | RuntimeIntrinsic::EvidencePush
                | RuntimeIntrinsic::EvidencePop
                | RuntimeIntrinsic::EvidenceLookup
        )
    }
}

/// 调用参数描述
#[derive(Debug, Clone)]
pub enum RuntimeArg {
    Immediate(i64),
    Register(Register),
}

/// 整个运行时调用描述
#[derive(Debug, Clone)]
pub struct RuntimeCall {
    pub intrinsic: RuntimeIntrinsic,
    pub args: Vec<RuntimeArg>,
}

impl RuntimeCall {
    pub fn alloc(size: usize, alignment: usize) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::AllocAligned,
            args: vec![
                RuntimeArg::Immediate(size.max(8) as i64),
                RuntimeArg::Immediate(alignment.max(8) as i64),
            ],
        }
    }

    pub fn alloc_typed(size: usize, obj_type: u8) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::AllocTyped,
            args: vec![
                RuntimeArg::Immediate(size.max(8) as i64),
                RuntimeArg::Immediate(obj_type as i64),
            ],
        }
    }

    pub fn free(ptr: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::Free,
            args: vec![RuntimeArg::Register(ptr)],
        }
    }

    pub fn retain(ptr: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::Retain,
            args: vec![RuntimeArg::Register(ptr)],
        }
    }

    pub fn release(ptr: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::Release,
            args: vec![RuntimeArg::Register(ptr)],
        }
    }

    pub fn gc_safepoint() -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::GcSafepoint,
            args: vec![],
        }
    }

    pub fn string_concat(left: Register, right: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::StringConcat,
            args: vec![RuntimeArg::Register(left), RuntimeArg::Register(right)],
        }
    }

    pub fn string_equal(left: Register, right: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::StringEqual,
            args: vec![RuntimeArg::Register(left), RuntimeArg::Register(right)],
        }
    }

    pub fn string_compare(left: Register, right: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::StringCompare,
            args: vec![RuntimeArg::Register(left), RuntimeArg::Register(right)],
        }
    }

    pub fn string_char_at(str_reg: Register, index_reg: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::StringCharAt,
            args: vec![RuntimeArg::Register(str_reg), RuntimeArg::Register(index_reg)],
        }
    }

    pub fn string_substring(str_reg: Register, start_reg: Register, length_reg: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::StringSubstring,
            args: vec![RuntimeArg::Register(str_reg), RuntimeArg::Register(start_reg), RuntimeArg::Register(length_reg)],
        }
    }

    pub fn string_contains(str_reg: Register, char_code_reg: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::StringContains,
            args: vec![RuntimeArg::Register(str_reg), RuntimeArg::Register(char_code_reg)],
        }
    }

    pub fn split_count(str_reg: Register, sep_reg: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::SplitCount,
            args: vec![RuntimeArg::Register(str_reg), RuntimeArg::Register(sep_reg)],
        }
    }

    pub fn trim(str_reg: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::Trim,
            args: vec![RuntimeArg::Register(str_reg)],
        }
    }

    pub fn char_to_string(value: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::CharToString,
            args: vec![RuntimeArg::Register(value)],
        }
    }

    pub fn gc_alloc(size: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::GcAlloc,
            args: vec![RuntimeArg::Register(size)],
        }
    }

    pub fn mem_load64(addr: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::MemLoad64,
            args: vec![RuntimeArg::Register(addr)],
        }
    }

    pub fn mem_store64(addr: Register, value: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::MemStore64,
            args: vec![RuntimeArg::Register(addr), RuntimeArg::Register(value)],
        }
    }

    pub fn to_string(value: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::ToString,
            args: vec![RuntimeArg::Register(value)],
        }
    }

    pub fn print_string(ptr: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::PrintString,
            args: vec![RuntimeArg::Register(ptr)],
        }
    }

    pub fn print_number(value: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::PrintNumber,
            args: vec![RuntimeArg::Register(value)],
        }
    }

    pub fn print_bool(value: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::PrintBool,
            args: vec![RuntimeArg::Register(value)],
        }
    }

    pub fn panic() -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::Panic,
            args: vec![],
        }
    }

    pub fn fiber_create(entry_fn: Register, arg: Register, stack_size: usize) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::FiberCreate,
            args: vec![
                RuntimeArg::Register(entry_fn),
                RuntimeArg::Register(arg),
                RuntimeArg::Immediate(stack_size as i64),
            ],
        }
    }

    pub fn fiber_enter(handle: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::FiberEnter,
            args: vec![RuntimeArg::Register(handle)],
        }
    }

    pub fn fiber_suspend(tag: Register, payload: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::FiberSuspend,
            args: vec![RuntimeArg::Register(tag), RuntimeArg::Register(payload)],
        }
    }

    pub fn fiber_resume(handle: Register, resume_val: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::FiberResume,
            args: vec![
                RuntimeArg::Register(handle),
                RuntimeArg::Register(resume_val),
            ],
        }
    }

    pub fn fiber_abort(handle: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::FiberAbort,
            args: vec![RuntimeArg::Register(handle)],
        }
    }

    pub fn fiber_destroy(handle: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::FiberDestroy,
            args: vec![RuntimeArg::Register(handle)],
        }
    }

    pub fn fiber_result(handle: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::FiberResult,
            args: vec![RuntimeArg::Register(handle)],
        }
    }

    pub fn fiber_suspend_tag(handle: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::FiberSuspendTag,
            args: vec![RuntimeArg::Register(handle)],
        }
    }

    pub fn fiber_suspend_payload(handle: Register) -> Self {
        Self {
            intrinsic: RuntimeIntrinsic::FiberSuspendPayload,
            args: vec![RuntimeArg::Register(handle)],
        }
    }

    pub fn extern_call(intrinsic: RuntimeIntrinsic, args: &[Register]) -> Self {
        Self {
            intrinsic,
            args: args.iter().copied().map(RuntimeArg::Register).collect(),
        }
    }

    pub fn expects_result(&self) -> bool {
        self.intrinsic.has_result()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retain_release_calls_have_single_register_arg() {
        let dummy = Register::Virtual(42);
        let retain = RuntimeCall::retain(dummy);
        assert!(matches!(retain.intrinsic, RuntimeIntrinsic::Retain));
        assert_eq!(retain.args.len(), 1);

        let release = RuntimeCall::release(dummy);
        assert!(matches!(release.intrinsic, RuntimeIntrinsic::Release));
        assert_eq!(release.args.len(), 1);
    }

    #[test]
    fn fiber_intrinsics_have_valid_symbols_and_metadata() {
        let cases = [
            (RuntimeIntrinsic::FiberCreate, "karte_rt_fiber_create", true),
            (RuntimeIntrinsic::FiberEnter, "karte_rt_fiber_enter", true),
            (
                RuntimeIntrinsic::FiberSuspend,
                "karte_rt_fiber_suspend",
                true,
            ),
            (RuntimeIntrinsic::FiberResume, "karte_rt_fiber_resume", true),
            (RuntimeIntrinsic::FiberAbort, "karte_rt_fiber_abort", false),
            (
                RuntimeIntrinsic::FiberDestroy,
                "karte_rt_fiber_destroy",
                false,
            ),
            (RuntimeIntrinsic::FiberResult, "karte_rt_fiber_result", true),
            (
                RuntimeIntrinsic::FiberSuspendTag,
                "karte_rt_fiber_suspend_tag",
                true,
            ),
            (
                RuntimeIntrinsic::FiberSuspendPayload,
                "karte_rt_fiber_suspend_payload",
                true,
            ),
        ];

        for (intrinsic, expected_name, expected_result) in cases {
            assert_eq!(intrinsic.name(), expected_name);
            assert_eq!(intrinsic.has_result(), expected_result);
            assert!(!intrinsic.symbol_ptr().is_null());
        }

        let r0 = Register::Physical(1);
        let r1 = Register::Physical(2);
        let create = RuntimeCall::fiber_create(r0, r1, 65536);
        assert_eq!(create.args.len(), 3);
        assert!(create.expects_result());

        let abort = RuntimeCall::fiber_abort(r0);
        assert_eq!(abort.args.len(), 1);
        assert!(!abort.expects_result());
    }

    #[test]
    fn sys_and_sb_intrinsics_resolve_by_symbol_name() {
        let cases = [
            (RuntimeIntrinsic::SysReadFile, "karte_rt_sys_read_file", true),
            (RuntimeIntrinsic::SysWriteFile, "karte_rt_sys_write_file", true),
            (RuntimeIntrinsic::SysFileExists, "karte_rt_sys_file_exists", true),
            (RuntimeIntrinsic::SysRemoveFile, "karte_rt_sys_remove_file", true),
            (RuntimeIntrinsic::SysEprintln, "karte_rt_sys_eprintln", false),
            (RuntimeIntrinsic::SysEnvGet, "karte_rt_sys_env_get", true),
            (
                RuntimeIntrinsic::SysClockMonotonicNs,
                "karte_rt_sys_clock_monotonic_ns",
                true,
            ),
            (RuntimeIntrinsic::SbNew, "karte_rt_sb_new", true),
            (RuntimeIntrinsic::SbPushStr, "karte_rt_sb_push_str", true),
            (RuntimeIntrinsic::SbPushChar, "karte_rt_sb_push_char", true),
            (RuntimeIntrinsic::SbPushInt, "karte_rt_sb_push_int", true),
            (RuntimeIntrinsic::SbLen, "karte_rt_sb_len", true),
            (RuntimeIntrinsic::SbFinish, "karte_rt_sb_finish", true),
        ];

        for (intrinsic, symbol, expected_result) in cases {
            assert_eq!(intrinsic.name(), symbol);
            assert_eq!(intrinsic.has_result(), expected_result);
            assert!(!intrinsic.symbol_ptr().is_null());
            assert_eq!(
                RuntimeIntrinsic::from_symbol_name(symbol).map(|i| i.name()),
                Some(symbol)
            );
        }
        assert!(RuntimeIntrinsic::from_symbol_name("unknown_sym").is_none());
    }
}
