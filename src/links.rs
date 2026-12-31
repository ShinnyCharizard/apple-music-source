//! Apple Music link classification for the host's `link.resolve`.
//!
//! Claims `music.apple.com`, `itunes.apple.com`, and `applemusic://` URLs; returns
//! `null` for all other hosts so The host can ask other sources.

use serde_json::{json, Value};
use url::Url;

pub fn link_target(address: &str) -> Value {
    let Ok(parsed) = Url::parse(address.trim()) else {
        return Value::Null;
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let mut parts: Vec<String> = Vec::new();
    if parsed.scheme() == "applemusic" {
        if !host.is_empty() {
            parts.push(host);
        }
        parts.extend(
            parsed
                .path()
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        );
    } else if matches!(parsed.scheme(), "http" | "https")
        && (host == "music.apple.com" || host == "itunes.apple.com")
    {
        parts.extend(
            parsed
                .path()
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        );
    } else {
        return Value::Null;
    }

    if parts.is_empty() {
        return Value::Null;
    }

    // Optional two-letter storefront prefix (e.g. /us/album/... or /mx/song/...).
    let (sf, rest) = if parts[0].len() == 2 && parts[0].bytes().all(|b| b.is_ascii_alphabetic()) {
        (parts[0].to_ascii_lowercase(), &parts[1..])
    } else {
        ("us".to_owned(), parts.as_slice())
    };
    if rest.len() < 2 {
        return Value::Null;
    }

    let kind_seg = rest[0].to_ascii_lowercase();
    let id = rest.last().map(String::as_str).unwrap_or("");
    let song_query = parsed
        .query_pairs()
        .find(|(k, _)| k == "i")
        .map(|(_, v)| v.into_owned())
        .filter(|v| is_numeric_id(v));

    match kind_seg.as_str() {
        "album" => {
            if let Some(song_id) = song_query {
                return json!({"kind": "track", "ref": format!("track:{sf}:{song_id}")});
            }
            if is_numeric_id(id) {
                return json!({"kind": "album", "ref": format!("album:{sf}:{id}")});
            }
        }
        "song" | "music-video" => {
            if is_numeric_id(id) {
                return json!({"kind": "track", "ref": format!("track:{sf}:{id}")});
            }
        }
        "artist" => {
            if is_numeric_id(id) {
                return json!({"kind": "artist", "ref": format!("artist:{sf}:{id}")});
            }
        }
        "playlist" => {
            if is_playlist_id(id) {
                return json!({"kind": "playlist", "ref": format!("playlist:{sf}:{id}")});
            }
        }
        "station" => {
            if is_station_id(id) {
                return json!({"kind": "station", "ref": format!("station:{sf}:{id}")});
            }
        }
        _ => {}
    }
    Value::Null
}

fn is_numeric_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 24 && id.bytes().all(|b| b.is_ascii_digit())
}

fn is_playlist_id(id: &str) -> bool {
    (id.starts_with("pl.") || id.starts_with("p."))
        && id.len() <= 104
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_station_id(id: &str) -> bool {
    id.starts_with("ra.")
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_apple_music_web_and_scheme_links() {
        assert_eq!(
            link_target("https://music.apple.com/us/album/some-album/1440857781"),
            json!({"kind": "album", "ref": "album:us:1440857781"})
        );
        assert_eq!(
            link_target("https://music.apple.com/mx/album/some-album/1440857781?i=1440857921"),
            json!({"kind": "track", "ref": "track:mx:1440857921"})
        );
        assert_eq!(
            link_target("https://music.apple.com/us/song/title/998877"),
            json!({"kind": "track", "ref": "track:us:998877"})
        );
        assert_eq!(
            link_target("https://music.apple.com/es/artist/name/123456"),
            json!({"kind": "artist", "ref": "artist:es:123456"})
        );
        assert_eq!(
            link_target("https://music.apple.com/us/playlist/mix/pl.u-abcdef123"),
            json!({"kind": "playlist", "ref": "playlist:us:pl.u-abcdef123"})
        );
        assert_eq!(
            link_target("applemusic://us/station/ra.978194965"),
            json!({"kind": "station", "ref": "station:us:ra.978194965"})
        );
        assert_eq!(link_target("https://tidal.com/browse/album/123"), Value::Null);
    }
}
