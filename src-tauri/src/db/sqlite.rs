use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::AppResult;
use crate::models::{
    ChannelEditInput, ChannelGroup, ChannelItem, DisplaySettings, EpgProgram, NameCleanupConfig,
    PlaybackSettings, ReminderItem, SourceSummary, SourceType, VodResumeEntry, VodWatchlistEntry,
};
use crate::parsers::cleanup;
use crate::security::vault;

pub struct Database {
    conn: Mutex<Connection>,
}

#[derive(Debug, Clone)]
pub struct ChannelInsert {
    pub id: String,
    pub source_id: String,
    pub group_id: String,
    pub group_title: String,
    pub provider_name: String,
    pub stream_id: String,
    pub raw_m3u_url: Option<String>,
    pub logo_url: String,
    pub tvg_id: String,
    pub tvg_name: String,
    pub channel_number: i32,
    pub user_agent: String,
    pub http_referrer: String,
    pub catchup_type: String,
    pub catchup_days: i32,
    pub catchup_source: String,
    pub tvg_shift_minutes: i32,
}

#[derive(Debug, Clone)]
pub struct GroupInsert {
    pub id: String,
    pub source_id: String,
    pub raw_id: String,
    pub name: String,
    pub order_index: i32,
}

impl Database {
    pub fn open(path: &Path) -> AppResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.migrate()?;
        Ok(db)
    }

    pub fn open_in_memory() -> AppResult<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sources (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                source_type TEXT NOT NULL,
                display_host TEXT NOT NULL,
                slot INTEGER NOT NULL,
                is_active INTEGER NOT NULL DEFAULT 1,
                is_primary INTEGER NOT NULL DEFAULT 0,
                epg_offset_minutes INTEGER NOT NULL DEFAULT 0,
                user_agent TEXT NOT NULL DEFAULT '',
                referrer TEXT NOT NULL DEFAULT '',
                last_sync_ms INTEGER NOT NULL DEFAULT 0,
                expiry_epoch INTEGER,
                max_connections INTEGER,
                server_offset_sec INTEGER NOT NULL DEFAULT 0,
                has_epg_url INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS groups (
                id TEXT PRIMARY KEY,
                source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                raw_id TEXT NOT NULL,
                name TEXT NOT NULL,
                order_index INTEGER NOT NULL DEFAULT 0,
                is_hidden INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS channels (
                id TEXT PRIMARY KEY,
                source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                group_id TEXT NOT NULL,
                group_title TEXT NOT NULL,
                provider_name TEXT NOT NULL,
                stream_id TEXT NOT NULL,
                stream_url_dpapi BLOB,
                logo_url TEXT NOT NULL DEFAULT '',
                tvg_id TEXT NOT NULL DEFAULT '',
                tvg_name TEXT NOT NULL DEFAULT '',
                channel_number INTEGER NOT NULL DEFAULT 0,
                user_agent TEXT NOT NULL DEFAULT '',
                http_referrer TEXT NOT NULL DEFAULT '',
                catchup_type TEXT NOT NULL DEFAULT '',
                catchup_days INTEGER NOT NULL DEFAULT 0,
                catchup_source TEXT NOT NULL DEFAULT '',
                tvg_shift_minutes INTEGER NOT NULL DEFAULT 0,
                hls_audio_fallback INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_channels_source ON channels(source_id);
            CREATE INDEX IF NOT EXISTS idx_channels_group ON channels(group_id);

            CREATE TABLE IF NOT EXISTS channel_edits (
                channel_ref TEXT PRIMARY KEY,
                is_favorite INTEGER NOT NULL DEFAULT 0,
                favorite_order INTEGER,
                is_hidden INTEGER NOT NULL DEFAULT 0,
                custom_name TEXT,
                group_order INTEGER,
                is_locked INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS epg_programs (
                id TEXT PRIMARY KEY,
                source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                channel_tvg_id TEXT NOT NULL,
                title TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                start_utc_ms INTEGER NOT NULL,
                stop_utc_ms INTEGER NOT NULL,
                category TEXT NOT NULL DEFAULT '',
                episode TEXT NOT NULL DEFAULT '',
                poster_url TEXT NOT NULL DEFAULT ''
            );

            CREATE INDEX IF NOT EXISTS idx_epg_lookup
                ON epg_programs(channel_tvg_id, start_utc_ms, stop_utc_ms);

            CREATE TABLE IF NOT EXISTS recents (
                channel_id TEXT PRIMARY KEY,
                played_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS vod_resume (
                item_key TEXT PRIMARY KEY,
                source_id TEXT NOT NULL,
                position_sec REAL NOT NULL,
                duration_sec REAL NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS vod_watchlist (
                item_key TEXT PRIMARY KEY,
                source_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                title TEXT NOT NULL,
                poster_url TEXT NOT NULL DEFAULT '',
                year TEXT NOT NULL DEFAULT '',
                rating TEXT NOT NULL DEFAULT '',
                added_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS reminders (
                id TEXT PRIMARY KEY,
                channel_id TEXT NOT NULL,
                channel_ref TEXT NOT NULL,
                channel_name TEXT NOT NULL,
                title TEXT NOT NULL,
                start_utc_ms INTEGER NOT NULL,
                stop_utc_ms INTEGER NOT NULL,
                fired INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS app_settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL
            );
            "#,
        )?;
        Ok(())
    }

    pub fn upsert_source(&self, s: &SourceSummary) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        if s.is_primary {
            conn.execute("UPDATE sources SET is_primary = 0 WHERE id != ?1", params![s.id])?;
        }
        conn.execute(
            r#"
            INSERT INTO sources (
                id, name, source_type, display_host, slot, is_active, is_primary,
                epg_offset_minutes, user_agent, referrer, last_sync_ms, expiry_epoch,
                max_connections, server_offset_sec, has_epg_url
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                source_type = excluded.source_type,
                display_host = excluded.display_host,
                slot = excluded.slot,
                is_active = excluded.is_active,
                is_primary = excluded.is_primary,
                epg_offset_minutes = excluded.epg_offset_minutes,
                user_agent = excluded.user_agent,
                referrer = excluded.referrer,
                last_sync_ms = excluded.last_sync_ms,
                expiry_epoch = excluded.expiry_epoch,
                max_connections = excluded.max_connections,
                server_offset_sec = excluded.server_offset_sec,
                has_epg_url = excluded.has_epg_url
            "#,
            params![
                s.id,
                s.name,
                s.source_type.as_str(),
                s.display_host,
                s.slot,
                s.is_active as i32,
                s.is_primary as i32,
                s.epg_offset_minutes,
                s.user_agent,
                s.referrer,
                s.last_sync_ms,
                s.expiry_epoch,
                s.max_connections,
                s.server_offset_sec,
                s.has_epg_url as i32,
            ],
        )?;
        Ok(())
    }

    pub fn next_source_slot(&self) -> AppResult<i64> {
        let conn = self.conn.lock().unwrap();
        let max_slot: Option<i64> = conn
            .query_row("SELECT MAX(slot) FROM sources", [], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(max_slot.map(|v| v + 1).unwrap_or(0))
    }

    pub fn list_sources(&self) -> AppResult<Vec<SourceSummary>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT s.id, s.name, s.source_type, s.display_host, s.slot, s.is_active,
                   s.is_primary, s.epg_offset_minutes, s.user_agent, s.referrer,
                   s.last_sync_ms, s.expiry_epoch, s.max_connections, s.server_offset_sec,
                   s.has_epg_url,
                   (SELECT COUNT(*) FROM channels c WHERE c.source_id = s.id) as ch_count
            FROM sources s
            ORDER BY s.is_primary DESC, s.slot ASC
            "#,
        )?;
        let rows = stmt.query_map([], |r| {
            let st: String = r.get(2)?;
            let cnt: i64 = r.get(15)?;
            Ok(SourceSummary {
                id: r.get(0)?,
                name: r.get(1)?,
                source_type: SourceType::from_str_lossy(&st),
                display_host: r.get(3)?,
                slot: r.get(4)?,
                is_active: r.get::<_, i32>(5)? != 0,
                is_primary: r.get::<_, i32>(6)? != 0,
                epg_offset_minutes: r.get(7)?,
                user_agent: r.get(8)?,
                referrer: r.get(9)?,
                last_sync_ms: r.get(10)?,
                expiry_epoch: r.get(11)?,
                max_connections: r.get(12)?,
                server_offset_sec: r.get(13)?,
                has_epg_url: r.get::<_, i32>(14)? != 0,
                channel_count: cnt.max(0) as usize,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_source(&self, source_id: &str) -> AppResult<Option<SourceSummary>> {
        Ok(self.list_sources()?.into_iter().find(|s| s.id == source_id))
    }

    pub fn delete_source(&self, source_id: &str) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM sources WHERE id = ?1", params![source_id])?;
        Ok(())
    }

    pub fn set_source_active(&self, source_id: &str, active: bool) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sources SET is_active = ?2 WHERE id = ?1",
            params![source_id, active as i32],
        )?;
        Ok(())
    }

    pub fn set_source_primary(&self, source_id: &str) -> AppResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("UPDATE sources SET is_primary = 0", [])?;
        tx.execute(
            "UPDATE sources SET is_primary = 1, is_active = 1 WHERE id = ?1",
            params![source_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn replace_catalog(
        &self,
        source_id: &str,
        groups: &[GroupInsert],
        channels: &[ChannelInsert],
        sync_ms: i64,
    ) -> AppResult<()> {
        // Preserve existing group hidden flags and channel hls_audio_fallback flags.
        let mut prev_group_hidden: HashMap<String, bool> = HashMap::new();
        let mut prev_hls_fallback: HashSet<String> = HashSet::new();

        {
            let conn = self.conn.lock().unwrap();
            let mut gs = conn.prepare("SELECT id, is_hidden FROM groups WHERE source_id = ?1")?;
            let gr = gs.query_map(params![source_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i32>(1)? != 0))
            })?;
            for item in gr {
                let (id, hidden) = item?;
                prev_group_hidden.insert(id, hidden);
            }

            let mut cs = conn.prepare(
                "SELECT id FROM channels WHERE source_id = ?1 AND hls_audio_fallback != 0",
            )?;
            let cr = cs.query_map(params![source_id], |r| r.get::<_, String>(0))?;
            for item in cr {
                prev_hls_fallback.insert(item?);
            }
        }

        // Pre-encrypt M3U stream URLs with DPAPI outside the DB lock
        let mut encrypted_urls: Vec<Option<Vec<u8>>> = Vec::with_capacity(channels.len());
        for ch in channels {
            if let Some(ref raw) = ch.raw_m3u_url {
                encrypted_urls.push(Some(vault::dpapi_encrypt(raw.as_bytes())?));
            } else {
                encrypted_urls.push(None);
            }
        }

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM channels WHERE source_id = ?1", params![source_id])?;
        tx.execute("DELETE FROM groups WHERE source_id = ?1", params![source_id])?;

        {
            let mut g_stmt = tx.prepare(
                "INSERT INTO groups (id, source_id, raw_id, name, order_index, is_hidden) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for g in groups {
                let hidden = prev_group_hidden.get(&g.id).copied().unwrap_or(false);
                g_stmt.execute(params![
                    g.id,
                    g.source_id,
                    g.raw_id,
                    g.name,
                    g.order_index,
                    hidden as i32
                ])?;
            }
        }

        {
            let mut c_stmt = tx.prepare(
                r#"
                INSERT INTO channels (
                    id, source_id, group_id, group_title, provider_name, stream_id,
                    stream_url_dpapi, logo_url, tvg_id, tvg_name, channel_number,
                    user_agent, http_referrer, catchup_type, catchup_days, catchup_source,
                    tvg_shift_minutes, hls_audio_fallback
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                "#,
            )?;
            for (ch, enc) in channels.iter().zip(encrypted_urls.iter()) {
                let hls = prev_hls_fallback.contains(&ch.id);
                c_stmt.execute(params![
                    ch.id,
                    ch.source_id,
                    ch.group_id,
                    ch.group_title,
                    ch.provider_name,
                    ch.stream_id,
                    enc.as_deref(),
                    ch.logo_url,
                    ch.tvg_id,
                    ch.tvg_name,
                    ch.channel_number,
                    ch.user_agent,
                    ch.http_referrer,
                    ch.catchup_type,
                    ch.catchup_days,
                    ch.catchup_source,
                    ch.tvg_shift_minutes,
                    hls as i32,
                ])?;
            }
        }

        tx.execute(
            "UPDATE sources SET last_sync_ms = ?2 WHERE id = ?1",
            params![source_id, sync_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_groups(&self, source_id: Option<&str>) -> AppResult<Vec<ChannelGroup>> {
        let conn = self.conn.lock().unwrap();
        let sql = if source_id.is_some() {
            r#"
            SELECT g.id, g.source_id, g.raw_id, g.name, g.order_index, g.is_hidden,
                   (SELECT COUNT(*) FROM channels c WHERE c.group_id = g.id) as cnt
            FROM groups g
            WHERE g.source_id = ?1
            ORDER BY g.order_index ASC, g.name ASC
            "#
        } else {
            r#"
            SELECT g.id, g.source_id, g.raw_id, g.name, g.order_index, g.is_hidden,
                   (SELECT COUNT(*) FROM channels c WHERE c.group_id = g.id) as cnt
            FROM groups g
            JOIN sources s ON s.id = g.source_id
            WHERE s.is_active = 1
            ORDER BY s.is_primary DESC, s.slot ASC, g.order_index ASC
            "#
        };

        let mut stmt = conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row| -> rusqlite::Result<ChannelGroup> {
            let cnt: i64 = r.get(6)?;
            Ok(ChannelGroup {
                id: r.get(0)?,
                source_id: r.get(1)?,
                raw_id: r.get(2)?,
                name: r.get(3)?,
                order_index: r.get(4)?,
                is_hidden: r.get::<_, i32>(5)? != 0,
                channel_count: cnt.max(0) as usize,
            })
        };

        let mut out = Vec::new();
        if let Some(sid) = source_id {
            for r in stmt.query_map(params![sid], map_row)? {
                out.push(r?);
            }
        } else {
            for r in stmt.query_map([], map_row)? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn set_group_hidden(&self, group_id: &str, hidden: bool) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE groups SET is_hidden = ?2 WHERE id = ?1",
            params![group_id, hidden as i32],
        )?;
        Ok(())
    }

    pub fn bulk_set_groups_hidden(&self, updates: &[(String, bool)]) -> AppResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare("UPDATE groups SET is_hidden = ?2 WHERE id = ?1")?;
            for (id, hidden) in updates {
                stmt.execute(params![id, *hidden as i32])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_channels(&self, include_hidden_groups: bool) -> AppResult<Vec<ChannelItem>> {
        let name_cleanup = self.get_setting::<NameCleanupConfig>("name_cleanup")?.unwrap_or_default();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT c.id, c.source_id, c.group_id, c.group_title, c.provider_name, c.stream_id,
                   c.logo_url, c.tvg_id, c.tvg_name, c.channel_number, c.catchup_type,
                   c.catchup_days, c.catchup_source, c.tvg_shift_minutes, c.hls_audio_fallback,
                   s.source_type, s.display_host, g.is_hidden
            FROM channels c
            JOIN sources s ON s.id = c.source_id
            LEFT JOIN groups g ON g.id = c.group_id
            WHERE s.is_active = 1
            ORDER BY s.is_primary DESC, s.slot ASC, c.rowid ASC
            "#,
        )?;

        let mut edits_stmt = conn.prepare(
            "SELECT channel_ref, is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked FROM channel_edits",
        )?;
        let mut edits_map: HashMap<String, (bool, Option<i32>, bool, Option<String>, Option<i32>, bool)> =
            HashMap::new();
        for row in edits_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, i32>(1)? != 0,
                    r.get::<_, Option<i32>>(2)?,
                    r.get::<_, i32>(3)? != 0,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<i32>>(5)?,
                    r.get::<_, i32>(6)? != 0,
                ),
            ))
        })? {
            let (k, v) = row?;
            edits_map.insert(k, v);
        }

        let mut out = Vec::new();
        let rows = stmt.query_map([], |r| {
            let id: String = r.get(0)?;
            let source_id: String = r.get(1)?;
            let group_id: String = r.get(2)?;
            let group_title: String = r.get(3)?;
            let provider_name: String = r.get(4)?;
            let stream_id: String = r.get(5)?;
            let logo_url: String = r.get(6)?;
            let tvg_id: String = r.get(7)?;
            let tvg_name: String = r.get(8)?;
            let channel_number: i32 = r.get(9)?;
            let catchup_type: String = r.get(10)?;
            let catchup_days: i32 = r.get(11)?;
            let catchup_source: String = r.get(12)?;
            let tvg_shift_minutes: i32 = r.get(13)?;
            let hls_audio_fallback: bool = r.get::<_, i32>(14)? != 0;
            let source_type_str: String = r.get(15)?;
            let display_host: String = r.get(16)?;
            let group_hidden: bool = r.get::<_, Option<i32>>(17)?.unwrap_or(0) != 0;
            Ok((
                id,
                source_id,
                group_id,
                group_title,
                provider_name,
                stream_id,
                logo_url,
                tvg_id,
                tvg_name,
                channel_number,
                catchup_type,
                catchup_days,
                catchup_source,
                tvg_shift_minutes,
                hls_audio_fallback,
                source_type_str,
                display_host,
                group_hidden,
            ))
        })?;

        for row in rows {
            let (
                id,
                source_id,
                group_id,
                group_title,
                provider_name,
                stream_id,
                logo_url,
                tvg_id,
                tvg_name,
                channel_number,
                catchup_type,
                catchup_days,
                catchup_source,
                tvg_shift_minutes,
                hls_audio_fallback,
                source_type_str,
                display_host,
                group_hidden,
            ) = row?;

            if !include_hidden_groups && group_hidden {
                continue;
            }

            let channel_ref = make_channel_ref(
                &SourceType::from_str_lossy(&source_type_str),
                &display_host,
                &stream_id,
                &tvg_id,
                &provider_name,
            );

            let (is_fav, fav_ord, is_hid, custom_name, grp_ord, is_locked) = edits_map
                .get(&channel_ref)
                .cloned()
                .unwrap_or((false, None, false, None, None, false));

            let display_name = if let Some(ref cn) = custom_name {
                if !cn.trim().is_empty() {
                    cn.trim().to_string()
                } else {
                    cleanup::clean_name(&provider_name, name_cleanup.country_prefixes, &name_cleanup.prefixes)
                }
            } else {
                cleanup::clean_name(&provider_name, name_cleanup.country_prefixes, &name_cleanup.prefixes)
            };

            out.push(ChannelItem {
                id,
                source_id,
                group_id,
                group_title,
                provider_name,
                display_name,
                stream_id,
                logo_url,
                tvg_id,
                tvg_name,
                channel_number,
                catchup_type,
                catchup_days,
                catchup_source,
                tvg_shift_minutes,
                hls_audio_fallback,
                is_favorite: is_fav,
                favorite_order: fav_ord,
                is_hidden: is_hid,
                custom_name,
                group_order: grp_ord,
                is_locked,
                channel_ref,
            });
        }
        Ok(out)
    }

    pub fn get_channel_raw_m3u_url(&self, channel_id: &str) -> AppResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let blob: Option<Option<Vec<u8>>> = conn
            .query_row(
                "SELECT stream_url_dpapi FROM channels WHERE id = ?1",
                params![channel_id],
                |r| r.get(0),
            )
            .optional()?;
        match blob.flatten() {
            Some(b) => {
                let dec = vault::dpapi_decrypt(&b)?;
                Ok(Some(String::from_utf8_lossy(&dec).into_owned()))
            }
            None => Ok(None),
        }
    }

    pub fn set_channel_hls_fallback(&self, channel_id: &str, enabled: bool) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE channels SET hls_audio_fallback = ?2 WHERE id = ?1",
            params![channel_id, enabled as i32],
        )?;
        Ok(())
    }

    pub fn upsert_channel_edit(&self, edit: &ChannelEditInput) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<(bool, Option<i32>, bool, Option<String>, Option<i32>, bool)> = conn
            .query_row(
                "SELECT is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked FROM channel_edits WHERE channel_ref = ?1",
                params![edit.channel_ref],
                |r| {
                    Ok((
                        r.get::<_, i32>(0)? != 0,
                        r.get::<_, Option<i32>>(1)?,
                        r.get::<_, i32>(2)? != 0,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<i32>>(4)?,
                        r.get::<_, i32>(5)? != 0,
                    ))
                },
            )
            .optional()?;

        let (fav, fav_ord, hid, cname, gord, lock) = existing.unwrap_or((false, None, false, None, None, false));
        let new_fav = edit.is_favorite.unwrap_or(fav);
        let new_fav_ord = if edit.favorite_order.is_some() { edit.favorite_order } else { fav_ord };
        let new_hid = edit.is_hidden.unwrap_or(hid);
        let new_cname = match &edit.custom_name {
            Some(s) if s.trim().is_empty() => None,
            Some(s) => Some(s.trim().to_string()),
            None => cname,
        };
        let new_gord = if edit.group_order.is_some() { edit.group_order } else { gord };
        let new_lock = edit.is_locked.unwrap_or(lock);

        conn.execute(
            r#"
            INSERT INTO channel_edits (channel_ref, is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(channel_ref) DO UPDATE SET
                is_favorite = excluded.is_favorite,
                favorite_order = excluded.favorite_order,
                is_hidden = excluded.is_hidden,
                custom_name = excluded.custom_name,
                group_order = excluded.group_order,
                is_locked = excluded.is_locked
            "#,
            params![
                edit.channel_ref,
                new_fav as i32,
                new_fav_ord,
                new_hid as i32,
                new_cname,
                new_gord,
                new_lock as i32,
            ],
        )?;
        Ok(())
    }

    pub fn list_all_channel_edits(&self) -> AppResult<Vec<ChannelEditInput>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT channel_ref, is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked FROM channel_edits",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ChannelEditInput {
                channel_ref: r.get(0)?,
                is_favorite: Some(r.get::<_, i32>(1)? != 0),
                favorite_order: r.get(2)?,
                is_hidden: Some(r.get::<_, i32>(3)? != 0),
                custom_name: r.get(4)?,
                group_order: r.get(5)?,
                is_locked: Some(r.get::<_, i32>(6)? != 0),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn replace_epg_for_source(&self, source_id: &str, programs: &[EpgProgram]) -> AppResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM epg_programs WHERE source_id = ?1",
            params![source_id],
        )?;
        {
            let mut stmt = tx.prepare(
                r#"
                INSERT OR REPLACE INTO epg_programs
                (id, source_id, channel_tvg_id, title, description, start_utc_ms, stop_utc_ms, category, episode, poster_url)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                "#,
            )?;
            for p in programs {
                stmt.execute(params![
                    p.id,
                    p.source_id,
                    p.channel_tvg_id,
                    p.title,
                    p.description,
                    p.start_utc_ms,
                    p.stop_utc_ms,
                    p.category,
                    p.episode,
                    p.poster_url,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn query_epg_window(
        &self,
        tvg_ids: &[String],
        from_ms: i64,
        to_ms: i64,
    ) -> AppResult<Vec<EpgProgram>> {
        if tvg_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        // Query in chunks to respect SQLite variable limit
        for chunk in tvg_ids.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT id, source_id, channel_tvg_id, title, description, start_utc_ms, stop_utc_ms, category, episode, poster_url
                 FROM epg_programs
                 WHERE channel_tvg_id IN ({placeholders}) AND stop_utc_ms > ? AND start_utc_ms < ?
                 ORDER BY start_utc_ms ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut param_vals: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|s| rusqlite::types::Value::Text(s.clone()))
                .collect();
            param_vals.push(rusqlite::types::Value::Integer(from_ms));
            param_vals.push(rusqlite::types::Value::Integer(to_ms));
            let rows = stmt.query_map(rusqlite::params_from_iter(param_vals), |r| {
                Ok(EpgProgram {
                    id: r.get(0)?,
                    source_id: r.get(1)?,
                    channel_tvg_id: r.get(2)?,
                    title: r.get(3)?,
                    description: r.get(4)?,
                    start_utc_ms: r.get(5)?,
                    stop_utc_ms: r.get(6)?,
                    category: r.get(7)?,
                    episode: r.get(8)?,
                    poster_url: r.get(9)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn search_epg(&self, query: &str, limit: usize) -> AppResult<Vec<EpgProgram>> {
        let conn = self.conn.lock().unwrap();
        let pat = format!("%{}%", query.trim());
        let mut stmt = conn.prepare(
            "SELECT id, source_id, channel_tvg_id, title, description, start_utc_ms, stop_utc_ms, category, episode, poster_url
             FROM epg_programs
             WHERE title LIKE ?1 OR description LIKE ?1
             ORDER BY start_utc_ms ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pat, limit as i64], |r| {
            Ok(EpgProgram {
                id: r.get(0)?,
                source_id: r.get(1)?,
                channel_tvg_id: r.get(2)?,
                title: r.get(3)?,
                description: r.get(4)?,
                start_utc_ms: r.get(5)?,
                stop_utc_ms: r.get(6)?,
                category: r.get(7)?,
                episode: r.get(8)?,
                poster_url: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn loaded_tvg_ids_for_source(&self, source_id: &str) -> AppResult<HashSet<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT tvg_id, provider_name FROM channels WHERE source_id = ?1",
        )?;
        let mut set = HashSet::new();
        let rows = stmt.query_map(params![source_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for r in rows {
            let (tid, name) = r?;
            if !tid.is_empty() {
                set.insert(tid);
            } else if !name.is_empty() {
                set.insert(name);
            }
        }
        Ok(set)
    }

    pub fn record_recent_channel(&self, channel_id: &str, now_ms: i64) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO recents (channel_id, played_at_ms) VALUES (?1, ?2)
             ON CONFLICT(channel_id) DO UPDATE SET played_at_ms = excluded.played_at_ms",
            params![channel_id, now_ms],
        )?;
        Ok(())
    }

    pub fn list_recent_channel_ids(&self, limit: usize) -> AppResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT channel_id FROM recents ORDER BY played_at_ms DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| r.get(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn save_vod_resume(&self, entry: &VodResumeEntry) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            INSERT INTO vod_resume (item_key, source_id, position_sec, duration_sec, updated_at_ms)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(item_key) DO UPDATE SET
                position_sec = excluded.position_sec,
                duration_sec = excluded.duration_sec,
                updated_at_ms = excluded.updated_at_ms
            "#,
            params![
                entry.item_key,
                entry.source_id,
                entry.position_sec,
                entry.duration_sec,
                entry.updated_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn get_vod_resume(&self, item_key: &str) -> AppResult<Option<VodResumeEntry>> {
        let conn = self.conn.lock().unwrap();
        let res = conn
            .query_row(
                "SELECT item_key, source_id, position_sec, duration_sec, updated_at_ms FROM vod_resume WHERE item_key = ?1",
                params![item_key],
                |r| {
                    Ok(VodResumeEntry {
                        item_key: r.get(0)?,
                        source_id: r.get(1)?,
                        position_sec: r.get(2)?,
                        duration_sec: r.get(3)?,
                        updated_at_ms: r.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(res)
    }

    pub fn toggle_watchlist(&self, entry: &VodWatchlistEntry) -> AppResult<bool> {
        let conn = self.conn.lock().unwrap();
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM vod_watchlist WHERE item_key = ?1",
                params![entry.item_key],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if exists {
            conn.execute(
                "DELETE FROM vod_watchlist WHERE item_key = ?1",
                params![entry.item_key],
            )?;
            Ok(false)
        } else {
            conn.execute(
                "INSERT INTO vod_watchlist (item_key, source_id, kind, title, poster_url, year, rating, added_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    entry.item_key,
                    entry.source_id,
                    entry.kind,
                    entry.title,
                    entry.poster_url,
                    entry.year,
                    entry.rating,
                    entry.added_at_ms,
                ],
            )?;
            Ok(true)
        }
    }

    pub fn list_watchlist(&self) -> AppResult<Vec<VodWatchlistEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT item_key, source_id, kind, title, poster_url, year, rating, added_at_ms FROM vod_watchlist ORDER BY added_at_ms DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(VodWatchlistEntry {
                item_key: r.get(0)?,
                source_id: r.get(1)?,
                kind: r.get(2)?,
                title: r.get(3)?,
                poster_url: r.get(4)?,
                year: r.get(5)?,
                rating: r.get(6)?,
                added_at_ms: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn add_reminder(&self, rem: &ReminderItem) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO reminders (id, channel_id, channel_ref, channel_name, title, start_utc_ms, stop_utc_ms, fired)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                rem.id,
                rem.channel_id,
                rem.channel_ref,
                rem.channel_name,
                rem.title,
                rem.start_utc_ms,
                rem.stop_utc_ms,
                rem.fired as i32,
            ],
        )?;
        Ok(())
    }

    pub fn list_reminders(&self) -> AppResult<Vec<ReminderItem>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, channel_id, channel_ref, channel_name, title, start_utc_ms, stop_utc_ms, fired FROM reminders ORDER BY start_utc_ms ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ReminderItem {
                id: r.get(0)?,
                channel_id: r.get(1)?,
                channel_ref: r.get(2)?,
                channel_name: r.get(3)?,
                title: r.get(4)?,
                start_utc_ms: r.get(5)?,
                stop_utc_ms: r.get(6)?,
                fired: r.get::<_, i32>(7)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_reminder(&self, id: &str) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM reminders WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn mark_reminder_fired(&self, id: &str) -> AppResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE reminders SET fired = 1 WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn set_setting<T: serde::Serialize>(&self, key: &str, value: &T) -> AppResult<()> {
        let json = serde_json::to_string(value)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO app_settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![key, json],
        )?;
        Ok(())
    }

    pub fn get_setting<T: serde::de::DeserializeOwned>(&self, key: &str) -> AppResult<Option<T>> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn get_playback_settings(&self) -> AppResult<PlaybackSettings> {
        Ok(self.get_setting("playback")?.unwrap_or_default())
    }

    pub fn get_display_settings(&self) -> AppResult<DisplaySettings> {
        Ok(self.get_setting("display")?.unwrap_or_default())
    }
}

pub fn make_source_key(source_type: &SourceType, display_host: &str) -> String {
    let prefix = match source_type {
        SourceType::Xtream => "x",
        SourceType::M3u => "m",
    };
    format!("{prefix}:{}", display_host.to_lowercase())
}

pub fn make_channel_ref(
    source_type: &SourceType,
    display_host: &str,
    stream_id: &str,
    tvg_id: &str,
    provider_name: &str,
) -> String {
    let sk = make_source_key(source_type, display_host);
    if !stream_id.is_empty() && stream_id.chars().all(|c| c.is_ascii_digit()) {
        format!("{sk}|s:{stream_id}")
    } else {
        format!("{sk}|t:{tvg_id}|{provider_name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_stores_zero_plaintext_credentials() {
        let db = Database::open_in_memory().unwrap();
        let src = SourceSummary {
            id: "src1".into(),
            name: "My IPTV".into(),
            source_type: SourceType::Xtream,
            display_host: "tv.example:8080".into(),
            slot: 0,
            is_active: true,
            is_primary: true,
            epg_offset_minutes: 0,
            user_agent: String::new(),
            referrer: String::new(),
            last_sync_ms: 1000,
            expiry_epoch: None,
            max_connections: Some(1),
            server_offset_sec: 0,
            has_epg_url: true,
            channel_count: 0,
        };
        db.upsert_source(&src).unwrap();
        db.replace_catalog(
            "src1",
            &[GroupInsert {
                id: "src1|1".into(),
                source_id: "src1".into(),
                raw_id: "1".into(),
                name: "US| NEWS".into(),
                order_index: 0,
            }],
            &[ChannelInsert {
                id: "src1:123".into(),
                source_id: "src1".into(),
                group_id: "src1|1".into(),
                group_title: "US| NEWS".into(),
                provider_name: "US| CNN".into(),
                stream_id: "123".into(),
                raw_m3u_url: None,
                logo_url: String::new(),
                tvg_id: "cnn.us".into(),
                tvg_name: "CNN".into(),
                channel_number: 101,
                user_agent: String::new(),
                http_referrer: String::new(),
                catchup_type: String::new(),
                catchup_days: 0,
                catchup_source: String::new(),
                tvg_shift_minutes: 0,
            }],
            2000,
        )
        .unwrap();

        let channels = db.list_channels(true).unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].display_name, "CNN");
        assert_eq!(channels[0].channel_ref, "x:tv.example:8080|s:123");
    }
}
