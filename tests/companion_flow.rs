//! End-to-end integration tests for the desktop companion (`--managed`),
//! `HostRelay` (`desktop.request` / `host.reply`), auth + session marker persistence,
//! and direct loopback audio range streaming from the companion port.

use apple_music_plugin::account::Preferences;
use apple_music_plugin::companion::{CompanionClient, CompanionConfig, CompanionServer};
use apple_music_plugin::fairplay::installer::{FairPlayInstaller, LibraryFetcher};
use apple_music_plugin::fairplay::manifest::{FairPlayFile, FairPlayManifest};
use apple_music_plugin::fairplay::supervisor::{FairPlaySupervisor, LaunchSpec};
use apple_music_plugin::host_relay::HostRelay;
use am_fairplay::DrmAuthStep;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

struct FakeFetcher {
    files: HashMap<String, Vec<u8>>,
}

impl LibraryFetcher for FakeFetcher {
    fn open(&self, url: &str) -> Result<Box<dyn Read + Send>, String> {
        let name = url.rsplit('/').next().unwrap_or("");
        let bytes = self
            .files
            .get(name)
            .ok_or_else(|| format!("404 for {name}"))?;
        Ok(Box::new(Cursor::new(bytes.clone())))
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn synthetic_manifest() -> (FairPlayManifest, HashMap<String, Vec<u8>>) {
    let base = FairPlayManifest::load_embedded().unwrap();
    let mut map = HashMap::new();
    let mut files = Vec::new();
    for (idx, orig) in base.files.iter().enumerate() {
        let payload = format!("companion-test-{idx}-{}", orig.name).into_bytes();
        files.push(FairPlayFile {
            name: orig.name.clone(),
            size: payload.len() as u64,
            sha256: sha256_hex(&payload),
        });
        map.insert(orig.name.clone(), payload);
    }
    (
        FairPlayManifest {
            version: 1,
            sources: base.sources,
            stubs: base.stubs,
            files,
        },
        map,
    )
}

fn make_runtime(dir: &Path) -> PathBuf {
    let rt = dir.join("runtime");
    fs::create_dir_all(rt.join("hybris-linker")).unwrap();
    fs::create_dir_all(rt.join("stubs/out")).unwrap();
    fs::write(rt.join("libhybris-core.so"), b"hybris").unwrap();
    fs::write(rt.join("hybris-linker/q.so"), b"linker").unwrap();
    for stub in ["libandroid.so", "libOpenSLES.so", "libdl.so"] {
        fs::write(rt.join("stubs/out").join(stub), b"stub").unwrap();
    }
    rt
}

fn write_fake_worker_script(dir: &Path) -> PathBuf {
    let script = dir.join("fake-companion-worker.py");
    let body = r#"#!/usr/bin/env python3
import base64, json, sys

AUDIO = b"0123456789ABCDEF"
active = False
print(json.dumps({"event": "ready", "protocol_version": 1, "backend": "mock"}), flush=True)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    rid = msg["id"]
    cmd = msg["cmd"]
    if cmd == "hello":
        print(json.dumps({"id": rid, "event": "ack"}), flush=True)
    elif cmd == "status":
        print(json.dumps({"id": rid, "event": "status", "available": True, "active": active, "restoring": False, "detail": "ok"}), flush=True)
    elif cmd == "sign_in":
        print(json.dumps({"id": rid, "event": "auth_step", "step": "needs_code"}), flush=True)
    elif cmd == "submit_code":
        active = True
        print(json.dumps({"id": rid, "event": "auth_step", "step": "done"}), flush=True)
    elif cmd == "get_account":
        print(json.dumps({"id": rid, "event": "account", "media_user_token": "mut-companion-test", "storefront_id": "143441"}), flush=True)
    elif cmd == "stream_open":
        print(json.dumps({
            "id": rid,
            "event": "stream_opened",
            "stream_id": 7,
            "codec": "alac",
            "content_type": "audio/wav",
            "sample_rate": 96000,
            "channels": 2,
            "bit_depth": 24,
            "duration_ms": 120000,
            "content_length": len(AUDIO)
        }), flush=True)
    elif cmd == "stream_read":
        off = int(msg["offset"])
        ln = int(msg["len"])
        chunk = AUDIO[off:off+ln]
        print(json.dumps({"id": rid, "event": "stream_data", "data_b64": base64.b64encode(chunk).decode()}), flush=True)
    elif cmd == "stream_close":
        print(json.dumps({"id": rid, "event": "ack"}), flush=True)
    elif cmd == "sign_out":
        active = False
        print(json.dumps({"id": rid, "event": "ack"}), flush=True)
    elif cmd == "shutdown":
        print(json.dumps({"id": rid, "event": "ack"}), flush=True)
        break
"#;
    fs::write(&script, body).unwrap();
    let mut perms = fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).unwrap();
    script
}

#[test]
fn companion_handles_relayed_auth_jobs_auth_checks_and_direct_range_audio() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let cache = tmp.path().join("cache");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&cache).unwrap();

    let rt = make_runtime(tmp.path());
    let (manifest, files) = synthetic_manifest();
    let installer = Arc::new(FairPlayInstaller::with_fetcher(
        manifest,
        data.clone(),
        cache.clone(),
        Some(rt),
        Arc::new(FakeFetcher { files }),
    ));
    installer
        .install_into_local_dir(&installer.lib64_dir())
        .unwrap();

    let worker_script = write_fake_worker_script(tmp.path());
    let supervisor = Arc::new(FairPlaySupervisor::with_launch_spec(
        data.clone(),
        installer.clone(),
        LaunchSpec {
            program: worker_script,
            args: Vec::new(),
        },
    ));

    let server = CompanionServer::start(data.clone(), installer, supervisor, 0).unwrap();
    let port = server.port();
    let key = server.key().to_owned();

    // 1. Unauthorized POST and Origin header must be rejected.
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .unwrap();
    let unauth = http
        .post(format!("http://127.0.0.1:{port}/state"))
        .json(&json!({}))
        .send()
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    let with_origin = http
        .post(format!("http://127.0.0.1:{port}/state"))
        .header("Authorization", format!("Bearer {key}"))
        .header("Origin", "https://evil.example")
        .json(&json!({}))
        .send()
        .unwrap();
    assert_eq!(with_origin.status().as_u16(), 403);

    // 2. Simulate the host's Windows `desktop.request` / `host.reply` relay loop.
    let relay = HostRelay::new();
    let (tx, rx) = mpsc::channel::<Value>();
    relay.attach(Arc::new(move |msg| tx.send(msg).map_err(|e| e.to_string())));

    let relay_bg = relay.clone();
    let key_bg = key.clone();
    let bridge = thread::spawn(move || {
        let bridge_http = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        while let Ok(msg) = rx.recv() {
            assert_eq!(msg["method"], "host.request");
            assert_eq!(msg["params"]["method"], "desktop.request");
            let id = msg["params"]["id"].as_str().unwrap().to_owned();
            let path = msg["params"]["params"]["path"].as_str().unwrap().to_owned();
            // Enforce host's exact path rule: single lowercase [a-z_] word, <= 32 bytes.
            assert!(
                !path.is_empty()
                    && path.len() <= 32
                    && path.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "invalid relay path: {path}"
            );
            let body = msg["params"]["params"]["body"].clone();
            let resp = bridge_http
                .post(format!("http://127.0.0.1:{port}/{path}"))
                .header("Authorization", format!("Bearer {key_bg}"))
                .json(&body)
                .send()
                .unwrap();
            let status = resp.status().as_u16();
            let resp_body: Value = resp.json().unwrap();
            relay_bg.reply(&json!({
                "id": id,
                "result": {"status": status, "body": resp_body}
            }));
        }
    });

    let client = CompanionClient::from_config(
        CompanionConfig::Endpoint {
            port,
            key: key.clone(),
            relay: true,
        },
        relay.clone(),
    );

    let st = client.state();
    assert!(st.ready);
    assert!(!st.has_saved_session);
    assert_eq!(st.pause_remaining_secs, None);

    // Verify signin-pause is reported via companion state and cleared by clear_sign_in_pause.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    fs::create_dir_all(data.join("session")).unwrap();
    fs::write(
        data.join("session/signin-pause"),
        json!({"failures": 1, "last": now_secs, "until": now_secs + 180}).to_string(),
    )
    .unwrap();
    assert!(client.state().pause_remaining_secs.is_some());
    client.clear_sign_in_pause();
    assert_eq!(client.state().pause_remaining_secs, None);

    assert_eq!(
        client.sign_in("alice@example.com", "secret").unwrap(),
        DrmAuthStep::NeedsCode
    );
    assert_eq!(client.submit_code("123456").unwrap(), DrmAuthStep::Done);
    assert!(data.join("session/session-ready").is_file());
    assert!(client.state().has_saved_session);

    let acct = client.get_account().unwrap();
    assert_eq!(acct.media_user_token, "mut-companion-test");

    // 3. Resolve a stream through the relay and read bytes directly from companion's loopback port.
    let resolved = client
        .resolve_stream("12345", None, &Preferences::default())
        .unwrap();
    let audio_url = resolved["url"].as_str().unwrap();
    assert!(audio_url.starts_with(&format!("http://127.0.0.1:{port}/stream/")));
    assert_eq!(resolved["format"]["codec"], "alac");
    assert_eq!(resolved["format"]["bits"], 24);

    let partial = http
        .get(audio_url)
        .header("Range", "bytes=4-9")
        .send()
        .unwrap();
    assert_eq!(partial.status().as_u16(), 206);
    assert_eq!(
        partial.headers().get("content-range").unwrap(),
        "bytes 4-9/16"
    );
    assert_eq!(partial.bytes().unwrap().as_ref(), b"456789");

    client.sign_out(false).unwrap();
    assert!(!data.join("session/session-ready").is_file());

    relay.detach();
    let _ = bridge.join();
    server.close();
}

#[test]
fn managed_binary_prints_valid_handshake_and_exits_on_stdin_eof() {
    let bin = env!("CARGO_BIN_EXE_plugin");
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("desktop-data");
    let cache = tmp.path().join("desktop-cache");

    let mut child = Command::new(bin)
        .args([
            "--managed",
            "--data",
            data.to_str().unwrap(),
            "--cache",
            cache.to_str().unwrap(),
            "--port",
            "0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("plugin --managed starts");

    let stdout = child.stdout.take().unwrap();
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let handshake: Value = serde_json::from_str(&line).expect("handshake is JSON");
    assert_eq!(handshake["protocol"], 1);
    let port = handshake["port"].as_u64().unwrap() as u16;
    assert!(port > 1024);
    let key = handshake["key"].as_str().unwrap();
    assert!((32..=128).contains(&key.len()));
    assert!(key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));

    let client = CompanionClient::direct(port, key.to_owned());
    let _ = client.state();

    // Closing stdin must terminate the companion cleanly.
    drop(child.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < deadline, "companion did not exit on stdin EOF");
        thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success(), "companion exited with {status}");
}
