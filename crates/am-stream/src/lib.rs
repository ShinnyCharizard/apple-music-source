//! Apple Music HLS/fMP4 CBCS decryption and seekable audio containers for the player.
//!
//! - ALAC (16/24-bit, up to 192 kHz): decoded directly to exact integer PCM (`i16`/`i24`)
//!   and served as a seekable virtual WAV (`Accept-Ranges: bytes`).
//! - AAC-LC (`mp4a`) and Dolby Atmos (`ec-3` with `dec3`): decrypted samples laid into a
//!   non-fragmented virtual M4A (`Accept-Ranges: bytes`) so the host decoder opens in one
//!   read without walking every `moof`, seeks directly by segment, and decodes AAC or
//!   multichannel E-AC-3 natively.
//! - One global 32 MiB segment budget shared across all open streams (Tidal 0.3.2 model).

#![forbid(unsafe_code)]

pub mod alac;
pub mod asset;
pub mod budget;
pub mod cbcs;
pub mod fmp4;
pub mod hls;
pub mod m4a;

pub use am_fairplay::{DecryptError, SampleDecryptor};

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Want {
    /// Dolby Atmos (E-AC-3 / `ec-3` with `dec3` box).
    Atmos,
    /// Lossless ALAC; `hi_res = false` caps at 48 kHz.
    Alac { hi_res: bool },
    /// Stereo AAC-LC (`mp4a.40.2`, 256 kbps).
    Aac,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Atmos,
    Alac,
    Aac,
}

impl Codec {
    /// the host-facing codec name (`"eac3"`, `"alac"`, `"aac"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::Atmos => "eac3",
            Codec::Alac => "alac",
            Codec::Aac => "aac",
        }
    }

    pub fn fourcc(self) -> [u8; 4] {
        match self {
            Codec::Atmos => *b"ec-3",
            Codec::Alac => *b"alac",
            Codec::Aac => *b"mp4a",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("network: {0}")]
    Http(String),
    #[error("HTTP {0}")]
    Status(u16),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("playlist: {0}")]
    Playlist(String),
    #[error("mp4: {0}")]
    Mp4(String),
    #[error("decrypt: {0}")]
    Decrypt(String),
    /// FairPlay key context invalidated by a lease refresh; reopen and retry.
    #[error("FairPlay key context is stale")]
    StaleKey,
    #[error("decode: {0}")]
    Decode(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
}

impl From<DecryptError> for Error {
    fn from(e: DecryptError) -> Self {
        match e {
            DecryptError::Decrypt(msg) => Error::Decrypt(msg),
            DecryptError::StaleKey => Error::StaleKey,
        }
    }
}

impl Error {
    pub fn is_transient(&self) -> bool {
        matches!(self, Error::Http(_) | Error::Io(_))
            || matches!(self, Error::Status(s) if *s == 429 || *s >= 500)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(300), Duration::from_millis(1200)];

pub(crate) fn retry<T>(what: &str, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut delays = RETRY_DELAYS.iter();
    loop {
        match f() {
            Err(e) if e.is_transient() => match delays.next() {
                Some(delay) => {
                    log::warn!("{what} failed ({e}), retrying");
                    std::thread::sleep(*delay);
                }
                None => return Err(e),
            },
            other => return other,
        }
    }
}

/// Shared blocking HTTPS client for Apple CDN playlists and fMP4 byte ranges.
/// Falls back to Mozilla's bundled root certificates when system certificates are unreadable.
pub fn http_client() -> Result<reqwest::blocking::Client> {
    let options = || {
        reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .https_only(true)
            .pool_max_idle_per_host(6)
            .pool_idle_timeout(Duration::from_secs(90))
    };
    options()
        .build()
        .or_else(|_| {
            let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
                .iter()
                .filter_map(|root| reqwest::Certificate::from_der(root).ok());
            options().tls_certs_only(roots).build()
        })
        .map_err(|e| Error::Http(e.to_string()))
}
