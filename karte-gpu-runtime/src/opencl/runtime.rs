//! Production OpenCL GPU runtime implementation.
//!
//! Features:
//! - Vendor-agnostic platform & device discovery (NEVER hardcodes Mesa `rusticl`).
//! - Prefers OpenCL 2.1+ GPU devices supporting SPIR-V (`clCreateProgramWithIL`), falling back
//!   cleanly to any GPU device and then any OpenCL device.
//! - Full RAII `Drop` cleanup for `OpenClBuffer` (`clReleaseMemObject`), `OpenClProgram`
//!   (`clReleaseProgram`), `OpenClKernel` (`clReleaseKernel`), `clReleaseCommandQueue`,
//!   and `clReleaseContext`.
//! - Async external `cl_command_queue` launches without forced `clFinish`.
//! - Integrated content-addressed `ModuleCache`.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::cache::{BackendKind, CacheStats, ModuleCache, ModuleCacheKey, ModuleFormat};
use crate::error::GpuError;
use crate::opencl::ffi::{
    self, cl_command_queue, cl_context, cl_context_properties, cl_device_id, cl_device_info,
    cl_device_type, cl_int, cl_kernel, cl_mem, cl_platform_id, cl_platform_info, cl_program,
    cl_queue_properties, cl_uint, OpenClDriver, CL_CONTEXT_PLATFORM, CL_DEVICE_IL_VERSION,
    CL_DEVICE_MAX_COMPUTE_UNITS, CL_DEVICE_MAX_WORK_GROUP_SIZE, CL_DEVICE_NAME, CL_DEVICE_TYPE,
    CL_DEVICE_TYPE_ALL, CL_DEVICE_TYPE_GPU, CL_DEVICE_VENDOR, CL_DEVICE_VERSION, CL_FALSE,
    CL_MEM_READ_WRITE, CL_PLATFORM_NAME, CL_PLATFORM_VENDOR, CL_PLATFORM_VERSION,
    CL_PROGRAM_BUILD_LOG, CL_QUEUE_NONE, CL_SUCCESS, CL_TRUE,
};
use crate::runtime::{GpuRuntime, LaunchConfig, ModuleHandle};

/// Queried OpenCL device & platform properties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenClDeviceInfo {
    pub platform_name: String,
    pub platform_vendor: String,
    pub platform_version: String,
    pub device_name: String,
    pub device_vendor: String,
    pub device_version: String,
    pub il_version: String,
    pub is_gpu: bool,
    pub supports_spirv: bool,
    pub max_compute_units: u32,
    pub max_work_group_size: usize,
}

impl OpenClDeviceInfo {
    /// Stable device identifier string used for module caching.
    pub fn cache_device_id(&self) -> String {
        format!("ocl_{}_{}", self.device_vendor, self.device_name)
    }
}

/// RAII wrapper around an OpenCL memory buffer (`cl_mem`).
///
/// Automatically invokes `clReleaseMemObject` on `Drop`.
pub struct OpenClBuffer {
    driver: Arc<OpenClDriver>,
    mem: cl_mem,
    nbytes: usize,
}

unsafe impl Send for OpenClBuffer {}
unsafe impl Sync for OpenClBuffer {}

impl OpenClBuffer {
    /// Raw `cl_mem` handle.
    pub fn raw(&self) -> cl_mem {
        self.mem
    }

    /// Raw handle cast to `u64` for backend-agnostic APIs.
    pub fn device_ptr(&self) -> u64 {
        self.mem as usize as u64
    }

    /// Allocation size in bytes.
    pub fn nbytes(&self) -> usize {
        self.nbytes
    }
}

impl Drop for OpenClBuffer {
    fn drop(&mut self) {
        if !self.mem.is_null() {
            // SAFETY: `mem` was allocated via `clCreateBuffer` and is released once on Drop.
            unsafe {
                let _ = (self.driver.cl_release_mem_object)(self.mem);
            }
            self.mem = std::ptr::null_mut();
        }
    }
}

/// RAII wrapper around a compiled OpenCL program (`cl_program`).
///
/// Automatically invokes `clReleaseProgram` on `Drop`.
pub struct OpenClProgram {
    driver: Arc<OpenClDriver>,
    program: cl_program,
}

unsafe impl Send for OpenClProgram {}
unsafe impl Sync for OpenClProgram {}

impl OpenClProgram {
    /// Raw `cl_program` handle.
    pub fn raw(&self) -> cl_program {
        self.program
    }

    /// Create an RAII `OpenClKernel` for the named entry point.
    pub fn create_kernel(self: &Arc<Self>, name: &str) -> Result<OpenClKernel, GpuError> {
        let c_name = CString::new(name)
            .map_err(|_| GpuError::InvalidArgument("kernel name contains NUL byte".to_string()))?;
        let mut err: cl_int = CL_SUCCESS;
        let kernel = unsafe { (self.driver.cl_create_kernel)(self.program, c_name.as_ptr(), &mut err) };
        if err != CL_SUCCESS || kernel.is_null() {
            return Err(GpuError::KernelNotFound(format!(
                "clCreateKernel('{name}') failed: {} ({err})",
                ffi::cl_error_str(err)
            )));
        }
        Ok(OpenClKernel {
            driver: Arc::clone(&self.driver),
            _program: Arc::clone(self),
            kernel,
            name: name.to_string(),
        })
    }
}

impl Drop for OpenClProgram {
    fn drop(&mut self) {
        if !self.program.is_null() {
            // SAFETY: `program` was created via `clCreateProgramWithIL` or `clCreateProgramWithSource`.
            unsafe {
                let _ = (self.driver.cl_release_program)(self.program);
            }
            self.program = std::ptr::null_mut();
        }
    }
}

/// RAII wrapper around an OpenCL kernel (`cl_kernel`), keeping its parent `OpenClProgram` alive.
///
/// Automatically invokes `clReleaseKernel` on `Drop`.
pub struct OpenClKernel {
    driver: Arc<OpenClDriver>,
    _program: Arc<OpenClProgram>,
    kernel: cl_kernel,
    name: String,
}

unsafe impl Send for OpenClKernel {}
unsafe impl Sync for OpenClKernel {}

impl OpenClKernel {
    /// Raw `cl_kernel` handle.
    pub fn raw(&self) -> cl_kernel {
        self.kernel
    }

    /// Entry-point name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Reference to the owning program.
    pub fn program(&self) -> &Arc<OpenClProgram> {
        &self._program
    }
}

impl Drop for OpenClKernel {
    fn drop(&mut self) {
        if !self.kernel.is_null() {
            // SAFETY: `kernel` was created by `clCreateKernel` and is released once on Drop.
            unsafe {
                let _ = (self.driver.cl_release_kernel)(self.kernel);
            }
            self.kernel = std::ptr::null_mut();
        }
    }
}

/// Active OpenCL context + command queue with RAII `Drop`.
struct OpenClContextState {
    driver: Arc<OpenClDriver>,
    device: cl_device_id,
    context: cl_context,
    queue: cl_command_queue,
    device_info: OpenClDeviceInfo,
}

unsafe impl Send for OpenClContextState {}
unsafe impl Sync for OpenClContextState {}

impl Drop for OpenClContextState {
    fn drop(&mut self) {
        if !self.queue.is_null() {
            unsafe {
                let _ = (self.driver.cl_release_command_queue)(self.queue);
            }
            self.queue = std::ptr::null_mut();
        }
        if !self.context.is_null() {
            unsafe {
                let _ = (self.driver.cl_release_context)(self.context);
            }
            self.context = std::ptr::null_mut();
        }
    }
}

/// Production OpenCL GPU Runtime (vendor-agnostic, OpenCL 2.1+ SPIR-V preferred).
pub struct OpenClRuntime {
    device_index: usize,
    custom_driver: Option<Arc<OpenClDriver>>,
    state: Mutex<Option<Arc<OpenClContextState>>>,
    module_cache: ModuleCache<Arc<OpenClProgram>>,
    trait_programs: Mutex<HashMap<usize, Arc<OpenClProgram>>>,
    trait_kernels: Mutex<HashMap<usize, Arc<OpenClKernel>>>,
    tracked_allocs: Mutex<HashMap<u64, OpenClBuffer>>,
}

unsafe impl Send for OpenClRuntime {}
unsafe impl Sync for OpenClRuntime {}

impl OpenClRuntime {
    /// Create an OpenCL runtime selecting the best available device (index 0 after priority sort).
    pub fn new() -> Self {
        Self::with_device_index(0)
    }

    /// Create an OpenCL runtime selecting the `device_index`-th ranked OpenCL device.
    pub fn with_device_index(device_index: usize) -> Self {
        Self {
            device_index,
            custom_driver: None,
            state: Mutex::new(None),
            module_cache: ModuleCache::default(),
            trait_programs: Mutex::new(HashMap::new()),
            trait_kernels: Mutex::new(HashMap::new()),
            tracked_allocs: Mutex::new(HashMap::new()),
        }
    }

    /// Create an OpenCL runtime backed by an explicitly loaded `OpenClDriver` (useful for custom
    /// ICD loaders and mock-driver testing).
    pub fn from_driver(driver: Arc<OpenClDriver>, device_index: usize) -> Self {
        Self {
            device_index,
            custom_driver: Some(driver),
            state: Mutex::new(None),
            module_cache: ModuleCache::default(),
            trait_programs: Mutex::new(HashMap::new()),
            trait_kernels: Mutex::new(HashMap::new()),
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

    /// Current module cache statistics.
    pub fn cache_stats(&self) -> CacheStats {
        self.module_cache.stats()
    }

    /// Initialize OpenCL driver, select device, create context and command queue (idempotent).
    pub fn init_opencl(&self) -> Result<(), GpuError> {
        let _ = self.ensure_state()?;
        Ok(())
    }

    /// Query selected OpenCL device info.
    pub fn device_info(&self) -> Result<OpenClDeviceInfo, GpuError> {
        let st = self.ensure_state()?;
        Ok(st.device_info.clone())
    }

    fn ensure_state(&self) -> Result<Arc<OpenClContextState>, GpuError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }

        let driver = match &self.custom_driver {
            Some(d) => Arc::clone(d),
            None => ffi::global_opencl_driver()?,
        };
        let candidates = enumerate_ranked_devices(&driver)?;
        if candidates.is_empty() {
            return Err(GpuError::NoBackend);
        }
        if self.device_index >= candidates.len() {
            return Err(GpuError::InvalidArgument(format!(
                "OpenCL device index {} out of range (available: {})",
                self.device_index,
                candidates.len()
            )));
        }
        let chosen = &candidates[self.device_index];

        let props: [cl_context_properties; 3] = [CL_CONTEXT_PLATFORM, chosen.platform as isize, 0];
        let mut err: cl_int = CL_SUCCESS;
        let context = unsafe {
            (driver.cl_create_context)(
                props.as_ptr(),
                1,
                &chosen.device,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut err,
            )
        };
        if err != CL_SUCCESS || context.is_null() {
            return Err(GpuError::OpenClError {
                code: err,
                name: ffi::cl_error_str(err).to_string(),
                message: "clCreateContext failed".to_string(),
            });
        }

        let queue = if let Some(create_q_props) = driver.cl_create_command_queue_with_properties {
            let q_props: [cl_queue_properties; 1] = [0];
            unsafe { (create_q_props)(context, chosen.device, q_props.as_ptr(), &mut err) }
        } else if let Some(create_q) = driver.cl_create_command_queue {
            unsafe { (create_q)(context, chosen.device, CL_QUEUE_NONE, &mut err) }
        } else {
            unsafe {
                let _ = (driver.cl_release_context)(context);
            }
            return Err(GpuError::SymbolNotFound(
                "clCreateCommandQueueWithProperties".to_string(),
            ));
        };

        if err != CL_SUCCESS || queue.is_null() {
            unsafe {
                let _ = (driver.cl_release_context)(context);
            }
            return Err(GpuError::OpenClError {
                code: err,
                name: ffi::cl_error_str(err).to_string(),
                message: "clCreateCommandQueue failed".to_string(),
            });
        }

        let st = Arc::new(OpenClContextState {
            driver,
            device: chosen.device,
            context,
            queue,
            device_info: chosen.info.clone(),
        });
        *guard = Some(Arc::clone(&st));
        Ok(st)
    }

    /// Allocate an RAII `OpenClBuffer` (`clCreateBuffer`).
    pub fn alloc_buffer(&self, nbytes: usize) -> Result<OpenClBuffer, GpuError> {
        if nbytes == 0 {
            return Err(GpuError::InvalidArgument(
                "cannot allocate 0-byte OpenCL buffer".to_string(),
            ));
        }
        let st = self.ensure_state()?;
        let mut err: cl_int = CL_SUCCESS;
        let mem = unsafe {
            (st.driver.cl_create_buffer)(
                st.context,
                CL_MEM_READ_WRITE,
                nbytes,
                std::ptr::null_mut(),
                &mut err,
            )
        };
        if err != CL_SUCCESS || mem.is_null() {
            return Err(GpuError::AllocFailed(format!(
                "clCreateBuffer({nbytes}) failed: {} ({err})",
                ffi::cl_error_str(err)
            )));
        }
        Ok(OpenClBuffer {
            driver: Arc::clone(&st.driver),
            mem,
            nbytes,
        })
    }

    /// Allocate a tracked raw `cl_mem` handle returned as `u64`.
    pub fn alloc_raw(&self, nbytes: usize) -> Result<u64, GpuError> {
        let buf = self.alloc_buffer(nbytes)?;
        let ptr = buf.device_ptr();
        self.tracked_allocs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ptr, buf);
        Ok(ptr)
    }

    /// Release a tracked (or raw) `cl_mem` handle.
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
        let rc = unsafe { (st.driver.cl_release_mem_object)(ptr as usize as cl_mem) };
        st.driver.check(rc, "clReleaseMemObject")
    }

    /// Host -> Device buffer write (blocking or async on an external/default command queue).
    pub fn memcpy_h2d_on_queue(
        &self,
        dst: u64,
        src: *const u8,
        nbytes: usize,
        queue: cl_command_queue,
        blocking: bool,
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
        let q = if queue.is_null() { st.queue } else { queue };
        let rc = unsafe {
            (st.driver.cl_enqueue_write_buffer)(
                q,
                dst as usize as cl_mem,
                if blocking { CL_TRUE } else { CL_FALSE },
                0,
                nbytes,
                src as *const c_void,
                0,
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        if rc != CL_SUCCESS {
            return Err(GpuError::MemoryCopyFailed(format!(
                "clEnqueueWriteBuffer failed: {} ({rc})",
                ffi::cl_error_str(rc)
            )));
        }
        Ok(())
    }

    /// Device -> Host buffer read (blocking or async on an external/default command queue).
    pub fn memcpy_d2h_on_queue(
        &self,
        dst: *mut u8,
        src: u64,
        nbytes: usize,
        queue: cl_command_queue,
        blocking: bool,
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
        let q = if queue.is_null() { st.queue } else { queue };
        let rc = unsafe {
            (st.driver.cl_enqueue_read_buffer)(
                q,
                src as usize as cl_mem,
                if blocking { CL_TRUE } else { CL_FALSE },
                0,
                nbytes,
                dst as *mut c_void,
                0,
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        if rc != CL_SUCCESS {
            return Err(GpuError::MemoryCopyFailed(format!(
                "clEnqueueReadBuffer failed: {} ({rc})",
                ffi::cl_error_str(rc)
            )));
        }
        Ok(())
    }

    /// Load and build a SPIR-V module (`clCreateProgramWithIL` + `clBuildProgram`), utilizing `ModuleCache`.
    pub fn load_spirv(&self, words: &[u32]) -> Result<Arc<OpenClProgram>, GpuError> {
        if words.is_empty() {
            return Err(GpuError::InvalidArgument(
                "SPIR-V module is empty".to_string(),
            ));
        }
        let st = self.ensure_state()?;
        let create_il = st.driver.cl_create_program_with_il.ok_or_else(|| {
            GpuError::Unsupported(
                "OpenCL driver does not export clCreateProgramWithIL (requires OpenCL 2.1+)"
                    .to_string(),
            )
        })?;

        let byte_len = std::mem::size_of_val(words);
        let bytes = unsafe { std::slice::from_raw_parts(words.as_ptr() as *const u8, byte_len) };

        let key = ModuleCacheKey::from_bytes(
            BackendKind::OpenCl,
            ModuleFormat::SpirV,
            st.device_info.cache_device_id(),
            bytes,
        );

        self.module_cache.get_or_try_insert_with(key.clone(), || {
            let mut err: cl_int = CL_SUCCESS;
            let program = unsafe {
                (create_il)(st.context, bytes.as_ptr() as *const c_void, bytes.len(), &mut err)
            };
            if err != CL_SUCCESS || program.is_null() {
                return Err(GpuError::ModuleLoadFailed(format!(
                    "clCreateProgramWithIL failed: {} ({err})",
                    ffi::cl_error_str(err)
                )));
            }
            let wrapped = Arc::new(OpenClProgram {
                driver: Arc::clone(&st.driver),
                program,
            });
            build_opencl_program(&st.driver, wrapped.raw(), st.device)?;
            let _ = self.module_cache.disk_put(&key, bytes);
            Ok(wrapped)
        })
    }

    /// Load and build an OpenCL C source module (`clCreateProgramWithSource` + `clBuildProgram`).
    pub fn load_source(&self, source: &str) -> Result<Arc<OpenClProgram>, GpuError> {
        if source.is_empty() {
            return Err(GpuError::InvalidArgument(
                "OpenCL C source is empty".to_string(),
            ));
        }
        let st = self.ensure_state()?;
        let bytes = source.as_bytes();
        let key = ModuleCacheKey::from_bytes(
            BackendKind::OpenCl,
            ModuleFormat::OpenClSource,
            st.device_info.cache_device_id(),
            bytes,
        );

        self.module_cache.get_or_try_insert_with(key.clone(), || {
            let src_ptr = bytes.as_ptr() as *const c_char;
            let src_len = bytes.len();
            let mut err: cl_int = CL_SUCCESS;
            let program = unsafe {
                (st.driver.cl_create_program_with_source)(
                    st.context,
                    1,
                    &src_ptr,
                    &src_len,
                    &mut err,
                )
            };
            if err != CL_SUCCESS || program.is_null() {
                return Err(GpuError::ModuleLoadFailed(format!(
                    "clCreateProgramWithSource failed: {} ({err})",
                    ffi::cl_error_str(err)
                )));
            }
            let wrapped = Arc::new(OpenClProgram {
                driver: Arc::clone(&st.driver),
                program,
            });
            build_opencl_program(&st.driver, wrapped.raw(), st.device)?;
            let _ = self.module_cache.disk_put(&key, bytes);
            Ok(wrapped)
        })
    }

    /// Launch an OpenCL kernel asynchronously on `queue` (or the runtime's default queue if null).
    ///
    /// Does NOT call `clFinish` — caller controls synchronization.
    ///
    /// # Safety
    /// `kernel` must be a valid `cl_kernel`, `queue` must be null or a valid `cl_command_queue`,
    /// and if `num_params > 0`, `kernel_params` must point to `num_params` non-null pointers to
    /// 8-byte kernel argument values (`cl_mem` handles or 64-bit scalars).
    pub unsafe fn launch_on_queue_raw(
        &self,
        kernel: cl_kernel,
        config: LaunchConfig,
        queue: cl_command_queue,
        kernel_params: *mut *mut c_void,
        num_params: usize,
    ) -> Result<(), GpuError> {
        if kernel.is_null() {
            return Err(GpuError::NullPointer("kernel"));
        }
        if num_params > 0 && kernel_params.is_null() {
            return Err(GpuError::NullPointer("kernel_params"));
        }
        config.validate()?;
        let st = self.ensure_state()?;

        for idx in 0..num_params {
            let arg_ptr = *kernel_params.add(idx);
            if arg_ptr.is_null() {
                return Err(GpuError::NullPointer("kernel_params[i]"));
            }
            let rc = (st.driver.cl_set_kernel_arg)(
                kernel,
                idx as cl_uint,
                std::mem::size_of::<u64>(),
                arg_ptr as *const c_void,
            );
            if rc != CL_SUCCESS {
                return Err(GpuError::LaunchFailed(format!(
                    "clSetKernelArg(index={idx}) failed: {} ({rc})",
                    ffi::cl_error_str(rc)
                )));
            }
        }

        let global_work_size: [usize; 3] = [
            config
                .grid
                .0
                .checked_mul(config.block.0)
                .ok_or_else(|| GpuError::InvalidArgument("global_work_size.x overflow".into()))?,
            config
                .grid
                .1
                .checked_mul(config.block.1)
                .ok_or_else(|| GpuError::InvalidArgument("global_work_size.y overflow".into()))?,
            config
                .grid
                .2
                .checked_mul(config.block.2)
                .ok_or_else(|| GpuError::InvalidArgument("global_work_size.z overflow".into()))?,
        ];
        let local_work_size: [usize; 3] = [config.block.0, config.block.1, config.block.2];
        let q = if queue.is_null() { st.queue } else { queue };

        let rc = (st.driver.cl_enqueue_ndrange_kernel)(
            q,
            kernel,
            3,
            std::ptr::null(),
            global_work_size.as_ptr(),
            local_work_size.as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null_mut(),
        );
        if rc != CL_SUCCESS {
            return Err(GpuError::LaunchFailed(format!(
                "clEnqueueNDRangeKernel failed: {} ({rc})",
                ffi::cl_error_str(rc)
            )));
        }
        Ok(())
    }

    /// Launch an OpenCL kernel with explicitly sized arguments `(arg_ptr, arg_size)` on `queue`
    /// (null `queue` uses the runtime's default command queue). Never forces `clFinish`.
    ///
    /// Passing `(std::ptr::null(), local_mem_bytes)` binds a dynamic `__local` memory argument.
    ///
    /// # Safety
    /// Each `(ptr, size)` pair must be valid for `clSetKernelArg` (either `ptr` points to `size`
    /// bytes of readable argument data, or `ptr` is null for a `__local` memory allocation).
    pub unsafe fn launch_on_queue_typed(
        &self,
        kernel: &OpenClKernel,
        config: LaunchConfig,
        queue: cl_command_queue,
        args: &[(*const c_void, usize)],
    ) -> Result<(), GpuError> {
        config.validate()?;
        let st = self.ensure_state()?;

        for (idx, &(arg_ptr, arg_size)) in args.iter().enumerate() {
            let rc =
                (st.driver.cl_set_kernel_arg)(kernel.raw(), idx as cl_uint, arg_size, arg_ptr);
            if rc != CL_SUCCESS {
                return Err(GpuError::LaunchFailed(format!(
                    "clSetKernelArg(index={idx}, size={arg_size}) failed: {} ({rc})",
                    ffi::cl_error_str(rc)
                )));
            }
        }

        let global_work_size: [usize; 3] = [
            config
                .grid
                .0
                .checked_mul(config.block.0)
                .ok_or_else(|| GpuError::InvalidArgument("global_work_size.x overflow".into()))?,
            config
                .grid
                .1
                .checked_mul(config.block.1)
                .ok_or_else(|| GpuError::InvalidArgument("global_work_size.y overflow".into()))?,
            config
                .grid
                .2
                .checked_mul(config.block.2)
                .ok_or_else(|| GpuError::InvalidArgument("global_work_size.z overflow".into()))?,
        ];
        let local_work_size: [usize; 3] = [config.block.0, config.block.1, config.block.2];
        let q = if queue.is_null() { st.queue } else { queue };

        let rc = (st.driver.cl_enqueue_ndrange_kernel)(
            q,
            kernel.raw(),
            3,
            std::ptr::null(),
            global_work_size.as_ptr(),
            local_work_size.as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null_mut(),
        );
        if rc != CL_SUCCESS {
            return Err(GpuError::LaunchFailed(format!(
                "clEnqueueNDRangeKernel failed: {} ({rc})",
                ffi::cl_error_str(rc)
            )));
        }
        Ok(())
    }

    /// Synchronize a command queue (`clFinish`). Uses the runtime's default queue if `queue` is null.
    pub fn stream_synchronize(&self, queue: cl_command_queue) -> Result<(), GpuError> {
        let st = self.ensure_state()?;
        let q = if queue.is_null() { st.queue } else { queue };
        let rc = unsafe { (st.driver.cl_finish)(q) };
        if rc != CL_SUCCESS {
            return Err(GpuError::SyncFailed(format!(
                "clFinish failed: {} ({rc})",
                ffi::cl_error_str(rc)
            )));
        }
        Ok(())
    }
}

impl Default for OpenClRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for OpenClRuntime {
    fn drop(&mut self) {
        // Release buffers, kernels, and programs BEFORE releasing command queue & context!
        if let Ok(mut allocs) = self.tracked_allocs.lock() {
            allocs.clear();
        }
        if let Ok(mut kernels) = self.trait_kernels.lock() {
            kernels.clear();
        }
        if let Ok(mut progs) = self.trait_programs.lock() {
            progs.clear();
        }
        self.module_cache.clear();
        if let Ok(mut st) = self.state.lock() {
            *st = None;
        }
    }
}

impl GpuRuntime for OpenClRuntime {
    fn backend_name(&self) -> &str {
        "opencl"
    }

    fn init(&self) -> Result<(), String> {
        self.init_opencl().map_err(Into::into)
    }

    fn is_available(&self) -> bool {
        ffi::is_opencl_available()
    }

    fn alloc(&self, nbytes: usize) -> Result<u64, String> {
        self.alloc_raw(nbytes).map_err(Into::into)
    }

    fn free(&self, ptr: u64) -> Result<(), String> {
        self.free_raw(ptr).map_err(Into::into)
    }

    fn h2d(&self, dst: u64, src: *const u8, nbytes: usize) -> Result<(), String> {
        self.memcpy_h2d_on_queue(dst, src, nbytes, std::ptr::null_mut(), true)
            .map_err(Into::into)
    }

    fn d2h(&self, dst: *mut u8, src: u64, nbytes: usize) -> Result<(), String> {
        self.memcpy_d2h_on_queue(dst, src, nbytes, std::ptr::null_mut(), true)
            .map_err(Into::into)
    }

    fn load_module(&self, data: &[u8]) -> Result<ModuleHandle, String> {
        // Auto-detect SPIR-V binary magic (0x07230203 little-endian) vs OpenCL C text.
        let is_spirv = data.len() >= 4
            && data.len() % 4 == 0
            && u32::from_le_bytes([data[0], data[1], data[2], data[3]]) == 0x0723_0203;

        let program = if is_spirv {
            let words: Vec<u32> = data
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            self.load_spirv(&words).map_err(String::from)?
        } else {
            let src = std::str::from_utf8(data)
                .map_err(|_| GpuError::InvalidArgument("OpenCL source is not valid UTF-8".into()).to_string())?;
            self.load_source(src).map_err(String::from)?
        };

        let raw = program.raw();
        self.trait_programs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(raw as usize, program);
        Ok(raw)
    }

    fn get_kernel(&self, module: &ModuleHandle, name: &str) -> Result<ModuleHandle, String> {
        if module.is_null() {
            return Err(GpuError::NullPointer("module").to_string());
        }
        let program = self
            .trait_programs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(*module as usize))
            .cloned()
            .ok_or_else(|| {
                GpuError::InvalidArgument("unknown OpenCL module handle".to_string()).to_string()
            })?;
        let kernel = Arc::new(program.create_kernel(name).map_err(String::from)?);
        let raw = kernel.raw();
        self.trait_kernels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(raw as usize, kernel);
        Ok(raw)
    }

    fn launch(
        &self,
        kernel: &ModuleHandle,
        config: LaunchConfig,
        args: &[u64],
    ) -> Result<(), String> {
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
        unsafe {
            self.launch_on_queue_raw(
                *kernel,
                config,
                std::ptr::null_mut(),
                raw_params,
                param_ptrs.len(),
            )
        }
        .map_err(Into::into)
    }

    fn synchronize(&self) -> Result<(), String> {
        self.stream_synchronize(std::ptr::null_mut())
            .map_err(Into::into)
    }
}

struct RankedDevice {
    platform: cl_platform_id,
    device: cl_device_id,
    info: OpenClDeviceInfo,
    score: u8,
}

/// Enumerate all OpenCL platforms/devices in a vendor-neutral way, sorting so that
/// OpenCL 2.1+ GPU devices with SPIR-V (`clCreateProgramWithIL`) come first.
fn enumerate_ranked_devices(driver: &OpenClDriver) -> Result<Vec<RankedDevice>, GpuError> {
    let mut num_platforms: cl_uint = 0;
    let rc = unsafe { (driver.cl_get_platform_ids)(0, std::ptr::null_mut(), &mut num_platforms) };
    if rc != CL_SUCCESS || num_platforms == 0 {
        return Ok(Vec::new());
    }
    let mut platforms = vec![std::ptr::null_mut(); num_platforms as usize];
    let rc = unsafe {
        (driver.cl_get_platform_ids)(num_platforms, platforms.as_mut_ptr(), &mut num_platforms)
    };
    driver.check(rc, "clGetPlatformIDs")?;

    let driver_has_il = driver.supports_il();
    let mut results = Vec::new();

    for &platform in &platforms {
        let platform_name = query_platform_string(driver, platform, CL_PLATFORM_NAME);
        let platform_vendor = query_platform_string(driver, platform, CL_PLATFORM_VENDOR);
        let platform_version = query_platform_string(driver, platform, CL_PLATFORM_VERSION);

        let mut num_devices: cl_uint = 0;
        let rc = unsafe {
            (driver.cl_get_device_ids)(
                platform,
                CL_DEVICE_TYPE_ALL,
                0,
                std::ptr::null_mut(),
                &mut num_devices,
            )
        };
        if rc != CL_SUCCESS || num_devices == 0 {
            continue;
        }
        let mut devices = vec![std::ptr::null_mut(); num_devices as usize];
        let rc = unsafe {
            (driver.cl_get_device_ids)(
                platform,
                CL_DEVICE_TYPE_ALL,
                num_devices,
                devices.as_mut_ptr(),
                &mut num_devices,
            )
        };
        if rc != CL_SUCCESS {
            continue;
        }

        for &device in &devices {
            let mut dev_type: cl_device_type = 0;
            let _ = unsafe {
                (driver.cl_get_device_info)(
                    device,
                    CL_DEVICE_TYPE,
                    std::mem::size_of::<cl_device_type>(),
                    &mut dev_type as *mut cl_device_type as *mut c_void,
                    std::ptr::null_mut(),
                )
            };
            let is_gpu = (dev_type & CL_DEVICE_TYPE_GPU) != 0;

            let device_name = query_device_string(driver, device, CL_DEVICE_NAME);
            let device_vendor = query_device_string(driver, device, CL_DEVICE_VENDOR);
            let device_version = query_device_string(driver, device, CL_DEVICE_VERSION);
            let il_version = query_device_string(driver, device, CL_DEVICE_IL_VERSION);

            let mut max_cu: cl_uint = 0;
            let _ = unsafe {
                (driver.cl_get_device_info)(
                    device,
                    CL_DEVICE_MAX_COMPUTE_UNITS,
                    std::mem::size_of::<cl_uint>(),
                    &mut max_cu as *mut cl_uint as *mut c_void,
                    std::ptr::null_mut(),
                )
            };

            let mut max_wg: usize = 0;
            let _ = unsafe {
                (driver.cl_get_device_info)(
                    device,
                    CL_DEVICE_MAX_WORK_GROUP_SIZE,
                    std::mem::size_of::<usize>(),
                    &mut max_wg as *mut usize as *mut c_void,
                    std::ptr::null_mut(),
                )
            };

            let is_ocl_2_1_plus = is_opencl_2_1_or_higher(&device_version);
            let supports_spirv = driver_has_il
                && (il_version.to_ascii_uppercase().contains("SPIR-V") || is_ocl_2_1_plus);

            let score = match (is_gpu, supports_spirv) {
                (true, true) => 3,
                (true, false) => 2,
                (false, true) => 1,
                (false, false) => 0,
            };

            results.push(RankedDevice {
                platform,
                device,
                info: OpenClDeviceInfo {
                    platform_name: platform_name.clone(),
                    platform_vendor: platform_vendor.clone(),
                    platform_version: platform_version.clone(),
                    device_name,
                    device_vendor,
                    device_version,
                    il_version,
                    is_gpu,
                    supports_spirv,
                    max_compute_units: max_cu,
                    max_work_group_size: max_wg,
                },
                score,
            });
        }
    }

    // Highest priority first (GPU + SPIR-V > GPU > Non-GPU + SPIR-V > other).
    results.sort_by(|a, b| b.score.cmp(&a.score));
    Ok(results)
}

/// Parse OpenCL version strings like `"OpenCL 2.1 ..."` or `"OpenCL 3.0 ..."`.
pub fn is_opencl_2_1_or_higher(version: &str) -> bool {
    let trimmed = version.trim();
    let rest = trimmed
        .strip_prefix("OpenCL")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let token = rest.split_whitespace().next().unwrap_or("");
    let mut parts = token.split('.');
    let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor) >= (2, 1)
}

fn query_platform_string(
    driver: &OpenClDriver,
    platform: cl_platform_id,
    param: cl_platform_info,
) -> String {
    let mut size: usize = 0;
    let rc = unsafe {
        (driver.cl_get_platform_info)(platform, param, 0, std::ptr::null_mut(), &mut size)
    };
    if rc != CL_SUCCESS || size == 0 {
        return String::new();
    }
    let mut buf = vec![0u8; size];
    let rc = unsafe {
        (driver.cl_get_platform_info)(
            platform,
            param,
            size,
            buf.as_mut_ptr() as *mut c_void,
            std::ptr::null_mut(),
        )
    };
    if rc != CL_SUCCESS {
        return String::new();
    }
    c_bytes_to_string(&buf)
}

fn query_device_string(
    driver: &OpenClDriver,
    device: cl_device_id,
    param: cl_device_info,
) -> String {
    let mut size: usize = 0;
    let rc = unsafe {
        (driver.cl_get_device_info)(device, param, 0, std::ptr::null_mut(), &mut size)
    };
    if rc != CL_SUCCESS || size == 0 {
        return String::new();
    }
    let mut buf = vec![0u8; size];
    let rc = unsafe {
        (driver.cl_get_device_info)(
            device,
            param,
            size,
            buf.as_mut_ptr() as *mut c_void,
            std::ptr::null_mut(),
        )
    };
    if rc != CL_SUCCESS {
        return String::new();
    }
    c_bytes_to_string(&buf)
}

fn build_opencl_program(
    driver: &OpenClDriver,
    program: cl_program,
    device: cl_device_id,
) -> Result<(), GpuError> {
    let rc = unsafe {
        (driver.cl_build_program)(
            program,
            1,
            &device,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if rc == CL_SUCCESS {
        return Ok(());
    }

    let mut log_size: usize = 0;
    let _ = unsafe {
        (driver.cl_get_program_build_info)(
            program,
            device,
            CL_PROGRAM_BUILD_LOG,
            0,
            std::ptr::null_mut(),
            &mut log_size,
        )
    };
    let build_log = if log_size > 1 {
        let mut buf = vec![0u8; log_size];
        let _ = unsafe {
            (driver.cl_get_program_build_info)(
                program,
                device,
                CL_PROGRAM_BUILD_LOG,
                log_size,
                buf.as_mut_ptr() as *mut c_void,
                std::ptr::null_mut(),
            )
        };
        c_bytes_to_string(&buf)
    } else {
        String::new()
    };

    let detail = if build_log.trim().is_empty() {
        format!("{} ({rc})", ffi::cl_error_str(rc))
    } else {
        format!("{} ({rc}); build log: {}", ffi::cl_error_str(rc), build_log.trim())
    };
    Err(GpuError::ModuleLoadFailed(format!(
        "clBuildProgram failed: {detail}"
    )))
}

fn c_bytes_to_string(buf: &[u8]) -> String {
    CStr::from_bytes_until_nul(buf)
        .map(|c| c.to_string_lossy().into_owned())
        .unwrap_or_else(|_| String::from_utf8_lossy(buf).trim_end_matches('\0').to_string())
}
