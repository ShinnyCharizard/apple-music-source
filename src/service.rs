//! Root JSON-RPC service wiring `initialize`, setup wizard, single-login auth,
//! FairPlay audio streaming, catalog/discovery, SQLite library index, lyrics,
//! playlist/collection writes, and measured-listening reporting.

use crate::account::AccountManager;
use crate::catalog::{parse_ref, source_navigation, Catalog};
use crate::companion::{CompanionClient, CompanionConfig};
use crate::covers::PlaylistCovers;
use crate::fairplay::installer::{resolve_runtime_dir, FairPlayInstaller};
use crate::fairplay::runtime::FairPlayRuntime;
use crate::fairplay::supervisor::FairPlaySupervisor;
use crate::fault::{RpcFault, RpcResult};
use crate::host_relay::HostRelay;
use crate::i18n::is_spanish;
use crate::links::link_target;
use crate::lyrics::track_lyrics;
use crate::playlists::Playlists;
use crate::reporting::Reports;
use crate::streaming::StreamServer;
use am_api::ApiClient;
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub struct Service {
    data_dir: PathBuf,
    api: Arc<ApiClient>,
    account: Arc<AccountManager>,
    runtime: Arc<FairPlayRuntime>,
    catalog: Arc<Catalog>,
    playlists: Playlists,
    reports: Arc<Reports>,
    locale: Mutex<String>,
    collection_pages: AtomicBool,
    playback_negotiated: AtomicBool,
    resolve_purpose: AtomicBool,
    gate: RwLock<()>,
    _lock_file: File,
}

impl Service {
    pub fn new(data_dir: &Path, cache_dir: &Path) -> Result<Self, String> {
        let api = Arc::new(ApiClient::new(cache_dir).map_err(|e| e.to_string())?);
        Self::with_api(data_dir, cache_dir, api)
    }

    pub fn with_companion(
        data_dir: &Path,
        cache_dir: &Path,
        host_relay: Arc<HostRelay>,
        companion: Option<CompanionConfig>,
    ) -> Result<Self, String> {
        let api = Arc::new(ApiClient::new(cache_dir).map_err(|e| e.to_string())?);
        Self::build(data_dir, cache_dir, api, Some((host_relay, companion)))
    }

    pub fn with_api(data_dir: &Path, cache_dir: &Path, api: Arc<ApiClient>) -> Result<Self, String> {
        Self::build(data_dir, cache_dir, api, None)
    }

    fn build(
        data_dir: &Path,
        cache_dir: &Path,
        api: Arc<ApiClient>,
        companion_opt: Option<(Arc<HostRelay>, Option<CompanionConfig>)>,
    ) -> Result<Self, String> {
        ensure_private_dir(data_dir)?;
        ensure_private_dir(cache_dir)?;
        let lock_file = acquire_plugin_lock(data_dir)?;
        let runtime_dir = resolve_runtime_dir();
        let installer = Arc::new(FairPlayInstaller::new(
            data_dir.to_path_buf(),
            cache_dir.to_path_buf(),
            runtime_dir,
        )?);

        let (runtime, cover_setup) = match companion_opt.and_then(|(relay, cfg)| cfg.map(|c| (relay, c))) {
            Some((host_relay, cfg)) => {
                let client = CompanionClient::from_config(cfg, host_relay);
                (FairPlayRuntime::remote(installer, client), None)
            }
            None => {
                let supervisor = Arc::new(FairPlaySupervisor::new(
                    data_dir.to_path_buf(),
                    installer.clone(),
                ));
                let covers = PlaylistCovers::new(api.clone(), cache_dir)?;
                let streams =
                    StreamServer::start_with_covers(supervisor.clone(), Some(covers.clone()))?;
                let cover_base = streams.cover_base_url();
                let rt = FairPlayRuntime::local(
                    data_dir.to_path_buf(),
                    installer,
                    supervisor,
                    Some(streams),
                );
                (rt, cover_base.map(|base| (base, covers)))
            }
        };

        {
            let rt = runtime.clone();
            api.set_user_token_refresher(Arc::new(move || {
                if !rt.is_ready() {
                    return None;
                }
                rt.refresh_tokens()
                    .ok()
                    .map(|acct| acct.media_user_token)
                    .filter(|t| !t.is_empty())
            }));
        }

        let account = Arc::new(AccountManager::with_runtime(
            data_dir.to_path_buf(),
            runtime.clone(),
            api.clone(),
        ));
        let catalog = Arc::new(Catalog::new(api.clone(), data_dir.to_path_buf()));
        if let Some((cover_base, covers)) = cover_setup {
            catalog.set_covers(cover_base, covers);
        }
        let playlists = Playlists::new(catalog.clone());
        let reports = Reports::new(data_dir, api.clone());
        reports.start();
        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            api,
            account,
            runtime,
            catalog,
            playlists,
            reports,
            locale: Mutex::new("en".into()),
            collection_pages: AtomicBool::new(false),
            playback_negotiated: AtomicBool::new(false),
            resolve_purpose: AtomicBool::new(false),
            gate: RwLock::new(()),
            _lock_file: lock_file,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn handle(&self, method: &str, params: &Value) -> RpcResult {
        if !params.is_object() && !params.is_null() {
            return Err(RpcFault::invalid("Invalid operation parameters."));
        }
        let exclusive = matches!(method, "auth.logout")
            || (method == "settings.submit"
                && params.get("action").and_then(Value::as_str) != Some("refresh"));
        if exclusive {
            let _write = self.gate.write().unwrap_or_else(|p| p.into_inner());
            self.dispatch(method, params)
        } else {
            let _read = self.gate.read().unwrap_or_else(|p| p.into_inner());
            self.dispatch(method, params)
        }
    }

    fn locale(&self) -> String {
        self.locale.lock().unwrap().clone()
    }

    fn ensure_session(&self, spanish: bool) -> Result<(), RpcFault> {
        if self.api.has_user_token() {
            return Ok(());
        }
        if self.account.try_sync_session() && self.api.has_user_token() {
            return Ok(());
        }
        Err(RpcFault::unauthorized(if spanish {
            "Inicia sesion en Apple Music desde los ajustes del plugin."
        } else {
            "Sign in to Apple Music in plugin settings first."
        }))
    }

    fn dispatch(&self, method: &str, params: &Value) -> RpcResult {
        let locale = self.locale();
        let spanish = is_spanish(&locale);

        match method {
            "initialize" => return self.initialize(params),
            "inspect" => return Ok(json!({"settings_pages": ["account"]})),
            "auth.status" => return Ok(self.account.auth_status()),
            "settings.open" | "auth.login" => {
                return Ok(self.account.settings_document(&locale, None));
            }
            "settings.submit" => {
                let prev_key = self.catalog.account_key();
                let res = self.account.submit(params, &locale);
                let new_key = self.catalog.account_key();
                if !self.api.has_user_token() {
                    self.runtime.clear_streams();
                    self.reports.clear();
                    self.catalog.reset_account(prev_key.as_deref());
                } else if prev_key != new_key {
                    self.catalog.clear_cache();
                }
                return res;
            }
            "auth.logout" => {
                let prev_key = self.catalog.account_key();
                self.runtime.clear_streams();
                self.reports.clear();
                self.account.logout(false)?;
                self.catalog.reset_account(prev_key.as_deref());
                return Ok(json!({"signed_in": false}));
            }
            "link.resolve" => {
                let addr = params.get("url").and_then(Value::as_str).unwrap_or("");
                return Ok(link_target(addr));
            }
            "reporting.status" => {
                let mut st = self.reports.status();
                st["host_supports_events"] =
                    json!(self.playback_negotiated.load(Ordering::Relaxed));
                return Ok(st);
            }
            "playback.event" => {
                let Some(acct) = self.catalog.account_key() else {
                    return Ok(json!({"accepted": false, "discard": true}));
                };
                if params.get("kind").and_then(Value::as_str) == Some("started") {
                    self.catalog.invalidate_home_cache();
                }
                return self.reports.event(&acct, params);
            }
            "stream.read" => {
                let url = params.get("url").and_then(Value::as_str).unwrap_or("");
                let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
                let length = params.get("length").and_then(Value::as_u64).unwrap_or(0);
                return self.runtime.read_stream_relay(url, offset, length);
            }
            _ => {}
        }

        // Non-blocking background pre-warming during browsing (matching `pg-qbz`),
        // so the FairPlay worker and developer JWT are already hot before first play.
        if matches!(
            method,
            "home" | "page.get" | "library.list" | "search" | "album.get" | "artist.get" | "playlist.get"
        ) {
            self.warm_background();
        }

        // All remaining operations require a signed-in Apple Music session.
        self.ensure_session(spanish)?;
        match method {
            "home" => {
                let refresh = params
                    .get("refresh")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.catalog.home(&locale, self.reports.history(20), refresh)
            }
            "page.get" => self.catalog.page(
                params,
                &locale,
                self.reports.history(20),
                self.collection_pages.load(Ordering::Relaxed),
            ),
            "library.list" => self.catalog.library_list(params, spanish),
            "search" => self.catalog.search(params, &locale),
            "album.get" => self.catalog.album(params, spanish),
            "artist.get" => self.catalog.artist(params, spanish),
            "playlist.get" => self.catalog.playlist(params, spanish),
            "track.get" => self.catalog.track(params, spanish),
            "track.quality" => {
                let prefs = self.account.preferences();
                self.catalog.track_quality(params, &prefs, spanish)
            }
            "track.lyrics" => track_lyrics(&self.catalog, params, spanish),
            "track.resolve" => self.resolve_track(params, spanish),
            "favorites.set" => {
                let mut p = params.clone();
                if let Some(obj) = p.as_object_mut() {
                    obj.insert("action".into(), json!("favorite"));
                }
                self.playlists.action(&p, &locale)
            }
            "page.action" => self.playlists.action(params, &locale),
            _ => Err(RpcFault::unknown_method(method)),
        }
    }

    fn initialize(&self, params: &Value) -> RpcResult {
        if let Some(locale) = params.get("locale").and_then(Value::as_str) {
            *self.locale.lock().unwrap() = locale.to_owned();
            self.api.set_language(locale);
        }
        let net_enabled = params
            .pointer("/network/enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.api.set_network_enabled(net_enabled);

        let features = params.get("features").unwrap_or(&Value::Null);
        let subtabs = features.get("page_subtabs").and_then(Value::as_u64) == Some(1);
        let collections = features.get("collection_pages").and_then(Value::as_u64) == Some(1);
        let src_nav = features.get("source_navigation").and_then(Value::as_u64) == Some(1);
        let purpose = features.get("resolve_purpose").and_then(Value::as_u64) == Some(1);
        let playback = params.get("playback_events").and_then(Value::as_u64) == Some(1)
            || features.get("playback_events").and_then(Value::as_u64) == Some(1);

        self.catalog.set_subtabs(subtabs);
        self.collection_pages.store(collections, Ordering::Relaxed);
        self.resolve_purpose.store(purpose, Ordering::Relaxed);
        self.playback_negotiated.store(playback, Ordering::Relaxed);

        let spanish = is_spanish(&self.locale());
        if net_enabled {
            self.warm_background();
        }
        let mut caps = json!({
            "source_name": "Apple Music",
            "auth": "credentials",
            "settings": true,
            "home": true,
            "navigation": {
                "discover": "Apple Music",
                "library": if spanish { "Biblioteca" } else { "Library" }
            },
            "library": ["albums", "tracks", "artists", "playlists"],
            "pages": true,
            "genre_discovery": 1,
            "playlist_edit": true,
            "folder_edit": false,
            "track_quality": true,
            "search": true,
            "scene_search_limit": 1000,
            "resolve": true,
            "resolve_purpose": 1,
            "stream_read": 1,
            "favorites": true,
            "playback_events": 1,
            "track_lyrics": 1
        });
        if src_nav {
            let nav = source_navigation(spanish, collections);
            if !nav.is_empty() {
                caps["source_navigation"] = json!(nav);
            }
        }
        Ok(json!({
            "protocol": 1,
            "capabilities": caps
        }))
    }

    fn resolve_track(&self, params: &Value, spanish: bool) -> RpcResult {
        let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
        let (_, _, raw_id) = parse_ref(reference, Some("track"))
            .ok_or_else(|| RpcFault::invalid("Invalid Apple Music track reference."))?;
        let prefs = self.account.preferences();

        let (catalog_id, enhanced_hls, track_card) =
            match self.catalog.track_resolve_metadata(reference, spanish) {
                Ok(found) => found,
                Err(err) if err.message.contains("HTTP 404") => {
                    return Err(RpcFault::new(
                        -32000,
                        if spanish {
                            "Esta pista no esta disponible como audio en Apple Music."
                        } else {
                            "This track is not available as audio on Apple Music."
                        },
                    ));
                }
                Err(_) if raw_id.bytes().all(|b| b.is_ascii_digit()) => (
                    Some(raw_id.clone()),
                    None,
                    json!({"kind": "track", "ref": reference}),
                ),
                Err(err) => return Err(err),
            };

        let mut resolved = if let Some(adam_id) = catalog_id {
            self.runtime.resolve_stream(&adam_id, enhanced_hls, &prefs)?
        } else if raw_id.starts_with("i.") {
            // Unmatched personal iCloud Music Library upload: attempt webPlayback direct fallback.
            self.resolve_library_upload(&raw_id, spanish)?
        } else {
            return Err(RpcFault::invalid("Invalid Apple Music track reference."));
        };

        if let Some(acct) = self.catalog.account_key() {
            let ticket = self.reports.ticket(&acct, track_card);
            resolved["resolution_id"] = json!(ticket);
        }
        Ok(resolved)
    }

    fn resolve_library_upload(&self, lib_id: &str, spanish: bool) -> RpcResult {
        let raw = self
            .api
            .web_playback(lib_id)
            .map_err(|e| RpcFault::from_api(e, spanish))?;
        let songs = raw
            .get("songList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for song in &songs {
            for asset in song
                .get("assets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let url = asset
                    .get("URL")
                    .or_else(|| asset.get("url"))
                    .and_then(Value::as_str)
                    .filter(|u| u.starts_with("https://"));
                if let Some(direct_url) = url {
                    return Ok(json!({
                        "url": direct_url,
                        "delivery": "direct",
                        "preview": false,
                        "format": {"codec": "aac"},
                        "normalization": Value::Null
                    }));
                }
            }
        }
        Err(RpcFault::new(
            -32000,
            if spanish {
                "Esta cancion subida a tu biblioteca no tiene una transmision compatible disponible."
            } else {
                "This personal library upload does not have a playable stream available."
            },
        ))
    }

    /// Pre-warms the FairPlay worker (when installed and signed in) and the public
    /// MusicKit developer JWT asynchronously so first playback starts without cold-start delay.
    fn warm_background(&self) {
        self.runtime.warm_async();
    }

    pub fn close(&self) {
        self.reports.close();
        self.account.close();
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|e| format!("could not create directory {}: {e}", path.display()))
}

fn acquire_plugin_lock(data_dir: &Path) -> Result<File, String> {
    let lock_path = data_dir.join("plugin.lock");
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| format!("could not open {}: {e}", lock_path.display()))?;
    file.try_lock().map_err(|_| {
        "Another Apple Music (Lossless) plugin process already owns this account directory.".to_owned()
    })?;
    Ok(file)
}
