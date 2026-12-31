//! Public MusicKit web developer JWT extraction and bounded on-disk cache.

use base64::Engine;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

const FRESH_SLACK_SECS: u64 = 60 * 60;

static BUNDLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)/assets/index([~-])[A-Za-z0-9_-]+\.js"#).unwrap());
static JWT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+").unwrap());

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedDevToken {
    pub token: String,
    pub exp: u64,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn is_ascii_graphic(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

pub fn decode_jwt_claims(token: &str) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

pub fn decode_jwt_exp(token: &str) -> Option<u64> {
    decode_jwt_claims(token)?.get("exp")?.as_u64()
}

pub fn is_token_fresh(exp: u64, now_secs: u64) -> bool {
    exp > now_secs.saturating_add(FRESH_SLACK_SECS)
}

/// Picks the MusicKit web developer JWT (`iss == "AMPWebPlay"`) from a
/// `music.apple.com` JS bundle, falling back to the first JWT carrying `exp`.
pub fn select_developer_token(js: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    for found in JWT_RE.find_iter(js) {
        let token = found.as_str();
        let Some(claims) = decode_jwt_claims(token) else {
            continue;
        };
        if claims.get("exp").and_then(|v| v.as_u64()).is_none() {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(token.to_owned());
        }
        if claims.get("iss").and_then(|v| v.as_str()) == Some("AMPWebPlay") {
            return Some(token.to_owned());
        }
    }
    fallback
}

/// Extracts the main web player JS bundle path from `music.apple.com` HTML.
/// Prefers `/assets/index~*.js`, falling back to `/assets/index-*.js`.
pub fn find_bundle_path(html: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    for cap in BUNDLE_RE.captures_iter(html) {
        let full = cap.get(0)?.as_str();
        let sep = cap.get(1)?.as_str();
        if sep == "~" {
            return Some(full.to_owned());
        }
        if fallback.is_none() {
            fallback = Some(full.to_owned());
        }
    }
    fallback
}

/// Private cache file for the public developer JWT (`cache_dir/devtoken.json`).
#[derive(Clone, Debug)]
pub struct DevTokenCache {
    path: PathBuf,
}

impl DevTokenCache {
    pub fn new(cache_dir: &Path) -> Self {
        Self {
            path: cache_dir.join("devtoken.json"),
        }
    }

    pub fn read(&self) -> Option<CachedDevToken> {
        let bytes = fs::read(&self.path).ok()?;
        if bytes.len() > 64 * 1024 {
            return None;
        }
        let parsed: CachedDevToken = serde_json::from_slice(&bytes).ok()?;
        if is_ascii_graphic(&parsed.token) && is_token_fresh(parsed.exp, now_unix_secs()) {
            Some(parsed)
        } else {
            None
        }
    }

    pub fn write(&self, entry: &CachedDevToken) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let payload = serde_json::to_vec(entry)?;
        write_private(&tmp, &payload)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn clear(&self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_jwt(iss: &str, exp: u64) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"ES256","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"iss":"{iss}","exp":{exp}}}"#));
        format!("{header}.{payload}.sig123456")
    }

    #[test]
    fn finds_tilde_bundle_before_dash_bundle() {
        let html = r#"<script src="/assets/index-abc123.js"></script><script src="/assets/index~def456.js"></script>"#;
        assert_eq!(
            find_bundle_path(html).as_deref(),
            Some("/assets/index~def456.js")
        );
    }

    #[test]
    fn prefers_amp_web_play_jwt() {
        let other = fake_jwt("OtherService", 2_000_000_000);
        let amp = fake_jwt("AMPWebPlay", 2_000_000_500);
        let js = format!("var a='{other}'; var b='{amp}';");
        assert_eq!(select_developer_token(&js), Some(amp));
    }

    #[test]
    fn caches_and_reads_fresh_token() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DevTokenCache::new(dir.path());
        let exp = now_unix_secs() + 7200;
        let token = fake_jwt("AMPWebPlay", exp);
        cache
            .write(&CachedDevToken {
                token: token.clone(),
                exp,
            })
            .unwrap();
        let loaded = cache.read().unwrap();
        assert_eq!(loaded.token, token);
        assert_eq!(loaded.exp, exp);
    }
}
