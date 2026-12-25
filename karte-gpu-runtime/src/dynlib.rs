//! Zero-dependency dynamic shared library loader.
//!
//! Uses POSIX `dlopen`/`dlsym`/`dlclose` on Unix (Linux, macOS, BSDs) and
//! `LoadLibraryA`/`GetProcAddress`/`FreeLibrary` on Windows.

use std::ffi::{c_void, CString};

use crate::error::GpuError;

/// Owning handle to a dynamically loaded native library (`dlopen` / `LoadLibraryA`).
///
/// Automatically closes the library handle on `Drop`.
pub struct DynLib {
    handle: *mut c_void,
    loaded_name: String,
}

// Library handles from dlopen / LoadLibraryA are process-wide and safe to share across threads.
unsafe impl Send for DynLib {}
unsafe impl Sync for DynLib {}

impl DynLib {
    /// Attempt to open a single library path/soname.
    pub fn open(name: &str) -> Result<Self, GpuError> {
        let c_name = CString::new(name)
            .map_err(|_| GpuError::InvalidArgument(format!("library name contains NUL: {name}")))?;

        let handle = platform::open_raw(&c_name)?;
        Ok(Self {
            handle,
            loaded_name: name.to_string(),
        })
    }

    /// Try opening each candidate path/soname in order, returning the first that succeeds.
    pub fn open_first(candidates: &[&str]) -> Result<Self, GpuError> {
        let mut last_err = None;
        for &candidate in candidates {
            match Self::open(candidate) {
                Ok(lib) => return Ok(lib),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            GpuError::DriverNotFound("no candidate library paths provided".to_string())
        }))
    }

    /// Name/path of the library that was successfully loaded.
    pub fn loaded_name(&self) -> &str {
        &self.loaded_name
    }

    /// Raw OS handle (`void*` from `dlopen` or `HMODULE` from `LoadLibraryA`).
    pub fn raw_handle(&self) -> *mut c_void {
        self.handle
    }

    /// Resolve a raw symbol pointer by exact C name.
    pub fn get_raw_symbol(&self, symbol: &str) -> Result<*mut c_void, GpuError> {
        let c_sym = CString::new(symbol)
            .map_err(|_| GpuError::InvalidArgument(format!("symbol contains NUL: {symbol}")))?;
        platform::get_symbol_raw(self.handle, &c_sym, symbol)
    }

    /// Resolve a typed function pointer from the loaded library.
    ///
    /// # Safety
    /// The caller must ensure `T` has the exact ABI and signature of the exported C symbol.
    pub unsafe fn get_symbol<T: Copy>(&self, symbol: &str) -> Result<T, GpuError> {
        debug_assert_eq!(
            std::mem::size_of::<T>(),
            std::mem::size_of::<*mut c_void>(),
            "symbol target type must be a function or data pointer"
        );
        let ptr = self.get_raw_symbol(symbol)?;
        Ok(std::mem::transmute_copy::<*mut c_void, T>(&ptr))
    }

    /// Try resolving the first available symbol from `alternatives`.
    ///
    /// Useful for versioned CUDA symbols (e.g. `cuDevicePrimaryCtxRelease_v2` vs `cuDevicePrimaryCtxRelease`).
    ///
    /// # Safety
    /// The caller must ensure `T` matches the exact ABI and signature of every alternative symbol.
    pub unsafe fn get_symbol_any<T: Copy>(&self, alternatives: &[&str]) -> Result<T, GpuError> {
        let mut last_err = None;
        for &sym in alternatives {
            match self.get_symbol::<T>(sym) {
                Ok(f) => return Ok(f),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| GpuError::SymbolNotFound("<empty>".to_string())))
    }
}

impl Drop for DynLib {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            platform::close_raw(self.handle);
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::ffi::CStr;

    pub fn open_raw(name: &CString) -> Result<*mut c_void, GpuError> {
        // SAFETY: `name` is a valid NUL-terminated C string.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if handle.is_null() {
            let err_msg = unsafe {
                let ptr = libc::dlerror();
                if ptr.is_null() {
                    format!("dlopen failed for {}", name.to_string_lossy())
                } else {
                    CStr::from_ptr(ptr).to_string_lossy().into_owned()
                }
            };
            return Err(GpuError::DriverNotFound(err_msg));
        }
        Ok(handle)
    }

    pub fn get_symbol_raw(
        handle: *mut c_void,
        c_sym: &CString,
        sym_name: &str,
    ) -> Result<*mut c_void, GpuError> {
        // SAFETY: `handle` is a live dlopen handle and `c_sym` is NUL-terminated.
        let ptr = unsafe { libc::dlsym(handle, c_sym.as_ptr()) };
        if ptr.is_null() {
            return Err(GpuError::SymbolNotFound(sym_name.to_string()));
        }
        Ok(ptr)
    }

    pub fn close_raw(handle: *mut c_void) {
        // SAFETY: `handle` was obtained from `dlopen` and is closed once on Drop.
        unsafe {
            libc::dlclose(handle);
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::raw::c_char;

    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    pub fn open_raw(name: &CString) -> Result<*mut c_void, GpuError> {
        // SAFETY: `name` is NUL-terminated.
        let handle = unsafe { LoadLibraryA(name.as_ptr()) };
        if handle.is_null() {
            return Err(GpuError::DriverNotFound(format!(
                "LoadLibraryA failed for {}",
                name.to_string_lossy()
            )));
        }
        Ok(handle)
    }

    pub fn get_symbol_raw(
        handle: *mut c_void,
        c_sym: &CString,
        sym_name: &str,
    ) -> Result<*mut c_void, GpuError> {
        // SAFETY: `handle` is a valid HMODULE and `c_sym` is NUL-terminated.
        let ptr = unsafe { GetProcAddress(handle, c_sym.as_ptr()) };
        if ptr.is_null() {
            return Err(GpuError::SymbolNotFound(sym_name.to_string()));
        }
        Ok(ptr)
    }

    pub fn close_raw(handle: *mut c_void) {
        // SAFETY: `handle` was obtained from `LoadLibraryA` and is closed once on Drop.
        unsafe {
            let _ = FreeLibrary(handle);
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::*;

    pub fn open_raw(name: &CString) -> Result<*mut c_void, GpuError> {
        Err(GpuError::DriverNotFound(format!(
            "dynamic loading unsupported on this platform ({})",
            name.to_string_lossy()
        )))
    }

    pub fn get_symbol_raw(
        _handle: *mut c_void,
        _c_sym: &CString,
        sym_name: &str,
    ) -> Result<*mut c_void, GpuError> {
        Err(GpuError::SymbolNotFound(sym_name.to_string()))
    }

    pub fn close_raw(_handle: *mut c_void) {}
}
