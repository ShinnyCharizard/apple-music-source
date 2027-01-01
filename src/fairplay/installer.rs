//! Explicit, SHA-256 and exact-size verified downloader for Apple's Android FairPlay libraries.
//!
//! Apple's 22 Android `.so` files are never distributed in this repository or its
//! packages. They are downloaded only after explicit user action into private plugin
//! cache storage (`cache_dir`).

use crate::fairplay::manifest::{FairPlayFile, FairPlayManifest, MAX_LIBRARY_BYTES};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const CONCURRENCY: usize = 4;

/// Platform environment status for FairPlay execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformSupport {
    LinuxNative,
    WindowsNative,
    Unsupported { reason: String },
}

/// Snapshot of an ongoing or finished FairPlay download.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstallProgress {
    pub running: bool,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub current_file: String,
    pub detail: String,
    pub error: Option<String>,
}

/// Pluggable HTTPS stream fetcher so tests can verify SHA-256, size, redirect, and cancel behavior.
pub trait LibraryFetcher: Send + Sync {
    fn open(&self, url: &str) -> Result<Box<dyn Read + Send>, String>;
}

/// Production fetcher using `reqwest` with TLS only and redirects strictly disabled.
pub struct ReqwestFetcher {
    client: reqwest::blocking::Client,
}

impl ReqwestFetcher {
    pub fn new() -> Result<Self, String> {
        let client = am_api::build_http_client(|| {
            reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::none())
                .https_only(true)
                .user_agent("AppleMusicSource/2.0")
        })
        .map_err(|e| format!("could not build download client: {e}"))?;
        Ok(Self { client })
    }
}

impl LibraryFetcher for ReqwestFetcher {
    fn open(&self, url: &str) -> Result<Box<dyn Read + Send>, String> {
        let resp = self
            .client
            .get(url)
            .send()
            .map_err(|e| format!("download request failed: {e}"))?;
        if resp.status().as_u16() != 200 {
            return Err(format!("unexpected HTTP status {}", resp.status().as_u16()));
        }
        if resp.url().as_str() != url {
            return Err("FairPlay source redirected unexpectedly".into());
        }
        Ok(Box::new(resp))
    }
}

/// The loader library packaged in `runtime/`: libhybris, or its Windows port libhybris-win.
pub const HYBRIS_CORE: &str = if cfg!(target_os = "windows") {
    "libhybris-core.dll"
} else {
    "libhybris-core.so"
};

/// Locates the packaged `runtime/` directory next to the running binary (or in a dev checkout).
pub fn resolve_runtime_dir() -> Option<PathBuf> {
    if let Ok(override_dir) = std::env::var("APPLE_MUSIC_RUNTIME_DIR") {
        let p = PathBuf::from(override_dir);
        if p.join(HYBRIS_CORE).is_file() {
            return Some(p);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("runtime"));
        candidates.push(dir.to_path_buf());
        if let Some(parent) = dir.parent() {
            candidates.push(parent.join("runtime"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("runtime"));
    }
    candidates
        .into_iter()
        .find(|d| d.join(HYBRIS_CORE).is_file() && d.join("hybris-linker/q.so").is_file())
}

/// Detects whether this host supports running the FairPlay worker.
pub fn detect_platform_support() -> PlatformSupport {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        PlatformSupport::LinuxNative
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        match am_fairplay::windows_supported() {
            Ok(()) => PlatformSupport::WindowsNative,
            Err(reason) => PlatformSupport::Unsupported { reason },
        }
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        PlatformSupport::Unsupported {
            reason: "Apple Music FairPlay requires Linux x86_64 or Windows x86_64."
                .into(),
        }
    }
}

/// Manages verification, on-demand installation, progress, and cancellation of FairPlay libs.
pub struct FairPlayInstaller {
    manifest: FairPlayManifest,
    cache_dir: PathBuf,
    data_dir: PathBuf,
    runtime_dir: Option<PathBuf>,
    fetcher: Arc<dyn LibraryFetcher>,
    progress: Arc<Mutex<InstallProgress>>,
    cancel: Arc<AtomicBool>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}

impl FairPlayInstaller {
    pub fn new(
        data_dir: PathBuf,
        cache_dir: PathBuf,
        runtime_dir: Option<PathBuf>,
    ) -> Result<Self, String> {
        let manifest = FairPlayManifest::load_embedded()?;
        let fetcher: Arc<dyn LibraryFetcher> = Arc::new(ReqwestFetcher::new()?);
        Ok(Self::with_fetcher(
            manifest,
            data_dir,
            cache_dir,
            runtime_dir,
            fetcher,
        ))
    }

    pub fn with_fetcher(
        manifest: FairPlayManifest,
        data_dir: PathBuf,
        cache_dir: PathBuf,
        runtime_dir: Option<PathBuf>,
        fetcher: Arc<dyn LibraryFetcher>,
    ) -> Self {
        let total = manifest.total_bytes();
        Self {
            manifest,
            cache_dir,
            data_dir,
            runtime_dir,
            fetcher,
            progress: Arc::new(Mutex::new(InstallProgress {
                total_bytes: total,
                ..InstallProgress::default()
            })),
            cancel: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
        }
    }

    pub fn manifest(&self) -> &FairPlayManifest {
        &self.manifest
    }

    pub fn runtime_dir(&self) -> Option<&Path> {
        self.runtime_dir.as_deref()
    }

    pub fn fairplay_root(&self) -> PathBuf {
        self.cache_dir.join("fairplay")
    }

    pub fn lib64_dir(&self) -> PathBuf {
        self.fairplay_root().join("rootfs/system/lib64")
    }

    /// Re-verifies existing files in the plugin's cache directory and installs the
    /// 3 companion stubs if all 22 pinned Apple `.so` libraries match size + SHA-256.
    pub fn verify_existing_cache(&self) -> Result<(), String> {
        let _runtime_dir = self.runtime_dir.as_deref().ok_or_else(|| {
            "The plugin runtime directory (libhybris-core.so and q.so) is missing.".to_owned()
        })?;
        let lib64 = self.lib64_dir();
        if self.verify_all_pinned_in(&lib64).is_err() {
            // Seamless upgrade from 1.1.x cache location (`fairplay/drm/rootfs/system/lib64`).
            let legacy = self.cache_dir.join("fairplay").join("drm");
            if self.import_from_directory(&legacy).is_ok() {
                return Ok(());
            }
            self.verify_all_pinned_in(&lib64)?;
        }
        ensure_private_tree(&self.fairplay_root(), &lib64)?;
        install_stubs(_runtime_dir, &lib64, &self.manifest.stubs)?;
        if !self.is_ready_local(&lib64) {
            return Err("FairPlay verification did not pass after installing stubs.".into());
        }
        Ok(())
    }

    /// Fallback 2: validates all 22 pinned Apple `.so` libraries in a user-selected directory
    /// (flat or under `rootfs/system/lib64` / `lib64`), verifies exact byte sizes and SHA-256,
    /// and installs them atomically alongside the 3 companion stubs.
    pub fn import_from_directory(&self, raw_source: &Path) -> Result<(), String> {
        let runtime_dir = self.runtime_dir.as_deref().ok_or_else(|| {
            "The plugin runtime directory (libhybris-core.so and q.so) is missing.".to_owned()
        })?;
        let source_dir = locate_libs_dir(raw_source, &self.manifest.files).ok_or_else(|| {
            format!(
                "Could not find the 22 FairPlay .so files inside {}. Make sure the download completed before importing.",
                raw_source.display()
            )
        })?;
        self.verify_all_pinned_in(&source_dir)?;

        let dest = self.lib64_dir();

        ensure_private_tree(&self.fairplay_root(), &dest)?;
        install_stubs(runtime_dir, &dest, &self.manifest.stubs)?;

        for entry in &self.manifest.files {
            let src = source_dir.join(&entry.name);
            let dst = dest.join(&entry.name);
            if src != dst {
                let part = dest.join(format!(".{}.part", entry.name));
                fs::copy(&src, &part)
                    .map_err(|e| format!("could not copy {}: {e}", entry.name))?;
                if !matches_pinned(&part, entry) {
                    let _ = fs::remove_file(&part);
                    return Err(format!("SHA-256 verification failed while importing {}", entry.name));
                }
                fs::rename(&part, &dst)
                    .map_err(|e| format!("could not install {}: {e}", entry.name))?;
            }
        }

        if !self.is_ready_local(&dest) {
            return Err("FairPlay import verification failed.".into());
        }
        Ok(())
    }

    /// Fallback 1 (Linux / Flatpak): copyable shell command downloading all 22 pinned `.so`
    /// files into `$HOME/Downloads/apple-music-fairplay` with automatic mirror fallback.
    pub fn manual_linux_command(&self) -> String {
        let m1 = self.manifest.sources.first().map(String::as_str).unwrap_or("");
        let m2 = self.manifest.sources.get(1).map(String::as_str).unwrap_or(m1);
        let names: Vec<&str> = self.manifest.files.iter().map(|f| f.name.as_str()).collect();
        format!(
            "D=\"$HOME/Downloads/apple-music-fairplay\" && mkdir -p \"$D\" && for f in {files}; do curl -fSL \"{m1}/$f\" -o \"$D/$f\" || curl -fSL \"{m2}/$f\" -o \"$D/$f\"; done",
            files = names.join(" ")
        )
    }

    /// Fallback 1 (Windows PowerShell): copyable PowerShell command downloading all 22 pinned
    /// `.so` files into `$env:USERPROFILE\Downloads\apple-music-fairplay` for folder import.
    pub fn manual_windows_command(&self) -> String {
        let m1 = self.manifest.sources.first().map(String::as_str).unwrap_or("");
        let m2 = self.manifest.sources.get(1).map(String::as_str).unwrap_or(m1);
        let names: Vec<String> = self
            .manifest
            .files
            .iter()
            .map(|f| format!("'{}'", f.name))
            .collect();
        format!(
            "$d=\"$env:USERPROFILE\\Downloads\\apple-music-fairplay\"; New-Item -ItemType Directory -Force -Path $d | Out-Null; @({files}) | ForEach-Object {{ try {{ Invoke-WebRequest -Uri \"{m1}/$_\" -OutFile \"$d\\$_\" }} catch {{ Invoke-WebRequest -Uri \"{m2}/$_\" -OutFile \"$d\\$_\" }} }}",
            files = names.join(",")
        )
    }

    fn verify_all_pinned_in(&self, dir: &Path) -> Result<(), String> {
        let mut missing = Vec::new();
        let mut mismatched = Vec::new();
        for entry in &self.manifest.files {
            let path = dir.join(&entry.name);
            if !path.is_file() || is_symlink(&path) {
                missing.push(entry.name.as_str());
            } else if !matches_pinned(&path, entry) {
                mismatched.push(entry.name.as_str());
            }
        }
        if !missing.is_empty() {
            let sample = missing.iter().take(3).copied().collect::<Vec<_>>().join(", ");
            return Err(format!(
                "Missing {} of {} FairPlay files (e.g. {sample}).",
                missing.len(),
                self.manifest.files.len()
            ));
        }
        if !mismatched.is_empty() {
            let sample = mismatched.iter().take(3).copied().collect::<Vec<_>>().join(", ");
            return Err(format!(
                "Size or SHA-256 verification failed for {} file(s) (e.g. {sample}).",
                mismatched.len()
            ));
        }
        Ok(())
    }

    /// Returns true only when all 22 Apple `.so` files match their pinned size + SHA-256
    /// and all 3 companion stubs + `libhybris-core.so` + `q.so` exist without symlinks.
    pub fn is_ready(&self) -> bool {
        let Some(runtime_dir) = &self.runtime_dir else {
            return false;
        };
        if !runtime_dir.join(HYBRIS_CORE).is_file()
            || !runtime_dir.join("hybris-linker/q.so").is_file()
        {
            return false;
        }
        self.is_ready_local(&self.lib64_dir())
    }

    pub fn is_ready_local(&self, lib64: &Path) -> bool {
        if has_symlink_ancestor(&self.fairplay_root(), lib64) {
            return false;
        }
        for stub in &self.manifest.stubs {
            let p = lib64.join(stub);
            if !is_regular_nonempty(&p) {
                return false;
            }
        }
        self.manifest
            .files
            .iter()
            .all(|entry| matches_pinned(&lib64.join(&entry.name), entry))
    }

    pub fn installed_bytes_local(&self, lib64: &Path) -> u64 {
        self.manifest
            .files
            .iter()
            .filter(|entry| matches_pinned(&lib64.join(&entry.name), entry))
            .map(|entry| entry.size)
            .sum()
    }

    pub fn snapshot(&self) -> InstallProgress {
        let mut snap = self.progress.lock().unwrap().clone();
        if !snap.running {
            snap.total_bytes = self.manifest.total_bytes();
            snap.done_bytes = self.installed_bytes_local(&self.lib64_dir());
        }
        snap
    }

    /// Starts the verified background download if not already running.
    pub fn start_install(self: &Arc<Self>) {
        let mut slot = self.worker.lock().unwrap();
        if slot.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        self.cancel.store(false, Ordering::SeqCst);
        {
            let mut p = self.progress.lock().unwrap();
            p.running = true;
            p.error = None;
            p.done_bytes = 0;
            p.total_bytes = self.manifest.total_bytes();
            p.current_file.clear();
            p.detail = "Preparing FairPlay download".into();
        }
        let this = self.clone();
        let handle = thread::Builder::new()
            .name("am-fp-install".into())
            .spawn(move || {
                let res = this.run_install_blocking();
                let mut p = this.progress.lock().unwrap();
                p.running = false;
                match res {
                    Ok(()) => {
                        p.done_bytes = this.manifest.total_bytes();
                        p.error = None;
                        p.detail = "Components verified".into();
                    }
                    Err(msg) => {
                        p.error = Some(msg.clone());
                        p.detail = msg;
                    }
                }
            })
            .ok();
        *slot = handle;
    }

    pub fn cancel_install(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    pub fn wait_idle(&self) {
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    /// Synchronously installs and verifies all 22 libraries and 3 stubs into `lib64`.
    pub fn install_into_local_dir(&self, lib64: &Path) -> Result<(), String> {
        let runtime_dir = self.runtime_dir.as_deref().ok_or_else(|| {
            "The plugin runtime directory (libhybris-core.so and q.so) is missing.".to_owned()
        })?;
        ensure_private_tree(&self.fairplay_root(), lib64)?;
        install_stubs(runtime_dir, lib64, &self.manifest.stubs)?;

        let mut already_done = 0u64;
        let mut pending = Vec::new();
        for entry in &self.manifest.files {
            let dest = lib64.join(&entry.name);
            if matches_pinned(&dest, entry) {
                already_done += entry.size;
            } else {
                pending.push(entry.clone());
            }
        }
        let done_bytes = Arc::new(AtomicU64::new(already_done));
        self.set_progress(already_done, "", "Checking existing files");

        if pending.is_empty() {
            return Ok(());
        }

        let queue = Arc::new(Mutex::new(pending));
        let first_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let worker_count = CONCURRENCY.min(queue.lock().unwrap().len());

        thread::scope(|scope| {
            for _ in 0..worker_count {
                let queue = queue.clone();
                let done_bytes = done_bytes.clone();
                let first_err = first_err.clone();
                scope.spawn(move || loop {
                    if self.cancel.load(Ordering::Acquire) || first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let next = queue.lock().unwrap().pop();
                    let Some(entry) = next else { break };
                    self.set_progress(
                        done_bytes.load(Ordering::Relaxed),
                        &entry.name,
                        &format!("Downloading {}", entry.name),
                    );
                    if let Err(err) = self.download_one(&entry, lib64, &done_bytes) {
                        let mut slot = first_err.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(err);
                        }
                        break;
                    }
                });
            }
        });

        if self.cancel.load(Ordering::Acquire) {
            return Err("Download cancelled.".into());
        }
        if let Some(err) = first_err.lock().unwrap().take() {
            return Err(err);
        }
        if !self.is_ready_local(lib64) {
            return Err("FairPlay installation verification failed.".into());
        }
        Ok(())
    }

    fn run_install_blocking(&self) -> Result<(), String> {
        self.install_into_local_dir(&self.lib64_dir())
    }

    fn download_one(
        &self,
        entry: &FairPlayFile,
        lib64: &Path,
        done_bytes: &Arc<AtomicU64>,
    ) -> Result<(), String> {
        let dest = lib64.join(&entry.name);
        let mut last_error = String::new();
        for source in &self.manifest.sources {
            if self.cancel.load(Ordering::Acquire) {
                return Err("Download cancelled.".into());
            }
            let url = format!("{source}/{}", entry.name);
            let part = lib64.join(format!(".{}.part", entry.name));
            let res = self.download_attempt(&url, entry, &part, &dest, done_bytes);
            match res {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let _ = fs::remove_file(&part);
                    if self.cancel.load(Ordering::Acquire) {
                        return Err("Download cancelled.".into());
                    }
                    last_error = err;
                }
            }
        }
        Err(format!(
            "Could not download and verify {}: {last_error}",
            entry.name
        ))
    }

    fn download_attempt(
        &self,
        url: &str,
        entry: &FairPlayFile,
        part: &Path,
        dest: &Path,
        done_bytes: &Arc<AtomicU64>,
    ) -> Result<(), String> {
        let mut stream = self.fetcher.open(url)?;
        let mut file = open_private_file(part)
            .map_err(|e| format!("could not create temp file {}: {e}", part.display()))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut received = 0u64;
        loop {
            if self.cancel.load(Ordering::Acquire) {
                return Err("Download cancelled.".into());
            }
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("read error: {e}"))?;
            if n == 0 {
                break;
            }
            received = received
                .checked_add(n as u64)
                .ok_or_else(|| "file size overflow".to_owned())?;
            if received > entry.size || received > MAX_LIBRARY_BYTES {
                return Err(format!(
                    "{} exceeded its pinned size ({} bytes)",
                    entry.name, entry.size
                ));
            }
            file.write_all(&buf[..n])
                .map_err(|e| format!("write error: {e}"))?;
            hasher.update(&buf[..n]);
            let total_so_far = done_bytes.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
            self.set_progress(
                total_so_far,
                &entry.name,
                &format!("Downloading {}", entry.name),
            );
        }
        if received != entry.size {
            done_bytes.fetch_sub(received, Ordering::Relaxed);
            return Err(format!(
                "{} size mismatch: expected {} bytes, got {received}",
                entry.name, entry.size
            ));
        }
        let actual: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if actual != entry.sha256 {
            done_bytes.fetch_sub(received, Ordering::Relaxed);
            return Err(format!("SHA-256 verification failed for {}", entry.name));
        }
        file.sync_all().map_err(|e| format!("fsync failed: {e}"))?;
        drop(file);
        fs::rename(part, dest).map_err(|e| format!("atomic rename failed: {e}"))?;
        Ok(())
    }

    fn set_progress(&self, done: u64, current_file: &str, detail: &str) {
        let mut p = self.progress.lock().unwrap();
        p.done_bytes = done.min(self.manifest.total_bytes());
        if !current_file.is_empty() {
            p.current_file = current_file.to_owned();
        }
        p.detail = detail.to_owned();
    }

    pub fn has_session_ready(&self) -> bool {
        self.data_dir.join("session/session-ready").is_file()
    }

    /// Reads the `until` Unix timestamp from `signin-pause`.
    pub fn read_signin_pause_until(&self) -> Option<u64> {
        let text = fs::read_to_string(self.data_dir.join("session/signin-pause")).ok()?;
        let val: serde_json::Value = serde_json::from_str(&text).ok()?;
        val.get("until").and_then(serde_json::Value::as_u64)
    }

    /// Removes `signin-pause` so a password-change retry works immediately.
    pub fn clear_signin_pause(&self) {
        let _ = fs::remove_file(self.data_dir.join("session/signin-pause"));
    }
}

fn locate_libs_dir(base: &Path, files: &[FairPlayFile]) -> Option<PathBuf> {
    let first = files.first()?;
    let candidates = [
        base.to_path_buf(),
        base.join("lib64"),
        base.join("rootfs/system/lib64"),
        base.join("fairplay/rootfs/system/lib64"),
    ];
    candidates
        .into_iter()
        .find(|dir| dir.join(&first.name).is_file())
}

fn install_stubs(runtime_dir: &Path, lib64: &Path, stubs: &[String]) -> Result<(), String> {
    let stub_src_dir = [runtime_dir.join("stubs/out"), runtime_dir.join("stubs")]
        .into_iter()
        .find(|dir| stubs.iter().all(|name| dir.join(name).is_file()))
        .ok_or_else(|| {
            format!(
                "Compiled Android stub libraries are missing under {}. Run runtime/build-stubs.sh.",
                runtime_dir.display()
            )
        })?;
    for name in stubs {
        let src = stub_src_dir.join(name);
        if is_symlink(&src) || !src.is_file() {
            return Err(format!("invalid stub file {}", src.display()));
        }
        let dst = lib64.join(name);
        fs::copy(&src, &dst)
            .map_err(|e| format!("could not install stub {name}: {e}"))?;
    }
    Ok(())
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn is_regular_nonempty(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_file() && !m.file_type().is_symlink() && m.len() > 0)
        .unwrap_or(false)
}

fn has_symlink_ancestor(root: &Path, leaf: &Path) -> bool {
    let mut cur = leaf;
    loop {
        if is_symlink(cur) {
            return true;
        }
        if cur == root {
            return false;
        }
        let Some(parent) = cur.parent() else {
            return false;
        };
        cur = parent;
    }
}

fn ensure_private_tree(root: &Path, leaf: &Path) -> Result<(), String> {
    if has_symlink_ancestor(root, leaf) {
        return Err("refused symlink in FairPlay cache path".into());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(leaf)
        .map_err(|e| format!("could not create FairPlay directory {}: {e}", leaf.display()))?;
    if has_symlink_ancestor(root, leaf) {
        return Err("refused symlink in FairPlay cache path".into());
    }
    Ok(())
}

fn open_private_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

pub fn matches_pinned(path: &Path, entry: &FairPlayFile) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != entry.size {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 256 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    actual == entry.sha256
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Cursor;

    struct FakeFetcher {
        files: HashMap<String, Vec<u8>>,
        fail_prefix: Option<String>,
    }

    impl LibraryFetcher for FakeFetcher {
        fn open(&self, url: &str) -> Result<Box<dyn Read + Send>, String> {
            if let Some(prefix) = &self.fail_prefix
                && url.starts_with(prefix)
            {
                return Err("simulated mirror 503".into());
            }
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

    fn synthetic_manifest_and_files() -> (FairPlayManifest, HashMap<String, Vec<u8>>) {
        let base = FairPlayManifest::load_embedded().unwrap();
        let mut map = HashMap::new();
        let mut files = Vec::new();
        for (idx, orig) in base.files.iter().enumerate() {
            let payload = format!("fake-elf-payload-{idx}-{}", orig.name).into_bytes();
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
        fs::write(rt.join(HYBRIS_CORE), b"hybris").unwrap();
        fs::write(rt.join("hybris-linker/q.so"), b"linker").unwrap();
        for stub in ["libandroid.so", "libOpenSLES.so", "libdl.so"] {
            fs::write(rt.join("stubs/out").join(stub), b"stub").unwrap();
        }
        rt
    }

    #[test]
    fn downloads_verifies_and_falls_back_to_second_mirror() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = make_runtime(tmp.path());
        let (manifest, files) = synthetic_manifest_and_files();
        let primary = manifest.sources[0].clone();
        let fetcher = Arc::new(FakeFetcher {
            files,
            fail_prefix: Some(primary),
        });
        let installer = FairPlayInstaller::with_fetcher(
            manifest,
            tmp.path().join("data"),
            tmp.path().join("cache"),
            Some(rt),
            fetcher,
        );
        assert!(!installer.is_ready_local(&installer.lib64_dir()));
        installer
            .install_into_local_dir(&installer.lib64_dir())
            .unwrap();
        assert!(installer.is_ready_local(&installer.lib64_dir()));
        assert_eq!(
            installer.installed_bytes_local(&installer.lib64_dir()),
            installer.manifest().total_bytes()
        );
    }

    #[test]
    fn rejects_sha256_mismatch_and_leaves_no_partial_file() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = make_runtime(tmp.path());
        let (manifest, mut files) = synthetic_manifest_and_files();
        let victim = manifest.files[0].name.clone();
        if let Some(bytes) = files.get_mut(&victim) {
            bytes[0] ^= 0xff;
        }
        let fetcher = Arc::new(FakeFetcher {
            files,
            fail_prefix: None,
        });
        let installer = FairPlayInstaller::with_fetcher(
            manifest,
            tmp.path().join("data"),
            tmp.path().join("cache"),
            Some(rt),
            fetcher,
        );
        let err = installer
            .install_into_local_dir(&installer.lib64_dir())
            .unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
        assert!(!installer.lib64_dir().join(&victim).exists());
        assert!(!installer.lib64_dir().join(format!(".{victim}.part")).exists());
    }

    #[test]
    fn imports_verified_local_folder_and_generates_manual_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = make_runtime(tmp.path());
        let (manifest, files) = synthetic_manifest_and_files();
        let manual_dir = tmp.path().join("manual");
        fs::create_dir_all(&manual_dir).unwrap();
        for (name, bytes) in &files {
            fs::write(manual_dir.join(name), bytes).unwrap();
        }
        let installer = FairPlayInstaller::with_fetcher(
            manifest,
            tmp.path().join("data"),
            tmp.path().join("cache"),
            Some(rt),
            Arc::new(FakeFetcher {
                files: HashMap::new(),
                fail_prefix: None,
            }),
        );
        assert!(installer.manual_linux_command().contains("curl -fSL"));
        assert!(installer.manual_linux_command().contains("libCoreFP.so"));
        assert!(installer.manual_windows_command().contains("Invoke-WebRequest"));
        assert!(installer.manual_windows_command().contains("libCoreFP.so"));

        installer.import_from_directory(&manual_dir).unwrap();
        assert!(installer.is_ready_local(&installer.lib64_dir()));

        // Tampering with one file in manual_dir fails verification cleanly.
        fs::write(manual_dir.join("libCoreFP.so"), b"tampered").unwrap();
        let err = installer.import_from_directory(&manual_dir).unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
    }
}
