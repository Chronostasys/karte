//! Comprehensive unit & integration tests for `karte-gpu-runtime` pure-Rust API and C99 ABI.
//!
//! Designed to pass cleanly on macOS ARM64 (without NVIDIA CUDA installed) as well as
//! Linux/Windows hosts with or without GPUs.

use std::collections::BTreeSet;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use karte_gpu_runtime::c_api::{
    self, KarteGpuBackend, KarteGpuKernel, KarteGpuModule, KarteGpuRuntime, KarteGpuStatus,
};
use karte_gpu_runtime::cache::{
    sha256, BackendKind, ModuleCache, ModuleCacheKey, ModuleFormat,
};
use karte_gpu_runtime::dynlib::DynLib;
use karte_gpu_runtime::error::GpuError;
use karte_gpu_runtime::ffi as cuda_ffi;
use karte_gpu_runtime::opencl::ffi as ocl_ffi;
use karte_gpu_runtime::opencl::runtime::is_opencl_2_1_or_higher;
use karte_gpu_runtime::{
    auto_select_backend, detect_available_backends, CudaRuntime, GpuRuntime, GpuTensor,
    KernelLauncher, LaunchConfig, OpenClRuntime,
};

fn read_last_error() -> Option<String> {
    let ptr = c_api::karte_gpu_last_error();
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
    }
}

// ============================================================================
// 1. Graceful NoBackend / DriverNotFound behavior
// ============================================================================

#[test]
fn test_cuda_runtime_graceful_without_gpu() {
    let rt = CudaRuntime::new();
    assert_eq!(rt.backend_name(), "cuda");

    if !rt.is_available() {
        let init_err = rt.init_cuda().unwrap_err();
        assert!(
            matches!(
                init_err,
                GpuError::DriverNotFound(_) | GpuError::NoBackend | GpuError::CudaError { .. }
            ),
            "unexpected CUDA init error: {init_err:?}"
        );

        assert!(rt.device_info().is_err());
        assert!(rt.alloc_buffer(256).is_err());
        assert!(rt.alloc(256).is_err());
        assert!(rt.load_ptx(b".version 7.0\n.target sm_80\n").is_err());
        assert!(rt.stream_synchronize(std::ptr::null_mut()).is_err());
        assert!(rt.context_synchronize().is_err());
        assert!(rt.synchronize().is_err());

        // Zero-byte / invalid args fail cleanly before touching driver
        assert!(matches!(rt.alloc_buffer(0), Err(GpuError::InvalidArgument(_))));
        assert!(matches!(rt.load_ptx(b""), Err(GpuError::InvalidArgument(_))));

        // GpuTensor & KernelLauncher degrade cleanly without panic
        assert!(GpuTensor::zeros(4, &[16]).is_none());
        let launcher = KernelLauncher::from_ptx(".version 7.0\n", "k");
        assert!(launcher.launch(LaunchConfig::new(1, 32), &[]).is_err());
    }

    // Negative device ordinal always fails cleanly
    let bad_dev = CudaRuntime::with_device(-1);
    assert!(matches!(bad_dev.init_cuda(), Err(GpuError::InvalidArgument(_))));
}

#[test]
fn test_opencl_runtime_graceful_without_gpu() {
    let rt = OpenClRuntime::new();
    assert_eq!(rt.backend_name(), "opencl");

    if !rt.is_available() {
        let init_err = rt.init_opencl().unwrap_err();
        assert!(
            matches!(
                init_err,
                GpuError::DriverNotFound(_) | GpuError::NoBackend | GpuError::OpenClError { .. }
            ),
            "unexpected OpenCL init error: {init_err:?}"
        );

        assert!(rt.device_info().is_err());
        assert!(rt.alloc_buffer(256).is_err());
        assert!(rt.load_spirv(&[0x0723_0203, 0x0001_0000]).is_err());
        assert!(rt.load_source("__kernel void k() {}").is_err());
        assert!(rt.stream_synchronize(std::ptr::null_mut()).is_err());
        assert!(rt.synchronize().is_err());
    }

    assert!(matches!(rt.alloc_buffer(0), Err(GpuError::InvalidArgument(_))));
    assert!(matches!(rt.load_spirv(&[]), Err(GpuError::InvalidArgument(_))));
    assert!(matches!(rt.load_source(""), Err(GpuError::InvalidArgument(_))));
}

#[test]
fn test_backend_detection_consistency() {
    let backends = detect_available_backends();
    for b in &backends {
        assert!(*b == "cuda" || *b == "opencl");
    }
    assert_eq!(c_api::karte_gpu_backend_count() as usize, backends.len());
    assert_eq!(c_api::karte_gpu_has_cuda(), backends.contains(&"cuda"));
    assert_eq!(c_api::karte_gpu_has_opencl(), backends.contains(&"opencl"));
    assert_eq!(auto_select_backend(), backends.first().copied());
}

// ============================================================================
// 2. Real POSIX DynLib smoke test (verifies dlopen/dlsym/dlclose works live!)
// ============================================================================

#[test]
fn test_dynlib_error_and_real_symbol_resolution() {
    let missing = DynLib::open("__karte_definitely_nonexistent_library_xyz__.so");
    assert!(matches!(missing, Err(GpuError::DriverNotFound(_))));

    let nul_name = DynLib::open("bad\0name");
    assert!(matches!(nul_name, Err(GpuError::InvalidArgument(_))));

    #[cfg(target_os = "macos")]
    let libc_candidates = &["/usr/lib/libSystem.B.dylib"];
    #[cfg(target_os = "linux")]
    let libc_candidates = &["libc.so.6", "libc.so"];
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let libc_candidates: &[&str] = &[];

    if !libc_candidates.is_empty() {
        let lib = DynLib::open_first(libc_candidates).expect("system libc should load via dlopen");
        assert!(!lib.raw_handle().is_null());

        let missing_sym = lib.get_raw_symbol("__karte_missing_symbol_xyz__");
        assert!(matches!(missing_sym, Err(GpuError::SymbolNotFound(_))));

        type FnStrlen = unsafe extern "C" fn(*const c_char) -> usize;
        let strlen: FnStrlen = unsafe { lib.get_symbol("strlen") }.expect("strlen symbol");
        let sample = CString::new("karte-gpu-runtime").unwrap();
        let len = unsafe { strlen(sample.as_ptr()) };
        assert_eq!(len, "karte-gpu-runtime".len());
    }
}

// ============================================================================
// 3. C ABI null-pointer validation, error codes, and thread-local last_error
// ============================================================================

#[test]
fn test_c_api_null_and_invalid_argument_validation() {
    unsafe {
        // runtime_create: null out_runtime
        let st = c_api::karte_gpu_runtime_create(KarteGpuBackend::AUTO, 0, std::ptr::null_mut());
        assert_eq!(st, KarteGpuStatus::ERR_NULL_POINTER);
        assert!(read_last_error().unwrap().contains("out_runtime"));

        // runtime_create: negative device_index
        let mut rt: *mut KarteGpuRuntime = 0x1234 as *mut KarteGpuRuntime;
        let st = c_api::karte_gpu_runtime_create(KarteGpuBackend::CUDA, -1, &mut rt);
        assert_eq!(st, KarteGpuStatus::ERR_INVALID_ARGUMENT);
        assert!(rt.is_null(), "out_runtime must be cleared to NULL on error");

        // runtime_create: unknown backend enum discriminant (must NOT trigger UB!)
        let mut rt: *mut KarteGpuRuntime = std::ptr::null_mut();
        let st = c_api::karte_gpu_runtime_create(KarteGpuBackend(999), 0, &mut rt);
        assert_eq!(st, KarteGpuStatus::ERR_INVALID_ARGUMENT);
        assert!(rt.is_null());

        // runtime_create when CUDA/OpenCL absent returns clean DriverNotFound / NoBackend
        if !c_api::karte_gpu_has_cuda() {
            let mut rt: *mut KarteGpuRuntime = std::ptr::null_mut();
            let st = c_api::karte_gpu_runtime_create(KarteGpuBackend::CUDA, 0, &mut rt);
            assert!(
                st == KarteGpuStatus::ERR_DRIVER_NOT_FOUND || st == KarteGpuStatus::ERR_NO_BACKEND,
                "expected driver/backend error for CUDA, got {st:?}"
            );
            assert!(rt.is_null());
            assert!(read_last_error().is_some());
        }
        if !c_api::karte_gpu_has_opencl() {
            let mut rt: *mut KarteGpuRuntime = std::ptr::null_mut();
            let st = c_api::karte_gpu_runtime_create(KarteGpuBackend::OPENCL, 0, &mut rt);
            assert!(
                st == KarteGpuStatus::ERR_DRIVER_NOT_FOUND || st == KarteGpuStatus::ERR_NO_BACKEND,
                "expected driver/backend error for OpenCL, got {st:?}"
            );
            assert!(rt.is_null());
        }
        if c_api::karte_gpu_backend_count() == 0 {
            let mut rt: *mut KarteGpuRuntime = std::ptr::null_mut();
            let st = c_api::karte_gpu_runtime_create(KarteGpuBackend::AUTO, 0, &mut rt);
            assert_eq!(st, KarteGpuStatus::ERR_NO_BACKEND);
            assert!(rt.is_null());
        }

        // Destroy / unload / backend query on NULL are safe no-ops
        c_api::karte_gpu_runtime_destroy(std::ptr::null_mut());
        c_api::karte_gpu_module_unload(std::ptr::null_mut());
        c_api::karte_gpu_kernel_destroy(std::ptr::null_mut());
        assert_eq!(
            c_api::karte_gpu_runtime_backend(std::ptr::null()),
            KarteGpuBackend::AUTO
        );

        // set_cache_dir: null runtime
        assert_eq!(
            c_api::karte_gpu_runtime_set_cache_dir(std::ptr::null_mut(), std::ptr::null()),
            KarteGpuStatus::ERR_NULL_POINTER
        );

        // alloc / free
        let mut dev_ptr: u64 = 42;
        assert_eq!(
            c_api::karte_gpu_alloc(std::ptr::null_mut(), 64, std::ptr::null_mut()),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(
            c_api::karte_gpu_alloc(std::ptr::null_mut(), 64, &mut dev_ptr),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(dev_ptr, 0, "out_device_ptr must be zeroed on error");
        assert_eq!(
            c_api::karte_gpu_free(std::ptr::null_mut(), 0),
            KarteGpuStatus::ERR_NULL_POINTER
        );

        // memcpy sync & async
        let host_in = [1u8; 8];
        let mut host_out = [0u8; 8];
        assert_eq!(
            c_api::karte_gpu_memcpy_h2d(
                std::ptr::null_mut(),
                1,
                host_in.as_ptr() as *const c_void,
                8
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(
            c_api::karte_gpu_memcpy_d2h(
                std::ptr::null_mut(),
                host_out.as_mut_ptr() as *mut c_void,
                1,
                8
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(
            c_api::karte_gpu_memcpy_h2d_async(
                std::ptr::null_mut(),
                1,
                host_in.as_ptr() as *const c_void,
                8,
                std::ptr::null_mut()
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(
            c_api::karte_gpu_memcpy_d2h_async(
                std::ptr::null_mut(),
                host_out.as_mut_ptr() as *mut c_void,
                1,
                8,
                std::ptr::null_mut()
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );

        // module_load_ptx
        let mut module: *mut KarteGpuModule = 0x1 as *mut KarteGpuModule;
        let ptx = CString::new(".version 7.0\n").unwrap();
        assert_eq!(
            c_api::karte_gpu_module_load_ptx(
                std::ptr::null_mut(),
                ptx.as_ptr(),
                0,
                std::ptr::null_mut()
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(
            c_api::karte_gpu_module_load_ptx(std::ptr::null_mut(), ptx.as_ptr(), 0, &mut module),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert!(module.is_null());

        // module_load_spirv
        let words = [0x0723_0203u32, 0x0001_0000];
        let mut mod2: *mut KarteGpuModule = 0x1 as *mut KarteGpuModule;
        assert_eq!(
            c_api::karte_gpu_module_load_spirv(
                std::ptr::null_mut(),
                words.as_ptr(),
                words.len(),
                std::ptr::null_mut()
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(
            c_api::karte_gpu_module_load_spirv(
                std::ptr::null_mut(),
                words.as_ptr(),
                words.len(),
                &mut mod2
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert!(mod2.is_null());

        // module_get_kernel
        let kname = CString::new("vec_add").unwrap();
        let mut kernel: *mut KarteGpuKernel = 0x1 as *mut KarteGpuKernel;
        assert_eq!(
            c_api::karte_gpu_module_get_kernel(
                std::ptr::null_mut(),
                kname.as_ptr(),
                std::ptr::null_mut()
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(
            c_api::karte_gpu_module_get_kernel(std::ptr::null_mut(), kname.as_ptr(), &mut kernel),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert!(kernel.is_null());

        // launch_on_stream
        assert_eq!(
            c_api::karte_gpu_launch_on_stream(
                std::ptr::null_mut(),
                1,
                1,
                1,
                32,
                1,
                1,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0
            ),
            KarteGpuStatus::ERR_NULL_POINTER
        );

        // stream_sync & device_sync
        assert_eq!(
            c_api::karte_gpu_stream_sync(std::ptr::null_mut(), std::ptr::null_mut()),
            KarteGpuStatus::ERR_NULL_POINTER
        );
        assert_eq!(
            c_api::karte_gpu_device_sync(std::ptr::null_mut()),
            KarteGpuStatus::ERR_NULL_POINTER
        );
    }
}

#[test]
fn test_c_api_last_error_thread_isolation_and_status_strings() {
    c_api::karte_gpu_clear_error();
    assert!(read_last_error().is_none());

    // Trigger an error on main thread
    unsafe {
        let st = c_api::karte_gpu_runtime_create(KarteGpuBackend::AUTO, 0, std::ptr::null_mut());
        assert_eq!(st, KarteGpuStatus::ERR_NULL_POINTER);
    }
    let main_err = read_last_error().expect("main thread should have error");
    assert!(main_err.contains("out_runtime"));

    // Spawn a second thread: its thread-local error must start empty and not overwrite ours
    let handle = thread::spawn(|| {
        assert!(read_last_error().is_none());
        unsafe {
            let mut rt = std::ptr::null_mut();
            let st = c_api::karte_gpu_runtime_create(KarteGpuBackend::CUDA, -7, &mut rt);
            assert_eq!(st, KarteGpuStatus::ERR_INVALID_ARGUMENT);
        }
        let err = read_last_error().expect("worker thread error");
        assert!(err.contains("device_index"));
        c_api::karte_gpu_clear_error();
        assert!(read_last_error().is_none());
    });
    handle.join().unwrap();

    // Main thread error must remain untouched
    assert_eq!(read_last_error().as_deref(), Some(main_err.as_str()));
    c_api::karte_gpu_clear_error();
    assert!(read_last_error().is_none());

    // Status string table sanity
    let cases = [
        (KarteGpuStatus::OK, "KARTE_GPU_OK"),
        (
            KarteGpuStatus::ERR_INVALID_ARGUMENT,
            "KARTE_GPU_ERR_INVALID_ARGUMENT",
        ),
        (
            KarteGpuStatus::ERR_NULL_POINTER,
            "KARTE_GPU_ERR_NULL_POINTER",
        ),
        (KarteGpuStatus::ERR_NO_BACKEND, "KARTE_GPU_ERR_NO_BACKEND"),
        (
            KarteGpuStatus::ERR_DRIVER_NOT_FOUND,
            "KARTE_GPU_ERR_DRIVER_NOT_FOUND",
        ),
        (
            KarteGpuStatus::ERR_NOT_INITIALIZED,
            "KARTE_GPU_ERR_NOT_INITIALIZED",
        ),
        (
            KarteGpuStatus::ERR_ALLOC_FAILED,
            "KARTE_GPU_ERR_ALLOC_FAILED",
        ),
        (
            KarteGpuStatus::ERR_MEMCPY_FAILED,
            "KARTE_GPU_ERR_MEMCPY_FAILED",
        ),
        (
            KarteGpuStatus::ERR_MODULE_LOAD_FAILED,
            "KARTE_GPU_ERR_MODULE_LOAD_FAILED",
        ),
        (
            KarteGpuStatus::ERR_KERNEL_NOT_FOUND,
            "KARTE_GPU_ERR_KERNEL_NOT_FOUND",
        ),
        (
            KarteGpuStatus::ERR_LAUNCH_FAILED,
            "KARTE_GPU_ERR_LAUNCH_FAILED",
        ),
        (
            KarteGpuStatus::ERR_SYNC_FAILED,
            "KARTE_GPU_ERR_SYNC_FAILED",
        ),
        (
            KarteGpuStatus::ERR_UNSUPPORTED,
            "KARTE_GPU_ERR_UNSUPPORTED",
        ),
        (KarteGpuStatus::ERR_INTERNAL, "KARTE_GPU_ERR_INTERNAL"),
        (KarteGpuStatus(7777), "KARTE_GPU_ERR_UNKNOWN"),
    ];
    for (status, expected) in cases {
        let s = unsafe { CStr::from_ptr(c_api::karte_gpu_status_string(status)) }
            .to_str()
            .unwrap();
        assert_eq!(s, expected);
    }
}

// ============================================================================
// 4. ModuleCache (SHA-256, LRU hit/miss/eviction, concurrency, disk cache)
// ============================================================================

#[test]
fn test_sha256_known_vectors() {
    fn hex(bytes: [u8; 32]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
    assert_eq!(
        hex(sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        hex(sha256(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn test_module_cache_hit_miss_lru_eviction_and_key_separation() {
    let cache: ModuleCache<u32> = ModuleCache::new(2);
    let k1 = ModuleCacheKey::from_bytes(BackendKind::Cuda, ModuleFormat::Ptx, "cuda0_sm80", b"ptx1");
    let k2 = ModuleCacheKey::from_bytes(BackendKind::Cuda, ModuleFormat::Ptx, "cuda0_sm80", b"ptx2");
    let k3 = ModuleCacheKey::from_bytes(BackendKind::Cuda, ModuleFormat::Ptx, "cuda0_sm80", b"ptx3");
    // Same content, different backend or device must not collide
    let k1_ocl =
        ModuleCacheKey::from_bytes(BackendKind::OpenCl, ModuleFormat::Ptx, "cuda0_sm80", b"ptx1");
    let k1_sm90 =
        ModuleCacheKey::from_bytes(BackendKind::Cuda, ModuleFormat::Ptx, "cuda0_sm90", b"ptx1");
    assert_ne!(k1, k1_ocl);
    assert_ne!(k1, k1_sm90);

    // Misses
    assert_eq!(cache.get(&k1), None);
    assert_eq!(cache.stats().misses, 1);

    // Insert k1, k2
    assert_eq!(cache.insert(k1.clone(), 100), None);
    assert_eq!(cache.insert(k2.clone(), 200), None);
    assert_eq!(cache.len(), 2);

    // Hit k1 promotes it to MRU (so k2 becomes LRU)
    assert_eq!(cache.get(&k1), Some(100));
    assert_eq!(cache.stats().hits, 1);

    // Insert k3 evicts k2 (LRU), keeping k1 and k3
    let evicted = cache.insert(k3.clone(), 300);
    assert_eq!(evicted, Some(200));
    assert_eq!(cache.stats().evictions, 1);
    assert!(cache.contains(&k1));
    assert!(!cache.contains(&k2));
    assert!(cache.contains(&k3));

    // Loader errors must not poison cache
    let err_res: Result<u32, &str> = cache.get_or_try_insert_with(k2.clone(), || Err("compile err"));
    assert!(err_res.is_err());
    assert!(!cache.contains(&k2));

    // Zero-capacity cache never retains
    let zero_cache: ModuleCache<u32> = ModuleCache::new(0);
    assert_eq!(zero_cache.insert(k1.clone(), 1), None);
    assert!(zero_cache.is_empty());
    assert_eq!(zero_cache.get(&k1), None);
}

#[test]
fn test_module_cache_disk_persistence_and_multithreaded_safety() {
    let unique_dir: PathBuf = std::env::temp_dir().join(format!(
        "karte_gpu_cache_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    let cache = Arc::new(ModuleCache::<u64>::with_disk_dir(16, unique_dir.clone()));
    let key = ModuleCacheKey::from_bytes(
        BackendKind::Cuda,
        ModuleFormat::Ptx,
        "NVIDIA RTX 4090 / sm_89",
        b".visible .entry add_kernel() { ret; }",
    );
    assert!(cache.disk_get(&key).is_none());

    let wrote = cache.disk_put(&key, b"compiled-binary-bytes").unwrap();
    assert!(wrote);
    assert_eq!(
        cache.disk_get(&key).as_deref(),
        Some(&b"compiled-binary-bytes"[..])
    );
    assert_eq!(cache.stats().disk_writes, 1);
    assert_eq!(cache.stats().disk_hits, 1);

    // Concurrent reads & writes across 8 threads
    let mut threads = Vec::new();
    for t in 0..8u64 {
        let c = Arc::clone(&cache);
        threads.push(thread::spawn(move || {
            for i in 0..32u64 {
                let k = ModuleCacheKey::from_bytes(
                    BackendKind::Cuda,
                    ModuleFormat::Ptx,
                    "dev0",
                    format!("kernel_{}_{}", t, i % 4).as_bytes(),
                );
                let val = c
                    .get_or_try_insert_with(k, || Ok::<u64, ()>(t * 100 + i))
                    .unwrap();
                assert!(val < 10_000);
            }
        }));
    }
    for th in threads {
        th.join().unwrap();
    }
    assert!(cache.len() <= 16);

    assert!(cache.disk_remove(&key).unwrap());
    assert!(!cache.disk_remove(&key).unwrap());
    let _ = std::fs::remove_dir_all(&unique_dir);
}

// ============================================================================
// 5. FFI layout, constants, LaunchConfig, and OpenCL version sanity
// ============================================================================

#[test]
fn test_ffi_layouts_constants_and_helpers() {
    // CUDA Driver API ABI sizes
    assert_eq!(std::mem::size_of::<cuda_ffi::CuResult>(), 4);
    assert_eq!(std::mem::size_of::<cuda_ffi::CuDevice>(), 4);
    assert_eq!(std::mem::size_of::<cuda_ffi::CuDeviceptr>(), 8);
    assert_eq!(
        std::mem::size_of::<cuda_ffi::CuContext>(),
        std::mem::size_of::<*mut c_void>()
    );
    assert_eq!(
        std::mem::size_of::<cuda_ffi::CuStream>(),
        std::mem::size_of::<*mut c_void>()
    );
    assert_eq!(cuda_ffi::CUDA_SUCCESS, 0);
    assert_eq!(cuda_ffi::cuda_error_name(0), "CUDA_SUCCESS");
    assert_eq!(cuda_ffi::cuda_error_name(218), "CUDA_ERROR_INVALID_PTX");

    // OpenCL ABI sizes (`cl_mem_flags` & `cl_device_type` are 64-bit `cl_bitfield`)
    assert_eq!(std::mem::size_of::<ocl_ffi::cl_int>(), 4);
    assert_eq!(std::mem::size_of::<ocl_ffi::cl_uint>(), 4);
    assert_eq!(std::mem::size_of::<ocl_ffi::cl_mem_flags>(), 8);
    assert_eq!(std::mem::size_of::<ocl_ffi::cl_device_type>(), 8);
    assert_eq!(ocl_ffi::CL_SUCCESS, 0);
    assert_eq!(ocl_ffi::cl_error_str(0), "CL_SUCCESS");
    assert_eq!(ocl_ffi::cl_error_str(-11), "CL_BUILD_PROGRAM_FAILURE");

    // OpenCL 2.1+ version parsing
    assert!(!is_opencl_2_1_or_higher("OpenCL 1.2"));
    assert!(!is_opencl_2_1_or_higher("OpenCL 2.0 AMD-APP"));
    assert!(is_opencl_2_1_or_higher("OpenCL 2.1 NEO"));
    assert!(is_opencl_2_1_or_higher("OpenCL 2.2"));
    assert!(is_opencl_2_1_or_higher("OpenCL 3.0 CUDA"));
    assert!(!is_opencl_2_1_or_higher(""));

    // C ABI newtypes have exact 32-bit C enum layout
    assert_eq!(std::mem::size_of::<KarteGpuStatus>(), 4);
    assert_eq!(std::mem::size_of::<KarteGpuBackend>(), 4);

    // LaunchConfig validation
    assert!(LaunchConfig::new(1, 32).validate().is_ok());
    assert!(LaunchConfig::new(0, 32).validate().is_err());
    assert!(LaunchConfig::new(1, 0).validate().is_err());
    assert!(LaunchConfig::new_3d((2, 3, 4), (8, 4, 2)).validate().is_ok());
    assert_eq!(
        LaunchConfig::new_3d((2, 3, 4), (8, 4, 2)).total_threads(),
        2 * 3 * 4 * 8 * 4 * 2
    );
}

// ============================================================================
// 6. C Header (`include/karte_gpu.h`) <-> Rust (`src/c_api.rs`) symbol parity
// ============================================================================

#[test]
fn test_header_and_rust_c_api_symbol_parity_and_no_python() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let header_src = std::fs::read_to_string(manifest_dir.join("include/karte_gpu.h"))
        .expect("include/karte_gpu.h must exist");
    let rust_src = std::fs::read_to_string(manifest_dir.join("src/c_api.rs"))
        .expect("src/c_api.rs must exist");
    let cargo_toml = std::fs::read_to_string(manifest_dir.join("Cargo.toml"))
        .expect("Cargo.toml must exist");

    // Verify C++ guards and include guards in header
    assert!(header_src.contains("#ifndef KARTE_GPU_H"));
    assert!(header_src.contains("#ifdef __cplusplus"));
    assert!(header_src.contains("extern \"C\" {"));

    // Verify ZERO Python/PyO3 dependencies
    assert!(!cargo_toml.to_ascii_lowercase().contains("pyo3"));
    assert!(!cargo_toml.to_ascii_lowercase().contains("python"));

    // Collect every `extern "C" fn karte_gpu_*(` in src/c_api.rs
    let mut rust_symbols = BTreeSet::new();
    for line in rust_src.lines() {
        if let Some(idx) = line.find("extern \"C\" fn karte_gpu_") {
            let after = &line[idx + "extern \"C\" fn ".len()..];
            if let Some(end) = after.find('(') {
                rust_symbols.insert(after[..end].trim().to_string());
            }
        }
    }
    assert!(
        rust_symbols.len() >= 18,
        "expected >= 18 exported C API symbols, found {:?}",
        rust_symbols
    );

    // Every Rust `#[no_mangle] extern "C" fn` must be declared in `include/karte_gpu.h`
    for sym in &rust_symbols {
        let needle = format!("{sym}(");
        assert!(
            header_src.contains(&needle),
            "Rust C API symbol `{sym}` missing from include/karte_gpu.h"
        );
    }

    // Required symbols explicitly specified for C ABI
    let required = [
        "karte_gpu_last_error",
        "karte_gpu_backend_count",
        "karte_gpu_has_cuda",
        "karte_gpu_has_opencl",
        "karte_gpu_runtime_create",
        "karte_gpu_runtime_destroy",
        "karte_gpu_alloc",
        "karte_gpu_free",
        "karte_gpu_memcpy_h2d",
        "karte_gpu_memcpy_d2h",
        "karte_gpu_module_load_ptx",
        "karte_gpu_module_load_spirv",
        "karte_gpu_module_unload",
        "karte_gpu_module_get_kernel",
        "karte_gpu_launch_on_stream",
        "karte_gpu_stream_sync",
    ];
    for req in required {
        assert!(
            rust_symbols.contains(req),
            "required C API symbol `{req}` missing from src/c_api.rs"
        );
        assert!(
            header_src.contains(&format!("{req}(")),
            "required C API symbol `{req}` missing from include/karte_gpu.h"
        );
    }

    // Verify no Mesa rusticl hardcoding anywhere in OpenCL runtime
    let ocl_rt = std::fs::read_to_string(manifest_dir.join("src/opencl/runtime.rs")).unwrap();
    let ocl_ffi_src = std::fs::read_to_string(manifest_dir.join("src/opencl/ffi.rs")).unwrap();
    assert!(!ocl_rt.contains("rusticl_path"));
    assert!(!ocl_ffi_src.contains("libMesaOpenCL"));

    // Bidirectional check: every `karte_gpu_*(` function declared in header must exist in src/c_api.rs
    let mut header_symbols = BTreeSet::new();
    for line in header_src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('*') || trimmed.starts_with("/*") || trimmed.starts_with("//") {
            continue;
        }
        if let Some(paren) = trimmed.find('(') {
            let before_paren = trimmed[..paren].trim_end();
            if let Some(tok) = before_paren.split_whitespace().last() {
                let candidate = tok.trim_start_matches('*');
                if candidate.starts_with("karte_gpu_")
                    && candidate
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                {
                    header_symbols.insert(candidate.to_string());
                }
            }
        }
    }
    assert_eq!(
        header_symbols, rust_symbols,
        "header and Rust C API symbol sets must match identically"
    );
}

// ============================================================================
// 7. Mock dynamic CUDA & OpenCL driver end-to-end tests (real dlopen/dlsym!)
// ============================================================================

#[cfg(unix)]
#[test]
fn test_mock_cuda_driver_non_hijack_context_external_stream_cache_and_raii() {
    use std::process::Command;

    // Skip cleanly only if no C compiler is present in PATH
    if Command::new("cc").arg("--version").output().is_err() {
        return;
    }

    let tmp_dir = std::env::temp_dir().join(format!(
        "karte_mock_cuda_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let src_path = tmp_dir.join("mock_cuda.c");
    let lib_ext = if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    let lib_path = tmp_dir.join(format!("libmock_cuda.{lib_ext}"));

    let mock_c = r#"
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <stdlib.h>

typedef struct {
    int init_calls;
    int primary_ctx_retains;
    int primary_ctx_releases;
    int ctx_set_calls;
    int allocs;
    int frees;
    int h2d_calls;
    int d2h_calls;
    int h2d_async_calls;
    int d2h_async_calls;
    int module_loads;
    int module_unloads;
    int launches;
    int stream_syncs;
    int ctx_syncs;
    void* current_ctx;
    void* last_stream;
    void** last_params;
    unsigned int last_grid_x;
    unsigned int last_block_x;
    unsigned int last_smem;
} MockCudaStats;

static MockCudaStats g_stats = {0};

void mock_cuda_reset(void* initial_ctx) {
    memset(&g_stats, 0, sizeof(g_stats));
    g_stats.current_ctx = initial_ctx;
}

MockCudaStats mock_cuda_stats(void) {
    return g_stats;
}

int cuInit(unsigned int flags) { (void)flags; g_stats.init_calls++; return 0; }
int cuDeviceGetCount(int* count) { *count = 1; return 0; }
int cuDeviceGet(int* dev, int ord) { *dev = ord; return 0; }
int cuDeviceGetName(char* name, int len, int dev) {
    (void)dev;
    strncpy(name, "Mock RTX 5090", (size_t)len);
    name[len - 1] = '\0';
    return 0;
}
int cuDeviceGetAttribute(int* pi, int attrib, int dev) {
    (void)dev;
    if (attrib == 75) *pi = 8;      /* CC major */
    else if (attrib == 76) *pi = 9; /* CC minor */
    else if (attrib == 10) *pi = 32;/* warp size */
    else *pi = 128;
    return 0;
}
int cuCtxGetCurrent(void** pctx) { *pctx = g_stats.current_ctx; return 0; }
int cuCtxSetCurrent(void* ctx) { g_stats.ctx_set_calls++; g_stats.current_ctx = ctx; return 0; }
int cuDevicePrimaryCtxRetain(void** pctx, int dev) {
    (void)dev;
    g_stats.primary_ctx_retains++;
    *pctx = (void*)0xCAFE0001ULL;
    return 0;
}
int cuDevicePrimaryCtxRelease_v2(int dev) {
    (void)dev;
    g_stats.primary_ctx_releases++;
    return 0;
}
int cuMemAlloc_v2(uint64_t* dptr, size_t nbytes) {
    g_stats.allocs++;
    void* p = calloc(1, nbytes);
    *dptr = (uint64_t)(uintptr_t)p;
    return p ? 0 : 2;
}
int cuMemFree_v2(uint64_t dptr) {
    g_stats.frees++;
    free((void*)(uintptr_t)dptr);
    return 0;
}
int cuMemcpyHtoD_v2(uint64_t dst, const void* src, size_t n) {
    g_stats.h2d_calls++;
    memcpy((void*)(uintptr_t)dst, src, n);
    return 0;
}
int cuMemcpyDtoH_v2(void* dst, uint64_t src, size_t n) {
    g_stats.d2h_calls++;
    memcpy(dst, (const void*)(uintptr_t)src, n);
    return 0;
}
int cuMemcpyHtoDAsync_v2(uint64_t dst, const void* src, size_t n, void* stream) {
    g_stats.h2d_async_calls++;
    g_stats.last_stream = stream;
    memcpy((void*)(uintptr_t)dst, src, n);
    return 0;
}
int cuMemcpyDtoHAsync_v2(void* dst, uint64_t src, size_t n, void* stream) {
    g_stats.d2h_async_calls++;
    g_stats.last_stream = stream;
    memcpy(dst, (const void*)(uintptr_t)src, n);
    return 0;
}
int cuModuleLoadDataEx(void** mod, const void* img, unsigned int nopts, int* opts, void** vals) {
    (void)img; (void)nopts; (void)opts; (void)vals;
    g_stats.module_loads++;
    *mod = (void*)(uintptr_t)(0xBEEF0000ULL + (uint64_t)g_stats.module_loads);
    return 0;
}
int cuModuleUnload(void* mod) { (void)mod; g_stats.module_unloads++; return 0; }
int cuModuleGetFunction(void** func, void* mod, const char* name) {
    (void)mod; (void)name;
    *func = (void*)0xF00D0001ULL;
    return 0;
}
int cuLaunchKernel(
    void* f,
    unsigned int gx, unsigned int gy, unsigned int gz,
    unsigned int bx, unsigned int by, unsigned int bz,
    unsigned int smem,
    void* stream,
    void** params,
    void** extra
) {
    (void)f; (void)gy; (void)gz; (void)by; (void)bz; (void)extra;
    g_stats.launches++;
    g_stats.last_stream = stream;
    g_stats.last_params = params;
    g_stats.last_grid_x = gx;
    g_stats.last_block_x = bx;
    g_stats.last_smem = smem;
    return 0;
}
int cuStreamSynchronize(void* stream) { g_stats.stream_syncs++; g_stats.last_stream = stream; return 0; }
int cuCtxSynchronize(void) { g_stats.ctx_syncs++; return 0; }
int cuGetErrorString(int err, const char** pstr) {
    (void)err;
    *pstr = "mock error";
    return 0;
}
"#;
    std::fs::write(&src_path, mock_c).unwrap();

    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-O1"])
        .arg(&src_path)
        .arg("-o")
        .arg(&lib_path)
        .status()
        .expect("cc compile mock_cuda");
    assert!(status.success(), "mock_cuda.c failed to compile");

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    struct MockCudaStats {
        init_calls: i32,
        primary_ctx_retains: i32,
        primary_ctx_releases: i32,
        ctx_set_calls: i32,
        allocs: i32,
        frees: i32,
        h2d_calls: i32,
        d2h_calls: i32,
        h2d_async_calls: i32,
        d2h_async_calls: i32,
        module_loads: i32,
        module_unloads: i32,
        launches: i32,
        stream_syncs: i32,
        ctx_syncs: i32,
        current_ctx: *mut c_void,
        last_stream: *mut c_void,
        last_params: *mut *mut c_void,
        last_grid_x: u32,
        last_block_x: u32,
        last_smem: u32,
    }

    let lib = DynLib::open(lib_path.to_str().unwrap()).expect("dlopen mock_cuda");
    let reset: unsafe extern "C" fn(*mut c_void) =
        unsafe { lib.get_symbol("mock_cuda_reset") }.unwrap();
    let get_stats: unsafe extern "C" fn() -> MockCudaStats =
        unsafe { lib.get_symbol("mock_cuda_stats") }.unwrap();
    let driver = Arc::new(cuda_ffi::CudaDriver::from_lib(lib).expect("resolve all 22 CUDA symbols"));

    // --- Case A: Caller ALREADY has an active CUDA context -> MUST NOT hijack or release it ---
    let external_ctx = 0x1111_2222usize as *mut c_void;
    unsafe { reset(external_ctx) };
    {
        let rt = CudaRuntime::from_driver(Arc::clone(&driver), 0);
        let info = rt.device_info().unwrap();
        assert_eq!(info.name, "Mock RTX 5090");
        assert_eq!(info.compute_capability, (8, 9));
        assert_eq!(rt.current_context().unwrap(), external_ctx);

        // Allocate, H2D, D2H, async copy on external stream, RAII buffer drop
        let buf = rt.alloc_buffer(16).unwrap();
        let input = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        buf.copy_from_host(&input).unwrap();
        let mut output = [0u8; 16];
        buf.copy_to_host(&mut output).unwrap();
        assert_eq!(input, output);

        // Load identical PTX twice -> ModuleCache hits on 2nd load (only 1 driver load!)
        let ptx = b".version 8.0\n.target sm_89\n.visible .entry vec_add() { ret; }\n";
        let m1 = rt.load_ptx(ptx).unwrap();
        let m2 = rt.load_ptx(ptx).unwrap();
        assert_eq!(m1.raw(), m2.raw());
        assert_eq!(rt.cache_stats().hits, 1);
        assert_eq!(rt.cache_stats().misses, 1);

        // External-stream async launch: ZERO forced cuCtxSynchronize()!
        let func = m1.get_function("vec_add").unwrap();
        let ext_stream = 0xDEAD_BEEFusize as *mut c_void;
        let mut arg0: u64 = buf.device_ptr();
        let mut params: [*mut c_void; 1] = [&mut arg0 as *mut u64 as *mut c_void];
        rt.launch_on_stream(
            &func,
            LaunchConfig::new(4, 256).with_shared_mem(1024),
            ext_stream,
            &mut params,
        )
        .unwrap();

        let s = unsafe { get_stats() };
        assert_eq!(s.primary_ctx_retains, 0, "must NOT retain primary ctx when caller ctx is active");
        assert_eq!(s.ctx_set_calls, 0, "must NOT hijack caller ctx");
        assert_eq!(s.module_loads, 1, "ModuleCache must skip redundant cuModuleLoadDataEx");
        assert_eq!(s.launches, 1);
        assert_eq!(s.last_stream, ext_stream);
        assert_eq!(s.last_grid_x, 4);
        assert_eq!(s.last_block_x, 256);
        assert_eq!(s.last_smem, 1024);
        assert_eq!(s.ctx_syncs, 0, "launch_on_stream must NEVER force cuCtxSynchronize");
        assert_eq!(s.stream_syncs, 0, "launch_on_stream must NEVER force cuStreamSynchronize");

        // Explicit stream sync calls cuStreamSynchronize (still 0 cuCtxSynchronize)
        rt.stream_synchronize(ext_stream).unwrap();
        let s2 = unsafe { get_stats() };
        assert_eq!(s2.stream_syncs, 1);
        assert_eq!(s2.ctx_syncs, 0);
    }
    // After Drop: buffer freed, module unloaded, external context untouched!
    let after_a = unsafe { get_stats() };
    assert_eq!(after_a.allocs, after_a.frees, "ZERO GPU memory leaks");
    assert_eq!(
        after_a.module_loads, after_a.module_unloads,
        "ZERO CUDA module handle leaks"
    );
    assert_eq!(
        after_a.primary_ctx_releases, 0,
        "must NOT release borrowed external context"
    );

    // --- Case B: No active caller context -> retains primary ctx and releases on Drop ---
    unsafe { reset(std::ptr::null_mut()) };
    {
        let rt = CudaRuntime::from_driver(Arc::clone(&driver), 0);
        rt.init_cuda().unwrap();
        let s = unsafe { get_stats() };
        assert_eq!(s.primary_ctx_retains, 1);
        assert_eq!(s.ctx_set_calls, 1);
        assert_eq!(s.primary_ctx_releases, 0);
    }
    let after_b = unsafe { get_stats() };
    assert_eq!(
        after_b.primary_ctx_retains, after_b.primary_ctx_releases,
        "retained primary context must be released on Drop"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[cfg(unix)]
#[test]
fn test_mock_opencl_driver_device_ranking_spirv_and_raii() {
    use std::process::Command;

    if Command::new("cc").arg("--version").output().is_err() {
        return;
    }

    let tmp_dir = std::env::temp_dir().join(format!(
        "karte_mock_ocl_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let src_path = tmp_dir.join("mock_ocl.c");
    let lib_ext = if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    let lib_path = tmp_dir.join(format!("libmock_ocl.{lib_ext}"));

    let mock_c = r#"
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <stdlib.h>

typedef struct {
    int ctx_created;
    int ctx_released;
    int queue_created;
    int queue_released;
    int bufs_created;
    int bufs_released;
    int progs_il_created;
    int progs_released;
    int kernels_created;
    int kernels_released;
    int ndrange_calls;
    int finish_calls;
    void* chosen_device;
    void* last_queue;
} MockOclStats;

static MockOclStats g_ocl = {0};

MockOclStats mock_ocl_stats(void) { return g_ocl; }

static void* const PLAT1 = (void*)0x1001;
static void* const DEV_CPU = (void*)0x2001;
static void* const DEV_GPU_SPIRV = (void*)0x2002;

static int copy_str(const char* s, size_t sz, void* out, size_t* ret) {
    size_t n = strlen(s) + 1;
    if (ret) *ret = n;
    if (out && sz >= n) memcpy(out, s, n);
    return 0;
}

int clGetPlatformIDs(uint32_t n, void** plats, uint32_t* num) {
    if (num) *num = 1;
    if (plats && n >= 1) plats[0] = PLAT1;
    return 0;
}
int clGetPlatformInfo(void* p, uint32_t param, size_t sz, void* out, size_t* ret) {
    (void)p;
    if (param == 0x0902) return copy_str("Generic Vendor OpenCL", sz, out, ret);
    if (param == 0x0903) return copy_str("Generic Vendor", sz, out, ret);
    return copy_str("OpenCL 3.0", sz, out, ret);
}
int clGetDeviceIDs(void* p, uint64_t dtype, uint32_t n, void** devs, uint32_t* num) {
    (void)p; (void)dtype;
    if (num) *num = 2;
    if (devs && n >= 2) {
        devs[0] = DEV_CPU;       /* Put CPU first so ranking MUST prefer GPU+SPIR-V! */
        devs[1] = DEV_GPU_SPIRV;
    }
    return 0;
}
int clGetDeviceInfo(void* d, uint32_t param, size_t sz, void* out, size_t* ret) {
    if (param == 0x1000) { /* CL_DEVICE_TYPE */
        uint64_t t = (d == DEV_GPU_SPIRV) ? (1ULL << 2) : (1ULL << 1);
        if (out && sz >= 8) memcpy(out, &t, 8);
        if (ret) *ret = 8;
        return 0;
    }
    if (param == 0x102B) return copy_str(d == DEV_GPU_SPIRV ? "GPU-SPIRV-Device" : "CPU-Device", sz, out, ret);
    if (param == 0x102C) return copy_str("VendorX", sz, out, ret);
    if (param == 0x102F) return copy_str(d == DEV_GPU_SPIRV ? "OpenCL 3.0" : "OpenCL 1.2", sz, out, ret);
    if (param == 0x105B) return copy_str(d == DEV_GPU_SPIRV ? "SPIR-V_1.5" : "", sz, out, ret);
    if (param == 0x1002) { uint32_t cu = 64; if (out && sz >= 4) memcpy(out, &cu, 4); return 0; }
    if (param == 0x1004) { size_t wg = 256; if (out && sz >= sizeof(size_t)) memcpy(out, &wg, sizeof(size_t)); return 0; }
    return 0;
}
void* clCreateContext(const intptr_t* props, uint32_t n, const void** devs, const void* cb, void* ud, int* err) {
    (void)props; (void)n; (void)cb; (void)ud;
    g_ocl.ctx_created++;
    g_ocl.chosen_device = (void*)devs[0];
    if (err) *err = 0;
    return (void*)0x3001;
}
int clReleaseContext(void* c) { (void)c; g_ocl.ctx_released++; return 0; }
void* clCreateCommandQueueWithProperties(void* c, void* d, const uint64_t* props, int* err) {
    (void)c; (void)d; (void)props;
    g_ocl.queue_created++;
    if (err) *err = 0;
    return (void*)0x4001;
}
int clReleaseCommandQueue(void* q) { (void)q; g_ocl.queue_released++; return 0; }
void* clCreateBuffer(void* c, uint64_t flags, size_t sz, void* hp, int* err) {
    (void)c; (void)flags; (void)hp;
    g_ocl.bufs_created++;
    if (err) *err = 0;
    return calloc(1, sz);
}
int clReleaseMemObject(void* m) { g_ocl.bufs_released++; free(m); return 0; }
int clEnqueueWriteBuffer(void* q, void* m, uint32_t blk, size_t off, size_t sz, const void* src, uint32_t nw, const void** wl, void** ev) {
    (void)q; (void)blk; (void)nw; (void)wl; (void)ev;
    memcpy((char*)m + off, src, sz);
    return 0;
}
int clEnqueueReadBuffer(void* q, void* m, uint32_t blk, size_t off, size_t sz, void* dst, uint32_t nw, const void** wl, void** ev) {
    (void)q; (void)blk; (void)nw; (void)wl; (void)ev;
    memcpy(dst, (const char*)m + off, sz);
    return 0;
}
void* clCreateProgramWithIL(void* c, const void* il, size_t len, int* err) {
    (void)c; (void)il; (void)len;
    g_ocl.progs_il_created++;
    if (err) *err = 0;
    return (void*)0x5001;
}
void* clCreateProgramWithSource(void* c, uint32_t cnt, const char** s, const size_t* l, int* err) {
    (void)c; (void)cnt; (void)s; (void)l;
    if (err) *err = 0;
    return (void*)0x5002;
}
int clBuildProgram(void* p, uint32_t n, const void** d, const char* opt, const void* cb, void* ud) {
    (void)p; (void)n; (void)d; (void)opt; (void)cb; (void)ud;
    return 0;
}
int clGetProgramBuildInfo(void* p, void* d, uint32_t param, size_t sz, void* out, size_t* ret) {
    (void)p; (void)d; (void)param;
    return copy_str("", sz, out, ret);
}
int clReleaseProgram(void* p) { (void)p; g_ocl.progs_released++; return 0; }
void* clCreateKernel(void* p, const char* name, int* err) {
    (void)p; (void)name;
    g_ocl.kernels_created++;
    if (err) *err = 0;
    return (void*)0x6001;
}
int clReleaseKernel(void* k) { (void)k; g_ocl.kernels_released++; return 0; }
int clSetKernelArg(void* k, uint32_t idx, size_t sz, const void* val) {
    (void)k; (void)idx; (void)sz; (void)val;
    return 0;
}
int clEnqueueNDRangeKernel(void* q, void* k, uint32_t dim, const size_t* off, const size_t* gws, const size_t* lws, uint32_t nw, const void** wl, void** ev) {
    (void)k; (void)dim; (void)off; (void)gws; (void)lws; (void)nw; (void)wl; (void)ev;
    g_ocl.ndrange_calls++;
    g_ocl.last_queue = q;
    return 0;
}
int clFinish(void* q) { (void)q; g_ocl.finish_calls++; return 0; }
int clFlush(void* q) { (void)q; return 0; }
"#;
    std::fs::write(&src_path, mock_c).unwrap();
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-O1"])
        .arg(&src_path)
        .arg("-o")
        .arg(&lib_path)
        .status()
        .expect("cc compile mock_ocl");
    assert!(status.success(), "mock_ocl.c failed to compile");

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    struct MockOclStats {
        ctx_created: i32,
        ctx_released: i32,
        queue_created: i32,
        queue_released: i32,
        bufs_created: i32,
        bufs_released: i32,
        progs_il_created: i32,
        progs_released: i32,
        kernels_created: i32,
        kernels_released: i32,
        ndrange_calls: i32,
        finish_calls: i32,
        chosen_device: *mut c_void,
        last_queue: *mut c_void,
    }

    let lib = DynLib::open(lib_path.to_str().unwrap()).expect("dlopen mock_ocl");
    let get_stats: unsafe extern "C" fn() -> MockOclStats =
        unsafe { lib.get_symbol("mock_ocl_stats") }.unwrap();
    let driver = Arc::new(ocl_ffi::OpenClDriver::from_lib(lib).expect("resolve OpenCL symbols"));

    {
        let rt = OpenClRuntime::from_driver(Arc::clone(&driver), 0);
        let info = rt.device_info().unwrap();
        // Ranking MUST pick GPU + SPIR-V over CPU even though CPU was listed first!
        assert_eq!(info.device_name, "GPU-SPIRV-Device");
        assert!(info.is_gpu);
        assert!(info.supports_spirv);

        let buf = rt.alloc_buffer(32).unwrap();
        assert_ne!(buf.device_ptr(), 0);

        let spirv_words = [0x0723_0203u32, 0x0001_0500, 0, 1, 0];
        let p1 = rt.load_spirv(&spirv_words).unwrap();
        let p2 = rt.load_spirv(&spirv_words).unwrap();
        assert_eq!(p1.raw(), p2.raw(), "ModuleCache must deduplicate SPIR-V loads");

        let kernel = p1.create_kernel("add_kernel").unwrap();
        let ext_queue = 0x7777_8888usize as *mut c_void;
        let mut arg0 = buf.device_ptr();
        let mut params = [&mut arg0 as *mut u64 as *mut c_void];
        unsafe {
            rt.launch_on_queue_raw(
                kernel.raw(),
                LaunchConfig::new(2, 64),
                ext_queue,
                params.as_mut_ptr(),
                params.len(),
            )
            .unwrap();
        }
        let s = unsafe { get_stats() };
        assert_eq!(s.progs_il_created, 1);
        assert_eq!(s.ndrange_calls, 1);
        assert_eq!(s.last_queue, ext_queue);
        assert_eq!(s.finish_calls, 0, "async launch must NOT force clFinish");
    }

    let after = unsafe { get_stats() };
    assert_eq!(after.bufs_created, after.bufs_released, "ZERO cl_mem leaks");
    assert_eq!(after.kernels_created, after.kernels_released, "ZERO cl_kernel leaks");
    assert_eq!(after.progs_il_created, after.progs_released, "ZERO cl_program leaks");
    assert_eq!(after.queue_created, after.queue_released, "ZERO cl_command_queue leaks");
    assert_eq!(after.ctx_created, after.ctx_released, "ZERO cl_context leaks");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

