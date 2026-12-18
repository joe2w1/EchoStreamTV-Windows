use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use url::Url;

use crate::db::sqlite::{make_source_key, Database};
use crate::error::{AppError, AppResult};
use crate::models::{
    ChannelEditInput, ChannelGroup, DisplaySettings, NameCleanupConfig, PlaybackSettings,
    ReminderItem, SourceCredentials, SourceType,
};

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

/// A channel matched by hand to a guide channel (P4-12), in `platform.windows.guideMatches`
/// since Sprint 13: the other apps' readers keep to the shared fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupGuideMatch {
    /// The channel's reference, as favourites use.
    pub channel: String,
    /// The guide's source by its source key; empty when that source is gone.
    #[serde(default)]
    pub guide_source: String,
    pub guide_channel: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupImportReport {
    pub restored_items: usize,
    pub restored_playback: Option<PlaybackSettings>,
}

pub fn looks_like_login(value: &str) -> bool {
    let v = value.to_ascii_lowercase();
    v.contains("password=")
        || v.contains("username=")
        || v.contains("/live/")
        || v.contains("/movie/")
        || v.contains("/series/")
        || v.contains("/timeshift/")
        || v.contains("get.php")
}

fn collect_secrets(creds: &[SourceCredentials]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |s: &str| {
        if !s.is_empty() && seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    };

    let extract_url_params = |raw: &str, push_fn: &mut dyn FnMut(&str)| {
        if let Ok(parsed) = Url::parse(raw) {
            for (k, v) in parsed.query_pairs() {
                if matches!(
                    k.to_ascii_lowercase().as_str(),
                    "username" | "password" | "user" | "pass" | "token"
                ) && v.len() >= 4
                {
                    push_fn(&v);
                }
            }
        }
    };

    for cred in creds {
        match cred {
            SourceCredentials::Xtream(x) => {
                if x.username.len() >= 6 {
                    push(&x.username);
                }
                if x.password.len() >= 4 {
                    push(&x.password);
                }
                extract_url_params(&x.server, &mut push);
            }
            SourceCredentials::M3u(m) => {
                extract_url_params(&m.playlist_url, &mut push);
                // Several guide URLs, one per line (P4-12).
                for url in crate::parsers::m3u::split_guide_urls(&m.epg_url) {
                    extract_url_params(&url, &mut push);
                }
            }
        }
    }
    out
}

pub fn secrets_in(text: &str, creds: &[SourceCredentials]) -> Vec<String> {
    collect_secrets(creds)
        .into_iter()
        .filter(|s| text.contains(s.as_str()))
        .collect()
}

pub fn source_key_of(address: &str, xtream: bool) -> String {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let after_scheme = match trimmed.find("://") {
        Some(idx) => &trimmed[idx + 3..],
        None => trimmed,
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    let host_port = authority
        .rsplit('@')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host_port.is_empty() {
        return String::new();
    }
    if xtream {
        format!("x:{host_port}")
    } else {
        format!("m:{host_port}")
    }
}

pub fn channel_ref_from_stream_url(
    source_key: &str,
    stream_url: &str,
    tvg_id: &str,
    provider_name: &str,
) -> String {
    if source_key.starts_with("x:") {
        let no_query = stream_url.split(['?', '#']).next().unwrap_or("");
        let last_seg = no_query.rsplit('/').next().unwrap_or("");
        let stem = last_seg.split('.').next().unwrap_or("");
        if !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()) {
            return format!("{source_key}|s:{stem}");
        }
    }
    format!("{source_key}|t:{tvg_id}|{provider_name}")
}

pub fn parse_channel_ref(ref_str: &str) -> Option<(String, String)> {
    let bar = ref_str.find('|')?;
    if bar <= 2 || (!ref_str.starts_with("x:") && !ref_str.starts_with("m:")) {
        return None;
    }
    let source = &ref_str[..bar];
    let rest = &ref_str[bar + 1..];
    let stream_id = rest.strip_prefix("s:").unwrap_or("");
    Some((source.to_string(), stream_id.to_string()))
}

fn is_unsafe_string(s: &str, secret_list: &[String]) -> bool {
    looks_like_login(s)
        || secret_list
            .iter()
            .any(|sec| !sec.is_empty() && s.contains(sec.as_str()))
}

fn sanitize_string(s: &str, secret_list: &[String]) -> String {
    if is_unsafe_string(s, secret_list) {
        String::new()
    } else {
        s.to_string()
    }
}

pub fn sanitize_json_value(val: &mut Value, secret_list: &[String]) {
    match val {
        Value::String(s) => {
            if is_unsafe_string(s, secret_list) {
                *s = String::new();
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                sanitize_json_value(item, secret_list);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                sanitize_json_value(v, secret_list);
            }
        }
        _ => {}
    }
}

fn group_matches(g: &ChannelGroup, ref_g: &BackupGroupRef) -> bool {
    if !ref_g.id.is_empty() && !g.raw_id.is_empty() {
        ref_g.id == g.raw_id
    } else {
        ref_g.name == g.name || ref_g.name.eq_ignore_ascii_case(&g.name)
    }
}

/// Exports Universal Backup v2 (specs/backup_format.md). Never includes passwords, tokens, or PINs.
pub fn export_backup_v2(db: &Database, now_ms: i64) -> AppResult<UniversalBackupV2> {
    export_backup_v2_checked(db, &[], now_ms)
}

pub fn export_backup_v2_checked(
    db: &Database,
    creds: &[SourceCredentials],
    now_ms: i64,
) -> AppResult<UniversalBackupV2> {
    let secret_list = collect_secrets(creds);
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
            user_agent: sanitize_string(&s.user_agent, &secret_list),
            referrer: sanitize_string(&s.referrer, &secret_list),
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
        let clean_custom_name = e
            .custom_name
            .filter(|n| !is_unsafe_string(n, &secret_list));
        if e.is_hidden == Some(true)
            || clean_custom_name.is_some()
            || e.group_order.is_some()
            || e.favorite_order.is_some()
        {
            channel_edits.push(BackupChannelEdit {
                channel: e.channel_ref,
                hidden: e.is_hidden.unwrap_or(false),
                custom_name: clean_custom_name,
                group_order: e.group_order,
                favorite_order: e.favorite_order,
            });
        }
    }

    let mut name_cleanup = db
        .get_setting::<NameCleanupConfig>("name_cleanup")?
        .unwrap_or_default();
    name_cleanup
        .prefixes
        .retain(|p| !is_unsafe_string(p, &secret_list));

    let reminders = db
        .list_reminders()?
        .into_iter()
        .filter(|r| r.stop_utc_ms > now_ms)
        .map(|r| BackupReminder {
            channel: r.channel_ref,
            channel_name: sanitize_string(&r.channel_name, &secret_list),
            title: sanitize_string(&r.title, &secret_list),
            start_ms: r.start_utc_ms,
            stop_ms: r.stop_utc_ms,
        })
        .collect();

    let guide_matches: Vec<BackupGuideMatch> = db
        .list_epg_mappings()?
        .into_iter()
        .filter(|m| !is_unsafe_string(&m.epg_channel_id, &secret_list))
        .map(|m| BackupGuideMatch {
            channel: m.channel_ref,
            guide_source: source_key_by_id.get(&m.epg_source_id).cloned().unwrap_or_default(),
            guide_channel: m.epg_channel_id,
        })
        .collect();

    let playback = db.get_playback_settings()?;
    let display = db.get_display_settings()?;
    let mut platform = serde_json::json!({
        "windows": {
            "playback": playback,
            "display": display,
            "guideMatches": guide_matches
        }
    });
    sanitize_json_value(&mut platform, &secret_list);

    let backup = UniversalBackupV2 {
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
    };

    let serialized = serde_json::to_string(&backup)?;
    let leaked = secrets_in(&serialized, creds);
    if !leaked.is_empty() {
        return Err(AppError::Security(
            "Backup export aborted: credential leak detected.".into(),
        ));
    }

    Ok(backup)
}

pub fn import_backup_v2(
    db: &Database,
    raw_json: &str,
    now_ms: i64,
) -> AppResult<BackupImportReport> {
    let backup: UniversalBackupV2 = serde_json::from_str(raw_json)?;
    if backup.app != "EchoStreamTV" || !(1..=2).contains(&backup.version) {
        return Err(AppError::Invalid("Not a valid EchoStreamTV backup file.".into()));
    }

    let mut restored_items = 0usize;

    // 1. Source settings (epgOffsetMinutes, userAgent, referrer)
    let existing_sources = db.list_sources()?;
    for mut src in existing_sources {
        let sk = make_source_key(&src.source_type, &src.display_host);
        if let Some(bs) = backup.sources.iter().find(|b| b.key == sk) {
            src.epg_offset_minutes = bs.epg_offset_minutes;
            src.user_agent = if looks_like_login(&bs.user_agent) {
                String::new()
            } else {
                bs.user_agent.clone()
            };
            src.referrer = if looks_like_login(&bs.referrer) {
                String::new()
            } else {
                bs.referrer.clone()
            };
            db.upsert_source(&src)?;
            restored_items += 1;
        }
    }

    // 2. Group visibility (additive hide-only for hiddenGroups; exact set for shownGroups)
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
                if hidden_for_src.iter().any(|h| group_matches(&g, h)) {
                    updates.push((g.id, true));
                }
            }
        } else if !shown_for_src.is_empty() {
            for g in groups {
                let is_shown = shown_for_src.iter().any(|sh| group_matches(&g, sh));
                updates.push((g.id, !is_shown));
            }
        }
    }
    if !updates.is_empty() {
        restored_items += updates.len();
        db.bulk_set_groups_hidden(&updates)?;
    }

    // 3. Favourites and channel edits, in one transaction (P2-15)
    let mut edits = Vec::with_capacity(backup.favourites.len() + backup.channel_edits.len());
    for fav in &backup.favourites {
        edits.push(ChannelEditInput {
            channel_ref: fav.clone(),
            is_favorite: Some(true),
            favorite_order: None,
            is_hidden: None,
            custom_name: None,
            group_order: None,
            is_locked: None,
        });
        restored_items += 1;
    }

    for ce in &backup.channel_edits {
        let clean_custom_name = ce
            .custom_name
            .as_ref()
            .filter(|n| !looks_like_login(n))
            .cloned();
        edits.push(ChannelEditInput {
            channel_ref: ce.channel.clone(),
            is_favorite: None,
            favorite_order: ce.favorite_order,
            is_hidden: Some(ce.hidden),
            custom_name: clean_custom_name,
            group_order: ce.group_order,
            is_locked: None,
        });
        restored_items += 1;
    }
    db.upsert_channel_edits(&edits)?;

    // 4. Name cleanup
    let mut name_cleanup = backup.name_cleanup.clone();
    name_cleanup.prefixes.retain(|p| !looks_like_login(p));
    db.set_setting("name_cleanup", &name_cleanup)?;

    // 5. Reminders (prune expired in DB and skip expired in backup)
    db.prune_expired_reminders(now_ms)?;
    for r in &backup.reminders {
        if r.stop_ms <= now_ms {
            continue;
        }
        let channel_id = db.get_channel_id_by_ref(&r.channel)?.unwrap_or_default();
        let clean_channel_name = if looks_like_login(&r.channel_name) {
            String::new()
        } else {
            r.channel_name.clone()
        };
        let clean_title = if looks_like_login(&r.title) {
            String::new()
        } else {
            r.title.clone()
        };
        db.add_reminder(&ReminderItem {
            id: format!("rem:{}:{}", r.channel, r.start_ms),
            channel_id,
            channel_ref: r.channel.clone(),
            channel_name: clean_channel_name,
            title: clean_title,
            start_utc_ms: r.start_ms,
            stop_utc_ms: r.stop_ms,
            fired: false,
        })?;
        restored_items += 1;
    }

    // 6. Platform-specific Windows settings (never overwrite parental locks)
    let mut restored_playback = None;
    if let Some(win_orig) = backup.platform.get("windows").filter(|v| v.is_object()) {
        let mut win = win_orig.clone();
        sanitize_json_value(&mut win, &[]);
        if let Some(pb_val) = win.get("playback") {
            if let Ok(pb) = serde_json::from_value::<PlaybackSettings>(pb_val.clone()) {
                db.set_setting("playback", &pb)?;
                restored_playback = Some(pb);
                restored_items += 1;
            }
        }
        if let Some(disp_val) = win.get("display") {
            if let Ok(mut disp) = serde_json::from_value::<DisplaySettings>(disp_val.clone()) {
                let existing = db.get_display_settings()?;
                disp.parental_lock_settings = existing.parental_lock_settings;
                disp.parental_lock_vod = existing.parental_lock_vod;
                db.set_setting("display", &disp)?;
                restored_items += 1;
            }
        }
        // Guide matches (Sprint 13). A guide source not here is stored as none, which every
        // guide import allows, as for a match whose source was deleted.
        if let Some(gm) = win.get("guideMatches") {
            let matches: Vec<BackupGuideMatch> = serde_json::from_value(gm.clone()).unwrap_or_default();
            for m in matches {
                if m.channel.trim().is_empty() || m.guide_channel.trim().is_empty() || looks_like_login(&m.guide_channel) {
                    continue;
                }
                let source_id = source_by_key.get(&m.guide_source).cloned().unwrap_or_default();
                db.set_epg_mapping(&m.channel, &source_id, &m.guide_channel, now_ms)?;
                restored_items += 1;
            }
        }
    }

    Ok(BackupImportReport {
        restored_items,
        restored_playback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sqlite::{make_channel_ref, ChannelInsert, GroupInsert};
    use crate::models::{M3uCredentials, SourceSummary, XtreamCredentials};
    use std::path::Path;

    fn specs_dir() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("EchoStreamTV")
            .join("specs")
    }

    #[derive(Deserialize)]
    struct LoginFilterCase {
        value: String,
        expected: bool,
    }

    #[derive(Deserialize)]
    struct LoginFilterSpec {
        cases: Vec<LoginFilterCase>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct SourceCase {
        server: String,
        playlist_url: String,
        expected: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ChannelCase {
        source: String,
        stream_url: String,
        expected: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ParseCase {
        #[serde(rename = "ref")]
        ref_str: String,
        source: String,
        stream_id: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct BackupV2Spec {
        source_cases: Vec<SourceCase>,
        channel_cases: Vec<ChannelCase>,
        parse_cases: Vec<ParseCase>,
    }

    fn test_source(id: &str, stype: SourceType, display_host: &str) -> SourceSummary {
        SourceSummary {
            id: id.into(),
            name: "Test Source".into(),
            source_type: stype,
            display_host: display_host.into(),
            slot: 1,
            is_active: true,
            is_primary: true,
            epg_offset_minutes: 0,
            user_agent: String::new(),
            referrer: String::new(),
            last_sync_ms: 0,
            expiry_epoch: None,
            max_connections: None,
            server_offset_sec: 0,
            has_epg_url: false,
            channel_count: 0,
            vod_count: 0,
            allow_insecure_tls: false,
        }
    }

    fn test_channel(
        id: &str,
        source_id: &str,
        group_id: &str,
        group_title: &str,
        name: &str,
        stream_id: &str,
        tvg_id: &str,
    ) -> ChannelInsert {
        ChannelInsert {
            id: id.into(),
            source_id: source_id.into(),
            group_id: group_id.into(),
            group_title: group_title.into(),
            provider_name: name.into(),
            stream_id: stream_id.into(),
            raw_m3u_url: None,
            logo_url: String::new(),
            tvg_id: tvg_id.into(),
            tvg_name: name.into(),
            channel_number: 1,
            user_agent: String::new(),
            http_referrer: String::new(),
            catchup_type: String::new(),
            catchup_days: 0,
            catchup_source: String::new(),
            tvg_shift_minutes: 0,
        }
    }

    #[test]
    fn backup_login_filter_spec_cases() {
        let raw = std::fs::read_to_string(specs_dir().join("backup_login_filter.json"))
            .expect("read backup_login_filter.json");
        let spec: LoginFilterSpec = serde_json::from_str(&raw).expect("parse login filter spec");
        for case in &spec.cases {
            assert_eq!(
                looks_like_login(&case.value),
                case.expected,
                "looks_like_login({:?})",
                case.value
            );
        }
    }

    #[test]
    fn backup_v2_spec_cases() {
        let raw = std::fs::read_to_string(specs_dir().join("backup_v2_cases.json"))
            .expect("read backup_v2_cases.json");
        let spec: BackupV2Spec = serde_json::from_str(&raw).expect("parse backup_v2_cases.json");

        for sc in &spec.source_cases {
            assert_eq!(source_key_of(&sc.server, true), sc.expected);
            assert_eq!(source_key_of(&sc.playlist_url, true), sc.expected);
        }

        for cc in &spec.channel_cases {
            assert_eq!(
                channel_ref_from_stream_url(&cc.source, &cc.stream_url, "", ""),
                cc.expected
            );
        }

        for pc in &spec.parse_cases {
            match parse_channel_ref(&pc.ref_str) {
                Some((src, sid)) => {
                    assert_eq!(src, pc.source);
                    assert_eq!(sid, pc.stream_id);
                }
                None => {
                    assert!(pc.source.is_empty() && pc.stream_id.is_empty());
                }
            }
        }
    }

    #[test]
    fn android_compatible_m3u_channel_ref() {
        let m_key = source_key_of("https://m3u.example.com:8443/list.m3u", false);
        assert_eq!(m_key, "m:m3u.example.com:8443");
        let cref = channel_ref_from_stream_url(
            &m_key,
            "https://m3u.example.com:8443/stream/999.ts",
            "cnn.us",
            "CNN HD",
        );
        assert_eq!(cref, "m:m3u.example.com:8443|t:cnn.us|CNN HD");
        assert_eq!(
            parse_channel_ref(&cref),
            Some(("m:m3u.example.com:8443".into(), String::new()))
        );
    }

    #[test]
    fn secrets_redaction_on_export_and_import() {
        let db = Database::open_in_memory().unwrap();
        let mut src = test_source("s1", SourceType::Xtream, "tv.test:8080");
        src.user_agent = "Agent/secret_pass_99".into();
        src.referrer = "http://h/live/u/p/1.ts".into();
        db.upsert_source(&src).unwrap();

        let creds = vec![
            SourceCredentials::Xtream(XtreamCredentials {
                server: "http://tv.test:8080".into(),
                username: "alice_user".into(),
                password: "secret_pass_99".into(),
                epg_url: String::new(),
            }),
            SourceCredentials::M3u(M3uCredentials {
                playlist_url: "https://m3u.test/get?token=tok_xyz_123".into(),
                epg_url: "https://m3u.test/epg?pass=epg_secret".into(),
            }),
        ];

        db.set_setting(
            "name_cleanup",
            &NameCleanupConfig {
                country_prefixes: true,
                prefixes: vec!["VIP |".into(), "tok_xyz_123".into(), "http://h/movie/u/p/1.mkv".into()],
            },
        )
        .unwrap();

        let now_ms = 1_700_000_000_000_i64;
        db.add_reminder(&ReminderItem {
            id: "r1".into(),
            channel_id: String::new(),
            channel_ref: "x:tv.test:8080|s:1".into(),
            channel_name: "alice_user News".into(),
            title: "epg_secret Show".into(),
            start_utc_ms: now_ms + 10_000,
            stop_utc_ms: now_ms + 20_000,
            fired: false,
        })
        .unwrap();

        let exported = export_backup_v2_checked(&db, &creds, now_ms).expect("export checked");
        let json_text = serde_json::to_string(&exported).unwrap();
        assert!(secrets_in(&json_text, &creds).is_empty());
        assert_eq!(exported.sources[0].user_agent, "");
        assert_eq!(exported.sources[0].referrer, "");
        assert_eq!(exported.name_cleanup.prefixes, vec!["VIP |".to_string()]);
        assert_eq!(exported.reminders[0].channel_name, "");
        assert_eq!(exported.reminders[0].title, "");

        // Import redacts login-like values
        let dirty_json = r#"{
            "app": "EchoStreamTV",
            "version": 2,
            "from": "windows",
            "createdAt": 1700000000000,
            "sources": [{
                "key": "x:tv.test:8080",
                "name": "Test",
                "type": "XTREAM",
                "epgOffsetMinutes": 30,
                "userAgent": "http://h/live/u/p/1.ts",
                "referrer": "SafeRef/1.0"
            }],
            "channelEdits": [{
                "channel": "x:tv.test:8080|s:1",
                "hidden": false,
                "customName": "http://h/get.php?username=a&password=b"
            }],
            "nameCleanup": {
                "countryPrefixes": false,
                "prefixes": ["US |", "x?Password=123"]
            }
        }"#;
        import_backup_v2(&db, dirty_json, now_ms).unwrap();
        let got_src = db.list_sources().unwrap().into_iter().next().unwrap();
        assert_eq!(got_src.user_agent, "");
        assert_eq!(got_src.referrer, "SafeRef/1.0");
        assert_eq!(got_src.epg_offset_minutes, 30);

        let nc: NameCleanupConfig = db.get_setting("name_cleanup").unwrap().unwrap();
        assert_eq!(nc.prefixes, vec!["US |".to_string()]);
    }

    #[test]
    fn additive_hide_only_and_group_matching_id_first() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&test_source("s1", SourceType::Xtream, "tv.test:8080"))
            .unwrap();
        db.replace_catalog(
            "s1",
            &[
                GroupInsert {
                    id: "s1|10".into(),
                    source_id: "s1".into(),
                    raw_id: "10".into(),
                    name: "News".into(),
                    order_index: 0,
                },
                GroupInsert {
                    id: "s1|20".into(),
                    source_id: "s1".into(),
                    raw_id: "20".into(),
                    name: "Sports".into(),
                    order_index: 1,
                },
                GroupInsert {
                    id: "s1|30".into(),
                    source_id: "s1".into(),
                    raw_id: "30".into(),
                    name: "Movies".into(),
                    order_index: 2,
                },
            ],
            &[],
            1000,
        )
        .unwrap();

        // Pre-hide group 10 ("News")
        db.set_group_hidden("s1|10", true).unwrap();

        // Backup lists hiddenGroups:
        // - id="999", name="Movies" -> both have id, so id mismatch must NOT hide "Movies"
        // - id="", name="sports" -> empty id falls back to name match, hides "Sports"
        // "News" (id=10) is NOT in hiddenGroups, so additive hide-only must keep it hidden!
        let json = r#"{
            "app": "EchoStreamTV",
            "version": 2,
            "from": "android",
            "createdAt": 1700000000000,
            "hiddenGroups": [
                { "source": "x:tv.test:8080", "name": "Movies", "id": "999" },
                { "source": "x:tv.test:8080", "name": "sports", "id": "" }
            ]
        }"#;
        import_backup_v2(&db, json, 1_700_000_000_000).unwrap();

        let groups = db.list_groups(Some("s1")).unwrap();
        let by_raw: HashMap<String, bool> =
            groups.into_iter().map(|g| (g.raw_id, g.is_hidden)).collect();
        assert_eq!(by_raw.get("10"), Some(&true));
        assert_eq!(by_raw.get("20"), Some(&true));
        assert_eq!(by_raw.get("30"), Some(&false));
    }

    #[test]
    fn guide_matches_go_through_a_backup_by_source_key() {
        use crate::models::EpgMapping;
        let m = |c: &str, s: &str, g: &str| EpgMapping { channel_ref: c.into(), epg_source_id: s.into(), epg_channel_id: g.into() };
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&test_source("s1", SourceType::Xtream, "tv.test:8080")).unwrap();
        let mut guide = test_source("s2", SourceType::M3u, "guide.test");
        guide.slot = 2;
        db.upsert_source(&guide).unwrap();
        db.set_epg_mapping("x:tv.test:8080|s:42", "s2", "CNN.us", 1).unwrap();
        db.set_epg_mapping("x:tv.test:8080|s:43", "deleted-source", "BBC.uk", 1).unwrap();
        let backup = export_backup_v2(&db, 5).unwrap();
        let json = serde_json::to_string(&backup).unwrap();
        assert!(json.contains(r#""guideMatches":[{"channel":"#), "{json}");
        assert_eq!(
            serde_json::from_value::<Vec<BackupGuideMatch>>(backup.platform["windows"]["guideMatches"].clone()).unwrap(),
            vec![
                BackupGuideMatch { channel: "x:tv.test:8080|s:42".into(), guide_source: make_source_key(&SourceType::M3u, "guide.test"), guide_channel: "CNN.us".into() },
                BackupGuideMatch { channel: "x:tv.test:8080|s:43".into(), guide_source: String::new(), guide_channel: "BBC.uk".into() },
            ]
        );

        // Another profile with the same sources under other ids.
        let db2 = Database::open_in_memory().unwrap();
        db2.upsert_source(&test_source("t1", SourceType::Xtream, "tv.test:8080")).unwrap();
        let mut guide2 = test_source("t2", SourceType::M3u, "guide.test");
        guide2.slot = 2;
        db2.upsert_source(&guide2).unwrap();
        let report = import_backup_v2(&db2, &json, 10).unwrap();
        assert!(report.restored_items >= 2);
        assert_eq!(
            db2.list_epg_mappings().unwrap(),
            vec![m("x:tv.test:8080|s:42", "t2", "CNN.us"), m("x:tv.test:8080|s:43", "", "BBC.uk")]
        );

        // A backup from before Sprint 13 has none and changes none.
        let old = serde_json::json!({"app": "EchoStreamTV", "version": 2, "from": "windows", "createdAt": 1, "platform": {"windows": {}}});
        import_backup_v2(&db2, &old.to_string(), 10).unwrap();
        assert_eq!(db2.list_epg_mappings().unwrap().len(), 2);
    }

    #[test]
    fn platform_windows_restore_preserves_parental_locks_and_prunes_reminders() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&test_source("s1", SourceType::Xtream, "tv.test:8080"))
            .unwrap();
        db.replace_catalog(
            "s1",
            &[GroupInsert {
                id: "s1|g1".into(),
                source_id: "s1".into(),
                raw_id: "g1".into(),
                name: "News".into(),
                order_index: 0,
            }],
            &[test_channel("s1:42", "s1", "s1|g1", "News", "CNN", "42", "cnn.us")],
            1000,
        )
        .unwrap();

        let mut disp = DisplaySettings::default();
        disp.parental_lock_settings = true;
        disp.parental_lock_vod = true;
        db.set_setting("display", &disp).unwrap();

        let now_ms = 2_000_000_000_000_i64;
        // Pre-existing expired reminder in DB
        db.add_reminder(&ReminderItem {
            id: "old".into(),
            channel_id: "s1:42".into(),
            channel_ref: "x:tv.test:8080|s:42".into(),
            channel_name: "CNN".into(),
            title: "Old Show".into(),
            start_utc_ms: now_ms - 20_000,
            stop_utc_ms: now_ms - 10_000,
            fired: false,
        })
        .unwrap();

        let json = serde_json::json!({
            "app": "EchoStreamTV",
            "version": 2,
            "from": "windows",
            "createdAt": now_ms,
            "reminders": [
                {
                    "channel": "x:tv.test:8080|s:42",
                    "channelName": "CNN",
                    "title": "Expired Backup Show",
                    "startMs": now_ms - 5_000,
                    "stopMs": now_ms - 1_000
                },
                {
                    "channel": "x:tv.test:8080|s:42",
                    "channelName": "CNN",
                    "title": "Future Show",
                    "startMs": now_ms + 10_000,
                    "stopMs": now_ms + 20_000
                }
            ],
            "platform": {
                "windows": {
                    "playback": {
                        "hwdec": "auto",
                        "bufferSizeMb": 128
                    },
                    "display": {
                        "textScale": 1.25,
                        "parentalLockSettings": false,
                        "parentalLockVod": false
                    }
                }
            }
        });

        let report = import_backup_v2(&db, &json.to_string(), now_ms).unwrap();
        let pb = report.restored_playback.expect("restored_playback");
        assert_eq!(pb.hwdec, "auto");
        assert_eq!(pb.buffer_size_mb, 128);

        let restored_disp = db.get_display_settings().unwrap();
        assert!((restored_disp.text_scale - 1.25).abs() < 0.001);
        assert!(restored_disp.parental_lock_settings);
        assert!(restored_disp.parental_lock_vod);

        let reminders = db.list_reminders().unwrap();
        assert_eq!(reminders.len(), 1);
        assert_eq!(reminders[0].title, "Future Show");
        assert_eq!(reminders[0].channel_id, "s1:42");
        let _ = make_channel_ref;
    }
}
