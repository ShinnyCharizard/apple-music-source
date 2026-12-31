//! Structured JSON-RPC errors with EN/ES localization and retry metadata.

use am_api::ApiError;
use serde_json::{json, Value};

pub type RpcResult = Result<Value, RpcFault>;

#[derive(Debug, Clone)]
pub struct RpcFault {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcFault {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(-32001, message)
    }

    pub fn uninitialized() -> Self {
        Self::new(-32002, "The plugin has not been initialized.")
    }

    pub fn unknown_method(method: &str) -> Self {
        Self::new(-32601, format!("Unknown plugin operation: {method}"))
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn rate_limited(seconds: u64, spanish: bool) -> Self {
        let secs = seconds.clamp(1, 3600);
        let msg = if spanish {
            format!("Apple Music pidio esperar {secs} segundos antes de volver a intentar.")
        } else {
            format!("Apple Music asked to wait {secs} seconds before trying again.")
        };
        Self::new(-32000, msg).with_data(json!({
            "status": 429,
            "category": "rate_limit",
            "retry_after_ms": secs * 1000,
            "retryable": true
        }))
    }

    pub fn service_outage(status: u16, spanish: bool) -> Self {
        let msg = if spanish {
            format!("Apple Music no responde en este momento (HTTP {status}). Es un problema del servicio, no de the host.")
        } else {
            format!("Apple Music is temporarily unavailable (HTTP {status}). This is a service issue, not the host.")
        };
        Self::new(-32000, msg).with_data(json!({
            "terminal": true,
            "kind": "service_outage",
            "status": status
        }))
    }

    pub fn from_api(err: ApiError, spanish: bool) -> Self {
        match err {
            ApiError::NetworkDisabled => Self::new(
                -32000,
                if spanish {
                    "El acceso a la red esta desactivado para este plugin."
                } else {
                    "Network access is disabled for this plugin."
                },
            )
            .with_data(json!({"terminal": true})),
            ApiError::Unauthorized | ApiError::AuthRejected(_) => Self::unauthorized(if spanish {
                "La sesion de Apple Music no esta autorizada. Revisa la cuenta en los ajustes del plugin."
            } else {
                "Apple Music authorization failed. Review your account in plugin settings."
            }),
            ApiError::RateLimited(secs) => Self::rate_limited(secs, spanish),
            ApiError::ServiceOutage(status) => Self::service_outage(status, spanish),
            other => Self::new(-32000, other.to_string()),
        }
    }
}
