/**
 * @file karte_gpu.h
 * @brief Stable C99 ABI for `karte-gpu-runtime` (pure Rust + dynamic CUDA / OpenCL driver).
 *
 * Design highlights:
 * - Zero Python dependency; link directly against `libkarte_gpu_runtime.a` or
 *   `libkarte_gpu_runtime.{so,dylib,dll}`.
 * - Zero compile-time CUDA/OpenCL SDK requirement (drivers are loaded dynamically at runtime).
 * - Non-hijacking CUDA context management: preserves any caller-active `CUcontext`
 *   (only retains the device primary context if `cuCtxGetCurrent()` returns NULL).
 * - Zero-copy external-stream async launch (`karte_gpu_launch_on_stream`) with NO forced
 *   `cuCtxSynchronize()` or `clFinish()` — compatible with CUDA graphs and async engines.
 * - Thread-safe opaque handles with thread-local diagnostics via `karte_gpu_last_error()`.
 */

#ifndef KARTE_GPU_H
#define KARTE_GPU_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/** Status code returned by all fallible `karte_gpu_*` functions. */
typedef enum karte_gpu_status_t {
    KARTE_GPU_OK                     = 0,
    KARTE_GPU_ERR_INVALID_ARGUMENT   = 1,
    KARTE_GPU_ERR_NULL_POINTER       = 2,
    KARTE_GPU_ERR_NO_BACKEND         = 3,
    KARTE_GPU_ERR_DRIVER_NOT_FOUND   = 4,
    KARTE_GPU_ERR_NOT_INITIALIZED    = 5,
    KARTE_GPU_ERR_ALLOC_FAILED       = 6,
    KARTE_GPU_ERR_MEMCPY_FAILED      = 7,
    KARTE_GPU_ERR_MODULE_LOAD_FAILED = 8,
    KARTE_GPU_ERR_KERNEL_NOT_FOUND   = 9,
    KARTE_GPU_ERR_LAUNCH_FAILED      = 10,
    KARTE_GPU_ERR_SYNC_FAILED        = 11,
    KARTE_GPU_ERR_UNSUPPORTED        = 12,
    KARTE_GPU_ERR_INTERNAL           = 99
} karte_gpu_status_t;

/** Target GPU backend selector. */
typedef enum karte_gpu_backend_t {
    KARTE_GPU_BACKEND_AUTO   = 0, /**< Prefer CUDA if available, otherwise OpenCL. */
    KARTE_GPU_BACKEND_CUDA   = 1, /**< NVIDIA CUDA Driver API (`libcuda` / `nvcuda.dll`). */
    KARTE_GPU_BACKEND_OPENCL = 2  /**< Vendor-neutral OpenCL 2.1+ SPIR-V / OpenCL C. */
} karte_gpu_backend_t;

/** Opaque handle to an initialized GPU runtime instance. */
typedef struct karte_gpu_runtime karte_gpu_runtime_t;

/** Opaque handle to a loaded GPU module (PTX or SPIR-V). */
typedef struct karte_gpu_module karte_gpu_module_t;

/** Opaque handle to a resolved GPU kernel entry point. */
typedef struct karte_gpu_kernel karte_gpu_kernel_t;

/* ============================================================================
 * Error Inspection
 * ============================================================================ */

/**
 * Return the calling thread's last error message (NUL-terminated UTF-8), or NULL
 * if no error has occurred since the last successful call or `karte_gpu_clear_error()`.
 *
 * The returned pointer is valid until the next `karte_gpu_*` call on the same thread.
 */
const char* karte_gpu_last_error(void);

/** Clear the calling thread's stored error message. */
void karte_gpu_clear_error(void);

/** Return a static NUL-terminated ASCII name for a `karte_gpu_status_t` value. */
const char* karte_gpu_status_string(karte_gpu_status_t status);

/* ============================================================================
 * Backend Detection
 * ============================================================================ */

/** Return the number of available GPU backends detected on this machine (0, 1, or 2). */
uint32_t karte_gpu_backend_count(void);

/** Return true if a working NVIDIA CUDA driver and at least one CUDA device are available. */
bool karte_gpu_has_cuda(void);

/** Return true if a working OpenCL driver and at least one OpenCL device are available. */
bool karte_gpu_has_opencl(void);

/* ============================================================================
 * Runtime Lifecycle
 * ============================================================================ */

/**
 * Create and initialize a GPU runtime handle.
 *
 * @param backend      Requested backend (`AUTO`, `CUDA`, or `OPENCL`).
 * @param device_index Zero-based device index (>= 0).
 * @param out_runtime  Receives the new handle on `KARTE_GPU_OK`; set to NULL on failure.
 */
karte_gpu_status_t karte_gpu_runtime_create(
    karte_gpu_backend_t backend,
    int32_t device_index,
    karte_gpu_runtime_t** out_runtime);

/** Destroy a runtime handle created by `karte_gpu_runtime_create`. NULL is a safe no-op. */
void karte_gpu_runtime_destroy(karte_gpu_runtime_t* runtime);

/** Query the active backend kind of `runtime` (returns `AUTO` if `runtime` is NULL). */
karte_gpu_backend_t karte_gpu_runtime_backend(const karte_gpu_runtime_t* runtime);

/**
 * Configure an optional on-disk module cache directory (UTF-8 path).
 * Passing NULL or an empty string disables disk caching.
 */
karte_gpu_status_t karte_gpu_runtime_set_cache_dir(
    karte_gpu_runtime_t* runtime,
    const char* path);

/* ============================================================================
 * Device Memory (Optional Convenience Alongside External Device Pointers)
 * ============================================================================ */

/** Allocate `nbytes` bytes of device memory; writes opaque device address to `*out_device_ptr`. */
karte_gpu_status_t karte_gpu_alloc(
    karte_gpu_runtime_t* runtime,
    size_t nbytes,
    uint64_t* out_device_ptr);

/** Free a device allocation previously obtained from `karte_gpu_alloc`. */
karte_gpu_status_t karte_gpu_free(
    karte_gpu_runtime_t* runtime,
    uint64_t device_ptr);

/** Synchronous Host -> Device copy of `nbytes` bytes. */
karte_gpu_status_t karte_gpu_memcpy_h2d(
    karte_gpu_runtime_t* runtime,
    uint64_t dst_device_ptr,
    const void* src_host,
    size_t nbytes);

/** Synchronous Device -> Host copy of `nbytes` bytes. */
karte_gpu_status_t karte_gpu_memcpy_d2h(
    karte_gpu_runtime_t* runtime,
    void* dst_host,
    uint64_t src_device_ptr,
    size_t nbytes);

/** Asynchronous Host -> Device copy on a caller-provided stream (`CUstream` / `cl_command_queue`). */
karte_gpu_status_t karte_gpu_memcpy_h2d_async(
    karte_gpu_runtime_t* runtime,
    uint64_t dst_device_ptr,
    const void* src_host,
    size_t nbytes,
    void* external_stream);

/** Asynchronous Device -> Host copy on a caller-provided stream (`CUstream` / `cl_command_queue`). */
karte_gpu_status_t karte_gpu_memcpy_d2h_async(
    karte_gpu_runtime_t* runtime,
    void* dst_host,
    uint64_t src_device_ptr,
    size_t nbytes,
    void* external_stream);

/* ============================================================================
 * Module & Kernel Loading
 * ============================================================================ */

/**
 * Load a PTX (or CUBIN) module onto a CUDA runtime (deduplicated via `ModuleCache`).
 *
 * @param runtime    Active CUDA runtime.
 * @param ptx_data   Pointer to PTX text (or CUBIN bytes).
 * @param ptx_len    Byte length of `ptx_data`, or `0` to treat `ptx_data` as NUL-terminated.
 * @param out_module Receives the loaded module handle on `KARTE_GPU_OK`.
 */
karte_gpu_status_t karte_gpu_module_load_ptx(
    karte_gpu_runtime_t* runtime,
    const char* ptx_data,
    size_t ptx_len,
    karte_gpu_module_t** out_module);

/**
 * Load a SPIR-V binary module onto an OpenCL 2.1+ runtime (deduplicated via `ModuleCache`).
 *
 * @param runtime    Active OpenCL runtime.
 * @param words      Pointer to little-endian 32-bit SPIR-V words.
 * @param word_count Number of 32-bit words (> 0).
 * @param out_module Receives the loaded module handle on `KARTE_GPU_OK`.
 */
karte_gpu_status_t karte_gpu_module_load_spirv(
    karte_gpu_runtime_t* runtime,
    const uint32_t* words,
    size_t word_count,
    karte_gpu_module_t** out_module);

/**
 * Release a module handle created by `karte_gpu_module_load_ptx` or `karte_gpu_module_load_spirv`.
 * NULL is a safe no-op. Any kernels already obtained via `karte_gpu_module_get_kernel`
 * retain an internal reference until destroyed with `karte_gpu_kernel_destroy`.
 */
void karte_gpu_module_unload(karte_gpu_module_t* module);

/**
 * Look up a named kernel function inside `module`.
 *
 * @param module      Loaded module handle.
 * @param kernel_name NUL-terminated UTF-8 kernel entry-point name.
 * @param out_kernel  Receives the kernel handle on `KARTE_GPU_OK`.
 */
karte_gpu_status_t karte_gpu_module_get_kernel(
    karte_gpu_module_t* module,
    const char* kernel_name,
    karte_gpu_kernel_t** out_kernel);

/** Destroy a kernel handle created by `karte_gpu_module_get_kernel`. NULL is a safe no-op. */
void karte_gpu_kernel_destroy(karte_gpu_kernel_t* kernel);

/* ============================================================================
 * Zero-Copy External-Stream Async Kernel Launch & Synchronization
 * ============================================================================ */

/**
 * Launch a GPU kernel asynchronously on a caller-provided stream (`CUstream` / `cl_command_queue`).
 *
 * Does NOT force `cuCtxSynchronize()` or `clFinish()` — safe for CUDA graphs and async engines.
 *
 * @param kernel              Resolved kernel handle.
 * @param grid_x              Grid X dimension in blocks (> 0).
 * @param grid_y              Grid Y dimension in blocks (> 0).
 * @param grid_z              Grid Z dimension in blocks (> 0).
 * @param block_x             Block X dimension in threads (> 0).
 * @param block_y             Block Y dimension in threads (> 0).
 * @param block_z             Block Z dimension in threads (> 0).
 * @param shared_mem_bytes    Dynamic shared memory size in bytes.
 * @param external_stream_ptr Caller-owned `CUstream` (CUDA) or `cl_command_queue` (OpenCL), or NULL.
 * @param kernel_params       Array of `num_params` pointers to kernel arguments (CUDA `void**` layout).
 * @param num_params          Number of entries in `kernel_params`.
 */
karte_gpu_status_t karte_gpu_launch_on_stream(
    karte_gpu_kernel_t* kernel,
    uint32_t grid_x,
    uint32_t grid_y,
    uint32_t grid_z,
    uint32_t block_x,
    uint32_t block_y,
    uint32_t block_z,
    uint32_t shared_mem_bytes,
    void* external_stream_ptr,
    void** kernel_params,
    size_t num_params);

/**
 * Synchronize a specific stream (`cuStreamSynchronize` on CUDA, `clFinish` on OpenCL).
 * Passing NULL synchronizes the default stream / command queue.
 */
karte_gpu_status_t karte_gpu_stream_sync(
    karte_gpu_runtime_t* runtime,
    void* stream);

/** Synchronize the entire active device context (`cuCtxSynchronize` / `clFinish`). */
karte_gpu_status_t karte_gpu_device_sync(karte_gpu_runtime_t* runtime);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* KARTE_GPU_H */
