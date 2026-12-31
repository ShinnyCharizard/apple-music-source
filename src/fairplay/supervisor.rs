//! Process supervisor for the isolated `--fairplay-worker` subprocess.
//!
//! Runs `current_exe() --fairplay-worker` directly on Linux, or `wsl.exe` on Windows.
//! A dedicated reader thread correlates replies by `id`, so `Status` and `CancelSignIn`
//! stay responsive even while `SignIn` or `SubmitCode` waits on Apple's servers.

use crate::fairplay::installer::{
    detect_platform_support, profile_hash, to_wsl_path, wsl_exe_path, FairPlayInstaller,
    PlatformSupport,
};
use crate::fairplay::protocol::{WorkerCommand, WorkerEvent, WorkerRequest, PROTOCOL_VERSION};
use base64::Engine;
use am_fairplay::{DrmAccount, DrmAuthStep, LosslessStatus};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(25);
#[cfg(not(target_os = "windows"))]
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_BURST_RESTARTS: u32 = 4;
const BURST_COOLDOWN: Duration = Duration::from_secs(15);
const STABLE_RESET: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerPhase {
    Idle,
    Ready,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct WorkerSnapshot {
    pub phase: WorkerPhase,
    pub generation: u64,
    pub restarts: u32,
}

#[derive(Clone, Debug)]
pub struct OpenedWorkerStream {
    pub stream_id: u64,
    pub codec: String,
    pub content_type: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_depth: Option<u8>,
    pub duration_ms: u64,
    pub content_length: u64,
}

/// How to launch the worker executable. Overridable in tests.
#[derive(Clone, Debug)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
}

struct RunningWorker {
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<WorkerEvent>>>>,
    started_at: Instant,
    exited: Arc<Mutex<Option<String>>>,
}

struct Inner {
    worker: Option<Arc<RunningWorker>>,
    phase: WorkerPhase,
    restarts: u32,
    last_stable_at: Option<Instant>,
    last_failure_at: Option<Instant>,
    last_warm: Option<Instant>,
}

/// Supervises the isolated FairPlay worker process with bounded recovery and generation tracking.
pub struct FairPlaySupervisor {
    data_dir: PathBuf,
    installer: Arc<FairPlayInstaller>,
    custom_spec: Option<LaunchSpec>,
    inner: Mutex<Inner>,
    next_id: AtomicU64,
    generation: AtomicU64,
    warming: AtomicBool,
}

impl FairPlaySupervisor {
    pub fn new(data_dir: PathBuf, installer: Arc<FairPlayInstaller>) -> Self {
        Self {
            data_dir,
            installer,
            custom_spec: None,
            inner: Mutex::new(Inner {
                worker: None,
                phase: WorkerPhase::Idle,
                restarts: 0,
                last_stable_at: None,
                last_failure_at: None,
                last_warm: None,
            }),
            next_id: AtomicU64::new(1),
            generation: AtomicU64::new(0),
            warming: AtomicBool::new(false),
        }
    }

    pub fn with_launch_spec(
        data_dir: PathBuf,
        installer: Arc<FairPlayInstaller>,
        spec: LaunchSpec,
    ) -> Self {
        Self {
            data_dir,
            installer,
            custom_spec: Some(spec),
            inner: Mutex::new(Inner {
                worker: None,
                phase: WorkerPhase::Idle,
                restarts: 0,
                last_stable_at: None,
                last_failure_at: None,
                last_warm: None,
            }),
            next_id: AtomicU64::new(1),
            generation: AtomicU64::new(0),
            warming: AtomicBool::new(false),
        }
    }

    /// Pre-warms the isolated FairPlay worker and restores any saved Apple session
    /// asynchronously in the background (matching `pg-qbz`'s 10 s cooldown pattern),
    /// eliminating multi-second first-play cold start without blocking browsing.
    pub fn warm_async(self: &Arc<Self>) {
        if !self.installer.is_ready() || !self.data_dir.join("session/session-ready").is_file() {
            return;
        }
        {
            let mut st = self.inner.lock().unwrap();
            self.reap_if_exited(&mut st);
            if matches!(st.phase, WorkerPhase::Ready) {
                return;
            }
            if st
                .last_warm
                .is_some_and(|at| at.elapsed() < Duration::from_secs(10))
            {
                return;
            }
            st.last_warm = Some(Instant::now());
        }
        if self
            .warming
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let this = self.clone();
        let _ = thread::Builder::new()
            .name("am-warm".into())
            .spawn(move || {
                // Best-effort warm; actual playback reports any real error.
                let _ = this.status();
                this.warming.store(false, Ordering::Release);
            });
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Returns the active generation only when a live worker is currently running,
    /// reaping any exited worker first so callers never reuse tickets from a dead process.
    pub fn live_generation(&self) -> Option<u64> {
        let mut st = self.inner.lock().unwrap();
        self.reap_if_exited(&mut st);
        st.worker.is_some().then(|| self.generation())
    }

    pub fn snapshot(&self) -> WorkerSnapshot {
        let mut st = self.inner.lock().unwrap();
        self.reap_if_exited(&mut st);
        WorkerSnapshot {
            phase: st.phase.clone(),
            generation: self.generation(),
            restarts: st.restarts,
        }
    }

    /// Resets failure state and restarts the worker cleanly.
    pub fn retry(&self) -> Result<(), String> {
        self.stop();
        {
            let mut st = self.inner.lock().unwrap();
            st.phase = WorkerPhase::Idle;
            st.restarts = 0;
            st.last_failure_at = None;
        }
        self.ensure_running().map(|_| ())
    }

    pub fn status(&self) -> Result<LosslessStatus, String> {
        match self.send(WorkerCommand::Status, DEFAULT_REQUEST_TIMEOUT)? {
            WorkerEvent::Status {
                available,
                active,
                restoring,
                detail,
                ..
            } => Ok(LosslessStatus {
                available,
                active,
                restoring,
                detail,
            }),
            WorkerEvent::Error { message, .. } => Err(message),
            other => Err(format!("unexpected worker status response: {other:?}")),
        }
    }

    pub fn restore(&self) -> Result<(), String> {
        match self.send(WorkerCommand::Restore, DEFAULT_REQUEST_TIMEOUT)? {
            WorkerEvent::Ack { .. } => Ok(()),
            WorkerEvent::Error { message, .. } => Err(message),
            other => Err(format!("unexpected restore response: {other:?}")),
        }
    }

    pub fn sign_in(&self, apple_id: &str, password: &str) -> Result<DrmAuthStep, String> {
        let ev = self.send(
            WorkerCommand::SignIn {
                apple_id: apple_id.to_owned(),
                password: password.to_owned(),
            },
            AUTH_REQUEST_TIMEOUT,
        )?;
        ev.into_auth_step()
    }

    pub fn submit_code(&self, code: &str) -> Result<DrmAuthStep, String> {
        let ev = self.send(
            WorkerCommand::SubmitCode {
                code: code.to_owned(),
            },
            AUTH_REQUEST_TIMEOUT,
        )?;
        ev.into_auth_step()
    }

    pub fn resend_code(&self) -> Result<DrmAuthStep, String> {
        let ev = self.send(WorkerCommand::ResendCode, AUTH_REQUEST_TIMEOUT)?;
        ev.into_auth_step()
    }

    pub fn cancel_sign_in(&self) -> Result<(), String> {
        let maybe_worker = {
            let mut st = self.inner.lock().unwrap();
            self.reap_if_exited(&mut st);
            st.worker.clone()
        };
        let Some(worker) = maybe_worker else {
            return Ok(());
        };
        let _ = self.send_on(&worker, WorkerCommand::CancelSignIn, Duration::from_secs(10));
        Ok(())
    }

    /// Clears any local FairPlay sign-in cooldown file so the user can retry
    /// immediately after changing or verifying their Apple Account password.
    pub fn clear_sign_in_pause(&self) {
        let _ = fs::remove_file(self.data_dir.join("session/signin-pause"));
        let maybe_worker = {
            let mut st = self.inner.lock().unwrap();
            self.reap_if_exited(&mut st);
            st.worker.clone()
        };
        if let Some(worker) = maybe_worker {
            let _ = self.send_on(&worker, WorkerCommand::ClearSignInPause, Duration::from_secs(5));
        } else if cfg!(target_os = "windows") {
            let _ = self.send(WorkerCommand::ClearSignInPause, Duration::from_secs(10));
        }
    }

    pub fn sign_out(&self, forget_device: bool) -> Result<(), String> {
        let scope = if forget_device { "device" } else { "account" }.to_owned();
        match self.send(WorkerCommand::SignOut { scope }, Duration::from_secs(25))? {
            WorkerEvent::Ack { .. } => Ok(()),
            WorkerEvent::Error { message, .. } => Err(message),
            other => Err(format!("unexpected sign_out response: {other:?}")),
        }
    }

    pub fn get_account(&self) -> Result<DrmAccount, String> {
        match self.send(WorkerCommand::GetAccount, DEFAULT_REQUEST_TIMEOUT)? {
            WorkerEvent::Account {
                media_user_token,
                storefront_id,
                ..
            } => Ok(DrmAccount {
                media_user_token,
                storefront_id,
            }),
            WorkerEvent::Error { message, .. } => Err(message),
            other => Err(format!("unexpected account response: {other:?}")),
        }
    }

    /// Renews `MUSIC_TOKEN` through the running FairPlay worker (e.g. after HTTP 401).
    pub fn refresh_tokens(&self) -> Result<DrmAccount, String> {
        match self.send(WorkerCommand::RefreshTokens, Duration::from_secs(45))? {
            WorkerEvent::Account {
                media_user_token,
                storefront_id,
                ..
            } => Ok(DrmAccount {
                media_user_token,
                storefront_id,
            }),
            WorkerEvent::Error { message, .. } => Err(message),
            other => Err(format!("unexpected refresh_tokens response: {other:?}")),
        }
    }

    pub fn stream_open(
        &self,
        track_id: &str,
        enhanced_hls: Option<String>,
        quality: &str,
        prefer_atmos: bool,
    ) -> Result<OpenedWorkerStream, String> {
        match self.send(
            WorkerCommand::StreamOpen {
                track_id: track_id.to_owned(),
                enhanced_hls,
                quality: quality.to_owned(),
                prefer_atmos,
            },
            Duration::from_secs(45),
        )? {
            WorkerEvent::StreamOpened {
                stream_id,
                codec,
                content_type,
                sample_rate,
                channels,
                bit_depth,
                duration_ms,
                content_length,
                ..
            } => Ok(OpenedWorkerStream {
                stream_id,
                codec,
                content_type,
                sample_rate,
                channels,
                bit_depth,
                duration_ms,
                content_length,
            }),
            WorkerEvent::Error { message, .. } => Err(message),
            other => Err(format!("unexpected stream_open response: {other:?}")),
        }
    }

    pub fn stream_read(&self, stream_id: u64, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        match self.send(
            WorkerCommand::StreamRead {
                stream_id,
                offset,
                len,
            },
            Duration::from_secs(45),
        )? {
            WorkerEvent::StreamData { data_b64, .. } => base64::engine::general_purpose::STANDARD
                .decode(data_b64)
                .map_err(|e| format!("invalid base64 from worker: {e}")),
            WorkerEvent::Error { message, .. } => Err(message),
            other => Err(format!("unexpected stream_read response: {other:?}")),
        }
    }

    pub fn stream_close(&self, stream_id: u64) {
        let maybe_worker = {
            let mut st = self.inner.lock().unwrap();
            self.reap_if_exited(&mut st);
            st.worker.clone()
        };
        if let Some(worker) = maybe_worker {
            let _ = self.send_on(
                &worker,
                WorkerCommand::StreamClose { stream_id },
                Duration::from_secs(5),
            );
        }
    }

    pub fn send(&self, cmd: WorkerCommand, timeout: Duration) -> Result<WorkerEvent, String> {
        let worker = self.ensure_running()?;
        let res = self.send_on(&worker, cmd, timeout);
        let worker_died = res.is_err()
            || matches!(
                res,
                Ok(WorkerEvent::Error { ref code, .. }) if code == "worker_exited"
            );
        if worker_died {
            let mut st = self.inner.lock().unwrap();
            self.reap_if_exited(&mut st);
        }
        res
    }

    /// Gracefully stops the worker subprocess if running.
    pub fn stop(&self) {
        let worker = {
            let mut st = self.inner.lock().unwrap();
            st.phase = WorkerPhase::Idle;
            st.worker.take()
        };
        if let Some(worker) = worker {
            let _ = self.send_on(&worker, WorkerCommand::Shutdown, Duration::from_secs(2));
            self.generation.fetch_add(1, Ordering::AcqRel);
            if let Ok(mut child) = worker.child.lock() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn ensure_running(&self) -> Result<Arc<RunningWorker>, String> {
        let mut st = self.inner.lock().unwrap();
        self.reap_if_exited(&mut st);
        if let Some(ref worker) = st.worker {
            return Ok(worker.clone());
        }
        if matches!(st.phase, WorkerPhase::Failed(_)) && st.restarts >= MAX_BURST_RESTARTS {
            if st
                .last_failure_at
                .is_some_and(|at| at.elapsed() >= BURST_COOLDOWN)
            {
                st.restarts = 0;
                st.last_failure_at = None;
            } else {
                return Err(
                    "FairPlay worker paused briefly after repeated crashes; retry in a few seconds."
                        .into(),
                );
            }
        }
        if st.restarts > 0 {
            let backoff = if st.restarts == 1 {
                Duration::from_millis(400)
            } else {
                Duration::from_secs(1)
            };
            drop(st);
            thread::sleep(backoff);
            st = self.inner.lock().unwrap();
            self.reap_if_exited(&mut st);
            if let Some(ref worker) = st.worker {
                return Ok(worker.clone());
            }
        }

        let spec = self.build_launch_spec()?;
        let spawned = self.spawn_and_handshake(&spec);
        match spawned {
            Ok(worker) => {
                let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                st.worker = Some(worker.clone());
                st.phase = WorkerPhase::Ready;
                st.last_stable_at = Some(Instant::now());
                self.record_status("ready", None, generation, st.restarts);
                Ok(worker)
            }
            Err(err) => {
                st.restarts = st.restarts.saturating_add(1);
                st.last_failure_at = Some(Instant::now());
                st.phase = WorkerPhase::Failed(err.clone());
                let generation = self.generation();
                self.record_status("failed", Some(&err), generation, st.restarts);
                Err(err)
            }
        }
    }

    fn reap_if_exited(&self, st: &mut Inner) {
        let should_drop = match &st.worker {
            Some(w) => {
                if w.exited.lock().unwrap().is_some() {
                    true
                } else {
                    if st
                        .last_stable_at
                        .is_some_and(|t| t.elapsed() >= STABLE_RESET)
                    {
                        st.restarts = 0;
                    }
                    false
                }
            }
            None => false,
        };
        if should_drop && let Some(worker) = st.worker.take() {
            let exit_detail = reap_child_status(&worker.child);
            let mut reason = worker
                .exited
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "worker exited unexpectedly".into());
            if let Some(detail) = exit_detail {
                reason = format!("{reason} ({detail})");
            }
            append_worker_diag(
                &self.data_dir.join("fairplay-worker.log"),
                &format!("[WARN] supervisor reaped worker: {reason}"),
            );
            let ran_for = worker.started_at.elapsed();
            if ran_for >= STABLE_RESET {
                st.restarts = 1;
            } else {
                st.restarts = st.restarts.saturating_add(1);
            }
            st.last_failure_at = Some(Instant::now());
            let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
            st.phase = WorkerPhase::Failed(reason.clone());
            self.record_status("exited", Some(&reason), generation, st.restarts);
        }
    }

    fn build_launch_spec(&self) -> Result<LaunchSpec, String> {
        if let Some(ref custom) = self.custom_spec {
            return Ok(custom.clone());
        }
        if !self.installer.is_ready() {
            return Err(
                "FairPlay components are not installed yet. Download them in Step 1 of plugin settings."
                    .into(),
            );
        }
        let runtime_dir = self
            .installer
            .runtime_dir()
            .ok_or_else(|| "Plugin runtime directory is missing.".to_owned())?;

        match detect_platform_support() {
            PlatformSupport::LinuxNative => {
                let exe = std::env::current_exe()
                    .map_err(|e| format!("could not locate plugin executable: {e}"))?;
                let session_dir = self.data_dir.join("session");
                Ok(LaunchSpec {
                    program: exe,
                    args: vec![
                        "--fairplay-worker".into(),
                        "--library".into(),
                        runtime_dir.join("libhybris-core.so").display().to_string(),
                        "--linker-dir".into(),
                        runtime_dir.join("hybris-linker").display().to_string(),
                        "--lib64-dir".into(),
                        self.installer.lib64_dir().display().to_string(),
                        "--session-dir".into(),
                        session_dir.display().to_string(),
                    ],
                })
            }
            PlatformSupport::WindowsWsl2 { distro } => {
                let worker_elf = runtime_dir.join("fairplay-worker");
                if !worker_elf.is_file() {
                    return Err(format!(
                        "Linux FairPlay worker binary is missing at {}.",
                        worker_elf.display()
                    ));
                }
                let hash = profile_hash(&self.data_dir);
                let wsl_worker = to_wsl_path(&worker_elf);
                let wsl_lib = to_wsl_path(&runtime_dir.join("libhybris-core.so"));
                let wsl_linker = to_wsl_path(&runtime_dir.join("hybris-linker"));
                // Write a pure-LF launcher script into data_dir so `wsl.exe -e sh <script> <args...>`
                // passes zero quotes/newlines/shell metacharacters across Windows CreateProcessW,
                // and copies the worker + hybris runtime onto fast WSL ext4 with proper +x bits.
                let launch_script = self.data_dir.join("launch-worker.sh");
                fs::create_dir_all(&self.data_dir)
                    .map_err(|e| format!("could not create plugin data directory: {e}"))?;
                let script_body = concat!(
                    "set -eu\n",
                    "H=\"${HOME:-}\"\n",
                    "if [ -z \"$H\" ]; then H=\"$(getent passwd \"$(id -u)\" | cut -d: -f6)\"; fi\n",
                    "RT=\"$H/.cache/apple-music-fairplay/$4/runtime\"\n",
                    "SESS=\"$H/.local/share/apple-music-fairplay/$4/session\"\n",
                    "mkdir -p \"$RT/hybris-linker\" \"$SESS\"\n",
                    "cmp -s \"$1\" \"$RT/fairplay-worker\" 2>/dev/null || { cp -f \"$1\" \"$RT/.fairplay-worker.tmp\" && chmod 755 \"$RT/.fairplay-worker.tmp\" && mv -f \"$RT/.fairplay-worker.tmp\" \"$RT/fairplay-worker\"; }\n",
                    "cmp -s \"$2\" \"$RT/libhybris-core.so\" 2>/dev/null || { cp -f \"$2\" \"$RT/.libhybris-core.so.tmp\" && chmod 644 \"$RT/.libhybris-core.so.tmp\" && mv -f \"$RT/.libhybris-core.so.tmp\" \"$RT/libhybris-core.so\"; }\n",
                    "cmp -s \"$3/q.so\" \"$RT/hybris-linker/q.so\" 2>/dev/null || { cp -f \"$3/q.so\" \"$RT/hybris-linker/.q.so.tmp\" && chmod 644 \"$RT/hybris-linker/.q.so.tmp\" && mv -f \"$RT/hybris-linker/.q.so.tmp\" \"$RT/hybris-linker/q.so\"; }\n",
                    "exec \"$RT/fairplay-worker\" --fairplay-worker --library \"$RT/libhybris-core.so\" --linker-dir \"$RT/hybris-linker\" --lib64-dir \"$H/.cache/apple-music-fairplay/$4/fairplay/rootfs/system/lib64\" --session-dir \"$SESS\"\n",
                );
                fs::write(&launch_script, script_body.as_bytes())
                    .map_err(|e| format!("could not write WSL worker launcher script: {e}"))?;
                let wsl_script = to_wsl_path(&launch_script);
                Ok(LaunchSpec {
                    program: wsl_exe_path(),
                    args: vec![
                        "-d".into(),
                        distro,
                        "-e".into(),
                        "sh".into(),
                        wsl_script,
                        wsl_worker,
                        wsl_lib,
                        wsl_linker,
                        hash,
                    ],
                })
            }
            PlatformSupport::Unsupported { reason } => Err(reason),
        }
    }

    fn spawn_and_handshake(&self, spec: &LaunchSpec) -> Result<Arc<RunningWorker>, String> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start FairPlay worker: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "worker stdin unavailable".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "worker stdout unavailable".to_owned())?;
        let stderr = child.stderr.take();

        // Drain stderr into a bounded private diagnostic log (max 32 KiB) without ever
        // writing to host stdout. Worker logs never contain passwords, codes, or tokens.
        if let Some(stderr) = stderr {
            let log_path = self.data_dir.join("fairplay-worker.log");
            let _ = thread::Builder::new()
                .name("am-worker-err".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        append_worker_diag(&log_path, &line);
                    }
                });
        }

        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<WorkerEvent>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let exited: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);

        let pending_bg = pending.clone();
        let exited_bg = exited.clone();
        thread::Builder::new()
            .name("am-worker-io".into())
            .spawn(move || {
                let mut ready_tx = Some(ready_tx);
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(ev) = serde_json::from_str::<WorkerEvent>(&line) else {
                        continue;
                    };
                    if let WorkerEvent::Ready {
                        protocol_version, ..
                    } = ev
                    {
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Ok(protocol_version));
                        }
                        continue;
                    }
                    if let Some(id) = ev.id() {
                        let waiter = pending_bg.lock().unwrap().remove(&id);
                        if let Some(tx) = waiter {
                            let _ = tx.send(ev);
                        }
                    }
                }
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err("FairPlay worker exited before ready handshake".into()));
                }
                *exited_bg.lock().unwrap() = Some("FairPlay worker closed its pipe".into());
                let mut map = pending_bg.lock().unwrap();
                for (_, tx) in map.drain() {
                    let _ = tx.send(WorkerEvent::Error {
                        id: None,
                        code: "worker_exited".into(),
                        message: "FairPlay worker exited while handling a request.".into(),
                    });
                }
            })
            .map_err(|e| format!("could not spawn worker reader thread: {e}"))?;

        let version = ready_rx
            .recv_timeout(HANDSHAKE_TIMEOUT)
            .map_err(|_| "FairPlay worker timed out waiting for ready handshake".to_owned())??;
        if version != PROTOCOL_VERSION {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "FairPlay worker protocol mismatch (got {version}, expected {PROTOCOL_VERSION})"
            ));
        }

        let worker = Arc::new(RunningWorker {
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            pending,
            started_at: Instant::now(),
            exited,
        });

        match self.send_on(
            &worker,
            WorkerCommand::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
            Duration::from_secs(5),
        )? {
            WorkerEvent::Ack { .. } => Ok(worker),
            other => Err(format!("FairPlay worker rejected hello: {other:?}")),
        }
    }

    fn send_on(
        &self,
        worker: &RunningWorker,
        cmd: WorkerCommand,
        timeout: Duration,
    ) -> Result<WorkerEvent, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        worker.pending.lock().unwrap().insert(id, tx);

        let payload = serde_json::to_string(&WorkerRequest { id, cmd })
            .map_err(|e| format!("could not encode worker command: {e}"))?;
        {
            let mut stdin = worker.stdin.lock().unwrap();
            if writeln!(stdin, "{payload}").is_err() || stdin.flush().is_err() {
                worker.pending.lock().unwrap().remove(&id);
                return Err("FairPlay worker pipe closed".into());
            }
        }
        match rx.recv_timeout(timeout) {
            Ok(ev) => Ok(ev),
            Err(_) => {
                worker.pending.lock().unwrap().remove(&id);
                Err("FairPlay worker timed out".into())
            }
        }
    }

    fn record_status(&self, phase: &str, error: Option<&str>, generation: u64, restarts: u32) {
        let path = self.data_dir.join("runtime-status.json");
        let doc = json!({
            "phase": phase,
            "generation": generation,
            "restarts": restarts,
            "error": error,
        });
        let _ = write_json_atomic(&path, &doc);
    }
}

impl Drop for FairPlaySupervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn reap_child_status(child: &Mutex<Child>) -> Option<String> {
    let mut guard = child.lock().ok()?;
    let status = match guard.try_wait() {
        Ok(Some(st)) => Some(st),
        Ok(None) => {
            let _ = guard.kill();
            guard.wait().ok()
        }
        Err(_) => None,
    }?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return Some(format!("signal {sig}"));
        }
    }
    status.code().map(|c| format!("exit code {c}"))
}

fn append_worker_diag(path: &Path, line: &str) {
    const MAX_LOG_BYTES: u64 = 32 * 1024;
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let truncate = fs::metadata(path).is_ok_and(|m| m.len() >= MAX_LOG_BYTES);
    let mut opts = fs::OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(path) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "{ts} {line}");
    }
}

fn write_json_atomic(path: &Path, value: &serde_json::Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fairplay::installer::LibraryFetcher;
    use crate::fairplay::manifest::FairPlayManifest;

    struct DummyFetcher;
    impl LibraryFetcher for DummyFetcher {
        fn open(&self, _url: &str) -> Result<Box<dyn std::io::Read + Send>, String> {
            Err("unused".into())
        }
    }

    #[test]
    #[cfg(unix)]
    fn supervises_mock_worker_handshake_status_and_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("mock-worker.sh");
        fs::write(
            &script,
            r#"#!/bin/sh
echo '{"event":"ready","protocol_version":1,"backend":"mock"}'
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"cmd":"hello"'*) echo "{\"event\":\"ack\",\"id\":$id}" ;;
    *'"cmd":"status"'*) echo "{\"event\":\"status\",\"id\":$id,\"available\":true,\"active\":true,\"restoring\":false,\"detail\":\"ok\"}" ;;
    *'"cmd":"get_account"'*) echo "{\"event\":\"account\",\"id\":$id,\"media_user_token\":\"tok-xyz\",\"storefront_id\":\"143441\"}" ;;
    *'"cmd":"shutdown"'*) echo "{\"event\":\"ack\",\"id\":$id}"; exit 0 ;;
  esac
done
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let installer = Arc::new(FairPlayInstaller::with_fetcher(
            FairPlayManifest::load_embedded().unwrap(),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            None,
            Arc::new(DummyFetcher),
        ));
        let sup = FairPlaySupervisor::with_launch_spec(
            tmp.path().join("data"),
            installer,
            LaunchSpec {
                program: script,
                args: vec![],
            },
        );
        let st = sup.status().unwrap();
        assert!(st.available && st.active);
        assert_eq!(sup.generation(), 1);

        let acct = sup.get_account().unwrap();
        assert_eq!(acct.media_user_token, "tok-xyz");
        assert_eq!(acct.storefront_id, "143441");

        sup.stop();
        assert_eq!(sup.generation(), 2);
    }
}
