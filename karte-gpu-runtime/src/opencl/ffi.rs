//! Real dynamic OpenCL FFI bindings (zero compile-time OpenCL SDK dependency).
//!
//! Dynamically loads the vendor-neutral OpenCL ICD loader (`libOpenCL.so.1` / `OpenCL.dll` /
//! `libOpenCL.dylib`) and resolves OpenCL 1.2 + OpenCL 2.0/2.1 (`clCreateCommandQueueWithProperties`,
//! `clCreateProgramWithIL`) entry points via `DynLib`.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_int, c_void};
use std::sync::{Arc, OnceLock};

use crate::dynlib::DynLib;
use crate::error::GpuError;

// ---- OpenCL primitive types ----

pub type cl_int = c_int;
pub type cl_uint = u32;
pub type cl_ulong = u64;
pub type cl_bool = cl_uint;
pub type cl_bitfield = cl_ulong;
pub type cl_device_type = cl_bitfield;
pub type cl_mem_flags = cl_bitfield;
pub type cl_command_queue_properties = cl_bitfield;
pub type cl_queue_properties = cl_ulong;
pub type cl_context_properties = isize;
pub type cl_platform_info = cl_uint;
pub type cl_device_info = cl_uint;
pub type cl_program_info = cl_uint;
pub type cl_program_build_info = cl_uint;

pub type cl_platform_id = *mut c_void;
pub type cl_device_id = *mut c_void;
pub type cl_context = *mut c_void;
pub type cl_command_queue = *mut c_void;
pub type cl_program = *mut c_void;
pub type cl_kernel = *mut c_void;
pub type cl_mem = *mut c_void;
pub type cl_event = *mut c_void;

// ---- OpenCL booleans ----

pub const CL_FALSE: cl_bool = 0;
pub const CL_TRUE: cl_bool = 1;

// ---- OpenCL error codes ----

pub const CL_SUCCESS: cl_int = 0;
pub const CL_DEVICE_NOT_FOUND: cl_int = -1;
pub const CL_DEVICE_NOT_AVAILABLE: cl_int = -2;
pub const CL_COMPILER_NOT_AVAILABLE: cl_int = -3;
pub const CL_MEM_OBJECT_ALLOCATION_FAILURE: cl_int = -4;
pub const CL_OUT_OF_RESOURCES: cl_int = -5;
pub const CL_OUT_OF_HOST_MEMORY: cl_int = -6;
pub const CL_BUILD_PROGRAM_FAILURE: cl_int = -11;
pub const CL_INVALID_VALUE: cl_int = -30;
pub const CL_INVALID_DEVICE_TYPE: cl_int = -31;
pub const CL_INVALID_PLATFORM: cl_int = -32;
pub const CL_INVALID_DEVICE: cl_int = -33;
pub const CL_INVALID_CONTEXT: cl_int = -34;
pub const CL_INVALID_QUEUE_PROPERTIES: cl_int = -35;
pub const CL_INVALID_COMMAND_QUEUE: cl_int = -36;
pub const CL_INVALID_HOST_PTR: cl_int = -37;
pub const CL_INVALID_MEM_OBJECT: cl_int = -38;
pub const CL_INVALID_BINARY: cl_int = -42;
pub const CL_INVALID_BUILD_OPTIONS: cl_int = -43;
pub const CL_INVALID_PROGRAM: cl_int = -44;
pub const CL_INVALID_PROGRAM_EXECUTABLE: cl_int = -45;
pub const CL_INVALID_KERNEL_NAME: cl_int = -46;
pub const CL_INVALID_KERNEL: cl_int = -48;
pub const CL_INVALID_ARG_INDEX: cl_int = -49;
pub const CL_INVALID_ARG_VALUE: cl_int = -50;
pub const CL_INVALID_ARG_SIZE: cl_int = -51;
pub const CL_INVALID_KERNEL_ARGS: cl_int = -52;
pub const CL_INVALID_WORK_DIMENSION: cl_int = -53;
pub const CL_INVALID_WORK_GROUP_SIZE: cl_int = -54;
pub const CL_INVALID_GLOBAL_WORK_SIZE: cl_int = -63;

// ---- Device types ----

pub const CL_DEVICE_TYPE_DEFAULT: cl_device_type = 1 << 0;
pub const CL_DEVICE_TYPE_CPU: cl_device_type = 1 << 1;
pub const CL_DEVICE_TYPE_GPU: cl_device_type = 1 << 2;
pub const CL_DEVICE_TYPE_ACCELERATOR: cl_device_type = 1 << 3;
pub const CL_DEVICE_TYPE_ALL: cl_device_type = 0xFFFF_FFFF;

// ---- Memory flags ----

pub const CL_MEM_READ_WRITE: cl_mem_flags = 1 << 0;
pub const CL_MEM_WRITE_ONLY: cl_mem_flags = 1 << 1;
pub const CL_MEM_READ_ONLY: cl_mem_flags = 1 << 2;
pub const CL_MEM_COPY_HOST_PTR: cl_mem_flags = 1 << 5;

// ---- Platform info queries ----

pub const CL_PLATFORM_NAME: cl_platform_info = 0x0902;
pub const CL_PLATFORM_VENDOR: cl_platform_info = 0x0903;
pub const CL_PLATFORM_VERSION: cl_platform_info = 0x0901;

// ---- Device info queries ----

pub const CL_DEVICE_TYPE: cl_device_info = 0x1000;
pub const CL_DEVICE_MAX_COMPUTE_UNITS: cl_device_info = 0x1002;
pub const CL_DEVICE_MAX_WORK_GROUP_SIZE: cl_device_info = 0x1004;
pub const CL_DEVICE_GLOBAL_MEM_SIZE: cl_device_info = 0x1010;
pub const CL_DEVICE_NAME: cl_device_info = 0x102B;
pub const CL_DEVICE_VENDOR: cl_device_info = 0x102C;
pub const CL_DEVICE_VERSION: cl_device_info = 0x102F;
pub const CL_DEVICE_IL_VERSION: cl_device_info = 0x105B;

// ---- Program build info ----

pub const CL_PROGRAM_BUILD_STATUS: cl_program_build_info = 0x1181;
pub const CL_PROGRAM_BUILD_LOG: cl_program_build_info = 0x1183;

pub const CL_BUILD_SUCCESS: cl_int = 0;
pub const CL_BUILD_ERROR: cl_int = -2;

// ---- Context & Queue properties ----

pub const CL_CONTEXT_PLATFORM: cl_context_properties = 0x1084;
pub const CL_QUEUE_PROPERTIES: cl_queue_properties = 0x1093;
pub const CL_QUEUE_NONE: u64 = 0;

// ---- OpenCL C API function pointer types ----

pub type FnClGetPlatformIDs = unsafe extern "system" fn(
    num_entries: cl_uint,
    platforms: *mut cl_platform_id,
    num_platforms: *mut cl_uint,
) -> cl_int;

pub type FnClGetPlatformInfo = unsafe extern "system" fn(
    platform: cl_platform_id,
    param_name: cl_platform_info,
    param_value_size: usize,
    param_value: *mut c_void,
    param_value_size_ret: *mut usize,
) -> cl_int;

pub type FnClGetDeviceIDs = unsafe extern "system" fn(
    platform: cl_platform_id,
    device_type: cl_device_type,
    num_entries: cl_uint,
    devices: *mut cl_device_id,
    num_devices: *mut cl_uint,
) -> cl_int;

pub type FnClGetDeviceInfo = unsafe extern "system" fn(
    device: cl_device_id,
    param_name: cl_device_info,
    param_value_size: usize,
    param_value: *mut c_void,
    param_value_size_ret: *mut usize,
) -> cl_int;

pub type FnClCreateContext = unsafe extern "system" fn(
    properties: *const cl_context_properties,
    num_devices: cl_uint,
    devices: *const cl_device_id,
    pfn_notify: *const c_void,
    user_data: *mut c_void,
    errcode_ret: *mut cl_int,
) -> cl_context;

pub type FnClReleaseContext = unsafe extern "system" fn(context: cl_context) -> cl_int;

pub type FnClCreateCommandQueueWithProperties = unsafe extern "system" fn(
    context: cl_context,
    device: cl_device_id,
    properties: *const cl_queue_properties,
    errcode_ret: *mut cl_int,
) -> cl_command_queue;

pub type FnClCreateCommandQueue = unsafe extern "system" fn(
    context: cl_context,
    device: cl_device_id,
    properties: cl_command_queue_properties,
    errcode_ret: *mut cl_int,
) -> cl_command_queue;

pub type FnClReleaseCommandQueue =
    unsafe extern "system" fn(command_queue: cl_command_queue) -> cl_int;

pub type FnClCreateBuffer = unsafe extern "system" fn(
    context: cl_context,
    flags: cl_mem_flags,
    size: usize,
    host_ptr: *mut c_void,
    errcode_ret: *mut cl_int,
) -> cl_mem;

pub type FnClReleaseMemObject = unsafe extern "system" fn(memobj: cl_mem) -> cl_int;

pub type FnClEnqueueWriteBuffer = unsafe extern "system" fn(
    command_queue: cl_command_queue,
    buffer: cl_mem,
    blocking_write: cl_bool,
    offset: usize,
    size: usize,
    ptr: *const c_void,
    num_events_in_wait_list: cl_uint,
    event_wait_list: *const cl_event,
    event: *mut cl_event,
) -> cl_int;

pub type FnClEnqueueReadBuffer = unsafe extern "system" fn(
    command_queue: cl_command_queue,
    buffer: cl_mem,
    blocking_read: cl_bool,
    offset: usize,
    size: usize,
    ptr: *mut c_void,
    num_events_in_wait_list: cl_uint,
    event_wait_list: *const cl_event,
    event: *mut cl_event,
) -> cl_int;

pub type FnClCreateProgramWithIL = unsafe extern "system" fn(
    context: cl_context,
    il: *const c_void,
    length: usize,
    errcode_ret: *mut cl_int,
) -> cl_program;

pub type FnClCreateProgramWithSource = unsafe extern "system" fn(
    context: cl_context,
    count: cl_uint,
    strings: *const *const c_char,
    lengths: *const usize,
    errcode_ret: *mut cl_int,
) -> cl_program;

pub type FnClBuildProgram = unsafe extern "system" fn(
    program: cl_program,
    num_devices: cl_uint,
    device_list: *const cl_device_id,
    options: *const c_char,
    pfn_notify: *const c_void,
    user_data: *mut c_void,
) -> cl_int;

pub type FnClGetProgramBuildInfo = unsafe extern "system" fn(
    program: cl_program,
    device: cl_device_id,
    param_name: cl_program_build_info,
    param_value_size: usize,
    param_value: *mut c_void,
    param_value_size_ret: *mut usize,
) -> cl_int;

pub type FnClReleaseProgram = unsafe extern "system" fn(program: cl_program) -> cl_int;

pub type FnClCreateKernel = unsafe extern "system" fn(
    program: cl_program,
    kernel_name: *const c_char,
    errcode_ret: *mut cl_int,
) -> cl_kernel;

pub type FnClReleaseKernel = unsafe extern "system" fn(kernel: cl_kernel) -> cl_int;

pub type FnClSetKernelArg = unsafe extern "system" fn(
    kernel: cl_kernel,
    arg_index: cl_uint,
    arg_size: usize,
    arg_value: *const c_void,
) -> cl_int;

pub type FnClEnqueueNDRangeKernel = unsafe extern "system" fn(
    command_queue: cl_command_queue,
    kernel: cl_kernel,
    work_dim: cl_uint,
    global_work_offset: *const usize,
    global_work_size: *const usize,
    local_work_size: *const usize,
    num_events_in_wait_list: cl_uint,
    event_wait_list: *const cl_event,
    event: *mut cl_event,
) -> cl_int;

pub type FnClFinish = unsafe extern "system" fn(command_queue: cl_command_queue) -> cl_int;
pub type FnClFlush = unsafe extern "system" fn(command_queue: cl_command_queue) -> cl_int;

/// Vendor-neutral OpenCL ICD loader library candidates.
///
/// Never hardcodes any specific vendor implementation such as Mesa `rusticl`.
pub fn opencl_library_candidates() -> &'static [&'static str] {
    #[cfg(target_os = "linux")]
    {
        &[
            "libOpenCL.so.1",
            "libOpenCL.so",
            "/usr/lib/x86_64-linux-gnu/libOpenCL.so.1",
            "/usr/lib/aarch64-linux-gnu/libOpenCL.so.1",
            "/usr/lib64/libOpenCL.so.1",
            "/opt/rocm/opencl/lib/libOpenCL.so",
        ]
    }
    #[cfg(target_os = "windows")]
    {
        &["OpenCL.dll"]
    }
    #[cfg(target_os = "macos")]
    {
        // Only load an OpenCL 2.1+ ICD loader (`libOpenCL.dylib`) if installed;
        // Apple's deprecated system OpenCL.framework only supports OpenCL 1.2 (no SPIR-V IL).
        &["libOpenCL.dylib"]
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        &["libOpenCL.so.1", "libOpenCL.so"]
    }
}

/// Dynamically resolved OpenCL API dispatch table.
pub struct OpenClDriver {
    _lib: DynLib,
    pub cl_get_platform_ids: FnClGetPlatformIDs,
    pub cl_get_platform_info: FnClGetPlatformInfo,
    pub cl_get_device_ids: FnClGetDeviceIDs,
    pub cl_get_device_info: FnClGetDeviceInfo,
    pub cl_create_context: FnClCreateContext,
    pub cl_release_context: FnClReleaseContext,
    pub cl_create_command_queue_with_properties: Option<FnClCreateCommandQueueWithProperties>,
    pub cl_create_command_queue: Option<FnClCreateCommandQueue>,
    pub cl_release_command_queue: FnClReleaseCommandQueue,
    pub cl_create_buffer: FnClCreateBuffer,
    pub cl_release_mem_object: FnClReleaseMemObject,
    pub cl_enqueue_write_buffer: FnClEnqueueWriteBuffer,
    pub cl_enqueue_read_buffer: FnClEnqueueReadBuffer,
    pub cl_create_program_with_il: Option<FnClCreateProgramWithIL>,
    pub cl_create_program_with_source: FnClCreateProgramWithSource,
    pub cl_build_program: FnClBuildProgram,
    pub cl_get_program_build_info: FnClGetProgramBuildInfo,
    pub cl_release_program: FnClReleaseProgram,
    pub cl_create_kernel: FnClCreateKernel,
    pub cl_release_kernel: FnClReleaseKernel,
    pub cl_set_kernel_arg: FnClSetKernelArg,
    pub cl_enqueue_ndrange_kernel: FnClEnqueueNDRangeKernel,
    pub cl_finish: FnClFinish,
    pub cl_flush: FnClFlush,
}

unsafe impl Send for OpenClDriver {}
unsafe impl Sync for OpenClDriver {}

impl OpenClDriver {
    /// Load the OpenCL ICD loader and resolve all OpenCL entry points.
    pub fn load() -> Result<Self, GpuError> {
        let lib = DynLib::open_first(opencl_library_candidates())?;
        Self::from_lib(lib)
    }

    /// Resolve OpenCL entry points from an already-opened `DynLib`.
    pub fn from_lib(lib: DynLib) -> Result<Self, GpuError> {
        unsafe {
            let cl_get_platform_ids = lib.get_symbol("clGetPlatformIDs")?;
            let cl_get_platform_info = lib.get_symbol("clGetPlatformInfo")?;
            let cl_get_device_ids = lib.get_symbol("clGetDeviceIDs")?;
            let cl_get_device_info = lib.get_symbol("clGetDeviceInfo")?;
            let cl_create_context = lib.get_symbol("clCreateContext")?;
            let cl_release_context = lib.get_symbol("clReleaseContext")?;
            let cl_create_command_queue_with_properties =
                lib.get_symbol("clCreateCommandQueueWithProperties").ok();
            let cl_create_command_queue = lib.get_symbol("clCreateCommandQueue").ok();
            if cl_create_command_queue_with_properties.is_none()
                && cl_create_command_queue.is_none()
            {
                return Err(GpuError::SymbolNotFound(
                    "clCreateCommandQueueWithProperties / clCreateCommandQueue".to_string(),
                ));
            }
            let cl_release_command_queue = lib.get_symbol("clReleaseCommandQueue")?;
            let cl_create_buffer = lib.get_symbol("clCreateBuffer")?;
            let cl_release_mem_object = lib.get_symbol("clReleaseMemObject")?;
            let cl_enqueue_write_buffer = lib.get_symbol("clEnqueueWriteBuffer")?;
            let cl_enqueue_read_buffer = lib.get_symbol("clEnqueueReadBuffer")?;
            let cl_create_program_with_il = lib.get_symbol("clCreateProgramWithIL").ok();
            let cl_create_program_with_source = lib.get_symbol("clCreateProgramWithSource")?;
            let cl_build_program = lib.get_symbol("clBuildProgram")?;
            let cl_get_program_build_info = lib.get_symbol("clGetProgramBuildInfo")?;
            let cl_release_program = lib.get_symbol("clReleaseProgram")?;
            let cl_create_kernel = lib.get_symbol("clCreateKernel")?;
            let cl_release_kernel = lib.get_symbol("clReleaseKernel")?;
            let cl_set_kernel_arg = lib.get_symbol("clSetKernelArg")?;
            let cl_enqueue_ndrange_kernel = lib.get_symbol("clEnqueueNDRangeKernel")?;
            let cl_finish = lib.get_symbol("clFinish")?;
            let cl_flush = lib.get_symbol("clFlush")?;

            Ok(Self {
                _lib: lib,
                cl_get_platform_ids,
                cl_get_platform_info,
                cl_get_device_ids,
                cl_get_device_info,
                cl_create_context,
                cl_release_context,
                cl_create_command_queue_with_properties,
                cl_create_command_queue,
                cl_release_command_queue,
                cl_create_buffer,
                cl_release_mem_object,
                cl_enqueue_write_buffer,
                cl_enqueue_read_buffer,
                cl_create_program_with_il,
                cl_create_program_with_source,
                cl_build_program,
                cl_get_program_build_info,
                cl_release_program,
                cl_create_kernel,
                cl_release_kernel,
                cl_set_kernel_arg,
                cl_enqueue_ndrange_kernel,
                cl_finish,
                cl_flush,
            })
        }
    }

    /// Return the loaded OpenCL library name/path.
    pub fn library_name(&self) -> &str {
        self._lib.loaded_name()
    }

    /// Returns true if the loaded ICD exposes OpenCL 2.1+ `clCreateProgramWithIL`.
    pub fn supports_il(&self) -> bool {
        self.cl_create_program_with_il.is_some()
    }

    /// Convert a non-zero `cl_int` status into `GpuError::OpenClError`.
    pub fn check(&self, err: cl_int, op: &str) -> Result<(), GpuError> {
        if err == CL_SUCCESS {
            Ok(())
        } else {
            Err(GpuError::OpenClError {
                code: err,
                name: cl_error_str(err).to_string(),
                message: op.to_string(),
            })
        }
    }
}

/// Process-wide cached OpenCL driver singleton.
pub fn global_opencl_driver() -> Result<Arc<OpenClDriver>, GpuError> {
    static DRIVER: OnceLock<Result<Arc<OpenClDriver>, GpuError>> = OnceLock::new();
    DRIVER
        .get_or_init(|| OpenClDriver::load().map(Arc::new))
        .clone()
}

/// Backwards-compatible wrapper around `DynLib` for OpenCL library detection.
pub struct OpenClLib {
    lib: DynLib,
}

impl OpenClLib {
    pub fn raw_handle(&self) -> *mut c_void {
        self.lib.raw_handle()
    }
}

/// Attempt to dynamically load an OpenCL library.
pub fn try_init_opencl() -> Option<OpenClLib> {
    DynLib::open_first(opencl_library_candidates())
        .ok()
        .map(|lib| OpenClLib { lib })
}

/// Check whether a working OpenCL driver and at least one OpenCL platform/device exist.
pub fn is_opencl_available() -> bool {
    let Ok(driver) = global_opencl_driver() else {
        return false;
    };
    let mut num_platforms: cl_uint = 0;
    let rc = unsafe { (driver.cl_get_platform_ids)(0, std::ptr::null_mut(), &mut num_platforms) };
    if rc != CL_SUCCESS || num_platforms == 0 {
        return false;
    }
    let mut platforms = vec![std::ptr::null_mut(); num_platforms as usize];
    let rc = unsafe {
        (driver.cl_get_platform_ids)(num_platforms, platforms.as_mut_ptr(), &mut num_platforms)
    };
    if rc != CL_SUCCESS {
        return false;
    }
    for &plat in &platforms {
        let mut num_devs: cl_uint = 0;
        let rc = unsafe {
            (driver.cl_get_device_ids)(plat, CL_DEVICE_TYPE_ALL, 0, std::ptr::null_mut(), &mut num_devs)
        };
        if rc == CL_SUCCESS && num_devs > 0 {
            return true;
        }
    }
    false
}

/// Translate an OpenCL `cl_int` error code into its symbolic name.
pub fn cl_error_str(err: cl_int) -> &'static str {
    match err {
        CL_SUCCESS => "CL_SUCCESS",
        CL_DEVICE_NOT_FOUND => "CL_DEVICE_NOT_FOUND",
        CL_DEVICE_NOT_AVAILABLE => "CL_DEVICE_NOT_AVAILABLE",
        CL_COMPILER_NOT_AVAILABLE => "CL_COMPILER_NOT_AVAILABLE",
        CL_MEM_OBJECT_ALLOCATION_FAILURE => "CL_MEM_OBJECT_ALLOCATION_FAILURE",
        CL_OUT_OF_RESOURCES => "CL_OUT_OF_RESOURCES",
        CL_OUT_OF_HOST_MEMORY => "CL_OUT_OF_HOST_MEMORY",
        CL_BUILD_PROGRAM_FAILURE => "CL_BUILD_PROGRAM_FAILURE",
        CL_INVALID_VALUE => "CL_INVALID_VALUE",
        CL_INVALID_DEVICE_TYPE => "CL_INVALID_DEVICE_TYPE",
        CL_INVALID_PLATFORM => "CL_INVALID_PLATFORM",
        CL_INVALID_DEVICE => "CL_INVALID_DEVICE",
        CL_INVALID_CONTEXT => "CL_INVALID_CONTEXT",
        CL_INVALID_QUEUE_PROPERTIES => "CL_INVALID_QUEUE_PROPERTIES",
        CL_INVALID_COMMAND_QUEUE => "CL_INVALID_COMMAND_QUEUE",
        CL_INVALID_HOST_PTR => "CL_INVALID_HOST_PTR",
        CL_INVALID_MEM_OBJECT => "CL_INVALID_MEM_OBJECT",
        CL_INVALID_BINARY => "CL_INVALID_BINARY",
        CL_INVALID_BUILD_OPTIONS => "CL_INVALID_BUILD_OPTIONS",
        CL_INVALID_PROGRAM => "CL_INVALID_PROGRAM",
        CL_INVALID_PROGRAM_EXECUTABLE => "CL_INVALID_PROGRAM_EXECUTABLE",
        CL_INVALID_KERNEL_NAME => "CL_INVALID_KERNEL_NAME",
        CL_INVALID_KERNEL => "CL_INVALID_KERNEL",
        CL_INVALID_ARG_INDEX => "CL_INVALID_ARG_INDEX",
        CL_INVALID_ARG_VALUE => "CL_INVALID_ARG_VALUE",
        CL_INVALID_ARG_SIZE => "CL_INVALID_ARG_SIZE",
        CL_INVALID_KERNEL_ARGS => "CL_INVALID_KERNEL_ARGS",
        CL_INVALID_WORK_DIMENSION => "CL_INVALID_WORK_DIMENSION",
        CL_INVALID_WORK_GROUP_SIZE => "CL_INVALID_WORK_GROUP_SIZE",
        CL_INVALID_GLOBAL_WORK_SIZE => "CL_INVALID_GLOBAL_WORK_SIZE",
        _ => "CL_UNKNOWN_ERROR",
    }
}
