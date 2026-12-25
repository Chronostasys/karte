//! Real dynamic CUDA Driver API FFI bindings (zero compile-time CUDA SDK / `nvcc` dependency).
//!
//! Loads `libcuda.so.1` / `libcuda.so` (Linux), `nvcuda.dll` (Windows), or `libcuda.dylib` (macOS)
//! via `DynLib` and resolves all required Driver API entry points at runtime.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::sync::{Arc, OnceLock};

use crate::dynlib::DynLib;
use crate::error::GpuError;

// ---- CUDA Driver API primitive types ----

pub type CuResult = c_int;
pub type CuDevice = c_int;
pub type CuContext = *mut c_void;
pub type CuModule = *mut c_void;
pub type CuFunction = *mut c_void;
pub type CuStream = *mut c_void;
pub type CuDeviceptr = u64;
pub type CuJitOption = c_int;

// ---- CUDA Driver API status codes ----

pub const CUDA_SUCCESS: CuResult = 0;
pub const CUDA_ERROR_INVALID_VALUE: CuResult = 1;
pub const CUDA_ERROR_OUT_OF_MEMORY: CuResult = 2;
pub const CUDA_ERROR_NOT_INITIALIZED: CuResult = 3;
pub const CUDA_ERROR_DEINITIALIZED: CuResult = 4;
pub const CUDA_ERROR_NO_DEVICE: CuResult = 100;
pub const CUDA_ERROR_INVALID_DEVICE: CuResult = 101;
pub const CUDA_ERROR_INVALID_IMAGE: CuResult = 200;
pub const CUDA_ERROR_INVALID_CONTEXT: CuResult = 201;
pub const CUDA_ERROR_INVALID_PTX: CuResult = 218;
pub const CUDA_ERROR_NO_BINARY_FOR_GPU: CuResult = 209;
pub const CUDA_ERROR_NOT_FOUND: CuResult = 500;
pub const CUDA_ERROR_NOT_READY: CuResult = 600;
pub const CUDA_ERROR_LAUNCH_FAILED: CuResult = 719;
pub const CUDA_ERROR_UNKNOWN: CuResult = 999;

// ---- CUDA Device Attributes (CUdevice_attribute) ----

pub const CU_DEVICE_ATTRIBUTE_MAX_THREADS_PER_BLOCK: c_int = 1;
pub const CU_DEVICE_ATTRIBUTE_MAX_BLOCK_DIM_X: c_int = 2;
pub const CU_DEVICE_ATTRIBUTE_MAX_BLOCK_DIM_Y: c_int = 3;
pub const CU_DEVICE_ATTRIBUTE_MAX_BLOCK_DIM_Z: c_int = 4;
pub const CU_DEVICE_ATTRIBUTE_MAX_GRID_DIM_X: c_int = 5;
pub const CU_DEVICE_ATTRIBUTE_MAX_GRID_DIM_Y: c_int = 6;
pub const CU_DEVICE_ATTRIBUTE_MAX_GRID_DIM_Z: c_int = 7;
pub const CU_DEVICE_ATTRIBUTE_MAX_SHARED_MEMORY_PER_BLOCK: c_int = 8;
pub const CU_DEVICE_ATTRIBUTE_WARP_SIZE: c_int = 10;
pub const CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT: c_int = 16;
pub const CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR: c_int = 75;
pub const CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR: c_int = 76;
pub const CU_DEVICE_ATTRIBUTE_MAX_SHARED_MEMORY_PER_BLOCK_OPTIN: c_int = 97;

// ---- CUDA JIT Options (CUjit_option) ----

pub const CU_JIT_INFO_LOG_BUFFER: CuJitOption = 3;
pub const CU_JIT_INFO_LOG_BUFFER_SIZE_BYTES: CuJitOption = 4;
pub const CU_JIT_ERROR_LOG_BUFFER: CuJitOption = 5;
pub const CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES: CuJitOption = 6;
pub const CU_JIT_LOG_VERBOSE: CuJitOption = 12;

// ---- Driver function pointer types ----

pub type FnCuInit = unsafe extern "system" fn(flags: c_uint) -> CuResult;
pub type FnCuDeviceGetCount = unsafe extern "system" fn(count: *mut c_int) -> CuResult;
pub type FnCuDeviceGet = unsafe extern "system" fn(device: *mut CuDevice, ordinal: c_int) -> CuResult;
pub type FnCuDeviceGetName =
    unsafe extern "system" fn(name: *mut c_char, len: c_int, dev: CuDevice) -> CuResult;
pub type FnCuDeviceGetAttribute =
    unsafe extern "system" fn(pi: *mut c_int, attrib: c_int, dev: CuDevice) -> CuResult;
pub type FnCuCtxGetCurrent = unsafe extern "system" fn(pctx: *mut CuContext) -> CuResult;
pub type FnCuCtxSetCurrent = unsafe extern "system" fn(ctx: CuContext) -> CuResult;
pub type FnCuDevicePrimaryCtxRetain =
    unsafe extern "system" fn(pctx: *mut CuContext, dev: CuDevice) -> CuResult;
pub type FnCuDevicePrimaryCtxRelease = unsafe extern "system" fn(dev: CuDevice) -> CuResult;
pub type FnCuMemAllocV2 =
    unsafe extern "system" fn(dptr: *mut CuDeviceptr, bytesize: usize) -> CuResult;
pub type FnCuMemFreeV2 = unsafe extern "system" fn(dptr: CuDeviceptr) -> CuResult;
pub type FnCuMemcpyHtoDV2 =
    unsafe extern "system" fn(dst: CuDeviceptr, src: *const c_void, byte_count: usize) -> CuResult;
pub type FnCuMemcpyDtoHV2 =
    unsafe extern "system" fn(dst: *mut c_void, src: CuDeviceptr, byte_count: usize) -> CuResult;
pub type FnCuMemcpyHtoDAsyncV2 = unsafe extern "system" fn(
    dst: CuDeviceptr,
    src: *const c_void,
    byte_count: usize,
    stream: CuStream,
) -> CuResult;
pub type FnCuMemcpyDtoHAsyncV2 = unsafe extern "system" fn(
    dst: *mut c_void,
    src: CuDeviceptr,
    byte_count: usize,
    stream: CuStream,
) -> CuResult;
pub type FnCuModuleLoadDataEx = unsafe extern "system" fn(
    module: *mut CuModule,
    image: *const c_void,
    num_options: c_uint,
    options: *mut CuJitOption,
    option_values: *mut *mut c_void,
) -> CuResult;
pub type FnCuModuleUnload = unsafe extern "system" fn(hmod: CuModule) -> CuResult;
pub type FnCuModuleGetFunction = unsafe extern "system" fn(
    hfunc: *mut CuFunction,
    hmod: CuModule,
    name: *const c_char,
) -> CuResult;
pub type FnCuLaunchKernel = unsafe extern "system" fn(
    f: CuFunction,
    grid_dim_x: c_uint,
    grid_dim_y: c_uint,
    grid_dim_z: c_uint,
    block_dim_x: c_uint,
    block_dim_y: c_uint,
    block_dim_z: c_uint,
    shared_mem_bytes: c_uint,
    h_stream: CuStream,
    kernel_params: *mut *mut c_void,
    extra: *mut *mut c_void,
) -> CuResult;
pub type FnCuStreamSynchronize = unsafe extern "system" fn(h_stream: CuStream) -> CuResult;
pub type FnCuCtxSynchronize = unsafe extern "system" fn() -> CuResult;
pub type FnCuGetErrorString =
    unsafe extern "system" fn(error: CuResult, p_str: *mut *const c_char) -> CuResult;

/// Candidate shared library names for the NVIDIA CUDA Driver API on the current OS.
pub fn cuda_library_candidates() -> &'static [&'static str] {
    #[cfg(target_os = "linux")]
    {
        &[
            "libcuda.so.1",
            "libcuda.so",
            "/usr/lib/x86_64-linux-gnu/libcuda.so.1",
            "/usr/lib/aarch64-linux-gnu/libcuda.so.1",
            "/usr/lib64/libcuda.so.1",
        ]
    }
    #[cfg(target_os = "windows")]
    {
        &["nvcuda.dll"]
    }
    #[cfg(target_os = "macos")]
    {
        &["libcuda.dylib", "/usr/local/cuda/lib/libcuda.dylib"]
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        &["libcuda.so.1", "libcuda.so"]
    }
}

/// Dynamically resolved CUDA Driver API dispatch table.
///
/// Keeps the underlying `DynLib` alive as long as any `Arc<CudaDriver>` exists.
pub struct CudaDriver {
    _lib: DynLib,
    pub cu_init: FnCuInit,
    pub cu_device_get_count: FnCuDeviceGetCount,
    pub cu_device_get: FnCuDeviceGet,
    pub cu_device_get_name: FnCuDeviceGetName,
    pub cu_device_get_attribute: FnCuDeviceGetAttribute,
    pub cu_ctx_get_current: FnCuCtxGetCurrent,
    pub cu_ctx_set_current: FnCuCtxSetCurrent,
    pub cu_device_primary_ctx_retain: FnCuDevicePrimaryCtxRetain,
    pub cu_device_primary_ctx_release: FnCuDevicePrimaryCtxRelease,
    pub cu_mem_alloc_v2: FnCuMemAllocV2,
    pub cu_mem_free_v2: FnCuMemFreeV2,
    pub cu_memcpy_h2d_v2: FnCuMemcpyHtoDV2,
    pub cu_memcpy_d2h_v2: FnCuMemcpyDtoHV2,
    pub cu_memcpy_h2d_async_v2: FnCuMemcpyHtoDAsyncV2,
    pub cu_memcpy_d2h_async_v2: FnCuMemcpyDtoHAsyncV2,
    pub cu_module_load_data_ex: FnCuModuleLoadDataEx,
    pub cu_module_unload: FnCuModuleUnload,
    pub cu_module_get_function: FnCuModuleGetFunction,
    pub cu_launch_kernel: FnCuLaunchKernel,
    pub cu_stream_synchronize: FnCuStreamSynchronize,
    pub cu_ctx_synchronize: FnCuCtxSynchronize,
    pub cu_get_error_string: FnCuGetErrorString,
}

// All function pointers come from a process-global shared library and are thread-safe to invoke.
unsafe impl Send for CudaDriver {}
unsafe impl Sync for CudaDriver {}

impl CudaDriver {
    /// Load the CUDA driver library and resolve all required Driver API symbols.
    pub fn load() -> Result<Self, GpuError> {
        let lib = DynLib::open_first(cuda_library_candidates())?;
        Self::from_lib(lib)
    }

    /// Resolve all required Driver API symbols from an already-opened `DynLib`.
    pub fn from_lib(lib: DynLib) -> Result<Self, GpuError> {
        // SAFETY: Each function pointer type matches the official NVIDIA CUDA Driver API ABI.
        unsafe {
            let cu_init = lib.get_symbol("cuInit")?;
            let cu_device_get_count = lib.get_symbol("cuDeviceGetCount")?;
            let cu_device_get = lib.get_symbol("cuDeviceGet")?;
            let cu_device_get_name = lib.get_symbol("cuDeviceGetName")?;
            let cu_device_get_attribute = lib.get_symbol("cuDeviceGetAttribute")?;
            let cu_ctx_get_current = lib.get_symbol("cuCtxGetCurrent")?;
            let cu_ctx_set_current = lib.get_symbol("cuCtxSetCurrent")?;
            let cu_device_primary_ctx_retain = lib.get_symbol("cuDevicePrimaryCtxRetain")?;
            let cu_device_primary_ctx_release = lib.get_symbol_any(&[
                "cuDevicePrimaryCtxRelease_v2",
                "cuDevicePrimaryCtxRelease",
            ])?;
            let cu_mem_alloc_v2 = lib.get_symbol("cuMemAlloc_v2")?;
            let cu_mem_free_v2 = lib.get_symbol("cuMemFree_v2")?;
            let cu_memcpy_h2d_v2 = lib.get_symbol("cuMemcpyHtoD_v2")?;
            let cu_memcpy_d2h_v2 = lib.get_symbol("cuMemcpyDtoH_v2")?;
            let cu_memcpy_h2d_async_v2 = lib.get_symbol("cuMemcpyHtoDAsync_v2")?;
            let cu_memcpy_d2h_async_v2 = lib.get_symbol("cuMemcpyDtoHAsync_v2")?;
            let cu_module_load_data_ex = lib.get_symbol("cuModuleLoadDataEx")?;
            let cu_module_unload = lib.get_symbol("cuModuleUnload")?;
            let cu_module_get_function = lib.get_symbol("cuModuleGetFunction")?;
            let cu_launch_kernel = lib.get_symbol("cuLaunchKernel")?;
            let cu_stream_synchronize = lib.get_symbol("cuStreamSynchronize")?;
            let cu_ctx_synchronize = lib.get_symbol("cuCtxSynchronize")?;
            let cu_get_error_string = lib.get_symbol("cuGetErrorString")?;

            Ok(Self {
                _lib: lib,
                cu_init,
                cu_device_get_count,
                cu_device_get,
                cu_device_get_name,
                cu_device_get_attribute,
                cu_ctx_get_current,
                cu_ctx_set_current,
                cu_device_primary_ctx_retain,
                cu_device_primary_ctx_release,
                cu_mem_alloc_v2,
                cu_mem_free_v2,
                cu_memcpy_h2d_v2,
                cu_memcpy_d2h_v2,
                cu_memcpy_h2d_async_v2,
                cu_memcpy_d2h_async_v2,
                cu_module_load_data_ex,
                cu_module_unload,
                cu_module_get_function,
                cu_launch_kernel,
                cu_stream_synchronize,
                cu_ctx_synchronize,
                cu_get_error_string,
            })
        }
    }

    /// Return the loaded driver library name/path.
    pub fn library_name(&self) -> &str {
        self._lib.loaded_name()
    }

    /// Convert a CUDA Driver API error code to a human-readable string via `cuGetErrorString`.
    pub fn error_string(&self, code: CuResult) -> String {
        let mut ptr: *const c_char = std::ptr::null();
        // SAFETY: `cuGetErrorString` writes a static string pointer into `ptr`.
        let res = unsafe { (self.cu_get_error_string)(code, &mut ptr) };
        if res == CUDA_SUCCESS && !ptr.is_null() {
            // SAFETY: NVIDIA guarantees the returned C string is NUL-terminated and static.
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        } else {
            cuda_error_name(code).to_string()
        }
    }

    /// Check a `CUresult`, converting non-zero codes into `GpuError::CudaError`.
    pub fn check(&self, code: CuResult, op: &str) -> Result<(), GpuError> {
        if code == CUDA_SUCCESS {
            Ok(())
        } else {
            let detail = self.error_string(code);
            Err(GpuError::CudaError {
                code,
                name: cuda_error_name(code).to_string(),
                message: format!("{op}: {detail}"),
            })
        }
    }
}

/// Process-wide cached CUDA driver singleton (loaded lazily on first demand).
pub fn global_cuda_driver() -> Result<Arc<CudaDriver>, GpuError> {
    static DRIVER: OnceLock<Result<Arc<CudaDriver>, GpuError>> = OnceLock::new();
    DRIVER
        .get_or_init(|| CudaDriver::load().map(Arc::new))
        .clone()
}

/// Static name table for common `CUresult` codes.
pub fn cuda_error_name(code: CuResult) -> &'static str {
    match code {
        CUDA_SUCCESS => "CUDA_SUCCESS",
        CUDA_ERROR_INVALID_VALUE => "CUDA_ERROR_INVALID_VALUE",
        CUDA_ERROR_OUT_OF_MEMORY => "CUDA_ERROR_OUT_OF_MEMORY",
        CUDA_ERROR_NOT_INITIALIZED => "CUDA_ERROR_NOT_INITIALIZED",
        CUDA_ERROR_DEINITIALIZED => "CUDA_ERROR_DEINITIALIZED",
        CUDA_ERROR_NO_DEVICE => "CUDA_ERROR_NO_DEVICE",
        CUDA_ERROR_INVALID_DEVICE => "CUDA_ERROR_INVALID_DEVICE",
        CUDA_ERROR_INVALID_IMAGE => "CUDA_ERROR_INVALID_IMAGE",
        CUDA_ERROR_INVALID_CONTEXT => "CUDA_ERROR_INVALID_CONTEXT",
        CUDA_ERROR_NO_BINARY_FOR_GPU => "CUDA_ERROR_NO_BINARY_FOR_GPU",
        CUDA_ERROR_INVALID_PTX => "CUDA_ERROR_INVALID_PTX",
        CUDA_ERROR_NOT_FOUND => "CUDA_ERROR_NOT_FOUND",
        CUDA_ERROR_NOT_READY => "CUDA_ERROR_NOT_READY",
        CUDA_ERROR_LAUNCH_FAILED => "CUDA_ERROR_LAUNCH_FAILED",
        CUDA_ERROR_UNKNOWN => "CUDA_ERROR_UNKNOWN",
        _ => "CUDA_ERROR_OTHER",
    }
}

/// Backwards-compatible wrapper around `DynLib` for CUDA dynamic library detection.
pub struct CudaLib {
    lib: DynLib,
}

impl CudaLib {
    pub fn raw_handle(&self) -> *mut c_void {
        self.lib.raw_handle()
    }
}

/// Attempt to dynamically open the CUDA driver shared library.
pub fn try_init_cuda() -> Option<CudaLib> {
    DynLib::open_first(cuda_library_candidates())
        .ok()
        .map(|lib| CudaLib { lib })
}

/// Initialize the CUDA Driver API (`cuInit(0)`). Returns `true` if a CUDA driver
/// is present and at least one CUDA device is available.
pub fn gpu_init() -> bool {
    let Ok(driver) = global_cuda_driver() else {
        return false;
    };
    // SAFETY: `cuInit(0)` is safe to call repeatedly in CUDA Driver API.
    let rc = unsafe { (driver.cu_init)(0) };
    if rc != CUDA_SUCCESS {
        return false;
    }
    let mut count: c_int = 0;
    let rc = unsafe { (driver.cu_device_get_count)(&mut count) };
    rc == CUDA_SUCCESS && count > 0
}

/// Check whether a working NVIDIA CUDA driver and device are available.
pub fn is_cuda_available() -> bool {
    gpu_init()
}
