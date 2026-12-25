//! Stable C99 ABI (`karte_gpu_*`) for `karte-gpu-runtime`.
//!
//! Designed for zero-overhead integration with pure-Rust + CUDA/OpenCL engines and C/C++ hosts
//! with ZERO Python dependency.
//!
//! Safety guarantees across the FFI boundary:
//! - Every `extern "C"` function wraps execution in `std::panic::catch_unwind` so Rust panics
//!   never unwind across FFI.
//! - Every pointer parameter is validated before dereferencing.
//! - Input enum values use `#[repr(transparent)]` newtypes over `i32` so invalid integers from C
//!   never trigger Rust enum-discriminant UB.
//! - Thread-local `karte_gpu_last_error()` captures human-readable diagnostics for every failure.
//! - `karte_gpu_launch_on_stream` forwards caller-provided `CUstream` / `cl_command_queue` and
//!   `void** kernel_params` with ZERO copies and ZERO forced device synchronization.

use std::cell::RefCell;
use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::Arc;

use crate::cuda_runtime::{CudaFunction, CudaModule, CudaRuntime};
use crate::error::GpuError;
use crate::opencl::runtime::{OpenClKernel, OpenClProgram, OpenClRuntime};
use crate::runtime::LaunchConfig;

// ---- C ABI Status Codes ----

/// C-compatible status code matching `karte_gpu_status_t` in `include/karte_gpu.h`.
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

// ---- C ABI Backend Selector ----

/// C-compatible backend selector matching `karte_gpu_backend_t` in `include/karte_gpu.h`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KarteGpuBackend(pub i32);

impl KarteGpuBackend {
    pub const AUTO: Self = Self(0);
    pub const CUDA: Self = Self(1);
    pub const OPENCL: Self = Self(2);
}

// ---- Opaque Handle Types ----

enum RuntimeInner {
    Cuda(Arc<CudaRuntime>),
    OpenCl(Arc<OpenClRuntime>),
}

/// Opaque GPU runtime handle (`karte_gpu_runtime_t`).
pub struct KarteGpuRuntime {
    inner: RuntimeInner,
}

enum ModuleInner {
    Cuda {
        runtime: Arc<CudaRuntime>,
        module: Arc<CudaModule>,
    },
    OpenCl {
        runtime: Arc<OpenClRuntime>,
        program: Arc<OpenClProgram>,
    },
}

/// Opaque loaded GPU module handle (`karte_gpu_module_t`).
pub struct KarteGpuModule {
    inner: ModuleInner,
}

enum KernelInner {
    Cuda {
        runtime: Arc<CudaRuntime>,
        kernel: CudaFunction,
    },
    OpenCl {
        runtime: Arc<OpenClRuntime>,
        kernel: OpenClKernel,
    },
}

/// Opaque resolved GPU kernel handle (`karte_gpu_kernel_t`).
pub struct KarteGpuKernel {
    inner: KernelInner,
}

// ---- Thread-Local Last Error ----

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_last_error(msg: impl AsRef<str>) {
    let clean = msg.as_ref().replace('\0', " ");
    let cstr = CString::new(clean).unwrap_or_else(|_| CString::new("GPU runtime error").unwrap());
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = Some(cstr);
    });
}

fn clear_last_error() {
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

fn map_error(err: GpuError) -> KarteGpuStatus {
    let status = match &err {
        GpuError::NoBackend => KarteGpuStatus::ERR_NO_BACKEND,
        GpuError::DriverNotFound(_) | GpuError::SymbolNotFound(_) => {
            KarteGpuStatus::ERR_DRIVER_NOT_FOUND
        }
        GpuError::InvalidArgument(_) => KarteGpuStatus::ERR_INVALID_ARGUMENT,
        GpuError::NullPointer(_) => KarteGpuStatus::ERR_NULL_POINTER,
        GpuError::NotInitialized => KarteGpuStatus::ERR_NOT_INITIALIZED,
        GpuError::AllocFailed(_) => KarteGpuStatus::ERR_ALLOC_FAILED,
        GpuError::MemoryCopyFailed(_) => KarteGpuStatus::ERR_MEMCPY_FAILED,
        GpuError::ModuleLoadFailed(_) => KarteGpuStatus::ERR_MODULE_LOAD_FAILED,
        GpuError::KernelNotFound(_) => KarteGpuStatus::ERR_KERNEL_NOT_FOUND,
        GpuError::LaunchFailed(_) => KarteGpuStatus::ERR_LAUNCH_FAILED,
        GpuError::SyncFailed(_) => KarteGpuStatus::ERR_SYNC_FAILED,
        GpuError::Unsupported(_) => KarteGpuStatus::ERR_UNSUPPORTED,
        GpuError::CudaError { .. } | GpuError::OpenClError { .. } | GpuError::Internal(_) => {
            KarteGpuStatus::ERR_INTERNAL
        }
    };
    set_last_error(err.to_string());
    status
}

fn ffi_guard<F>(f: F) -> KarteGpuStatus
where
    F: FnOnce() -> Result<(), GpuError>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => {
            clear_last_error();
            KarteGpuStatus::OK
        }
        Ok(Err(err)) => map_error(err),
        Err(_) => {
            set_last_error("unexpected Rust panic inside karte-gpu-runtime FFI");
            KarteGpuStatus::ERR_INTERNAL
        }
    }
}

// ---- Error Inspection ----

/// Return a pointer to the calling thread's last error message (NUL-terminated UTF-8),
/// or `NULL` if no error has occurred since the last successful call or `karte_gpu_clear_error()`.
///
/// The returned pointer remains valid until the next `karte_gpu_*` call on the same thread.
#[no_mangle]
pub extern "C" fn karte_gpu_last_error() -> *const c_char {
    LAST_ERROR.with(|cell| match cell.borrow().as_ref() {
        Some(cstr) => cstr.as_ptr(),
        None => std::ptr::null(),
    })
}

/// Clear the calling thread's stored error message.
#[no_mangle]
pub extern "C" fn karte_gpu_clear_error() {
    clear_last_error();
}

/// Return a static NUL-terminated ASCII name for a `karte_gpu_status_t` code.
#[no_mangle]
pub extern "C" fn karte_gpu_status_string(status: KarteGpuStatus) -> *const c_char {
    let s: &'static [u8] = match status {
        KarteGpuStatus::OK => b"KARTE_GPU_OK\0",
        KarteGpuStatus::ERR_INVALID_ARGUMENT => b"KARTE_GPU_ERR_INVALID_ARGUMENT\0",
        KarteGpuStatus::ERR_NULL_POINTER => b"KARTE_GPU_ERR_NULL_POINTER\0",
        KarteGpuStatus::ERR_NO_BACKEND => b"KARTE_GPU_ERR_NO_BACKEND\0",
        KarteGpuStatus::ERR_DRIVER_NOT_FOUND => b"KARTE_GPU_ERR_DRIVER_NOT_FOUND\0",
        KarteGpuStatus::ERR_NOT_INITIALIZED => b"KARTE_GPU_ERR_NOT_INITIALIZED\0",
        KarteGpuStatus::ERR_ALLOC_FAILED => b"KARTE_GPU_ERR_ALLOC_FAILED\0",
        KarteGpuStatus::ERR_MEMCPY_FAILED => b"KARTE_GPU_ERR_MEMCPY_FAILED\0",
        KarteGpuStatus::ERR_MODULE_LOAD_FAILED => b"KARTE_GPU_ERR_MODULE_LOAD_FAILED\0",
        KarteGpuStatus::ERR_KERNEL_NOT_FOUND => b"KARTE_GPU_ERR_KERNEL_NOT_FOUND\0",
        KarteGpuStatus::ERR_LAUNCH_FAILED => b"KARTE_GPU_ERR_LAUNCH_FAILED\0",
        KarteGpuStatus::ERR_SYNC_FAILED => b"KARTE_GPU_ERR_SYNC_FAILED\0",
        KarteGpuStatus::ERR_UNSUPPORTED => b"KARTE_GPU_ERR_UNSUPPORTED\0",
        KarteGpuStatus::ERR_INTERNAL => b"KARTE_GPU_ERR_INTERNAL\0",
        _ => b"KARTE_GPU_ERR_UNKNOWN\0",
    };
    s.as_ptr() as *const c_char
}

// ---- Backend Detection ----

/// Return the number of available GPU backends detected on this system (0, 1, or 2).
#[no_mangle]
pub extern "C" fn karte_gpu_backend_count() -> u32 {
    catch_unwind(|| crate::runtime::detect_available_backends().len() as u32).unwrap_or(0)
}

/// Return `true` if NVIDIA CUDA driver + at least one CUDA GPU are available.
#[no_mangle]
pub extern "C" fn karte_gpu_has_cuda() -> bool {
    catch_unwind(crate::ffi::is_cuda_available).unwrap_or(false)
}

/// Return `true` if an OpenCL driver + at least one OpenCL device are available.
#[no_mangle]
pub extern "C" fn karte_gpu_has_opencl() -> bool {
    catch_unwind(crate::opencl::ffi::is_opencl_available).unwrap_or(false)
}

// ---- Runtime Lifecycle ----

/// Create and initialize a GPU runtime handle.
///
/// - `backend`: `KARTE_GPU_BACKEND_AUTO` (prefers CUDA then OpenCL), `CUDA`, or `OPENCL`.
/// - `device_index`: zero-based device index (>= 0).
/// - `out_runtime`: receives the newly allocated handle on `KARTE_GPU_OK`.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_runtime_create(
    backend: KarteGpuBackend,
    device_index: i32,
    out_runtime: *mut *mut KarteGpuRuntime,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if out_runtime.is_null() {
            return Err(GpuError::NullPointer("out_runtime"));
        }
        *out_runtime = std::ptr::null_mut();

        if device_index < 0 {
            return Err(GpuError::InvalidArgument(format!(
                "device_index must be >= 0, got {device_index}"
            )));
        }

        let inner = match backend {
            KarteGpuBackend::CUDA => {
                let rt = Arc::new(CudaRuntime::with_device(device_index));
                rt.init_cuda()?;
                RuntimeInner::Cuda(rt)
            }
            KarteGpuBackend::OPENCL => {
                let rt = Arc::new(OpenClRuntime::with_device_index(device_index as usize));
                rt.init_opencl()?;
                RuntimeInner::OpenCl(rt)
            }
            KarteGpuBackend::AUTO => {
                let cuda_rt = Arc::new(CudaRuntime::with_device(device_index));
                if cuda_rt.init_cuda().is_ok() {
                    RuntimeInner::Cuda(cuda_rt)
                } else {
                    let ocl_rt = Arc::new(OpenClRuntime::with_device_index(device_index as usize));
                    if ocl_rt.init_opencl().is_ok() {
                        RuntimeInner::OpenCl(ocl_rt)
                    } else {
                        return Err(GpuError::NoBackend);
                    }
                }
            }
            other => {
                return Err(GpuError::InvalidArgument(format!(
                    "unknown backend enum value: {}",
                    other.0
                )));
            }
        };

        *out_runtime = Box::into_raw(Box::new(KarteGpuRuntime { inner }));
        Ok(())
    })
}

/// Destroy a runtime handle created by `karte_gpu_runtime_create`. Null-safe no-op.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_runtime_destroy(runtime: *mut KarteGpuRuntime) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !runtime.is_null() {
            drop(Box::from_raw(runtime));
        }
    }));
}

/// Return the active backend kind of `runtime` (or `KARTE_GPU_BACKEND_AUTO` if `runtime` is NULL).
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_runtime_backend(
    runtime: *const KarteGpuRuntime,
) -> KarteGpuBackend {
    catch_unwind(AssertUnwindSafe(|| {
        if runtime.is_null() {
            return KarteGpuBackend::AUTO;
        }
        match &(*runtime).inner {
            RuntimeInner::Cuda(_) => KarteGpuBackend::CUDA,
            RuntimeInner::OpenCl(_) => KarteGpuBackend::OPENCL,
        }
    }))
    .unwrap_or(KarteGpuBackend::AUTO)
}

/// Configure (or clear, when `path` is NULL or empty) the optional disk module cache directory.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_runtime_set_cache_dir(
    runtime: *mut KarteGpuRuntime,
    path: *const c_char,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        let dir = if path.is_null() {
            None
        } else {
            let s = CStr::from_ptr(path)
                .to_str()
                .map_err(|_| GpuError::InvalidArgument("cache path is not valid UTF-8".into()))?;
            if s.is_empty() {
                None
            } else {
                Some(PathBuf::from(s))
            }
        };
        match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => rt.set_cache_dir(dir),
            RuntimeInner::OpenCl(rt) => rt.set_cache_dir(dir),
        }
        Ok(())
    })
}

// ---- Device Memory ----

/// Allocate `nbytes` of device memory.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_alloc(
    runtime: *mut KarteGpuRuntime,
    nbytes: usize,
    out_device_ptr: *mut u64,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if out_device_ptr.is_null() {
            return Err(GpuError::NullPointer("out_device_ptr"));
        }
        *out_device_ptr = 0;
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        let ptr = match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => rt.alloc_raw(nbytes)?,
            RuntimeInner::OpenCl(rt) => rt.alloc_raw(nbytes)?,
        };
        *out_device_ptr = ptr;
        Ok(())
    })
}

/// Free a device allocation previously returned by `karte_gpu_alloc`.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_free(
    runtime: *mut KarteGpuRuntime,
    device_ptr: u64,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => rt.free_raw(device_ptr),
            RuntimeInner::OpenCl(rt) => rt.free_raw(device_ptr),
        }
    })
}

/// Synchronous Host -> Device copy (`nbytes` bytes).
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_memcpy_h2d(
    runtime: *mut KarteGpuRuntime,
    dst_device_ptr: u64,
    src_host: *const c_void,
    nbytes: usize,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        if nbytes == 0 {
            return Ok(());
        }
        if dst_device_ptr == 0 {
            return Err(GpuError::NullPointer("dst_device_ptr"));
        }
        if src_host.is_null() {
            return Err(GpuError::NullPointer("src_host"));
        }
        match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => rt.memcpy_h2d(dst_device_ptr, src_host as *const u8, nbytes),
            RuntimeInner::OpenCl(rt) => rt.memcpy_h2d_on_queue(
                dst_device_ptr,
                src_host as *const u8,
                nbytes,
                std::ptr::null_mut(),
                true,
            ),
        }
    })
}

/// Synchronous Device -> Host copy (`nbytes` bytes).
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_memcpy_d2h(
    runtime: *mut KarteGpuRuntime,
    dst_host: *mut c_void,
    src_device_ptr: u64,
    nbytes: usize,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        if nbytes == 0 {
            return Ok(());
        }
        if dst_host.is_null() {
            return Err(GpuError::NullPointer("dst_host"));
        }
        if src_device_ptr == 0 {
            return Err(GpuError::NullPointer("src_device_ptr"));
        }
        match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => rt.memcpy_d2h(dst_host as *mut u8, src_device_ptr, nbytes),
            RuntimeInner::OpenCl(rt) => rt.memcpy_d2h_on_queue(
                dst_host as *mut u8,
                src_device_ptr,
                nbytes,
                std::ptr::null_mut(),
                true,
            ),
        }
    })
}

/// Asynchronous Host -> Device copy on a caller-provided stream (`CUstream` / `cl_command_queue`).
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_memcpy_h2d_async(
    runtime: *mut KarteGpuRuntime,
    dst_device_ptr: u64,
    src_host: *const c_void,
    nbytes: usize,
    external_stream: *mut c_void,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        if nbytes == 0 {
            return Ok(());
        }
        if dst_device_ptr == 0 {
            return Err(GpuError::NullPointer("dst_device_ptr"));
        }
        if src_host.is_null() {
            return Err(GpuError::NullPointer("src_host"));
        }
        match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => {
                rt.memcpy_h2d_async(dst_device_ptr, src_host as *const u8, nbytes, external_stream)
            }
            RuntimeInner::OpenCl(rt) => rt.memcpy_h2d_on_queue(
                dst_device_ptr,
                src_host as *const u8,
                nbytes,
                external_stream,
                false,
            ),
        }
    })
}

/// Asynchronous Device -> Host copy on a caller-provided stream (`CUstream` / `cl_command_queue`).
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_memcpy_d2h_async(
    runtime: *mut KarteGpuRuntime,
    dst_host: *mut c_void,
    src_device_ptr: u64,
    nbytes: usize,
    external_stream: *mut c_void,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        if nbytes == 0 {
            return Ok(());
        }
        if dst_host.is_null() {
            return Err(GpuError::NullPointer("dst_host"));
        }
        if src_device_ptr == 0 {
            return Err(GpuError::NullPointer("src_device_ptr"));
        }
        match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => {
                rt.memcpy_d2h_async(dst_host as *mut u8, src_device_ptr, nbytes, external_stream)
            }
            RuntimeInner::OpenCl(rt) => rt.memcpy_d2h_on_queue(
                dst_host as *mut u8,
                src_device_ptr,
                nbytes,
                external_stream,
                false,
            ),
        }
    })
}

// ---- Module & Kernel Loading ----

/// Load a PTX module on a CUDA runtime.
///
/// - If `ptx_len == 0`, `ptx_data` is treated as a NUL-terminated C string.
/// - If `ptx_len > 0`, `ptx_len` bytes are read from `ptx_data`.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_module_load_ptx(
    runtime: *mut KarteGpuRuntime,
    ptx_data: *const c_char,
    ptx_len: usize,
    out_module: *mut *mut KarteGpuModule,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if out_module.is_null() {
            return Err(GpuError::NullPointer("out_module"));
        }
        *out_module = std::ptr::null_mut();
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        if ptx_data.is_null() {
            return Err(GpuError::NullPointer("ptx_data"));
        }

        let bytes: &[u8] = if ptx_len == 0 {
            CStr::from_ptr(ptx_data).to_bytes()
        } else {
            std::slice::from_raw_parts(ptx_data as *const u8, ptx_len)
        };
        if bytes.is_empty() {
            return Err(GpuError::InvalidArgument("PTX payload is empty".into()));
        }

        match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => {
                let module = rt.load_ptx(bytes)?;
                *out_module = Box::into_raw(Box::new(KarteGpuModule {
                    inner: ModuleInner::Cuda {
                        runtime: Arc::clone(rt),
                        module,
                    },
                }));
                Ok(())
            }
            RuntimeInner::OpenCl(_) => Err(GpuError::Unsupported(
                "PTX modules are only supported on the CUDA backend".into(),
            )),
        }
    })
}

/// Load a SPIR-V binary module (`words`, `word_count`) on an OpenCL 2.1+ runtime.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_module_load_spirv(
    runtime: *mut KarteGpuRuntime,
    words: *const u32,
    word_count: usize,
    out_module: *mut *mut KarteGpuModule,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if out_module.is_null() {
            return Err(GpuError::NullPointer("out_module"));
        }
        *out_module = std::ptr::null_mut();
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        if words.is_null() {
            return Err(GpuError::NullPointer("words"));
        }
        if word_count == 0 {
            return Err(GpuError::InvalidArgument(
                "SPIR-V word_count must be > 0".into(),
            ));
        }

        let slice = std::slice::from_raw_parts(words, word_count);
        match &(*runtime).inner {
            RuntimeInner::OpenCl(rt) => {
                let program = rt.load_spirv(slice)?;
                *out_module = Box::into_raw(Box::new(KarteGpuModule {
                    inner: ModuleInner::OpenCl {
                        runtime: Arc::clone(rt),
                        program,
                    },
                }));
                Ok(())
            }
            RuntimeInner::Cuda(_) => Err(GpuError::Unsupported(
                "SPIR-V modules are only supported on the OpenCL backend".into(),
            )),
        }
    })
}

/// Unload/release a module handle created by `karte_gpu_module_load_*`. Null-safe no-op.
///
/// Any `karte_gpu_kernel_t` handles obtained from this module remain valid until destroyed.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_module_unload(module: *mut KarteGpuModule) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !module.is_null() {
            drop(Box::from_raw(module));
        }
    }));
}

/// Resolve a named kernel entry point from a loaded module.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_module_get_kernel(
    module: *mut KarteGpuModule,
    kernel_name: *const c_char,
    out_kernel: *mut *mut KarteGpuKernel,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if out_kernel.is_null() {
            return Err(GpuError::NullPointer("out_kernel"));
        }
        *out_kernel = std::ptr::null_mut();
        if module.is_null() {
            return Err(GpuError::NullPointer("module"));
        }
        if kernel_name.is_null() {
            return Err(GpuError::NullPointer("kernel_name"));
        }

        let name = CStr::from_ptr(kernel_name)
            .to_str()
            .map_err(|_| GpuError::InvalidArgument("kernel_name is not valid UTF-8".into()))?;
        if name.is_empty() {
            return Err(GpuError::InvalidArgument(
                "kernel_name must not be empty".into(),
            ));
        }

        let inner = match &(*module).inner {
            ModuleInner::Cuda { runtime, module } => {
                let func = module.get_function(name)?;
                KernelInner::Cuda {
                    runtime: Arc::clone(runtime),
                    kernel: func,
                }
            }
            ModuleInner::OpenCl { runtime, program } => {
                let kernel = program.create_kernel(name)?;
                KernelInner::OpenCl {
                    runtime: Arc::clone(runtime),
                    kernel,
                }
            }
        };

        *out_kernel = Box::into_raw(Box::new(KarteGpuKernel { inner }));
        Ok(())
    })
}

/// Destroy a kernel handle created by `karte_gpu_module_get_kernel`. Null-safe no-op.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_kernel_destroy(kernel: *mut KarteGpuKernel) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !kernel.is_null() {
            drop(Box::from_raw(kernel));
        }
    }));
}

// ---- Zero-Copy External-Stream Async Kernel Launch ----

/// Launch a kernel asynchronously on a caller-provided stream (`CUstream` or `cl_command_queue`).
///
/// - `external_stream_ptr`: raw `CUstream` (CUDA) or `cl_command_queue` (OpenCL), or `NULL`
///   for the default stream/queue.
/// - `kernel_params`: CUDA-style `void**` array of `num_params` pointers to each kernel argument.
/// - **NEVER calls `cuCtxSynchronize()` or `clFinish()`** — safe for CUDA graphs and async engines.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_launch_on_stream(
    kernel: *mut KarteGpuKernel,
    grid_x: u32,
    grid_y: u32,
    grid_z: u32,
    block_x: u32,
    block_y: u32,
    block_z: u32,
    shared_mem_bytes: u32,
    external_stream_ptr: *mut c_void,
    kernel_params: *mut *mut c_void,
    num_params: usize,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if kernel.is_null() {
            return Err(GpuError::NullPointer("kernel"));
        }
        if num_params > 0 && kernel_params.is_null() {
            return Err(GpuError::NullPointer("kernel_params"));
        }

        let config = LaunchConfig::new_3d(
            (grid_x as usize, grid_y as usize, grid_z as usize),
            (block_x as usize, block_y as usize, block_z as usize),
        )
        .with_shared_mem(shared_mem_bytes as usize);
        config.validate()?;

        match &(*kernel).inner {
            KernelInner::Cuda { runtime, kernel } => {
                let params = if num_params == 0 {
                    std::ptr::null_mut()
                } else {
                    kernel_params
                };
                runtime.launch_on_stream_raw(kernel.raw(), config, external_stream_ptr, params)
            }
            KernelInner::OpenCl { runtime, kernel } => runtime.launch_on_queue_raw(
                kernel.raw(),
                config,
                external_stream_ptr,
                kernel_params,
                num_params,
            ),
        }
    })
}

// ---- Synchronization ----

/// Synchronize a caller-provided stream (`cuStreamSynchronize` / `clFinish`).
/// Passing `NULL` synchronizes the default stream/queue.
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_stream_sync(
    runtime: *mut KarteGpuRuntime,
    stream: *mut c_void,
) -> KarteGpuStatus {
    ffi_guard(|| {
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => rt.stream_synchronize(stream),
            RuntimeInner::OpenCl(rt) => rt.stream_synchronize(stream),
        }
    })
}

/// Synchronize the active device context (`cuCtxSynchronize` / `clFinish`).
#[no_mangle]
pub unsafe extern "C" fn karte_gpu_device_sync(runtime: *mut KarteGpuRuntime) -> KarteGpuStatus {
    ffi_guard(|| {
        if runtime.is_null() {
            return Err(GpuError::NullPointer("runtime"));
        }
        match &(*runtime).inner {
            RuntimeInner::Cuda(rt) => rt.context_synchronize(),
            RuntimeInner::OpenCl(rt) => rt.stream_synchronize(std::ptr::null_mut()),
        }
    })
}
