//! Platform-independent FairPlay domain types shared between the worker and host.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Runtime readiness and authentication state reported by the FairPlay session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LosslessStatus {
    /// FairPlay libraries are installed and the worker backend is available.
    pub available: bool,
    /// A FairPlay session is signed in and ready to issue keys and playlists.
    pub active: bool,
    /// A saved session exists on disk and is still restoring in the background.
    pub restoring: bool,
    pub detail: String,
}

/// Outcome of a sign-in, code submission, or code resend step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DrmAuthStep {
    Done,
    /// Apple sent a six-digit verification code to the user's trusted devices.
    NeedsCode,
    /// The submitted code failed or timed out; user may retry or request a new code.
    CodeRetry {
        expired: bool,
    },
    Failed(String),
}

/// Account tokens read from an active FairPlay session.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrmAccount {
    /// `Media-User-Token` (`MUSIC_TOKEN`) issued by Apple's native session.
    pub media_user_token: String,
    /// Numeric storefront identifier (e.g. `"143441"`).
    pub storefront_id: String,
}

impl std::fmt::Debug for DrmAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrmAccount")
            .field(
                "media_user_token",
                if self.media_user_token.is_empty() {
                    &"<empty>"
                } else {
                    &"<redacted>"
                },
            )
            .field("storefront_id", &self.storefront_id)
            .finish()
    }
}

/// Errors returned by account lifecycle operations (`wait_fairplay`, `sign_out`, `account`).
#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error("not signed in")]
    Unauthorized,
    #[error("engine: {0}")]
    Engine(String),
}

/// Errors returned by [`SampleDecryptor`].
#[derive(Debug, thiserror::Error)]
pub enum DecryptError {
    #[error("decrypt: {0}")]
    Decrypt(String),
    /// The FairPlay key context was invalidated by a lease refresh; reopen and retry.
    #[error("FairPlay key context is stale")]
    StaleKey,
}

/// Sample-level CBCS decryption contract consumed by streaming pipelines and tests.
pub trait SampleDecryptor {
    fn open_key(&mut self, adam_id: &str, key_uri: &str) -> Result<(), DecryptError>;
    fn warm_key(&self, adam_id: &str, key_uri: &str) {
        let _ = (adam_id, key_uri);
    }
    fn decrypt(&mut self, data: &mut [u8]) -> Result<(), DecryptError>;
}

/// Explicit filesystem locations for the FairPlay worker.
///
/// The host plugin passes absolute paths derived strictly from the host's
/// `data_dir`, `cache_dir`, and executable directory so native, Flatpak, and
/// WSL2 installs work identically without assuming `$HOME` or XDG layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paths {
    /// Path to `libhybris-core.so`.
    pub library: PathBuf,
    /// Directory containing the hybris linker shim (`q.so`).
    pub linker_dir: PathBuf,
    /// Directory containing the 22 downloaded Apple Android `.so` files and 3 stubs.
    pub lib64_dir: PathBuf,
    /// Private session directory (`device-id`, `session-ready`, `MUSIC_TOKEN`, `mpl_db/`).
    pub base_dir: PathBuf,
}

impl Paths {
    pub fn new(
        library: PathBuf,
        linker_dir: PathBuf,
        lib64_dir: PathBuf,
        base_dir: PathBuf,
    ) -> Self {
        Self {
            library,
            linker_dir,
            lib64_dir,
            base_dir,
        }
    }
}
