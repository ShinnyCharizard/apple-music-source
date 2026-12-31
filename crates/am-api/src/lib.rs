//! Apple Music web API client and automatic public developer JWT bootstrap.
//!
//! No third-party token service is used. The public MusicKit web developer JWT
//! is discovered from `music.apple.com` and cached in the plugin's `cache_dir`
//! with mode `0600` on Unix.

#![forbid(unsafe_code)]

pub mod client;
pub mod devtoken;

pub use client::{
    build_http_client, ApiClient, ApiError, HttpResponse, HttpTransport, ReqwestTransport,
    UserTokenRefresher,
};
pub use devtoken::{
    decode_jwt_exp, find_bundle_path, is_ascii_graphic, is_token_fresh, select_developer_token,
    DevTokenCache,
};
