//! FairPlay sample decryption and native Apple Account authentication via libhybris.
//!
//! Platform-independent domain types live in [`types`] and compile on every target.
//! The native libhybris driver compiles on Linux (`x86_64`) where the worker executes
//! (directly on Linux, or inside WSL2 on Windows).

pub mod types;

pub use types::{
    AccountError, DecryptError, DrmAccount, DrmAuthStep, LosslessStatus, Paths, SampleDecryptor,
};

#[cfg(target_os = "linux")]
mod account;
#[cfg(target_os = "linux")]
mod android;
#[cfg(target_os = "linux")]
mod ffi;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod session;
#[cfg(target_os = "linux")]
mod signin;
#[cfg(target_os = "linux")]
mod signout;

#[cfg(target_os = "linux")]
pub use account::Account;
#[cfg(target_os = "linux")]
pub use linux::*;
