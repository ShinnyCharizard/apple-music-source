//! Local SQLite WAL library index for Apple Music (Lossless).
//!
//! Stores account-scoped snapshots of Apple Music library tracks, albums,
//! artists, playlists, and favorites with atomic generation swaps, a separate
//! read-only reader connection, cursor-based pagination, and chunked pruning
//! of obsolete generations.

#![forbid(unsafe_code)]

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type IndexResult<T> = Result<T, String>;

pub const MAX_CHUNK: usize = 500;
pub const MAX_PAGE: usize = 100;
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
pub const STALE_CURSOR_MSG: &str = "The library cursor is stale; reload the first page";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    #[default]
    Added,
    Title,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MembershipFilter {
    #[default]
    All,
    Library,
    Favorites,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Query {
    pub kinds: Vec<String>,
    pub genres: Vec<String>,
    pub membership: MembershipFilter,
    pub hires: Option<bool>,
    pub atmos: Option<bool>,
    pub text: String,
    pub order: Order,
}

#[derive(Clone, Debug)]
pub struct IndexedItem {
    pub item: Value,
    pub added_at: i64,
    pub in_library: bool,
    pub favorite: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IndexStatus {
    pub account: String,
    pub generation: i64,
    pub revision: i64,
    pub checked_at: i64,
    pub items: u64,
}

#[derive(Debug)]
pub struct Page {
    pub items: Vec<Value>,
    pub next: Option<String>,
    pub has_more: bool,
    pub status: IndexStatus,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PruneProgress {
    pub removed: usize,
    pub pending: bool,
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    version: u8,
    account: String,
    generation: i64,
    query: String,
    key: SortKey,
    kind: String,
    reference: String,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SortKey {
    Added(i64),
    Title(String),
}

/// Account-scoped WAL SQLite index with separate writer and read-only reader.
pub struct LibraryIndex {
    account: String,
    writer: Mutex<Connection>,
    reader: Mutex<Connection>,
}

impl LibraryIndex {
    pub fn exists(directory: &Path, account_key: &str) -> IndexResult<bool> {
        let safe = sanitize_account_key(account_key)?;
        directory
            .join(format!("library-{safe}.sqlite3"))
            .try_exists()
            .map_err(|_| "The library index path could not be checked".to_owned())
    }

    pub fn open(directory: &Path, account_key: &str) -> IndexResult<Self> {
        let safe = sanitize_account_key(account_key)?;
        std::fs::create_dir_all(directory)
            .map_err(|_| "The library index directory could not be created".to_owned())?;
        let path = directory.join(format!("library-{safe}.sqlite3"));
        let mut writer = Connection::open(&path).map_err(sql_err)?;
        init_writer(&mut writer, &safe)?;
        let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(sql_err)?;
        init_reader(&reader)?;
        Ok(Self {
            account: safe,
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
        })
    }

    pub fn remove(directory: &Path, account_key: &str) {
        if let Ok(safe) = sanitize_account_key(account_key) {
            for ext in ["sqlite3", "sqlite3-wal", "sqlite3-shm"] {
                let _ = std::fs::remove_file(directory.join(format!("library-{safe}.{ext}")));
            }
        }
    }

    fn write(&self) -> MutexGuard<'_, Connection> {
        self.writer.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn read(&self) -> MutexGuard<'_, Connection> {
        self.reader.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn status(&self) -> IndexResult<IndexStatus> {
        let conn = self.read();
        query_status(&conn, &self.account)
    }

    pub fn begin_generation(&self) -> IndexResult<i64> {
        let mut conn = self.write();
        let tx = conn.transaction().map_err(sql_err)?;
        let gen_id: i64 = tx
            .query_row("SELECT next_generation FROM metadata WHERE id=1", [], |r| r.get(0))
            .map_err(sql_err)?;
        tx.execute(
            "UPDATE metadata SET next_generation=?1 WHERE id=1",
            [gen_id + 1],
        )
        .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO generations(id, state, started_at, item_count) VALUES(?1, 'building', ?2, 0)",
            params![gen_id, now_secs()],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(gen_id)
    }

    pub fn ingest(&self, generation: i64, rows: &[IndexedItem]) -> IndexResult<u64> {
        if rows.is_empty() {
            return Ok(0);
        }
        let mut conn = self.write();
        let tx = conn.transaction().map_err(sql_err)?;
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM generations WHERE id=?1",
                [generation],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        if state.as_deref() != Some("building") {
            return Err("Generation is not open for ingest".into());
        }

        let mut inserted = 0u64;
        {
            let mut upsert_entity = tx
                .prepare_cached(
                    "INSERT INTO entities(
                        generation, kind, reference, added_at, title_key, search_text,
                        hires, atmos, in_library, favorite, payload
                    ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                    ON CONFLICT(generation, kind, reference) DO UPDATE SET
                        added_at = MAX(entities.added_at, excluded.added_at),
                        in_library = MAX(entities.in_library, excluded.in_library),
                        favorite = MAX(entities.favorite, excluded.favorite),
                        hires = MAX(entities.hires, excluded.hires),
                        atmos = MAX(entities.atmos, excluded.atmos),
                        payload = excluded.payload",
                )
                .map_err(sql_err)?;
            let mut insert_genre = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO entity_genres(generation, kind, reference, genre)
                     VALUES(?1, ?2, ?3, ?4)",
                )
                .map_err(sql_err)?;

            for entry in rows {
                let kind = entry
                    .item
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let reference = entry
                    .item
                    .get("ref")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if kind.is_empty() || reference.is_empty() {
                    continue;
                }
                let mut payload_val = entry.item.clone();
                if let Some(obj) = payload_val.as_object_mut() {
                    if entry.favorite {
                        obj.insert("favorite".into(), Value::Bool(true));
                    }
                    if entry.in_library {
                        obj.insert("in_library".into(), Value::Bool(true));
                    }
                }
                let payload = serde_json::to_string(&payload_val).map_err(|e| e.to_string())?;
                if payload.len() > MAX_PAYLOAD_BYTES {
                    continue;
                }
                let title = entry
                    .item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let artist = entry
                    .item
                    .get("artist")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let album = entry
                    .item
                    .get("album")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let title_key = normalize_sort_key(title);
                let search_text = format!("{title} {artist} {album}").to_lowercase();
                let hires = is_hires(&entry.item);
                let atmos = is_atmos(&entry.item);

                upsert_entity
                    .execute(params![
                        generation,
                        kind,
                        reference,
                        entry.added_at,
                        title_key,
                        search_text,
                        i64::from(hires),
                        i64::from(atmos),
                        i64::from(entry.in_library),
                        i64::from(entry.favorite),
                        payload,
                    ])
                    .map_err(sql_err)?;
                inserted += 1;

                for g in extract_genres(&entry.item) {
                    insert_genre
                        .execute(params![generation, kind, reference, g])
                        .map_err(sql_err)?;
                }
            }
        }
        tx.commit().map_err(sql_err)?;
        Ok(inserted)
    }

    pub fn publish(&self, generation: i64, checked_at: i64) -> IndexResult<IndexStatus> {
        let mut conn = self.write();
        let tx = conn.transaction().map_err(sql_err)?;
        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM entities WHERE generation=?1",
                [generation],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        tx.execute(
            "UPDATE generations SET state='published', item_count=?2 WHERE id=?1",
            params![generation, count],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE metadata SET current_generation=?1, revision=revision+1, checked_at=?2 WHERE id=1",
            params![generation, checked_at],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        query_status(&conn, &self.account)
    }

    pub fn abandon(&self, generation: i64) -> IndexResult<()> {
        let conn = self.write();
        conn.execute(
            "UPDATE generations SET state='failed' WHERE id=?1 AND state='building'",
            [generation],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    /// Upserts a batch of items directly into the active generation (creating
    /// generation 1 on first use) so incremental library pages become visible
    /// immediately and are never lost if Apple rate-limits a later page.
    pub fn upsert_current(
        &self,
        rows: &[IndexedItem],
        mark_checked_at: Option<i64>,
    ) -> IndexResult<IndexStatus> {
        let mut conn = self.write();
        let tx = conn.transaction().map_err(sql_err)?;
        let mut gen_id: i64 = tx
            .query_row("SELECT current_generation FROM metadata WHERE id=1", [], |r| {
                r.get(0)
            })
            .map_err(sql_err)?;
        if gen_id == 0 {
            gen_id = tx
                .query_row("SELECT next_generation FROM metadata WHERE id=1", [], |r| {
                    r.get(0)
                })
                .map_err(sql_err)?;
            tx.execute(
                "UPDATE metadata SET current_generation=?1, next_generation=?2 WHERE id=1",
                params![gen_id, gen_id + 1],
            )
            .map_err(sql_err)?;
            tx.execute(
                "INSERT INTO generations(id, state, started_at, item_count) VALUES(?1, 'published', ?2, 0)",
                params![gen_id, now_secs()],
            )
            .map_err(sql_err)?;
        }

        if !rows.is_empty() {
            let mut upsert_entity = tx
                .prepare_cached(
                    "INSERT INTO entities(
                        generation, kind, reference, added_at, title_key, search_text,
                        hires, atmos, in_library, favorite, payload
                    ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                    ON CONFLICT(generation, kind, reference) DO UPDATE SET
                        added_at = MAX(entities.added_at, excluded.added_at),
                        in_library = MAX(entities.in_library, excluded.in_library),
                        favorite = MAX(entities.favorite, excluded.favorite),
                        hires = MAX(entities.hires, excluded.hires),
                        atmos = MAX(entities.atmos, excluded.atmos),
                        payload = excluded.payload",
                )
                .map_err(sql_err)?;
            let mut insert_genre = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO entity_genres(generation, kind, reference, genre)
                     VALUES(?1, ?2, ?3, ?4)",
                )
                .map_err(sql_err)?;

            for entry in rows {
                let kind = entry
                    .item
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let reference = entry
                    .item
                    .get("ref")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if kind.is_empty() || reference.is_empty() {
                    continue;
                }
                let mut payload_val = entry.item.clone();
                if let Some(obj) = payload_val.as_object_mut() {
                    if entry.favorite {
                        obj.insert("favorite".into(), Value::Bool(true));
                    }
                    if entry.in_library {
                        obj.insert("in_library".into(), Value::Bool(true));
                    }
                }
                let payload = serde_json::to_string(&payload_val).map_err(|e| e.to_string())?;
                if payload.len() > MAX_PAYLOAD_BYTES {
                    continue;
                }
                let title = entry
                    .item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let artist = entry
                    .item
                    .get("artist")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let album = entry
                    .item
                    .get("album")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let title_key = normalize_sort_key(title);
                let search_text = format!("{title} {artist} {album}").to_lowercase();
                let hires = is_hires(&entry.item);
                let atmos = is_atmos(&entry.item);

                upsert_entity
                    .execute(params![
                        gen_id,
                        kind,
                        reference,
                        entry.added_at,
                        title_key,
                        search_text,
                        i64::from(hires),
                        i64::from(atmos),
                        i64::from(entry.in_library),
                        i64::from(entry.favorite),
                        payload,
                    ])
                    .map_err(sql_err)?;

                for g in extract_genres(&entry.item) {
                    insert_genre
                        .execute(params![gen_id, kind, reference, g])
                        .map_err(sql_err)?;
                }
            }
        }

        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM entities WHERE generation=?1",
                [gen_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        tx.execute(
            "UPDATE generations SET item_count=?2 WHERE id=?1",
            params![gen_id, count],
        )
        .map_err(sql_err)?;
        if let Some(ts) = mark_checked_at {
            tx.execute(
                "UPDATE metadata SET revision=revision+1, checked_at=?1 WHERE id=1",
                [ts],
            )
            .map_err(sql_err)?;
        } else {
            tx.execute("UPDATE metadata SET revision=revision+1 WHERE id=1", [])
                .map_err(sql_err)?;
        }
        tx.commit().map_err(sql_err)?;
        query_status(&conn, &self.account)
    }

    /// Updates `favorite` or `in_library` flags in the active generation immediately
    /// after a user mutation so visible collection pages reflect the change at once.
    pub fn update_flags(
        &self,
        reference: &str,
        favorite: Option<bool>,
        in_library: Option<bool>,
    ) -> IndexResult<bool> {
        let mut conn = self.write();
        let tx = conn.transaction().map_err(sql_err)?;
        let gen_id: i64 = tx
            .query_row("SELECT current_generation FROM metadata WHERE id=1", [], |r| r.get(0))
            .map_err(sql_err)?;
        if gen_id == 0 {
            return Ok(false);
        }
        let rows: Vec<(String, i64, i64, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT kind, in_library, favorite, payload FROM entities
                     WHERE generation=?1 AND reference=?2",
                )
                .map_err(sql_err)?;
            stmt.query_map(params![gen_id, reference], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_err)?
        };
        if rows.is_empty() {
            return Ok(false);
        }
        for (kind, cur_lib, cur_fav, payload_str) in rows {
            let new_lib = in_library.map(i64::from).unwrap_or(cur_lib);
            let new_fav = favorite.map(i64::from).unwrap_or(cur_fav);
            let mut val: Value = serde_json::from_str(&payload_str).unwrap_or(Value::Null);
            if let Some(obj) = val.as_object_mut() {
                obj.insert("in_library".into(), Value::Bool(new_lib != 0));
                obj.insert("favorite".into(), Value::Bool(new_fav != 0));
            }
            let updated = serde_json::to_string(&val).map_err(|e| e.to_string())?;
            tx.execute(
                "UPDATE entities SET in_library=?1, favorite=?2, payload=?3
                 WHERE generation=?4 AND kind=?5 AND reference=?6",
                params![new_lib, new_fav, updated, gen_id, kind, reference],
            )
            .map_err(sql_err)?;
        }
        tx.execute("UPDATE metadata SET revision=revision+1 WHERE id=1", [])
            .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(true)
    }

    pub fn prune_chunk(&self, limit: usize) -> IndexResult<PruneProgress> {
        let limit = limit.clamp(1, MAX_CHUNK) as i64;
        let mut conn = self.write();
        let tx = conn.transaction().map_err(sql_err)?;
        let obsolete: Option<i64> = tx
            .query_row(
                "SELECT id FROM generations WHERE state!='building'
                 AND id!=(SELECT current_generation FROM metadata WHERE id=1)
                 ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        let Some(obsolete) = obsolete else {
            return Ok(PruneProgress {
                removed: 0,
                pending: false,
            });
        };
        let removed = tx
            .execute(
                "DELETE FROM entities WHERE generation=?1 AND (kind, reference) IN (
                    SELECT kind, reference FROM entities WHERE generation=?1
                    ORDER BY kind, reference LIMIT ?2
                )",
                params![obsolete, limit],
            )
            .map_err(sql_err)?;
        tx.execute(
            "DELETE FROM generations WHERE id=?1
             AND NOT EXISTS(SELECT 1 FROM entities e WHERE e.generation=?1)",
            [obsolete],
        )
        .map_err(sql_err)?;
        let pending: i64 = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM generations WHERE state!='building'
                 AND id!=(SELECT current_generation FROM metadata WHERE id=1))",
                [],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(PruneProgress {
            removed,
            pending: pending != 0,
        })
    }

    pub fn genres(&self) -> IndexResult<Vec<String>> {
        let conn = self.read();
        let status = query_status(&conn, &self.account)?;
        if status.generation == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT genre FROM entity_genres
                 WHERE generation=?1 ORDER BY genre ASC LIMIT 100",
            )
            .map_err(sql_err)?;
        let list = stmt
            .query_map([status.generation], |r| r.get::<_, String>(0))
            .map_err(sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_err)?;
        Ok(list)
    }

    pub fn query(
        &self,
        raw_query: &Query,
        encoded_cursor: Option<&str>,
        limit: usize,
    ) -> IndexResult<Page> {
        let limit = limit.clamp(1, MAX_PAGE);
        let q = normalize_query(raw_query)?;
        let sig = query_signature(&q)?;
        let conn = self.read();
        let status = query_status(&conn, &self.account)?;
        if status.generation == 0 {
            if encoded_cursor.is_some() {
                return Err(STALE_CURSOR_MSG.to_owned());
            }
            return Ok(Page {
                items: Vec::new(),
                next: None,
                has_more: false,
                status,
            });
        }
        let cursor = decode_cursor(encoded_cursor, &status, &sig, q.order)?;

        let mut sql = String::from(
            "SELECT e.payload, e.added_at, e.title_key, e.kind, e.reference
             FROM entities e WHERE e.generation = ?",
        );
        let mut args: Vec<SqlValue> = vec![SqlValue::Integer(status.generation)];

        if !q.kinds.is_empty() {
            sql.push_str(&format!(
                " AND e.kind IN ({})",
                vec!["?"; q.kinds.len()].join(",")
            ));
            args.extend(q.kinds.iter().cloned().map(SqlValue::Text));
        }
        match q.membership {
            MembershipFilter::All => {}
            MembershipFilter::Library => sql.push_str(" AND e.in_library = 1"),
            MembershipFilter::Favorites => sql.push_str(" AND e.favorite = 1"),
        }
        if let Some(hires) = q.hires {
            sql.push_str(" AND e.hires = ?");
            args.push(SqlValue::Integer(i64::from(hires)));
        }
        if let Some(atmos) = q.atmos {
            sql.push_str(" AND e.atmos = ?");
            args.push(SqlValue::Integer(i64::from(atmos)));
        }
        if !q.genres.is_empty() {
            sql.push_str(&format!(
                " AND EXISTS(SELECT 1 FROM entity_genres g WHERE g.generation=e.generation
                  AND g.kind=e.kind AND g.reference=e.reference AND g.genre IN ({}))",
                vec!["?"; q.genres.len()].join(",")
            ));
            args.extend(q.genres.iter().cloned().map(SqlValue::Text));
        }
        if !q.text.is_empty() {
            for word in q.text.split_whitespace() {
                sql.push_str(" AND instr(e.search_text, ?) > 0");
                args.push(SqlValue::Text(word.to_owned()));
            }
        }

        if let Some(cur) = &cursor {
            match (&cur.key, q.order) {
                (SortKey::Added(added), Order::Added) => {
                    sql.push_str(
                        " AND (e.added_at < ? OR (e.added_at = ? AND (e.kind > ? OR (e.kind = ? AND e.reference > ?))))",
                    );
                    args.push(SqlValue::Integer(*added));
                    args.push(SqlValue::Integer(*added));
                    args.push(SqlValue::Text(cur.kind.clone()));
                    args.push(SqlValue::Text(cur.kind.clone()));
                    args.push(SqlValue::Text(cur.reference.clone()));
                }
                (SortKey::Title(title), Order::Title) => {
                    sql.push_str(
                        " AND (e.title_key > ? OR (e.title_key = ? AND (e.kind > ? OR (e.kind = ? AND e.reference > ?))))",
                    );
                    args.push(SqlValue::Text(title.clone()));
                    args.push(SqlValue::Text(title.clone()));
                    args.push(SqlValue::Text(cur.kind.clone()));
                    args.push(SqlValue::Text(cur.kind.clone()));
                    args.push(SqlValue::Text(cur.reference.clone()));
                }
                _ => return Err("The library cursor has an invalid ordering key".into()),
            }
        }

        match q.order {
            Order::Added => sql.push_str(" ORDER BY e.added_at DESC, e.kind ASC, e.reference ASC"),
            Order::Title => sql.push_str(" ORDER BY e.title_key ASC, e.kind ASC, e.reference ASC"),
        }
        sql.push_str(" LIMIT ?");
        args.push(SqlValue::Integer((limit + 1) as i64));

        let mut stmt = conn.prepare(&sql).map_err(sql_err)?;
        let rows: Vec<(String, i64, String, String, String)> = stmt
            .query_map(params_from_iter(args), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .map_err(sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_err)?;

        let has_more = rows.len() > limit;
        let slice = if has_more { &rows[..limit] } else { &rows[..] };
        let mut items = Vec::with_capacity(slice.len());
        for (payload, _, _, _, _) in slice {
            if let Ok(val) = serde_json::from_str::<Value>(payload) {
                items.push(val);
            }
        }
        let next = if has_more {
            slice.last().map(|(_, added, title_key, kind, reference)| {
                let key = match q.order {
                    Order::Added => SortKey::Added(*added),
                    Order::Title => SortKey::Title(title_key.clone()),
                };
                let cur = Cursor {
                    version: 1,
                    account: self.account.clone(),
                    generation: status.generation,
                    query: sig,
                    key,
                    kind: kind.clone(),
                    reference: reference.clone(),
                };
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cur).unwrap_or_default())
            })
        } else {
            None
        };

        Ok(Page {
            items,
            next,
            has_more,
            status,
        })
    }
}

fn init_writer(conn: &mut Connection, account: &str) -> IndexResult<()> {
    conn.busy_timeout(Duration::from_secs(5)).map_err(sql_err)?;
    conn.set_prepared_statement_cache_capacity(8);
    conn.execute_batch(
        "PRAGMA page_size=4096;
         PRAGMA cache_size=-4096;
         PRAGMA mmap_size=0;
         PRAGMA temp_store=FILE;
         PRAGMA foreign_keys=ON;
         PRAGMA journal_mode=WAL;
         PRAGMA synchronous=FULL;
         PRAGMA wal_autocheckpoint=256;
         PRAGMA journal_size_limit=8388608;",
    )
    .map_err(sql_err)?;

    let page_size: i64 = conn
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .map_err(sql_err)?;
    let max_pages = (2_i64 * 1024 * 1024 * 1024) / page_size.max(4096);
    conn.pragma_update(None, "max_page_count", max_pages)
        .map_err(sql_err)?;

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS metadata (
            id INTEGER PRIMARY KEY CHECK(id=1),
            account TEXT NOT NULL,
            current_generation INTEGER NOT NULL DEFAULT 0,
            next_generation INTEGER NOT NULL DEFAULT 1,
            revision INTEGER NOT NULL DEFAULT 0,
            checked_at INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS generations (
            id INTEGER PRIMARY KEY,
            state TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            item_count INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS entities (
            generation INTEGER NOT NULL REFERENCES generations(id) ON DELETE CASCADE,
            kind TEXT NOT NULL,
            reference TEXT NOT NULL,
            added_at INTEGER NOT NULL,
            title_key TEXT NOT NULL,
            search_text TEXT NOT NULL,
            hires INTEGER NOT NULL DEFAULT 0,
            atmos INTEGER NOT NULL DEFAULT 0,
            in_library INTEGER NOT NULL DEFAULT 0,
            favorite INTEGER NOT NULL DEFAULT 0,
            payload TEXT NOT NULL,
            PRIMARY KEY(generation, kind, reference)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS entities_added ON entities(generation, added_at DESC, kind, reference);
         CREATE INDEX IF NOT EXISTS entities_title ON entities(generation, title_key ASC, kind, reference);
         CREATE TABLE IF NOT EXISTS entity_genres (
            generation INTEGER NOT NULL,
            kind TEXT NOT NULL,
            reference TEXT NOT NULL,
            genre TEXT NOT NULL,
            PRIMARY KEY(generation, kind, reference, genre),
            FOREIGN KEY(generation, kind, reference) REFERENCES entities(generation, kind, reference) ON DELETE CASCADE
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS genres_lookup ON entity_genres(generation, genre, kind, reference);",
    )
    .map_err(sql_err)?;
    conn.pragma_update(None, "user_version", 1).map_err(sql_err)?;
    conn.execute(
        "INSERT OR IGNORE INTO metadata(id, account) VALUES(1, ?1)",
        [account],
    )
    .map_err(sql_err)?;
    let stored: String = conn
        .query_row("SELECT account FROM metadata WHERE id=1", [], |r| r.get(0))
        .map_err(sql_err)?;
    if stored != account {
        return Err("The library index belongs to another account".into());
    }
    conn.execute(
        "UPDATE generations SET state='failed' WHERE state='building'",
        [],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn init_reader(conn: &Connection) -> IndexResult<()> {
    conn.busy_timeout(Duration::from_secs(5)).map_err(sql_err)?;
    conn.set_prepared_statement_cache_capacity(8);
    conn.execute_batch(
        "PRAGMA cache_size=-4096;
         PRAGMA mmap_size=0;
         PRAGMA temp_store=FILE;
         PRAGMA query_only=ON;",
    )
    .map_err(sql_err)
}

fn query_status(conn: &Connection, account: &str) -> IndexResult<IndexStatus> {
    conn.query_row(
        "SELECT m.current_generation, m.revision, m.checked_at, COALESCE(g.item_count, 0)
         FROM metadata m LEFT JOIN generations g ON g.id = m.current_generation
         WHERE m.id = 1",
        [],
        |r| {
            Ok(IndexStatus {
                account: account.to_owned(),
                generation: r.get(0)?,
                revision: r.get(1)?,
                checked_at: r.get(2)?,
                items: r.get::<_, i64>(3)?.max(0) as u64,
            })
        },
    )
    .map_err(sql_err)
}

fn sanitize_account_key(key: &str) -> IndexResult<String> {
    let trimmed: String = key
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    if trimmed.is_empty() {
        return Err("Invalid library account key".into());
    }
    Ok(trimmed)
}

fn normalize_query(q: &Query) -> IndexResult<Query> {
    let mut out = q.clone();
    if out.text.len() > 256 || out.kinds.len() > 16 || out.genres.len() > 32 {
        return Err("The library query exceeds its limit".into());
    }
    for v in &mut out.kinds {
        *v = v.trim().to_lowercase();
    }
    out.kinds.retain(|v| !v.is_empty());
    out.kinds.sort();
    out.kinds.dedup();
    for v in &mut out.genres {
        *v = v.trim().to_lowercase();
    }
    out.genres.retain(|v| !v.is_empty());
    out.genres.sort();
    out.genres.dedup();
    let words: Vec<_> = out.text.split_whitespace().take(17).collect();
    if words.len() > 16 {
        return Err("The library text filter exceeds sixteen words".into());
    }
    out.text = words.join(" ").to_lowercase();
    Ok(out)
}

fn query_signature(q: &Query) -> IndexResult<String> {
    let bytes = serde_json::to_vec(q).map_err(|_| "Could not encode library query".to_owned())?;
    let (mut a, mut b) = (0xcbf29ce484222325_u64, 0x84222325cbf29ce4_u64);
    for byte in bytes {
        a = (a ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        b = (b ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    Ok(format!("{a:016x}{b:016x}"))
}

fn decode_cursor(
    encoded: Option<&str>,
    status: &IndexStatus,
    signature: &str,
    order: Order,
) -> IndexResult<Option<Cursor>> {
    let Some(encoded) = encoded else {
        return Ok(None);
    };
    if encoded.len() > 16384 {
        return Err("The library cursor exceeds its limit".into());
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| "The library cursor is invalid".to_owned())?;
    let cur: Cursor =
        serde_json::from_slice(&decoded).map_err(|_| "The library cursor is invalid".to_owned())?;
    if cur.version != 1 || cur.account != status.account || cur.query != signature {
        return Err("The library cursor belongs to another query or account".into());
    }
    if cur.generation != status.generation {
        return Err(STALE_CURSOR_MSG.to_owned());
    }
    if !matches!(
        (&cur.key, order),
        (SortKey::Added(_), Order::Added) | (SortKey::Title(_), Order::Title)
    ) {
        return Err("The library cursor has an invalid ordering key".into());
    }
    Ok(Some(cur))
}

fn normalize_sort_key(title: &str) -> String {
    title.trim().to_lowercase()
}

fn is_hires(item: &Value) -> bool {
    item.pointer("/quality/tier").and_then(Value::as_str) == Some("hi_res")
        || item
            .get("audio_traits")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("hi-res-lossless")))
}

fn is_atmos(item: &Value) -> bool {
    item.get("audio_traits")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| matches!(v.as_str(), Some("atmos" | "spatial"))))
}

fn extract_genres(item: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = item.get("genres").and_then(Value::as_array) {
        for g in arr {
            if let Some(s) = g.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(s.to_lowercase());
            }
        }
    } else if let Some(g) = item.get("genre").and_then(Value::as_str) {
        for part in g.split(',') {
            let s = part.trim();
            if !s.is_empty() {
                out.push(s.to_lowercase());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn sql_err(err: rusqlite::Error) -> String {
    format!("Library index: {err}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn publishes_queries_paginates_updates_and_prunes_generations() {
        let dir = tempfile::tempdir().unwrap();
        let idx = LibraryIndex::open(dir.path(), "acct_deadbeef").unwrap();
        assert_eq!(idx.status().unwrap().generation, 0);

        let g1 = idx.begin_generation().unwrap();
        idx.ingest(
            g1,
            &[
                IndexedItem {
                    item: json!({
                        "kind": "album",
                        "ref": "album:us:1",
                        "title": "Beta",
                        "artist": "Miles",
                        "genres": ["Jazz"],
                        "quality": {"codec": "alac", "tier": "hi_res"},
                        "audio_traits": ["hi-res-lossless", "atmos"]
                    }),
                    added_at: 100,
                    in_library: true,
                    favorite: true,
                },
                IndexedItem {
                    item: json!({
                        "kind": "album",
                        "ref": "album:us:2",
                        "title": "Alpha",
                        "artist": "Coltrane",
                        "genres": ["Jazz", "Classic"]
                    }),
                    added_at: 200,
                    in_library: true,
                    favorite: false,
                },
                IndexedItem {
                    item: json!({
                        "kind": "track",
                        "ref": "track:us:3",
                        "title": "Gamma",
                        "artist": "Evans",
                        "genres": ["Rock"]
                    }),
                    added_at: 150,
                    in_library: false,
                    favorite: true,
                },
            ],
        )
        .unwrap();
        let st = idx.publish(g1, 1000).unwrap();
        assert_eq!(st.generation, 1);
        assert_eq!(st.items, 3);

        // Order by title with pagination (limit = 1).
        let q_title = Query {
            order: Order::Title,
            ..Default::default()
        };
        let p1 = idx.query(&q_title, None, 1).unwrap();
        assert_eq!(p1.items.len(), 1);
        assert_eq!(p1.items[0]["title"], "Alpha");
        assert!(p1.has_more);
        let p2 = idx.query(&q_title, p1.next.as_deref(), 2).unwrap();
        assert_eq!(p2.items.len(), 2);
        assert_eq!(p2.items[0]["title"], "Beta");
        assert_eq!(p2.items[1]["title"], "Gamma");
        assert!(!p2.has_more);

        // Filter by hires + atmos + genre + text.
        let q_filter = Query {
            kinds: vec!["album".into()],
            genres: vec!["jazz".into()],
            membership: MembershipFilter::Favorites,
            hires: Some(true),
            atmos: Some(true),
            text: "miles".into(),
            order: Order::Added,
        };
        let pf = idx.query(&q_filter, None, 10).unwrap();
        assert_eq!(pf.items.len(), 1);
        assert_eq!(pf.items[0]["ref"], "album:us:1");

        // Immediate flag mutation updates active generation.
        assert!(idx.update_flags("album:us:2", Some(true), None).unwrap());
        let favs = idx
            .query(
                &Query {
                    membership: MembershipFilter::Favorites,
                    ..Default::default()
                },
                None,
                10,
            )
            .unwrap();
        assert_eq!(favs.items.len(), 3);

        // Second generation invalidates stale cursor from generation 1.
        let g2 = idx.begin_generation().unwrap();
        idx.ingest(
            g2,
            &[IndexedItem {
                item: json!({"kind": "track", "ref": "track:us:9", "title": "Delta"}),
                added_at: 300,
                in_library: true,
                favorite: false,
            }],
        )
        .unwrap();
        idx.publish(g2, 2000).unwrap();
        let err = idx.query(&q_title, p1.next.as_deref(), 1).unwrap_err();
        assert_eq!(err, STALE_CURSOR_MSG);

        // Chunked prune removes generation 1 rows.
        let pr = idx.prune_chunk(10).unwrap();
        assert_eq!(pr.removed, 3);
        assert!(!pr.pending);
        assert_eq!(idx.genres().unwrap(), Vec::<String>::new());
    }
}
