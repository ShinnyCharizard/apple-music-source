//! Durable measured-listening outbox (`playback_events: 1`) reporting plays to
//! `https://universal-activity-service.itunes.apple.com/play` and maintaining
//! the local "Recently played" shelf.

use crate::fault::{RpcFault, RpcResult};
use am_api::{ApiClient, ApiError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_OUTBOX: usize = 500;
const MAX_HISTORY: usize = 100;
const MAX_SPANS: usize = 96;
const ACTIVITY_URL: &str = "https://universal-activity-service.itunes.apple.com/play";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Span {
    start: i64,
    end: i64,
    at: i64,
    until: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct QueuedListen {
    id: String,
    account: String,
    song_id: String,
    duration_ms: i64,
    reason: String,
    spans: Vec<Span>,
    track: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedState {
    outbox: VecDeque<QueuedListen>,
    history: VecDeque<Value>,
    sent: u64,
}

struct ActivePlay {
    account: String,
    song_id: String,
    duration_ms: i64,
    track: Value,
    playing: bool,
    span_start_pos: i64,
    span_start_wall: i64,
    spans: Vec<Span>,
}

struct Inner {
    state: PersistedState,
    resolutions: HashMap<String, (String, Value)>,
    active: HashMap<String, ActivePlay>,
    last_error: Option<String>,
    retry_after: Option<std::time::Instant>,
}

pub struct Reports {
    path: PathBuf,
    api: Arc<ApiClient>,
    inner: Arc<Mutex<Inner>>,
    closed: Arc<AtomicBool>,
    flusher: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Reports {
    pub fn new(data_dir: &Path, api: Arc<ApiClient>) -> Arc<Self> {
        let path = data_dir.join("reports.json");
        let state = load_state(&path);
        Arc::new(Self {
            path,
            api,
            inner: Arc::new(Mutex::new(Inner {
                state,
                resolutions: HashMap::new(),
                active: HashMap::new(),
                last_error: None,
                retry_after: None,
            })),
            closed: Arc::new(AtomicBool::new(false)),
            flusher: Mutex::new(None),
        })
    }

    pub fn start(self: &Arc<Self>) {
        let mut slot = self.flusher.lock().unwrap();
        if slot.is_some() {
            return;
        }
        let this = self.clone();
        let handle = thread::Builder::new()
            .name("am-reports".into())
            .spawn(move || {
                while !this.closed.load(Ordering::Acquire) {
                    this.flush_once();
                    for _ in 0..20 {
                        if this.closed.load(Ordering::Acquire) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .ok();
        *slot = handle;
    }

    /// Registers a resolved track and returns an opaque `resolution_id`.
    pub fn ticket(&self, account_id: &str, track: Value) -> String {
        let id = make_event_id();
        let mut guard = self.inner.lock().unwrap();
        if guard.resolutions.len() >= 128 {
            guard.resolutions.clear();
        }
        guard
            .resolutions
            .insert(id.clone(), (account_id.to_owned(), track));
        id
    }

    /// Processes an ordered `playback.event` from the host.
    pub fn event(&self, account_id: &str, params: &Value) -> RpcResult {
        let kind = params.get("kind").and_then(Value::as_str).unwrap_or("");
        let playback_id = params
            .get("playback_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let pos_ms = params
            .get("position_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        let now = now_millis();

        let mut guard = self.inner.lock().unwrap();
        match kind {
            "started" => {
                let res_id = params
                    .get("resolution_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some((owner, track)) = guard.resolutions.remove(res_id) else {
                    return Ok(json!({"accepted": false, "discard": true}));
                };
                if owner != account_id {
                    return Ok(json!({"accepted": false, "discard": true}));
                }
                let song_id = track
                    .get("ref")
                    .and_then(Value::as_str)
                    .and_then(|r| r.split('@').next()?.rsplit(':').next())
                    .unwrap_or("")
                    .to_owned();
                let duration_ms = track
                    .get("duration_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if song_id.is_empty() || !song_id.bytes().all(|b| b.is_ascii_digit()) {
                    return Ok(json!({"accepted": false, "discard": true}));
                }
                guard.active.insert(
                    playback_id.to_owned(),
                    ActivePlay {
                        account: owner,
                        song_id,
                        duration_ms,
                        track: track.clone(),
                        playing: true,
                        span_start_pos: pos_ms,
                        span_start_wall: now,
                        spans: Vec::new(),
                    },
                );
                // Remember in local recently-played shelf immediately.
                let track_ref = track.get("ref").and_then(Value::as_str).unwrap_or("").to_owned();
                guard
                    .state
                    .history
                    .retain(|t| t.get("ref").and_then(Value::as_str) != Some(track_ref.as_str()));
                guard.state.history.push_front(track);
                while guard.state.history.len() > MAX_HISTORY {
                    guard.state.history.pop_back();
                }
                let _ = save_state(&self.path, &guard.state);
                Ok(json!({"accepted": true}))
            }
            "progress" => {
                if let Some(play) = guard.active.get_mut(playback_id) {
                    if play.account != account_id {
                        return Ok(json!({"accepted": false, "discard": true}));
                    }
                    let state = params
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("playing");
                    let played_pos = params
                        .get("position_ms")
                        .or_else(|| params.get("played_ms"))
                        .and_then(Value::as_i64)
                        .unwrap_or(pos_ms)
                        .max(0);
                    match state {
                        "paused" => {
                            close_span(play, played_pos, now);
                            play.playing = false;
                        }
                        "seeking" => {
                            close_span(play, played_pos, now);
                            play.span_start_pos = played_pos;
                            play.span_start_wall = now;
                        }
                        _ => {
                            if !play.playing {
                                play.playing = true;
                                play.span_start_pos = played_pos;
                                play.span_start_wall = now;
                            }
                        }
                    }
                    Ok(json!({"accepted": true}))
                } else {
                    Ok(json!({"accepted": false, "discard": true}))
                }
            }
            "paused" | "seeked" => {
                if let Some(play) = guard.active.get_mut(playback_id) {
                    if play.account != account_id {
                        return Ok(json!({"accepted": false, "discard": true}));
                    }
                    close_span(play, pos_ms, now);
                    if kind == "seeked" {
                        let to = params
                            .get("to_ms")
                            .and_then(Value::as_i64)
                            .unwrap_or(pos_ms)
                            .max(0);
                        play.span_start_pos = to;
                        play.span_start_wall = now;
                    } else {
                        play.playing = false;
                    }
                    Ok(json!({"accepted": true}))
                } else {
                    Ok(json!({"accepted": false, "discard": true}))
                }
            }
            "resumed" => {
                if let Some(play) = guard.active.get_mut(playback_id) {
                    if play.account != account_id {
                        return Ok(json!({"accepted": false, "discard": true}));
                    }
                    play.playing = true;
                    play.span_start_pos = pos_ms;
                    play.span_start_wall = now;
                    Ok(json!({"accepted": true}))
                } else {
                    Ok(json!({"accepted": false, "discard": true}))
                }
            }
            "ended" => {
                let Some(mut play) = guard.active.remove(playback_id) else {
                    return Ok(json!({"accepted": false, "discard": true}));
                };
                if play.account != account_id {
                    return Ok(json!({"accepted": false, "discard": true}));
                }
                close_span(&mut play, pos_ms, now);
                if !play.spans.is_empty() && play.duration_ms > 0 {
                    let reason = params
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("stopped")
                        .to_owned();
                    let entry = QueuedListen {
                        id: make_event_id(),
                        account: play.account,
                        song_id: play.song_id,
                        duration_ms: play.duration_ms,
                        reason,
                        spans: play.spans,
                        track: play.track,
                    };
                    guard.state.outbox.push_back(entry);
                    while guard.state.outbox.len() > MAX_OUTBOX {
                        guard.state.outbox.pop_front();
                    }
                    let _ = save_state(&self.path, &guard.state);
                }
                Ok(json!({"accepted": true}))
            }
            _ => Err(RpcFault::invalid("Unknown playback event kind.")),
        }
    }

    pub fn history(&self, limit: usize) -> Vec<Value> {
        self.inner
            .lock()
            .unwrap()
            .state
            .history
            .iter()
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn status(&self) -> Value {
        let guard = self.inner.lock().unwrap();
        json!({
            "queued": guard.state.outbox.len(),
            "sent": guard.state.sent,
            "last_error": guard.last_error
        })
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.resolutions.clear();
        guard.active.clear();
        guard.state.outbox.clear();
        guard.state.history.clear();
        guard.last_error = None;
        let _ = fs::remove_file(&self.path);
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(handle) = self.flusher.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    fn flush_once(&self) {
        if !self.api.has_user_token() {
            return;
        }
        let next = {
            let guard = self.inner.lock().unwrap();
            if guard
                .retry_after
                .is_some_and(|until| until > std::time::Instant::now())
            {
                return;
            }
            guard.state.outbox.front().cloned()
        };
        let Some(entry) = next else { return };
        let storefront = self.api.storefront();
        let body = build_play_payload(&entry, &storefront);
        match self.api.request_json("POST", ACTIVITY_URL, Some(&body), true) {
            Ok(_) => {
                let mut guard = self.inner.lock().unwrap();
                if guard.state.outbox.front().map(|e| &e.id) == Some(&entry.id) {
                    guard.state.outbox.pop_front();
                    guard.state.sent += 1;
                    guard.last_error = None;
                    let _ = save_state(&self.path, &guard.state);
                }
            }
            Err(ApiError::RateLimited(secs)) => {
                let mut guard = self.inner.lock().unwrap();
                guard.retry_after = Some(std::time::Instant::now() + Duration::from_secs(secs));
                guard.last_error = Some(format!("rate limited ({secs}s)"));
            }
            Err(err) => {
                let mut guard = self.inner.lock().unwrap();
                guard.last_error = Some(err.to_string());
            }
        }
    }
}

fn close_span(play: &mut ActivePlay, end_pos: i64, now: i64) {
    if !play.playing || play.spans.len() >= MAX_SPANS {
        return;
    }
    let end = end_pos.min(play.duration_ms + 1000);
    if end > play.span_start_pos {
        let delta = end - play.span_start_pos;
        let at = play.span_start_wall.min(now);
        play.spans.push(Span {
            start: play.span_start_pos,
            end,
            at,
            until: at + delta,
        });
    }
}

fn build_play_payload(entry: &QueuedListen, storefront: &str) -> Value {
    let mut activities = Vec::with_capacity(entry.spans.len() * 2);
    for (idx, span) in entry.spans.iter().enumerate() {
        for (kind, stamp, pos) in [(1, span.at, span.start), (0, span.until, span.end)] {
            activities.push(json!({
                "id": format!("{}-{idx}-{kind}", entry.id),
                "song-id": entry.song_id,
                "storefront": storefront,
                "event-type": kind,
                "event-timestamp": stamp,
                "media-duration-in-milliseconds": entry.duration_ms,
                "end-position-in-milliseconds": pos,
                "end-reason-type": entry.reason
            }));
        }
    }
    json!({
        "client_id": "JSCLIENT",
        "event_type": "JSPLAY",
        "data": activities
    })
}

pub fn account_fingerprint(user_token: &str) -> String {
    let mut h = Sha256::new();
    h.update(user_token.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn make_event_id() -> String {
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let mut h = Sha256::new();
    h.update(now_millis().to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    h.update(SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let d = h.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7], d[8], d[9], d[10], d[11], d[12], d[13],
        d[14], d[15]
    )
}

fn load_state(path: &Path) -> PersistedState {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_state(path: &Path, state: &PersistedState) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(state)?;
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use am_api::{HttpResponse, HttpTransport};

    struct NoopTransport;
    impl HttpTransport for NoopTransport {
        fn send(
            &self,
            _: &str,
            _: &str,
            _: &[(String, String)],
            _: Option<&[u8]>,
        ) -> Result<HttpResponse, ApiError> {
            Err(ApiError::NetworkDisabled)
        }
    }

    #[test]
    fn records_play_spans_and_updates_local_history() {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(ApiClient::with_transport(dir.path(), Arc::new(NoopTransport)));
        let reports = Reports::new(dir.path(), api);
        let track = json!({"kind": "track", "ref": "track:us:42", "title": "Song", "duration_ms": 180000});
        let ticket = reports.ticket("acct1", track);
        reports
            .event(
                "acct1",
                &json!({"kind": "started", "playback_id": "p1", "resolution_id": ticket, "position_ms": 0}),
            )
            .unwrap();
        reports
            .event(
                "acct1",
                &json!({"kind": "progress", "playback_id": "p1", "sequence": 1, "state": "playing", "played_ms": 30000, "position_ms": 30000}),
            )
            .unwrap();
        reports
            .event(
                "acct1",
                &json!({"kind": "ended", "playback_id": "p1", "position_ms": 60000, "reason": "completed"}),
            )
            .unwrap();
        assert_eq!(reports.status()["queued"], 1);
        assert_eq!(reports.history(10).len(), 1);
        assert_eq!(reports.history(10)[0]["ref"], "track:us:42");
    }
}
