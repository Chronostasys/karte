//! Production CUDA Driver API runtime implementation.
//!
//! Features:
//! - Pure dynamic loading (`libcuda.so.1` / `nvcuda.dll`), zero compile-time CUDA SDK requirement.
//! - Non-hijacking context policy: checks `cuCtxGetCurrent` first and only retains the device's
//!   primary context if no context is current on the calling thread.
//! - External `CUstream` async launches and async H2D/D2H copies with ZERO forced `cuCtxSynchronize()`.
//! - RAII `Drop` for `CudaBuffer` (`cuMemFree_v2`), `CudaModule` (`cuModuleUnload`), and primary context
//!   release (`cuDevicePrimaryCtxRelease`).
//! - Content-addressed `ModuleCache` keyed by SHA-256(PTX) + device identity.

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::cache::{BackendKind, CacheStats, ModuleCache, ModuleCacheKey, ModuleFormat};
use crate::error::GpuError;
use crate::ffi::{
    self, CuContext, CuDevice, CuDeviceptr, CuFunction, CuJitOption, CuModule, CuStream,
    CudaDriver, CUDA_SUCCESS, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR,
    CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR, CU_DEVICE_ATTRIBUTE_MAX_SHARED_MEMORY_PER_BLOCK,
    CU_DEVICE_ATTRIBUTE_MAX_THREADS_PER_BLOCK, CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT,
    CU_DEVICE_ATTRIBUTE_WARP_SIZE, CU_JIT_ERROR_LOG_BUFFER, CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES,
};
use crate::runtime::{GpuRuntime, LaunchConfig, ModuleHandle};

/// Queried NVIDIA CUDA device properties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CudaDeviceInfo {
    pub ordinal: i32,
    pub name: String,
    pub compute_capability: (i32, i32),
    pub multiprocessor_count: i32,
    pub max_threads_per_block: i32,
    pub max_shared_memory_per_block: i32,
    pub warp_size: i32,
}

impl CudaDeviceInfo {
    /// Stable device identifier string used for module caching.
    pub fn cache_device_id(&self) -> String {
        format!(
            "cuda{}_sm{}{}",
            self.ordinal, self.compute_capability.0, self.compute_capability.1
        )
    }
}

/// RAII wrapper around a CUDA device allocation (`CUdeviceptr`).
///
/// Automatically invokes `cuMemFree_v2` on `Drop` unless consumed via `into_raw()`.
pub struct CudaBuffer {
    driver: Arc<CudaDriver>,
    device_ptr: CuDeviceptr,
    nbytes: usize,
}

unsafe impl Send for CudaBuffer {}
unsafe impl Sync for CudaBuffer {}

impl CudaBuffer {
    /// Device virtual address (`CUdeviceptr`).
    pub fn device_ptr(&self) -> CuDeviceptr {
        self.device_ptr
    }

    /// Size of the allocation in bytes.
    pub fn nbytes(&self) -> usize {
        self.nbytes
    }

    /// Copy host bytes into this device buffer synchronously (`cuMemcpyHtoD_v2`).
    pub fn copy_from_host(&self, src: &[u8]) -> Result<(), GpuError> {
        if src.len() > self.nbytes {
            return Err(GpuError::InvalidArgument(format!(
                "source slice ({} bytes) exceeds buffer size ({} bytes)",
                src.len(),
                self.nbytes
            )));
        }
        if src.is_empty() {
            return Ok(());
        }
        let rc = unsafe {
            (self.driver.cu_memcpy_h2d_v2)(
                self.device_ptr,
                src.as_ptr() as *const c_void,
                src.len(),
            )
        };
        self.driver.check(rc, "cuMemcpyHtoD_v2")
    }

    /// Copy device bytes into `dst` synchronously (`cuMemcpyDtoH_v2`).
    pub fn copy_to_host(&self, dst: &mut [u8]) -> Result<(), GpuError> {
        if dst.len() > self.nbytes {
            return Err(GpuError::InvalidArgument(format!(
                "destination slice ({} bytes) exceeds buffer size ({} bytes)",
                dst.len(),
                self.nbytes
            )));
        }
        if dst.is_empty() {
            return Ok(());
        }
        let rc = unsafe {
            (self.driver.cu_memcpy_d2h_v2)(
                dst.as_mut_ptr() as *mut c_void,
                self.device_ptr,
                dst.len(),
            )
        };
        self.driver.check(rc, "cuMemcpyDtoH_v2")
    }

    /// Asynchronous Host -> Device copy on a caller-provided `CUstream` (`cuMemcpyHtoDAsync_v2`).
    ///
    /// # Safety
    /// `src` must remain valid until `stream` completes the transfer; `stream` must be null
    /// (default stream) or a valid `CUstream`.
    pub unsafe fn copy_from_host_async(
        &self,
        src: *const u8,
        nbytes: usize,
        stream: CuStream,
    ) -> Result<(), GpuError> {
        if nbytes == 0 {
            return Ok(());
        }
        if src.is_null() {
            return Err(GpuError::NullPointer("src"));
        }
        if nbytes > self.nbytes {
            return Err(GpuError::InvalidArgument(format!(
                "copy size ({nbytes}) exceeds buffer size ({})",
                self.nbytes
            )));
        }
        let rc =
            (self.driver.cu_memcpy_h2d_async_v2)(self.device_ptr, src as *const c_void, nbytes, stream);
        self.driver.check(rc, "cuMemcpyHtoDAsync_v2")
    }

    /// Asynchronous Device -> Host copy on a caller-provided `CUstream` (`cuMemcpyDtoHAsync_v2`).
    ///
    /// # Safety
    /// `dst` must remain valid until `stream` completes the transfer; `stream` must be null
    /// (default stream) or a valid `CUstream`.
    pub unsafe fn copy_to_host_async(
        &self,
        dst: *mut u8,
        nbytes: usize,
        stream: CuStream,
    ) -> Result<(), GpuError> {
        if nbytes == 0 {
            return Ok(());
        }
        if dst.is_null() {
            return Err(GpuError::NullPointer("dst"));
        }
        if nbytes > self.nbytes {
            return Err(GpuError::InvalidArgument(format!(
                "copy size ({nbytes}) exceeds buffer size ({})",
                self.nbytes
            )));
        }
        let rc =
            (self.driver.cu_memcpy_d2h_async_v2)(dst as *mut c_void, self.device_ptr, nbytes, stream);
        self.driver.check(rc, "cuMemcpyDtoHAsync_v2")
    }

    /// Release ownership of the raw `CUdeviceptr` without calling `cuMemFree_v2`.
    pub fn into_raw(mut self) -> CuDeviceptr {
        let ptr = self.device_ptr;
        self.device_ptr = 0;
        ptr
    }
}

impl Drop for CudaBuffer {
    fn drop(&mut self) {
        if self.device_ptr != 0 {
            // SAFETY: `device_ptr` was allocated by `cuMemAlloc_v2` and is freed exactly once.
            unsafe {
                let _ = (self.driver.cu_mem_free_v2)(self.device_ptr);
            }
            self.device_ptr = 0;
        }
    }
}

/// RAII wrapper around a loaded CUDA module (`CUmodule`).
///
/// Automatically invokes `cuModuleUnload` on `Drop` when the last `Arc<CudaModule>` is released.
pub struct CudaModule {
    driver: Arc<CudaDriver>,
    handle: CuModule,
}

unsafe impl Send for CudaModule {}
unsafe impl Sync for CudaModule {}

impl CudaModule {
    /// Raw `CUmodule` handle.
    pub fn raw(&self) -> CuModule {
        self.handle
    }

    /// Look up a kernel function (`CUfunction`) inside this module by symbol name.
    pub fn get_function(self: &Arc<Self>, name: &str) -> Result<CudaFunction, GpuError> {
        let c_name = CString::new(name)
            .map_err(|_| GpuError::InvalidArgument("kernel name contains NUL byte".to_string()))?;
        let mut func: CuFunction = std::ptr::null_mut();
        // SAFETY: `self.handle` is a live `CUmodule` and `c_name` is NUL-terminated.
        let rc = unsafe { (self.driver.cu_module_get_function)(&mut func, self.handle, c_name.as_ptr()) };
        if rc != CUDA_SUCCESS || func.is_null() {
            return Err(GpuError::KernelNotFound(format!(
                "kernel '{name}' not found: {}",
                self.driver.error_string(rc)
            )));
        }
        Ok(CudaFunction {
            _module: Arc::clone(self),
            handle: func,
            name: name.to_string(),
        })
    }
}

impl Drop for CudaModule {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `handle` was created by `cuModuleLoadDataEx` and is unloaded once on Drop.
            unsafe {
                let _ = (self.driver.cu_module_unload)(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Handle to a CUDA kernel (`CUfunction`) that keeps its parent `CudaModule` alive.
#[derive(Clone)]
pub struct CudaFunction {
    _module: Arc<CudaModule>,
    handle: CuFunction,
    name: String,
}

unsafe impl Send for CudaFunction {}
unsafe impl Sync for CudaFunction {}

impl CudaFunction {
    /// Raw `CUfunction` handle.
    pub fn raw(&self) -> CuFunction {
        self.handle
    }

    /// Entry-point name of the kernel.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Reference to the owning module.
    pub fn module(&self) -> &Arc<CudaModule> {
        &self._module
    }
}

/// Active CUDA context state owned (or borrowed) by `CudaRuntime`.
struct CudaContextState {
    driver: Arc<CudaDriver>,
    device: CuDevice,
    context: CuContext,
    /// True iff we called `cuDevicePrimaryCtxRetain` because no context was current.
    /// When false, we borrowed an external caller's active context and MUST NOT release it.
    owns_primary_ctx: bool,
    device_info: CudaDeviceInfo,
}

unsafe impl Send for CudaContextState {}
unsafe impl Sync for CudaContextState {}

impl Drop for CudaContextState {
    fn drop(&mut self) {
        if self.owns_primary_ctx {
            // SAFETY: Paired with `cuDevicePrimaryCtxRetain` on `self.device`.
            unsafe {
                let _ = (self.driver.cu_device_primary_ctx_release)(self.device);
            }
        }
    }
}

/// Production CUDA GPU Runtime.
///
/// Thread-safe, RAII-managed, supports external `CUstream` async launches without forced syncs,
/// never hijacks a caller's active CUDA context, and caches loaded PTX modules.
pub struct CudaRuntime {
    device_ordinal: i32,
    custom_driver: Option<Arc<CudaDriver>>,
    state: Mutex<Option<Arc<CudaContextState>>>,
    module_cache: ModuleCache<Arc<CudaModule>>,
    /// Tracks raw `ModuleHandle` allocations returned via the legacy `GpuRuntime` trait
    /// so they are cleanly unloaded on `Drop` (preventing leaks).
    trait_modules: Mutex<HashMap<usize, Arc<CudaModule>>>,
    /// Tracks raw device allocations returned via `GpuRuntime::alloc` / `karte_gpu_alloc`
    /// so any unfreed buffers are freed on `Drop`.
    tracked_allocs: Mutex<HashMap<u64, CudaBuffer>>,
}

unsafe impl Send for CudaRuntime {}
unsafe impl Sync for CudaRuntime {}

impl CudaRuntime {
    /// Create a CUDA runtime targeting device ordinal 0 (lazy initialization).
    pub fn new() -> Self {
        Self::with_device(0)
    }

    /// Create a CUDA runtime targeting a specific CUDA device ordinal.
    pub fn with_device(device_ordinal: i32) -> Self {
        Self {
            device_ordinal,
            custom_driver: None,
            state: Mutex::new(None),
            module_cache: ModuleCache::default(),
            trait_modules: Mutex::new(HashMap::new()),
            tracked_allocs: Mutex::new(HashMap::new()),
        }
    }

    /// Create a CUDA runtime backed by an explicitly loaded `CudaDriver` (useful for custom
    /// driver paths and mock-driver testing).
    pub fn from_driver(driver: Arc<CudaDriver>, device_ordinal: i32) -> Self {
        Self {
            device_ordinal,
            custom_driver: Some(driver),
            state: Mutex::new(None),
            module_cache: ModuleCache::default(),
            trait_modules: Mutex::new(HashMap::new()),
            tracked_allocs: Mutex::new(HashMap::new()),
        }
    }

    /// Configure an optional disk cache directory for compiled module artifacts.
    pub fn with_cache_dir(self, dir: PathBuf) -> Self {
        self.module_cache.set_disk_dir(Some(dir));
        self
    }

    /// Update the optional disk cache directory at runtime.
    pub fn set_cache_dir(&self, dir: Option<PathBuf>) {
        self.module_cache.set_disk_dir(dir);
    }

    /// Return current module cache statistics.
    pub fn cache_stats(&self) -> CacheStats {
        self.module_cache.stats()
    }

    /// Initialize CUDA driver, device, and non-hijacking context (idempotent).
    pub fn init_cuda(&self) -> Result<(), GpuError> {
        let _ = self.ensure_state()?;
        Ok(())
    }

    /// Query device properties (initializes the runtime if not yet initialized).
    pub fn device_info(&self) -> Result<CudaDeviceInfo, GpuError> {
        let st = self.ensure_state()?;
        Ok(st.device_info.clone())
    }

    /// Return the active `CUcontext` handle.
    pub fn current_context(&self) -> Result<CuContext, GpuError> {
        let st = self.ensure_state()?;
        Ok(st.context)
    }

    /// Ensure the CUDA driver and context are initialized.
    ///
    /// Context policy:
    /// 1. Always queries `cuCtxGetCurrent` first.
    /// 2. If a caller already has an active CUDA context on this thread, adopts it WITHOUT
    ///    calling `cuDevicePrimaryCtxRetain` or `cuCtxSetCurrent` (never hijacks caller context!).
    /// 3. Only retains & binds the device's primary context if no context is current.
    fn ensure_state(&self) -> Result<Arc<CudaContextState>, GpuError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_ref() {
            // If we own the primary context and the current thread has no context bound yet,
            // bind it without overriding an already-active external context.
            if existing.owns_primary_ctx {
                let mut cur: CuContext = std::ptr::null_mut();
                let rc = unsafe { (existing.driver.cu_ctx_get_current)(&mut cur) };
                if rc == CUDA_SUCCESS && cur.is_null() {
                    let _ = unsafe { (existing.driver.cu_ctx_set_current)(existing.context) };
                }
            }
            return Ok(Arc::clone(existing));
        }

        if self.device_ordinal < 0 {
            return Err(GpuError::InvalidArgument(format!(
                "invalid CUDA device ordinal: {}",
                self.device_ordinal
            )));
        }

        let driver = match &self.custom_driver {
            Some(d) => Arc::clone(d),
            None => ffi::global_cuda_driver()?,
        };
        let rc = unsafe { (driver.cu_init)(0) };
        driver.check(rc, "cuInit")?;

        let mut count: c_int = 0;
        let rc = unsafe { (driver.cu_device_get_count)(&mut count) };
        driver.check(rc, "cuDeviceGetCount")?;
        if count <= 0 {
            return Err(GpuError::NoBackend);
        }
        if self.device_ordinal >= count {
            return Err(GpuError::InvalidArgument(format!(
                "CUDA device ordinal {} out of range (available: {count})",
                self.device_ordinal
            )));
        }

        let mut device: CuDevice = 0;
        let rc = unsafe { (driver.cu_device_get)(&mut device, self.device_ordinal) };
        driver.check(rc, "cuDeviceGet")?;

        // Check whether caller already has an active CUDA context.
        let mut current_ctx: CuContext = std::ptr::null_mut();
        let rc = unsafe { (driver.cu_ctx_get_current)(&mut current_ctx) };
        driver.check(rc, "cuCtxGetCurrent")?;

        let (context, owns_primary_ctx) = if !current_ctx.is_null() {
            // Adopt caller's existing context; do NOT hijack or release it.
            (current_ctx, false)
        } else {
            // No active context: retain and bind the device's primary context.
            let mut primary_ctx: CuContext = std::ptr::null_mut();
            let rc = unsafe { (driver.cu_device_primary_ctx_retain)(&mut primary_ctx, device) };
            driver.check(rc, "cuDevicePrimaryCtxRetain")?;
            let rc = unsafe { (driver.cu_ctx_set_current)(primary_ctx) };
            if rc != CUDA_SUCCESS {
                unsafe {
                    let _ = (driver.cu_device_primary_ctx_release)(device);
                }
                return Err(driver.check(rc, "cuCtxSetCurrent").unwrap_err());
            }
            (primary_ctx, true)
        };

        let device_info = query_device_info(&driver, device, self.device_ordinal)?;
        let st = Arc::new(CudaContextState {
            driver,
            device,
            context,
            owns_primary_ctx,
            device_info,
        });
        *guard = Some(Arc::clone(&st));
        Ok(st)
    }

    /// Allocate an RAII `CudaBuffer` (`cuMemAlloc_v2`). Freed automatically on `Drop`.
    pub fn alloc_buffer(&self, nbytes: usize) -> Result<CudaBuffer, GpuError> {
        if nbytes == 0 {
            return Err(GpuError::InvalidArgument(
                "cannot allocate 0-byte CUDA buffer".to_string(),
            ));
        }
        let st = self.ensure_state()?;
        let mut dptr: CuDeviceptr = 0;
        let rc = unsafe { (st.driver.cu_mem_alloc_v2)(&mut dptr, nbytes) };
        if rc != CUDA_SUCCESS || dptr == 0 {
            return Err(GpuError::AllocFailed(format!(
                "cuMemAlloc_v2({nbytes}) failed: {}",
                st.driver.error_string(rc)
            )));
        }
        Ok(CudaBuffer {
            driver: Arc::clone(&st.driver),
            device_ptr: dptr,
            nbytes,
        })
    }

    /// Allocate device memory and track it inside this runtime (for raw-pointer APIs).
    pub fn alloc_raw(&self, nbytes: usize) -> Result<u64, GpuError> {
        let buf = self.alloc_buffer(nbytes)?;
        let ptr = buf.device_ptr();
        self.tracked_allocs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ptr, buf);
        Ok(ptr)
    }

    /// Free a device pointer previously allocated via `alloc_raw` (or directly via `cuMemFree_v2`).
    pub fn free_raw(&self, ptr: u64) -> Result<(), GpuError> {
        if ptr == 0 {
            return Ok(());
        }
        if let Some(buf) = self
            .tracked_allocs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ptr)
        {
            drop(buf);
            return Ok(());
        }
        let st = self.ensure_state()?;
        let rc = unsafe { (st.driver.cu_mem_free_v2)(ptr) };
        st.driver.check(rc, "cuMemFree_v2")
    }

    /// Synchronous Host -> Device copy (`cuMemcpyHtoD_v2`).
    pub fn memcpy_h2d(&self, dst: u64, src: *const u8, nbytes: usize) -> Result<(), GpuError> {
        if nbytes == 0 {
            return Ok(());
        }
        if dst == 0 {
            return Err(GpuError::NullPointer("dst_device_ptr"));
        }
        if src.is_null() {
            return Err(GpuError::NullPointer("src_host"));
        }
        let st = self.ensure_state()?;
        let rc = unsafe { (st.driver.cu_memcpy_h2d_v2)(dst, src as *const c_void, nbytes) };
        if rc != CUDA_SUCCESS {
            return Err(GpuError::MemoryCopyFailed(format!(
                "cuMemcpyHtoD_v2 failed: {}",
                st.driver.error_string(rc)
            )));
        }
        Ok(())
    }

    /// Synchronous Device -> Host copy (`cuMemcpyDtoH_v2`).
    pub fn memcpy_d2h(&self, dst: *mut u8, src: u64, nbytes: usize) -> Result<(), GpuError> {
        if nbytes == 0 {
            return Ok(());
        }
        if dst.is_null() {
            return Err(GpuError::NullPointer("dst_host"));
        }
        if src == 0 {
            return Err(GpuError::NullPointer("src_device_ptr"));
        }
        let st = self.ensure_state()?;
        let rc = unsafe { (st.driver.cu_memcpy_d2h_v2)(dst as *mut c_void, src, nbytes) };
        if rc != CUDA_SUCCESS {
            return Err(GpuError::MemoryCopyFailed(format!(
                "cuMemcpyDtoH_v2 failed: {}",
                st.driver.error_string(rc)
            )));
        }
        Ok(())
    }

    /// Asynchronous Host -> Device copy on a caller-provided `CUstream` (`cuMemcpyHtoDAsync_v2`).
    ///
    /// Does NOT synchronize the context or stream.
    pub fn memcpy_h2d_async(
        &self,
        dst: u64,
        src: *const u8,
        nbytes: usize,
        stream: CuStream,
    ) -> Result<(), GpuError> {
        if nbytes == 0 {
            return Ok(());
        }
        if dst == 0 {
            return Err(GpuError::NullPointer("dst_device_ptr"));
        }
        if src.is_null() {
            return Err(GpuError::NullPointer("src_host"));
        }
        let st = self.ensure_state()?;
        let rc =
            unsafe { (st.driver.cu_memcpy_h2d_async_v2)(dst, src as *const c_void, nbytes, stream) };
        if rc != CUDA_SUCCESS {
            return Err(GpuError::MemoryCopyFailed(format!(
                "cuMemcpyHtoDAsync_v2 failed: {}",
                st.driver.error_string(rc)
            )));
        }
        Ok(())
    }

    /// Asynchronous Device -> Host copy on a caller-provided `CUstream` (`cuMemcpyDtoHAsync_v2`).
    ///
    /// Does NOT synchronize the context or stream.
    pub fn memcpy_d2h_async(
        &self,
        dst: *mut u8,
        src: u64,
        nbytes: usize,
        stream: CuStream,
    ) -> Result<(), GpuError> {
        if nbytes == 0 {
            return Ok(());
        }
        if dst.is_null() {
            return Err(GpuError::NullPointer("dst_host"));
        }
        if src == 0 {
            return Err(GpuError::NullPointer("src_device_ptr"));
        }
        let st = self.ensure_state()?;
        let rc =
            unsafe { (st.driver.cu_memcpy_d2h_async_v2)(dst as *mut c_void, src, nbytes, stream) };
        if rc != CUDA_SUCCESS {
            return Err(GpuError::MemoryCopyFailed(format!(
                "cuMemcpyDtoHAsync_v2 failed: {}",
                st.driver.error_string(rc)
            )));
        }
        Ok(())
    }

    /// Load a PTX (or CUBIN/fatbin) module via `cuModuleLoadDataEx`, utilizing `ModuleCache`.
    pub fn load_ptx(&self, ptx: &[u8]) -> Result<Arc<CudaModule>, GpuError> {
        if ptx.is_empty() {
            return Err(GpuError::InvalidArgument("PTX payload is empty".to_string()));
        }
        let st = self.ensure_state()?;
        let key = ModuleCacheKey::from_bytes(
            BackendKind::Cuda,
            ModuleFormat::Ptx,
            st.device_info.cache_device_id(),
            ptx,
        );

        self.module_cache.get_or_try_insert_with(key.clone(), || {
            // Check optional disk cache first (if user persisted precompiled CUBIN/PTX).
            let disk_bytes = self.module_cache.disk_get(&key);
            let payload: &[u8] = disk_bytes.as_deref().unwrap_or(ptx);

            // PTX text must be NUL-terminated for `cuModuleLoadDataEx`.
            let is_elf = payload.len() >= 4 && &payload[0..4] == b"\x7fELF";
            let owned_nul = (!is_elf && !payload.ends_with(&[0])).then(|| {
                let mut buf = Vec::with_capacity(payload.len() + 1);
                buf.extend_from_slice(payload);
                buf.push(0);
                buf
            });
            let image_ptr = owned_nul
                .as_deref()
                .unwrap_or(payload)
                .as_ptr() as *const c_void;

            let mut err_log = vec![0u8; 8192];
            let mut options: [CuJitOption; 2] =
                [CU_JIT_ERROR_LOG_BUFFER, CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES];
            let mut opt_vals: [*mut c_void; 2] = [
                err_log.as_mut_ptr() as *mut c_void,
                err_log.len() as *mut c_void,
            ];

            let mut module: CuModule = std::ptr::null_mut();
            let rc = unsafe {
                (st.driver.cu_module_load_data_ex)(
                    &mut module,
                    image_ptr,
                    options.len() as c_uint,
                    options.as_mut_ptr(),
                    opt_vals.as_mut_ptr(),
                )
            };

            if rc != CUDA_SUCCESS || module.is_null() {
                let jit_log = CStr::from_bytes_until_nul(&err_log)
                    .ok()
                    .map(|c| c.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let detail = if jit_log.trim().is_empty() {
                    st.driver.error_string(rc)
                } else {
                    format!("{}; JIT log: {}", st.driver.error_string(rc), jit_log.trim())
                };
                return Err(GpuError::ModuleLoadFailed(format!(
                    "cuModuleLoadDataEx failed: {detail}"
                )));
            }

            if disk_bytes.is_none() {
                let _ = self.module_cache.disk_put(&key, ptx);
            }

            Ok(Arc::new(CudaModule {
                driver: Arc::clone(&st.driver),
                handle: module,
            }))
        })
    }

    /// Launch a CUDA kernel asynchronously on a caller-provided `CUstream`.
    ///
    /// **ZERO forced `cuCtxSynchronize()`** — safe for CUDA graphs and external async engines.
    pub fn launch_on_stream(
        &self,
        kernel: &CudaFunction,
        config: LaunchConfig,
        stream: CuStream,
        kernel_params: &mut [*mut c_void],
    ) -> Result<(), GpuError> {
        let params_ptr = if kernel_params.is_empty() {
            std::ptr::null_mut()
        } else {
            kernel_params.as_mut_ptr()
        };
        // SAFETY: `kernel_params` is valid for the duration of `cuLaunchKernel`.
        unsafe { self.launch_on_stream_raw(kernel.raw(), config, stream, params_ptr) }
    }

    /// Zero-copy raw `CUstream` launch accepting a C-style `void** kernel_params` array directly.
    ///
    /// **ZERO forced `cuCtxSynchronize()`**.
    ///
    /// # Safety
    /// `kernel` must be a valid `CUfunction`, `stream` must be null or a valid `CUstream`,
    /// and `kernel_params` must be null (if 0 params) or point to valid pointers to each kernel argument.
    pub unsafe fn launch_on_stream_raw(
        &self,
        kernel: CuFunction,
        config: LaunchConfig,
        stream: CuStream,
        kernel_params: *mut *mut c_void,
    ) -> Result<(), GpuError> {
        if kernel.is_null() {
            return Err(GpuError::NullPointer("kernel"));
        }
        config.validate()?;
        let st = self.ensure_state()?;

        let rc = (st.driver.cu_launch_kernel)(
            kernel,
            config.grid.0 as c_uint,
            config.grid.1 as c_uint,
            config.grid.2 as c_uint,
            config.block.0 as c_uint,
            config.block.1 as c_uint,
            config.block.2 as c_uint,
            config.shared_mem as c_uint,
            stream,
            kernel_params,
            std::ptr::null_mut(),
        );
        if rc != CUDA_SUCCESS {
            return Err(GpuError::LaunchFailed(format!(
                "cuLaunchKernel failed: {}",
                st.driver.error_string(rc)
            )));
        }
        Ok(())
    }

    /// Synchronize a specific `CUstream` (`cuStreamSynchronize`). Passing null syncs stream 0.
    pub fn stream_synchronize(&self, stream: CuStream) -> Result<(), GpuError> {
        let st = self.ensure_state()?;
        let rc = unsafe { (st.driver.cu_stream_synchronize)(stream) };
        if rc != CUDA_SUCCESS {
            return Err(GpuError::SyncFailed(format!(
                "cuStreamSynchronize failed: {}",
                st.driver.error_string(rc)
            )));
        }
        Ok(())
    }

    /// Synchronize the active CUDA context (`cuCtxSynchronize`).
    pub fn context_synchronize(&self) -> Result<(), GpuError> {
        let st = self.ensure_state()?;
        let rc = unsafe { (st.driver.cu_ctx_synchronize)() };
        if rc != CUDA_SUCCESS {
            return Err(GpuError::SyncFailed(format!(
                "cuCtxSynchronize failed: {}",
                st.driver.error_string(rc)
            )));
        }
        Ok(())
    }
}

impl Default for CudaRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CudaRuntime {
    fn drop(&mut self) {
        // Release tracked buffers and modules BEFORE releasing the CUDA context!
        if let Ok(mut allocs) = self.tracked_allocs.lock() {
            allocs.clear();
        }
        if let Ok(mut mods) = self.trait_modules.lock() {
            mods.clear();
        }
        self.module_cache.clear();
        if let Ok(mut st) = self.state.lock() {
            *st = None;
        }
    }
}

impl GpuRuntime for CudaRuntime {
    fn backend_name(&self) -> &str {
        "cuda"
    }

    fn init(&self) -> Result<(), String> {
        self.init_cuda().map_err(Into::into)
    }

    fn is_available(&self) -> bool {
        ffi::is_cuda_available()
    }

    fn alloc(&self, nbytes: usize) -> Result<u64, String> {
        self.alloc_raw(nbytes).map_err(Into::into)
    }

    fn free(&self, ptr: u64) -> Result<(), String> {
        self.free_raw(ptr).map_err(Into::into)
    }

    fn h2d(&self, dst: u64, src: *const u8, nbytes: usize) -> Result<(), String> {
        self.memcpy_h2d(dst, src, nbytes).map_err(Into::into)
    }

    fn d2h(&self, dst: *mut u8, src: u64, nbytes: usize) -> Result<(), String> {
        self.memcpy_d2h(dst, src, nbytes).map_err(Into::into)
    }

    fn load_module(&self, data: &[u8]) -> Result<ModuleHandle, String> {
        let module = self.load_ptx(data).map_err(String::from)?;
        let raw = module.raw();
        self.trait_modules
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(raw as usize, module);
        Ok(raw)
    }

    fn get_kernel(&self, module: &ModuleHandle, name: &str) -> Result<ModuleHandle, String> {
        if module.is_null() {
            return Err(GpuError::NullPointer("module").to_string());
        }
        let st = self.ensure_state().map_err(String::from)?;
        let c_name = CString::new(name)
            .map_err(|_| GpuError::InvalidArgument("kernel name contains NUL".to_string()).to_string())?;
        let mut func: CuFunction = std::ptr::null_mut();
        let rc = unsafe { (st.driver.cu_module_get_function)(&mut func, *module, c_name.as_ptr()) };
        if rc != CUDA_SUCCESS || func.is_null() {
            return Err(GpuError::KernelNotFound(format!(
                "kernel '{name}' not found: {}",
                st.driver.error_string(rc)
            ))
            .to_string());
        }
        Ok(func)
    }

    fn launch(
        &self,
        kernel: &ModuleHandle,
        config: LaunchConfig,
        args: &[u64],
    ) -> Result<(), String> {
        // Store a stable local copy of the u64 arguments and pass pointers to each.
        let mut arg_values: Vec<u64> = args.to_vec();
        let mut param_ptrs: Vec<*mut c_void> = arg_values
            .iter_mut()
            .map(|v| v as *mut u64 as *mut c_void)
            .collect();
        let raw_params = if param_ptrs.is_empty() {
            std::ptr::null_mut()
        } else {
            param_ptrs.as_mut_ptr()
        };
        // Launch asynchronously on default stream (0); caller controls synchronization.
        unsafe { self.launch_on_stream_raw(*kernel, config, std::ptr::null_mut(), raw_params) }
            .map_err(Into::into)
    }

    fn synchronize(&self) -> Result<(), String> {
        self.context_synchronize().map_err(Into::into)
    }
}

fn query_device_info(
    driver: &CudaDriver,
    device: CuDevice,
    ordinal: i32,
) -> Result<CudaDeviceInfo, GpuError> {
    let mut name_buf = [0 as c_char; 256];
    let rc = unsafe {
        (driver.cu_device_get_name)(name_buf.as_mut_ptr(), name_buf.len() as c_int, device)
    };
    driver.check(rc, "cuDeviceGetName")?;
    let name = unsafe { CStr::from_ptr(name_buf.as_ptr()) }
        .to_string_lossy()
        .into_owned();

    let get_attr = |attr: c_int| -> i32 {
        let mut val: c_int = 0;
        let rc = unsafe { (driver.cu_device_get_attribute)(&mut val, attr, device) };
        if rc == CUDA_SUCCESS {
            val
        } else {
            0
        }
    };

    Ok(CudaDeviceInfo {
        ordinal,
        name,
        compute_capability: (
            get_attr(CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR),
            get_attr(CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR),
        ),
        multiprocessor_count: get_attr(CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT),
        max_threads_per_block: get_attr(CU_DEVICE_ATTRIBUTE_MAX_THREADS_PER_BLOCK),
        max_shared_memory_per_block: get_attr(CU_DEVICE_ATTRIBUTE_MAX_SHARED_MEMORY_PER_BLOCK),
        warp_size: get_attr(CU_DEVICE_ATTRIBUTE_WARP_SIZE),
    })
}
