//! Account favorites, library membership, and editable playlist operations.
//!
//! Favorites (`POST /v1/me/favorites`, `DELETE /v1/me/ratings/...`) and library
//! membership (`POST /v1/me/library`, `DELETE /v1/me/library/...`) remain
//! strictly separate operations. Playlist folders are read-only in Apple Music's
//! web API and explicitly return `-32601` on write attempts.

use crate::catalog::{parse_ref, Catalog};
use crate::fault::{RpcFault, RpcResult};
use crate::i18n::is_spanish;
use am_api::ApiError;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

pub struct Playlists {
    catalog: Arc<Catalog>,
    write_guard: Mutex<()>,
}

impl Playlists {
    pub fn new(catalog: Arc<Catalog>) -> Self {
        Self {
            catalog,
            write_guard: Mutex::new(()),
        }
    }

    pub fn action(&self, params: &Value, locale: &str) -> RpcResult {
        let spanish = is_spanish(locale);
        let action = params.get("action").and_then(Value::as_str).unwrap_or("");
        if action == "playlist.search" {
            let found = self.catalog.search(params, locale)?;
            return Ok(json!({
                "read_only": true,
                "items": found["tracks"]
            }));
        }

        if matches!(action, "folder.create" | "folder.rename" | "playlist.folder") {
            return Err(RpcFault::new(
                -32601,
                if spanish {
                    "Las carpetas de playlists de Apple Music son de solo lectura."
                } else {
                    "Apple Music playlist folders are read-only."
                },
            ));
        }

        let _guard = self.write_guard.lock().unwrap_or_else(|p| p.into_inner());
        let res = match action {
            "favorite" => self.set_favorite(params, spanish),
            "library" => self.set_library(params, spanish),
            "playlist.create" => self.create_playlist(params, false, spanish),
            "playlist.copy" => self.create_playlist(params, true, spanish),
            "playlist.add" => self.add_tracks(params, spanish),
            "playlist.update" | "playlist.delete" | "playlist.remove" | "playlist.move" => {
                Err(RpcFault::new(
                    -32601,
                    if spanish {
                        "Apple Music no ofrece esta edicion de playlist mediante su API web."
                    } else {
                        "Apple Music does not expose this playlist edit in its web API."
                    },
                ))
            }
            _ => Err(RpcFault::invalid("Unknown page action.")),
        };
        if res.is_ok() {
            self.catalog.clear_cache();
        }
        res
    }

    pub fn set_favorite(&self, params: &Value, spanish: bool) -> RpcResult {
        let on = params
            .get("on")
            .and_then(Value::as_bool)
            .ok_or_else(|| RpcFault::invalid("Choose whether to add or remove this favorite."))?;
        let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
        let (kind, sf, id) = parse_ref(reference, None)
            .ok_or_else(|| RpcFault::invalid("Invalid Apple Music reference."))?;
        let account_sf = self.catalog.storefront(spanish)?;
        if sf != account_sf {
            return Err(RpcFault::new(
                -32000,
                if spanish {
                    "Abre este elemento desde la region de tu cuenta."
                } else {
                    "Open this item from your account region."
                },
            ));
        }
        let resource = api_resource_type(&kind, &id)
            .ok_or_else(|| RpcFault::invalid("This item cannot be favorited."))?;

        if on {
            let path = format!("/v1/me/favorites?ids[{resource}]={id}");
            self.catalog
                .api()
                .request_json("POST", &path, None, true)
                .map_err(|e| RpcFault::from_api(e, spanish))?;
        } else {
            let rating_path = format!("/v1/me/ratings/{resource}/{id}");
            match self
                .catalog
                .api()
                .request_json("DELETE", &rating_path, None, true)
            {
                Ok(_) => {}
                Err(ApiError::HttpStatus(404 | 405)) => {
                    let fallback = format!("/v1/me/favorites?ids[{resource}]={id}");
                    self.catalog
                        .api()
                        .request_json("DELETE", &fallback, None, true)
                        .map_err(|e| RpcFault::from_api(e, spanish))?;
                }
                Err(err) => return Err(RpcFault::from_api(err, spanish)),
            }
        }
        self.catalog.reflect_flag_change(reference, Some(on), None);
        Ok(json!({
            "accepted": true,
            "ref": reference,
            "on": on,
            "changed_refs": [reference]
        }))
    }

    pub fn set_library(&self, params: &Value, spanish: bool) -> RpcResult {
        let on = params
            .get("on")
            .and_then(Value::as_bool)
            .ok_or_else(|| RpcFault::invalid("Choose whether to add or remove this item."))?;
        let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
        let (kind, sf, id) = parse_ref(reference, None)
            .ok_or_else(|| RpcFault::invalid("Invalid Apple Music reference."))?;
        if kind == "artist" {
            return Err(RpcFault::invalid(if spanish {
                "Marca al artista como favorito; la biblioteca guarda sus albumes y canciones."
            } else {
                "Favorite the artist instead; the library stores their albums and songs."
            }));
        }
        let account_sf = self.catalog.storefront(spanish)?;
        if sf != account_sf {
            return Err(RpcFault::new(
                -32000,
                if spanish {
                    "Abre este elemento desde la region de tu cuenta."
                } else {
                    "Open this item from your account region."
                },
            ));
        }
        let resource = api_resource_type(&kind, &id)
            .ok_or_else(|| RpcFault::invalid("This item cannot be saved to your library."))?;
        let plural = match kind.as_str() {
            "track" => "songs",
            "album" => "albums",
            "playlist" => "playlists",
            _ => return Err(RpcFault::invalid("Unsupported library item.")),
        };

        if on {
            let path = format!("/v1/me/library?ids[{resource}]={id}");
            self.catalog
                .api()
                .request_json("POST", &path, None, true)
                .map_err(|e| RpcFault::from_api(e, spanish))?;
        } else {
            let local_id = if id.starts_with("p.") || id.starts_with("l.") || id.starts_with("i.") {
                id.clone()
            } else {
                let lookup_path = format!("/v1/catalog/{sf}/{plural}/{id}?relate=library");
                let raw = self
                    .catalog
                    .api()
                    .request_json("GET", &lookup_path, None, true)
                    .map_err(|e| RpcFault::from_api(e, spanish))?;
                raw.pointer("/data/0/relationships/library/data/0/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        RpcFault::new(
                            -32000,
                            if spanish {
                                "Este elemento no esta en tu biblioteca."
                            } else {
                                "This item is not in your library."
                            },
                        )
                    })?
            };
            let del_path = format!("/v1/me/library/{plural}/{local_id}");
            self.catalog
                .api()
                .request_json("DELETE", &del_path, None, true)
                .map_err(|e| RpcFault::from_api(e, spanish))?;
        }
        self.catalog.reflect_flag_change(reference, None, Some(on));
        Ok(json!({
            "accepted": true,
            "ref": reference,
            "on": on,
            "changed_refs": [reference]
        }))
    }

    fn create_playlist(&self, params: &Value, copy: bool, spanish: bool) -> RpcResult {
        let title = params
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 250)
            .ok_or_else(|| {
                RpcFault::invalid("Enter a playlist name of at most 250 characters.")
            })?;
        let description = params
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let sf = self.catalog.storefront(spanish)?;

        let mut source_tracks: Vec<(String, String)> = Vec::new();
        if copy {
            let src_ref = params.get("ref").and_then(Value::as_str).unwrap_or("");
            let pl = self.catalog.playlist(&json!({"ref": src_ref}), spanish)?;
            for t in pl
                .get("tracks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(r) = t.get("ref").and_then(Value::as_str)
                    && let Some((_, _, tid)) = parse_ref(r, Some("track"))
                {
                    let rtype = if tid.starts_with("i.") {
                        "library-songs"
                    } else {
                        "songs"
                    };
                    source_tracks.push((tid, rtype.to_owned()));
                }
            }
        }

        let mut attrs = json!({"name": title});
        if !description.is_empty() {
            attrs["description"] = json!(description);
        }
        let body = json!({"attributes": attrs});
        let created = self
            .catalog
            .api()
            .request_json("POST", "/v1/me/library/playlists", Some(&body), true)
            .map_err(|e| RpcFault::from_api(e, spanish))?;
        let new_id = created
            .pointer("/data/0/id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RpcFault::new(-32000, "Apple Music did not identify the created playlist.")
            })?;

        if !source_tracks.is_empty() {
            for chunk in source_tracks.chunks(100) {
                let data: Vec<Value> = chunk
                    .iter()
                    .map(|(id, typ)| json!({"id": id, "type": typ}))
                    .collect();
                let add_body = json!({"data": data});
                self.catalog
                    .api()
                    .request_json(
                        "POST",
                        &format!("/v1/me/library/playlists/{new_id}/tracks"),
                        Some(&add_body),
                        true,
                    )
                    .map_err(|e| RpcFault::from_api(e, spanish))?;
            }
        }

        let new_ref = format!("playlist:{sf}:{new_id}");
        Ok(json!({
            "ref": new_ref,
            "changed_refs": [new_ref]
        }))
    }

    fn add_tracks(&self, params: &Value, spanish: bool) -> RpcResult {
        let reference = params.get("ref").and_then(Value::as_str).unwrap_or("");
        let (_, _, id) = parse_ref(reference, Some("playlist"))
            .ok_or_else(|| RpcFault::invalid("This action needs a playlist."))?;
        if !id.starts_with("p.") {
            return Err(RpcFault::new(
                -32000,
                if spanish {
                    "Solo se pueden editar playlists propias de tu biblioteca."
                } else {
                    "Only editable playlists in your library can be modified."
                },
            ));
        }

        // Verify ownership / editability before mutating.
        let meta = self
            .catalog
            .api()
            .request_json("GET", &format!("/v1/me/library/playlists/{id}"), None, true)
            .map_err(|e| RpcFault::from_api(e, spanish))?;
        let can_edit = meta
            .pointer("/data/0/attributes/canEdit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !can_edit {
            return Err(RpcFault::new(
                -32000,
                if spanish {
                    "Esta playlist no permite agregar canciones."
                } else {
                    "This playlist does not allow adding tracks."
                },
            ));
        }

        let tracks = params
            .get("tracks")
            .and_then(Value::as_array)
            .filter(|arr| (1..=100).contains(&arr.len()))
            .ok_or_else(|| RpcFault::invalid("Choose between 1 and 100 tracks."))?;
        let mut payload = Vec::with_capacity(tracks.len());
        for t in tracks {
            let r = t.as_str().unwrap_or("");
            let (_, _, tid) = parse_ref(r, Some("track"))
                .ok_or_else(|| RpcFault::invalid("Invalid track reference."))?;
            let typ = if tid.starts_with("i.") {
                "library-songs"
            } else {
                "songs"
            };
            payload.push(json!({"id": tid, "type": typ}));
        }
        let body = json!({"data": payload});
        self.catalog
            .api()
            .request_json(
                "POST",
                &format!("/v1/me/library/playlists/{id}/tracks"),
                Some(&body),
                true,
            )
            .map_err(|e| RpcFault::from_api(e, spanish))?;
        self.catalog.invalidate_playlist_cover(&id);
        Ok(json!({"changed_refs": [reference]}))
    }
}

fn api_resource_type(kind: &str, id: &str) -> Option<&'static str> {
    match kind {
        "track" => Some(if id.starts_with("i.") {
            "library-songs"
        } else {
            "songs"
        }),
        "album" => Some(if id.starts_with("l.") {
            "library-albums"
        } else {
            "albums"
        }),
        "artist" => Some("artists"),
        "playlist" => Some(if id.starts_with("p.") {
            "library-playlists"
        } else {
            "playlists"
        }),
        _ => None,
    }
}
