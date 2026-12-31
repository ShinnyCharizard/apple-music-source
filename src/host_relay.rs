//! Bidirectional JSON-RPC channel to the host (`host.request` / `host.reply`).
//!
//! Used when the host runs this plugin inside a sandbox that cannot reach the
//! loopback interface directly (such as Windows AppContainer): control requests
//! to the unsandboxed desktop companion are forwarded through the host via
//! `desktop.request`, while the audio engine connects directly to the companion.

#![forbid(unsafe_code)]

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

type OutFn = Arc<dyn Fn(Value) -> Result<(), String> + Send + Sync>;

/// Routes outbound `host.request` notifications and correlates inbound `host.reply` messages.
#[derive(Default)]
pub struct HostRelay {
    out: Mutex<Option<OutFn>>,
    pending: Mutex<HashMap<String, mpsc::Sender<Result<Value, String>>>>,
    next: AtomicU64,
}

impl HostRelay {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Attaches the host output writer (typically the serialized JSON-RPC stdout lock).
    pub fn attach(&self, writer: OutFn) {
        *self.out.lock().unwrap_or_else(|e| e.into_inner()) = Some(writer);
    }

    /// Detaches the host output writer and wakes any waiting callers immediately.
    pub fn detach(&self) {
        *self.out.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let drained: Vec<_> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, tx) in drained {
            let _ = tx.send(Err("The host disconnected.".into()));
        }
    }

    /// Sends one `host.request` notification and waits up to `wait` for the matching `host.reply`.
    pub fn call(&self, method: &str, params: Value, wait: Duration) -> Result<Value, String> {
        let writer = self
            .out
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "The host relay is not connected.".to_owned())?;
        let id = format!("host-{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), tx);

        let request = json!({
            "jsonrpc": "2.0",
            "method": "host.request",
            "params": {
                "id": id,
                "method": method,
                "params": params
            }
        });
        if let Err(err) = writer(request) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(format!("The host relay write failed: {err}"));
        }

        let answer = rx.recv_timeout(wait);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        match answer {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => Err(err),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err("The host did not answer the companion request in time.".into())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("The host disconnected.".into()),
        }
    }

    /// Delivers an inbound `host.reply` notification from stdin to its waiting caller.
    pub fn reply(&self, params: &Value) {
        let id = params.get("id").and_then(Value::as_str).unwrap_or_default();
        if id.is_empty() {
            return;
        }
        let waiting = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        if let Some(tx) = waiting {
            let outcome = match params.get("error").and_then(Value::as_str) {
                Some(err) => Err(err.to_owned()),
                None => Ok(params.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.send(outcome);
        }
    }

    /// Calls one endpoint on this plugin's desktop companion through the host relay.
    ///
    /// `path` must be a single lowercase `[a-z_]` word (1..=32 bytes).
    /// `timeout_secs` is clamped to the host's 1..=20 s limit.
    pub fn desktop_request(
        &self,
        path: &str,
        body: Value,
        timeout_secs: u64,
    ) -> Result<(u16, Value), String> {
        let secs = timeout_secs.clamp(1, 20);
        let reply = self.call(
            "desktop.request",
            json!({
                "path": path,
                "body": body,
                "timeout": secs
            }),
            Duration::from_secs(secs + 5),
        )?;
        let status = reply
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| "The desktop companion reply had no HTTP status.".to_owned())?;
        let resp_body = reply.get("body").cloned().unwrap_or(Value::Null);
        Ok((status, resp_body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn matches_replies_by_id_and_ignores_unrelated_ids() {
        let relay = HostRelay::new();
        let (tx, rx) = mpsc::channel::<Value>();
        relay.attach(Arc::new(move |val| {
            tx.send(val).map_err(|e| e.to_string())
        }));

        let caller = relay.clone();
        let handle = thread::spawn(move || {
            caller.desktop_request("state", json!({"check": true}), 5)
        });

        let sent = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(sent["method"], "host.request");
        assert_eq!(sent["params"]["method"], "desktop.request");
        assert_eq!(sent["params"]["params"]["path"], "state");
        let id = sent["params"]["id"].as_str().unwrap().to_owned();

        relay.reply(&json!({"id": "host-unrelated", "result": {"status": 500, "body": {}}}));
        relay.reply(&json!({"id": id, "result": {"status": 200, "body": {"ready": true}}}));

        let (status, body) = handle.join().unwrap().unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, json!({"ready": true}));
    }

    #[test]
    fn propagates_host_error_and_handles_detach() {
        let relay = HostRelay::new();
        let (tx, rx) = mpsc::channel::<Value>();
        relay.attach(Arc::new(move |val| {
            tx.send(val).map_err(|e| e.to_string())
        }));

        let caller = relay.clone();
        let handle = thread::spawn(move || caller.desktop_request("warm", json!({}), 5));
        let sent = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let id = sent["params"]["id"].as_str().unwrap().to_owned();
        relay.reply(&json!({"id": id, "error": "The desktop companion is not running."}));
        assert_eq!(
            handle.join().unwrap().unwrap_err(),
            "The desktop companion is not running."
        );

        let caller2 = relay.clone();
        let handle2 = thread::spawn(move || caller2.desktop_request("state", json!({}), 5));
        let _ = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        relay.detach();
        assert!(handle2.join().unwrap().is_err());
    }

    #[test]
    fn fails_immediately_when_unattached() {
        let relay = HostRelay::new();
        assert!(relay.desktop_request("state", json!({}), 2).is_err());
    }
}
