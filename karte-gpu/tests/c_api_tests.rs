//! Integration & parity tests for `karte-gpu`'s C99 Compiler ABI (`src/c_api.rs` + `include/karte_gpu_compiler.h`).

use std::collections::BTreeSet;
use std::ffi::{c_char, CStr, CString};
use std::path::PathBuf;
use std::thread;

use karte_gir::{GirDType, GirFunction, GirInstruction, GirOperand, GirParam, GirProgram, ThreadDim};
use karte_gpu::c_api::{self, KarteGpuStatus};

const VEC_ADD_KARTE: &str = r#"
kernel fn vec_add(a: [f32], b: [f32], out: [f32], n: number) -> () {
    let i = thread_global_id();
    if i < n {
        out[i] = a[i] + b[i];
    } else {
        ()
    }
}
"#;

fn read_compiler_last_error() -> Option<String> {
    let ptr = c_api::karte_gpu_compiler_last_error();
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
    }
}

fn sample_gir_json() -> String {
    let mut func = GirFunction::new("json_add".to_string());
    func.block_dim = (64, 1, 1);
    func.grid_dim = (1, 1, 1);
    func.params = vec![
        GirParam {
            name: "a".to_string(),
            dtype: GirDType::F32,
            is_ptr: true,
        },
        GirParam {
            name: "b".to_string(),
            dtype: GirDType::F32,
            is_ptr: true,
        },
        GirParam {
            name: "out".to_string(),
            dtype: GirDType::F32,
            is_ptr: true,
        },
    ];
    func.instructions = vec![
        GirInstruction::ThreadId {
            dst: 0,
            dim: ThreadDim::X,
        },
        GirInstruction::Mul {
            dst: 1,
            src1: GirOperand::Reg(0),
            src2: GirOperand::Imm(4),
            dtype: GirDType::I64,
        },
        GirInstruction::Add {
            dst: 2,
            src1: GirOperand::Param(0),
            src2: GirOperand::Reg(1),
            dtype: GirDType::I64,
        },
        GirInstruction::Add {
            dst: 3,
            src1: GirOperand::Param(1),
            src2: GirOperand::Reg(1),
            dtype: GirDType::I64,
        },
        GirInstruction::Add {
            dst: 4,
            src1: GirOperand::Param(2),
            src2: GirOperand::Reg(1),
            dtype: GirDType::I64,
        },
        GirInstruction::GlobalLoad {
            dst: 5,
            addr: GirOperand::Reg(2),
            dtype: GirDType::F32,
        },
        GirInstruction::GlobalLoad {
            dst: 6,
            addr: GirOperand::Reg(3),
            dtype: GirDType::F32,
        },
        GirInstruction::Add {
            dst: 7,
            src1: GirOperand::Reg(5),
            src2: GirOperand::Reg(6),
            dtype: GirDType::F32,
        },
        GirInstruction::GlobalStore {
            addr: GirOperand::Reg(4),
            src: GirOperand::Reg(7),
            dtype: GirDType::F32,
        },
        GirInstruction::Return,
    ];
    func.next_reg = 8;
    let mut prog = GirProgram::new();
    prog.add_kernel(func);
    karte_gir::json::serialize_program(&prog)
}

#[test]
fn test_compile_karte_to_ptx_nul_and_sized() {
    let c_src = CString::new(VEC_ADD_KARTE).unwrap();
    unsafe {
        // 1. NUL-terminated (`source_len == 0`), default SM `(0, 0)` -> `sm_80`
        let mut ptx_ptr: *mut c_char = std::ptr::null_mut();
        let mut ptx_len: usize = 0;
        let st = c_api::karte_gpu_compile_karte_to_ptx(
            c_src.as_ptr(),
            0,
            0,
            0,
            &mut ptx_ptr,
            &mut ptx_len,
        );
        assert_eq!(st, KarteGpuStatus::OK, "err: {:?}", read_compiler_last_error());
        assert!(!ptx_ptr.is_null());
        assert!(ptx_len > 0);
        assert!(read_compiler_last_error().is_none());

        let ptx_str = CStr::from_ptr(ptx_ptr).to_str().unwrap();
        assert_eq!(ptx_str.len(), ptx_len);
        assert!(ptx_str.contains(".target sm_80\n"), "ptx:\n{ptx_str}");
        assert!(ptx_str.contains(".entry vec_add("), "ptx:\n{ptx_str}");
        assert!(ptx_str.contains("add.f32"), "ptx:\n{ptx_str}");

        c_api::karte_gpu_free_ptx(ptx_ptr, ptx_len);

        // 2. Explicit ptr + len with custom target `sm_90`
        let mut ptx90_ptr: *mut c_char = std::ptr::null_mut();
        let mut ptx90_len: usize = 0;
        let st = c_api::karte_gpu_compile_karte_to_ptx(
            VEC_ADD_KARTE.as_ptr() as *const c_char,
            VEC_ADD_KARTE.len(),
            9,
            0,
            &mut ptx90_ptr,
            &mut ptx90_len,
        );
        assert_eq!(st, KarteGpuStatus::OK);
        let ptx90 = CStr::from_ptr(ptx90_ptr).to_str().unwrap();
        assert!(ptx90.contains(".target sm_90\n"), "ptx90:\n{ptx90}");
        c_api::karte_gpu_free_ptx(ptx90_ptr, ptx90_len);
    }
}

#[test]
fn test_compile_karte_to_spirv() {
    let c_src = CString::new(VEC_ADD_KARTE).unwrap();
    unsafe {
        let mut words_ptr: *mut u32 = std::ptr::null_mut();
        let mut word_count: usize = 0;
        let st = c_api::karte_gpu_compile_karte_to_spirv(
            c_src.as_ptr(),
            0,
            &mut words_ptr,
            &mut word_count,
        );
        assert_eq!(st, KarteGpuStatus::OK, "err: {:?}", read_compiler_last_error());
        assert!(!words_ptr.is_null());
        assert!(word_count >= 16);

        let words = std::slice::from_raw_parts(words_ptr, word_count);
        assert_eq!(words[0], 0x0723_0203, "SPIR-V magic mismatch");

        c_api::karte_gpu_free_spirv(words_ptr, word_count);
    }
}

#[test]
fn test_compile_gir_json_to_ptx_and_spirv() {
    let json = sample_gir_json();
    let c_json = CString::new(json.as_str()).unwrap();

    unsafe {
        let mut ptx_ptr: *mut c_char = std::ptr::null_mut();
        let mut ptx_len: usize = 0;
        let st = c_api::karte_gpu_compile_gir_json_to_ptx(
            c_json.as_ptr(),
            0,
            8,
            0,
            &mut ptx_ptr,
            &mut ptx_len,
        );
        assert_eq!(st, KarteGpuStatus::OK, "err: {:?}", read_compiler_last_error());
        let ptx_str = CStr::from_ptr(ptx_ptr).to_str().unwrap();
        assert!(ptx_str.contains(".target sm_80\n"));
        assert!(ptx_str.contains(".entry json_add("));
        c_api::karte_gpu_free_ptx(ptx_ptr, ptx_len);

        let mut words_ptr: *mut u32 = std::ptr::null_mut();
        let mut word_count: usize = 0;
        let st = c_api::karte_gpu_compile_gir_json_to_spirv(
            json.as_ptr() as *const c_char,
            json.len(),
            &mut words_ptr,
            &mut word_count,
        );
        assert_eq!(st, KarteGpuStatus::OK, "err: {:?}", read_compiler_last_error());
        let words = std::slice::from_raw_parts(words_ptr, word_count);
        assert_eq!(words[0], 0x0723_0203);
        c_api::karte_gpu_free_spirv(words_ptr, word_count);
    }
}

#[test]
fn test_c_api_null_invalid_and_error_diagnostics() {
    let c_src = CString::new(VEC_ADD_KARTE).unwrap();
    let empty = CString::new("").unwrap();
    let bad_utf8: [u8; 3] = [0xFF, 0xFE, 0xFD];

    unsafe {
        // Safe no-op frees
        c_api::karte_gpu_free_ptx(std::ptr::null_mut(), 0);
        c_api::karte_gpu_free_spirv(std::ptr::null_mut(), 0);
        c_api::karte_gpu_free_spirv(std::ptr::null_mut(), 42);

        // Null output pointers
        let mut ptx_ptr: *mut c_char = 0x1 as *mut c_char;
        let mut ptx_len: usize = 99;
        assert_eq!(
            c_api::karte_gpu_compile_karte_to_ptx(
                c_src.as_ptr(),
                0,
                8,
                0,
                std::ptr::null_mut(),
                &mut ptx_len
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(
            c_api::karte_gpu_compile_karte_to_ptx(
                c_src.as_ptr(),
                0,
                8,
                0,
                &mut ptx_ptr,
                std::ptr::null_mut()
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert!(ptx_ptr.is_null(), "out_ptx_ptr must be nulled on error");

        // Null input pointer clears outputs
        ptx_ptr = 0x1 as *mut c_char;
        ptx_len = 77;
        assert_eq!(
            c_api::karte_gpu_compile_karte_to_ptx(
                std::ptr::null(),
                0,
                8,
                0,
                &mut ptx_ptr,
                &mut ptx_len
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert!(ptx_ptr.is_null());
        assert_eq!(ptx_len, 0);

        // Empty input & invalid UTF-8
        assert_eq!(
            c_api::karte_gpu_compile_karte_to_ptx(empty.as_ptr(), 0, 8, 0, &mut ptx_ptr, &mut ptx_len),
            KarteGpuStatus::ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            c_api::karte_gpu_compile_karte_to_ptx(
                bad_utf8.as_ptr() as *const c_char,
                bad_utf8.len(),
                8,
                0,
                &mut ptx_ptr,
                &mut ptx_len
            ),
            KarteGpuStatus::ERR_INVALID_ARGUMENT
        );

        // SPIR-V null checks
        let mut spv_ptr: *mut u32 = 0x1 as *mut u32;
        let mut spv_len: usize = 5;
        assert_eq!(
            c_api::karte_gpu_compile_karte_to_spirv(
                std::ptr::null(),
                0,
                &mut spv_ptr,
                &mut spv_len
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert!(spv_ptr.is_null());
        assert_eq!(spv_len, 0);

        // GIR JSON null & malformed JSON checks
        let bad_json = CString::new("{not valid json").unwrap();
        assert_eq!(
            c_api::karte_gpu_compile_gir_json_to_ptx(
                bad_json.as_ptr(),
                0,
                8,
                0,
                &mut ptx_ptr,
                &mut ptx_len
            ),
            KarteGpuStatus::ERR_MODULE_LOAD_FAILED
        );
        assert!(read_compiler_last_error().is_some());

        assert_eq!(
            c_api::karte_gpu_compile_gir_json_to_spirv(
                bad_json.as_ptr(),
                0,
                &mut spv_ptr,
                &mut spv_len
            ),
            KarteGpuStatus::ERR_MODULE_LOAD_FAILED
        );
        assert!(read_compiler_last_error().is_some());

        // `.karte` source without any `kernel fn` must return ERR_MODULE_LOAD_FAILED
        let no_kernel = CString::new("fn helper(x: number) -> number { x + 1 }").unwrap();
        assert_eq!(
            c_api::karte_gpu_compile_karte_to_ptx(
                no_kernel.as_ptr(),
                0,
                8,
                0,
                &mut ptx_ptr,
                &mut ptx_len
            ),
            KarteGpuStatus::ERR_MODULE_LOAD_FAILED
        );
        let msg = read_compiler_last_error().expect("error message should be populated");
        assert!(msg.contains("kernel"), "unexpected msg: {msg}");

        // Thread-local error isolation
        let t = thread::spawn(|| {
            assert!(read_compiler_last_error().is_none());
            let mut p = std::ptr::null_mut();
            let mut n = 0;
            let st = c_api::karte_gpu_compile_gir_json_to_ptx(
                std::ptr::null(),
                0,
                8,
                0,
                &mut p,
                &mut n,
            );
            assert_eq!(st, KarteGpuStatus::ERR_NULL_POINTER);
            assert!(read_compiler_last_error().unwrap().contains("json_utf8"));
            c_api::karte_gpu_compiler_clear_error();
            assert!(read_compiler_last_error().is_none());
        });
        t.join().unwrap();

        // Main thread error untouched
        assert_eq!(read_compiler_last_error().as_deref(), Some(msg.as_str()));
        c_api::karte_gpu_compiler_clear_error();
        assert!(read_compiler_last_error().is_none());
    }
}

#[test]
fn test_compiler_header_symbol_parity_and_no_python() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let header_src = std::fs::read_to_string(manifest_dir.join("include/karte_gpu_compiler.h"))
        .expect("include/karte_gpu_compiler.h must exist");
    let rust_src = std::fs::read_to_string(manifest_dir.join("src/c_api.rs"))
        .expect("src/c_api.rs must exist");
    let cargo_toml =
        std::fs::read_to_string(manifest_dir.join("Cargo.toml")).expect("Cargo.toml must exist");

    assert!(header_src.contains("#ifndef KARTE_GPU_COMPILER_H"));
    assert!(header_src.contains("#ifdef __cplusplus"));
    assert!(header_src.contains("extern \"C\" {"));
    assert!(!cargo_toml.to_ascii_lowercase().contains("pyo3"));
    assert!(!cargo_toml.to_ascii_lowercase().contains("python"));

    let mut rust_symbols = BTreeSet::new();
    for line in rust_src.lines() {
        if let Some(idx) = line.find("extern \"C\" fn karte_gpu_") {
            let after = &line[idx + "extern \"C\" fn ".len()..];
            if let Some(end) = after.find('(') {
                rust_symbols.insert(after[..end].trim().to_string());
            }
        }
    }

    let mut header_symbols = BTreeSet::new();
    for line in header_src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('*') || trimmed.starts_with("/*") || trimmed.starts_with("//") {
            continue;
        }
        if let Some(paren) = trimmed.find('(') {
            let before_paren = trimmed[..paren].trim_end();
            if let Some(tok) = before_paren.split_whitespace().last() {
                let candidate = tok.trim_start_matches('*');
                if candidate.starts_with("karte_gpu_")
                    && candidate
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                {
                    header_symbols.insert(candidate.to_string());
                }
            }
        }
    }

    assert_eq!(
        header_symbols, rust_symbols,
        "karte_gpu_compiler.h and karte-gpu/src/c_api.rs symbol sets must match identically"
    );

    let required = [
        "karte_gpu_compile_karte_to_ptx",
        "karte_gpu_compile_karte_to_spirv",
        "karte_gpu_compile_gir_json_to_ptx",
        "karte_gpu_compile_gir_json_to_spirv",
        "karte_gpu_free_ptx",
        "karte_gpu_free_spirv",
        "karte_gpu_compiler_last_error",
    ];
    for req in required {
        assert!(rust_symbols.contains(req), "missing required symbol {req}");
    }
}
