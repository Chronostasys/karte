//! GPU & CPU tensor helpers.
//!
//! `GpuTensor` owns a real RAII `CudaBuffer` (freed automatically via `cuMemFree_v2` on `Drop`),
//! degrading gracefully to `None` when no CUDA GPU is available.

use std::fmt;

use crate::cuda_runtime::{CudaBuffer, CudaRuntime};

/// Multi-dimensional tensor stored in CUDA global device memory with RAII cleanup.
pub struct GpuTensor {
    /// Device virtual address (`CUdeviceptr`).
    pub device_ptr: u64,
    /// Size of each element in bytes.
    pub elem_size: usize,
    /// Tensor dimensions.
    pub shape: Vec<usize>,
    /// Total allocated byte size.
    pub nbytes: usize,
    /// Underlying RAII CUDA allocation (automatically calls `cuMemFree_v2` on Drop).
    buffer: Option<CudaBuffer>,
}

impl fmt::Debug for GpuTensor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpuTensor")
            .field("device_ptr", &self.device_ptr)
            .field("elem_size", &self.elem_size)
            .field("shape", &self.shape)
            .field("nbytes", &self.nbytes)
            .finish()
    }
}

impl GpuTensor {
    /// Allocate a zero-initialized tensor on CUDA device 0.
    /// Returns `None` if `nbytes == 0` or no CUDA GPU is available.
    pub fn zeros(elem_size: usize, shape: &[usize]) -> Option<Self> {
        let nbytes: usize = shape.iter().try_fold(elem_size, |acc, &d| acc.checked_mul(d))?;
        if nbytes == 0 || shape.is_empty() {
            return None;
        }
        let rt = CudaRuntime::new();
        let buffer = rt.alloc_buffer(nbytes).ok()?;
        let zeros = vec![0u8; nbytes];
        buffer.copy_from_host(&zeros).ok()?;
        let device_ptr = buffer.device_ptr();
        Some(Self {
            device_ptr,
            elem_size,
            shape: shape.to_vec(),
            nbytes,
            buffer: Some(buffer),
        })
    }

    /// Allocate a GPU tensor and upload `data` via `cuMemcpyHtoD_v2`.
    pub fn from_host(data: &[u8], elem_size: usize, shape: &[usize]) -> Option<Self> {
        let nbytes: usize = shape.iter().try_fold(elem_size, |acc, &d| acc.checked_mul(d))?;
        if nbytes == 0 || shape.is_empty() || data.len() != nbytes {
            return None;
        }
        let rt = CudaRuntime::new();
        let buffer = rt.alloc_buffer(nbytes).ok()?;
        buffer.copy_from_host(data).ok()?;
        let device_ptr = buffer.device_ptr();
        Some(Self {
            device_ptr,
            elem_size,
            shape: shape.to_vec(),
            nbytes,
            buffer: Some(buffer),
        })
    }

    /// Copy the GPU tensor contents back to host memory via `cuMemcpyDtoH_v2`.
    pub fn to_host(&self) -> Vec<u8> {
        let mut buf = vec![0u8; self.nbytes];
        if let Some(ref cuda_buf) = self.buffer {
            let _ = cuda_buf.copy_to_host(&mut buf);
        }
        buf
    }

    /// Total number of elements in the tensor.
    pub fn num_elements(&self) -> usize {
        self.shape.iter().product()
    }
}

/// CPU fallback tensor for host-side testing and simulation.
#[derive(Debug, Clone)]
pub struct CpuTensor {
    pub data: Vec<i64>,
    pub shape: Vec<usize>,
}

impl CpuTensor {
    pub fn zeros(shape: &[usize]) -> Self {
        let n: usize = shape.iter().product();
        Self {
            data: vec![0; n],
            shape: shape.to_vec(),
        }
    }

    pub fn from_data(data: Vec<i64>, shape: &[usize]) -> Self {
        Self {
            data,
            shape: shape.to_vec(),
        }
    }

    pub fn num_elements(&self) -> usize {
        self.data.len()
    }

    /// Compute row-major flat index from multi-dimensional indices.
    pub fn offset(&self, indices: &[usize]) -> usize {
        let mut offset = 0;
        for (i, &idx) in indices.iter().enumerate() {
            offset = offset * self.shape[i] + idx;
        }
        offset
    }

    pub fn get(&self, indices: &[usize]) -> i64 {
        self.data[self.offset(indices)]
    }

    pub fn set(&mut self, indices: &[usize], value: i64) {
        let off = self.offset(indices);
        self.data[off] = value;
    }
}
