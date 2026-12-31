//! Source lyrics preserving Apple's native TTML timing and track fingerprint.

use crate::catalog::{parse_ref, Catalog};
use crate::fault::{RpcFault, RpcResult};
use am_api::ApiError;
use serde_json::{json, Map, Value};

const MAX_TTML_BYTES: usize = 1024 * 1024;

pub fn track_lyrics(catalog: &Catalog, params: &Value, spanish: bool) -> RpcResult {
    let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
    let (_, sf, id) = parse_ref(reference, Some("track"))
        .ok_or_else(|| RpcFault::invalid("Invalid Apple Music track reference."))?;
    if !id.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(json!({"status": "none"}));
    }
    let language = params.get("language").and_then(Value::as_str);
    if let Some(lang) = language
        && !((2..=3).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_lowercase()))
    {
        return Err(RpcFault::invalid("Invalid lyrics language."));
    }
    let mut path = format!("/v1/catalog/{sf}/songs/{id}/lyrics?extend=ttmlLocalizations");
    if let Some(lang) = language {
        path.push_str("&l=");
        path.push_str(lang);
    }
    let raw = match catalog.api().request_json("GET", &path, None, false) {
        Ok(v) => v,
        Err(ApiError::HttpStatus(404)) => return Ok(json!({"status": "none"})),
        Err(err) => return Err(RpcFault::from_api(err, spanish)),
    };
    let Some(attrs) = raw.pointer("/data/0/attributes") else {
        return Ok(json!({"status": "none"}));
    };
    let text = attrs
        .get("ttml")
        .or_else(|| attrs.get("ttmlLocalizations"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let Some(text) = text else {
        return Ok(json!({"status": "none"}));
    };
    if text.len() > MAX_TTML_BYTES {
        return Err(RpcFault::new(-32000, "Apple Music returned oversized lyrics."));
    }

    let mut answer = json!({
        "status": "found",
        "lyrics": {
            "format": "ttml",
            "text": text
        }
    });
    if let Ok(track_doc) = catalog.track(params, spanish) {
        let track = &track_doc["track"];
        let mut fp = Map::new();
        if let Some(dur) = track.get("duration_ms").and_then(Value::as_u64).filter(|&d| d > 0) {
            fp.insert("duration_ms".into(), json!(dur));
        }
        if let Some(isrc) = track.get("isrc").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            fp.insert("isrc".into(), json!(isrc.trim()));
        }
        if !fp.is_empty() {
            answer["fingerprint"] = Value::Object(fp);
        }
    }
    Ok(answer)
}
