//! Backend-agnostic GPU runtime abstraction layer.
//!
//! Provides `LaunchConfig`, `GpuRuntime`, and automatic backend detection across
//! NVIDIA CUDA and vendor-neutral OpenCL 2.1+ runtimes.

use std::ffi::c_void;

use crate::error::GpuError;

/// Kernel launch grid/block configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchConfig {
    /// Grid dimensions `(x, y, z)` in blocks.
    pub grid: (usize, usize, usize),
    /// Block (work-group) dimensions `(x, y, z)` in threads.
    pub block: (usize, usize, usize),
    /// Dynamic shared/local memory in bytes.
    pub shared_mem: usize,
}

impl LaunchConfig {
    /// 1D launch configuration `(grid, 1, 1)` x `(block, 1, 1)`.
    pub fn new(grid: usize, block: usize) -> Self {
        Self {
            grid: (grid, 1, 1),
            block: (block, 1, 1),
            shared_mem: 0,
        }
    }

    /// 2D launch configuration `(grid.0, grid.1, 1)` x `(block.0, block.1, 1)`.
    pub fn new_2d(grid: (usize, usize), block: (usize, usize)) -> Self {
        Self {
            grid: (grid.0, grid.1, 1),
            block: (block.0, block.1, 1),
            shared_mem: 0,
        }
    }

    /// 3D launch configuration.
    pub fn new_3d(grid: (usize, usize, usize), block: (usize, usize, usize)) -> Self {
        Self {
            grid,
            block,
            shared_mem: 0,
        }
    }

    /// Set dynamic shared memory size in bytes.
    pub fn with_shared_mem(mut self, bytes: usize) -> Self {
        self.shared_mem = bytes;
        self
    }

    /// Total number of launched GPU threads.
    pub fn total_threads(&self) -> usize {
        self.grid.0
            * self.grid.1
            * self.grid.2
            * self.block.0
            * self.block.1
            * self.block.2
    }

    /// Validate that all grid and block dimensions are non-zero and fit in 32-bit driver fields.
    pub fn validate(&self) -> Result<(), GpuError> {
        if self.grid.0 == 0 || self.grid.1 == 0 || self.grid.2 == 0 {
            return Err(GpuError::InvalidArgument(format!(
                "grid dimensions must be non-zero, got {:?}",
                self.grid
            )));
        }
        if self.block.0 == 0 || self.block.1 == 0 || self.block.2 == 0 {
            return Err(GpuError::InvalidArgument(format!(
                "block dimensions must be non-zero, got {:?}",
                self.block
            )));
        }
        let max_u32 = u32::MAX as usize;
        if self.grid.0 > max_u32
            || self.grid.1 > max_u32
            || self.grid.2 > max_u32
            || self.block.0 > max_u32
            || self.block.1 > max_u32
            || self.block.2 > max_u32
            || self.shared_mem > max_u32
        {
            return Err(GpuError::InvalidArgument(
                "launch configuration exceeds 32-bit driver limits".to_string(),
            ));
        }
        Ok(())
    }
}

/// Raw opaque handle for a loaded GPU module or kernel function.
pub type ModuleHandle = *mut c_void;

/// Backend-agnostic GPU runtime interface implemented by `CudaRuntime` and `OpenClRuntime`.
pub trait GpuRuntime: Send + Sync {
    /// Backend name: `"cuda"` or `"opencl"`.
    fn backend_name(&self) -> &str;

    /// Initialize the runtime and acquire device/context resources.
    fn init(&self) -> Result<(), String>;

    /// Check whether this backend has a working driver and device available.
    fn is_available(&self) -> bool;

    /// Allocate `nbytes` of device memory, returning an opaque device address / handle.
    fn alloc(&self, nbytes: usize) -> Result<u64, String>;

    /// Free device memory previously allocated by `alloc`.
    fn free(&self, ptr: u64) -> Result<(), String>;

    /// Host -> Device copy.
    fn h2d(&self, dst: u64, src: *const u8, nbytes: usize) -> Result<(), String>;

    /// Device -> Host copy.
    fn d2h(&self, dst: *mut u8, src: u64, nbytes: usize) -> Result<(), String>;

    /// Load a compiled module:
    /// - CUDA: PTX UTF-8 text or CUBIN/fatbin bytes
    /// - OpenCL: SPIR-V binary bytes (magic `0x07230203`) or OpenCL C source text
    fn load_module(&self, data: &[u8]) -> Result<ModuleHandle, String>;

    /// Resolve a named kernel entry point from a loaded module.
    fn get_kernel(&self, module: &ModuleHandle, name: &str) -> Result<ModuleHandle, String>;

    /// Launch a kernel asynchronously with 64-bit scalar/pointer arguments.
    fn launch(
        &self,
        kernel: &ModuleHandle,
        config: LaunchConfig,
        args: &[u64],
    ) -> Result<(), String>;

    /// Synchronize pending operations on the runtime's default context/queue.
    fn synchronize(&self) -> Result<(), String>;
}

/// Detect all GPU backends available on the current machine (order: CUDA, then OpenCL).
pub fn detect_available_backends() -> Vec<&'static str> {
    let mut backends = Vec::new();

    if crate::ffi::is_cuda_available() {
        backends.push("cuda");
    }

    if crate::opencl::ffi::is_opencl_available() {
        backends.push("opencl");
    }

    backends
}

/// Select the preferred available GPU backend, or `None` if no GPU driver/device is found.
pub fn auto_select_backend() -> Option<&'static str> {
    detect_available_backends().first().copied()
}
