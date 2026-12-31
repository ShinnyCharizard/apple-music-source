//! End-to-end integration tests for the FairPlay downloader, worker supervisor,
//! single-login + 2FA wizard, storefront verification, preferences, and sign-out.

use am_api::{ApiClient, ApiError, HttpResponse, HttpTransport};
use apple_music_plugin::account::AccountManager;
use apple_music_plugin::fairplay::installer::{FairPlayInstaller, LibraryFetcher};
use apple_music_plugin::fairplay::manifest::{FairPlayFile, FairPlayManifest};
use apple_music_plugin::fairplay::supervisor::{FairPlaySupervisor, LaunchSpec};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct FakeFetcher {
    files: HashMap<String, Vec<u8>>,
}

impl LibraryFetcher for FakeFetcher {
    fn open(&self, url: &str) -> Result<Box<dyn std::io::Read + Send>, String> {
        let name = url.rsplit('/').next().unwrap_or("");
        let bytes = self
            .files
            .get(name)
            .ok_or_else(|| format!("404 for {name}"))?;
        Ok(Box::new(Cursor::new(bytes.clone())))
    }
}

struct FakeApiTransport {
    jwt: String,
    storefront: String,
}

impl HttpTransport for FakeApiTransport {
    fn send(
        &self,
        _method: &str,
        url: &str,
        headers: &[(String, String)],
        _body: Option<&[u8]>,
    ) -> Result<HttpResponse, ApiError> {
        if url == "https://music.apple.com/us/browse" {
            Ok(HttpResponse {
                status: 200,
                headers: HashMap::new(),
                body: br#"<script src="/assets/index~test.js"></script>"#.to_vec(),
            })
        } else if url == "https://music.apple.com/assets/index~test.js" {
            Ok(HttpResponse {
                status: 200,
                headers: HashMap::new(),
                body: format!("var dev='{}';", self.jwt).into_bytes(),
            })
        } else if url.starts_with("https://amp-api.music.apple.com/v1/me/storefront") {
            let has_mut = headers
                .iter()
                .any(|(k, v)| k == "Media-User-Token" && v == "mut-from-fairplay");
            if !has_mut {
                return Ok(HttpResponse {
                    status: 401,
                    headers: HashMap::new(),
                    body: Vec::new(),
                });
            }
            Ok(HttpResponse {
                status: 200,
                headers: HashMap::new(),
                body: format!(r#"{{"data":[{{"id":"{}"}}]}}"#, self.storefront).into_bytes(),
            })
        } else {
            panic!("unexpected API request: {url}");
        }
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
        let payload = format!("fairplay-test-{idx}-{}", orig.name).into_bytes();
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

fn fake_jwt() -> String {
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 7200;
    // base64url({"alg":"ES256"}) = eyJhbGciOiJFUzI1NiJ9
    let payload_json = format!(r#"{{"iss":"AMPWebPlay","exp":{exp}}}"#);
    // Minimal base64url encoder for test fixture without extra dev-dependency.
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut encoded = String::new();
    let bytes = payload_json.as_bytes();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        encoded.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        encoded.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            encoded.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            encoded.push(TABLE[(triple & 0x3f) as usize] as char);
        }
    }
    format!("eyJhbGciOiJFUzI1NiJ9.{encoded}.testsig")
}

#[cfg(unix)]
fn write_mock_auth_worker(dir: &Path) -> PathBuf {
    let script = dir.join("mock-auth-worker.sh");
    fs::write(
        &script,
        r#"#!/bin/sh
active=false
echo '{"event":"ready","protocol_version":1,"backend":"mock"}'
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"cmd":"hello"'*)
      echo "{\"event\":\"ack\",\"id\":$id}" ;;
    *'"cmd":"status"'*)
      echo "{\"event\":\"status\",\"id\":$id,\"available\":true,\"active\":$active,\"restoring\":false,\"detail\":\"ok\"}" ;;
    *'"cmd":"sign_in"'*)
      echo "{\"event\":\"auth_step\",\"id\":$id,\"step\":\"needs_code\"}" ;;
    *'"cmd":"submit_code"'*)
      case "$line" in
        *'"code":"123456"'*)
          active=true
          echo "{\"event\":\"auth_step\",\"id\":$id,\"step\":\"done\"}" ;;
        *)
          echo "{\"event\":\"auth_step\",\"id\":$id,\"step\":\"code_retry\",\"expired\":false}" ;;
      esac ;;
    *'"cmd":"resend_code"'*)
      echo "{\"event\":\"auth_step\",\"id\":$id,\"step\":\"needs_code\"}" ;;
    *'"cmd":"get_account"'*)
      if [ "$active" = "true" ]; then
        echo "{\"event\":\"account\",\"id\":$id,\"media_user_token\":\"mut-from-fairplay\",\"storefront_id\":\"143468\"}"
      else
        echo "{\"event\":\"error\",\"id\":$id,\"code\":\"unauthorized\",\"message\":\"not signed in\"}"
      fi ;;
    *'"cmd":"sign_out"'*)
      active=false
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

fn wait_for_step(account: &AccountManager, pred: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..100 {
        let doc = account.settings_document("en", None);
        if pred(&doc) {
            return doc;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    account.settings_document("en", None)
}

#[test]
#[cfg(unix)]
fn full_three_step_download_2fa_preferences_and_logout_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let cache_dir = tmp.path().join("cache");
    let rt = make_runtime(tmp.path());
    let (manifest, files) = synthetic_manifest();
    let installer = Arc::new(FairPlayInstaller::with_fetcher(
        manifest,
        data_dir.clone(),
        cache_dir.clone(),
        Some(rt),
        Arc::new(FakeFetcher { files }),
    ));
    let worker_script = write_mock_auth_worker(tmp.path());
    let supervisor = Arc::new(FairPlaySupervisor::with_launch_spec(
        data_dir.clone(),
        installer.clone(),
        LaunchSpec {
            program: worker_script,
            args: vec![],
        },
    ));
    let api = Arc::new(ApiClient::with_transport(
        &cache_dir,
        Arc::new(FakeApiTransport {
            jwt: fake_jwt(),
            storefront: "mx".into(),
        }),
    ));
    let account = Arc::new(AccountManager::new(
        data_dir.clone(),
        installer.clone(),
        supervisor,
        api,
    ));

    // Step 1: components not installed yet; repeated renders keep stable revision.
    let doc1 = account.settings_document("en", None);
    assert_eq!(doc1["wizard"]["step"], 1);
    assert_eq!(doc1["wizard"]["total"], 4);
    assert_eq!(doc1["wizard"]["id"], "components");
    assert_eq!(account.auth_status()["phase"], "setup");
    let doc1_again = account.settings_document("en", None);
    assert_eq!(doc1_again["revision"], doc1["revision"]);

    // Verify manual fallback subview (Linux + Windows copyable commands + folder picker).
    let rev = doc1["revision"].as_u64().unwrap();
    let doc_manual = account
        .submit(&json!({"revision": rev, "action": "manual_setup"}), "en")
        .unwrap();
    assert_eq!(doc_manual["wizard"]["id"], "manual");
    assert_eq!(doc_manual["form"]["fields"][0]["control"]["type"], "copy");
    assert!(doc_manual["values"]["manual_command"]
        .as_str()
        .unwrap()
        .contains("curl -fSL"));
    assert_eq!(doc_manual["form"]["fields"][1]["control"]["type"], "path");
    assert_eq!(doc_manual["form"]["fields"][1]["control"]["directory"], true);

    let rev = doc_manual["revision"].as_u64().unwrap();
    let doc_manual_win = account
        .submit(&json!({"revision": rev, "action": "toggle_manual_os"}), "en")
        .unwrap();
    assert!(doc_manual_win["values"]["manual_command"]
        .as_str()
        .unwrap()
        .contains("Invoke-WebRequest"));

    let rev = doc_manual_win["revision"].as_u64().unwrap();
    let doc1 = account
        .submit(&json!({"revision": rev, "action": "back_to_auto"}), "en")
        .unwrap();
    assert_eq!(doc1["wizard"]["id"], "components");

    // Trigger verified download.
    let rev = doc1["revision"].as_u64().unwrap();
    account
        .submit(&json!({"revision": rev, "action": "install_components"}), "en")
        .unwrap();
    let doc2 = wait_for_step(&account, |d| d["wizard"]["step"] == 2);
    assert_eq!(doc2["wizard"]["step"], 2);
    assert!(installer.is_ready());

    // Simulate an active local sign-in pause file -> toggle appears and clears it on sign_in.
    fs::create_dir_all(data_dir.join("session")).unwrap();
    let future = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 180;
    fs::write(
        data_dir.join("session/signin-pause"),
        format!(r#"{{"failures":2,"last":1,"until":{future}}}"#),
    )
    .unwrap();
    let doc2_paused = account.settings_document("es", None);
    assert!(doc2_paused["form"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["key"] == "reset_pause" && f["control"]["type"] == "toggle"));

    // Step 2: submit Apple Account credentials with reset_pause=true -> shows indeterminate waiting bar, then 2FA code.
    let rev = doc2_paused["revision"].as_u64().unwrap();
    let doc_waiting = account
        .submit(
            &json!({
                "revision": rev,
                "action": "sign_in",
                "values": {"email": "listener@example.com", "password": "secret-password", "reset_pause": true}
            }),
            "en",
        )
        .unwrap();
    assert!(!data_dir.join("session/signin-pause").exists());
    // While waiting between sign-in and 2FA code, progress is empty so The host renders its sweeping bar.
    if doc_waiting["wizard"]["waiting"] == true {
        assert_eq!(doc_waiting["progress"], json!({}));
    }
    let doc_code = wait_for_step(&account, |d| d["wizard"]["id"] == "code");
    assert_eq!(account.auth_status()["challenge"], true);

    // Wrong 2FA code stays on code step (CodeRetry).
    let rev = doc_code["revision"].as_u64().unwrap();
    account
        .submit(
            &json!({"revision": rev, "action": "submit_code", "values": {"code": "000 000"}}),
            "en",
        )
        .unwrap();
    let doc_retry = wait_for_step(&account, |d| {
        d["content"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v["text"].as_str())
            .is_some_and(|s| s.contains("did not work"))
    });

    // Correct 2FA code -> Done + verified storefront ("mx") -> Step 3 (Quality).
    let rev = doc_retry["revision"].as_u64().unwrap();
    account
        .submit(
            &json!({"revision": rev, "action": "submit_code", "values": {"code": "123-456"}}),
            "en",
        )
        .unwrap();
    let doc3 = wait_for_step(&account, |d| d["wizard"]["step"] == 3);
    assert_eq!(doc3["wizard"]["id"], "quality");
    assert_eq!(doc3["status"]["phase"], "ready");
    assert_eq!(doc3["form"]["fields"][0]["key"], "quality");
    assert_eq!(doc3["form"]["fields"][0]["control"]["type"], "select");
    assert_eq!(doc3["form"]["fields"][1]["key"], "prefer_atmos");
    assert_eq!(doc3["form"]["fields"][1]["control"]["type"], "toggle");
    assert_eq!(account.auth_status()["signed_in"], true);
    assert_eq!(account.auth_status()["storefront"], "mx");

    // Save independent stereo quality (lossless) + Dolby Atmos (true) -> advances to Step 4 (Ready).
    let rev = doc3["revision"].as_u64().unwrap();
    let doc4 = account
        .submit(
            &json!({
                "revision": rev,
                "action": "save_preferences",
                "values": {"quality": "lossless", "prefer_atmos": true}
            }),
            "en",
        )
        .unwrap();
    assert_eq!(account.preferences().quality, "lossless");
    assert!(account.preferences().prefer_atmos);
    assert_eq!(doc4["wizard"]["step"], 4);
    assert_eq!(doc4["wizard"]["id"], "done");
    assert_eq!(doc4["values"]["quality"], "lossless");
    assert_eq!(doc4["values"]["prefer_atmos"], true);
    assert_eq!(doc4["form"]["actions"][0]["key"], "save_preferences");

    // Sign out returns to Step 2 while keeping verified FairPlay components.
    let rev = doc4["revision"].as_u64().unwrap();
    let doc_out = account
        .submit(&json!({"revision": rev, "action": "sign_out"}), "en")
        .unwrap();
    assert_eq!(doc_out["wizard"]["step"], 2);
    assert_eq!(account.auth_status()["signed_in"], false);
    assert!(installer.is_ready());

    account.close();
}
