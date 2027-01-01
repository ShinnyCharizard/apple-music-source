//! FairPlay sample decryption and native Apple Account authentication via libhybris.
//!
//! Platform-independent domain types live in [`types`] and compile on every target.
//! The native driver compiles on `x86_64` Linux (libhybris) and Windows (libhybris-win).

pub mod types;

/// A path as the bytes Apple's code takes: the raw name on Unix, UTF-8 on Windows.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn path_bytes(path: &std::path::Path) -> &[u8] {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    }
    #[cfg(windows)]
    {
        path.to_str().unwrap_or_default().as_bytes()
    }
}

/// Completes a recorded sign-out after the worker has exited. Windows cannot delete files that
/// Apple's library holds open, so the worker's own attempt fails there. True when a recorded
/// request was completed.
#[cfg(windows)]
pub fn finish_sign_out(base_dir: &std::path::Path) -> Result<bool, String> {
    let _lock = session::lock(base_dir).map_err(|e| e.to_string())?;
    signout::complete(base_dir)
        .map(|done| done.is_some())
        .map_err(|e| e.to_string())
}

/// Whether this Windows and CPU can run Apple's libraries; the reason when they cannot.
#[cfg(windows)]
pub fn windows_supported() -> Result<(), String> {
    android::windows::supported()
}

pub use types::{
    AccountError, DecryptError, DrmAccount, DrmAuthStep, LosslessStatus, Paths, SampleDecryptor,
};

#[cfg(any(target_os = "linux", windows))]
mod account;
#[cfg(any(target_os = "linux", windows))]
mod android;
#[cfg(any(target_os = "linux", windows))]
mod ffi;
#[cfg(any(target_os = "linux", windows))]
mod linux;
#[cfg(any(target_os = "linux", windows))]
mod session;
#[cfg(any(target_os = "linux", windows))]
mod signin;
#[cfg(any(target_os = "linux", windows))]
mod signout;

#[cfg(any(target_os = "linux", windows))]
pub use account::Account;
#[cfg(any(target_os = "linux", windows))]
pub use linux::*;
