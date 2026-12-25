//! Stable C99 Compiler ABI (`karte_gpu_compile_*`) for `karte-gpu`.
//!
//! Compiles `.karte` `kernel fn` source or serialized GIR JSON directly into verified
//! NVIDIA PTX text or cross-vendor SPIR-V binary word streams with ZERO Python/PyO3
//! dependencies.
//!
//! Safety guarantees across the FFI boundary:
//! - Every `extern "C"` function wraps execution in `std::panic::catch_unwind` so Rust
//!   panics never unwind across FFI.
//! - Every pointer parameter is validated before dereferencing, and output pointers are
//!   cleared to `NULL` / `0` on failure.
//! - Thread-local `karte_gpu_compiler_last_error()` captures human-readable diagnostics
//!   for every failure on the calling thread.
//! - Status codes match `karte_gpu_status_t` in `karte_gpu.h` identically.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::compile_api::{
    compile_gir_json_to_ptx, compile_gir_json_to_spirv, compile_mir_kernels, GpuCompileOptions,
    GpuCompiledOutput, GpuTarget,
};

// ---- C ABI Status Codes (identical to `karte_gpu_status_t` in `karte_gpu.h`) ----

/// C-compatible status code matching `karte_gpu_status_t`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KarteGpuStatus(pub i32);

impl KarteGpuStatus {
    pub const OK: Self = Self(0);
    pub const ERR_INVALID_ARGUMENT: Self = Self(1);
    pub const ERR_NULL_POINTER: Self = Self(2);
    pub const ERR_NO_BACKEND: Self = Self(3);
    pub const ERR_DRIVER_NOT_FOUND: Self = Self(4);
    pub const ERR_NOT_INITIALIZED: Self = Self(5);
    pub const ERR_ALLOC_FAILED: Self = Self(6);
    pub const ERR_MEMCPY_FAILED: Self = Self(7);
    pub const ERR_MODULE_LOAD_FAILED: Self = Self(8);
    pub const ERR_KERNEL_NOT_FOUND: Self = Self(9);
    pub const ERR_LAUNCH_FAILED: Self = Self(10);
    pub const ERR_SYNC_FAILED: Self = Self(11);
    pub const ERR_UNSUPPORTED: Self = Self(12);
    pub const ERR_INTERNAL: Self = Self(99);
}

// ---- Thread-Local Last Error ----

thread_local! {
    static COMPILER_LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_last_error(msg: impl AsRef<str>) {
    let clean = msg.as_ref().replace('\0', " ");
    let cstr =
        CString::new(clean).unwrap_or_else(|_| CString::new("GPU compiler error").unwrap());
    COMPILER_LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = Some(cstr);
    });
}

fn clear_last_error() {
    COMPILER_LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

struct ApiError {
    status: KarteGpuStatus,
    message: String,
}

impl ApiError {
    fn null(param: &'static str) -> Self {
        Self {
            status: KarteGpuStatus::ERR_NULL_POINTER,
            message: format!("null pointer argument: {param}"),
        }
    }

    fn invalid(msg: impl Into<String>) -> Self {
        Self {
            status: KarteGpuStatus::ERR_INVALID_ARGUMENT,
            message: msg.into(),
        }
    }

    fn compile(msg: impl Into<String>) -> Self {
        Self {
            status: KarteGpuStatus::ERR_MODULE_LOAD_FAILED,
            message: msg.into(),
        }
    }
}

fn ffi_guard<F>(f: F) -> KarteGpuStatus
where
    F: FnOnce() -> Result<(), ApiError>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => {
            clear_last_error();
            KarteGpuStatus::OK
        }
        Ok(Err(err)) => {
            set_last_error(err.message);
            err.status
        }
        Err(_) => {
            set_last_error("unexpected Rust panic inside karte-gpu compiler FFI");
            KarteGpuStatus::ERR_INTERNAL
        }
    }
}

// ---- Pure-Rust `.karte` Source -> PTX / SPIR-V Helpers ----

fn collect_hir_fn_param_types(
    expr: &karte_hir::Expr,
    out: &mut HashMap<String, Vec<Option<karte_hir::Type>>>,
) {
    if let karte_hir::Expr::Block {
        statements,
        final_expr,
        ..
    } = expr
    {
        for stmt in statements {
            if let karte_hir::Statement::FunctionDef {
                name,
                params,
                body,
                ..
            } = stmt
            {
                let tys = params.iter().map(|p| p.type_annotation.clone()).collect();
                out.insert(name.clone(), tys);
                collect_hir_fn_param_types(body, out);
            }
        }
        if let Some(fe) = final_expr {
            collect_hir_fn_param_types(fe, out);
        }
    }
}

/// Compile `.karte` source containing one or more `kernel fn` definitions into PTX or SPIR-V.
pub fn compile_karte_source(
    source: &str,
    target: GpuTarget,
    opts: &GpuCompileOptions,
) -> Result<GpuCompiledOutput, String> {
    let (tokens, lex_diag) = karte_lexer::tokenize(source);
    if lex_diag.has_errors() {
        return Err(format!("lex error: {:?}", lex_diag.diagnostics));
    }

    let (parse_opt, parse_diag) =
        karte_parser::parse_with_type_check(&tokens, karte_parser::ParserMode::Script, None);
    if parse_diag.has_errors() {
        return Err(format!("parse/typecheck error: {:?}", parse_diag.diagnostics));
    }
    let parse_result = parse_opt.ok_or_else(|| "parse failed: no AST produced".to_string())?;

    if parse_result.kernel_functions.is_empty() {
        return Err(
            "no GPU kernel functions found (declare kernels with `kernel fn ...`)".to_string(),
        );
    }

    let mut hir_param_types: HashMap<String, Vec<Option<karte_hir::Type>>> = HashMap::new();
    collect_hir_fn_param_types(parse_result.expr(), &mut hir_param_types);

    let mir_options = karte_mir::lower::LoweringOptions {
        known_functions: karte_gir::gpu_builtin_function_names(),
        module_context: Some(parse_result.module_context.clone()),
        expr_types: parse_result.expr_types.clone(),
    };
    let mir_program =
        karte_mir::lower::lower_expr_to_mir_with_options(parse_result.expr(), mir_options)
            .map_err(|errs| format!("MIR lowering failed: {}", errs.join("; ")))?;

    let (_, compiled) = compile_mir_kernels(
        &mir_program,
        &parse_result.kernel_functions,
        &hir_param_types,
        target,
        opts,
    )?;
    Ok(compiled)
}

/// Pure-Rust convenience wrapper compiling `.karte` source to NVIDIA PTX text.
pub fn compile_karte_source_to_ptx(
    source: &str,
    sm_version: (u32, u32),
    opts: &GpuCompileOptions,
) -> Result<String, String> {
    match compile_karte_source(
        source,
        GpuTarget::Ptx {
            sm_major: sm_version.0,
            sm_minor: sm_version.1,
        },
        opts,
    )? {
        GpuCompiledOutput::Ptx(ptx) => Ok(ptx),
        _ => unreachable!(),
    }
}

/// Pure-Rust convenience wrapper compiling `.karte` source to SPIR-V words.
pub fn compile_karte_source_to_spirv(
    source: &str,
    opts: &GpuCompileOptions,
) -> Result<Vec<u32>, String> {
    match compile_karte_source(source, GpuTarget::Spirv, opts)? {
        GpuCompiledOutput::Spirv(words) => Ok(words),
        _ => unreachable!(),
    }
}

unsafe fn read_utf8_input<'a>(
    ptr: *const c_char,
    len: usize,
    param_name: &'static str,
) -> Result<&'a str, ApiError> {
    if ptr.is_null() {
        return Err(ApiError::null(param_name));
    }
    let bytes: &[u8] = if len == 0 {
        CStr::from_ptr(ptr).to_bytes()
    } else {
        std::slice::from_raw_parts(ptr as *const u8, len)
    };
    if bytes.is_empty() {
        return Err(ApiError::invalid(format!("{param_name} must not be empty")));
    }
    std::str::from_utf8(bytes)
        .map_err(|_| ApiError::invalid(format!("{param_name} is not valid UTF-8")))
}

fn resolve_sm_version(sm_major: u32, sm_minor: u32) -> (u32, u32) {
    if sm_major == 0 && sm_minor == 0 {
        (8, 0)
    } else {
        (sm_major, sm_minor)
    }
}

unsafe fn write_ptx_output(
    ptx: String,
    out_ptx_ptr: *mut *mut c_char,
    out_ptx_len: *mut usize,
) -> Result<(), ApiError> {
    let clean = if ptx.as_bytes().contains(&0) {
        ptx.replace('\0', "")
    } else {
        ptx
    };
    let byte_len = clean.len();
    let cstr = CString::new(clean)
        .map_err(|_| ApiError::compile("generated PTX unexpectedly contained NUL byte"))?;
    *out_ptx_ptr = cstr.into_raw();
    *out_ptx_len = byte_len;
    Ok(())
}

unsafe fn write_spirv_output(
    words: Vec<u32>,
    out_words_ptr: *mut *mut u32,
    out_word_count: *mut usize,
) -> Result<(), ApiError> {
    if words.is_empty() {
        return Err(ApiError::compile("generated SPIR-V module was empty"));
    }
    let boxed = words.into_boxed_slice();
    let count = boxed.len();
    let raw = Box::into_raw(boxed) as *mut u32;
    *out_words_ptr = raw;
    *out_word_count = count;
    Ok(())
}

// ---- Exported C99 Compiler ABI ----

/// Return a pointer to the calling thread's last compiler error message (NUL-terminated UTF-8),
/// or `NULL` if no error has occurred since the last successful call or clear.
///
/// The returned pointer remains valid until the next `karte_gpu_compile_*` call on the same thread.
#[no_mangle]
pub extern "C" fn karte_gpu_compiler_last_error() -> *const c_char {
    COMPILER_LAST_ERROR.with(|cell| match cell.borrow().as_ref() {
        Some(cstr) => cstr.as_ptr(),
        None => std::ptr::null(),
    })
}

/// Clear the calling thread's stored compiler error message.
#[no_mangle]
pub extern "C" fn karte_gpu_compiler_clear_error() {
    clear_last_error();
}

/// Compile `.karte` UTF-8 source containing `kernel fn` definition(s) to NUL-terminated NVIDIA PTX.
///
/// - If `source_len == 0`, `source_utf8` is treated as a NUL-terminated C string.
/// - If `sm_major == 0 && sm_minor == 0`, defaults to `sm_80` (`(8, 0)`).
/// - On `KARTE_GPU_OK`, `*out_ptx_ptr` receives a heap-allocated NUL-terminated PTX string and
///   `*out_ptx_len` receives its byte length (excluding the trailing NUL). Release with
///   `karte_gpu_free_ptx(*out_ptx_ptr, *out_ptx_len)`.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_compile_karte_to_ptx(
    source_utf8: *const c_char,
    source_len: usize,
    sm_major: u32,
    sm_minor: u32,
    out_ptx_ptr: *mut *mut c_char,
    out_ptx_len: *mut usize,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if out_ptx_ptr.is_null() {
            return Err(ApiError::null("out_ptx_ptr"));
        }
        *out_ptx_ptr = std::ptr::null_mut();
        if out_ptx_len.is_null() {
            return Err(ApiError::null("out_ptx_len"));
        }
        *out_ptx_len = 0;

        let source = read_utf8_input(source_utf8, source_len, "source_utf8")?;
        let sm = resolve_sm_version(sm_major, sm_minor);
        let opts = GpuCompileOptions::default();
        let ptx = compile_karte_source_to_ptx(source, sm, &opts).map_err(ApiError::compile)?;
        write_ptx_output(ptx, out_ptx_ptr, out_ptx_len)
    })
}

/// Compile `.karte` UTF-8 source containing `kernel fn` definition(s) to a SPIR-V word buffer.
///
/// - If `source_len == 0`, `source_utf8` is treated as a NUL-terminated C string.
/// - On `KARTE_GPU_OK`, `*out_words_ptr` receives a heap-allocated array of `*out_word_count`
///   32-bit SPIR-V words (starting with magic `0x07230203`). Release with
///   `karte_gpu_free_spirv(*out_words_ptr, *out_word_count)`.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_compile_karte_to_spirv(
    source_utf8: *const c_char,
    source_len: usize,
    out_words_ptr: *mut *mut u32,
    out_word_count: *mut usize,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if out_words_ptr.is_null() {
            return Err(ApiError::null("out_words_ptr"));
        }
        *out_words_ptr = std::ptr::null_mut();
        if out_word_count.is_null() {
            return Err(ApiError::null("out_word_count"));
        }
        *out_word_count = 0;

        let source = read_utf8_input(source_utf8, source_len, "source_utf8")?;
        let opts = GpuCompileOptions::default();
        let words = compile_karte_source_to_spirv(source, &opts).map_err(ApiError::compile)?;
        write_spirv_output(words, out_words_ptr, out_word_count)
    })
}

/// Compile a serialized GIR JSON program directly to NUL-terminated NVIDIA PTX.
///
/// - If `json_len == 0`, `json_utf8` is treated as a NUL-terminated C string.
/// - If `sm_major == 0 && sm_minor == 0`, defaults to `sm_80`.
/// - Release `*out_ptx_ptr` with `karte_gpu_free_ptx(*out_ptx_ptr, *out_ptx_len)`.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_compile_gir_json_to_ptx(
    json_utf8: *const c_char,
    json_len: usize,
    sm_major: u32,
    sm_minor: u32,
    out_ptx_ptr: *mut *mut c_char,
    out_ptx_len: *mut usize,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if out_ptx_ptr.is_null() {
            return Err(ApiError::null("out_ptx_ptr"));
        }
        *out_ptx_ptr = std::ptr::null_mut();
        if out_ptx_len.is_null() {
            return Err(ApiError::null("out_ptx_len"));
        }
        *out_ptx_len = 0;

        let json = read_utf8_input(json_utf8, json_len, "json_utf8")?;
        let sm = resolve_sm_version(sm_major, sm_minor);
        let opts = GpuCompileOptions::default();
        let ptx = compile_gir_json_to_ptx(json, sm, &opts).map_err(ApiError::compile)?;
        write_ptx_output(ptx, out_ptx_ptr, out_ptx_len)
    })
}

/// Compile a serialized GIR JSON program directly to a SPIR-V word buffer.
///
/// - If `json_len == 0`, `json_utf8` is treated as a NUL-terminated C string.
/// - Release `*out_words_ptr` with `karte_gpu_free_spirv(*out_words_ptr, *out_word_count)`.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_compile_gir_json_to_spirv(
    json_utf8: *const c_char,
    json_len: usize,
    out_words_ptr: *mut *mut u32,
    out_word_count: *mut usize,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if out_words_ptr.is_null() {
            return Err(ApiError::null("out_words_ptr"));
        }
        *out_words_ptr = std::ptr::null_mut();
        if out_word_count.is_null() {
            return Err(ApiError::null("out_word_count"));
        }
        *out_word_count = 0;

        let json = read_utf8_input(json_utf8, json_len, "json_utf8")?;
        let opts = GpuCompileOptions::default();
        let words = compile_gir_json_to_spirv(json, &opts).map_err(ApiError::compile)?;
        write_spirv_output(words, out_words_ptr, out_word_count)
    })
}

/// Free a PTX string buffer returned by `karte_gpu_compile_*_to_ptx`. NULL is a safe no-op.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_free_ptx(ptr: *mut c_char, _len: usize) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            // SAFETY: `ptr` was created via `CString::into_raw` in `write_ptx_output`.
            drop(CString::from_raw(ptr));
        }
    }));
}

/// Free a SPIR-V word buffer returned by `karte_gpu_compile_*_to_spirv`.
/// Passing NULL or `word_count == 0` is a safe no-op.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_free_spirv(ptr: *mut u32, word_count: usize) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() && word_count > 0 {
            // SAFETY: `ptr` was allocated via `Box::into_raw(words.into_boxed_slice())` with length `word_count`.
            let slice_ptr = std::ptr::slice_from_raw_parts_mut(ptr, word_count);
            drop(Box::from_raw(slice_ptr));
        }
    }));
}
