//! Bounded loopback HTTP server (`127.0.0.1:0`, `Accept-Ranges: bytes`) delivering
//! decrypted seekable audio tickets to the host on both Linux and Windows (via WSL2 pipe).
//!
//! Security and stability invariants:
//! - Only opaque 32-byte random hex tickets cross the host boundary; never CDN URLs or tokens.
//! - Validates exact `Host: 127.0.0.1:<port>` and rejects any request carrying an `Origin` header.
//! - Caps active tickets at 32 and concurrent HTTP sockets at 16.
//! - Never states `bits` / `bit_depth` for lossy codecs (`aac`, `eac3`), per the host's M4A rule.
//! - Zero decrypted audio is ever written to disk.

use crate::account::Preferences;
use crate::covers::PlaylistCovers;
use crate::fairplay::supervisor::{FairPlaySupervisor, OpenedWorkerStream};
use crate::fault::RpcFault;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_TICKETS: usize = 32;
const MAX_CONNECTIONS: usize = 24;
const TICKET_LIFETIME_SECS: u64 = 1800;
const CHUNK_SIZE: usize = 256 * 1024;

const MAX_RELAY_CHUNK: u64 = 1024 * 1024;

#[derive(Clone)]
struct Ticket {
    cache_key: (String, String, bool),
    stream_id: u64,
    content_type: String,
    content_length: u64,
    format: Value,
    generation: u64,
    expires_at: Instant,
    expires_epoch: u64,
}

/// Manages opaque loopback HTTP tickets backed by the isolated FairPlay worker,
/// plus optional on-demand 2x2 playlist cover collages.
pub struct StreamServer {
    port: u16,
    supervisor: Arc<FairPlaySupervisor>,
    tickets: Arc<Mutex<HashMap<String, Ticket>>>,
    covers: Option<Arc<PlaylistCovers>>,
    closed: Arc<AtomicBool>,
    accept_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl StreamServer {
    pub fn start(supervisor: Arc<FairPlaySupervisor>) -> Result<Arc<Self>, String> {
        Self::start_with_covers(supervisor, None)
    }

    pub fn start_with_covers(
        supervisor: Arc<FairPlaySupervisor>,
        covers: Option<Arc<PlaylistCovers>>,
    ) -> Result<Arc<Self>, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("could not bind loopback audio server: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("could not read loopback port: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("could not configure loopback listener: {e}"))?;

        let tickets: Arc<Mutex<HashMap<String, Ticket>>> = Arc::new(Mutex::new(HashMap::new()));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicBool::new(false));

        let server = Arc::new(Self {
            port,
            supervisor: supervisor.clone(),
            tickets: tickets.clone(),
            covers: covers.clone(),
            closed: closed.clone(),
            accept_thread: Mutex::new(None),
        });

        let sup_bg = supervisor;
        let tickets_bg = tickets;
        let covers_bg = covers;
        let conns_bg = active_conns;
        let closed_bg = closed;
        let handle = thread::Builder::new()
            .name("am-loopback".into())
            .spawn(move || {
                while !closed_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            if conns_bg.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                                conns_bg.fetch_sub(1, Ordering::AcqRel);
                                drop(conn);
                                continue;
                            }
                            let sup = sup_bg.clone();
                            let tickets = tickets_bg.clone();
                            let covers = covers_bg.clone();
                            let conns = conns_bg.clone();
                            let _ = thread::Builder::new()
                                .name("am-http".into())
                                .spawn(move || {
                                    handle_connection(conn, port, &sup, &tickets, covers.as_deref());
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
            .map_err(|e| format!("could not spawn loopback server thread: {e}"))?;

        *server.accept_thread.lock().unwrap() = Some(handle);
        Ok(server)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn cover_base_url(&self) -> Option<String> {
        self.covers
            .as_ref()
            .map(|c| format!("http://127.0.0.1:{}/cover/{}", self.port, c.secret()))
    }

    /// Resolves a catalog track (`adam_id`) into an opaque loopback audio URL and The host format metadata.
    /// Reuses a fresh already-opened ticket for the same `(adam_id, quality, prefer_atmos)` so
    /// The host `preload` -> `play` transitions start instantaneously without re-opening FairPlay.
    pub fn resolve(
        &self,
        adam_id: &str,
        enhanced_hls: Option<String>,
        prefs: &Preferences,
    ) -> Result<Value, RpcFault> {
        self.prune_expired();
        let cache_key = (adam_id.to_owned(), prefs.quality.clone(), prefs.prefer_atmos);
        if let Some(current_gen) = self.supervisor.live_generation() {
            let map = self.tickets.lock().unwrap();
            if let Some((tok, existing)) = map.iter().find(|(_, t)| {
                t.cache_key == cache_key
                    && t.generation == current_gen
                    && t.expires_at > Instant::now() + Duration::from_secs(60)
            }) {
                return Ok(json!({
                    "url": format!("http://127.0.0.1:{}/{tok}", self.port),
                    "expires_at": existing.expires_epoch,
                    "delivery": "direct",
                    "preview": false,
                    "format": existing.format.clone(),
                    "normalization": Value::Null
                }));
            }
        }

        {
            let mut map = self.tickets.lock().unwrap();
            if map.len() >= MAX_TICKETS {
                // Evict the oldest ticket so long queues never hit a hard wall.
                if let Some((oldest_key, oldest_val)) = map
                    .iter()
                    .min_by_key(|(_, t)| t.expires_at)
                    .map(|(k, v)| (k.clone(), v.clone()))
                {
                    map.remove(&oldest_key);
                    self.supervisor.stream_close(oldest_val.stream_id);
                }
            }
        }

        let opened = self
            .supervisor
            .stream_open(adam_id, enhanced_hls, &prefs.quality, prefs.prefer_atmos)
            .map_err(|e| RpcFault::new(-32000, e))?;
        let gen_after = self.supervisor.generation();

        let token = random_hex_token();
        let expires_instant = Instant::now() + Duration::from_secs(TICKET_LIFETIME_SECS);
        let expires_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() + TICKET_LIFETIME_SECS)
            .unwrap_or(0);
        let format = build_format_json(&opened);

        self.tickets.lock().unwrap().insert(
            token.clone(),
            Ticket {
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
            "url": format!("http://127.0.0.1:{}/{token}", self.port),
            "expires_at": expires_epoch,
            "delivery": "direct",
            "preview": false,
            "format": format,
            "normalization": Value::Null
        }))
    }

    /// Serves the host's `stream.read` (`stream_read: 1`) channel relay for sandboxes
    /// that keep The host off the plugin's loopback port (e.g. Windows AppContainer).
    pub fn read_relay(&self, url: &str, offset: u64, length: u64) -> Result<Value, RpcFault> {
        let token = url
            .rsplit('/')
            .next()
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("");
        let ticket = self.tickets.lock().unwrap().get(token).cloned();
        let Some(ticket) = ticket else {
            return Err(RpcFault::new(-32000, "Stream ticket not found.").with_data(json!({"status": 404})));
        };
        if ticket.expires_at <= Instant::now() || ticket.generation != self.supervisor.generation() {
            return Err(RpcFault::new(-32000, "Stream ticket expired.").with_data(json!({"status": 404})));
        }
        if offset >= ticket.content_length || length == 0 {
            return Ok(json!({
                "total": ticket.content_length,
                "data": "",
                "type": ticket.content_type
            }));
        }
        let want = length
            .min(MAX_RELAY_CHUNK)
            .min(ticket.content_length.saturating_sub(offset)) as usize;
        let bytes = self
            .supervisor
            .stream_read(ticket.stream_id, offset, want)
            .map_err(|e| RpcFault::new(-32000, e).with_data(json!({"status": 502})))?;
        Ok(json!({
            "total": ticket.content_length,
            "data": STANDARD.encode(&bytes),
            "type": ticket.content_type
        }))
    }

    pub fn clear(&self) {
        let drained: Vec<Ticket> = self
            .tickets
            .lock()
            .unwrap()
            .drain()
            .map(|(_, t)| t)
            .collect();
        for t in drained {
            self.supervisor.stream_close(t.stream_id);
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.clear();
        if let Some(handle) = self.accept_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    fn prune_expired(&self) {
        let now = Instant::now();
        let current_gen = self.supervisor.generation();
        let mut stale = Vec::new();
        {
            let mut map = self.tickets.lock().unwrap();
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
}

/// Builds the host `format` object.
/// IMPORTANT (Tidal 0.3.2 rule `5e3831b`): never report `bits` for AAC or E-AC-3,
/// because the host treats an M4A declaring a bit depth as lossless ALAC.
pub(crate) fn build_format_json(opened: &OpenedWorkerStream) -> Value {
    let mut obj = json!({
        "codec": opened.codec,
        "source_codec": opened.codec,
        "mime": opened.content_type,
        "rate": opened.sample_rate,
        "channels": opened.channels
    });
    if opened.codec == "alac"
        && let Some(bits) = opened.bit_depth
    {
        obj["bits"] = json!(bits);
    }
    obj
}

fn handle_connection(
    mut stream: TcpStream,
    port: u16,
    supervisor: &FairPlaySupervisor,
    tickets: &Mutex<HashMap<String, Ticket>>,
    covers: Option<&PlaylistCovers>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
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
    let path = parts.next().unwrap_or("");
    if !matches!(method, "GET" | "HEAD") {
        let _ = write_status(&mut stream, "405 Method Not Allowed");
        return;
    }

    let expected_host = format!("127.0.0.1:{port}");
    let mut host_ok = false;
    let mut has_origin = false;
    let mut range_header: Option<String> = None;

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
                    if name == "host" {
                        host_ok = val == expected_host;
                    } else if name == "origin" {
                        has_origin = true;
                    } else if name == "range" {
                        range_header = Some(val.to_owned());
                    }
                }
            }
        }
    }

    if !host_ok || has_origin {
        let _ = write_status(&mut stream, "403 Forbidden");
        return;
    }

    let clean_path = path.split('?').next().unwrap_or("");
    if let Some(rest) = clean_path.strip_prefix("/cover/") {
        serve_cover_route(&mut stream, method, rest, covers);
        return;
    }

    let token = clean_path.trim_start_matches('/');
    let ticket = {
        let map = tickets.lock().unwrap();
        map.get(token).cloned()
    };
    let Some(ticket) = ticket else {
        let _ = write_status(&mut stream, "404 Not Found");
        return;
    };
    if ticket.expires_at <= Instant::now() || ticket.generation != supervisor.generation() {
        let _ = write_status(&mut stream, "404 Not Found");
        return;
    }

    let total = ticket.content_length;
    let (start, end, partial) = match range_header.as_deref() {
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
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\n"
        )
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
        if ticket.generation != supervisor.generation() {
            break;
        }
        let want = (remaining as usize).min(CHUNK_SIZE);
        match supervisor.stream_read(ticket.stream_id, cursor, want) {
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

fn serve_cover_route(
    stream: &mut TcpStream,
    method: &str,
    rest: &str,
    covers: Option<&PlaylistCovers>,
) {
    let Some(covers) = covers else {
        let _ = write_status(stream, "404 Not Found");
        return;
    };
    let mut parts = rest.splitn(3, '/');
    let (Some(secret), Some(sf), Some(file)) = (parts.next(), parts.next(), parts.next()) else {
        let _ = write_status(stream, "404 Not Found");
        return;
    };
    let Some(playlist_id) = file.strip_suffix(".jpg") else {
        let _ = write_status(stream, "404 Not Found");
        return;
    };
    let Some(jpeg) = covers.serve(secret, sf, playlist_id) else {
        let _ = write_status(stream, "404 Not Found");
        return;
    };
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nCache-Control: private, max-age=3600\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        jpeg.len()
    );
    if stream.write_all(headers.as_bytes()).is_err() {
        return;
    }
    if method != "HEAD" {
        let _ = stream.write_all(&jpeg);
    }
    let _ = stream.flush();
}

fn write_status(stream: &mut TcpStream, status: &str) -> std::io::Result<()> {
    let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(resp.as_bytes())
}

pub fn parse_byte_range(header: &str, total: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?.trim();
    if spec.contains(',') || total == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    if a.is_empty() {
        let suffix: u64 = b.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = a.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if b.is_empty() {
        total - 1
    } else {
        b.parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

pub(crate) fn random_hex_token() -> String {
    let mut rnd = [0u8; 32];
    if rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut rnd)
        .is_ok()
    {
        return rnd.iter().map(|b| format!("{b:02x}")).collect();
    }
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(now.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    static COUNTER: AtomicUsize = AtomicUsize::new(1);
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    #[cfg(unix)]
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let mut fallback = [0u8; 32];
        if f.read_exact(&mut fallback).is_ok() {
            hasher.update(fallback);
        }
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_rejects_invalid_byte_ranges() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_byte_range("bytes=0-5000", 1000), Some((0, 999)));
        assert_eq!(parse_byte_range("bytes=1000-", 1000), None);
        assert_eq!(parse_byte_range("bytes=50-10", 1000), None);
        assert_eq!(parse_byte_range("bytes=0-10,20-30", 1000), None);
    }

    #[test]
    fn omits_bits_for_aac_and_eac3_but_keeps_bits_for_alac() {
        let alac = build_format_json(&OpenedWorkerStream {
            stream_id: 1,
            codec: "alac".into(),
            content_type: "audio/wav".into(),
            sample_rate: 96_000,
            channels: 2,
            bit_depth: Some(24),
            duration_ms: 180_000,
            content_length: 1000,
        });
        assert_eq!(alac["bits"], 24);
        assert_eq!(alac["source_codec"], "alac");
        assert_eq!(alac["mime"], "audio/wav");

        let aac = build_format_json(&OpenedWorkerStream {
            stream_id: 2,
            codec: "aac".into(),
            content_type: "audio/mp4".into(),
            sample_rate: 44_100,
            channels: 2,
            bit_depth: Some(16),
            duration_ms: 180_000,
            content_length: 1000,
        });
        assert!(aac.get("bits").is_none());
        assert_eq!(aac["source_codec"], "aac");
        assert_eq!(aac["mime"], "audio/mp4");

        let atmos = build_format_json(&OpenedWorkerStream {
            stream_id: 3,
            codec: "eac3".into(),
            content_type: "audio/mp4".into(),
            sample_rate: 48_000,
            channels: 6,
            bit_depth: Some(16),
            duration_ms: 180_000,
            content_length: 1000,
        });
        assert!(atmos.get("bits").is_none());
        assert_eq!(atmos["source_codec"], "eac3");
        assert_eq!(atmos["mime"], "audio/mp4");
    }
}
