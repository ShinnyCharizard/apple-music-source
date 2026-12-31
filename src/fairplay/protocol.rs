//! Versioned JSON-lines IPC protocol between the main plugin and `--fairplay-worker`.

use am_fairplay::DrmAuthStep;
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerRequest {
    pub id: u64,
    #[serde(flatten)]
    pub cmd: WorkerCommand,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum WorkerCommand {
    Hello {
        protocol_version: u32,
    },
    Ping,
    Status,
    Restore,
    SignIn {
        apple_id: String,
        password: String,
    },
    SubmitCode {
        code: String,
    },
    ResendCode,
    CancelSignIn,
    ClearSignInPause,
    SignOut {
        scope: String,
    },
    GetAccount,
    RefreshTokens,
    ResolveHls {
        adam_id: String,
    },
    StreamOpen {
        track_id: String,
        #[serde(default)]
        enhanced_hls: Option<String>,
        quality: String,
        prefer_atmos: bool,
    },
    StreamRead {
        stream_id: u64,
        offset: u64,
        len: usize,
    },
    StreamClose {
        stream_id: u64,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WorkerEvent {
    Ready {
        protocol_version: u32,
        backend: String,
    },
    Ack {
        id: Option<u64>,
    },
    Pong {
        id: Option<u64>,
    },
    Status {
        id: Option<u64>,
        available: bool,
        active: bool,
        restoring: bool,
        detail: String,
    },
    AuthStep {
        id: Option<u64>,
        step: String,
        #[serde(default)]
        expired: Option<bool>,
        #[serde(default)]
        message: Option<String>,
    },
    Account {
        id: Option<u64>,
        media_user_token: String,
        storefront_id: String,
    },
    Hls {
        id: Option<u64>,
        url: String,
    },
    StreamOpened {
        id: Option<u64>,
        stream_id: u64,
        codec: String,
        content_type: String,
        sample_rate: u32,
        channels: u8,
        #[serde(default)]
        bit_depth: Option<u8>,
        duration_ms: u64,
        content_length: u64,
    },
    StreamData {
        id: Option<u64>,
        data_b64: String,
    },
    Error {
        id: Option<u64>,
        code: String,
        message: String,
    },
}

impl WorkerEvent {
    pub fn id(&self) -> Option<u64> {
        match self {
            Self::Ready { .. } => None,
            Self::Ack { id }
            | Self::Pong { id }
            | Self::Status { id, .. }
            | Self::AuthStep { id, .. }
            | Self::Account { id, .. }
            | Self::Hls { id, .. }
            | Self::StreamOpened { id, .. }
            | Self::StreamData { id, .. }
            | Self::Error { id, .. } => *id,
        }
    }

    pub fn from_auth_step(id: Option<u64>, step: DrmAuthStep) -> Self {
        match step {
            DrmAuthStep::Done => Self::AuthStep {
                id,
                step: "done".into(),
                expired: None,
                message: None,
            },
            DrmAuthStep::NeedsCode => Self::AuthStep {
                id,
                step: "needs_code".into(),
                expired: None,
                message: None,
            },
            DrmAuthStep::CodeRetry { expired } => Self::AuthStep {
                id,
                step: "code_retry".into(),
                expired: Some(expired),
                message: None,
            },
            DrmAuthStep::Failed(message) => Self::AuthStep {
                id,
                step: "failed".into(),
                expired: None,
                message: Some(message),
            },
        }
    }

    pub fn into_auth_step(self) -> Result<DrmAuthStep, String> {
        match self {
            Self::AuthStep {
                step,
                expired,
                message,
                ..
            } => match step.as_str() {
                "done" => Ok(DrmAuthStep::Done),
                "needs_code" => Ok(DrmAuthStep::NeedsCode),
                "code_retry" => Ok(DrmAuthStep::CodeRetry {
                    expired: expired.unwrap_or(false),
                }),
                "failed" => Ok(DrmAuthStep::Failed(
                    message.unwrap_or_else(|| "Sign-in failed".into()),
                )),
                other => Err(format!("unexpected auth_step: {other}")),
            },
            Self::Error { message, .. } => Ok(DrmAuthStep::Failed(message)),
            other => Err(format!("unexpected worker response: {other:?}")),
        }
    }
}
