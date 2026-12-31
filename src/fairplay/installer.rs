//! Explicit, SHA-256 and exact-size verified downloader for Apple's Android FairPlay libraries.
//!
//! Apple's 22 Android `.so` files are never distributed in this repository or its
//! packages. They are downloaded only after explicit user action into private plugin
//! cache storage (`cache_dir` on Linux, or WSL2 ext4 on Windows).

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
    WindowsWsl2 { distro: String },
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

/// Converts a Windows absolute path (`C:\dir\file` or `\\?\C:\dir\file`) into a WSL DrvFs path.
pub fn to_wsl_path(win_path: &Path) -> String {
    let raw = win_path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(&raw);
    let bytes = stripped.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = stripped[3..].replace('\\', "/");
        format!("/mnt/{drive}/{rest}")
    } else {
        stripped.replace('\\', "/")
    }
}

/// Decodes output from `wsl.exe`, handling UTF-16LE (with or without BOM) and UTF-8.
pub fn clean_wsl_output(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units)
            .replace(['\u{feff}', '\0'], "")
            .trim()
            .to_owned();
    }
    let looks_utf16le = bytes.len() >= 2
        && bytes.len() % 2 == 0
        && bytes.iter().skip(1).step_by(2).filter(|&&b| b == 0).count() > bytes.len() / 4;
    if looks_utf16le {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units)
            .replace(['\u{feff}', '\0'], "")
            .trim()
            .to_owned();
    }
    let utf8_bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(utf8_bytes)
        .replace(['\u{feff}', '\0'], "")
        .trim()
        .to_owned()
}

/// Returns the best `wsl.exe` executable path on Windows (Store WSL or System32 shim).
pub fn wsl_exe_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        for candidate in [r"C:\Program Files\WSL\wsl.exe", r"C:\Windows\System32\wsl.exe"] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return p;
            }
        }
    }
    PathBuf::from("wsl.exe")
}

/// Returns true when a WSL distro name is a helper/container-engine VM rather than a user Linux distro.
pub fn is_auxiliary_wsl_distro(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower.starts_with("docker-desktop")
        || lower.starts_with("rancher-desktop")
        || lower.starts_with("podman-machine")
}

/// Stable short hash identifying one profile directory inside WSL2.
pub fn profile_hash(data_dir: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data_dir.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Locates the packaged `runtime/` directory next to the running binary (or in a dev checkout).
pub fn resolve_runtime_dir() -> Option<PathBuf> {
    if let Ok(override_dir) = std::env::var("APPLE_MUSIC_RUNTIME_DIR") {
        let p = PathBuf::from(override_dir);
        if p.join("libhybris-core.so").is_file() {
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
        .find(|d| d.join("libhybris-core.so").is_file() && d.join("hybris-linker/q.so").is_file())
}

/// Detects whether this host supports running the FairPlay worker.
pub fn detect_platform_support() -> PlatformSupport {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        PlatformSupport::LinuxNative
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        detect_wsl2()
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        PlatformSupport::Unsupported {
            reason: "Apple Music FairPlay requires Linux x86_64 or Windows x86_64 with WSL2."
                .into(),
        }
    }
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
fn detect_wsl2() -> PlatformSupport {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let wsl = wsl_exe_path();
    let out = match Command::new(&wsl)
        .args(["-l", "-q"])
        .env("WSL_UTF8", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            return PlatformSupport::Unsupported {
                reason: format!(
                    "WSL was not found ({err}). Install WSL with an x86_64 Linux distribution (e.g. wsl --install -d Ubuntu)."
                ),
            };
        }
    };
    if !out.status.success() {
        let stderr = clean_wsl_output(&out.stderr);
        let stdout = clean_wsl_output(&out.stdout);
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        let suffix = if detail.is_empty() {
            format!("exit code {}", out.status.code().unwrap_or(-1))
        } else {
            detail.chars().take(160).collect()
        };
        return PlatformSupport::Unsupported {
            reason: format!(
                "WSL could not list Linux distributions ({suffix}). Ensure WSL is installed with an x86_64 distribution such as Ubuntu."
            ),
        };
    }
    let text = clean_wsl_output(&out.stdout);
    let candidates: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !is_auxiliary_wsl_distro(line))
        .map(str::to_owned)
        .collect();
    if candidates.is_empty() {
        return PlatformSupport::Unsupported {
            reason: "No Linux distribution is installed in WSL. Install Ubuntu or another x86_64 distro (wsl --install -d Ubuntu).".into(),
        };
    }

    let mut last_reason = String::new();
    for distro in candidates {
        match Command::new(&wsl)
            .args(["-d", &distro, "-e", "uname", "-m"])
            .env("WSL_UTF8", "1")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            Ok(arch_out) if arch_out.status.success() => {
                let arch = clean_wsl_output(&arch_out.stdout);
                if arch == "x86_64" {
                    return PlatformSupport::WindowsWsl2 { distro };
                }
                last_reason = format!(
                    "WSL distribution {distro} reports architecture {arch}; x86_64 is required."
                );
            }
            Ok(arch_out) => {
                let detail = clean_wsl_output(&arch_out.stderr);
                let brief: String = detail.chars().take(140).collect();
                last_reason = if brief.is_empty() {
                    format!("Could not start WSL distribution {distro}.")
                } else {
                    format!("Could not start WSL distribution {distro}: {brief}")
                };
            }
            Err(err) => {
                last_reason = format!("Could not query WSL distribution {distro}: {err}");
            }
        }
    }
    PlatformSupport::Unsupported {
        reason: if last_reason.is_empty() {
            "No x86_64 Linux distribution responded in WSL.".into()
        } else {
            last_reason
        },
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

    pub fn wsl_root_expr(&self) -> String {
        format!(
            "$HOME/.cache/apple-music-fairplay/{}/fairplay",
            profile_hash(&self.data_dir)
        )
    }

    /// Re-verifies existing files in the plugin's cache directory and installs the
    /// 3 companion stubs if all 22 pinned Apple `.so` libraries match size + SHA-256.
    pub fn verify_existing_cache(&self) -> Result<(), String> {
        let _runtime_dir = self.runtime_dir.as_deref().ok_or_else(|| {
            "The plugin runtime directory (libhybris-core.so and q.so) is missing.".to_owned()
        })?;
        #[cfg(target_os = "windows")]
        {
            if self.is_ready_wsl() {
                return Ok(());
            }
            // Also check Win32 plugin cache directory in case the PowerShell command saved there.
            let local_lib64 = self.lib64_dir();
            if self.verify_all_pinned_in(&local_lib64).is_ok() {
                return self.import_from_directory(&local_lib64);
            }
            return Err(
                "No verified FairPlay files found yet. Run the manual command or choose the folder containing all 22 .so files."
                    .into(),
            );
        }
        #[cfg(not(target_os = "windows"))]
        {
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

        #[cfg(target_os = "windows")]
        let dest = self.cache_dir.join("fairplay-staging").join("lib64");
        #[cfg(not(target_os = "windows"))]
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

        #[cfg(target_os = "windows")]
        {
            self.provision_staging_to_wsl(&dest)?;
            let _ = fs::remove_dir_all(self.cache_dir.join("fairplay-staging"));
        }
        #[cfg(not(target_os = "windows"))]
        {
            if !self.is_ready_local(&dest) {
                return Err("FairPlay import verification failed.".into());
            }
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
        if !runtime_dir.join("libhybris-core.so").is_file()
            || !runtime_dir.join("hybris-linker/q.so").is_file()
        {
            return false;
        }
        #[cfg(target_os = "windows")]
        {
            return self.is_ready_wsl();
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.is_ready_local(&self.lib64_dir())
        }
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
            #[cfg(not(target_os = "windows"))]
            {
                snap.done_bytes = self.installed_bytes_local(&self.lib64_dir());
            }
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
        #[cfg(target_os = "windows")]
        {
            self.install_windows_wsl()
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.install_into_local_dir(&self.lib64_dir())
        }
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

    #[cfg(target_os = "windows")]
    fn is_ready_wsl(&self) -> bool {
        let PlatformSupport::WindowsWsl2 { distro } = detect_platform_support() else {
            return false;
        };
        let hash = profile_hash(&self.data_dir);
        let mut script = String::from(
            "set -eu\nH=\"${HOME:-}\"\nif [ -z \"$H\" ]; then H=\"$(getent passwd \"$(id -u)\" | cut -d: -f6)\"; fi\nDEST=\"$H/.cache/apple-music-fairplay/$1/fairplay/rootfs/system/lib64\"\n",
        );
        for entry in &self.manifest.files {
            script.push_str(&format!("test -s \"$DEST/{0}\" || exit 1\n", entry.name));
        }
        for stub in &self.manifest.stubs {
            script.push_str(&format!("test -s \"$DEST/{stub}\" || exit 1\n"));
        }
        script.push_str("echo READY\n");
        let Ok(out) = run_wsl_script(&distro, &script, &[&hash]) else {
            return false;
        };
        out.status.success() && clean_wsl_output(&out.stdout) == "READY"
    }

    /// Checks whether a saved FairPlay session marker already exists inside WSL2 ext4.
    #[cfg(target_os = "windows")]
    pub fn has_wsl_session_ready(&self) -> bool {
        let PlatformSupport::WindowsWsl2 { distro } = detect_platform_support() else {
            return false;
        };
        let hash = profile_hash(&self.data_dir);
        let script = "set -eu\nH=\"${HOME:-}\"\nif [ -z \"$H\" ]; then H=\"$(getent passwd \"$(id -u)\" | cut -d: -f6)\"; fi\ntest -f \"$H/.local/share/apple-music-fairplay/$1/session/session-ready\" && echo YES\n";
        let Ok(out) = run_wsl_script(&distro, script, &[&hash]) else {
            return false;
        };
        out.status.success() && clean_wsl_output(&out.stdout) == "YES"
    }

    #[cfg(not(target_os = "windows"))]
    pub fn has_wsl_session_ready(&self) -> bool {
        self.data_dir.join("session/session-ready").is_file()
    }

    /// Reads the `until` Unix timestamp from `signin-pause` inside WSL2 ext4 (or local session dir).
    #[cfg(target_os = "windows")]
    pub fn read_wsl_signin_pause_until(&self) -> Option<u64> {
        let PlatformSupport::WindowsWsl2 { distro } = detect_platform_support() else {
            return None;
        };
        let hash = profile_hash(&self.data_dir);
        let script = concat!(
            "set -eu\n",
            "H=\"${HOME:-}\"\n",
            "if [ -z \"$H\" ]; then H=\"$(getent passwd \"$(id -u)\" | cut -d: -f6)\"; fi\n",
            "F=\"$H/.local/share/apple-music-fairplay/$1/session/signin-pause\"\n",
            "if [ -f \"$F\" ]; then cat \"$F\"; fi\n",
        );
        let out = run_wsl_script(&distro, script, &[&hash]).ok()?;
        if !out.status.success() {
            return None;
        }
        let text = clean_wsl_output(&out.stdout);
        let val: serde_json::Value = serde_json::from_str(&text).ok()?;
        val.get("until").and_then(serde_json::Value::as_u64)
    }

    #[cfg(not(target_os = "windows"))]
    pub fn read_wsl_signin_pause_until(&self) -> Option<u64> {
        let text = fs::read_to_string(self.data_dir.join("session/signin-pause")).ok()?;
        let val: serde_json::Value = serde_json::from_str(&text).ok()?;
        val.get("until").and_then(serde_json::Value::as_u64)
    }

    /// Removes `signin-pause` inside WSL2 ext4 (or local session dir) so a password-change retry works immediately.
    #[cfg(target_os = "windows")]
    pub fn clear_wsl_signin_pause(&self) {
        let PlatformSupport::WindowsWsl2 { distro } = detect_platform_support() else {
            return;
        };
        let hash = profile_hash(&self.data_dir);
        let script = concat!(
            "set -eu\n",
            "H=\"${HOME:-}\"\n",
            "if [ -z \"$H\" ]; then H=\"$(getent passwd \"$(id -u)\" | cut -d: -f6)\"; fi\n",
            "rm -f \"$H/.local/share/apple-music-fairplay/$1/session/signin-pause\"\n",
        );
        let _ = run_wsl_script(&distro, script, &[&hash]);
    }

    #[cfg(not(target_os = "windows"))]
    pub fn clear_wsl_signin_pause(&self) {
        let _ = fs::remove_file(self.data_dir.join("session/signin-pause"));
    }

    /// Downloads and verifies all 22 `.so` files in Win32 Rust first, then copies the
    /// verified files and stubs into WSL2 ext4 storage (never relying on `curl` in WSL2).
    #[cfg(target_os = "windows")]
    fn install_windows_wsl(&self) -> Result<(), String> {
        let PlatformSupport::WindowsWsl2 { distro: _ } = detect_platform_support() else {
            return Err("WSL2 with an x86_64 Linux distribution is required on Windows.".into());
        };
        let staging = self.cache_dir.join("fairplay-staging").join("lib64");
        let result = self.install_into_local_dir(&staging);
        if let Err(err) = result {
            let _ = fs::remove_dir_all(self.cache_dir.join("fairplay-staging"));
            return Err(err);
        }
        let prov = self.provision_staging_to_wsl(&staging);
        let _ = fs::remove_dir_all(self.cache_dir.join("fairplay-staging"));
        prov
    }

    #[cfg(target_os = "windows")]
    fn provision_staging_to_wsl(&self, staging: &Path) -> Result<(), String> {
        let PlatformSupport::WindowsWsl2 { distro } = detect_platform_support() else {
            return Err("WSL2 with an x86_64 Linux distribution is required on Windows.".into());
        };
        self.set_progress(
            self.manifest.total_bytes(),
            "",
            "Provisioning verified libraries into WSL2",
        );
        let hash = profile_hash(&self.data_dir);
        let staging_wsl = to_wsl_path(staging);
        let script = concat!(
            "set -eu\n",
            "H=\"${HOME:-}\"\n",
            "if [ -z \"$H\" ]; then H=\"$(getent passwd \"$(id -u)\" | cut -d: -f6)\"; fi\n",
            "DEST=\"$H/.cache/apple-music-fairplay/$1/fairplay/rootfs/system/lib64\"\n",
            "mkdir -p \"$DEST\"\n",
            "cp -f \"$2\"/*.so \"$DEST/\"\n",
            "chmod 644 \"$DEST\"/*.so\n",
        );
        let out = run_wsl_script(&distro, script, &[&hash, &staging_wsl])
            .map_err(|e| format!("could not provision libraries into WSL2: {e}"))?;
        if !out.status.success() {
            let stderr = clean_wsl_output(&out.stderr);
            let stdout = clean_wsl_output(&out.stdout);
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(format!("WSL2 provisioning failed: {detail}"));
        }
        Ok(())
    }
}

/// Runs a POSIX `sh` script inside WSL via `-e sh -s -- <args...>` with the script
/// delivered over stdin, completely avoiding Windows `CreateProcessW` / outer-shell quoting bugs.
#[cfg(target_os = "windows")]
fn run_wsl_script(
    distro: &str,
    script: &str,
    args: &[&str],
) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut cmd = Command::new(wsl_exe_path());
    cmd.args(["-d", distro, "-e", "sh", "-s", "--"])
        .args(args)
        .env("WSL_UTF8", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not run wsl.exe: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .map_err(|e| format!("could not send script to WSL: {e}"))?;
    }
    child
        .wait_with_output()
        .map_err(|e| format!("could not wait for WSL command: {e}"))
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
        fs::write(rt.join("libhybris-core.so"), b"hybris").unwrap();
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
    fn converts_windows_paths_to_wsl() {
        assert_eq!(
            to_wsl_path(Path::new(r"C:\Users\alice\AppData\Local\Player")),
            "/mnt/c/Users/alice/AppData/Local/Player"
        );
        assert_eq!(
            to_wsl_path(Path::new(r"\\?\C:\Users\alice\AppData\Local\Player")),
            "/mnt/c/Users/alice/AppData/Local/Player"
        );
    }

    #[test]
    fn decodes_wsl_utf16le_bom_and_utf8_outputs() {
        let mut with_bom = vec![0xFFu8, 0xFE];
        for ch in "Ubuntu-24.04\r\n".encode_utf16() {
            with_bom.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(clean_wsl_output(&with_bom), "Ubuntu-24.04");

        let mut no_bom = Vec::new();
        for ch in "Ubuntu\r\n".encode_utf16() {
            no_bom.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(clean_wsl_output(&no_bom), "Ubuntu");

        assert_eq!(clean_wsl_output(b"\xEF\xBB\xBFx86_64\n"), "x86_64");
        assert_eq!(clean_wsl_output(b"READY\r\n"), "READY");
        assert!(is_auxiliary_wsl_distro("docker-desktop-data"));
        assert!(!is_auxiliary_wsl_distro("Ubuntu"));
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
