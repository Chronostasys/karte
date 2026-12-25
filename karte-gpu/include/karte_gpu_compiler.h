/**
 * @file karte_gpu_compiler.h
 * @brief Stable C99 / C++17 Compiler ABI for `karte-gpu` (`.karte` / GIR JSON -> PTX / SPIR-V).
 *
 * Design highlights:
 * - Zero LLVM dependency, zero Python/PyO3 dependency.
 * - Compiles `.karte` `kernel fn` source (or serialized GIR JSON) directly into verified
 *   NVIDIA PTX text or cross-vendor SPIR-V binary word streams.
 * - Shares `karte_gpu_status_t` error codes with `karte_gpu.h` and can be included
 *   standalone OR alongside `karte_gpu.h` in either include order.
 * - Thread-safe with thread-local diagnostics via `karte_gpu_compiler_last_error()`.
 */

#ifndef KARTE_GPU_COMPILER_H
#define KARTE_GPU_COMPILER_H

#include <stddef.h>
#include <stdint.h>

/*
 * Cooperate cleanly with `karte_gpu.h` in either include order while remaining
 * 100% standalone when `karte_gpu.h` is not on the include path.
 */
#ifndef KARTE_GPU_H
#  ifdef __has_include
#    if __has_include("karte_gpu.h")
#      include "karte_gpu.h"
#    endif
#  endif
#endif

#ifdef __cplusplus
extern "C" {
#endif

#ifndef KARTE_GPU_H
/** Status code returned by all fallible `karte_gpu_*` functions (mirrors `karte_gpu.h`). */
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
#endif

/* ============================================================================
 * Compiler Diagnostics
 * ============================================================================ */

/**
 * Return the calling thread's last compiler error message (NUL-terminated UTF-8),
 * or NULL if no error has occurred since the last successful call or clear.
 *
 * The returned pointer remains valid until the next `karte_gpu_compile_*` call on
 * the same thread.
 */
const char* karte_gpu_compiler_last_error(void);

/** Clear the calling thread's stored compiler error message. */
void karte_gpu_compiler_clear_error(void);

/* ============================================================================
 * .karte Source -> PTX / SPIR-V Compilation
 * ============================================================================ */

/**
 * Compile `.karte` UTF-8 source containing `kernel fn` definition(s) to NUL-terminated PTX.
 *
 * @param source_utf8  Pointer to `.karte` UTF-8 source bytes.
 * @param source_len   Byte length of `source_utf8`, or `0` to treat as NUL-terminated.
 * @param sm_major     Target NVIDIA SM major version (pass `0` with `sm_minor = 0` for `sm_80`).
 * @param sm_minor     Target NVIDIA SM minor version.
 * @param out_ptx_ptr  Receives heap-allocated NUL-terminated PTX string on `KARTE_GPU_OK`.
 * @param out_ptx_len  Receives PTX byte length (excluding trailing NUL) on `KARTE_GPU_OK`.
 */
karte_gpu_status_t karte_gpu_compile_karte_to_ptx(
    const char* source_utf8,
    size_t source_len,
    uint32_t sm_major,
    uint32_t sm_minor,
    char** out_ptx_ptr,
    size_t* out_ptx_len);

/**
 * Compile `.karte` UTF-8 source containing `kernel fn` definition(s) to a SPIR-V word buffer.
 *
 * @param source_utf8    Pointer to `.karte` UTF-8 source bytes.
 * @param source_len     Byte length of `source_utf8`, or `0` to treat as NUL-terminated.
 * @param out_words_ptr  Receives heap-allocated little-endian SPIR-V `uint32_t` array.
 * @param out_word_count Receives number of 32-bit SPIR-V words on `KARTE_GPU_OK`.
 */
karte_gpu_status_t karte_gpu_compile_karte_to_spirv(
    const char* source_utf8,
    size_t source_len,
    uint32_t** out_words_ptr,
    size_t* out_word_count);

/* ============================================================================
 * GIR JSON -> PTX / SPIR-V Compilation
 * ============================================================================ */

/**
 * Compile a serialized GIR JSON program directly to NUL-terminated NVIDIA PTX.
 *
 * @param json_utf8    Pointer to GIR JSON UTF-8 bytes.
 * @param json_len     Byte length of `json_utf8`, or `0` to treat as NUL-terminated.
 * @param sm_major     Target NVIDIA SM major version (pass `0` with `sm_minor = 0` for `sm_80`).
 * @param sm_minor     Target NVIDIA SM minor version.
 * @param out_ptx_ptr  Receives heap-allocated NUL-terminated PTX string on `KARTE_GPU_OK`.
 * @param out_ptx_len  Receives PTX byte length (excluding trailing NUL) on `KARTE_GPU_OK`.
 */
karte_gpu_status_t karte_gpu_compile_gir_json_to_ptx(
    const char* json_utf8,
    size_t json_len,
    uint32_t sm_major,
    uint32_t sm_minor,
    char** out_ptx_ptr,
    size_t* out_ptx_len);

/**
 * Compile a serialized GIR JSON program directly to a SPIR-V word buffer.
 *
 * @param json_utf8      Pointer to GIR JSON UTF-8 bytes.
 * @param json_len       Byte length of `json_utf8`, or `0` to treat as NUL-terminated.
 * @param out_words_ptr  Receives heap-allocated SPIR-V `uint32_t` array on `KARTE_GPU_OK`.
 * @param out_word_count Receives number of 32-bit SPIR-V words on `KARTE_GPU_OK`.
 */
karte_gpu_status_t karte_gpu_compile_gir_json_to_spirv(
    const char* json_utf8,
    size_t json_len,
    uint32_t** out_words_ptr,
    size_t* out_word_count);

/* ============================================================================
 * Output Buffer Deallocation
 * ============================================================================ */

/** Free a PTX buffer returned by `karte_gpu_compile_*_to_ptx`. NULL is a safe no-op. */
void karte_gpu_free_ptx(char* ptr, size_t len);

/** Free a SPIR-V word buffer returned by `karte_gpu_compile_*_to_spirv`. NULL is a safe no-op. */
void karte_gpu_free_spirv(uint32_t* ptr, size_t word_count);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* KARTE_GPU_COMPILER_H */
