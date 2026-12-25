//! Unified error types for `karte-gpu-runtime`.

use std::fmt;

/// Error type returned by pure-Rust GPU runtime operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuError {
    /// No supported GPU backend (CUDA or OpenCL) is available on this system.
    NoBackend,
    /// Dynamic GPU driver library could not be loaded.
    DriverNotFound(String),
    /// A required symbol was missing from the loaded driver library.
    SymbolNotFound(String),
    /// Caller supplied an invalid argument (e.g. zero grid/block dim, bad UTF-8).
    InvalidArgument(String),
    /// Caller supplied a null pointer where a non-null pointer was required.
    NullPointer(&'static str),
    /// Runtime has not been initialized yet.
    NotInitialized,
    /// CUDA Driver API returned a non-zero `CUresult`.
    CudaError {
        code: i32,
        name: String,
        message: String,
    },
    /// OpenCL API returned a non-zero `cl_int`.
    OpenClError {
        code: i32,
        name: String,
        message: String,
    },
    /// Failed to load or compile a GPU module (PTX / SPIR-V / OpenCL C).
    ModuleLoadFailed(String),
    /// Requested kernel entry point was not found in the loaded module.
    KernelNotFound(String),
    /// Kernel launch failed.
    LaunchFailed(String),
    /// Device memory allocation or deallocation failed.
    AllocFailed(String),
    /// Host <-> Device memory transfer failed.
    MemoryCopyFailed(String),
    /// Stream or device synchronization failed.
    SyncFailed(String),
    /// Requested operation or format is not supported by the active backend.
    Unsupported(String),
    /// Unexpected internal runtime error.
    Internal(String),
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GpuError::NoBackend => write!(f, "no supported GPU backend available"),
            GpuError::DriverNotFound(msg) => write!(f, "GPU driver not found: {msg}"),
            GpuError::SymbolNotFound(sym) => write!(f, "missing GPU driver symbol: {sym}"),
            GpuError::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            GpuError::NullPointer(param) => write!(f, "null pointer argument: {param}"),
            GpuError::NotInitialized => write!(f, "GPU runtime is not initialized"),
            GpuError::CudaError {
                code,
                name,
                message,
            } => {
                if message.is_empty() {
                    write!(f, "CUDA error {code} ({name})")
                } else {
                    write!(f, "CUDA error {code} ({name}): {message}")
                }
            }
            GpuError::OpenClError {
                code,
                name,
                message,
            } => {
                if message.is_empty() {
                    write!(f, "OpenCL error {code} ({name})")
                } else {
                    write!(f, "OpenCL error {code} ({name}): {message}")
                }
            }
            GpuError::ModuleLoadFailed(msg) => write!(f, "module load failed: {msg}"),
            GpuError::KernelNotFound(msg) => write!(f, "kernel not found: {msg}"),
            GpuError::LaunchFailed(msg) => write!(f, "kernel launch failed: {msg}"),
            GpuError::AllocFailed(msg) => write!(f, "device allocation failed: {msg}"),
            GpuError::MemoryCopyFailed(msg) => write!(f, "device memory copy failed: {msg}"),
            GpuError::SyncFailed(msg) => write!(f, "GPU synchronization failed: {msg}"),
            GpuError::Unsupported(msg) => write!(f, "unsupported operation: {msg}"),
            GpuError::Internal(msg) => write!(f, "internal GPU runtime error: {msg}"),
        }
    }
}

impl std::error::Error for GpuError {}

impl From<GpuError> for String {
    fn from(err: GpuError) -> Self {
        err.to_string()
    }
}
