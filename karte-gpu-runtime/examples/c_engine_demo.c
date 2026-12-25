/**
 * @file c_engine_demo.c
 * @brief End-to-end standalone C99 demo of Karte's zero-Python GPU Compiler + Runtime C ABI.
 *
 * Demonstrates:
 *   1. Compiling a real `.karte` `kernel fn vec_add(...)` source string directly into:
 *      - NVIDIA PTX (`sm_80`) via `karte_gpu_compile_karte_to_ptx`
 *      - Cross-vendor SPIR-V (`0x07230203`) via `karte_gpu_compile_karte_to_spirv`
 *   2. Loading the compiled module and launching on a caller-provided external stream
 *      (`karte_gpu_launch_on_stream`) with zero forced device syncs.
 *   3. Clean, graceful exit (code 0) even on hosts without a CUDA/OpenCL GPU driver.
 *
 * Build & run (from repo root after `cargo build -p karte-gpu -p karte-gpu-runtime`):
 *   cc -std=c99 -Wall -Wextra -Werror -pedantic \
 *     -Ikarte-gpu/include -Ikarte-gpu-runtime/include \
 *     karte-gpu-runtime/examples/c_engine_demo.c \
 *     -Ltarget/debug -lkarte_gpu -lkarte_gpu_runtime -Wl,-rpath,"$(pwd)/target/debug" \
 *     -o c_engine_demo && ./c_engine_demo
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "karte_gpu_compiler.h"
#include "karte_gpu.h"

static const char* KARTE_VEC_ADD_SOURCE =
    "kernel fn vec_add(a: [f32], b: [f32], out: [f32], n: number) -> () {\n"
    "    let i = thread_global_id();\n"
    "    if i < n {\n"
    "        out[i] = a[i] + b[i];\n"
    "    } else {\n"
    "        ()\n"
    "    }\n"
    "}\n";

int main(void) {
    char* ptx = NULL;
    size_t ptx_len = 0;
    uint32_t* spirv = NULL;
    size_t spirv_words = 0;
    int exit_code = 0;

    /* 1. Compile `.karte` source -> NVIDIA PTX (sm_80) */
    karte_gpu_status_t st = karte_gpu_compile_karte_to_ptx(
        KARTE_VEC_ADD_SOURCE,
        0, /* NUL-terminated */
        8,
        0,
        &ptx,
        &ptx_len);
    if (st != KARTE_GPU_OK || ptx == NULL || ptx_len == 0) {
        fprintf(stderr, "PTX compile failed (%s): %s\n",
                karte_gpu_status_string(st),
                karte_gpu_compiler_last_error() ? karte_gpu_compiler_last_error() : "<none>");
        return 1;
    }

    if (strstr(ptx, ".target sm_80") == NULL || strstr(ptx, ".entry vec_add") == NULL) {
        fprintf(stderr, "Generated PTX missing expected .target sm_80 or .entry vec_add\n");
        karte_gpu_free_ptx(ptx, ptx_len);
        return 1;
    }
    printf("[1/3] Compiled `.karte` vec_add -> PTX (%zu bytes, verified `.target sm_80` + `.entry vec_add`)\n",
           ptx_len);

    /* 2. Compile `.karte` source -> cross-vendor SPIR-V */
    st = karte_gpu_compile_karte_to_spirv(
        KARTE_VEC_ADD_SOURCE,
        strlen(KARTE_VEC_ADD_SOURCE),
        &spirv,
        &spirv_words);
    if (st != KARTE_GPU_OK || spirv == NULL || spirv_words == 0) {
        fprintf(stderr, "SPIR-V compile failed (%s): %s\n",
                karte_gpu_status_string(st),
                karte_gpu_compiler_last_error() ? karte_gpu_compiler_last_error() : "<none>");
        karte_gpu_free_ptx(ptx, ptx_len);
        return 1;
    }

    if (spirv[0] != 0x07230203u) {
        fprintf(stderr, "Generated SPIR-V has invalid magic: 0x%08x\n", spirv[0]);
        karte_gpu_free_spirv(spirv, spirv_words);
        karte_gpu_free_ptx(ptx, ptx_len);
        return 1;
    }
    printf("[2/3] Compiled `.karte` vec_add -> SPIR-V (%zu words, magic=0x%08x)\n",
           spirv_words, spirv[0]);

    /* 3. Load module & demonstrate external-stream async launch via karte-gpu-runtime */
    printf("[3/3] Runtime probe: backends=%u (cuda=%s, opencl=%s)\n",
           karte_gpu_backend_count(),
           karte_gpu_has_cuda() ? "yes" : "no",
           karte_gpu_has_opencl() ? "yes" : "no");

    karte_gpu_runtime_t* runtime = NULL;
    st = karte_gpu_runtime_create(KARTE_GPU_BACKEND_AUTO, 0, &runtime);
    if (st == KARTE_GPU_ERR_NO_BACKEND || st == KARTE_GPU_ERR_DRIVER_NOT_FOUND) {
        printf("      No GPU driver present on this host (%s) — graceful host-only exit OK.\n",
               karte_gpu_status_string(st));
    } else if (st != KARTE_GPU_OK) {
        fprintf(stderr, "Unexpected runtime init failure (%s): %s\n",
                karte_gpu_status_string(st),
                karte_gpu_last_error() ? karte_gpu_last_error() : "<none>");
        exit_code = 1;
    } else {
        karte_gpu_module_t* mod = NULL;
        karte_gpu_kernel_t* kernel = NULL;
        uint64_t d_a = 0, d_b = 0, d_out = 0;
        const uint32_t n_elems = 256;
        const size_t nbytes = (size_t)n_elems * sizeof(float);
        karte_gpu_backend_t active = karte_gpu_runtime_backend(runtime);

        if (active == KARTE_GPU_BACKEND_CUDA) {
            st = karte_gpu_module_load_ptx(runtime, ptx, ptx_len, &mod);
        } else {
            st = karte_gpu_module_load_spirv(runtime, spirv, spirv_words, &mod);
        }

        if (st == KARTE_GPU_OK) {
            st = karte_gpu_module_get_kernel(mod, "vec_add", &kernel);
        }
        if (st == KARTE_GPU_OK) {
            st = karte_gpu_alloc(runtime, nbytes, &d_a);
        }
        if (st == KARTE_GPU_OK) {
            st = karte_gpu_alloc(runtime, nbytes, &d_b);
        }
        if (st == KARTE_GPU_OK) {
            st = karte_gpu_alloc(runtime, nbytes, &d_out);
        }
        if (st == KARTE_GPU_OK) {
            int64_t n_arg = (int64_t)n_elems;
            void* external_stream = NULL; /* Caller's CUstream / cl_command_queue (NULL = default) */
            void* params[4] = { &d_a, &d_b, &d_out, &n_arg };
            st = karte_gpu_launch_on_stream(
                kernel,
                1, 1, 1,       /* grid */
                256, 1, 1,     /* block */
                0,             /* shared_mem_bytes */
                external_stream,
                params,
                4);
            if (st == KARTE_GPU_OK) {
                st = karte_gpu_stream_sync(runtime, external_stream);
            }
        }

        if (st != KARTE_GPU_OK) {
            fprintf(stderr, "GPU execution step failed (%s): %s\n",
                    karte_gpu_status_string(st),
                    karte_gpu_last_error() ? karte_gpu_last_error() : "<none>");
            exit_code = 1;
        } else {
            printf("      Launched `vec_add` on GPU stream and synchronized cleanly!\n");
        }

        if (d_out) (void)karte_gpu_free(runtime, d_out);
        if (d_b) (void)karte_gpu_free(runtime, d_b);
        if (d_a) (void)karte_gpu_free(runtime, d_a);
        karte_gpu_kernel_destroy(kernel);
        karte_gpu_module_unload(mod);
        karte_gpu_runtime_destroy(runtime);
    }

    karte_gpu_free_spirv(spirv, spirv_words);
    karte_gpu_free_ptx(ptx, ptx_len);
    return exit_code;
}
