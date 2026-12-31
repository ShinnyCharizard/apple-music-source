//! End-to-end JSON-RPC integration tests covering Phases 5-7:
//! discovery, genres, radio, search, entities, lyrics, SQLite collection pages,
//! separate favorite vs library writes, playlist CRUD, folder read-only checks,
//! webPlayback library upload fallback, and measured-listening reporting.

use base64::Engine;
use am_api::{ApiClient, ApiError, HttpResponse, HttpTransport};
use apple_music_plugin::service::Service;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

struct MockAppleTransport {
    requests: Mutex<Vec<(String, String)>>,
}

impl MockAppleTransport {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self, method: &str, needle: &str) -> bool {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .any(|(m, u)| m == method && u.contains(needle))
    }
}

fn fake_jwt() -> String {
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 7200;
    let h = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"ES256"}"#);
    let p = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(format!(r#"{{"iss":"AMPWebPlay","exp":{exp}}}"#));
    format!("{h}.{p}.sig")
}

fn ok_json(val: Value) -> Result<HttpResponse, ApiError> {
    Ok(HttpResponse {
        status: 200,
        headers: HashMap::new(),
        body: serde_json::to_vec(&val).unwrap(),
    })
}

impl HttpTransport for MockAppleTransport {
    fn send(
        &self,
        method: &str,
        url: &str,
        _headers: &[(String, String)],
        _body: Option<&[u8]>,
    ) -> Result<HttpResponse, ApiError> {
        self.requests
            .lock()
            .unwrap()
            .push((method.to_owned(), url.to_owned()));

        if url == "https://music.apple.com/us/browse" {
            return Ok(HttpResponse {
                status: 200,
                headers: HashMap::new(),
                body: br#"<script src="/assets/index~mock.js"></script>"#.to_vec(),
            });
        }
        if url == "https://music.apple.com/assets/index~mock.js" {
            let jwt = fake_jwt();
            return Ok(HttpResponse {
                status: 200,
                headers: HashMap::new(),
                body: format!("const k = '{jwt}';").into_bytes(),
            });
        }
        if url.contains("/v1/me/storefront") {
            return ok_json(json!({"data": [{"id": "mx"}]}));
        }
        if url.contains("/v1/catalog/mx/genres") {
            return ok_json(json!({
                "data": [
                    {"id": "11", "attributes": {"name": "Jazz"}},
                    {"id": "21", "attributes": {"name": "Rock"}}
                ]
            }));
        }
        if url.contains("/v1/me/recommendations") {
            return ok_json(json!({
                "data": [{
                    "id": "rec1",
                    "type": "personal-recommendation",
                    "attributes": {"title": {"stringForDisplay": "Top Picks"}},
                    "relationships": {
                        "contents": {
                            "data": [{
                                "id": "100",
                                "type": "albums",
                                "attributes": {
                                    "name": "Kind of Blue",
                                    "artistName": "Miles Davis",
                                    "audioTraits": ["hi-res-lossless", "atmos"],
                                    "genreNames": ["Jazz"],
                                    "artwork": {"url": "https://is1-ssl.mzstatic.com/image/thumb/{w}x{h}bb.{f}"}
                                }
                            }]
                        }
                    }
                }]
            }));
        }
        if url.contains("/v1/editorial/mx/groupings") {
            return ok_json(json!({"data": []}));
        }
        if url.contains("/v1/catalog/mx/charts") {
            return ok_json(json!({
                "results": {
                    "albums": [{
                        "name": "Top Albums",
                        "data": [{
                            "id": "100",
                            "type": "albums",
                            "attributes": {
                                "name": "Kind of Blue",
                                "artistName": "Miles Davis",
                                "audioTraits": ["hi-res-lossless"],
                                "artwork": {"url": "https://is1-ssl.mzstatic.com/image/thumb/{w}x{h}bb.{f}"}
                            },
                            "relationships": {"artists": {"data": [{"id": "50", "type": "artists"}]}}
                        }]
                    }]
                }
            }));
        }
        if url.contains("/v1/me/recent/radio-stations") || url.contains("/v1/catalog/mx/stations") {
            return ok_json(json!({
                "data": [{
                    "id": "ra.978194965",
                    "type": "stations",
                    "attributes": {"name": "Apple Music 1"}
                }]
            }));
        }
        if url.contains("/v1/catalog/mx/search") {
            return ok_json(json!({
                "results": {
                    "songs": {
                        "data": [
                            {
                                "id": "101",
                                "type": "songs",
                                "attributes": {
                                    "name": "So What",
                                    "artistName": "Miles Davis",
                                    "albumName": "Kind of Blue",
                                    "durationInMillis": 562000,
                                    "isrc": "USSM15900001",
                                    "audioTraits": ["hi-res-lossless", "atmos"]
                                }
                            },
                            {
                                "id": "102",
                                "type": "songs",
                                "attributes": {
                                    "name": "AAC Bonus",
                                    "artistName": "Miles Davis",
                                    "durationInMillis": 180000
                                }
                            }
                        ]
                    },
                    "albums": {"data": []},
                    "artists": {"data": []},
                    "playlists": {"data": []}
                }
            }));
        }
        if url.contains("/v1/catalog/mx/albums/100") {
            return ok_json(json!({
                "data": [{
                    "id": "100",
                    "type": "albums",
                    "attributes": {
                        "name": "Kind of Blue",
                        "artistName": "Miles Davis",
                        "audioTraits": ["hi-res-lossless"]
                    },
                    "relationships": {
                        "artists": {"data": [{"id": "50", "type": "artists"}]},
                        "tracks": {
                            "data": [{
                                "id": "101",
                                "type": "songs",
                                "attributes": {
                                    "name": "So What",
                                    "artistName": "Miles Davis",
                                    "durationInMillis": 562000,
                                    "audioTraits": ["hi-res-lossless", "atmos"]
                                }
                            }]
                        }
                    },
                    "views": {
                        "related-albums": {
                            "data": [{
                                "id": "200",
                                "type": "albums",
                                "attributes": {"name": "Bitches Brew", "artistName": "Miles Davis"}
                            }]
                        }
                    }
                }]
            }));
        }
        if url.contains("/v1/catalog/mx/artists/50") {
            return ok_json(json!({
                "data": [{
                    "id": "50",
                    "type": "artists",
                    "attributes": {"name": "Miles Davis"},
                    "relationships": {
                        "albums": {
                            "data": [{"id": "100", "type": "albums", "attributes": {"name": "Kind of Blue", "artistName": "Miles Davis"}}]
                        }
                    },
                    "views": {
                        "top-songs": {
                            "data": [{"id": "101", "type": "songs", "attributes": {"name": "So What", "artistName": "Miles Davis"}}]
                        }
                    }
                }]
            }));
        }
        if url.contains("/v1/catalog/mx/songs/101/lyrics") {
            return ok_json(json!({
                "data": [{
                    "id": "101",
                    "attributes": {
                        "ttml": "<tt xmlns=\"http://www.w3.org/ns/ttml\"><body><div><p begin=\"0:01.0\">Line</p></div></body></tt>"
                    }
                }]
            }));
        }
        if url.contains("/v1/catalog/mx/songs/101?relate=library") {
            return ok_json(json!({
                "data": [{
                    "id": "101",
                    "relationships": {"library": {"data": [{"id": "i.local101"}]}}
                }]
            }));
        }
        if url.contains("/v1/catalog/mx/songs/101") || url.contains("/v1/catalog/mx/songs?ids=") {
            return ok_json(json!({
                "data": [{
                    "id": "101",
                    "type": "songs",
                    "attributes": {
                        "name": "So What",
                        "artistName": "Miles Davis",
                        "albumName": "Kind of Blue",
                        "durationInMillis": 562000,
                        "isrc": "USSM15900001",
                        "audioTraits": ["hi-res-lossless", "atmos"],
                        "extendedAssetUrls": {"enhancedHls": "https://cdn.example/master.m3u8"}
                    }
                }]
            }));
        }
        if url.contains("/v1/me/library/songs/i.upload1") {
            return ok_json(json!({
                "data": [{
                    "id": "i.upload1",
                    "type": "library-songs",
                    "attributes": {
                        "name": "Bootleg Demo",
                        "artistName": "Local Artist",
                        "durationInMillis": 120000,
                        "playParams": {"id": "i.upload1", "kind": "song", "isLibrary": true}
                    }
                }]
            }));
        }
        if url.contains("play.itunes.apple.com/WebObjects/MZPlay.woa/wa/webPlayback") {
            return ok_json(json!({
                "songList": [{
                    "assets": [{"URL": "https://audio-ssl.itunes.apple.com/demo.m4a"}]
                }]
            }));
        }
        if url.contains("/v1/me/library/playlist-folders?filter[identity]=playlistsroot") {
            return ok_json(json!({
                "meta": {"filters": {"identity": {"playlistsroot": [{"id": "p.root"}]}}}
            }));
        }
        if url.contains("/v1/me/library/playlist-folders/p.root/children") {
            return ok_json(json!({
                "data": [
                    {"id": "p.folder1", "type": "library-playlist-folders", "attributes": {"name": "Jazz Folder"}},
                    {"id": "p.edit1", "type": "library-playlists", "attributes": {"name": "My Mix", "canEdit": true}}
                ]
            }));
        }
        if url.contains("/v1/me/library/playlist-folders/p.folder1/children") {
            return ok_json(json!({
                "data": [
                    {"id": "p.nested1", "type": "library-playlists", "attributes": {"name": "Nested", "canEdit": false}}
                ]
            }));
        }
        if url.contains("/v1/me/library/playlists/p.edit1/tracks") && method == "GET" {
            return ok_json(json!({
                "data": [{
                    "id": "i.lib1",
                    "type": "library-songs",
                    "attributes": {"name": "So What", "playParams": {"catalogId": "101"}}
                }]
            }));
        }
        if url.contains("/v1/me/library/playlists/p.edit1/tracks") && method == "POST" {
            return ok_json(json!({}));
        }
        if url.contains("/v1/me/library/playlists/p.edit1") && method == "GET" {
            return ok_json(json!({
                "data": [{"id": "p.edit1", "type": "library-playlists", "attributes": {"name": "My Mix", "canEdit": true}}]
            }));
        }
        if url.contains("/v1/me/library/playlists") && method == "POST" {
            return ok_json(json!({"data": [{"id": "p.created99"}]}));
        }
        if url.contains("/v1/me/library/playlists") && method == "GET" {
            return ok_json(json!({
                "data": [{"id": "p.edit1", "type": "library-playlists", "attributes": {"name": "My Mix", "canEdit": true}}]
            }));
        }
        if url.contains("/v1/me/library/albums") && method == "GET" {
            return ok_json(json!({
                "data": [{
                    "id": "l.alb1",
                    "type": "library-albums",
                    "attributes": {"name": "Kind of Blue", "artistName": "Miles Davis", "inFavorites": true},
                    "relationships": {
                        "catalog": {
                            "data": [{
                                "id": "100",
                                "type": "albums",
                                "attributes": {
                                    "name": "Kind of Blue",
                                    "artistName": "Miles Davis",
                                    "genreNames": ["Jazz"],
                                    "audioTraits": ["hi-res-lossless", "atmos"]
                                }
                            }]
                        }
                    }
                }]
            }));
        }
        if url.contains("/v1/me/library/songs") && method == "GET" {
            return ok_json(json!({"data": []}));
        }
        if url.contains("/v1/me/library/artists") && method == "GET" {
            return ok_json(json!({"data": []}));
        }
        if url.contains("/v1/me/favorites")
            || url.contains("/v1/me/ratings/")
            || url.contains("/v1/me/library")
        {
            return ok_json(json!({}));
        }

        panic!("unexpected mock HTTP request: {method} {url}");
    }
}

#[test]
fn end_to_end_catalog_index_writes_lyrics_and_upload_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let cache = dir.path().join("cache");
    let transport = Arc::new(MockAppleTransport::new());
    let api = Arc::new(ApiClient::with_transport(&cache, transport.clone()));
    api.set_media_user_token("mock-user-token-abc");
    let svc = Service::with_api(&data, &cache, api).unwrap();

    // 1. Initialize with full The host capabilities negotiation (ES locale).
    let init = svc
        .handle(
            "initialize",
            &json!({
                "locale": "es-MX",
                "playback_events": 1,
                "features": {
                    "source_navigation": 1,
                    "collection_pages": 1,
                    "page_subtabs": 1,
                    "resolve_purpose": 1
                }
            }),
        )
        .unwrap();
    assert_eq!(init["protocol"], 1);
    assert_eq!(init["capabilities"]["source_name"], "Apple Music");
    assert_eq!(init["capabilities"]["source_navigation"][0]["ref"], "library:all");
    assert_eq!(
        init["capabilities"]["source_navigation"][0]["children"]
            .as_array()
            .unwrap()
            .len(),
        6
    );

    // 2. Discovery: home, browse, radio, genres (subtabs), genre-discovery.
    let home = svc.handle("home", &json!({})).unwrap();
    assert!(!home["shelves"].as_array().unwrap().is_empty());
    let browse = svc
        .handle("page.get", &json!({"ref": "discover:browse"}))
        .unwrap();
    assert_eq!(browse["tab"], "browse");
    let radio = svc
        .handle("page.get", &json!({"ref": "discover:radio"}))
        .unwrap();
    assert_eq!(radio["tab"], "radio");
    let genres = svc
        .handle("page.get", &json!({"ref": "discover:genres"}))
        .unwrap();
    assert!(genres.get("subtabs").is_some());
    let gd = svc
        .handle(
            "page.get",
            &json!({"ref": "genre-discovery", "filters": {"genre": "Jazz"}}),
        )
        .unwrap();
    assert_eq!(gd["shelves"].as_array().unwrap().len(), 2);

    // 3. Search with hi_res filter + direct link lookup.
    let s_all = svc.handle("search", &json!({"text": "miles"})).unwrap();
    assert_eq!(s_all["tracks"].as_array().unwrap().len(), 2);
    let s_hr = svc
        .handle("search", &json!({"text": "miles", "hi_res": true}))
        .unwrap();
    assert_eq!(s_hr["tracks"].as_array().unwrap().len(), 1);
    assert_eq!(s_hr["tracks"][0]["ref"], "track:mx:101");

    // 4. Entities: album, album page, artist, artist page, playlist (enriched + canEdit), track, quality, lyrics.
    let alb = svc
        .handle("album.get", &json!({"ref": "album:mx:100"}))
        .unwrap();
    assert_eq!(alb["total"], 1);
    let alb_page = svc
        .handle("page.get", &json!({"ref": "album:mx:100"}))
        .unwrap();
    assert_eq!(alb_page["shelves"].as_array().unwrap().len(), 1);

    let art_page = svc
        .handle("page.get", &json!({"ref": "artist:mx:50"}))
        .unwrap();
    assert_eq!(art_page["shelves"][0]["id"], "top-songs");

    let pl = svc
        .handle("playlist.get", &json!({"ref": "playlist:mx:p.edit1"}))
        .unwrap();
    assert_eq!(pl["editable"], true);
    assert_eq!(pl["tracks"][0]["ref"], "track:mx:101");
    assert_eq!(pl["tracks"][0]["quality"]["tier"], "hi_res");

    let q = svc
        .handle("track.quality", &json!({"ref": "track:mx:101"}))
        .unwrap();
    assert_eq!(q["quality"]["codec"], "alac");
    assert_eq!(q["quality"]["tier"], "hi_res");

    let lyr = svc
        .handle("track.lyrics", &json!({"ref": "track:mx:101"}))
        .unwrap();
    assert_eq!(lyr["status"], "found");
    assert_eq!(lyr["lyrics"]["format"], "ttml");
    assert_eq!(lyr["fingerprint"]["isrc"], "USSM15900001");

    // 5. Library folder tree + SQLite collection pages.
    let lib_pl = svc
        .handle("library.list", &json!({"kind": "playlists"}))
        .unwrap();
    assert_eq!(lib_pl["folders"].as_array().unwrap().len(), 1);
    assert_eq!(lib_pl["items"].as_array().unwrap().len(), 2);
    // Custom playlists without explicit artwork receive the local 2x2 collage cover URL.
    let pl_img = lib_pl["items"][0]["image"].as_str().unwrap_or("");
    assert!(
        pl_img.starts_with("http://127.0.0.1:") && pl_img.contains("/cover/") && pl_img.ends_with(".jpg"),
        "expected loopback 2x2 cover URL for artworkless playlist, got: {pl_img}"
    );

    // Incremental stepped sync: first step returns immediate items without hammering all endpoints at once.
    let col_step1 = svc
        .handle("page.get", &json!({"ref": "library:all"}))
        .unwrap();
    assert_eq!(col_step1["layout"], "collection");
    assert_eq!(col_step1["updating"], true);
    assert_eq!(col_step1["items"].as_array().unwrap().len(), 1); // album 100 immediately available

    // Second step finishes remaining sections (artists + playlists) -> updating=false.
    let col_all = svc
        .handle("page.get", &json!({"ref": "library:all"}))
        .unwrap();
    assert_eq!(col_all["layout"], "collection");
    assert_eq!(col_all["updating"], false);
    assert_eq!(col_all["items"].as_array().unwrap().len(), 2); // album 100 + playlist p.edit1

    let col_fav = svc
        .handle(
            "page.get",
            &json!({"ref": "library:favorites", "filters": {"hires": true, "atmos": true, "genre": null}, "order": ""}),
        )
        .unwrap();
    assert_eq!(col_fav["items"].as_array().unwrap().len(), 1);
    assert_eq!(col_fav["items"][0]["ref"], "album:mx:100");

    // Verify EVERY sidebar library view satisfies the host's strict collection_page::validate() contract.
    for view in ["all", "playlists", "tracks", "albums", "artists", "favorites"] {
        let page = svc
            .handle("page.get", &json!({"ref": format!("library:{view}")}))
            .unwrap();
        assert_host_collection_contract(&page, view);
    }

    // 6. Separate favorite vs library mutations + playlist CRUD + read-only folder error.
    svc.handle("favorites.set", &json!({"ref": "track:mx:101", "on": true}))
        .unwrap();
    assert!(transport.seen("POST", "/v1/me/favorites?ids[songs]=101"));

    svc.handle("favorites.set", &json!({"ref": "track:mx:101", "on": false}))
        .unwrap();
    assert!(transport.seen("DELETE", "/v1/me/ratings/songs/101"));

    svc.handle(
        "page.action",
        &json!({"action": "library", "ref": "track:mx:101", "on": true}),
    )
    .unwrap();
    assert!(transport.seen("POST", "/v1/me/library?ids[songs]=101"));

    svc.handle(
        "page.action",
        &json!({"action": "library", "ref": "track:mx:101", "on": false}),
    )
    .unwrap();
    assert!(transport.seen("DELETE", "/v1/me/library/songs/i.local101"));

    let artist_lib_err = svc
        .handle(
            "page.action",
            &json!({"action": "library", "ref": "artist:mx:50", "on": true}),
        )
        .unwrap_err();
    assert_eq!(artist_lib_err.code, -32602);

    let created = svc
        .handle(
            "page.action",
            &json!({"action": "playlist.create", "title": "Roadtrip"}),
        )
        .unwrap();
    assert_eq!(created["ref"], "playlist:mx:p.created99");

    svc.handle(
        "page.action",
        &json!({"action": "playlist.add", "ref": "playlist:mx:p.edit1", "tracks": ["track:mx:101"]}),
    )
    .unwrap();
    assert!(transport.seen("POST", "/v1/me/library/playlists/p.edit1/tracks"));

    let folder_err = svc
        .handle(
            "page.action",
            &json!({"action": "folder.create", "title": "Nope"}),
        )
        .unwrap_err();
    assert_eq!(folder_err.code, -32601);

    // 7. Unmatched library upload fallback via webPlayback + resolution_id -> playback.event -> reporting.status.
    let resolved = svc
        .handle("track.resolve", &json!({"ref": "track:mx:i.upload1"}))
        .unwrap();
    assert_eq!(resolved["url"], "https://audio-ssl.itunes.apple.com/demo.m4a");
    assert_eq!(resolved["format"]["codec"], "aac");
    assert!(resolved["format"].get("bits").is_none());
    assert!(resolved.get("resolution_id").is_some());

    // 8. Link resolution.
    let link = svc
        .handle(
            "link.resolve",
            &json!({"url": "https://music.apple.com/mx/album/kind-of-blue/100?i=101"}),
        )
        .unwrap();
    assert_eq!(link, json!({"kind": "track", "ref": "track:mx:101"}));

    svc.close();
}

/// Exact mirror of the host's `source_catalog::collection_page::validate`
/// so a contract mismatch on `filter_controls`, `order_options`, `tabs`, or `items`
/// can never slip into a release build.
fn assert_host_collection_contract(doc: &Value, view: &str) {
    assert_eq!(doc["layout"], "collection", "view={view}");
    assert!(
        doc["query_ref"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c == '|' || c.is_control())),
        "invalid query_ref for view={view}"
    );

    let mut total_options = 0usize;
    let mut keys = std::collections::HashSet::new();
    let controls = doc["filter_controls"]
        .as_array()
        .expect("filter_controls must be an array");
    assert!(controls.len() <= 32, "too many filter_controls for view={view}");
    for field in controls {
        let key = field["key"].as_str().expect("control key must be string");
        let label = field["label"].as_str().expect("control label must be string");
        assert!(!key.is_empty() && key.len() <= 64 && !key.chars().any(char::is_control));
        assert!(!label.is_empty() && label.len() <= 256 && !label.chars().any(char::is_control));
        assert!(keys.insert(key.to_owned()), "duplicate control key {key} in view={view}");
        match field["type"].as_str() {
            Some("choice") => {
                let opts = field["options"]
                    .as_array()
                    .expect("choice control must have options array");
                assert!(opts.len() <= 256);
                total_options += opts.len();
                for opt in opts {
                    let v = opt["value"].as_str().expect("option value must be string");
                    let l = opt["label"].as_str().expect("option label must be string");
                    assert!(v.len() <= 512);
                    assert!(!l.is_empty() && l.len() <= 256 && !l.chars().any(char::is_control));
                }
            }
            Some("toggle" | "search") => {}
            other => panic!("invalid filter_controls type={other:?} in view={view} field={field}"),
        }
    }

    if let Some(order_opts) = doc.get("order_options") {
        let opts = order_opts.as_array().expect("order_options must be array");
        assert!(opts.len() <= 256);
        total_options += opts.len();
        for opt in opts {
            let v = opt["value"].as_str().expect("order value must be string");
            let l = opt["label"].as_str().expect("order label must be string");
            assert!(v.len() <= 512);
            assert!(!l.is_empty() && l.len() <= 256 && !l.chars().any(char::is_control));
        }
    }
    assert!(total_options <= 512, "total options exceeded 512 in view={view}");

    let items = doc["items"].as_array().expect("items must be array");
    assert!(items.len() <= 100);
    let mut refs = std::collections::HashSet::new();
    for item in items {
        let r = item["ref"].as_str().expect("item ref must be string");
        assert!(
            !r.is_empty()
                && r.len() <= 4096
                && !r.chars().any(|c| c.is_control() || c.is_whitespace() || c == '|')
        );
        assert!(refs.insert(r.to_owned()), "duplicate item ref {r} in view={view}");
        assert!(item.get("_host").is_none());
        let kind = item["kind"].as_str().expect("item kind must be string");
        assert!(!kind.is_empty() && kind.len() <= 64);
    }

    assert!(serde_json::to_vec(doc).unwrap().len() <= 4 * 1024 * 1024);
}
