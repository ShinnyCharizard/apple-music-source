//! Unified FairPlay runtime interface supporting both in-process execution
//! (Linux native/Flatpak inside `bwrap`) and desktop-companion execution
//! (Windows AppContainer via host-relayed `desktop_companion`).

#![forbid(unsafe_code)]

use crate::account::Preferences;
use crate::companion::{CompanionClient, CompanionStateSnapshot};
use crate::fairplay::installer::{detect_platform_support, FairPlayInstaller};
use crate::fairplay::supervisor::{FairPlaySupervisor, WorkerPhase, WorkerSnapshot};
use crate::fault::RpcFault;
use crate::streaming::StreamServer;
use am_fairplay::{DrmAccount, DrmAuthStep, LosslessStatus};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Abstracts local FairPlay execution (Linux) vs desktop companion execution (Windows).
pub enum FairPlayRuntime {
    Local {
        data_dir: PathBuf,
        installer: Arc<FairPlayInstaller>,
        supervisor: Arc<FairPlaySupervisor>,
        streams: Option<Arc<StreamServer>>,
    },
    Remote {
        installer: Arc<FairPlayInstaller>,
        client: Arc<CompanionClient>,
    },
}

impl FairPlayRuntime {
    pub fn local(
        data_dir: PathBuf,
        installer: Arc<FairPlayInstaller>,
        supervisor: Arc<FairPlaySupervisor>,
        streams: Option<Arc<StreamServer>>,
    ) -> Arc<Self> {
        Arc::new(Self::Local {
            data_dir,
            installer,
            supervisor,
            streams,
        })
    }

    pub fn remote(installer: Arc<FairPlayInstaller>, client: Arc<CompanionClient>) -> Arc<Self> {
        Arc::new(Self::Remote { installer, client })
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    pub fn state(&self) -> CompanionStateSnapshot {
        match self {
            Self::Local {
                data_dir,
                installer,
                supervisor,
                ..
            } => CompanionStateSnapshot {
                platform: detect_platform_support(),
                ready: installer.is_ready(),
                install_progress: installer.snapshot(),
                worker_snapshot: supervisor.snapshot(),
                has_saved_session: data_dir.join("session/session-ready").is_file(),
                pause_remaining_secs: local_pause_remaining(data_dir),
            },
            Self::Remote { client, .. } => client.state(),
        }
    }

    pub fn is_ready(&self) -> bool {
        match self {
            Self::Local { installer, .. } => installer.is_ready(),
            Self::Remote { client, .. } => client.state().ready,
        }
    }

    pub fn refresh_platform(&self) {
        if let Self::Remote { client, .. } = self {
            let _ = client.refresh_platform();
        }
    }

    pub fn manual_linux_command(&self) -> String {
        match self {
            Self::Local { installer, .. } | Self::Remote { installer, .. } => {
                installer.manual_linux_command()
            }
        }
    }

    pub fn manual_windows_command(&self) -> String {
        match self {
            Self::Local { installer, .. } | Self::Remote { installer, .. } => {
                installer.manual_windows_command()
            }
        }
    }

    pub fn start_install(&self) {
        match self {
            Self::Local { installer, .. } => installer.start_install(),
            Self::Remote { client, .. } => client.start_install(),
        }
    }

    pub fn cancel_install(&self) {
        match self {
            Self::Local { installer, .. } => installer.cancel_install(),
            Self::Remote { client, .. } => client.cancel_install(),
        }
    }

    pub fn verify_existing_cache(&self) -> Result<(), String> {
        match self {
            Self::Local { installer, .. } => installer.verify_existing_cache(),
            Self::Remote { client, .. } => client.verify_existing_cache(),
        }
    }

    pub fn import_from_directory(&self, dir: &Path) -> Result<(), String> {
        match self {
            Self::Local { installer, .. } => installer.import_from_directory(dir),
            Self::Remote { client, .. } => client.import_from_directory(dir),
        }
    }

    pub fn warm_async(&self) {
        match self {
            Self::Local { supervisor, .. } => supervisor.warm_async(),
            Self::Remote { client, .. } => client.warm_async(),
        }
    }

    pub fn worker_snapshot(&self) -> WorkerSnapshot {
        match self {
            Self::Local { supervisor, .. } => supervisor.snapshot(),
            Self::Remote { client, .. } => client.state().worker_snapshot,
        }
    }

    pub fn query_worker_status(&self) -> Result<LosslessStatus, String> {
        match self {
            Self::Local {
                data_dir,
                supervisor,
                ..
            } => {
                if matches!(supervisor.snapshot().phase, WorkerPhase::Idle)
                    && !data_dir.join("session/session-ready").is_file()
                {
                    return Ok(LosslessStatus {
                        available: true,
                        active: false,
                        restoring: false,
                        detail: "Not signed in".into(),
                    });
                }
                supervisor.status()
            }
            Self::Remote { client, .. } => {
                let st = client.state();
                if matches!(st.worker_snapshot.phase, WorkerPhase::Idle) && !st.has_saved_session {
                    return Ok(LosslessStatus {
                        available: true,
                        active: false,
                        restoring: false,
                        detail: "Not signed in".into(),
                    });
                }
                client.worker_status()
            }
        }
    }

    pub fn retry_worker(&self) -> Result<(), String> {
        match self {
            Self::Local { supervisor, .. } => supervisor.retry(),
            Self::Remote { client, .. } => client.worker_retry(),
        }
    }

    pub fn sign_in(&self, email: &str, password: &str) -> Result<DrmAuthStep, String> {
        match self {
            Self::Local { supervisor, .. } => supervisor.sign_in(email, password),
            Self::Remote { client, .. } => client.sign_in(email, password),
        }
    }

    pub fn submit_code(&self, code: &str) -> Result<DrmAuthStep, String> {
        match self {
            Self::Local { supervisor, .. } => supervisor.submit_code(code),
            Self::Remote { client, .. } => client.submit_code(code),
        }
    }

    pub fn resend_code(&self) -> Result<DrmAuthStep, String> {
        match self {
            Self::Local { supervisor, .. } => supervisor.resend_code(),
            Self::Remote { client, .. } => client.resend_code(),
        }
    }

    pub fn cancel_sign_in(&self) -> Result<(), String> {
        match self {
            Self::Local { supervisor, .. } => supervisor.cancel_sign_in(),
            Self::Remote { client, .. } => client.cancel_sign_in(),
        }
    }

    pub fn clear_sign_in_pause(&self) {
        match self {
            Self::Local { supervisor, .. } => supervisor.clear_sign_in_pause(),
            Self::Remote { client, .. } => client.clear_sign_in_pause(),
        }
    }

    pub fn sign_out(&self, forget_device: bool) -> Result<(), String> {
        match self {
            Self::Local { supervisor, .. } => supervisor.sign_out(forget_device),
            Self::Remote { client, .. } => client.sign_out(forget_device),
        }
    }

    pub fn get_account(&self) -> Result<DrmAccount, String> {
        match self {
            Self::Local { supervisor, .. } => supervisor.get_account(),
            Self::Remote { client, .. } => client.get_account(),
        }
    }

    pub fn refresh_tokens(&self) -> Result<DrmAccount, String> {
        match self {
            Self::Local { supervisor, .. } => supervisor.refresh_tokens(),
            Self::Remote { client, .. } => client.refresh_tokens(),
        }
    }

    pub fn resolve_stream(
        &self,
        adam_id: &str,
        enhanced_hls: Option<String>,
        prefs: &Preferences,
    ) -> Result<Value, RpcFault> {
        match self {
            Self::Local { streams, .. } => {
                let server = streams.as_ref().ok_or_else(|| {
                    RpcFault::new(-32000, "Local audio stream server is not running.")
                })?;
                server.resolve(adam_id, enhanced_hls, prefs)
            }
            Self::Remote { client, .. } => client
                .resolve_stream(adam_id, enhanced_hls, prefs)
                .map_err(|e| RpcFault::new(-32000, e)),
        }
    }

    pub fn read_stream_relay(&self, url: &str, offset: u64, length: u64) -> Result<Value, RpcFault> {
        match self {
            Self::Local { streams, .. } => {
                let server = streams.as_ref().ok_or_else(|| {
                    RpcFault::new(-32000, "Stream server is not running.")
                        .with_data(json!({"status": 404}))
                })?;
                server.read_relay(url, offset, length)
            }
            Self::Remote { .. } => Err(RpcFault::new(
                -32000,
                "Audio streams are served directly by the desktop companion.",
            )
            .with_data(json!({"status": 404}))),
        }
    }

    pub fn clear_streams(&self) {
        match self {
            Self::Local { streams, .. } => {
                if let Some(s) = streams {
                    s.clear();
                }
            }
            Self::Remote { client, .. } => client.clear_streams(),
        }
    }

    pub fn close(&self) {
        match self {
            Self::Local {
                installer,
                supervisor,
                streams,
                ..
            } => {
                if let Some(s) = streams {
                    s.close();
                }
                installer.cancel_install();
                installer.wait_idle();
                supervisor.stop();
            }
            Self::Remote { client, .. } => {
                client.clear_streams();
            }
        }
    }
}

fn local_pause_remaining(data_dir: &Path) -> Option<u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let text = fs::read_to_string(data_dir.join("session/signin-pause")).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let until = val.get("until").and_then(Value::as_u64)?;
    (until > now).then_some(until - now)
}
