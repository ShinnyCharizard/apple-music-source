//! Apple Music catalog, discovery, genres, radio, search, artist/album/playlist
//! views, track quality, library folder tree, and SQLite-backed collection pages.

use crate::account::Preferences;
use crate::covers::PlaylistCovers;
use crate::fault::{RpcFault, RpcResult};
use crate::i18n::{is_spanish, tr};
use crate::links::link_target;
use crate::reporting::account_fingerprint;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use am_api::{ApiClient, ApiError};
use am_index::{
    IndexedItem, LibraryIndex, MembershipFilter, Order, Query, STALE_CURSOR_MSG,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::{form_urlencoded, Url};

const CACHE_MAX_ENTRIES: usize = 128;
const CACHE_MAX_BYTES: usize = 12 * 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(300);
const SYNC_FRESH_SECS: i64 = 600;
const SYNC_STEP_PAGES: usize = 2;
const SYNC_STEP_BUDGET: Duration = Duration::from_secs(4);
const MAX_PLAYLIST_TRACKS: usize = 1000;
const MAX_LIBRARY_ITEMS_PER_KIND: usize = 2000;

pub const ARTIST_VIEWS: &[(&str, &str, &str, &str)] = &[
    ("top-songs", "Top songs", "Canciones destacadas", "track"),
    ("featured-albums", "Essential albums", "Albumes esenciales", "album"),
    ("full-albums", "Albums", "Albumes", "album"),
    ("featured-playlists", "Playlists", "Playlists", "playlist"),
    ("singles", "Singles and EPs", "Sencillos y EPs", "album"),
    ("live-albums", "Live albums", "Albumes en vivo", "album"),
    ("compilation-albums", "Compilations", "Recopilaciones", "album"),
    ("appears-on-albums", "Appears on", "Aparece en", "album"),
    ("similar-artists", "Similar artists", "Artistas similares", "artist"),
    ("albums", "Discography", "Discografia", "album"),
];

pub const LIBRARY_VIEWS: &[(&str, &str, &str, &str)] = &[
    ("all", "All", "Todo", "stack2"),
    ("playlists", "Playlists", "Playlists", "playlist"),
    ("tracks", "Songs", "Canciones", "music"),
    ("albums", "Albums", "Albumes", "disc"),
    ("artists", "Artists", "Artistas", "user"),
    ("favorites", "Favorites", "Favoritos", "star"),
];

struct CacheEntry {
    value: Value,
    bytes: usize,
    expires: Instant,
}

struct ResponseCache {
    order: VecDeque<String>,
    entries: HashMap<String, CacheEntry>,
    total_bytes: usize,
}

impl ResponseCache {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
            total_bytes: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<Value> {
        let now = Instant::now();
        if let Some(entry) = self.entries.get(key) {
            if entry.expires > now {
                return Some(entry.value.clone());
            }
        }
        self.remove(key);
        None
    }

    fn insert(&mut self, key: String, value: Value) {
        let bytes = serde_json::to_vec(&value).map(|b| b.len()).unwrap_or(0);
        if bytes > CACHE_MAX_BYTES / 2 {
            return;
        }
        self.remove(&key);
        while self.entries.len() >= CACHE_MAX_ENTRIES
            || self.total_bytes.saturating_add(bytes) > CACHE_MAX_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
        self.total_bytes += bytes;
        self.order.push_back(key.clone());
        self.entries.insert(
            key,
            CacheEntry {
                value,
                bytes,
                expires: Instant::now() + CACHE_TTL,
            },
        );
    }

    fn remove(&mut self, key: &str) {
        if let Some(removed) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            self.order.retain(|k| k != key);
        }
    }

    fn clear(&mut self) {
        self.order.clear();
        self.entries.clear();
        self.total_bytes = 0;
    }
}

struct OpenedIndex {
    account_key: String,
    index: Arc<LibraryIndex>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SyncSection {
    Albums,
    Songs,
    Artists,
    Playlists,
}

impl SyncSection {
    const ALL: [Self; 4] = [Self::Albums, Self::Songs, Self::Artists, Self::Playlists];

    fn endpoint(self) -> &'static str {
        match self {
            Self::Albums => "albums",
            Self::Songs => "songs",
            Self::Artists => "artists",
            Self::Playlists => "playlists",
        }
    }

    fn item_kind(self) -> &'static str {
        match self {
            Self::Albums => "album",
            Self::Songs => "track",
            Self::Artists => "artist",
            Self::Playlists => "playlist",
        }
    }

    fn preferred_for_view(view: &str) -> Option<Self> {
        match view {
            "albums" => Some(Self::Albums),
            "tracks" => Some(Self::Songs),
            "artists" => Some(Self::Artists),
            "playlists" => Some(Self::Playlists),
            _ => None,
        }
    }
}

#[derive(Default)]
struct SectionProgress {
    offset: usize,
    done: bool,
}

struct LibrarySyncState {
    account_key: String,
    sections: HashMap<SyncSection, SectionProgress>,
    seq: i64,
    retry_after: Option<Instant>,
    last_error: Option<String>,
}

impl LibrarySyncState {
    fn reset(&mut self, account_key: &str) {
        self.account_key = account_key.to_owned();
        self.sections.clear();
        for s in SyncSection::ALL {
            self.sections.insert(s, SectionProgress::default());
        }
        self.seq = now_secs();
        self.retry_after = None;
        self.last_error = None;
    }

    fn is_complete(&self) -> bool {
        !self.sections.is_empty() && SyncSection::ALL.iter().all(|s| self.sections.get(s).is_some_and(|p| p.done))
    }

    fn next_section(&self, preferred: Option<SyncSection>) -> Option<SyncSection> {
        if let Some(p) = preferred
            && self.sections.get(&p).is_some_and(|st| !st.done)
        {
            return Some(p);
        }
        SyncSection::ALL
            .into_iter()
            .find(|s| self.sections.get(s).is_some_and(|st| !st.done))
    }
}

pub struct Catalog {
    api: Arc<ApiClient>,
    data_dir: PathBuf,
    cache: Mutex<ResponseCache>,
    in_flight: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    index: Mutex<Option<OpenedIndex>>,
    sync_lock: Mutex<()>,
    sync_state: Mutex<LibrarySyncState>,
    covers: Mutex<Option<(String, Arc<PlaylistCovers>)>>,
    subtabs: AtomicBool,
}

impl Catalog {
    pub fn new(api: Arc<ApiClient>, data_dir: PathBuf) -> Self {
        Self {
            api,
            data_dir,
            cache: Mutex::new(ResponseCache::new()),
            in_flight: Mutex::new(HashMap::new()),
            index: Mutex::new(None),
            sync_lock: Mutex::new(()),
            sync_state: Mutex::new(LibrarySyncState {
                account_key: String::new(),
                sections: HashMap::new(),
                seq: 0,
                retry_after: None,
                last_error: None,
            }),
            covers: Mutex::new(None),
            subtabs: AtomicBool::new(false),
        }
    }

    pub fn set_covers(&self, base_url: String, covers: Arc<PlaylistCovers>) {
        *self.covers.lock().unwrap() = Some((base_url, covers));
    }

    pub fn invalidate_playlist_cover(&self, playlist_id: &str) {
        if let Some((_, covers)) = self.covers.lock().unwrap().as_ref() {
            covers.invalidate(playlist_id);
        }
    }

    fn attach_playlist_cover(&self, item: &mut Value) {
        if item.get("kind").and_then(Value::as_str) != Some("playlist") {
            return;
        }
        if !item
            .get("image")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        {
            return;
        }
        let Some((base, _)) = self.covers.lock().unwrap().as_ref().cloned() else {
            return;
        };
        let Some(reference) = item.get("ref").and_then(Value::as_str) else {
            return;
        };
        let Some((_, sf, id)) = parse_ref(reference, Some("playlist")) else {
            return;
        };
        if let Some(obj) = item.as_object_mut() {
            obj.insert("image".into(), json!(format!("{base}/{sf}/{id}.jpg")));
        }
    }

    fn attach_playlist_covers(&self, items: &mut [Value]) {
        for item in items {
            self.attach_playlist_cover(item);
        }
    }

    fn attach_shelf_playlist_covers(&self, shelves: &mut [Value]) {
        for s in shelves {
            if let Some(items) = s.get_mut("items").and_then(Value::as_array_mut) {
                self.attach_playlist_covers(items);
            }
        }
    }

    pub fn api(&self) -> &Arc<ApiClient> {
        &self.api
    }

    pub fn set_subtabs(&self, enabled: bool) {
        self.subtabs.store(enabled, Ordering::Relaxed);
    }

    pub fn subtabs(&self) -> bool {
        self.subtabs.load(Ordering::Relaxed)
    }

    pub fn clear_cache(&self) {
        self.cache.lock().unwrap().clear();
    }

    /// Invalidates only personal home recommendations without wiping cached library,
    /// genres, playlists, or album pages (preventing rate-limit bursts on playback).
    pub fn invalidate_home_cache(&self) {
        let mut c = self.cache.lock().unwrap();
        let keys: Vec<String> = c
            .entries
            .keys()
            .filter(|k| k.starts_with("/v1/me/recommendations"))
            .cloned()
            .collect();
        for k in keys {
            c.remove(&k);
        }
    }

    pub fn reset_account(&self, previous_account_key: Option<&str>) {
        self.clear_cache();
        if let Some((_, covers)) = self.covers.lock().unwrap().as_ref() {
            covers.clear();
        }
        *self.index.lock().unwrap() = None;
        {
            let mut st = self.sync_state.lock().unwrap();
            st.account_key.clear();
            st.sections.clear();
            st.retry_after = None;
            st.last_error = None;
        }
        if let Some(key) = previous_account_key {
            LibraryIndex::remove(&self.data_dir, key);
        }
    }

    pub fn account_key(&self) -> Option<String> {
        let tok = self.api.media_user_token();
        if tok.is_empty() {
            None
        } else {
            Some(account_fingerprint(&tok)[..16].to_owned())
        }
    }

    pub fn storefront(&self, spanish: bool) -> Result<String, RpcFault> {
        let existing = self.api.storefront();
        if !existing.is_empty() {
            return Ok(existing);
        }
        self.api
            .verify_storefront()
            .map_err(|e| RpcFault::from_api(e, spanish))
    }

    fn cached_get(
        &self,
        path: &str,
        require_user: bool,
        refresh: bool,
        spanish: bool,
    ) -> Result<Value, RpcFault> {
        if !refresh {
            if let Some(hit) = self.cache.lock().unwrap().get(path) {
                return Ok(hit);
            }
        }
        // Single-flight per path: concurrent identical requests coalesce into one upstream call.
        let gate = {
            let mut map = self.in_flight.lock().unwrap();
            if map.len() > 256 {
                map.retain(|_, v| Arc::strong_count(v) > 1);
            }
            map.entry(path.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _single_flight = gate.lock().unwrap_or_else(|p| p.into_inner());
        if !refresh {
            if let Some(hit) = self.cache.lock().unwrap().get(path) {
                return Ok(hit);
            }
        }
        let val = self
            .api
            .request_json("GET", path, None, require_user)
            .map_err(|e| RpcFault::from_api(e, spanish))?;
        self.cache
            .lock()
            .unwrap()
            .insert(path.to_owned(), val.clone());
        Ok(val)
    }

    /// Updates local SQLite index flags immediately after a favorite/library write.
    pub fn reflect_flag_change(
        &self,
        reference: &str,
        favorite: Option<bool>,
        in_library: Option<bool>,
    ) {
        if let Ok(idx) = self.open_index() {
            let _ = idx.update_flags(reference, favorite, in_library);
        }
    }

    fn open_index(&self) -> Result<Arc<LibraryIndex>, RpcFault> {
        let Some(key) = self.account_key() else {
            return Err(RpcFault::unauthorized("Sign in to Apple Music first."));
        };
        let mut guard = self.index.lock().unwrap();
        if let Some(opened) = guard.as_ref()
            && opened.account_key == key
        {
            return Ok(opened.index.clone());
        }
        let idx = Arc::new(
            LibraryIndex::open(&self.data_dir, &key).map_err(|e| RpcFault::new(-32000, e))?,
        );
        *guard = Some(OpenedIndex {
            account_key: key,
            index: idx.clone(),
        });
        Ok(idx)
    }

    // -----------------------------------------------------------------------
    // Home & Discovery

    pub fn home(&self, locale: &str, history: Vec<Value>, refresh: bool) -> RpcResult {
        self.discover_home(locale, &[], history, refresh)
    }

    pub fn page(
        &self,
        params: &Value,
        locale: &str,
        history: Vec<Value>,
        collection_pages: bool,
    ) -> RpcResult {
        let reference = params
            .get("ref")
            .and_then(Value::as_str)
            .unwrap_or("discover:home");
        let refresh = params
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if refresh {
            self.clear_cache();
        }
        if reference == "genre-discovery" {
            return self.genre_discovery(params, locale, refresh);
        }
        if reference.starts_with("library:") {
            return self.collection_page(params, locale, collection_pages, refresh);
        }
        if reference == "discover:home" {
            return self.discover_home(locale, &[], history, refresh);
        }
        if let Some(genres_csv) = reference.strip_prefix("discover:home:") {
            let ids: Vec<String> = genres_csv
                .split(',')
                .filter(|s| !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit()))
                .map(str::to_owned)
                .collect();
            return self.discover_home(locale, &ids, history, refresh);
        }
        if reference == "discover:browse" {
            return self.discover_browse(locale, refresh);
        }
        if reference == "discover:radio" {
            return self.discover_radio(locale, refresh);
        }
        if reference == "discover:genres" {
            return self.discover_genres(locale, refresh);
        }
        if let Some(next_path) = reference.strip_prefix("web-page:") {
            return self.web_page_continuation(next_path, locale);
        }
        if reference.starts_with("artist:") {
            return self.artist_page(reference, locale, refresh);
        }
        if reference.starts_with("album:") {
            return self.album_page(reference, locale, refresh);
        }
        Err(RpcFault::invalid("Unknown Apple Music page reference."))
    }

    fn discover_tabs(&self, locale: &str, active: &str) -> Vec<Value> {
        let items = [
            ("home", tr(locale, "Home", "Inicio"), "discover:home"),
            ("browse", tr(locale, "Browse", "Explorar"), "discover:browse"),
            ("radio", tr(locale, "Radio", "Radio"), "discover:radio"),
            ("genres", tr(locale, "Genres", "Generos"), "discover:genres"),
        ];
        items
            .into_iter()
            .map(|(id, title, r)| {
                json!({
                    "title": title,
                    "ref": r,
                    "active": id == active
                })
            })
            .collect()
    }

    fn discover_home(
        &self,
        locale: &str,
        selected_genres: &[String],
        history: Vec<Value>,
        refresh: bool,
    ) -> RpcResult {
        let spanish = is_spanish(locale);
        let sf = self.storefront(spanish)?;
        let genres = self.fetch_genres(&sf, refresh);

        if !selected_genres.is_empty() {
            return self.genre_filtered_home(&sf, selected_genres, &genres, locale, refresh);
        }

        let mut shelves: Vec<Value> = Vec::new();
        if !history.is_empty() {
            shelves.push(shelf(
                "recent-history",
                tr(locale, "Recently played", "Escuchado recientemente"),
                "track",
                history,
                None,
            ));
        }

        let rec_path = "/v1/me/recommendations?limit=20&types=albums,playlists,songs,stations,library-albums,library-playlists";
        match self.cached_get(rec_path, true, refresh, spanish) {
            Ok(feed) => {
                let mut seen = HashSet::new();
                let mut queue: VecDeque<Value> = feed
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into();
                while let Some(row) = queue.pop_front() {
                    if seen.len() >= 80 {
                        break;
                    }
                    let id = row.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                    if !id.is_empty() && !seen.insert(id.clone()) {
                        continue;
                    }
                    if let Some(nested) = row.pointer("/relationships/recommendations/data").and_then(Value::as_array) {
                        for child in nested {
                            queue.push_back(child.clone());
                        }
                    }
                    let contents = row
                        .pointer("/relationships/contents/data")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for child in &contents {
                        if child.get("type").and_then(Value::as_str) == Some("personal-recommendation") {
                            queue.push_back(child.clone());
                        }
                    }
                    let items = normalize_mixed_items(&contents, &sf);
                    if items.is_empty() {
                        continue;
                    }
                    let title = row
                        .pointer("/attributes/title/stringForDisplay")
                        .or_else(|| row.pointer("/attributes/title"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| tr(locale, "For you", "Para ti"));
                    let kind = items[0]
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("album")
                        .to_owned();
                    let more = row
                        .pointer("/relationships/contents/next")
                        .and_then(Value::as_str)
                        .filter(|s| s.starts_with("/v1/"))
                        .map(|s| format!("web-page:{s}"));
                    let shelf_id = if id.is_empty() {
                        format!("rec-{}", shelves.len())
                    } else {
                        format!("rec-{id}")
                    };
                    shelves.push(shelf(&shelf_id, title, &kind, items, more));
                }
            }
            Err(err) => {
                shelves.push(json!({
                    "id": "personal-error",
                    "title": tr(locale, "For you", "Para ti"),
                    "kind": "album",
                    "items": [],
                    "error": err.message
                }));
            }
        }

        if let Ok(pl) = self.library_playlists(&sf, 0, 30, false, spanish)
            && let Some(items) = pl.get("items").and_then(Value::as_array)
            && !items.is_empty()
        {
            shelves.push(shelf(
                "library-playlists",
                tr(locale, "Your playlists", "Tus playlists"),
                "playlist",
                items.clone(),
                None,
            ));
        }

        self.attach_shelf_playlist_covers(&mut shelves);

        Ok(json!({
            "title": "Apple Music",
            "personal": true,
            "tab": "home",
            "tabs": self.discover_tabs(locale, "home"),
            "genres": genres,
            "shelves": shelves
        }))
    }

    fn discover_browse(&self, locale: &str, refresh: bool) -> RpcResult {
        let spanish = is_spanish(locale);
        let sf = self.storefront(spanish)?;
        let mut shelves = Vec::new();

        // Editorial groupings (optional; fall back smoothly to charts if unavailable).
        if let Ok(groupings) = self.cached_get(
            &format!("/v1/editorial/{sf}/groupings?platform=web&limit=10"),
            false,
            refresh,
            spanish,
        ) {
            if let Some(tabs) = groupings.pointer("/data/0/relationships/tabs/data").and_then(Value::as_array) {
                for (i, tab) in tabs.iter().take(6).enumerate() {
                    let children = tab
                        .pointer("/relationships/children/data")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let items = normalize_mixed_items(&children, &sf);
                    if items.is_empty() {
                        continue;
                    }
                    let title = tab
                        .pointer("/attributes/name")
                        .and_then(Value::as_str)
                        .unwrap_or("Browse");
                    let kind = items[0]
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("album")
                        .to_owned();
                    shelves.push(shelf(&format!("editorial-{i}"), title, &kind, items, None));
                }
            }
        }

        // Top charts (albums, songs, playlists).
        if let Ok(charts) = self.cached_get(
            &format!("/v1/catalog/{sf}/charts?types=albums,songs,playlists&limit=25"),
            false,
            refresh,
            spanish,
        ) {
            append_chart_shelves(&charts, &sf, None, &mut shelves);
        }

        Ok(json!({
            "title": tr(locale, "Browse", "Explorar"),
            "tab": "browse",
            "tabs": self.discover_tabs(locale, "browse"),
            "shelves": shelves
        }))
    }

    fn discover_radio(&self, locale: &str, refresh: bool) -> RpcResult {
        let spanish = is_spanish(locale);
        let sf = self.storefront(spanish)?;
        let mut shelves = Vec::new();

        if let Ok(recent) = self.cached_get("/v1/me/recent/radio-stations?limit=25", true, refresh, spanish) {
            let items: Vec<Value> = recent
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|row| card(row, "station", &sf))
                .collect();
            if !items.is_empty() {
                shelves.push(shelf(
                    "recent-stations",
                    tr(locale, "Recently played stations", "Estaciones recientes"),
                    "station",
                    items,
                    None,
                ));
            }
        }

        if let Ok(live) = self.cached_get(
            &format!("/v1/catalog/{sf}/stations?filter[featured]=apple-music-live-radio"),
            false,
            refresh,
            spanish,
        ) {
            let items: Vec<Value> = live
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|row| card(row, "station", &sf))
                .collect();
            if !items.is_empty() {
                shelves.push(shelf(
                    "live-radio",
                    tr(locale, "Apple Music Radio", "Radio de Apple Music"),
                    "station",
                    items,
                    None,
                ));
            }
        }

        Ok(json!({
            "title": tr(locale, "Radio", "Radio"),
            "tab": "radio",
            "tabs": self.discover_tabs(locale, "radio"),
            "shelves": shelves
        }))
    }

    fn discover_genres(&self, locale: &str, refresh: bool) -> RpcResult {
        let spanish = is_spanish(locale);
        let sf = self.storefront(spanish)?;
        let genres = self.fetch_genres(&sf, refresh);
        let links: Vec<Value> = genres
            .iter()
            .filter_map(|g| {
                let id = g.get("id").and_then(Value::as_str)?;
                let name = g.get("name").and_then(Value::as_str)?;
                Some(json!({
                    "title": name,
                    "ref": format!("discover:home:{id}")
                }))
            })
            .collect();

        let mut shelves = Vec::new();
        if let Ok(charts) = self.cached_get(
            &format!("/v1/catalog/{sf}/charts?types=albums,songs&limit=25"),
            false,
            refresh,
            spanish,
        ) {
            append_chart_shelves(&charts, &sf, None, &mut shelves);
        }

        let mut doc = json!({
            "title": tr(locale, "Genres", "Generos"),
            "tab": "genres",
            "tabs": self.discover_tabs(locale, "genres"),
            "genres": genres,
            "shelves": shelves
        });
        if self.subtabs() && !links.is_empty() {
            doc["subtabs"] = Value::Array(links);
        } else if !links.is_empty() {
            if let Some(tabs) = doc.get_mut("tabs").and_then(Value::as_array_mut) {
                tabs.extend(links);
            }
        }
        Ok(doc)
    }

    fn fetch_genres(&self, sf: &str, refresh: bool) -> Vec<Value> {
        let Ok(raw) = self.cached_get(
            &format!("/v1/catalog/{sf}/genres?limit=100"),
            false,
            refresh,
            false,
        ) else {
            return Vec::new();
        };
        raw.get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let id = row.get("id").and_then(Value::as_str)?;
                let name = row.pointer("/attributes/name").and_then(Value::as_str)?;
                if !id.is_empty() && id.len() <= 10 && id.bytes().all(|b| b.is_ascii_digit()) {
                    Some(json!({"id": id, "name": name}))
                } else {
                    None
                }
            })
            .collect()
    }

    fn genre_filtered_home(
        &self,
        sf: &str,
        selected: &[String],
        genres: &[Value],
        locale: &str,
        refresh: bool,
    ) -> RpcResult {
        let spanish = is_spanish(locale);
        let names: HashMap<&str, &str> = genres
            .iter()
            .filter_map(|g| Some((g.get("id")?.as_str()?, g.get("name")?.as_str()?)))
            .collect();
        let mut shelves = Vec::new();
        for genre_id in selected.iter().take(5) {
            let path = format!("/v1/catalog/{sf}/charts?types=songs,albums&genre={genre_id}&limit=25");
            if let Ok(charts) = self.cached_get(&path, false, refresh, spanish) {
                let prefix = names.get(genre_id.as_str()).copied().unwrap_or(genre_id.as_str());
                append_chart_shelves(&charts, sf, Some(prefix), &mut shelves);
            }
        }
        Ok(json!({
            "title": "Apple Music",
            "tab": "home",
            "tabs": self.discover_tabs(locale, "home"),
            "genres": genres,
            "genre_filter": selected.join(","),
            "shelves": shelves
        }))
    }

    fn genre_discovery(&self, params: &Value, locale: &str, refresh: bool) -> RpcResult {
        let spanish = is_spanish(locale);
        let raw_name = params
            .pointer("/filters/genre")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or_else(|| RpcFault::invalid("Invalid genre name."))?;
        let needle = raw_name.to_lowercase();
        let sf = self.storefront(spanish)?;
        let genres = self.fetch_genres(&sf, refresh);
        let Some(genre_id) = genres.iter().find_map(|g| {
            let name = g.get("name")?.as_str()?.trim().to_lowercase();
            if name == needle {
                g.get("id")?.as_str().map(str::to_owned)
            } else {
                None
            }
        }) else {
            return Ok(json!({"shelves": []}));
        };
        let charts = self.cached_get(
            &format!("/v1/catalog/{sf}/charts?types=albums&genre={genre_id}&limit=50"),
            false,
            refresh,
            spanish,
        )?;
        let mut albums = Vec::new();
        let mut artists = Vec::new();
        let mut seen_artists = HashSet::new();
        for group in charts
            .pointer("/results/albums")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            for row in group
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(alb) = card(row, "album", &sf) {
                    if let Some(a_ref) = alb.get("artist_ref").and_then(Value::as_str)
                        && seen_artists.insert(a_ref.to_owned())
                        && let Some(a_name) = alb.get("artist").and_then(Value::as_str)
                        && !a_name.is_empty()
                    {
                        artists.push(json!({
                            "kind": "artist",
                            "ref": a_ref,
                            "title": a_name,
                            "image": alb.get("image").cloned().unwrap_or(json!(""))
                        }));
                    }
                    albums.push(alb);
                }
            }
        }
        Ok(json!({
            "shelves": [
                {
                    "id": "new_releases",
                    "title": tr(locale, "New releases", "Nuevos lanzamientos"),
                    "kind": "album",
                    "items": albums.into_iter().take(60).collect::<Vec<_>>()
                },
                {
                    "id": "artists",
                    "title": tr(locale, "Artists", "Artistas"),
                    "kind": "artist",
                    "items": artists.into_iter().take(60).collect::<Vec<_>>()
                }
            ]
        }))
    }

    fn web_page_continuation(&self, path: &str, locale: &str) -> RpcResult {
        let spanish = is_spanish(locale);
        if !path.starts_with("/v1/") || path.contains("..") || path.len() > 1024 {
            return Err(RpcFault::invalid("Invalid continuation path."));
        }
        let sf = self.storefront(spanish)?;
        let raw = self.cached_get(path, true, false, spanish)?;
        let rows = raw
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let items = normalize_mixed_items(&rows, &sf);
        let next = raw
            .get("next")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("/v1/"))
            .map(|s| format!("web-page:{s}"));
        Ok(json!({
            "items": items,
            "next": next
        }))
    }

    // -----------------------------------------------------------------------
    // Search

    pub fn search(&self, params: &Value, locale: &str) -> RpcResult {
        let spanish = is_spanish(locale);
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return Ok(json!({"albums": [], "artists": [], "tracks": [], "playlists": []}));
        }
        if text.len() > 1024 {
            return Err(RpcFault::invalid("Search text is too long."));
        }
        let sf = self.storefront(spanish)?;

        // Direct link or canonical reference lookup.
        let target = link_target(&text);
        if let Some(target_ref) = target.get("ref").and_then(Value::as_str)
            && let Some(target_kind) = target.get("kind").and_then(Value::as_str)
        {
            return self.search_single_ref(target_kind, target_ref, locale);
        }
        if let Some((kind, _, _)) = parse_ref(&text, None) {
            return self.search_single_ref(&kind, &text, locale);
        }

        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(25)
            .clamp(1, 25);
        let offset = params
            .get("offset")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(1000);
        let encoded_term: String = form_urlencoded::byte_serialize(text.as_bytes()).collect();
        let path = format!(
            "/v1/catalog/{sf}/search?term={encoded_term}&types=songs,albums,artists,playlists&limit={limit}&offset={offset}&include[songs]=albums,artists&include[albums]=artists"
        );
        let raw = self.cached_get(&path, false, false, spanish)?;
        let results = raw.get("results").unwrap_or(&Value::Null);

        let mut tracks = map_section(results.pointer("/songs/data"), "track", &sf);
        let mut albums = map_section(results.pointer("/albums/data"), "album", &sf);
        let artists = map_section(results.pointer("/artists/data"), "artist", &sf);
        let mut playlists = map_section(results.pointer("/playlists/data"), "playlist", &sf);
        self.attach_playlist_covers(&mut playlists);

        if params.get("hi_res").and_then(Value::as_bool) == Some(true) {
            tracks.retain(|item| has_trait(item, "hi-res-lossless"));
            albums.retain(|item| has_trait(item, "hi-res-lossless"));
        } else if params.get("lossless").and_then(Value::as_bool) == Some(true) {
            tracks.retain(|item| has_trait(item, "lossless") || has_trait(item, "hi-res-lossless"));
            albums.retain(|item| has_trait(item, "lossless") || has_trait(item, "hi-res-lossless"));
        }

        Ok(json!({
            "tracks": tracks,
            "albums": albums,
            "artists": artists,
            "playlists": playlists
        }))
    }

    fn search_single_ref(&self, kind: &str, reference: &str, locale: &str) -> RpcResult {
        let spanish = is_spanish(locale);
        let mut out = json!({"albums": [], "artists": [], "tracks": [], "playlists": []});
        match kind {
            "track" => {
                if let Ok(doc) = self.track(&json!({"ref": reference}), spanish)
                    && !doc["track"].is_null()
                {
                    out["tracks"] = json!([doc["track"]]);
                }
            }
            "album" => {
                if let Ok(doc) = self.album(&json!({"ref": reference}), spanish)
                    && !doc["album"].is_null()
                {
                    out["albums"] = json!([doc["album"]]);
                }
            }
            "artist" => {
                if let Ok(doc) = self.artist(&json!({"ref": reference}), spanish)
                    && !doc["artist"].is_null()
                {
                    out["artists"] = json!([doc["artist"]]);
                }
            }
            "playlist" => {
                if let Ok(doc) = self.playlist(&json!({"ref": reference}), spanish)
                    && !doc["playlist"].is_null()
                {
                    out["playlists"] = json!([doc["playlist"]]);
                }
            }
            _ => {}
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Entities: track, album, artist, playlist

    pub fn track(&self, params: &Value, spanish: bool) -> RpcResult {
        let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
        let (_, sf, id) = parse_ref(reference, Some("track"))
            .ok_or_else(|| RpcFault::invalid("Invalid Apple Music track reference."))?;
        let (path, require_user) = if id.starts_with("i.") {
            (format!("/v1/me/library/songs/{id}?include=catalog,albums,artists"), true)
        } else {
            (format!("/v1/catalog/{sf}/songs/{id}?include=albums,artists&extend=extendedAssetUrls"), false)
        };
        let raw = self.cached_get(&path, require_user, false, spanish)?;
        let Some(row) = raw.pointer("/data/0") else {
            return Err(RpcFault::new(-32000, "Track not found in Apple Music."));
        };
        let Some(item) = card(row, "track", &sf) else {
            return Err(RpcFault::new(-32000, "Could not parse track metadata."));
        };
        Ok(json!({"track": item}))
    }

    /// Extracts optional `enhancedHls` URL and normalized track card for `track.resolve`.
    pub fn track_resolve_metadata(
        &self,
        reference: &str,
        spanish: bool,
    ) -> Result<(Option<String>, Option<String>, Value), RpcFault> {
        let (_, sf, id) = parse_ref(reference, Some("track"))
            .ok_or_else(|| RpcFault::invalid("Invalid Apple Music track reference."))?;
        if id.starts_with("i.") {
            let path = format!("/v1/me/library/songs/{id}?include=catalog");
            let raw = self.cached_get(&path, true, false, spanish)?;
            let row = raw
                .pointer("/data/0")
                .ok_or_else(|| RpcFault::new(-32000, "Library track not found."))?;
            let catalog_id = row
                .pointer("/relationships/catalog/data/0/id")
                .or_else(|| row.pointer("/attributes/playParams/catalogId"))
                .and_then(Value::as_str)
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .map(str::to_owned);
            let card_val = card(row, "track", &sf).unwrap_or_else(|| json!({"kind": "track", "ref": reference}));
            if let Some(cid) = catalog_id {
                let (_, hls, cat_card) =
                    self.track_resolve_metadata(&format!("track:{sf}:{cid}"), spanish)?;
                return Ok((Some(cid), hls, cat_card));
            }
            return Ok((None, None, card_val));
        }

        let path = format!("/v1/catalog/{sf}/songs/{id}?include=albums,artists&extend=extendedAssetUrls");
        let raw = self.cached_get(&path, false, false, spanish)?;
        let Some(row) = raw.pointer("/data/0") else {
            return Ok((Some(id), None, json!({"kind": "track", "ref": reference})));
        };
        let enhanced_hls = row
            .pointer("/attributes/extendedAssetUrls/enhancedHls")
            .and_then(Value::as_str)
            .filter(|u| u.starts_with("https://"))
            .map(str::to_owned);
        let item = card(row, "track", &sf)
            .unwrap_or_else(|| json!({"kind": "track", "ref": reference}));
        Ok((Some(id), enhanced_hls, item))
    }

    pub fn track_quality(&self, params: &Value, prefs: &Preferences, spanish: bool) -> RpcResult {
        let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
        let doc = self.track(params, spanish)?;
        let track = &doc["track"];
        let traits = track
            .get("audio_traits")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let has = |t: &str| traits.iter().any(|v| v.as_str() == Some(t));
        // Honest quality declaration without inventing bit depths for AAC or E-AC-3.
        let quality = if prefs.prefer_atmos && (has("atmos") || has("spatial")) {
            json!({"codec": "eac3", "tier": "atmos"})
        } else if prefs.quality == "hires" && has("hi-res-lossless") {
            json!({"codec": "alac", "tier": "hi_res"})
        } else if matches!(prefs.quality.as_str(), "hires" | "lossless")
            && (has("lossless") || has("hi-res-lossless"))
        {
            json!({"codec": "alac", "tier": "lossless"})
        } else {
            json!({"codec": "aac"})
        };
        Ok(json!({
            "ref": reference,
            "quality": quality
        }))
    }

    pub fn album(&self, params: &Value, spanish: bool) -> RpcResult {
        let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
        let (_, sf, id) = parse_ref(reference, Some("album"))
            .ok_or_else(|| RpcFault::invalid("Invalid Apple Music album reference."))?;
        let is_lib = id.starts_with("l.");
        let path = if is_lib {
            format!("/v1/me/library/albums/{id}?include=tracks,catalog")
        } else {
            format!("/v1/catalog/{sf}/albums/{id}?include=tracks,artists")
        };
        let raw = match self.cached_get(&path, is_lib, false, spanish) {
            Ok(v) => v,
            Err(err) if err.message.contains("HTTP 404") => {
                return Ok(json!({"availability": "unavailable", "tracks": []}));
            }
            Err(err) => return Err(err),
        };
        let Some(row) = raw.pointer("/data/0") else {
            return Ok(json!({"availability": "unavailable", "tracks": []}));
        };
        let Some(mut album_card) = card(row, "album", &sf) else {
            return Ok(json!({"availability": "unavailable", "tracks": []}));
        };
        let catalog_row = if is_lib {
            row.pointer("/relationships/catalog/data/0")
        } else {
            Some(row)
        };
        if let Some(cat) = catalog_row
            && let Some(obj) = album_card.as_object_mut()
        {
            if obj.get("label").is_none()
                && let Some(lbl) = cat
                    .pointer("/attributes/recordLabel")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                obj.insert("label".into(), json!(lbl));
            }
            if obj.get("copyright").is_none()
                && let Some(cp) = cat
                    .pointer("/attributes/copyright")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                obj.insert("copyright".into(), json!(cp));
            }
        }

        // Detect classical albums via Apple's `classicalUrl` (or classical genre + catalog ID)
        // and opportunistically enrich with Apple Music Classical work/movement/composer metadata.
        let classical_overlay = self.classical_album_overlay(&sf, &id, row, catalog_row, spanish);

        let mut tracks = Vec::new();
        for t in row
            .pointer("/relationships/tracks/data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(mut tc) = card(t, "track", &sf) {
                let catalog_song_id = extract_catalog_song_id(t);
                if let Some(obj) = tc.as_object_mut() {
                    obj.insert("album_ref".into(), json!(reference));
                    obj.insert("album".into(), album_card["title"].clone());
                    if let Some(aref) = album_card.get("artist_ref") {
                        obj.entry("artist_ref".to_owned()).or_insert_with(|| aref.clone());
                    }
                    if obj.get("image").and_then(Value::as_str).unwrap_or("").is_empty() {
                        obj.insert("image".into(), album_card["image"].clone());
                    }
                    if let Some(ref overlay) = classical_overlay
                        && let Some(ref cid) = catalog_song_id
                        && let Some(ct) = overlay.tracks.get(cid)
                    {
                        apply_classical_track_overlay(obj, ct);
                    }
                }
                tracks.push(tc);
            }
        }
        if let Some(ref overlay) = classical_overlay {
            apply_classical_album_overlay(&mut album_card, overlay);
        }
        let total = tracks.len();
        Ok(json!({
            "album": album_card,
            "tracks": tracks,
            "total": total
        }))
    }

    fn classical_album_overlay(
        &self,
        sf: &str,
        id: &str,
        row: &Value,
        catalog_row: Option<&Value>,
        spanish: bool,
    ) -> Option<ClassicalAlbumOverlay> {
        let classical_url = catalog_row
            .and_then(|r| r.pointer("/attributes/classicalUrl"))
            .or_else(|| row.pointer("/attributes/classicalUrl"))
            .and_then(Value::as_str);

        let (classical_sf, catalog_id) = if let Some(url) = classical_url
            && let Some(parsed) = parse_classical_url(url)
        {
            parsed
        } else {
            let cid = if id.bytes().all(|b| b.is_ascii_digit()) {
                id.to_owned()
            } else {
                catalog_row
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))?
                    .to_owned()
            };
            let has_classical_genre = [Some(row), catalog_row]
                .into_iter()
                .flatten()
                .filter_map(|r| r.pointer("/attributes/genreNames").and_then(Value::as_array))
                .flatten()
                .filter_map(Value::as_str)
                .any(is_classical_genre);
            if !has_classical_genre {
                return None;
            }
            (sf.to_owned(), cid)
        };

        let locale = if spanish { "es-MX" } else { "en-US" };
        let cache_key = format!("classical:album:{classical_sf}:{catalog_id}:{locale}");
        let raw = if let Some(hit) = self.cache.lock().unwrap().get(&cache_key) {
            hit
        } else {
            let fetched = self
                .api
                .classical_album(&classical_sf, &catalog_id, Some(locale))
                .ok()?;
            self.cache
                .lock()
                .unwrap()
                .insert(cache_key, fetched.clone());
            fetched
        };
        let overlay = parse_classical_album(&raw, sf);
        (!overlay.tracks.is_empty()).then_some(overlay)
    }

    fn album_page(&self, reference: &str, locale: &str, refresh: bool) -> RpcResult {
        let spanish = is_spanish(locale);
        let (_, sf, id) = parse_ref(reference, Some("album"))
            .ok_or_else(|| RpcFault::invalid("Invalid Apple Music album reference."))?;
        let base = self.album(&json!({"ref": reference}), spanish)?;
        if base.get("availability").and_then(Value::as_str) == Some("unavailable") {
            return Ok(base);
        }
        let mut album = base["album"].clone();
        let mut shelves = Vec::new();
        if !id.starts_with("l.") {
            let path = format!(
                "/v1/catalog/{sf}/albums/{id}?views=related-albums,other-versions&include=artists"
            );
            if let Ok(extra) = self.cached_get(&path, false, refresh, spanish) {
                if let Some(views) = extra.pointer("/data/0/views") {
                    for (view_key, en, es) in [
                        ("other-versions", "Other versions", "Otras versiones"),
                        ("related-albums", "You might also like", "Tambien te puede gustar"),
                    ] {
                        let rows = map_section(views.pointer(&format!("/{view_key}/data")), "album", &sf);
                        if !rows.is_empty() {
                            shelves.push(shelf(view_key, tr(locale, en, es), "album", rows, None));
                        }
                    }
                }
            }
        }
        album["shelves"] = Value::Array(shelves);
        Ok(album)
    }

    pub fn artist(&self, params: &Value, spanish: bool) -> RpcResult {
        let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
        let (_, sf, id) = parse_ref(reference, Some("artist"))
            .ok_or_else(|| RpcFault::invalid("Invalid Apple Music artist reference."))?;
        let cid = self.resolve_artist_id(&sf, &id, spanish)?;
        let raw = self.cached_get(
            &format!("/v1/catalog/{sf}/artists/{cid}?include=albums"),
            false,
            false,
            spanish,
        )?;
        let Some(row) = raw.pointer("/data/0") else {
            return Ok(json!({"availability": "unavailable", "albums": []}));
        };
        let artist_card = card(row, "artist", &sf)
            .ok_or_else(|| RpcFault::new(-32000, "Could not parse artist."))?;
        let albums = map_section(row.pointer("/relationships/albums/data"), "album", &sf);
        Ok(json!({
            "artist": artist_card,
            "albums": albums
        }))
    }

    fn artist_page(&self, reference: &str, locale: &str, refresh: bool) -> RpcResult {
        let spanish = is_spanish(locale);
        let parts: Vec<&str> = reference.split(':').collect();
        if parts.len() != 3 && parts.len() != 5 {
            return Err(RpcFault::invalid("Invalid artist page reference."));
        }
        let base_ref = format!("{}:{}:{}", parts[0], parts[1], parts[2]);
        let (_, sf, id) = parse_ref(&base_ref, Some("artist"))
            .ok_or_else(|| RpcFault::invalid("Invalid artist reference."))?;
        let cid = self.resolve_artist_id(&sf, &id, spanish)?;
        let canon_ref = format!("artist:{sf}:{cid}");

        if parts.len() == 5 {
            let view = parts[3];
            let offset: usize = parts[4]
                .parse()
                .map_err(|_| RpcFault::invalid("Invalid artist offset."))?;
            let Some((_, en, es, kind)) = ARTIST_VIEWS.iter().find(|(v, _, _, _)| *v == view) else {
                return Err(RpcFault::invalid("Unknown artist view."));
            };
            let path = if view == "albums" {
                format!("/v1/catalog/{sf}/artists/{cid}/albums?limit=100&offset={offset}")
            } else {
                format!("/v1/catalog/{sf}/artists/{cid}/view/{view}?limit=100&offset={offset}")
            };
            let raw = self.cached_get(&path, false, refresh, spanish)?;
            let mut items = map_section(raw.get("data"), kind, &sf);
            for it in &mut items {
                if matches!(*kind, "track" | "album")
                    && let Some(obj) = it.as_object_mut()
                {
                    obj.entry("artist_ref".to_owned()).or_insert_with(|| json!(canon_ref));
                }
            }
            let after = offset + items.len();
            let next = (raw.get("next").and_then(Value::as_str).is_some() && !items.is_empty() && after <= 10000)
                .then(|| format!("{canon_ref}:{view}:{after}"));
            return Ok(json!({
                "title": tr(locale, en, es),
                "items": items,
                "next": next
            }));
        }

        let view_list = "top-songs,featured-albums,full-albums,featured-playlists,singles,live-albums,compilation-albums,appears-on-albums,similar-artists";
        let raw = self.cached_get(
            &format!("/v1/catalog/{sf}/artists/{cid}?views={view_list}"),
            false,
            refresh,
            spanish,
        )?;
        let Some(row) = raw.pointer("/data/0") else {
            return Ok(json!({"availability": "unavailable", "shelves": []}));
        };
        let header = card(row, "artist", &sf)
            .ok_or_else(|| RpcFault::new(-32000, "Could not parse artist."))?;
        let views = row.get("views").unwrap_or(&Value::Null);
        let mut shelves = Vec::new();
        for &(view, en, es, kind) in ARTIST_VIEWS {
            let Some(page) = views.get(view) else {
                continue;
            };
            let mut items = map_section(page.get("data"), kind, &sf);
            if items.is_empty() {
                continue;
            }
            for it in &mut items {
                if matches!(kind, "track" | "album")
                    && let Some(obj) = it.as_object_mut()
                {
                    obj.entry("artist_ref".to_owned()).or_insert_with(|| json!(canon_ref));
                }
            }
            let more = page
                .get("next")
                .and_then(Value::as_str)
                .map(|_| format!("{canon_ref}:{view}:{}", items.len()));
            shelves.push(shelf(view, tr(locale, en, es), kind, items, more));
        }
        Ok(json!({
            "title": header["title"],
            "header": header,
            "shelves": shelves
        }))
    }

    fn resolve_artist_id(&self, sf: &str, id: &str, spanish: bool) -> Result<String, RpcFault> {
        if !id.starts_with("r.") {
            return Ok(id.to_owned());
        }
        let raw = self.cached_get(
            &format!("/v1/me/library/artists/{id}?include=catalog"),
            true,
            false,
            spanish,
        )?;
        raw.pointer("/data/0/relationships/catalog/data/0/id")
            .and_then(Value::as_str)
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .map(str::to_owned)
            .ok_or_else(|| {
                RpcFault::new(
                    -32000,
                    if spanish {
                        format!("El artista de biblioteca {id} ({sf}) no tiene ficha de catalogo.")
                    } else {
                        format!("Library artist {id} ({sf}) has no catalog page.")
                    },
                )
            })
    }

    pub fn playlist(&self, params: &Value, spanish: bool) -> RpcResult {
        let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
        let (_, sf, id) = parse_ref(reference, Some("playlist"))
            .ok_or_else(|| RpcFault::invalid("Invalid Apple Music playlist reference."))?;
        let is_lib = id.starts_with("p.");
        let base_path = if is_lib {
            format!("/v1/me/library/playlists/{id}")
        } else {
            format!("/v1/catalog/{sf}/playlists/{id}")
        };
        let raw = match self.cached_get(&base_path, is_lib, false, spanish) {
            Ok(v) => v,
            Err(err) if err.message.contains("HTTP 404") => {
                return Ok(json!({"availability": "unavailable", "tracks": []}));
            }
            Err(err) => return Err(err),
        };
        let Some(pl_row) = raw.pointer("/data/0") else {
            return Ok(json!({"availability": "unavailable", "tracks": []}));
        };
        let editable = is_lib
            && pl_row
                .pointer("/attributes/canEdit")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let mut header = card(pl_row, "playlist", &sf)
            .ok_or_else(|| RpcFault::new(-32000, "Could not parse playlist."))?;
        if let Some(obj) = header.as_object_mut() {
            obj.insert("editable".into(), Value::Bool(editable));
        }

        // Paginate tracks up to MAX_PLAYLIST_TRACKS and batch-enrich catalog details.
        let mut tracks = Vec::new();
        let mut offset = 0usize;
        while tracks.len() < MAX_PLAYLIST_TRACKS {
            let page_path = format!("{base_path}/tracks?limit=100&offset={offset}&include=catalog");
            let page = match self.cached_get(&page_path, is_lib, false, spanish) {
                Ok(v) => v,
                Err(err) if err.message.contains("HTTP 404") => break,
                Err(err) => return Err(err),
            };
            let rows = page
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if rows.is_empty() {
                break;
            }
            let batch_ids: Vec<String> = rows
                .iter()
                .filter_map(extract_catalog_song_id)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let enriched = self.fetch_songs_batch(&sf, &batch_ids, spanish);
            for row in &rows {
                if tracks.len() >= MAX_PLAYLIST_TRACKS {
                    break;
                }
                if let Some(cid) = extract_catalog_song_id(row)
                    && let Some(full) = enriched.get(&cid)
                    && let Some(tc) = card(full, "track", &sf)
                {
                    tracks.push(tc);
                } else if let Some(tc) = card(row, "track", &sf) {
                    tracks.push(tc);
                }
            }
            offset += rows.len();
            if page.get("next").and_then(Value::as_str).is_none() {
                break;
            }
        }
        let total = tracks.len();
        if header
            .get("image")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        {
            let tile_urls: Vec<String> = tracks
                .iter()
                .filter_map(|t| t.get("image").and_then(Value::as_str))
                .filter(|u| !u.is_empty())
                .map(str::to_owned)
                .collect();
            if !tile_urls.is_empty() {
                if let Some((_, covers)) = self.covers.lock().unwrap().as_ref() {
                    covers.seed_tracks(&id, tile_urls);
                }
                self.attach_playlist_cover(&mut header);
            }
        }
        Ok(json!({
            "playlist": header,
            "tracks": tracks,
            "total": total,
            "editable": editable
        }))
    }

    fn fetch_songs_batch(
        &self,
        sf: &str,
        ids: &[String],
        spanish: bool,
    ) -> HashMap<String, Value> {
        let mut out = HashMap::new();
        for chunk in ids.chunks(100) {
            if chunk.is_empty() {
                continue;
            }
            let path = format!(
                "/v1/catalog/{sf}/songs?ids={}&include=albums,artists",
                chunk.join(",")
            );
            if let Ok(raw) = self.cached_get(&path, false, false, spanish) {
                for row in raw
                    .get("data")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(id) = row.get("id").and_then(Value::as_str) {
                        out.insert(id.to_owned(), row.clone());
                    }
                }
            }
        }
        out
    }

    // -----------------------------------------------------------------------
    // Library list & Folder tree

    pub fn library_list(&self, params: &Value, spanish: bool) -> RpcResult {
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("albums");
        let offset = params
            .get("offset")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(10000) as usize;
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 500) as usize;
        let refresh = params
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sf = self.storefront(spanish)?;

        match kind {
            "playlists" => self.library_playlists(&sf, offset, limit, refresh, spanish),
            "albums" | "tracks" | "artists" => {
                let (ep, item_kind) = match kind {
                    "albums" => ("albums", "album"),
                    "tracks" => ("songs", "track"),
                    "artists" => ("artists", "artist"),
                    _ => unreachable!(),
                };
                let page_limit = limit.min(100);
                let path = format!(
                    "/v1/me/library/{ep}?limit={page_limit}&offset={offset}&include=catalog&extend=inFavorites"
                );
                let raw = self.cached_get(&path, true, refresh, spanish)?;
                let items: Vec<Value> = raw
                    .get("data")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|row| library_row_to_card(row, item_kind, &sf))
                    .collect();
                let total = raw
                    .pointer("/meta/total")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or_else(|| offset + items.len());
                Ok(json!({
                    "items": items,
                    "total": total
                }))
            }
            _ => Err(RpcFault::invalid("Invalid library category.")),
        }
    }

    fn library_playlists(
        &self,
        sf: &str,
        offset: usize,
        limit: usize,
        refresh: bool,
        spanish: bool,
    ) -> RpcResult {
        let (mut items, folders) = self.fetch_playlist_tree(sf, refresh, spanish)?;
        self.attach_playlist_covers(&mut items);
        let total = items.len();
        let start = offset.min(total);
        let end = offset.saturating_add(limit).min(total);
        Ok(json!({
            "items": items[start..end].to_vec(),
            "folders": folders,
            "total": total
        }))
    }

    fn fetch_playlist_tree(
        &self,
        sf: &str,
        refresh: bool,
        spanish: bool,
    ) -> Result<(Vec<Value>, Vec<Value>), RpcFault> {
        let root_path = "/v1/me/library/playlist-folders?filter[identity]=playlistsroot";
        let root_res = self.cached_get(root_path, true, refresh, spanish);
        let root_id = root_res.ok().and_then(|v| {
            v.pointer("/meta/filters/identity/playlistsroot/0/id")
                .or_else(|| v.pointer("/data/0/id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let Some(root_id) = root_id else {
            return Ok((self.fetch_flat_playlists(sf, refresh, spanish)?, Vec::new()));
        };

        let mut pending = VecDeque::from([(root_id, String::new())]);
        let mut seen = HashSet::new();
        let mut folders = Vec::new();
        let mut items = Vec::new();

        while let Some((folder_id, parent_ref)) = pending.pop_front() {
            if !seen.insert(folder_id.clone()) || seen.len() > 500 {
                continue;
            }
            let mut off = 0usize;
            while off < 10000 {
                let path = format!(
                    "/v1/me/library/playlist-folders/{folder_id}/children?limit=100&offset={off}"
                );
                let page = self.cached_get(&path, true, refresh, spanish)?;
                let rows = page
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for row in &rows {
                    let typ = row.get("type").and_then(Value::as_str).unwrap_or("");
                    let cid = row.get("id").and_then(Value::as_str).unwrap_or("");
                    if typ == "library-playlist-folders" && !cid.is_empty() {
                        let fref = format!("folder:{cid}");
                        let name = row
                            .pointer("/attributes/name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        folders.push(json!({
                            "ref": fref,
                            "name": name,
                            "parent": parent_ref
                        }));
                        pending.push_back((cid.to_owned(), fref));
                    } else if typ == "library-playlists"
                        && let Some(mut item) = card(row, "playlist", sf)
                    {
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("native_folder".into(), json!(parent_ref));
                        }
                        items.push(item);
                    }
                }
                off += rows.len();
                if rows.is_empty() || page.get("next").and_then(Value::as_str).is_none() {
                    break;
                }
            }
        }
        Ok((items, folders))
    }

    fn fetch_flat_playlists(
        &self,
        sf: &str,
        refresh: bool,
        spanish: bool,
    ) -> Result<Vec<Value>, RpcFault> {
        let mut out = Vec::new();
        let mut offset = 0usize;
        while out.len() < MAX_LIBRARY_ITEMS_PER_KIND {
            let path = format!("/v1/me/library/playlists?limit=100&offset={offset}");
            let page = self.cached_get(&path, true, refresh, spanish)?;
            let rows = page
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                if let Some(item) = card(row, "playlist", sf) {
                    out.push(item);
                }
            }
            offset += rows.len();
            if page.get("next").and_then(Value::as_str).is_none() {
                break;
            }
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // SQLite-backed Collection Pages (`library:*`)

    fn collection_page(
        &self,
        params: &Value,
        locale: &str,
        collection_contract: bool,
        refresh: bool,
    ) -> RpcResult {
        let spanish = is_spanish(locale);
        let sf = self.storefront(spanish)?;
        let index = self.open_index()?;
        let sel = LibrarySelection::parse(params)?;
        let continuation = sel.cursor.is_some();

        let status = index.status().map_err(|e| RpcFault::new(-32000, e))?;
        let preferred = SyncSection::preferred_for_view(&sel.view);
        let mut sync_error: Option<String> = None;
        let mut updating = false;
        let mut retry_after_ms: Option<u64> = None;

        // Only advance the incremental sync when not paginating an existing cursor
        // (or while an incremental sync still has remaining pages).
        if !continuation || !self.sync_state.lock().unwrap().is_complete() {
            let need_restart = status.generation == 0
                || (refresh && !continuation)
                || (now_secs().saturating_sub(status.checked_at) > SYNC_FRESH_SECS
                    && status.checked_at > 0);
            if let Ok(_guard) = self.sync_lock.try_lock() {
                match self.sync_library_step(&index, &sf, preferred, need_restart, spanish) {
                    Ok((still_more, backoff_ms, err_msg)) => {
                        updating = still_more;
                        retry_after_ms = backoff_ms;
                        sync_error = err_msg;
                    }
                    Err(err) => {
                        if index.status().map_or(0, |s| s.generation) == 0 {
                            return Err(err);
                        }
                        sync_error = Some(err.message);
                    }
                }
            } else {
                // Another thread is already running a paced sync step; serve cached SQLite items now.
                updating = true;
            }
        }

        let current = index.status().map_err(|e| RpcFault::new(-32000, e))?;
        if sel.generation.is_some_and(|g| g != current.generation) {
            return Err(stale_cursor_fault(&sel));
        }

        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 100) as usize;
        let query = sel.to_query();
        let mut page = match index.query(&query, sel.cursor.as_deref(), limit) {
            Ok(p) => p,
            Err(e) if e == STALE_CURSOR_MSG => return Err(stale_cursor_fault(&sel)),
            Err(e) => return Err(RpcFault::new(-32000, e)),
        };
        self.attach_playlist_covers(&mut page.items);

        let next = page.next.as_ref().and_then(|c| {
            let mut next_sel = sel.clone();
            next_sel.cursor = Some(c.clone());
            next_sel.generation = Some(page.status.generation);
            next_sel.encode().ok()
        });

        let tabs: Vec<Value> = LIBRARY_VIEWS
            .iter()
            .map(|(id, en, es, _)| {
                json!({
                    "title": if spanish { *es } else { *en },
                    "ref": format!("library:{id}"),
                    "active": *id == sel.view
                })
            })
            .collect();

        let refresh_after_ms = if updating {
            Some(retry_after_ms.unwrap_or(1500).max(1500))
        } else {
            None
        };

        let visible_error = if page.items.is_empty() && page.status.generation == 0 {
            sync_error
        } else {
            None
        };

        let mut reply = json!({
            "title": library_view_title(&sel.view, spanish),
            "library": true,
            "view": sel.view,
            "layout": if collection_contract { "collection" } else { "mixed" },
            "tabs": tabs,
            "items": page.items,
            "next": next,
            "has_more": page.has_more,
            "revision": format!("{}:{}", page.status.generation, page.status.revision),
            "loading": page.status.generation == 0 && updating,
            "updating": updating,
            "sync_loaded": updating.then_some(page.status.items),
            "refresh_after_ms": refresh_after_ms,
            "retry_after_ms": retry_after_ms,
            "error": visible_error,
            "filters": sel.filters.presented(),
            "order": sel.order
        });

        if collection_contract {
            let genres = index.genres().unwrap_or_default();
            reply["query_ref"] = json!(format!("library:{}", sel.view));
            reply["show_tabs"] = json!(sel.view == "all");
            reply["kinds"] = json!(view_kinds(&sel.view));
            reply["filter_controls"] = json!(build_filter_controls(&sel.view, spanish, &genres));
            reply["order_options"] = json!([
                {"value": "added", "label": if spanish { "Fecha de anadido" } else { "Date added" }},
                {"value": "title", "label": if spanish { "Titulo" } else { "Title" }}
            ]);
            reply["actions"] = json!({"favorite": true, "library": true});
            reply["playlist_edit"] = json!(sel.view == "playlists");
        }
        Ok(reply)
    }

    /// Runs a single bounded, view-prioritized sync step (at most `SYNC_STEP_PAGES`
    /// pages within `SYNC_STEP_BUDGET`), upserting every page directly into SQLite
    /// so sidebar views appear immediately without triggering Apple 429 bursts.
    /// Returns `(still_updating, retry_after_ms, last_error)`.
    fn sync_library_step(
        &self,
        index: &LibraryIndex,
        sf: &str,
        preferred: Option<SyncSection>,
        restart: bool,
        spanish: bool,
    ) -> Result<(bool, Option<u64>, Option<String>), RpcFault> {
        let acct = self.account_key().unwrap_or_default();
        {
            let mut st = self.sync_state.lock().unwrap();
            if st.account_key != acct || st.sections.is_empty() || (restart && st.is_complete()) {
                st.reset(&acct);
            }
            if st.is_complete() {
                return Ok((false, None, None));
            }
            if let Some(until) = st.retry_after
                && until > Instant::now()
            {
                let ms = until.duration_since(Instant::now()).as_millis().min(3_600_000) as u64;
                return Ok((true, Some(ms.max(1000)), st.last_error.clone()));
            }
        }

        let started = Instant::now();
        let mut fetched_pages = 0usize;
        while fetched_pages < SYNC_STEP_PAGES && started.elapsed() < SYNC_STEP_BUDGET {
            let Some((section, offset)) = ({
                let st = self.sync_state.lock().unwrap();
                st.next_section(preferred)
                    .map(|s| (s, st.sections.get(&s).map_or(0, |p| p.offset)))
            }) else {
                break;
            };

            let path = if section == SyncSection::Playlists {
                format!("/v1/me/library/playlists?limit=100&offset={offset}&extend=tags,inFavorites")
            } else {
                format!(
                    "/v1/me/library/{}?limit=100&offset={offset}&include=catalog&extend=inFavorites",
                    section.endpoint()
                )
            };

            match self.api.request_json("GET", &path, None, true) {
                Ok(page) => {
                    fetched_pages += 1;
                    let rows = page
                        .get("data")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let has_next = page.get("next").and_then(Value::as_str).is_some();
                    let mut batch = Vec::with_capacity(rows.len());
                    {
                        let mut st = self.sync_state.lock().unwrap();
                        for row in &rows {
                            let fav = row
                                .pointer("/attributes/inFavorites")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let maybe_card = if section == SyncSection::Playlists {
                                card(row, "playlist", sf)
                            } else {
                                library_row_to_card(row, section.item_kind(), sf)
                            };
                            if let Some(item) = maybe_card {
                                st.seq = st.seq.saturating_sub(1);
                                batch.push(IndexedItem {
                                    item,
                                    added_at: st.seq,
                                    in_library: true,
                                    favorite: fav,
                                });
                            }
                        }
                        if let Some(sec) = st.sections.get_mut(&section) {
                            sec.offset = offset + rows.len();
                            if rows.is_empty() || !has_next || sec.offset >= MAX_LIBRARY_ITEMS_PER_KIND
                            {
                                sec.done = true;
                            }
                        }
                        st.retry_after = None;
                        st.last_error = None;
                    }
                    let all_done = self.sync_state.lock().unwrap().is_complete();
                    index
                        .upsert_current(&batch, all_done.then(now_secs))
                        .map_err(|e| RpcFault::new(-32000, e))?;
                }
                Err(ApiError::HttpStatus(404)) => {
                    let mut st = self.sync_state.lock().unwrap();
                    if let Some(sec) = st.sections.get_mut(&section) {
                        sec.done = true;
                    }
                    let all_done = st.is_complete();
                    drop(st);
                    if all_done {
                        let _ = index.upsert_current(&[], Some(now_secs()));
                    }
                }
                Err(ApiError::RateLimited(secs)) => {
                    let wait = secs.clamp(2, 120);
                    let fault = RpcFault::rate_limited(wait, spanish);
                    let mut st = self.sync_state.lock().unwrap();
                    st.retry_after = Some(Instant::now() + Duration::from_secs(wait));
                    st.last_error = Some(fault.message.clone());
                    return Ok((true, Some(wait * 1000), Some(fault.message)));
                }
                Err(err) => {
                    let fault = RpcFault::from_api(err, spanish);
                    let mut st = self.sync_state.lock().unwrap();
                    st.retry_after = Some(Instant::now() + Duration::from_secs(10));
                    st.last_error = Some(fault.message.clone());
                    return Err(fault);
                }
            }
        }

        let still_more = !self.sync_state.lock().unwrap().is_complete();
        Ok((still_more, None, None))
    }
}

// ---------------------------------------------------------------------------
// Source navigation descriptor

pub fn source_navigation(spanish: bool, collection_pages: bool) -> Vec<Value> {
    if !collection_pages {
        return Vec::new();
    }
    let children: Vec<Value> = LIBRARY_VIEWS
        .iter()
        .map(|(id, en, es, icon)| {
            json!({
                "id": id,
                "title": if spanish { *es } else { *en },
                "icon": icon,
                "ref": format!("library:{id}"),
                "layout": "collection"
            })
        })
        .collect();
    vec![json!({
        "id": "library",
        "title": if spanish { "Biblioteca" } else { "Library" },
        "icon": "columns3",
        "ref": "library:all",
        "layout": "collection",
        "children": children
    })]
}

// ---------------------------------------------------------------------------
// Library collection selection & cursor encoding

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct LibraryFilters {
    genre: String,
    membership: String,
    hires: bool,
    atmos: bool,
    text: String,
}

impl LibraryFilters {
    fn from_map(map: &Map<String, Value>) -> Result<Self, RpcFault> {
        let mut out = Self::default();
        for (k, v) in map {
            match k.as_str() {
                "genre" => match v {
                    Value::Null => {}
                    Value::String(s) => out.genre = s.trim().to_owned(),
                    _ => return Err(RpcFault::invalid("Invalid library filters.")),
                },
                "membership" => match v {
                    Value::Null => {}
                    Value::String(s) => out.membership = s.trim().to_owned(),
                    _ => return Err(RpcFault::invalid("Invalid library filters.")),
                },
                "text" => match v {
                    Value::Null => {}
                    Value::String(s) => out.text = s.trim().to_owned(),
                    _ => return Err(RpcFault::invalid("Invalid library filters.")),
                },
                "hires" => match v {
                    Value::Null => {}
                    Value::Bool(b) => out.hires = *b,
                    _ => return Err(RpcFault::invalid("Invalid library filters.")),
                },
                "atmos" => match v {
                    Value::Null => {}
                    Value::Bool(b) => out.atmos = *b,
                    _ => return Err(RpcFault::invalid("Invalid library filters.")),
                },
                _ => {}
            }
        }
        Ok(out)
    }

    fn presented(&self) -> Value {
        json!({
            "genre": self.genre,
            "membership": if self.membership.is_empty() { "all" } else { self.membership.as_str() },
            "hires": self.hires,
            "atmos": self.atmos,
            "text": self.text
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct LibrarySelection {
    view: String,
    filters: LibraryFilters,
    order: Order,
    cursor: Option<String>,
    generation: Option<i64>,
}

impl LibrarySelection {
    fn parse(params: &Value) -> Result<Self, RpcFault> {
        let reference = params
            .get("ref")
            .and_then(Value::as_str)
            .unwrap_or("library:all");
        let mut sel = if let Some(encoded) = reference.strip_prefix("library:v1:") {
            if encoded.len() > 16384 {
                return Err(RpcFault::invalid("Invalid library reference."));
            }
            let bytes = URL_SAFE_NO_PAD
                .decode(encoded)
                .map_err(|_| RpcFault::invalid("Invalid library reference."))?;
            serde_json::from_slice::<Self>(&bytes)
                .map_err(|_| RpcFault::invalid("Invalid library reference."))?
        } else {
            let view = reference
                .strip_prefix("library:")
                .unwrap_or("all")
                .to_owned();
            Self {
                view,
                filters: LibraryFilters::default(),
                order: Order::Added,
                cursor: None,
                generation: None,
            }
        };

        if !LIBRARY_VIEWS.iter().any(|(id, _, _, _)| *id == sel.view) {
            return Err(RpcFault::invalid("Unknown library view."));
        }
        if let Some(f) = params.get("filters").and_then(Value::as_object) {
            sel.filters = LibraryFilters::from_map(f)?;
            sel.cursor = None;
            sel.generation = None;
        }
        if let Some(order) = params.get("order").and_then(Value::as_str) {
            sel.order = match order {
                "" | "added" => Order::Added,
                "title" => Order::Title,
                _ => return Err(RpcFault::invalid("Invalid library order.")),
            };
            sel.cursor = None;
            sel.generation = None;
        }
        Ok(sel)
    }

    fn encode(&self) -> Result<String, RpcFault> {
        let bytes = serde_json::to_vec(self).map_err(|e| RpcFault::new(-32000, e.to_string()))?;
        Ok(format!("library:v1:{}", URL_SAFE_NO_PAD.encode(bytes)))
    }

    fn to_query(&self) -> Query {
        let kinds = match self.view.as_str() {
            "tracks" => vec!["track".into()],
            "albums" => vec!["album".into()],
            "artists" => vec!["artist".into()],
            "playlists" => vec!["playlist".into()],
            _ => Vec::new(),
        };
        let membership = if self.view == "favorites" || self.filters.membership == "favorites" {
            MembershipFilter::Favorites
        } else if self.filters.membership == "library" {
            MembershipFilter::Library
        } else {
            MembershipFilter::All
        };
        let genres = if self.filters.genre.trim().is_empty() {
            Vec::new()
        } else {
            vec![self.filters.genre.trim().to_owned()]
        };
        Query {
            kinds,
            genres,
            membership,
            hires: self.filters.hires.then_some(true),
            atmos: self.filters.atmos.then_some(true),
            text: self.filters.text.clone(),
            order: self.order,
        }
    }
}

fn stale_cursor_fault(sel: &LibrarySelection) -> RpcFault {
    let mut fresh = sel.clone();
    fresh.cursor = None;
    fresh.generation = None;
    RpcFault::new(-32010, "The library changed; reload the first page").with_data(json!({
        "stale_cursor": true,
        "restart_ref": fresh.encode().ok()
    }))
}

fn library_view_title(view: &str, spanish: bool) -> &'static str {
    LIBRARY_VIEWS
        .iter()
        .find(|(id, _, _, _)| *id == view)
        .map(|(_, en, es, _)| if spanish { *es } else { *en })
        .unwrap_or(if spanish { "Biblioteca" } else { "Library" })
}

fn view_kinds(view: &str) -> Vec<&'static str> {
    match view {
        "tracks" => vec!["track"],
        "albums" => vec!["album"],
        "artists" => vec!["artist"],
        "playlists" => vec!["playlist"],
        _ => vec!["album", "track", "artist", "playlist"],
    }
}

fn build_filter_controls(view: &str, spanish: bool, genres: &[String]) -> Vec<Value> {
    let mut controls = vec![json!({
        "key": "text",
        "type": "search",
        "label": if spanish { "Buscar" } else { "Search" }
    })];
    if view != "favorites" {
        controls.push(json!({
            "key": "membership",
            "type": "choice",
            "label": if spanish { "Coleccion" } else { "Collection" },
            "options": [
                {"value": "all", "label": if spanish { "Todo" } else { "All" }},
                {"value": "library", "label": if spanish { "Biblioteca" } else { "Library" }},
                {"value": "favorites", "label": if spanish { "Favoritos" } else { "Favorites" }}
            ]
        }));
    }
    if matches!(view, "all" | "albums" | "tracks" | "favorites") {
        if !genres.is_empty() {
            let mut opts = vec![json!({
                "value": "",
                "label": if spanish { "Todos los generos" } else { "All genres" }
            })];
            let mut seen = HashSet::new();
            for raw in genres {
                let name = raw.trim();
                if name.is_empty()
                    || name.len() > 256
                    || name.chars().any(char::is_control)
                    || !seen.insert(name.to_ascii_lowercase())
                {
                    continue;
                }
                opts.push(json!({"value": name, "label": name}));
                if opts.len() >= 256 {
                    break;
                }
            }
            if opts.len() > 1 {
                controls.push(json!({
                    "key": "genre",
                    "type": "choice",
                    "label": if spanish { "Genero" } else { "Genre" },
                    "options": opts
                }));
            }
        }
        controls.push(json!({
            "key": "hires",
            "type": "toggle",
            "label": "Hi-Res"
        }));
        controls.push(json!({
            "key": "atmos",
            "type": "toggle",
            "label": "Dolby Atmos"
        }));
    }
    controls
}

// ---------------------------------------------------------------------------
// Reference & Card normalization helpers

/// Parses a canonical Apple Music (Lossless) reference (`kind:sf:id`, stripping any `@context`).
pub fn parse_ref(value: &str, expected: Option<&str>) -> Option<(String, String, String)> {
    let base = value.split('@').next().unwrap_or("").trim();
    let mut parts = base.splitn(3, ':');
    let kind = parts.next()?;
    let sf = parts.next()?;
    let id = parts.next()?;
    if !matches!(kind, "track" | "album" | "artist" | "playlist" | "station") {
        return None;
    }
    if let Some(exp) = expected
        && kind != exp
    {
        return None;
    }
    if sf.len() != 2 || !sf.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    if id.is_empty()
        || id.len() > 104
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    let valid_id = match kind {
        "track" => id.bytes().all(|b| b.is_ascii_digit()) || id.starts_with("i."),
        "album" => id.bytes().all(|b| b.is_ascii_digit()) || id.starts_with("l."),
        "artist" => id.bytes().all(|b| b.is_ascii_digit()) || id.starts_with("r."),
        "playlist" => id.starts_with("pl.") || id.starts_with("p."),
        "station" => id.starts_with("ra."),
        _ => false,
    };
    valid_id.then(|| (kind.to_owned(), sf.to_owned(), id.to_owned()))
}

pub fn artwork_url(raw: &str) -> String {
    artwork_url_sized(raw, 600)
}

pub fn artwork_url_sized(raw: &str, size: u32) -> String {
    let dim = size.to_string();
    let url = raw
        .replace("{w}", &dim)
        .replace("{h}", &dim)
        .replace("{f}", "jpg");
    let Ok(parsed) = Url::parse(&url) else {
        return String::new();
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if parsed.scheme() == "https"
        && parsed.username().is_empty()
        && (host.ends_with(".mzstatic.com") || host == "mzstatic.com")
    {
        url
    } else {
        String::new()
    }
}

/// Normalizes an Apple Music API resource into a The host card object.
pub fn card(raw: &Value, kind: &str, sf: &str) -> Option<Value> {
    let id = raw.get("id").and_then(Value::as_str)?.trim();
    if id.is_empty() {
        return None;
    }
    if kind == "track" {
        if raw
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("video"))
        {
            return None;
        }
        if raw
            .pointer("/attributes/playParams/kind")
            .and_then(Value::as_str)
            .is_some_and(|k| k.eq_ignore_ascii_case("musicVideo"))
        {
            return None;
        }
    }
    let reference = format!("{kind}:{sf}:{id}");
    parse_ref(&reference, Some(kind))?;

    let attrs = raw.get("attributes").unwrap_or(raw);
    let title = attrs
        .get("name")
        .or_else(|| attrs.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let artist = attrs
        .get("artistName")
        .or_else(|| attrs.get("curatorName"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let album = attrs.get("albumName").and_then(Value::as_str).unwrap_or("");
    let art_raw = attrs
        .pointer("/artwork/url")
        .or_else(|| attrs.get("artworkUrl"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut obj = Map::new();
    obj.insert("kind".into(), json!(kind));
    obj.insert("ref".into(), json!(reference));
    obj.insert("title".into(), json!(title));
    obj.insert("artist".into(), json!(artist));
    obj.insert("album".into(), json!(album));
    let image = artwork_url(art_raw);
    obj.insert("image".into(), json!(image));
    if image.is_empty() {
        match kind {
            "artist" => {
                obj.insert("image_fallback".into(), json!("user-star"));
            }
            "album" => {
                obj.insert("image_fallback".into(), json!("disc"));
            }
            _ => {}
        }
    }

    if let Some(genres) = attrs.get("genreNames").and_then(Value::as_array) {
        let names = normalize_genre_names(genres);
        if !names.is_empty() {
            obj.insert("genre".into(), json!(names.join(", ")));
            obj.insert("genres".into(), json!(names));
        }
    }

    for (src, dst) in [
        ("durationInMillis", "duration_ms"),
        ("trackNumber", "track_number"),
        ("discNumber", "disc_number"),
        ("releaseDate", "release_date"),
        ("isrc", "isrc"),
        ("upc", "upc"),
        ("recordLabel", "label"),
        ("copyright", "copyright"),
    ] {
        if let Some(v) = attrs.get(src)
            && !v.is_null()
        {
            obj.insert(dst.into(), v.clone());
        }
    }

    if let Some(composer) = attrs
        .get("composerName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("composer".into(), json!(composer));
        obj.insert("composers".into(), json!([composer]));
    }

    if let Some(desc) = attrs
        .pointer("/editorialNotes/standard")
        .or_else(|| attrs.pointer("/editorialNotes/short"))
        .or_else(|| attrs.pointer("/description/standard"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        obj.insert("description".into(), json!(desc));
    }

    for (rel, entity) in [("albums", "album"), ("artists", "artist")] {
        if let Some(rel_id) = raw
            .pointer(&format!("/relationships/{rel}/data/0/id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            obj.insert(format!("{entity}_ref"), json!(format!("{entity}:{sf}:{rel_id}")));
        }
    }

    if let Some(traits) = attrs.get("audioTraits").and_then(Value::as_array) {
        let trait_list: Vec<String> = traits
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if !trait_list.is_empty() {
            let has_hires = trait_list.iter().any(|t| t == "hi-res-lossless");
            let has_lossless = trait_list.iter().any(|t| t == "lossless");
            if has_hires {
                obj.insert("quality".into(), json!({"codec": "alac", "tier": "hi_res"}));
                obj.insert("hires".into(), Value::Bool(true));
            } else if has_lossless {
                obj.insert("quality".into(), json!({"codec": "alac"}));
            }
            obj.insert("audio_traits".into(), json!(trait_list));
        }
    }

    if attrs.get("inFavorites").and_then(Value::as_bool) == Some(true)
        || attrs.get("personalRating").and_then(Value::as_i64) == Some(1)
    {
        obj.insert("favorite".into(), Value::Bool(true));
    }

    if kind == "track" && id.starts_with("i.") && attrs.get("playParams").is_none() {
        obj.insert("available".into(), Value::Bool(false));
    }

    Some(Value::Object(obj))
}

fn library_row_to_card(row: &Value, item_kind: &str, sf: &str) -> Option<Value> {
    let fav = row.pointer("/attributes/inFavorites").and_then(Value::as_bool) == Some(true);
    if let Some(cat) = row.pointer("/relationships/catalog/data/0")
        && let Some(mut c) = card(cat, item_kind, sf)
    {
        if let Some(obj) = c.as_object_mut() {
            if fav {
                obj.insert("favorite".into(), Value::Bool(true));
            }
            obj.insert("in_library".into(), Value::Bool(true));
        }
        return Some(c);
    }
    // Promote numeric catalogId from playParams when catalog relationship is omitted.
    if let Some(catalog_id) = row
        .pointer("/attributes/playParams/catalogId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 24 && id.bytes().all(|b| b.is_ascii_digit()))
    {
        let mut promoted = row.clone();
        if let Some(obj) = promoted.as_object_mut() {
            obj.insert("id".into(), json!(catalog_id));
        }
        if let Some(mut c) = card(&promoted, item_kind, sf) {
            if let Some(obj) = c.as_object_mut() {
                if fav {
                    obj.insert("favorite".into(), Value::Bool(true));
                }
                obj.insert("in_library".into(), Value::Bool(true));
            }
            return Some(c);
        }
    }
    let mut c = card(row, item_kind, sf)?;
    if let Some(obj) = c.as_object_mut() {
        if fav {
            obj.insert("favorite".into(), Value::Bool(true));
        }
        obj.insert("in_library".into(), Value::Bool(true));
    }
    Some(c)
}

fn extract_catalog_song_id(row: &Value) -> Option<String> {
    let typ = row.get("type").and_then(Value::as_str).unwrap_or("");
    if typ.contains("video")
        || row
            .pointer("/attributes/playParams/kind")
            .and_then(Value::as_str)
            .is_some_and(|k| k.eq_ignore_ascii_case("musicVideo"))
    {
        return None;
    }
    let raw_id = if typ == "songs" {
        row.get("id").and_then(Value::as_str)
    } else {
        row.pointer("/relationships/catalog/data/0/id")
            .or_else(|| row.pointer("/attributes/playParams/catalogId"))
            .and_then(Value::as_str)
    }?;
    (!raw_id.is_empty() && raw_id.bytes().all(|b| b.is_ascii_digit())).then(|| raw_id.to_owned())
}

fn map_section(arr: Option<&Value>, kind: &str, sf: &str) -> Vec<Value> {
    arr.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| card(row, kind, sf))
        .collect()
}

fn normalize_mixed_items(rows: &[Value], sf: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for row in rows {
        let typ = row.get("type").and_then(Value::as_str).unwrap_or("");
        let mapped = match typ {
            "albums" => card(row, "album", sf),
            "library-albums" => library_row_to_card(row, "album", sf),
            "songs" => card(row, "track", sf),
            "library-songs" => library_row_to_card(row, "track", sf),
            "playlists" | "library-playlists" => card(row, "playlist", sf),
            "artists" => card(row, "artist", sf),
            "stations" => card(row, "station", sf),
            _ => None,
        };
        if let Some(item) = mapped {
            out.push(item);
        }
    }
    out
}

fn append_chart_shelves(
    charts: &Value,
    sf: &str,
    prefix: Option<&str>,
    shelves: &mut Vec<Value>,
) {
    let Some(results) = charts.get("results").and_then(Value::as_object) else {
        return;
    };
    for (section, item_kind) in [("albums", "album"), ("songs", "track"), ("playlists", "playlist")] {
        let Some(groups) = results.get(section).and_then(Value::as_array) else {
            continue;
        };
        for (idx, group) in groups.iter().enumerate() {
            let items = map_section(group.get("data"), item_kind, sf);
            if items.is_empty() {
                continue;
            }
            let base_title = group
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(section);
            let title = match prefix {
                Some(p) => format!("{p} - {base_title}"),
                None => base_title.to_owned(),
            };
            shelves.push(shelf(
                &format!("chart-{section}-{idx}"),
                &title,
                item_kind,
                items,
                None,
            ));
        }
    }
}

fn shelf(id: &str, title: &str, kind: &str, items: Vec<Value>, more: Option<String>) -> Value {
    json!({
        "id": id,
        "title": title,
        "kind": kind,
        "items": items,
        "more": more
    })
}

fn has_trait(item: &Value, trait_name: &str) -> bool {
    item.get("audio_traits")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(trait_name)))
}

// ---------------------------------------------------------------------------
// Apple Music Classical album metadata overlay

#[derive(Clone, Debug, Default)]
struct ClassicalWork {
    work_title: String,
    composer_name: Option<String>,
    composer_ref: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ClassicalTrackOverlay {
    title: Option<String>,
    artist: Option<String>,
    artists: Vec<Value>,
    work: Option<String>,
    section: Option<String>,
    composer: Option<String>,
    composer_ref: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ClassicalAlbumOverlay {
    tracks: HashMap<String, ClassicalTrackOverlay>,
    composers: Vec<String>,
    label: Option<String>,
}

fn is_umbrella_music_tag(lower: &str) -> bool {
    matches!(
        lower,
        "music"
            | "música"
            | "musica"
            | "musik"
            | "musique"
            | "muziek"
            | "музыка"
            | "ミュージック"
            | "음악"
            | "音乐"
            | "音樂"
    )
}

/// Maps localized storefront genre names to canonical English names without extra network calls.
/// Drops generic umbrella tags ("Music" / "Música" / etc.) and leaves unrecognized subgenres intact.
fn canonicalize_genre_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if is_umbrella_music_tag(&lower) {
        return None;
    }
    let mapped = match lower.as_str() {
        "classical" | "clásica" | "clasica" | "klassik" | "classique" | "classica"
        | "clássica" | "классика" | "クラシック" | "클래식" | "古典" | "古典音乐" | "古典音樂" => {
            "Classical"
        }
        "opera" | "ópera" | "opéra" | "oper" | "オペラ" | "오페라" => "Opera",
        "baroque" | "barroco" | "barock" | "バロック" => "Baroque",
        "chamber music" | "música de cámara" | "musica de camara" | "kammermusik"
        | "musique de chambre" | "musica da camera" | "música de câmara" | "室内楽" => {
            "Chamber Music"
        }
        "orchestral" | "orquestal" | "orchester" | "orchestre" | "orchestrale" | "管弦楽" => {
            "Orchestral"
        }
        "choral" | "coral" | "chormusik" | "musique chorale" | "corale" | "合唱" => "Choral",
        "early music" | "música antigua" | "musica antigua" | "alte musik"
        | "musique ancienne" | "musica antica" => "Early Music",
        "contemporary classical" | "clásica contemporánea" | "clasica contemporanea"
        | "zeitgenössische klassik" | "classique contemporain" | "classica contemporanea" => {
            "Contemporary Classical"
        }
        "romantic" | "romántico" | "romantico" | "romantik" | "romantique" => "Romantic",
        "electronic" | "electrónica" | "electronica" | "elektronik" | "électronique"
        | "elettronica" | "eletrônica" | "электроника" | "エレクトロニック" | "일렉트로닉"
        | "电子音乐" | "電子音樂" => "Electronic",
        "alternative" | "alternativa" | "alternativ" | "alternatif" | "alternativo"
        | "オルタナティブ" | "얼터너티브" | "另类音乐" => "Alternative",
        "alternative rock" | "rock alternativo" => "Alternative Rock",
        "progressive rock" | "rock progresivo" => "Progressive Rock",
        "hard rock" | "rock duro" => "Hard Rock",
        "heavy metal" | "metal pesado" => "Heavy Metal",
        "progressive metal" | "metal progresivo" => "Progressive Metal",
        "symphonic metal" | "metal sinfónico" | "metal sinfonico" => "Symphonic Metal",
        "alternative metal" | "metal alternativo" => "Alternative Metal",
        "psychedelic rock" | "rock psicodélico" | "rock psicodelico" => "Psychedelic Rock",
        "soundtrack" | "soundtracks" | "bandas sonoras" | "banda sonora" | "filmmusik"
        | "bandes originales" | "colonne sonore" | "trilha sonora" | "trilhas sonoras"
        | "саундтреки" | "サウンドトラック" | "사운드트랙" | "原声音乐" => "Soundtrack",
        "latin" | "música latina" | "musica latina" | "latino" | "latine" | "latina"
        | "ラテン" | "라틴" | "拉丁音乐" => "Latin",
        "world" | "world music" | "música del mundo" | "musica del mundo" | "weltmusik"
        | "musiques du monde" | "música do mundo" | "ワールド" | "월드" | "世界音乐" => {
            "World"
        }
        "children's music" | "infantil" | "música infantil" | "musica infantil" | "kinder"
        | "kindermusik" | "enfants" | "musique pour enfants" | "bambini"
        | "musica per bambini" | "детская музыка" | "キッズ" | "어린이 음악" | "儿童音乐" => {
            "Children's Music"
        }
        "singer/songwriter" | "cantautor" | "cantautores" | "liedermacher"
        | "auteur-compositeur" | "cantautori" | "cantor/compositor"
        | "シンガーソングライター" | "싱어송라이터" | "唱作人" => "Singer/Songwriter",
        "holiday" | "navidad" | "festividades" | "weihnachten" | "fêtes" | "feste" | "festas"
        | "ホリデー" | "홀리데이" | "假日音乐" => "Holiday",
        "christian & gospel" | "cristiana y góspel" | "cristiana y gospel" | "cristiana"
        | "christliche musik" | "chrétien et gospel" | "cristiana e gospel"
        | "cristã e gospel" | "クリスチャン" => "Christian & Gospel",
        "hip-hop/rap" | "hip hop/rap" | "hip-hop y rap" | "хип-хоп/рэп"
        | "ヒップホップ／ラップ" | "힙합/랩" | "嘻哈/说唱" => "Hip Hop",
        "r&b/soul" | "r&b y soul" | "r&b/ソウル" | "r&b/소울" => "R&B",
        "dance" | "baile" | "tanzmusik" | "ダンス" | "댄스" | "舞曲" => "Dance",
        "folk" | "música folclórica" | "musica folclorica" | "folclore" | "folklore"
        | "フォーク" | "포크" => "Folk",
        "jazz" | "ジャズ" | "재즈" | "爵士乐" => "Jazz",
        "blues" | "ブルース" | "블루스" | "蓝调" => "Blues",
        "rock" | "ロック" | "록" | "摇滚" => "Rock",
        "pop" | "ポップ" | "팝" | "流行乐" => "Pop",
        "metal" | "メタル" | "메탈" | "金属乐" => "Metal",
        "country" | "カントリー" | "컨트리" | "乡村音乐" => "Country",
        "reggae" | "レゲエ" | "레게" | "雷鬼" => "Reggae",
        "comedy" | "comedia" | "komödie" | "comédie" | "commedia" | "comédia" | "コメディ"
        | "코미디" => "Comedy",
        "spoken word" | "palabra hablada" | "gesprochenes wort" | "création parlée"
        | "parlato" | "スポークンワード" => "Spoken Word",
        "easy listening" | "música ligera" | "fácil escucha" | "イージーリスニング" => {
            "Easy Listening"
        }
        "vocal" | "música vocal" | "vokal" | "vocale" | "ボーカル" => "Vocal",
        "instrumental" | "música instrumental" | "インストゥルメンタル" => "Instrumental",
        "anime" | "アニメ" | "애니메이션" => "Anime",
        _ => return Some(trimmed.to_owned()),
    };
    Some(mapped.to_owned())
}

fn normalize_genre_names(raw: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in raw {
        let Some(name) = v.as_str().and_then(canonicalize_genre_name) else {
            continue;
        };
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&name)) {
            out.push(name);
        }
    }
    out
}

fn is_classical_genre(genre: &str) -> bool {
    canonicalize_genre_name(genre).is_some_and(|g| {
        matches!(
            g.as_str(),
            "Classical"
                | "Opera"
                | "Baroque"
                | "Chamber Music"
                | "Orchestral"
                | "Choral"
                | "Early Music"
                | "Contemporary Classical"
                | "Romantic"
        )
    })
}

fn parse_classical_url(raw: &str) -> Option<(String, String)> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "https" || parsed.host_str()? != "classical.music.apple.com" {
        return None;
    }
    let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.len() < 3 || segs[1] != "album" {
        return None;
    }
    let sf = segs[0].to_ascii_lowercase();
    let id = segs[2];
    if sf.len() == 2
        && sf.bytes().all(|b| b.is_ascii_lowercase())
        && !id.is_empty()
        && id.len() <= 24
        && id.bytes().all(|b| b.is_ascii_digit())
    {
        Some((sf, id.to_owned()))
    } else {
        None
    }
}

fn extract_classical_artist_ref(url: &str, sf: &str) -> Option<String> {
    let path = url.split('?').next().unwrap_or("");
    let id = path.rsplit('/').next()?.trim();
    (!id.is_empty() && id.len() <= 24 && id.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("artist:{sf}:{id}"))
}

fn build_classical_work_title(item_title: &str, header: &Value) -> String {
    let hdr_title = header
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !hdr_title.is_empty() {
        // Combine work title with its catalogue number (e.g. "Op. 131", "WWV 86A")
        // while dropping long cycle/nickname suffixes after `·`.
        let sub_first = header
            .get("subtitle")
            .and_then(Value::as_str)
            .and_then(|s| s.split('·').next())
            .map(str::trim)
            .unwrap_or("");
        if !sub_first.is_empty()
            && !hdr_title
                .to_lowercase()
                .contains(&sub_first.to_lowercase())
        {
            return format!("{hdr_title}, {sub_first}");
        }
        return hdr_title.to_owned();
    }
    // Fallback: strip leading "<Composer>: " prefix from subheading title when present.
    let trimmed = item_title.trim();
    if let Some((_, rest)) = trimmed.split_once(": ") {
        let rest = rest.trim();
        if !rest.is_empty() {
            return rest.to_owned();
        }
    }
    trimmed.to_owned()
}

fn parse_classical_album(raw: &Value, sf: &str) -> ClassicalAlbumOverlay {
    let mut overlay = ClassicalAlbumOverlay::default();
    let Some(sections) = raw.get("sections").and_then(Value::as_array) else {
        return overlay;
    };

    for sec in sections {
        let sec_type = sec.get("type").and_then(Value::as_str).unwrap_or("");
        let items = sec
            .get("components")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| c.get("items").and_then(Value::as_array))
            .flatten();

        if sec_type == "track-list" {
            let mut current_work: Option<ClassicalWork> = None;
            let mut current_section: Option<String> = None;
            for item in items {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "subheading" | "heading" => {
                        let item_title = item.get("title").and_then(Value::as_str).unwrap_or("");
                        let header = item
                            .pointer("/action/header")
                            .or_else(|| item.pointer("/contextMenuAction/previewAction/header"));
                        let is_work = header.is_some_and(|h| {
                            h.get("type").and_then(Value::as_str) == Some("work")
                                || h.get("composerName").and_then(Value::as_str).is_some()
                        });
                        if let Some(hdr) = header.filter(|_| is_work) {
                            let work_title = build_classical_work_title(item_title, hdr);
                            let composer_name = hdr
                                .get("composerName")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            let composer_ref = hdr
                                .pointer("/composerAction/url")
                                .and_then(Value::as_str)
                                .and_then(|u| extract_classical_artist_ref(u, sf));
                            if let Some(ref c) = composer_name
                                && !overlay.composers.iter().any(|x| x.eq_ignore_ascii_case(c))
                            {
                                overlay.composers.push(c.clone());
                            }
                            if !work_title.is_empty() {
                                current_work = Some(ClassicalWork {
                                    work_title,
                                    composer_name,
                                    composer_ref,
                                });
                                current_section = None;
                            }
                        } else if current_work.is_some() {
                            let sec_title = item_title.trim();
                            if !sec_title.is_empty() {
                                current_section = Some(sec_title.to_owned());
                            }
                        }
                    }
                    "track" => {
                        let Some(tid) = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                        else {
                            continue;
                        };
                        let title = item
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let artist = item
                            .get("subtitle")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let mut artists = Vec::new();
                        if let Some(actions) = item.get("subtitleActions").and_then(Value::as_array) {
                            for act in actions {
                                let Some(name) = act
                                    .get("title")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                else {
                                    continue;
                                };
                                let mut entry = Map::new();
                                entry.insert("name".into(), json!(name));
                                entry.insert("roles".into(), json!(["MainArtist"]));
                                if let Some(aref) = act
                                    .get("url")
                                    .and_then(Value::as_str)
                                    .and_then(|u| extract_classical_artist_ref(u, sf))
                                {
                                    entry.insert("ref".into(), json!(aref));
                                }
                                artists.push(Value::Object(entry));
                            }
                        }
                        overlay.tracks.insert(
                            tid.to_owned(),
                            ClassicalTrackOverlay {
                                title,
                                artist,
                                artists,
                                work: current_work.as_ref().map(|w| w.work_title.clone()),
                                section: current_section.clone(),
                                composer: current_work.as_ref().and_then(|w| w.composer_name.clone()),
                                composer_ref: current_work
                                    .as_ref()
                                    .and_then(|w| w.composer_ref.clone()),
                            },
                        );
                    }
                    _ => {}
                }
            }
        } else if sec_type == "track-list-footer" {
            for item in items {
                if item.get("type").and_then(Value::as_str) == Some("recordLabel")
                    && let Some(lbl) = item
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    overlay.label = Some(lbl.to_owned());
                }
            }
        }
    }
    overlay
}

fn apply_classical_track_overlay(obj: &mut Map<String, Value>, ct: &ClassicalTrackOverlay) {
    if let Some(ref title) = ct.title {
        obj.insert("title".into(), json!(title));
    }
    if let Some(ref work) = ct.work {
        obj.insert("work".into(), json!(work));
    }
    if let Some(ref section) = ct.section {
        obj.insert("section".into(), json!(section));
    }
    if let Some(ref composer) = ct.composer {
        obj.insert("composer".into(), json!(composer));
        obj.insert("composers".into(), json!([composer]));
    }
    if let Some(ref cref) = ct.composer_ref {
        obj.insert("composer_ref".into(), json!(cref));
    }
    if !ct.artists.is_empty() {
        obj.insert("artists".into(), Value::Array(ct.artists.clone()));
    }
    if let Some(ref artist) = ct.artist
        && obj.get("artist").and_then(Value::as_str).unwrap_or("").is_empty()
    {
        obj.insert("artist".into(), json!(artist));
    }
}

fn apply_classical_album_overlay(album_card: &mut Value, overlay: &ClassicalAlbumOverlay) {
    let Some(obj) = album_card.as_object_mut() else {
        return;
    };
    // Ensure canonical "Classical" tag is present alongside any localized genre (e.g. "Clásica")
    // so the host always enables classical work/composer headers.
    let mut genres: Vec<String> = obj
        .get("genres")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    if !genres.iter().any(|g| g.eq_ignore_ascii_case("classical")) {
        genres.insert(0, "Classical".into());
        obj.insert("genre".into(), json!(genres.join(", ")));
        obj.insert("genres".into(), json!(genres));
    }
    if !overlay.composers.is_empty() {
        obj.insert("composers".into(), json!(overlay.composers));
        obj.insert("composer".into(), json!(overlay.composers.join(", ")));
    }
    if obj.get("label").is_none()
        && let Some(ref lbl) = overlay.label
    {
        obj.insert("label".into(), json!(lbl));
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_catalog_and_library_refs() {
        assert_eq!(
            parse_ref("track:us:1440857921@album:1440857781", Some("track")),
            Some(("track".into(), "us".into(), "1440857921".into()))
        );
        assert_eq!(
            parse_ref("playlist:mx:pl.u-abc123", Some("playlist")),
            Some(("playlist".into(), "mx".into(), "pl.u-abc123".into()))
        );
        assert_eq!(
            parse_ref("playlist:us:p.local123", Some("playlist")),
            Some(("playlist".into(), "us".into(), "p.local123".into()))
        );
        assert_eq!(
            parse_ref("album:us:l.libAlbum9", Some("album")),
            Some(("album".into(), "us".into(), "l.libAlbum9".into()))
        );
        assert_eq!(parse_ref("track:us:../bad", None), None);
        assert_eq!(parse_ref("track:usa:123", None), None);
    }

    #[test]
    fn card_preserves_audio_traits_without_inventing_aac_bit_depth() {
        let raw = json!({
            "id": "12345",
            "attributes": {
                "name": "Spatial Track",
                "artistName": "Artist",
                "albumName": "Album",
                "durationInMillis": 210000,
                "audioTraits": ["atmos", "lossless", "hi-res-lossless"],
                "artwork": {"url": "https://is1-ssl.mzstatic.com/image/thumb/{w}x{h}bb.{f}"}
            }
        });
        let c = card(&raw, "track", "us").unwrap();
        assert_eq!(c["quality"]["codec"], "alac");
        assert_eq!(c["quality"]["tier"], "hi_res");
        assert!(c["quality"].get("bits").is_none());
        assert_eq!(
            c["image"],
            "https://is1-ssl.mzstatic.com/image/thumb/600x600bb.jpg"
        );

        let aac_only = json!({
            "id": "67890",
            "attributes": {
                "name": "AAC Track",
                "artistName": "Artist",
                "audioTraits": ["spatial"]
            }
        });
        let c2 = card(&aac_only, "track", "us").unwrap();
        assert!(c2.get("quality").is_none());
        assert!(c2.get("available").is_none());
    }

    #[test]
    fn card_excludes_music_videos_from_audio_tracks() {
        let mv = json!({
            "id": "1576511299",
            "type": "music-videos",
            "attributes": {
                "name": "The Writing on the Wall",
                "artistName": "Iron Maiden",
                "playParams": {"id": "1576511299", "kind": "musicVideo"}
            }
        });
        assert!(card(&mv, "track", "mx").is_none());
        assert!(extract_catalog_song_id(&mv).is_none());

        let lib_mv = json!({
            "id": "i.mv123",
            "type": "library-music-videos",
            "attributes": {
                "name": "Bonus Video",
                "playParams": {"id": "i.mv123", "catalogId": "1576511299", "kind": "musicVideo"}
            }
        });
        assert!(card(&lib_mv, "track", "mx").is_none());
        assert!(extract_catalog_song_id(&lib_mv).is_none());
    }

    #[test]
    fn parses_classical_url_and_multi_movement_work_overlay() {
        assert_eq!(
            parse_classical_url("https://classical.music.apple.com/mx/album/405594276"),
            Some(("mx".into(), "405594276".into()))
        );
        assert_eq!(
            parse_classical_url("https://music.apple.com/mx/album/405594276"),
            None
        );

        let raw = json!({
            "sections": [
                {
                    "type": "track-list",
                    "components": [{
                        "type": "list",
                        "items": [
                            {
                                "type": "subheading",
                                "title": "Beethoven: String Quartet No. 14 in C-Sharp Minor, Op. 131",
                                "action": {
                                    "header": {
                                        "type": "work",
                                        "title": "String Quartet No. 14 in C-Sharp Minor",
                                        "subtitle": "Op. 131",
                                        "composerName": "Ludwig van Beethoven",
                                        "composerAction": {
                                            "url": "/query/view/mx/artist/1130028"
                                        }
                                    }
                                }
                            },
                            {
                                "type": "track",
                                "id": "1542065974",
                                "title": "I. Adagio, ma non troppo e molto espressivo (Live)",
                                "subtitle": "Leonard Bernstein, Vienna Philharmonic",
                                "subtitleActions": [
                                    {"title": "Leonard Bernstein", "url": "/query/view/mx/artist/269390"},
                                    {"title": "Vienna Philharmonic", "url": "/query/view/mx/artist/2355964"}
                                ]
                            },
                            {
                                "type": "subheading",
                                "title": "R. Wagner: Das Rheingold, WWV 86A",
                                "action": {
                                    "header": {
                                        "type": "work",
                                        "title": "Das Rheingold",
                                        "subtitle": "WWV 86A · “The Ring Cycle”",
                                        "composerName": "Richard Wagner",
                                        "composerAction": {
                                            "url": "/query/view/mx/artist/276997"
                                        }
                                    }
                                }
                            },
                            {
                                "type": "track",
                                "id": "405594461",
                                "title": "Entrance of the Gods into Valhalla",
                                "subtitle": "George Szell, The Cleveland Orchestra"
                            }
                        ]
                    }]
                },
                {
                    "type": "track-list-footer",
                    "components": [{
                        "type": "list",
                        "items": [{"type": "recordLabel", "title": "Deutsche Grammophon"}]
                    }]
                }
            ]
        });

        let overlay = parse_classical_album(&raw, "mx");
        let t1 = overlay.tracks.get("1542065974").unwrap();
        assert_eq!(
            t1.work.as_deref(),
            Some("String Quartet No. 14 in C-Sharp Minor, Op. 131")
        );
        assert_eq!(
            t1.title.as_deref(),
            Some("I. Adagio, ma non troppo e molto espressivo (Live)")
        );
        assert_eq!(t1.composer.as_deref(), Some("Ludwig van Beethoven"));
        assert_eq!(t1.composer_ref.as_deref(), Some("artist:mx:1130028"));
        assert_eq!(t1.artists.len(), 2);
        assert_eq!(t1.artists[0]["ref"], "artist:mx:269390");

        let t2 = overlay.tracks.get("405594461").unwrap();
        assert_eq!(t2.work.as_deref(), Some("Das Rheingold, WWV 86A"));
        assert_eq!(t2.composer.as_deref(), Some("Richard Wagner"));
        assert_eq!(t2.composer_ref.as_deref(), Some("artist:mx:276997"));

        let mut album = json!({"kind": "album", "ref": "album:mx:1542065971", "genres": ["Clásica", "Música"]});
        apply_classical_album_overlay(&mut album, &overlay);
        assert_eq!(album["genres"][0], "Classical");
        assert_eq!(album["label"], "Deutsche Grammophon");
        assert_eq!(album["composers"], json!(["Ludwig van Beethoven", "Richard Wagner"]));
    }

    #[test]
    fn normalizes_localized_genres_and_drops_umbrella_music_tag() {
        assert_eq!(
            normalize_genre_names(&[json!("Clásica"), json!("Música")]),
            vec!["Classical"]
        );
        assert_eq!(
            normalize_genre_names(&[json!("Bandas sonoras"), json!("Música")]),
            vec!["Soundtrack"]
        );
        assert_eq!(
            normalize_genre_names(&[json!("Klassik"), json!("Kammermusik"), json!("Musik")]),
            vec!["Classical", "Chamber Music"]
        );
        assert_eq!(
            normalize_genre_names(&[json!("Electrónica"), json!("House"), json!("Music")]),
            vec!["Electronic", "House"]
        );
        assert_eq!(
            normalize_genre_names(&[json!("Rock en Español"), json!("Música")]),
            vec!["Rock en Español"]
        );
        assert_eq!(
            normalize_genre_names(&[json!("Hip-Hop/Rap"), json!("Música")]),
            vec!["Hip Hop"]
        );
    }
}
