// SPDX-License-Identifier: MIT
//! Minimal C ABI version shim for `libatomical.so`.

use std::ffi::c_char;

/// ABI revision for the C shim.
pub const ATOMICAL_ABI_VERSION: u32 = 1;

static VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();

/// Returns the ABI revision of `libatomical.so`.
#[no_mangle]
pub extern "C" fn atomical_abi_version() -> u32 {
    ATOMICAL_ABI_VERSION
}

/// Returns the packed crate version (`major << 16 | minor << 8 | patch`).
#[no_mangle]
pub extern "C" fn atomical_version() -> u32 {
    let major = env!("CARGO_PKG_VERSION_MAJOR").parse::<u32>().unwrap_or(0);
    let minor = env!("CARGO_PKG_VERSION_MINOR").parse::<u32>().unwrap_or(0);
    let patch = env!("CARGO_PKG_VERSION_PATCH").parse::<u32>().unwrap_or(0);
    (major << 16) | (minor << 8) | patch
}

/// Default installed path for `libatomical.so`.
pub const DEFAULT_ATOMICAL_LIBRARY: &str = "/usr/local/lib/bwliss/libatomical.so";
/// Environment variable overriding the `libatomical.so` path.
pub const ATOMICAL_LIBRARY_ENV: &str = "BWLISS_ATOMICAL_LIBRARY";

/// Returns the crate version as a NUL-terminated static UTF-8 string.
#[no_mangle]
pub extern "C" fn atomical_version_string() -> *const c_char {
    VERSION_CSTR.as_ptr().cast()
}

/// Loads `libatomical.so` from `BWLISS_ATOMICAL_LIBRARY` or
/// `/usr/local/lib/bwliss/libatomical.so` and verifies its ABI version.
pub fn verify_shared_library() -> Result<u32, String> {
    let path = std::env::var_os(ATOMICAL_LIBRARY_ENV)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_ATOMICAL_LIBRARY));
    let c_path = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| format!("invalid library path: {}", path.display()))?;
    // SAFETY: `c_path` is a valid NUL-terminated string.
    let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return Err(format!("could not dlopen {}", path.display()));
    }
    let sym = c"atomical_abi_version";
    // SAFETY: `handle` is non-null and `sym` is NUL-terminated.
    let raw = unsafe { libc::dlsym(handle, sym.as_ptr()) };
    if raw.is_null() {
        unsafe { libc::dlclose(handle) };
        return Err(format!("missing atomical_abi_version in {}", path.display()));
    }
    // SAFETY: symbol matches `extern "C" fn() -> u32`.
    let abi_fn: extern "C" fn() -> u32 = unsafe { std::mem::transmute(raw) };
    let abi = abi_fn();
    unsafe { libc::dlclose(handle) };
    if abi != ATOMICAL_ABI_VERSION {
        return Err(format!(
            "ABI mismatch in {}: got {abi}, expected {ATOMICAL_ABI_VERSION}",
            path.display()
        ));
    }
    Ok(abi)
}
