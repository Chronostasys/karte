//! OpenCL runtime module (vendor-agnostic OpenCL 2.1+ SPIR-V & OpenCL C support).

pub mod ffi;
pub mod runtime;

pub use runtime::{OpenClBuffer, OpenClDeviceInfo, OpenClKernel, OpenClProgram, OpenClRuntime};
