//! High-level PTX kernel launcher with real CUDA Driver execution and CPU fallback.

use std::ffi::c_void;

use crate::cuda_runtime::CudaRuntime;
use crate::error::GpuError;
use crate::ffi::CuStream;
pub use crate::runtime::LaunchConfig;

/// Convenience launcher for a named PTX kernel.
pub struct KernelLauncher {
    /// PTX source text.
    pub ptx_source: String,
    /// Kernel entry-point symbol name.
    pub kernel_name: String,
}

impl KernelLauncher {
    /// Create a launcher from PTX text and kernel entry-point name.
    pub fn from_ptx(ptx: &str, kernel_name: &str) -> Self {
        Self {
            ptx_source: ptx.to_string(),
            kernel_name: kernel_name.to_string(),
        }
    }

    /// Load and launch the kernel on a `CudaRuntime` using a caller-provided `CUstream`
    /// without forcing `cuCtxSynchronize()`.
    pub fn launch_on_stream(
        &self,
        runtime: &CudaRuntime,
        config: LaunchConfig,
        stream: CuStream,
        args: &[u64],
    ) -> Result<(), GpuError> {
        let module = runtime.load_ptx(self.ptx_source.as_bytes())?;
        let func = module.get_function(&self.kernel_name)?;
        let mut arg_values: Vec<u64> = args.to_vec();
        let mut param_ptrs: Vec<*mut c_void> = arg_values
            .iter_mut()
            .map(|v| v as *mut u64 as *mut c_void)
            .collect();
        runtime.launch_on_stream(&func, config, stream, &mut param_ptrs)
    }

    /// Load and launch the kernel on the default CUDA device (returns a clear error if CUDA is unavailable).
    pub fn launch(&self, config: LaunchConfig, args: &[u64]) -> Result<(), String> {
        let runtime = CudaRuntime::new();
        self.launch_on_stream(&runtime, config, std::ptr::null_mut(), args)
            .map_err(Into::into)
    }

    /// CPU fallback execution helper for simulating 1D kernels in host-only environments.
    pub fn launch_cpu_fallback<F>(&self, config: LaunchConfig, mut executor: F)
    where
        F: FnMut(usize, usize), // (global_thread_id, block_id)
    {
        let total_threads = config.grid.0 * config.block.0;
        for tid in 0..total_threads {
            let block_id = tid / config.block.0;
            executor(tid, block_id);
        }
    }
}
