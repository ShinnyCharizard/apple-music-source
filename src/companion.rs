//! Unsandboxed desktop companion (`--managed`) and host-relayed companion client.
//!
//! On Windows, process plugins run inside an AppContainer that cannot talk to the
//! host's WSL service (`WslService`) or expose loopback ports to the player. The
//! same `plugin.exe` binary therefore also runs outside the sandbox in `--managed`
//! mode as a desktop companion:
//! - Prints one handshake line `{"protocol":1,"port":<u16>,"key":"<secret>"}\n`
//!   on stdout immediately and exits cleanly when stdin closes.
//! - Answers authenticated `POST /<single_word>` control calls relayed by the host
//!   via `desktop.request`, using short-polled async jobs (`job_start`/`job_poll`)
//!   so long WSL2 or Apple auth operations never exceed the host's 20 s relay cap.
//! - Serves decrypted seekable audio directly on `GET/HEAD /stream/<token>` on the
//!   exact companion loopback port, which the host's audio engine reads directly.

#![forbid(unsafe_code)]

use crate::account::Preferences;
use crate::fairplay::installer::{
    detect_platform_support, resolve_runtime_dir, FairPlayInstaller, InstallProgress,
    PlatformSupport,
};
use crate::fairplay::supervisor::{FairPlaySupervisor, WorkerPhase, WorkerSnapshot};
use crate::host_relay::HostRelay;
use crate::streaming::{build_format_json, parse_byte_range, random_hex_token};
use am_fairplay::{DrmAccount, DrmAuthStep, LosslessStatus};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

const MAX_CONNECTIONS: usize = 24;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_TICKETS: usize = 32;
const TICKET_LIFETIME_SECS: u64 = 1800;
const CHUNK_SIZE: usize = 256 * 1024;
const MAX_POLL_WAIT_MS: u64 = 12_000;

/// Snapshot of companion state returned in one fast `POST /state` round-trip.
#[derive(Clone, Debug)]
pub struct CompanionStateSnapshot {
    pub platform: PlatformSupport,
    pub ready: bool,
    pub install_progress: InstallProgress,
    pub worker_snapshot: WorkerSnapshot,
    pub has_saved_session: bool,
    pub pause_remaining_secs: Option<u64>,
}

/// Companion endpoint description passed in `initialize.params["desktop_companion"]`.
#[derive(Clone, Debug)]
pub enum CompanionConfig {
    Endpoint {
        port: u16,
        key: String,
        relay: bool,
    },
    Error(String),
}

impl CompanionConfig {
    /// Parses `desktop_companion` from `initialize` params.
    /// On Windows, returns an explicit error if the host did not provide a companion.
    pub fn from_initialize(params: &Value) -> Option<Self> {
        if let Some(obj) = params.get("desktop_companion").and_then(Value::as_object) {
            if let Some(code) = obj.get("error").and_then(Value::as_str) {
                return Some(Self::Error(describe_companion_error(code)));
            }
            if let (Some(port), Some(key)) = (
                obj.get("port")
                    .and_then(Value::as_u64)
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p > 1024),
                obj.get("key")
                    .and_then(Value::as_str)
                    .filter(|k| !k.is_empty()),
            ) {
                let relay = obj.get("relay").and_then(Value::as_bool).unwrap_or(false);
                return Some(Self::Endpoint {
                    port,
                    key: key.to_owned(),
                    relay,
                });
            }
            return Some(Self::Error(
                "The desktop companion handshake did not include a valid loopback endpoint.".into(),
            ));
        }
        #[cfg(target_os = "windows")]
        {
            Some(Self::Error(
                "The Windows desktop companion is required to access WSL. Reinstall the latest Windows plugin package.".into(),
            ))
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }
}

fn describe_companion_error(code: &str) -> String {
    match code {
        "network_disabled" => {
            "Offline mode is enabled; reconnect to start the desktop companion.".into()
        }
        "desktop_permission" => {
            "The host does not have permission to start the desktop companion.".into()
        }
        "desktop_unsupported_sandbox" => {
            "The current host sandbox does not support desktop companions.".into()
        }
        _ => format!(
            "The desktop companion could not start ({code}). Restart the player and check Windows security settings."
        ),
    }
}

// ---------------------------------------------------------------------------
// Managed Companion Server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct StreamTicket {
    cache_key: (String, String, bool),
    stream_id: u64,
    content_type: String,
    content_length: u64,
    format: Value,
    generation: u64,
    expires_at: Instant,
    expires_epoch: u64,
}

struct CachedEnv {
    probed: bool,
    platform: PlatformSupport,
    ready: bool,
    was_installing: bool,
}

struct JobSlot {
    done: Mutex<Option<Result<Value, String>>>,
    finished_at: Mutex<Option<Instant>>,
    notify: Condvar,
}

impl JobSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: Mutex::new(None),
            finished_at: Mutex::new(None),
            notify: Condvar::new(),
        })
    }

    fn finish(&self, outcome: Result<Value, String>) {
        *self.done.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
        *self.finished_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        self.notify.notify_all();
    }

    fn wait_for(&self, timeout: Duration) -> Option<Result<Value, String>> {
        let mut guard = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(res) = guard.take() {
            return Some(res);
        }
        let deadline = Instant::now() + timeout;
        while guard.is_none() {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next, _) = self
                .notify
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
        guard.take()
    }
}

struct CompanionCore {
    port: u16,
    key: String,
    data_dir: PathBuf,
    installer: Arc<FairPlayInstaller>,
    supervisor: Arc<FairPlaySupervisor>,
    tickets: Mutex<HashMap<String, StreamTicket>>,
    env_cache: Mutex<CachedEnv>,
    env_ready: Condvar,
    pause_until: Mutex<Option<u64>>,
    jobs: Mutex<HashMap<u64, Arc<JobSlot>>>,
    next_job_id: AtomicU64,
    closed: AtomicBool,
}

impl CompanionCore {
    fn session_marker_path(&self) -> PathBuf {
        self.data_dir.join("session/session-ready")
    }

    fn pause_file_path(&self) -> PathBuf {
        self.data_dir.join("session/signin-pause")
    }

    fn has_saved_session(&self) -> bool {
        self.session_marker_path().is_file()
    }

    fn set_session_marker(&self, present: bool) {
        let marker = self.session_marker_path();
        if present {
            if let Some(parent) = marker.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&marker, "1");
        } else {
            let _ = fs::remove_file(&marker);
        }
    }

    fn pause_remaining_secs(&self) -> Option<u64> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(until) = *self.pause_until.lock().unwrap_or_else(|e| e.into_inner())
            && until > now
        {
            return Some(until - now);
        }
        let text = fs::read_to_string(self.pause_file_path()).ok()?;
        let val: Value = serde_json::from_str(&text).ok()?;
        let until = val.get("until").and_then(Value::as_u64)?;
        (until > now).then_some(until - now)
    }

    fn sync_pause_from_runtime(&self) {
        let until = self.installer.read_wsl_signin_pause_until();
        *self.pause_until.lock().unwrap_or_else(|e| e.into_inner()) = until;
    }

    fn refresh_env(&self) -> (PlatformSupport, bool) {
        let platform = detect_platform_support();
        let ready = if matches!(
            platform,
            PlatformSupport::LinuxNative | PlatformSupport::WindowsWsl2 { .. }
        ) {
            self.installer.is_ready()
        } else {
            false
        };
        if ready {
            if !self.has_saved_session() && self.installer.has_wsl_session_ready() {
                self.set_session_marker(true);
            }
            self.sync_pause_from_runtime();
        }
        {
            let mut env = self.env_cache.lock().unwrap_or_else(|e| e.into_inner());
            env.probed = true;
            env.platform = platform.clone();
            env.ready = ready;
            env.was_installing = self.installer.snapshot().running;
        }
        self.env_ready.notify_all();
        (platform, ready)
    }

    fn cached_env(&self) -> (PlatformSupport, bool) {
        let mut env = self.env_cache.lock().unwrap_or_else(|e| e.into_inner());
        if !env.probed {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !env.probed {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next, _) = self
                    .env_ready
                    .wait_timeout(env, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                env = next;
            }
        }
        let running = self.installer.snapshot().running;
        let finished_install = env.was_installing && !running;
        env.was_installing = running;
        let snap = (env.platform.clone(), env.ready);
        drop(env);
        if finished_install {
            return self.refresh_env();
        }
        snap
    }

    fn clear_streams(&self) {
        let drained: Vec<StreamTicket> = self
            .tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, t)| t)
            .collect();
        for t in drained {
            self.supervisor.stream_close(t.stream_id);
        }
    }

    fn prune_expired_tickets(&self) {
        let now = Instant::now();
        let current_gen = self.supervisor.generation();
        let mut stale = Vec::new();
        {
            let mut map = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, t| {
                let keep = t.expires_at > now && t.generation == current_gen;
                if !keep {
                    stale.push(t.stream_id);
                }
                keep
            });
        }
        for sid in stale {
            self.supervisor.stream_close(sid);
        }
    }

    fn resolve_stream(
        &self,
        adam_id: &str,
        enhanced_hls: Option<String>,
        quality: &str,
        prefer_atmos: bool,
    ) -> Result<Value, String> {
        self.prune_expired_tickets();
        let cache_key = (adam_id.to_owned(), quality.to_owned(), prefer_atmos);
        if let Some(current_gen) = self.supervisor.live_generation() {
            let map = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((tok, existing)) = map.iter().find(|(_, t)| {
                t.cache_key == cache_key
                    && t.generation == current_gen
                    && t.expires_at > Instant::now() + Duration::from_secs(60)
            }) {
                return Ok(json!({
                    "url": format!("http://127.0.0.1:{}/stream/{tok}", self.port),
                    "expires_at": existing.expires_epoch,
                    "delivery": "direct",
                    "preview": false,
                    "format": existing.format.clone(),
                    "normalization": Value::Null
                }));
            }
        }

        {
            let mut map = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
            if map.len() >= MAX_TICKETS
                && let Some((oldest_key, oldest_val)) = map
                    .iter()
                    .min_by_key(|(_, t)| t.expires_at)
                    .map(|(k, v)| (k.clone(), v.clone()))
            {
                map.remove(&oldest_key);
                self.supervisor.stream_close(oldest_val.stream_id);
            }
        }

        let opened = self
            .supervisor
            .stream_open(adam_id, enhanced_hls, quality, prefer_atmos)?;
        let gen_after = self.supervisor.generation();
        let token = random_hex_token();
        let expires_instant = Instant::now() + Duration::from_secs(TICKET_LIFETIME_SECS);
        let expires_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() + TICKET_LIFETIME_SECS)
            .unwrap_or(0);
        let format = build_format_json(&opened);

        self.tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                token.clone(),
                StreamTicket {
                    cache_key,
                    stream_id: opened.stream_id,
                    content_type: opened.content_type.clone(),
                    content_length: opened.content_length,
                    format: format.clone(),
                    generation: gen_after,
                    expires_at: expires_instant,
                    expires_epoch,
                },
            );

        Ok(json!({
            "url": format!("http://127.0.0.1:{}/stream/{token}", self.port),
            "expires_at": expires_epoch,
            "delivery": "direct",
            "preview": false,
            "format": format,
            "normalization": Value::Null
        }))
    }

    fn start_job(self: &Arc<Self>, body: Value) -> Result<u64, String> {
        let op = body
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if op.is_empty() {
            return Err("Missing job operation.".into());
        }
        let job_id = self.next_job_id.fetch_add(1, Ordering::Relaxed) + 1;
        let slot = JobSlot::new();
        {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let cutoff = Instant::now() - Duration::from_secs(120);
            jobs.retain(|_, j| {
                j.finished_at
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none_or(|t| t > cutoff)
            });
            jobs.insert(job_id, slot.clone());
        }

        let core = self.clone();
        thread::Builder::new()
            .name(format!("am-job-{job_id}"))
            .spawn(move || {
                let outcome = core.execute_job(&op, &body);
                slot.finish(outcome);
            })
            .map_err(|e| format!("could not start companion job: {e}"))?;
        Ok(job_id)
    }

    fn poll_job(&self, job_id: u64, wait_ms: u64) -> Result<Value, String> {
        let slot = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&job_id)
            .cloned()
            .ok_or_else(|| "Unknown or expired companion job.".to_owned())?;
        let wait = Duration::from_millis(wait_ms.min(MAX_POLL_WAIT_MS));
        match slot.wait_for(wait) {
            Some(Ok(val)) => {
                self.jobs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job_id);
                Ok(json!({"done": true, "ok": val}))
            }
            Some(Err(err)) => {
                self.jobs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job_id);
                Ok(json!({"done": true, "error": err}))
            }
            None => Ok(json!({"done": false})),
        }
    }

    fn execute_job(&self, op: &str, body: &Value) -> Result<Value, String> {
        match op {
            "platform_refresh" => {
                let (platform, ready) = self.refresh_env();
                Ok(json!({
                    "platform": platform_to_json(&platform),
                    "ready": ready
                }))
            }
            "install_verify" => {
                self.installer.verify_existing_cache()?;
                let _ = self.refresh_env();
                Ok(json!({"ok": true}))
            }
            "install_import" => {
                let path = body
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| "Missing folder path to import.".to_owned())?;
                self.installer.import_from_directory(Path::new(path))?;
                let _ = self.refresh_env();
                Ok(json!({"ok": true}))
            }
            "worker_status" => {
                let st = self.supervisor.status()?;
                if st.active {
                    self.set_session_marker(true);
                }
                Ok(lossless_status_to_json(&st))
            }
            "worker_retry" => {
                self.supervisor.retry()?;
                Ok(json!({"ok": true}))
            }
            "sign_in" => {
                let email = body
                    .get("email")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let password = Zeroizing::new(
                    body.get("password")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                );
                let step = self.supervisor.sign_in(&email, &password)?;
                match &step {
                    DrmAuthStep::Done => {
                        self.set_session_marker(true);
                        *self.pause_until.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    }
                    DrmAuthStep::Failed(_) => {
                        self.sync_pause_from_runtime();
                    }
                    _ => {}
                }
                Ok(auth_step_to_json(&step))
            }
            "submit_code" => {
                let code = body.get("code").and_then(Value::as_str).unwrap_or("");
                let step = self.supervisor.submit_code(code)?;
                if matches!(step, DrmAuthStep::Done) {
                    self.set_session_marker(true);
                }
                Ok(auth_step_to_json(&step))
            }
            "resend_code" => {
                let step = self.supervisor.resend_code()?;
                if matches!(step, DrmAuthStep::Done) {
                    self.set_session_marker(true);
                }
                Ok(auth_step_to_json(&step))
            }
            "sign_out" => {
                let forget = body
                    .get("forget_device")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.clear_streams();
                let res = self.supervisor.sign_out(forget);
                self.set_session_marker(false);
                *self.pause_until.lock().unwrap_or_else(|e| e.into_inner()) = None;
                res?;
                Ok(json!({"ok": true}))
            }
            "get_account" => {
                let acct = self.supervisor.get_account()?;
                if !acct.media_user_token.is_empty() {
                    self.set_session_marker(true);
                }
                Ok(account_to_json(&acct))
            }
            "refresh_tokens" => {
                let acct = self.supervisor.refresh_tokens()?;
                if !acct.media_user_token.is_empty() {
                    self.set_session_marker(true);
                }
                Ok(account_to_json(&acct))
            }
            "stream_resolve" => {
                let adam_id = body
                    .get("adam_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Missing track id.".to_owned())?;
                let enhanced_hls = body
                    .get("enhanced_hls")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let quality = body
                    .get("quality")
                    .and_then(Value::as_str)
                    .unwrap_or("hires");
                let prefer_atmos = body
                    .get("prefer_atmos")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.resolve_stream(adam_id, enhanced_hls, quality, prefer_atmos)
            }
            other => Err(format!("Unknown companion job operation: {other}")),
        }
    }

    fn handle_post(self: &Arc<Self>, path: &str, body: Value) -> (u16, Value) {
        match path {
            "state" => {
                let (platform, ready) = self.cached_env();
                let progress = self.installer.snapshot();
                let worker = self.supervisor.snapshot();
                let has_saved = self.has_saved_session();
                let pause = self.pause_remaining_secs();
                (
                    200,
                    json!({
                        "platform": platform_to_json(&platform),
                        "ready": ready,
                        "install_progress": install_progress_to_json(&progress),
                        "worker_snapshot": worker_snapshot_to_json(&worker),
                        "has_saved_session": has_saved,
                        "pause_remaining_secs": pause
                    }),
                )
            }
            "install_start" => {
                {
                    let mut env = self.env_cache.lock().unwrap_or_else(|e| e.into_inner());
                    env.was_installing = true;
                }
                self.installer.start_install();
                (200, json!({"ok": true}))
            }
            "install_cancel" => {
                self.installer.cancel_install();
                (200, json!({"ok": true}))
            }
            "warm" => {
                let (_, ready) = self.cached_env();
                if ready && self.has_saved_session() {
                    self.supervisor.warm_async();
                }
                (200, json!({"ok": true}))
            }
            "cancel_sign_in" => {
                let _ = self.supervisor.cancel_sign_in();
                (200, json!({"ok": true}))
            }
            "clear_pause" => {
                *self.pause_until.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.installer.clear_wsl_signin_pause();
                self.supervisor.clear_sign_in_pause();
                (200, json!({"ok": true}))
            }
            "streams_clear" => {
                self.clear_streams();
                (200, json!({"ok": true}))
            }
            "job_start" => match self.start_job(body) {
                Ok(job_id) => (200, json!({"job_id": job_id})),
                Err(err) => (400, json!({"error": err})),
            },
            "job_poll" => {
                let job_id = body.get("job_id").and_then(Value::as_u64).unwrap_or(0);
                let wait_ms = body
                    .get("wait_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(10_000);
                match self.poll_job(job_id, wait_ms) {
                    Ok(reply) => (200, reply),
                    Err(err) => (404, json!({"error": err})),
                }
            }
            _ => (404, json!({"error": "Unknown companion endpoint."})),
        }
    }

    fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        self.clear_streams();
        self.installer.cancel_install();
        self.installer.wait_idle();
        self.supervisor.stop();
    }
}

/// Running loopback desktop companion server (used both by `--managed` and tests).
pub struct CompanionServer {
    core: Arc<CompanionCore>,
    accept_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl CompanionServer {
    pub fn start(
        data_dir: PathBuf,
        installer: Arc<FairPlayInstaller>,
        supervisor: Arc<FairPlaySupervisor>,
        requested_port: u16,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", requested_port))
            .map_err(|e| format!("could not bind companion loopback listener: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("could not read companion port: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("could not configure companion listener: {e}"))?;
        let key = random_hex_token();

        let core = Arc::new(CompanionCore {
            port,
            key,
            data_dir,
            installer,
            supervisor,
            tickets: Mutex::new(HashMap::new()),
            env_cache: Mutex::new(CachedEnv {
                probed: false,
                platform: PlatformSupport::Unsupported {
                    reason: "Checking WSL environment…".into(),
                },
                ready: false,
                was_installing: false,
            }),
            env_ready: Condvar::new(),
            pause_until: Mutex::new(None),
            jobs: Mutex::new(HashMap::new()),
            next_job_id: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });

        let probe_core = core.clone();
        let _ = thread::Builder::new()
            .name("am-companion-probe".into())
            .spawn(move || {
                let _ = probe_core.refresh_env();
            });

        let active_conns = Arc::new(AtomicUsize::new(0));
        let core_bg = core.clone();
        let handle = thread::Builder::new()
            .name("am-companion-http".into())
            .spawn(move || {
                while !core_bg.closed.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            if active_conns.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                                active_conns.fetch_sub(1, Ordering::AcqRel);
                                drop(conn);
                                continue;
                            }
                            let c = core_bg.clone();
                            let conns = active_conns.clone();
                            let _ = thread::Builder::new()
                                .name("am-companion-req".into())
                                .spawn(move || {
                                    handle_companion_http(conn, &c);
                                    conns.fetch_sub(1, Ordering::AcqRel);
                                });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(15));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("could not spawn companion server thread: {e}"))?;

        Ok(Self {
            core,
            accept_thread: Mutex::new(Some(handle)),
        })
    }

    pub fn port(&self) -> u16 {
        self.core.port
    }

    pub fn key(&self) -> &str {
        &self.core.key
    }

    pub fn close(&self) {
        self.core.shutdown();
        if let Some(handle) = self.accept_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CompanionServer {
    fn drop(&mut self) {
        self.close();
    }
}

/// Entry point for `plugin --managed --data <dir> --cache <dir> --port 0`.
pub fn run_managed(args: &[String]) -> ! {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let Some((data_dir, cache_dir, port)) = parse_managed_args(args) else {
        eprintln!("Apple Music companion: missing required --data or --cache arguments");
        std::process::exit(2);
    };
    if let Err(err) = ensure_private_dir(&data_dir).and_then(|_| ensure_private_dir(&cache_dir)) {
        eprintln!("Apple Music companion: {err}");
        std::process::exit(1);
    }
    let runtime_dir = resolve_runtime_dir();
    let installer = match FairPlayInstaller::new(data_dir.clone(), cache_dir, runtime_dir) {
        Ok(inst) => Arc::new(inst),
        Err(err) => {
            eprintln!("Apple Music companion: {err}");
            std::process::exit(1);
        }
    };
    let supervisor = Arc::new(FairPlaySupervisor::new(data_dir.clone(), installer.clone()));
    let server = match CompanionServer::start(data_dir, installer, supervisor, port) {
        Ok(srv) => srv,
        Err(err) => {
            eprintln!("Apple Music companion: {err}");
            std::process::exit(1);
        }
    };

    // Print the single bounded handshake line immediately so the host's startup
    // timeout (8 s) is never spent waiting on a cold WSL2 boot.
    let handshake = json!({
        "protocol": 1,
        "port": server.port(),
        "key": server.key()
    });
    {
        let mut stdout = std::io::stdout().lock();
        if writeln!(stdout, "{handshake}").is_err() || stdout.flush().is_err() {
            server.close();
            std::process::exit(1);
        }
    }

    // Closing stdin is the host's shutdown signal.
    let mut stdin = std::io::stdin().lock();
    let mut sink = [0u8; 256];
    loop {
        match stdin.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    server.close();
    std::process::exit(0);
}

fn parse_managed_args(args: &[String]) -> Option<(PathBuf, PathBuf, u16)> {
    let mut data = None;
    let mut cache = None;
    let mut port = 0u16;
    let mut idx = 1;
    while idx < args.len() {
        match args[idx].as_str() {
            "--managed" => idx += 1,
            "--data" => {
                data = args.get(idx + 1).map(PathBuf::from);
                idx += 2;
            }
            "--cache" => {
                cache = args.get(idx + 1).map(PathBuf::from);
                idx += 2;
            }
            "--port" => {
                port = args
                    .get(idx + 1)
                    .and_then(|s| s.parse::<u16>().ok())
                    .unwrap_or(0);
                idx += 2;
            }
            _ => idx += 1,
        }
    }
    Some((data?, cache?, port))
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|e| format!("could not create directory {}: {e}", path.display()))
}

fn handle_companion_http(mut stream: TcpStream, core: &Arc<CompanionCore>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");

    let expected_host = format!("127.0.0.1:{}", core.port);
    let mut host_ok = false;
    let mut has_origin = false;
    let mut auth_header: Option<String> = None;
    let mut range_header: Option<String> = None;
    let mut content_length: usize = 0;

    for _ in 0..64 {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, val)) = trimmed.split_once(':') {
                    let name = name.trim().to_ascii_lowercase();
                    let val = val.trim();
                    match name.as_str() {
                        "host" => host_ok = val == expected_host,
                        "origin" => has_origin = true,
                        "authorization" => auth_header = Some(val.to_owned()),
                        "range" => range_header = Some(val.to_owned()),
                        "content-length" => {
                            content_length = val.parse::<usize>().unwrap_or(usize::MAX);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    if !host_ok || has_origin {
        let _ = write_json(&mut stream, 403, &json!({"error": "Forbidden"}));
        return;
    }

    let clean_path = raw_path.split('?').next().unwrap_or("");
    if matches!(method, "GET" | "HEAD")
        && let Some(token) = clean_path.strip_prefix("/stream/")
    {
        serve_audio_ticket(&mut stream, method, token, range_header.as_deref(), core);
        return;
    }

    if method != "POST" {
        let _ = write_json(&mut stream, 405, &json!({"error": "Method not allowed"}));
        return;
    }

    let expected_auth = format!("Bearer {}", core.key);
    let authorized = auth_header
        .as_deref()
        .is_some_and(|hdr| ct_eq(hdr.as_bytes(), expected_auth.as_bytes()));
    if !authorized {
        let _ = write_json(&mut stream, 401, &json!({"error": "Unauthorized"}));
        return;
    }

    if content_length > MAX_BODY_BYTES {
        let _ = write_json(&mut stream, 413, &json!({"error": "Payload too large"}));
        return;
    }
    let body = if content_length == 0 {
        Value::Null
    } else {
        let mut buf = vec![0u8; content_length];
        if reader.read_exact(&mut buf).is_err() {
            let _ = write_json(&mut stream, 400, &json!({"error": "Incomplete body"}));
            return;
        }
        match serde_json::from_slice::<Value>(&buf) {
            Ok(v) => v,
            Err(_) => {
                let _ = write_json(&mut stream, 400, &json!({"error": "Invalid JSON"}));
                return;
            }
        }
    };

    let endpoint = clean_path.trim_start_matches('/');
    let (status, reply) = core.handle_post(endpoint, body);
    let _ = write_json(&mut stream, status, &reply);
}

fn serve_audio_ticket(
    stream: &mut TcpStream,
    method: &str,
    token: &str,
    range_header: Option<&str>,
    core: &CompanionCore,
) {
    let ticket = {
        let map = core.tickets.lock().unwrap_or_else(|e| e.into_inner());
        map.get(token).cloned()
    };
    let Some(ticket) = ticket else {
        let _ = write_empty_status(stream, "404 Not Found");
        return;
    };
    if ticket.expires_at <= Instant::now() || ticket.generation != core.supervisor.generation() {
        let _ = write_empty_status(stream, "404 Not Found");
        return;
    }

    let total = ticket.content_length;
    let (start, end, partial) = match range_header {
        None => (0, total.saturating_sub(1), false),
        Some(hdr) => match parse_byte_range(hdr, total) {
            Some((s, e)) => (s, e, true),
            None => {
                let resp = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
                return;
            }
        },
    };
    let body_len = if total == 0 { 0 } else { end - start + 1 };
    let mut headers = if partial {
        format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\n")
    } else {
        "HTTP/1.1 200 OK\r\n".to_owned()
    };
    headers.push_str(&format!(
        "Content-Type: {}\r\nContent-Length: {body_len}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        ticket.content_type
    ));
    if stream.write_all(headers.as_bytes()).is_err() {
        return;
    }
    if method == "HEAD" || body_len == 0 {
        let _ = stream.flush();
        return;
    }

    let mut cursor = start;
    let mut remaining = body_len;
    while remaining > 0 {
        if ticket.generation != core.supervisor.generation() {
            break;
        }
        let want = (remaining as usize).min(CHUNK_SIZE);
        match core.supervisor.stream_read(ticket.stream_id, cursor, want) {
            Ok(bytes) if !bytes.is_empty() => {
                if stream.write_all(&bytes).is_err() {
                    break;
                }
                cursor += bytes.len() as u64;
                remaining = remaining.saturating_sub(bytes.len() as u64);
            }
            _ => break,
        }
    }
    let _ = stream.flush();
}

fn write_json(stream: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()
}

fn write_empty_status(stream: &mut TcpStream, status: &str) -> std::io::Result<()> {
    let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(resp.as_bytes())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Companion Client (used inside sandboxed plugin.exe)
// ---------------------------------------------------------------------------

enum CompanionTransport {
    Relay(Arc<HostRelay>),
    Direct {
        port: u16,
        key: String,
        http: reqwest::blocking::Client,
    },
    Unavailable(String),
}

/// Client talking to the plugin's desktop companion (relayed via host on Windows,
/// or direct loopback HTTP in tests).
pub struct CompanionClient {
    transport: CompanionTransport,
    last_warm: Mutex<Option<Instant>>,
}

impl CompanionClient {
    pub fn from_config(config: CompanionConfig, host_relay: Arc<HostRelay>) -> Arc<Self> {
        let transport = match config {
            CompanionConfig::Error(msg) => CompanionTransport::Unavailable(msg),
            CompanionConfig::Endpoint { relay: true, .. } => CompanionTransport::Relay(host_relay),
            CompanionConfig::Endpoint {
                port,
                key,
                relay: false,
            } => {
                let http = reqwest::blocking::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(20))
                    .build()
                    .expect("companion direct client builds");
                CompanionTransport::Direct { port, key, http }
            }
        };
        Arc::new(Self {
            transport,
            last_warm: Mutex::new(None),
        })
    }

    pub fn direct(port: u16, key: String) -> Arc<Self> {
        let http = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .expect("companion direct client builds");
        Arc::new(Self {
            transport: CompanionTransport::Direct { port, key, http },
            last_warm: Mutex::new(None),
        })
    }

    fn post(&self, path: &str, body: Value, timeout_secs: u64) -> Result<Value, String> {
        let (status, resp) = match &self.transport {
            CompanionTransport::Relay(relay) => relay.desktop_request(path, body, timeout_secs)?,
            CompanionTransport::Direct { port, key, http } => {
                let reply = http
                    .post(format!("http://127.0.0.1:{port}/{path}"))
                    .header("Authorization", format!("Bearer {key}"))
                    .timeout(Duration::from_secs(timeout_secs.clamp(1, 20)))
                    .json(&body)
                    .send()
                    .map_err(|e| format!("The desktop companion did not answer: {e}"))?;
                let status = reply.status().as_u16();
                let val: Value = reply
                    .json()
                    .map_err(|_| "The desktop companion returned invalid JSON.".to_owned())?;
                (status, val)
            }
            CompanionTransport::Unavailable(reason) => return Err(reason.clone()),
        };
        if status >= 400 {
            let err = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("The desktop companion rejected the request.");
            return Err(err.to_owned());
        }
        Ok(resp)
    }

    fn run_job(&self, body: Value, total_timeout: Duration) -> Result<Value, String> {
        let started = self.post("job_start", body, 10)?;
        let job_id = started
            .get("job_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| "Companion did not return a job id.".to_owned())?;
        let deadline = Instant::now() + total_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("The desktop companion operation timed out.".into());
            }
            let wait_ms = (remaining.as_millis() as u64).min(10_000).max(500);
            let poll = self.post(
                "job_poll",
                json!({"job_id": job_id, "wait_ms": wait_ms}),
                15,
            )?;
            if poll.get("done").and_then(Value::as_bool) == Some(true) {
                if let Some(err) = poll.get("error").and_then(Value::as_str) {
                    return Err(err.to_owned());
                }
                return Ok(poll.get("ok").cloned().unwrap_or(Value::Null));
            }
        }
    }

    pub fn state(&self) -> CompanionStateSnapshot {
        match self.post("state", json!({}), 15) {
            Ok(val) => CompanionStateSnapshot {
                platform: platform_from_json(&val["platform"]),
                ready: val.get("ready").and_then(Value::as_bool).unwrap_or(false),
                install_progress: install_progress_from_json(&val["install_progress"]),
                worker_snapshot: worker_snapshot_from_json(&val["worker_snapshot"]),
                has_saved_session: val
                    .get("has_saved_session")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                pause_remaining_secs: val.get("pause_remaining_secs").and_then(Value::as_u64),
            },
            Err(reason) => CompanionStateSnapshot {
                platform: PlatformSupport::Unsupported { reason },
                ready: false,
                install_progress: InstallProgress::default(),
                worker_snapshot: WorkerSnapshot {
                    phase: WorkerPhase::Idle,
                    generation: 0,
                    restarts: 0,
                },
                has_saved_session: false,
                pause_remaining_secs: None,
            },
        }
    }

    pub fn refresh_platform(&self) -> Result<(), String> {
        self.run_job(json!({"op": "platform_refresh"}), Duration::from_secs(30))?;
        Ok(())
    }

    pub fn start_install(&self) {
        let _ = self.post("install_start", json!({}), 10);
    }

    pub fn cancel_install(&self) {
        let _ = self.post("install_cancel", json!({}), 10);
    }

    pub fn verify_existing_cache(&self) -> Result<(), String> {
        self.run_job(json!({"op": "install_verify"}), Duration::from_secs(30))?;
        Ok(())
    }

    pub fn import_from_directory(&self, dir: &Path) -> Result<(), String> {
        self.run_job(
            json!({"op": "install_import", "path": dir.to_string_lossy()}),
            Duration::from_secs(60),
        )?;
        Ok(())
    }

    pub fn warm_async(self: &Arc<Self>) {
        if matches!(self.transport, CompanionTransport::Unavailable(_)) {
            return;
        }
        {
            let mut last = self.last_warm.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
                return;
            }
            *last = Some(Instant::now());
        }
        let this = self.clone();
        let _ = thread::Builder::new()
            .name("am-companion-warm".into())
            .spawn(move || {
                // Brief yield so an in-flight `initialize` reply reaches the host first.
                thread::sleep(Duration::from_millis(80));
                let _ = this.post("warm", json!({}), 10);
            });
    }

    pub fn worker_status(&self) -> Result<LosslessStatus, String> {
        let val = self.run_job(json!({"op": "worker_status"}), Duration::from_secs(40))?;
        Ok(lossless_status_from_json(&val))
    }

    pub fn worker_retry(&self) -> Result<(), String> {
        self.run_job(json!({"op": "worker_retry"}), Duration::from_secs(35))?;
        Ok(())
    }

    pub fn sign_in(&self, email: &str, password: &str) -> Result<DrmAuthStep, String> {
        let val = self.run_job(
            json!({"op": "sign_in", "email": email, "password": password}),
            Duration::from_secs(95),
        )?;
        Ok(auth_step_from_json(&val))
    }

    pub fn submit_code(&self, code: &str) -> Result<DrmAuthStep, String> {
        let val = self.run_job(
            json!({"op": "submit_code", "code": code}),
            Duration::from_secs(95),
        )?;
        Ok(auth_step_from_json(&val))
    }

    pub fn resend_code(&self) -> Result<DrmAuthStep, String> {
        let val = self.run_job(json!({"op": "resend_code"}), Duration::from_secs(95))?;
        Ok(auth_step_from_json(&val))
    }

    pub fn cancel_sign_in(&self) -> Result<(), String> {
        let _ = self.post("cancel_sign_in", json!({}), 10)?;
        Ok(())
    }

    pub fn clear_sign_in_pause(&self) {
        let _ = self.post("clear_pause", json!({}), 10);
    }

    pub fn sign_out(&self, forget_device: bool) -> Result<(), String> {
        self.run_job(
            json!({"op": "sign_out", "forget_device": forget_device}),
            Duration::from_secs(35),
        )?;
        Ok(())
    }

    pub fn get_account(&self) -> Result<DrmAccount, String> {
        let val = self.run_job(json!({"op": "get_account"}), Duration::from_secs(40))?;
        Ok(account_from_json(&val))
    }

    pub fn refresh_tokens(&self) -> Result<DrmAccount, String> {
        let val = self.run_job(json!({"op": "refresh_tokens"}), Duration::from_secs(50))?;
        Ok(account_from_json(&val))
    }

    pub fn resolve_stream(
        &self,
        adam_id: &str,
        enhanced_hls: Option<String>,
        prefs: &Preferences,
    ) -> Result<Value, String> {
        self.run_job(
            json!({
                "op": "stream_resolve",
                "adam_id": adam_id,
                "enhanced_hls": enhanced_hls,
                "quality": prefs.quality,
                "prefer_atmos": prefs.prefer_atmos
            }),
            Duration::from_secs(55),
        )
    }

    pub fn clear_streams(&self) {
        let _ = self.post("streams_clear", json!({}), 10);
    }
}

// ---------------------------------------------------------------------------
// JSON wire helpers
// ---------------------------------------------------------------------------

fn platform_to_json(platform: &PlatformSupport) -> Value {
    match platform {
        PlatformSupport::LinuxNative => json!({"kind": "linux_native"}),
        PlatformSupport::WindowsWsl2 { distro } => {
            json!({"kind": "windows_wsl2", "distro": distro})
        }
        PlatformSupport::Unsupported { reason } => {
            json!({"kind": "unsupported", "reason": reason})
        }
    }
}

fn platform_from_json(val: &Value) -> PlatformSupport {
    match val.get("kind").and_then(Value::as_str).unwrap_or("") {
        "linux_native" => PlatformSupport::LinuxNative,
        "windows_wsl2" => PlatformSupport::WindowsWsl2 {
            distro: val
                .get("distro")
                .and_then(Value::as_str)
                .unwrap_or("Ubuntu")
                .to_owned(),
        },
        _ => PlatformSupport::Unsupported {
            reason: val
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("WSL environment is unavailable.")
                .to_owned(),
        },
    }
}

fn install_progress_to_json(p: &InstallProgress) -> Value {
    json!({
        "running": p.running,
        "done_bytes": p.done_bytes,
        "total_bytes": p.total_bytes,
        "current_file": p.current_file,
        "detail": p.detail,
        "error": p.error
    })
}

fn install_progress_from_json(v: &Value) -> InstallProgress {
    InstallProgress {
        running: v.get("running").and_then(Value::as_bool).unwrap_or(false),
        done_bytes: v.get("done_bytes").and_then(Value::as_u64).unwrap_or(0),
        total_bytes: v.get("total_bytes").and_then(Value::as_u64).unwrap_or(0),
        current_file: v
            .get("current_file")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        detail: v
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        error: v.get("error").and_then(Value::as_str).map(str::to_owned),
    }
}

fn worker_snapshot_to_json(s: &WorkerSnapshot) -> Value {
    let (phase, error) = match &s.phase {
        WorkerPhase::Idle => ("idle", None),
        WorkerPhase::Ready => ("ready", None),
        WorkerPhase::Failed(err) => ("failed", Some(err.as_str())),
    };
    json!({
        "phase": phase,
        "error": error,
        "generation": s.generation,
        "restarts": s.restarts
    })
}

fn worker_snapshot_from_json(v: &Value) -> WorkerSnapshot {
    let phase = match v.get("phase").and_then(Value::as_str).unwrap_or("idle") {
        "ready" => WorkerPhase::Ready,
        "failed" => WorkerPhase::Failed(
            v.get("error")
                .and_then(Value::as_str)
                .unwrap_or("FairPlay worker failed.")
                .to_owned(),
        ),
        _ => WorkerPhase::Idle,
    };
    WorkerSnapshot {
        phase,
        generation: v.get("generation").and_then(Value::as_u64).unwrap_or(0),
        restarts: v.get("restarts").and_then(Value::as_u64).unwrap_or(0) as u32,
    }
}

fn lossless_status_to_json(s: &LosslessStatus) -> Value {
    json!({
        "available": s.available,
        "active": s.active,
        "restoring": s.restoring,
        "detail": s.detail
    })
}

fn lossless_status_from_json(v: &Value) -> LosslessStatus {
    LosslessStatus {
        available: v.get("available").and_then(Value::as_bool).unwrap_or(false),
        active: v.get("active").and_then(Value::as_bool).unwrap_or(false),
        restoring: v.get("restoring").and_then(Value::as_bool).unwrap_or(false),
        detail: v
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    }
}

fn auth_step_to_json(step: &DrmAuthStep) -> Value {
    match step {
        DrmAuthStep::Done => json!({"step": "done"}),
        DrmAuthStep::NeedsCode => json!({"step": "needs_code"}),
        DrmAuthStep::CodeRetry { expired } => json!({"step": "code_retry", "expired": expired}),
        DrmAuthStep::Failed(msg) => json!({"step": "failed", "message": msg}),
    }
}

fn auth_step_from_json(v: &Value) -> DrmAuthStep {
    match v.get("step").and_then(Value::as_str).unwrap_or("failed") {
        "done" => DrmAuthStep::Done,
        "needs_code" => DrmAuthStep::NeedsCode,
        "code_retry" => DrmAuthStep::CodeRetry {
            expired: v.get("expired").and_then(Value::as_bool).unwrap_or(false),
        },
        _ => DrmAuthStep::Failed(
            v.get("message")
                .and_then(Value::as_str)
                .unwrap_or("Sign-in failed.")
                .to_owned(),
        ),
    }
}

fn account_to_json(a: &DrmAccount) -> Value {
    json!({
        "media_user_token": a.media_user_token,
        "storefront_id": a.storefront_id
    })
}

fn account_from_json(v: &Value) -> DrmAccount {
    DrmAccount {
        media_user_token: v
            .get("media_user_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        storefront_id: v
            .get("storefront_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    }
}
