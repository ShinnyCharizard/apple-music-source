//! FairPlay component installer, worker protocol, worker mode, and supervisor.

pub mod installer;
pub mod manifest;
pub mod protocol;
pub mod runtime;
pub mod supervisor;
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub mod worker;
#[cfg(any(windows, test))]
mod wsl_session;
