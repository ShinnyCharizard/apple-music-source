//! Bounded HTTPS client for `amp-api.music.apple.com` and `music.apple.com`.

use crate::devtoken::{
    decode_jwt_exp, find_bundle_path, is_ascii_graphic, is_token_fresh, now_unix_secs,
    select_developer_token, CachedDevToken, DevTokenCache,
};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use url::Url;

const API_BASE: &str = "https://amp-api.music.apple.com";
const CLASSICAL_BASE: &str = "https://classical.music.apple.com";
const BROWSE_URL: &str = "https://music.apple.com/us/browse";
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MAX_REDIRECTS: usize = 5;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const ALLOWED_API_HOSTS: &[&str] = &[
    "amp-api.music.apple.com",
    "play.itunes.apple.com",
    "universal-activity-service.itunes.apple.com",
];
const ALLOWED_BROWSE_HOSTS: &[&str] = &["music.apple.com"];
const ALLOWED_CLASSICAL_HOSTS: &[&str] = &["classical.music.apple.com"];

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("network access is disabled for this plugin")]
    NetworkDisabled,
    #[error("not signed in to Apple Music")]
    Unauthorized,
    #[error("Apple Music rejected authorization (HTTP {0})")]
    AuthRejected(u16),
    #[error("Apple Music rate limited requests; retry after {0}s")]
    RateLimited(u64),
    #[error("Apple Music service outage (HTTP {0})")]
    ServiceOutage(u16),
    #[error("Apple Music returned HTTP {0}")]
    HttpStatus(u16),
    #[error("refused request host: {0}")]
    HostNotAllowed(String),
    #[error("network request failed: {0}")]
    Transport(String),
    #[error("invalid response: {0}")]
    InvalidResponse(String),
}

#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

/// Pluggable HTTP transport so tests exercise all retry/auth/allowlist paths offline.
pub trait HttpTransport: Send + Sync {
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, ApiError>;
}

/// Builds a blocking HTTPS client trusting the system's certificates, falling back
/// to Mozilla's bundled root certificates if system certificates cannot be read
/// inside a restricted sandbox (e.g. openSUSE's symlinked `/etc/ssl/certs`).
pub fn build_http_client(
    options: impl Fn() -> reqwest::blocking::ClientBuilder,
) -> reqwest::Result<reqwest::blocking::Client> {
    options().build().or_else(|_| {
        let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|root| reqwest::Certificate::from_der(root).ok());
        options().tls_certs_only(roots).build()
    })
}

/// Production blocking `reqwest` transport with explicit timeouts and no automatic redirects.
pub struct ReqwestTransport {
    client: reqwest::blocking::Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, ApiError> {
        let client = build_http_client(|| {
            reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none())
                .https_only(true)
        })
        .map_err(|e| ApiError::Transport(e.to_string()))?;
        Ok(Self { client })
    }
}

impl HttpTransport for ReqwestTransport {
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, ApiError> {
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        let mut req = self.client.request(method, url);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(payload) = body {
            req = req.body(payload.to_vec());
        }
        let mut resp = req
            .send()
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let mut resp_headers = HashMap::new();
        for (k, v) in resp.headers() {
            if let Ok(text) = v.to_str() {
                resp_headers.insert(k.as_str().to_ascii_lowercase(), text.to_owned());
            }
        }
        let mut buf = Vec::new();
        resp.by_ref()
            .take((MAX_BODY_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        if buf.len() > MAX_BODY_BYTES {
            return Err(ApiError::InvalidResponse(
                "response exceeded size limit".into(),
            ));
        }
        Ok(HttpResponse {
            status,
            headers: resp_headers,
            body: buf,
        })
    }
}

#[derive(Default)]
struct ClientState {
    dev_token: Option<CachedDevToken>,
    media_user_token: String,
    storefront: String,
    language: String,
    network_enabled: bool,
    cooldown_until: Option<Instant>,
}

const MAX_IN_FLIGHT_API: usize = 2;
const DEFAULT_PACING: Duration = Duration::from_millis(90);

struct ApiPacer {
    in_flight: usize,
    last_request: Option<Instant>,
}

struct PacerPermit<'a> {
    lock: &'a Mutex<ApiPacer>,
    cond: &'a Condvar,
}

impl Drop for PacerPermit<'_> {
    fn drop(&mut self) {
        let mut guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        guard.in_flight = guard.in_flight.saturating_sub(1);
        self.cond.notify_one();
    }
}

/// Callback invoked when Apple Music rejects an expired `Media-User-Token` (HTTP 401),
/// returning a newly minted `Media-User-Token` from the FairPlay session when available.
pub type UserTokenRefresher = Arc<dyn Fn() -> Option<String> + Send + Sync>;

struct RefreshGate {
    last_attempt: Option<Instant>,
    refresher: Option<UserTokenRefresher>,
}

/// Authenticated Apple Music API client driven by the single FairPlay `MUSIC_TOKEN`.
pub struct ApiClient {
    transport: Arc<dyn HttpTransport>,
    cache: DevTokenCache,
    state: Mutex<ClientState>,
    refresh_gate: Mutex<RefreshGate>,
    pacer: Mutex<ApiPacer>,
    pacer_cond: Condvar,
    pacing: Duration,
}

impl ApiClient {
    pub fn new(cache_dir: &Path) -> Result<Self, ApiError> {
        let transport = Arc::new(ReqwestTransport::new()?);
        let mut client = Self::with_transport(cache_dir, transport);
        client.pacing = DEFAULT_PACING;
        Ok(client)
    }

    pub fn with_transport(cache_dir: &Path, transport: Arc<dyn HttpTransport>) -> Self {
        let cache = DevTokenCache::new(cache_dir);
        let dev_token = cache.read();
        Self {
            transport,
            cache,
            state: Mutex::new(ClientState {
                dev_token,
                media_user_token: String::new(),
                storefront: String::new(),
                language: "en".to_owned(),
                network_enabled: true,
                cooldown_until: None,
            }),
            refresh_gate: Mutex::new(RefreshGate {
                last_attempt: None,
                refresher: None,
            }),
            pacer: Mutex::new(ApiPacer {
                in_flight: 0,
                last_request: None,
            }),
            pacer_cond: Condvar::new(),
            pacing: Duration::ZERO,
        }
    }

    fn acquire_pacer(&self) -> PacerPermit<'_> {
        let mut guard = self.pacer.lock().unwrap_or_else(|p| p.into_inner());
        while guard.in_flight >= MAX_IN_FLIGHT_API {
            guard = self.pacer_cond.wait(guard).unwrap_or_else(|p| p.into_inner());
        }
        if !self.pacing.is_zero()
            && let Some(prev) = guard.last_request
        {
            let elapsed = prev.elapsed();
            if elapsed < self.pacing {
                let wait = self.pacing - elapsed;
                drop(guard);
                std::thread::sleep(wait);
                guard = self.pacer.lock().unwrap_or_else(|p| p.into_inner());
                while guard.in_flight >= MAX_IN_FLIGHT_API {
                    guard = self.pacer_cond.wait(guard).unwrap_or_else(|p| p.into_inner());
                }
            }
        }
        guard.in_flight += 1;
        guard.last_request = Some(Instant::now());
        PacerPermit {
            lock: &self.pacer,
            cond: &self.pacer_cond,
        }
    }

    pub fn set_network_enabled(&self, enabled: bool) {
        self.state.lock().unwrap().network_enabled = enabled;
    }

    pub fn set_language(&self, locale: &str) {
        let clean = locale.trim();
        if !clean.is_empty() {
            self.state.lock().unwrap().language = clean.chars().take(32).collect();
        }
    }

    pub fn set_media_user_token(&self, token: &str) {
        let mut st = self.state.lock().unwrap();
        if st.media_user_token != token {
            st.media_user_token = token.to_owned();
            st.storefront.clear();
        }
    }

    pub fn set_user_token_refresher(&self, refresher: UserTokenRefresher) {
        self.refresh_gate.lock().unwrap().refresher = Some(refresher);
    }

    /// Serialized, rate-limited `Media-User-Token` renewal after HTTP 401 so concurrent
    /// requests share one FairPlay token refresh instead of hammering Apple.
    fn try_refresh_user_token(&self, stale_token: &str) -> Option<String> {
        let mut gate = self.refresh_gate.lock().unwrap_or_else(|p| p.into_inner());
        // Another thread may already have refreshed the token while we waited for the lock.
        let current = self.state.lock().unwrap().media_user_token.clone();
        if !current.is_empty() && current != stale_token && is_ascii_graphic(&current) {
            return Some(current);
        }
        if gate
            .last_attempt
            .is_some_and(|at| at.elapsed() < Duration::from_secs(20))
        {
            return None;
        }
        let refresher = gate.refresher.clone()?;
        gate.last_attempt = Some(Instant::now());
        let fresh = refresher()?;
        if fresh.is_empty() || !is_ascii_graphic(&fresh) {
            return None;
        }
        {
            let mut st = self.state.lock().unwrap();
            st.media_user_token = fresh.clone();
        }
        Some(fresh)
    }

    pub fn clear_session(&self) {
        let mut st = self.state.lock().unwrap();
        st.media_user_token.clear();
        st.storefront.clear();
        st.cooldown_until = None;
    }

    pub fn storefront(&self) -> String {
        self.state.lock().unwrap().storefront.clone()
    }

    pub fn has_user_token(&self) -> bool {
        !self.state.lock().unwrap().media_user_token.is_empty()
    }

    pub fn media_user_token(&self) -> String {
        self.state.lock().unwrap().media_user_token.clone()
    }

    /// Queries Apple's `webPlayback` endpoint for an unmatched personal library upload (`i.*`).
    pub fn web_playback(&self, universal_library_id: &str) -> Result<Value, ApiError> {
        let body = serde_json::json!({
            "universalLibraryId": universal_library_id
        });
        self.request_json(
            "POST",
            "https://play.itunes.apple.com/WebObjects/MZPlay.woa/wa/webPlayback",
            Some(&body),
            true,
        )
    }

    /// Returns a fresh public MusicKit developer JWT, scraping `music.apple.com` when needed.
    pub fn developer_token(&self, force: bool) -> Result<String, ApiError> {
        {
            let st = self.state.lock().unwrap();
            if !st.network_enabled {
                return Err(ApiError::NetworkDisabled);
            }
            if !force
                && let Some(ref cached) = st.dev_token
                && is_token_fresh(cached.exp, now_unix_secs())
            {
                return Ok(cached.token.clone());
            }
        }
        if !force
            && let Some(disk) = self.cache.read()
        {
            let tok = disk.token.clone();
            self.state.lock().unwrap().dev_token = Some(disk);
            return Ok(tok);
        }

        let html_resp = self.fetch_checked(
            "GET",
            BROWSE_URL,
            &[
                ("User-Agent".into(), USER_AGENT.into()),
                (
                    "Accept".into(),
                    "text/html,application/xhtml+xml,*/*".into(),
                ),
                ("Accept-Language".into(), "en-US,en;q=0.9".into()),
            ],
            None,
            ALLOWED_BROWSE_HOSTS,
        )?;
        if html_resp.status != 200 {
            return Err(ApiError::HttpStatus(html_resp.status));
        }
        let html = String::from_utf8_lossy(&html_resp.body);
        let bundle_path = find_bundle_path(&html)
            .ok_or_else(|| ApiError::InvalidResponse("web player script not found".into()))?;
        let bundle_url = format!("https://music.apple.com{bundle_path}");
        let js_resp = self.fetch_checked(
            "GET",
            &bundle_url,
            &[
                ("User-Agent".into(), USER_AGENT.into()),
                ("Accept".into(), "application/javascript,*/*".into()),
            ],
            None,
            ALLOWED_BROWSE_HOSTS,
        )?;
        if js_resp.status != 200 {
            return Err(ApiError::HttpStatus(js_resp.status));
        }
        let js = String::from_utf8_lossy(&js_resp.body);
        let token = select_developer_token(&js)
            .filter(|t| is_ascii_graphic(t))
            .ok_or_else(|| ApiError::InvalidResponse("developer JWT not found in bundle".into()))?;
        let exp = decode_jwt_exp(&token)
            .ok_or_else(|| ApiError::InvalidResponse("developer JWT missing exp claim".into()))?;
        let entry = CachedDevToken {
            token: token.clone(),
            exp,
        };
        let _ = self.cache.write(&entry);
        self.state.lock().unwrap().dev_token = Some(entry);
        Ok(token)
    }

    /// Fetches public Apple Music Classical album view metadata (work groupings,
    /// movement titles, composers, and performers) for a catalog album ID.
    /// Falls back once to the `"us"` storefront if Apple Music Classical is not yet
    /// enabled in the caller's regional storefront (HTTP 400).
    pub fn classical_album(
        &self,
        storefront: &str,
        catalog_id: &str,
        locale: Option<&str>,
    ) -> Result<Value, ApiError> {
        {
            let st = self.state.lock().unwrap();
            if !st.network_enabled {
                return Err(ApiError::NetworkDisabled);
            }
        }
        let sf = storefront.trim().to_ascii_lowercase();
        if sf.len() != 2 || !sf.bytes().all(|b| b.is_ascii_lowercase()) {
            return Err(ApiError::InvalidResponse("invalid storefront".into()));
        }
        let id = catalog_id.trim();
        if id.is_empty() || id.len() > 24 || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ApiError::InvalidResponse("invalid catalog album id".into()));
        }
        let lang = locale
            .map(str::trim)
            .filter(|l| {
                !l.is_empty()
                    && l.len() <= 16
                    && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            .unwrap_or("en-US");

        let candidates: Vec<&str> = if sf == "us" {
            vec!["us"]
        } else {
            vec![sf.as_str(), "us"]
        };
        let mut last_status = 400u16;
        for cand in candidates {
            let url = format!(
                "{CLASSICAL_BASE}/api/classical/v10/query/view/{cand}/album/{id}?l={lang}&platform=web"
            );
            let headers = [
                ("auth-storefront".to_owned(), cand.to_owned()),
                ("User-Agent".to_owned(), USER_AGENT.to_owned()),
                ("Accept".to_owned(), "application/json".to_owned()),
            ];
            let resp = {
                let _permit = self.acquire_pacer();
                self.fetch_checked("GET", &url, &headers, None, ALLOWED_CLASSICAL_HOSTS)?
            };
            if (200..300).contains(&resp.status) {
                return serde_json::from_slice(&resp.body)
                    .map_err(|e| ApiError::InvalidResponse(e.to_string()));
            }
            last_status = resp.status;
            if resp.status != 400 {
                break;
            }
        }
        Err(ApiError::HttpStatus(last_status))
    }

    /// Calls `GET /v1/me/storefront` using the current `Media-User-Token` and records
    /// the two-letter storefront code (e.g. `"us"`, `"mx"`).
    pub fn verify_storefront(&self) -> Result<String, ApiError> {
        let body = self.request_json("GET", "/v1/me/storefront", None, true)?;
        let code = body
            .pointer("/data/0/id")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_lowercase()))
            .ok_or_else(|| ApiError::InvalidResponse("missing two-letter storefront".into()))?;
        self.state.lock().unwrap().storefront = code.clone();
        Ok(code)
    }

    /// Executes an authenticated JSON request against `amp-api.music.apple.com`.
    /// Retries once with a refreshed developer JWT if a GET fails with HTTP 401.
    pub fn request_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        require_user: bool,
    ) -> Result<Value, ApiError> {
        let (mut user_token, language) = {
            let st = self.state.lock().unwrap();
            if !st.network_enabled {
                return Err(ApiError::NetworkDisabled);
            }
            if let Some(until) = st.cooldown_until
                && until > Instant::now()
            {
                let secs = until.duration_since(Instant::now()).as_secs().max(1);
                return Err(ApiError::RateLimited(secs));
            }
            if require_user && st.media_user_token.is_empty() {
                return Err(ApiError::Unauthorized);
            }
            if !st.media_user_token.is_empty() && !is_ascii_graphic(&st.media_user_token) {
                return Err(ApiError::Unauthorized);
            }
            (st.media_user_token.clone(), st.language.clone())
        };

        let url = if path.starts_with("https://") {
            path.to_owned()
        } else {
            let sep = if path.contains('?') { '&' } else { '?' };
            format!("{API_BASE}{path}{sep}l={language}")
        };
        let payload = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|e| ApiError::InvalidResponse(e.to_string()))?;

        let mut dev_token = self.developer_token(false)?;
        let mut retried_dev = false;
        let mut retried_user = false;
        let mut retried_429 = false;
        for _attempt in 0..4 {
            let mut headers = vec![
                ("Authorization".into(), format!("Bearer {dev_token}")),
                ("Origin".into(), "https://music.apple.com".into()),
                ("Referer".into(), "https://music.apple.com/".into()),
                ("User-Agent".into(), USER_AGENT.into()),
                ("Accept".into(), "application/json".into()),
            ];
            if !user_token.is_empty() {
                headers.push(("Media-User-Token".into(), user_token.clone()));
            }
            if payload.is_some() {
                headers.push(("Content-Type".into(), "application/json".into()));
            }
            let resp = {
                let _permit = self.acquire_pacer();
                self.fetch_checked(
                    method,
                    &url,
                    &headers,
                    payload.as_deref(),
                    ALLOWED_API_HOSTS,
                )?
            };
            if resp.status == 401 {
                if !retried_dev {
                    retried_dev = true;
                    self.cache.clear();
                    self.state.lock().unwrap().dev_token = None;
                    if let Ok(fresh_dev) = self.developer_token(true) {
                        dev_token = fresh_dev;
                        continue;
                    }
                }
                if !retried_user && (require_user || !user_token.is_empty()) {
                    retried_user = true;
                    if let Some(fresh_user) = self.try_refresh_user_token(&user_token) {
                        user_token = fresh_user;
                        continue;
                    }
                }
            }
            if resp.status == 429 {
                let wait = resp
                    .headers
                    .get("retry-after")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(5)
                    .clamp(1, 3600);
                // Smooth brief burst 429s once on idempotent GETs instead of failing the UI.
                if method == "GET" && !retried_429 && wait <= 3 {
                    retried_429 = true;
                    std::thread::sleep(Duration::from_secs(wait));
                    continue;
                }
                self.state.lock().unwrap().cooldown_until =
                    Some(Instant::now() + Duration::from_secs(wait));
                return Err(ApiError::RateLimited(wait));
            }
            if matches!(resp.status, 401 | 403) {
                return Err(ApiError::AuthRejected(resp.status));
            }
            if matches!(resp.status, 502 | 503 | 504) {
                return Err(ApiError::ServiceOutage(resp.status));
            }
            if !(200..300).contains(&resp.status) {
                return Err(ApiError::HttpStatus(resp.status));
            }
            if resp.status == 204 || resp.body.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_slice(&resp.body)
                .map_err(|e| ApiError::InvalidResponse(e.to_string()));
        }
        Err(ApiError::AuthRejected(401))
    }

    fn fetch_checked(
        &self,
        method: &str,
        start_url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
        allowed_hosts: &[&str],
    ) -> Result<HttpResponse, ApiError> {
        let mut current = start_url.to_owned();
        for _ in 0..=MAX_REDIRECTS {
            let parsed = Url::parse(&current)
                .map_err(|e| ApiError::InvalidResponse(format!("invalid URL: {e}")))?;
            let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
            if parsed.scheme() != "https" || !allowed_hosts.contains(&host.as_str()) {
                return Err(ApiError::HostNotAllowed(host));
            }
            let resp = self.transport.send(method, &current, headers, body)?;
            if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                let Some(loc) = resp.headers.get("location") else {
                    return Err(ApiError::InvalidResponse("redirect without Location".into()));
                };
                current = parsed
                    .join(loc)
                    .map_err(|e| ApiError::InvalidResponse(e.to_string()))?
                    .to_string();
                continue;
            }
            return Ok(resp);
        }
        Err(ApiError::InvalidResponse("too many redirects".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    struct MockTransport {
        handler: Box<dyn Fn(&str, &str, &[(String, String)]) -> Result<HttpResponse, ApiError> + Send + Sync>,
    }

    impl HttpTransport for MockTransport {
        fn send(
            &self,
            method: &str,
            url: &str,
            headers: &[(String, String)],
            _body: Option<&[u8]>,
        ) -> Result<HttpResponse, ApiError> {
            (self.handler)(method, url, headers)
        }
    }

    fn fake_jwt(exp: u64) -> String {
        let h = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"ES256"}"#);
        let p = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"iss":"AMPWebPlay","exp":{exp}}}"#));
        format!("{h}.{p}.sig")
    }

    #[test]
    fn scrapes_dev_token_and_verifies_storefront() {
        let dir = tempfile::tempdir().unwrap();
        let jwt = fake_jwt(now_unix_secs() + 7200);
        let jwt_clone = jwt.clone();
        let transport = Arc::new(MockTransport {
            handler: Box::new(move |_method, url, headers| {
                if url == BROWSE_URL {
                    Ok(HttpResponse {
                        status: 200,
                        headers: HashMap::new(),
                        body: br#"<script src="/assets/index~abc.js"></script>"#.to_vec(),
                    })
                } else if url == "https://music.apple.com/assets/index~abc.js" {
                    Ok(HttpResponse {
                        status: 200,
                        headers: HashMap::new(),
                        body: format!("const t = '{jwt_clone}';").into_bytes(),
                    })
                } else if url.starts_with("https://amp-api.music.apple.com/v1/me/storefront") {
                    assert!(headers.iter().any(|(k, v)| k == "Media-User-Token" && v == "mut-123"));
                    Ok(HttpResponse {
                        status: 200,
                        headers: HashMap::new(),
                        body: br#"{"data":[{"id":"mx"}]}"#.to_vec(),
                    })
                } else {
                    panic!("unexpected url {url}");
                }
            }),
        });
        let client = ApiClient::with_transport(dir.path(), transport);
        client.set_media_user_token("mut-123");
        assert_eq!(client.verify_storefront().unwrap(), "mx");
        assert_eq!(client.storefront(), "mx");
        // Second call uses cached developer token without re-scraping.
        assert_eq!(client.developer_token(false).unwrap(), jwt);
    }

    #[test]
    fn rejects_unlisted_host_redirects() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(MockTransport {
            handler: Box::new(|_, _, _| {
                let mut headers = HashMap::new();
                headers.insert("location".into(), "https://evil.example/steal".into());
                Ok(HttpResponse {
                    status: 302,
                    headers,
                    body: Vec::new(),
                })
            }),
        });
        let client = ApiClient::with_transport(dir.path(), transport);
        let err = client.developer_token(true).unwrap_err();
        assert!(matches!(err, ApiError::HostNotAllowed(h) if h == "evil.example"));
    }

    #[test]
    fn refreshes_expired_media_user_token_on_401() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let jwt = fake_jwt(now_unix_secs() + 7200);
        let jwt_clone = jwt.clone();
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls_cb = refresh_calls.clone();

        let transport = Arc::new(MockTransport {
            handler: Box::new(move |_method, url, headers| {
                if url == BROWSE_URL {
                    Ok(HttpResponse {
                        status: 200,
                        headers: HashMap::new(),
                        body: br#"<script src="/assets/index~abc.js"></script>"#.to_vec(),
                    })
                } else if url == "https://music.apple.com/assets/index~abc.js" {
                    Ok(HttpResponse {
                        status: 200,
                        headers: HashMap::new(),
                        body: format!("const t = '{jwt_clone}';").into_bytes(),
                    })
                } else if url.starts_with("https://amp-api.music.apple.com/v1/me/library/playlists") {
                    let tok = headers
                        .iter()
                        .find(|(k, _)| k == "Media-User-Token")
                        .map(|(_, v)| v.as_str())
                        .unwrap_or("");
                    if tok == "fresh-mut-456" {
                        Ok(HttpResponse {
                            status: 200,
                            headers: HashMap::new(),
                            body: br#"{"data":[{"id":"p.ok"}]}"#.to_vec(),
                        })
                    } else {
                        Ok(HttpResponse {
                            status: 401,
                            headers: HashMap::new(),
                            body: Vec::new(),
                        })
                    }
                } else {
                    panic!("unexpected url {url}");
                }
            }),
        });

        let client = ApiClient::with_transport(dir.path(), transport);
        client.set_media_user_token("expired-mut-123");
        client.set_user_token_refresher(Arc::new(move || {
            refresh_calls_cb.fetch_add(1, Ordering::SeqCst);
            Some("fresh-mut-456".to_owned())
        }));

        let resp = client
            .request_json("GET", "/v1/me/library/playlists", None, true)
            .unwrap();
        assert_eq!(resp["data"][0]["id"], "p.ok");
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(client.media_user_token(), "fresh-mut-456");
    }
}
