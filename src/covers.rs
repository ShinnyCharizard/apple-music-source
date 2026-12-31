//! On-demand 2x2 playlist cover collage generator served over the plugin's loopback
//! HTTP server whenever an Apple Music playlist has no explicit cover artwork.
//!
//! Design invariants:
//! - Only applies to playlists whose Apple Music metadata has no explicit `artwork`.
//! - Protected by a per-process random secret token, exact `Host: 127.0.0.1:<port>` check,
//!   and no `Origin` header (enforced in `streaming.rs`).
//! - Strictly allowlists `https://*.mzstatic.com` for every tile fetch and redirect hop.
//! - Uses single-flight deduplication, a bounded disk cache (`cache_dir/playlist-covers`,
//!   max 256 files, 24h TTL), and a 10-minute negative cache for empty playlists so
//!   Apple's API is never hammered.
//! - Zero changes required in the player core.

use crate::catalog::artwork_url_sized;
use crate::reporting::account_fingerprint;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{self, FilterType};
use image::{DynamicImage, RgbImage};
use am_api::ApiClient;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

const MAX_CACHE_FILES: usize = 256;
const CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const NEGATIVE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_TILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SEEDED_PLAYLISTS: usize = 256;
const CANVAS_SIDE: u32 = 600;
const TILE_SIDE: u32 = 300;
const JPEG_QUALITY: u8 = 86;

/// Generates, caches, and serves 600x600 2x2 JPEG playlist collages on demand.
pub struct PlaylistCovers {
    api: Arc<ApiClient>,
    cache_dir: PathBuf,
    secret: String,
    http: reqwest::blocking::Client,
    seeded: Mutex<HashMap<String, Vec<String>>>,
    negative: Mutex<HashMap<String, Instant>>,
    in_flight: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl PlaylistCovers {
    pub fn new(api: Arc<ApiClient>, cache_root: &Path) -> Result<Arc<Self>, String> {
        let cache_dir = cache_root.join("playlist-covers");
        let http = am_api::build_http_client(|| {
            reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(4))
                .timeout(Duration::from_secs(6))
                .redirect(reqwest::redirect::Policy::none())
                .https_only(true)
        })
        .map_err(|e| format!("could not build artwork HTTP client: {e}"))?;
        Ok(Arc::new(Self {
            api,
            cache_dir,
            secret: random_hex_secret(),
            http,
            seeded: Mutex::new(HashMap::new()),
            negative: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
        }))
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }

    /// Seeds up to 4 distinct artwork URLs already obtained by `playlist.get` so
    /// serving `/cover/...` avoids an extra Apple API round-trip.
    pub fn seed_tracks(&self, playlist_id: &str, raw_urls: Vec<String>) {
        let urls = dedupe_tile_urls(raw_urls);
        if urls.is_empty() {
            return;
        }
        let mut map = self.seeded.lock().unwrap();
        if map.len() >= MAX_SEEDED_PLAYLISTS && !map.contains_key(playlist_id) {
            map.clear();
        }
        map.insert(playlist_id.to_owned(), urls);
        self.negative.lock().unwrap().remove(playlist_id);
    }

    /// Invalidates cached cover artwork for a modified playlist (e.g. after `playlist.add`).
    pub fn invalidate(&self, playlist_id: &str) {
        self.seeded.lock().unwrap().remove(playlist_id);
        self.negative.lock().unwrap().remove(playlist_id);
        let path = self.cache_path(playlist_id);
        let _ = fs::remove_file(path);
    }

    /// Clears in-memory state on account change / logout.
    pub fn clear(&self) {
        self.seeded.lock().unwrap().clear();
        self.negative.lock().unwrap().clear();
    }

    /// Validates the request and returns a 600x600 JPEG collage (from disk cache or generated).
    pub fn serve(&self, secret: &str, sf: &str, playlist_id: &str) -> Option<Vec<u8>> {
        if !ct_eq(secret.as_bytes(), self.secret.as_bytes()) {
            return None;
        }
        if !valid_storefront(sf) || !valid_playlist_id(playlist_id) {
            return None;
        }

        let flight = {
            let mut map = self.in_flight.lock().unwrap();
            map.entry(playlist_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = flight.lock().unwrap();

        if let Some(bytes) = self.read_cached(playlist_id) {
            return Some(bytes);
        }
        if let Some(until) = self.negative.lock().unwrap().get(playlist_id).copied() {
            if until > Instant::now() {
                return None;
            }
        }

        let tile_urls = self.resolve_tile_urls(sf, playlist_id);
        if tile_urls.is_empty() {
            self.negative
                .lock()
                .unwrap()
                .insert(playlist_id.to_owned(), Instant::now() + NEGATIVE_TTL);
            return None;
        }

        let tiles = self.fetch_tiles(&tile_urls);
        let jpeg = compose_collage(&tiles)?;
        let _ = self.write_cached(playlist_id, &jpeg);
        Some(jpeg)
    }

    fn resolve_tile_urls(&self, sf: &str, playlist_id: &str) -> Vec<String> {
        if let Some(urls) = self.seeded.lock().unwrap().get(playlist_id).cloned()
            && !urls.is_empty()
        {
            return urls;
        }
        let is_lib = playlist_id.starts_with("p.");
        if is_lib && !self.api.has_user_token() {
            return Vec::new();
        }
        let path = if is_lib {
            format!("/v1/me/library/playlists/{playlist_id}/tracks?limit=25&include=catalog")
        } else {
            format!("/v1/catalog/{sf}/playlists/{playlist_id}/tracks?limit=25")
        };
        let Ok(page) = self.api.request_json("GET", &path, None, is_lib) else {
            return Vec::new();
        };
        let urls = extract_track_tile_urls(&page);
        if !urls.is_empty() {
            self.seed_tracks(playlist_id, urls.clone());
        }
        urls
    }

    fn fetch_tiles(&self, urls: &[String]) -> Vec<DynamicImage> {
        let mut results: Vec<Option<DynamicImage>> = vec![None; urls.len()];
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(urls.len());
            for url in urls {
                handles.push(s.spawn(move || self.download_tile(url)));
            }
            for (slot, handle) in results.iter_mut().zip(handles) {
                *slot = handle.join().ok().flatten();
            }
        });
        results.into_iter().flatten().collect()
    }

    fn download_tile(&self, initial_url: &str) -> Option<DynamicImage> {
        let mut current = Url::parse(initial_url).ok()?;
        for _ in 0..4 {
            if !is_allowed_artwork_url(&current) {
                return None;
            }
            let mut resp = self.http.get(current.as_str()).send().ok()?;
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let loc = resp.headers().get("location")?.to_str().ok()?;
                current = current.join(loc).ok()?;
                continue;
            }
            if status != 200 {
                return None;
            }
            let mut buf = Vec::new();
            resp.by_ref()
                .take((MAX_TILE_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .ok()?;
            if buf.is_empty() || buf.len() > MAX_TILE_BYTES {
                return None;
            }
            let img = image::load_from_memory(&buf).ok()?;
            if img.width() == 0 || img.height() == 0 || img.width() > 4096 || img.height() > 4096 {
                return None;
            }
            return Some(img);
        }
        None
    }

    fn cache_path(&self, playlist_id: &str) -> PathBuf {
        let tok = self.api.media_user_token();
        let acct = if tok.is_empty() {
            "anon".to_owned()
        } else {
            account_fingerprint(&tok)[..16].to_owned()
        };
        let mut h = Sha256::new();
        h.update(acct.as_bytes());
        h.update(b":");
        h.update(playlist_id.as_bytes());
        let name = format!("{:x}.jpg", h.finalize());
        self.cache_dir.join(name)
    }

    fn read_cached(&self, playlist_id: &str) -> Option<Vec<u8>> {
        let path = self.cache_path(playlist_id);
        let meta = fs::metadata(&path).ok()?;
        let modified = meta.modified().ok()?;
        if modified.elapsed().ok()? > CACHE_TTL {
            let _ = fs::remove_file(&path);
            return None;
        }
        fs::read(&path).ok().filter(|b| b.len() >= 16)
    }

    fn write_cached(&self, playlist_id: &str, bytes: &[u8]) -> Result<(), String> {
        ensure_private_dir(&self.cache_dir)?;
        let path = self.cache_path(playlist_id);
        let tmp = path.with_extension("tmp");
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .map_err(|e| format!("could not write playlist cover: {e}"))?;
        f.write_all(bytes)
            .map_err(|e| format!("could not write playlist cover: {e}"))?;
        let _ = f.sync_all();
        drop(f);
        fs::rename(&tmp, &path).map_err(|e| format!("could not finalize playlist cover: {e}"))?;
        self.prune_cache();
        Ok(())
    }

    fn prune_cache(&self) {
        let Ok(entries) = fs::read_dir(&self.cache_dir) else {
            return;
        };
        let mut files: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("jpg") {
                    return None;
                }
                let m = e.metadata().ok()?.modified().ok()?;
                Some((m, p))
            })
            .collect();
        if files.len() <= MAX_CACHE_FILES {
            return;
        }
        files.sort_by_key(|(m, _)| *m);
        let drop_count = files.len() - MAX_CACHE_FILES;
        for (_, p) in files.into_iter().take(drop_count) {
            let _ = fs::remove_file(p);
        }
    }
}

/// Composes 1..4 decoded track covers into a 600x600 RGB JPEG.
/// - 1 cover -> crisp 600x600 single cover
/// - 2 covers -> 2x2 checkerboard `[0, 1; 1, 0]`
/// - 3 covers -> 2x2 grid `[0, 1; 2, 0]`
/// - 4+ covers -> 2x2 grid `[0, 1; 2, 3]`
pub fn compose_collage(tiles: &[DynamicImage]) -> Option<Vec<u8>> {
    if tiles.is_empty() {
        return None;
    }
    let canvas: RgbImage = if tiles.len() == 1 {
        tiles[0]
            .resize_to_fill(CANVAS_SIDE, CANVAS_SIDE, FilterType::Triangle)
            .to_rgb8()
    } else {
        let thumbs: Vec<RgbImage> = tiles
            .iter()
            .take(4)
            .map(|img| {
                img.resize_to_fill(TILE_SIDE, TILE_SIDE, FilterType::Triangle)
                    .to_rgb8()
            })
            .collect();
        let order: [usize; 4] = match thumbs.len() {
            2 => [0, 1, 1, 0],
            3 => [0, 1, 2, 0],
            _ => [0, 1, 2, 3],
        };
        let mut out = RgbImage::new(CANVAS_SIDE, CANVAS_SIDE);
        let positions: [(i64, i64); 4] = [
            (0, 0),
            (i64::from(TILE_SIDE), 0),
            (0, i64::from(TILE_SIDE)),
            (i64::from(TILE_SIDE), i64::from(TILE_SIDE)),
        ];
        for (slot, (x, y)) in positions.into_iter().enumerate() {
            imageops::overlay(&mut out, &thumbs[order[slot]], x, y);
        }
        out
    };

    let mut jpeg = Vec::with_capacity(48 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY);
    enc.encode_image(&canvas).ok()?;
    Some(jpeg)
}

/// Extracts up to 4 distinct `300x300` `*.mzstatic.com` artwork URLs from a tracks API page.
pub fn extract_track_tile_urls(page: &Value) -> Vec<String> {
    let mut raw_urls = Vec::new();
    for row in page
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let art = row
            .pointer("/relationships/catalog/data/0/attributes/artwork/url")
            .or_else(|| row.pointer("/attributes/artwork/url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !art.is_empty() {
            raw_urls.push(art.to_owned());
        }
    }
    dedupe_tile_urls(raw_urls)
}

fn dedupe_tile_urls(raw_urls: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_urls {
        let sized = artwork_url_sized(&raw, TILE_SIDE);
        if sized.is_empty() {
            continue;
        }
        if seen.insert(sized.clone()) {
            out.push(sized);
            if out.len() == 4 {
                break;
            }
        }
    }
    out
}

fn is_allowed_artwork_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && (host.ends_with(".mzstatic.com") || host == "mzstatic.com")
}

fn valid_storefront(sf: &str) -> bool {
    sf.len() == 2 && sf.bytes().all(|b| b.is_ascii_lowercase())
}

fn valid_playlist_id(id: &str) -> bool {
    (id.starts_with("p.") || id.starts_with("pl."))
        && id.len() <= 104
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn random_hex_secret() -> String {
    let mut buf = [0u8; 16];
    let filled = FileRandom::fill(&mut buf);
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut h = Sha256::new();
        h.update(nanos.to_le_bytes());
        h.update(std::process::id().to_le_bytes());
        buf.copy_from_slice(&h.finalize()[..16]);
    }
    let mut out = String::with_capacity(32);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

struct FileRandom;
impl FileRandom {
    fn fill(buf: &mut [u8]) -> bool {
        if rustls::crypto::aws_lc_rs::default_provider()
            .secure_random
            .fill(buf)
            .is_ok()
        {
            return true;
        }
        #[cfg(unix)]
        {
            if let Ok(mut f) = fs::File::open("/dev/urandom") {
                return f.read_exact(buf).is_ok();
            }
        }
        false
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
        .map_err(|e| format!("could not create cover cache dir {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn solid(r: u8, g: u8, b: u8) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_pixel(64, 64, Rgb([r, g, b])))
    }

    #[test]
    fn composes_single_and_2x2_collages_into_600x600_jpegs() {
        assert!(compose_collage(&[]).is_none());

        // 1 tile -> solid red 600x600
        let one = compose_collage(&[solid(220, 20, 20)]).unwrap();
        let img1 = image::load_from_memory(&one).unwrap().to_rgb8();
        assert_eq!(img1.dimensions(), (600, 600));
        assert!(img1.get_pixel(300, 300)[0] > 180);

        // 2 tiles -> checkerboard [red, blue; blue, red]
        let two = compose_collage(&[solid(220, 20, 20), solid(20, 20, 220)]).unwrap();
        let img2 = image::load_from_memory(&two).unwrap().to_rgb8();
        assert_eq!(img2.dimensions(), (600, 600));
        assert!(img2.get_pixel(150, 150)[0] > 180); // TL red
        assert!(img2.get_pixel(450, 150)[2] > 180); // TR blue
        assert!(img2.get_pixel(150, 450)[2] > 180); // BL blue
        assert!(img2.get_pixel(450, 450)[0] > 180); // BR red

        // 4 tiles -> [red, green; blue, yellow]
        let four = compose_collage(&[
            solid(220, 20, 20),
            solid(20, 220, 20),
            solid(20, 20, 220),
            solid(220, 220, 20),
        ])
        .unwrap();
        let img4 = image::load_from_memory(&four).unwrap().to_rgb8();
        assert_eq!(img4.dimensions(), (600, 600));
        assert!(img4.get_pixel(150, 150)[0] > 180); // TL red
        assert!(img4.get_pixel(450, 150)[1] > 180); // TR green
        assert!(img4.get_pixel(150, 450)[2] > 180); // BL blue
        let br = img4.get_pixel(450, 450);
        assert!(br[0] > 180 && br[1] > 180 && br[2] < 80); // BR yellow
    }

    #[test]
    fn dedupes_and_sizes_mzstatic_track_artworks() {
        let page = serde_json::json!({
            "data": [
                {"attributes": {"artwork": {"url": "https://is1-ssl.mzstatic.com/image/thumb/a/{w}x{h}bb.{f}"}}},
                {"attributes": {"artwork": {"url": "https://is1-ssl.mzstatic.com/image/thumb/a/{w}x{h}bb.{f}"}}},
                {"attributes": {"artwork": {"url": "https://evil.example/a/{w}x{h}.{f}"}}},
                {"relationships": {"catalog": {"data": [{"attributes": {"artwork": {"url": "https://is2-ssl.mzstatic.com/image/thumb/b/{w}x{h}bb.{f}"}}}]}}}
            ]
        });
        let urls = extract_track_tile_urls(&page);
        assert_eq!(
            urls,
            vec![
                "https://is1-ssl.mzstatic.com/image/thumb/a/300x300bb.jpg",
                "https://is2-ssl.mzstatic.com/image/thumb/b/300x300bb.jpg"
            ]
        );
    }
}
