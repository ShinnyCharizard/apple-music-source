//! Integration tests for the loopback HTTP audio server, range seeking,
//! security headers (Host/Origin/no-store), and ALAC vs Dolby Atmos (`eac3`) metadata.

use apple_music_plugin::account::Preferences;
use apple_music_plugin::fairplay::installer::{FairPlayInstaller, LibraryFetcher};
use apple_music_plugin::fairplay::manifest::FairPlayManifest;
use apple_music_plugin::fairplay::supervisor::{FairPlaySupervisor, LaunchSpec};
use apple_music_plugin::streaming::StreamServer;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct DummyFetcher;
impl LibraryFetcher for DummyFetcher {
    fn open(&self, _url: &str) -> Result<Box<dyn Read + Send>, String> {
        Err("unused".into())
    }
}

#[cfg(unix)]
fn write_mock_stream_worker(dir: &Path) -> PathBuf {
    // Payload is 16 bytes: "0123456789ABCDEF"
    let script = dir.join("mock-stream-worker.sh");
    fs::write(
        &script,
        r#"#!/bin/sh
echo '{"event":"ready","protocol_version":1,"backend":"mock"}'
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"cmd":"hello"'*)
      echo "{\"event\":\"ack\",\"id\":$id}" ;;
    *'"cmd":"stream_open"'*)
      case "$line" in
        *'"prefer_atmos":true'*)
          echo "{\"event\":\"stream_opened\",\"id\":$id,\"stream_id\":10,\"codec\":\"eac3\",\"content_type\":\"audio/mp4\",\"sample_rate\":48000,\"channels\":6,\"duration_ms\":180000,\"content_length\":16}" ;;
        *)
          echo "{\"event\":\"stream_opened\",\"id\":$id,\"stream_id\":11,\"codec\":\"alac\",\"content_type\":\"audio/wav\",\"sample_rate\":96000,\"channels\":2,\"bit_depth\":24,\"duration_ms\":180000,\"content_length\":16}" ;;
      esac ;;
    *'"cmd":"stream_read"'*)
      off=$(printf '%s\n' "$line" | sed -n 's/.*"offset":\([0-9]*\).*/\1/p')
      len=$(printf '%s\n' "$line" | sed -n 's/.*"len":\([0-9]*\).*/\1/p')
      slice=$(printf '0123456789ABCDEF' | dd bs=1 skip="$off" count="$len" 2>/dev/null | base64 | tr -d '\n')
      echo "{\"event\":\"stream_data\",\"id\":$id,\"data_b64\":\"$slice\"}" ;;
    *'"cmd":"stream_close"'*)
      echo "{\"event\":\"ack\",\"id\":$id}" ;;
    *'"cmd":"shutdown"'*)
      echo "{\"event\":\"ack\",\"id\":$id}"
      exit 0 ;;
  esac
done
"#,
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn raw_http(port: u16, request: &str) -> String {
    let mut conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
    conn.write_all(request.as_bytes()).unwrap();
    let mut out = String::new();
    conn.read_to_string(&mut out).unwrap();
    out
}

#[test]
#[cfg(unix)]
fn loopback_serves_ranged_alac_and_atmos_and_enforces_security_headers() {
    let tmp = tempfile::tempdir().unwrap();
    let installer = Arc::new(FairPlayInstaller::with_fetcher(
        FairPlayManifest::load_embedded().unwrap(),
        tmp.path().join("data"),
        tmp.path().join("cache"),
        None,
        Arc::new(DummyFetcher),
    ));
    let sup = Arc::new(FairPlaySupervisor::with_launch_spec(
        tmp.path().join("data"),
        installer,
        LaunchSpec {
            program: write_mock_stream_worker(tmp.path()),
            args: vec![],
        },
    ));
    let server = StreamServer::start(sup.clone()).unwrap();
    let port = server.port();

    // 1. ALAC track keeps bit depth and serves audio/wav with Accept-Ranges: bytes.
    let alac = server
        .resolve(
            "12345",
            None,
            &Preferences {
                quality: "hires".into(),
                prefer_atmos: false,
            },
        )
        .unwrap();
    assert_eq!(alac["format"]["codec"], "alac");
    assert_eq!(alac["format"]["mime"], "audio/wav");
    assert_eq!(alac["format"]["bits"], 24);
    let alac_url = alac["url"].as_str().unwrap();
    let alac_path = alac_url.rsplit('/').next().unwrap();

    let resp = raw_http(
        port,
        &format!("GET /{alac_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nRange: bytes=4-7\r\n\r\n"),
    );
    assert!(resp.starts_with("HTTP/1.1 206 Partial Content\r\n"), "{resp}");
    assert!(resp.contains("Content-Type: audio/wav\r\n"));
    assert!(resp.contains("Content-Range: bytes 4-7/16\r\n"));
    assert!(resp.contains("Cache-Control: no-store\r\n"));
    assert!(resp.ends_with("\r\n\r\n4567"));

    // 2. Dolby Atmos (eac3) omits bits and serves audio/mp4.
    let atmos = server
        .resolve(
            "12345",
            None,
            &Preferences {
                quality: "hires".into(),
                prefer_atmos: true,
            },
        )
        .unwrap();
    assert_eq!(atmos["format"]["codec"], "eac3");
    assert_eq!(atmos["format"]["mime"], "audio/mp4");
    assert_eq!(atmos["format"]["channels"], 6);
    assert!(atmos["format"].get("bits").is_none());
    let atmos_path = atmos["url"].as_str().unwrap().rsplit('/').next().unwrap();
    let resp = raw_http(
        port,
        &format!("HEAD /{atmos_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
    assert!(resp.contains("Content-Type: audio/mp4\r\n"));
    assert!(resp.contains("Content-Length: 16\r\n"));

    // 3. Rejects Origin header and wrong Host with 403.
    let bad_origin = raw_http(
        port,
        &format!(
            "GET /{alac_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\n\r\n"
        ),
    );
    assert!(bad_origin.starts_with("HTTP/1.1 403 Forbidden\r\n"));

    let bad_host = raw_http(
        port,
        &format!("GET /{alac_path} HTTP/1.1\r\nHost: evil.example\r\n\r\n"),
    );
    assert!(bad_host.starts_with("HTTP/1.1 403 Forbidden\r\n"));

    // 4. Out-of-bounds range returns 416.
    let bad_range = raw_http(
        port,
        &format!("GET /{alac_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nRange: bytes=99-120\r\n\r\n"),
    );
    assert!(bad_range.starts_with("HTTP/1.1 416 Range Not Satisfiable\r\n"));

    server.close();
    sup.stop();
}
