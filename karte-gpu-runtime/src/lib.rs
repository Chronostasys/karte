//! # karte-gpu-runtime — Production Pure-Rust + C ABI GPU Runtime
//!
//! Dynamic multi-backend GPU runtime supporting:
//! - **NVIDIA CUDA** via dynamic Driver API loading (`libcuda.so.1` / `nvcuda.dll`) — zero
//!   compile-time CUDA SDK / `nvcc` dependency.
//! - **Vendor-neutral OpenCL 2.1+** via dynamic ICD loading (`libOpenCL.so.1` / `OpenCL.dll`),
//!   preferring GPU devices with SPIR-V (`clCreateProgramWithIL`) support.
//! - **External-stream zero-sync launches**: accepts caller-owned `CUstream` / `cl_command_queue`
//!   with zero forced `cuCtxSynchronize()` / `clFinish()`.
//! - **Non-hijacking CUDA context policy**: preserves active caller contexts via `cuCtxGetCurrent`.
//! - **RAII resource management** (`CudaBuffer`, `CudaModule`, `OpenClBuffer`, `OpenClProgram`,
//!   `OpenClKernel`) with zero GPU handle leaks.
//! - **Content-addressed `ModuleCache`** (in-memory LRU + optional atomic disk cache).
//! - **Stable C99 ABI** (`c_api` + `include/karte_gpu.h`) with zero Python dependency.

pub mod c_api;
pub mod cache;
pub mod cpu_executor;
pub mod cuda_runtime;
pub mod dynlib;
pub mod error;
pub mod ffi;
pub mod launcher;
pub mod opencl;
pub mod runtime;
pub mod tensor;

pub use cache::{BackendKind, CacheStats, ModuleCache, ModuleCacheKey, ModuleFormat};
pub use cpu_executor::{execute_kernel_on_cpu, CpuExecutor};
pub use cuda_runtime::{CudaBuffer, CudaDeviceInfo, CudaFunction, CudaModule, CudaRuntime};
pub use error::GpuError;
pub use launcher::KernelLauncher;
pub use opencl::{OpenClBuffer, OpenClDeviceInfo, OpenClKernel, OpenClProgram, OpenClRuntime};
pub use runtime::{
    auto_select_backend, detect_available_backends, GpuRuntime, LaunchConfig, ModuleHandle,
};
pub use tensor::{CpuTensor, GpuTensor};
