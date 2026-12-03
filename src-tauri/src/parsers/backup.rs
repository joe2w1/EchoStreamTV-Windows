use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

use crate::db::sqlite::{make_source_key, Database};
use crate::error::{AppError, AppResult};
use crate::models::{ChannelEditInput, NameCleanupConfig, ReminderItem, SourceType};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupSource {
    pub key: String,
    pub name: String,
    #[serde(rename = "type")]
    pub source_type: String,
    #[serde(default)]
    pub epg_offset_minutes: i32,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub referrer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupGroupRef {
    pub source: String,
    pub name: String,
    #[serde(default)]
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupChannelEdit {
    pub channel: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub custom_name: Option<String>,
    #[serde(default)]
    pub group_order: Option<i32>,
    #[serde(default)]
    pub favorite_order: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupReminder {
    pub channel: String,
    pub channel_name: String,
    pub title: String,
    pub start_ms: i64,
    pub stop_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UniversalBackupV2 {
    pub app: String,
    pub version: u32,
    pub from: String,
    pub created_at: i64,
    #[serde(default)]
    pub sources: Vec<BackupSource>,
    #[serde(default)]
    pub favourites: Vec<String>,
    #[serde(default)]
    pub hidden_groups: Vec<BackupGroupRef>,
    #[serde(default)]
    pub shown_groups: Vec<BackupGroupRef>,
    #[serde(default)]
    pub channel_edits: Vec<BackupChannelEdit>,
    #[serde(default)]
    pub name_cleanup: NameCleanupConfig,
    #[serde(default)]
    pub reminders: Vec<BackupReminder>,
    #[serde(default)]
    pub platform: Value,
}

/// Exports Universal Backup v2 (specs/backup_format.md). Never includes passwords, tokens, or PINs.
pub fn export_backup_v2(db: &Database, now_ms: i64) -> AppResult<UniversalBackupV2> {
    let sources = db.list_sources()?;
    let mut source_key_by_id = HashMap::new();
    let mut b_sources = Vec::new();
    for s in &sources {
        let sk = make_source_key(&s.source_type, &s.display_host);
        source_key_by_id.insert(s.id.clone(), sk.clone());
        b_sources.push(BackupSource {
            key: sk,
            name: s.name.clone(),
            source_type: match s.source_type {
                SourceType::Xtream => "XTREAM".into(),
                SourceType::M3u => "M3U".into(),
            },
            epg_offset_minutes: s.epg_offset_minutes,
            user_agent: s.user_agent.clone(),
            referrer: s.referrer.clone(),
        });
    }

    let groups = db.list_groups(None)?;
    let mut hidden_groups = Vec::new();
    let mut shown_groups = Vec::new();
    for g in groups {
        let Some(sk) = source_key_by_id.get(&g.source_id) else {
            continue;
        };
        let gref = BackupGroupRef {
            source: sk.clone(),
            name: g.name,
            id: g.raw_id,
        };
        if g.is_hidden {
            hidden_groups.push(gref);
        } else {
            shown_groups.push(gref);
        }
    }

    let edits = db.list_all_channel_edits()?;
    let mut favourites = Vec::new();
    let mut channel_edits = Vec::new();
    for e in edits {
        if e.is_favorite == Some(true) {
            favourites.push(e.channel_ref.clone());
        }
        if e.is_hidden == Some(true)
            || e.custom_name.is_some()
            || e.group_order.is_some()
            || e.favorite_order.is_some()
        {
            channel_edits.push(BackupChannelEdit {
                channel: e.channel_ref,
                hidden: e.is_hidden.unwrap_or(false),
                custom_name: e.custom_name,
                group_order: e.group_order,
                favorite_order: e.favorite_order,
            });
        }
    }

    let name_cleanup = db
        .get_setting::<NameCleanupConfig>("name_cleanup")?
        .unwrap_or_default();

    let reminders = db
        .list_reminders()?
        .into_iter()
        .map(|r| BackupReminder {
            channel: r.channel_ref,
            channel_name: r.channel_name,
            title: r.title,
            start_ms: r.start_utc_ms,
            stop_ms: r.stop_utc_ms,
        })
        .collect();

    let playback = db.get_playback_settings()?;
    let display = db.get_display_settings()?;
    let platform = serde_json::json!({
        "windows": {
            "playback": playback,
            "display": display
        }
    });

    Ok(UniversalBackupV2 {
        app: "EchoStreamTV".into(),
        version: 2,
        from: "windows".into(),
        created_at: now_ms,
        sources: b_sources,
        favourites,
        hidden_groups,
        shown_groups,
        channel_edits,
        name_cleanup,
        reminders,
        platform,
    })
}

pub fn import_backup_v2(db: &Database, raw_json: &str) -> AppResult<usize> {
    let backup: UniversalBackupV2 = serde_json::from_str(raw_json)?;
    if backup.app != "EchoStreamTV" || backup.version == 0 {
        return Err(AppError::Invalid("Not a valid EchoStreamTV backup file.".into()));
    }

    let mut restored_items = 0usize;

    // 1. Source settings (epgOffsetMinutes, userAgent, referrer)
    let existing_sources = db.list_sources()?;
    for mut src in existing_sources {
        let sk = make_source_key(&src.source_type, &src.display_host);
        if let Some(bs) = backup.sources.iter().find(|b| b.key == sk) {
            src.epg_offset_minutes = bs.epg_offset_minutes;
            src.user_agent = bs.user_agent.clone();
            src.referrer = bs.referrer.clone();
            db.upsert_source(&src)?;
            restored_items += 1;
        }
    }

    // 2. Group visibility
    let mut source_by_key = HashMap::new();
    for s in db.list_sources()? {
        source_by_key.insert(make_source_key(&s.source_type, &s.display_host), s.id);
    }

    let mut updates = Vec::new();
    for (sk, sid) in &source_by_key {
        let groups = db.list_groups(Some(sid))?;
        let hidden_for_src: Vec<&BackupGroupRef> =
            backup.hidden_groups.iter().filter(|g| &g.source == sk).collect();
        let shown_for_src: Vec<&BackupGroupRef> =
            backup.shown_groups.iter().filter(|g| &g.source == sk).collect();

        if !hidden_for_src.is_empty() {
            for g in groups {
                let is_hid = hidden_for_src.iter().any(|h| {
                    (!h.id.is_empty() && h.id == g.raw_id) || h.name.eq_ignore_ascii_case(&g.name)
                });
                updates.push((g.id, is_hid));
            }
        } else if !shown_for_src.is_empty() {
            for g in groups {
                let is_shown = shown_for_src.iter().any(|sh| {
                    (!sh.id.is_empty() && sh.id == g.raw_id) || sh.name.eq_ignore_ascii_case(&g.name)
                });
                updates.push((g.id, !is_shown));
            }
        }
    }
    if !updates.is_empty() {
        restored_items += updates.len();
        db.bulk_set_groups_hidden(&updates)?;
    }

    // 3. Favourites and channel edits
    for fav in &backup.favourites {
        db.upsert_channel_edit(&ChannelEditInput {
            channel_ref: fav.clone(),
            is_favorite: Some(true),
            favorite_order: None,
            is_hidden: None,
            custom_name: None,
            group_order: None,
            is_locked: None,
        })?;
        restored_items += 1;
    }

    for ce in &backup.channel_edits {
        db.upsert_channel_edit(&ChannelEditInput {
            channel_ref: ce.channel.clone(),
            is_favorite: None,
            favorite_order: ce.favorite_order,
            is_hidden: Some(ce.hidden),
            custom_name: ce.custom_name.clone(),
            group_order: ce.group_order,
            is_locked: None,
        })?;
        restored_items += 1;
    }

    // 4. Name cleanup
    db.set_setting("name_cleanup", &backup.name_cleanup)?;

    // 5. Reminders
    for r in &backup.reminders {
        db.add_reminder(&ReminderItem {
            id: format!("rem:{}:{}", r.channel, r.start_ms),
            channel_id: String::new(),
            channel_ref: r.channel.clone(),
            channel_name: r.channel_name.clone(),
            title: r.title.clone(),
            start_utc_ms: r.start_ms,
            stop_utc_ms: r.stop_ms,
            fired: false,
        })?;
        restored_items += 1;
    }

    Ok(restored_items)
}
