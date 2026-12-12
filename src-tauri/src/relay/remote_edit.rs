use std::collections::{HashMap, HashSet};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::sqlite::Database;
use crate::error::{AppError, AppResult};
use crate::models::{ChannelItem, NameCleanupConfig, SourceType};
use crate::relay::crypto::{
    decrypt_v1, derive_edit_session, encrypt_v1, format_edit_code, new_edit_code, SealedBlob,
};
use crate::relay::pairing::render_qr_svg;
use crate::relay::{ensure_allowed_base, relay_base_urls, RelaySession};

const EDIT_PIECE_CHARS: usize = 60_000;
const EDIT_MAX_PIECES: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditSessionInfo {
    /// Opaque id for the session kept in Rust; the key, token and relay address stay there.
    pub handle: String,
    pub formatted_code: String,
    pub edit_url: String,
    pub qr_svg: String,
    pub rev: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedEditBatch {
    pub n: u32,
    pub base: u32,
    pub valid_ops: Vec<Value>,
    pub summary: String,
    pub needs_pin: bool,
}

pub async fn start_edit_session(
    client: &Client,
    snapshot_json: &Value,
) -> AppResult<(EditSessionInfo, RelaySession)> {
    let code = new_edit_code();
    let (session_id, key) = derive_edit_session(&code);
    let mut last_err = String::from("Could not reach relay");

    for base in relay_base_urls() {
        let base = base.as_str();
        let resp = client
            .post(format!("{base}/api/e"))
            .json(&serde_json::json!({ "sessionId": session_id }))
            .send()
            .await;

        match resp {
            Ok(r) if r.status().as_u16() == 201 => {
                let body: Value = r.json().await?;
                let tv_token = body
                    .get("tvToken")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| AppError::Relay("Missing tvToken".into()))?
                    .to_string();

                upload_snapshot(client, base, &session_id, &key, &tv_token, 1, snapshot_json).await?;

                let formatted_code = format_edit_code(&code);
                let edit_url = format!("{base}/e#c={code}");
                let qr_svg = render_qr_svg(&edit_url)?;

                return Ok((
                    EditSessionInfo { handle: String::new(), formatted_code, edit_url, qr_svg, rev: 1 },
                    RelaySession::Edit { base_url: base.to_string(), session_id, key, tv_token },
                ));
            }
            Ok(r) => last_err = format!("Relay {base} HTTP {}", r.status()),
            Err(e) => last_err = format!("Relay {base} error: {e}"),
        }
    }

    Err(AppError::Relay(last_err))
}

pub fn split_snapshot_pieces(sealed: &SealedBlob) -> AppResult<Vec<(usize, usize, String, String)>> {
    let ct_bytes = sealed.ciphertext.as_bytes();
    let total = if ct_bytes.is_empty() {
        1
    } else {
        (ct_bytes.len() + EDIT_PIECE_CHARS - 1) / EDIT_PIECE_CHARS
    };
    if total > EDIT_MAX_PIECES {
        return Err(AppError::Relay(format!(
            "Snapshot too large ({total} pieces, max {EDIT_MAX_PIECES})"
        )));
    }
    if ct_bytes.is_empty() {
        return Ok(vec![(0, 1, sealed.iv.clone(), String::new())]);
    }
    let mut pieces = Vec::with_capacity(total);
    for (idx, chunk) in ct_bytes.chunks(EDIT_PIECE_CHARS).enumerate() {
        let data_part = std::str::from_utf8(chunk)
            .map_err(|e| AppError::Relay(format!("Invalid ciphertext UTF-8: {e}")))?
            .to_string();
        pieces.push((idx, total, sealed.iv.clone(), data_part));
    }
    Ok(pieces)
}

pub async fn upload_snapshot(
    client: &Client,
    base: &str,
    session_id: &str,
    key: &str,
    tv_token: &str,
    rev: u32,
    snapshot_json: &Value,
) -> AppResult<()> {
    ensure_allowed_base(base)?;
    let envelope = serde_json::json!({
        "v": 1,
        "kind": "snapshot",
        "data": snapshot_json
    });
    let sealed = encrypt_v1(key, session_id, &envelope)?;
    for (idx, total, iv, data_part) in split_snapshot_pieces(&sealed)? {
        let url = format!("{base}/api/e/{session_id}/snapshot/{rev}/{idx}?of={total}");
        let resp = client
            .put(&url)
            .bearer_auth(tv_token)
            .json(&serde_json::json!({ "iv": iv, "data": data_part }))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(AppError::Relay(format!(
                "Snapshot upload failed HTTP {}",
                resp.status()
            )));
        }
    }
    Ok(())
}

pub fn build_edit_snapshot(
    db: &Database,
    custom_epg_sources: &HashSet<String>,
) -> AppResult<Value> {
    let tv_name = std::env::var("COMPUTERNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "EchoStreamTV Windows".to_string());

    let sources = db.list_sources()?;
    let is_single_source = sources.len() == 1;

    let sources_json: Vec<Value> = sources
        .iter()
        .map(|s| {
            let type_str = match s.source_type {
                SourceType::Xtream => "XTREAM",
                SourceType::M3u => "M3U",
            };
            let has_guide_address = match s.source_type {
                SourceType::M3u => s.has_epg_url,
                SourceType::Xtream => custom_epg_sources.contains(&s.id),
            };
            serde_json::json!({
                "key": s.id,
                "name": s.name,
                "type": type_str,
                "host": s.display_host,
                "on": s.is_active,
                "main": is_single_source,
                "guideTime": s.epg_offset_minutes,
                "hasGuideAddress": has_guide_address
            })
        })
        .collect();

    let all_channels = db.list_all_channels_for_snapshot()?;
    let mut channels_by_group: HashMap<&str, Vec<&ChannelItem>> = HashMap::new();
    for ch in &all_channels {
        channels_by_group
            .entry(ch.group_id.as_str())
            .or_default()
            .push(ch);
    }

    let mut groups_json = Vec::new();
    for s in &sources {
        let groups = db.list_groups(Some(&s.id))?;
        for g in groups {
            let shown = !g.is_hidden;
            let group_channels: Vec<Value> = channels_by_group
                .get(g.id.as_str())
                .map(|chs| {
                    chs.iter()
                        .filter(|ch| shown || ch.is_favorite)
                        .map(|ch| {
                            serde_json::json!({
                                "ref": ch.channel_ref,
                                "name": ch.display_name,
                                "provider": ch.provider_name,
                                "fav": ch.is_favorite,
                                "hidden": ch.is_hidden,
                                "locked": ch.is_locked
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let raw_group_id = match s.source_type {
                SourceType::Xtream => g.raw_id.as_str(),
                SourceType::M3u => "",
            };

            groups_json.push(serde_json::json!({
                "source": s.id,
                "name": g.name,
                "id": raw_group_id,
                "shown": shown,
                "channels": group_channels
            }));
        }
    }

    let mut fav_channels: Vec<(usize, &ChannelItem)> = all_channels
        .iter()
        .enumerate()
        .filter(|(_, ch)| ch.is_favorite && !ch.is_hidden)
        .collect();
    fav_channels.sort_by_key(|(idx, ch)| {
        (
            ch.favorite_order.is_none(),
            ch.favorite_order.unwrap_or(i32::MAX),
            *idx,
        )
    });
    let favourites_json: Vec<&str> = fav_channels
        .into_iter()
        .map(|(_, ch)| ch.channel_ref.as_str())
        .collect();

    let name_cleanup = db
        .get_setting::<NameCleanupConfig>("name_cleanup")?
        .unwrap_or_default();

    Ok(serde_json::json!({
        "from": "windows",
        "tvName": tv_name,
        "can": [
            "rename",
            "favourite",
            "favouriteOrder",
            "move",
            "hide",
            "lock",
            "groups",
            "nameCleanup",
            "sources",
            "guideTime",
            "guideAddress",
            "headers"
        ],
        "sources": sources_json,
        "groups": groups_json,
        "favourites": favourites_json,
        "nameCleanup": {
            "countryPrefixes": name_cleanup.country_prefixes,
            "prefixes": name_cleanup.prefixes
        }
    }))
}

pub async fn poll_edit_changes(
    client: &Client,
    base: &str,
    session_id: &str,
    key: &str,
    tv_token: &str,
    after: u32,
) -> AppResult<Vec<ParsedEditBatch>> {
    ensure_allowed_base(base)?;
    let url = format!("{base}/api/e/{session_id}/changes?after={after}");
    let resp = client.get(&url).bearer_auth(tv_token).send().await?;
    if !resp.status().is_success() {
        return Err(AppError::Relay(format!(
            "Poll changes HTTP {}",
            resp.status()
        )));
    }
    let body: Value = resp.json().await?;
    let mut out = Vec::new();
    if let Some(arr) = body.get("changes").and_then(|v| v.as_array()) {
        for item in arr {
            let n = item.get("n").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let iv = item.get("iv").and_then(|v| v.as_str()).unwrap_or("");
            let ct = item.get("ciphertext").and_then(|v| v.as_str()).unwrap_or("");
            let blob = SealedBlob {
                iv: iv.to_string(),
                ciphertext: ct.to_string(),
            };
            if let Ok(env) = decrypt_v1::<Value>(key, session_id, &blob) {
                if env.get("kind").and_then(|k| k.as_str()) == Some("changes") {
                    if let Some(data) = env.get("data") {
                        out.push(parse_change_list(n, data));
                    }
                }
            }
        }
    }
    Ok(out)
}

pub async fn ack_edit_change(
    client: &Client,
    base: &str,
    session_id: &str,
    tv_token: &str,
    n: u32,
    state: &str,
) -> AppResult<()> {
    ensure_allowed_base(base)?;
    let url = format!("{base}/api/e/{session_id}/changes/{n}");
    let _ = client
        .post(&url)
        .bearer_auth(tv_token)
        .json(&serde_json::json!({ "state": state }))
        .send()
        .await?;
    Ok(())
}

pub async fn end_edit_session(
    client: &Client,
    base: &str,
    session_id: &str,
    tv_token: &str,
) -> AppResult<()> {
    ensure_allowed_base(base)?;
    let url = format!("{base}/api/e/{session_id}");
    let _ = client.delete(&url).bearer_auth(tv_token).send().await?;
    Ok(())
}

fn is_valid_http_url(u: &str) -> bool {
    let rest = if u.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) {
        &u[7..]
    } else if u
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        &u[8..]
    } else {
        return false;
    };
    matches!(rest.chars().next(), Some(c) if c != '/' && !c.is_whitespace())
}

/// A remote-edit operation whose fields have all been checked (P1-25). Only these are ever
/// applied: a missing or wrongly typed field rejects the operation instead of defaulting (a
/// `lock` with `"on": null` used to become an unlock that skipped the PIN).
#[derive(Debug, Clone, PartialEq)]
pub enum ValidOp {
    Rename { channel_ref: String, name: String },
    Favourite { channel_ref: String, on: bool },
    Hide { channel_ref: String, on: bool },
    Lock { channel_ref: String, on: bool },
    Move { channel_ref: String, to: String },
    FavouriteOrder { refs: Vec<String> },
    Groups { source: String, shown: Vec<(Option<String>, String)> },
    NameCleanup { country_prefixes: bool, prefixes: Vec<String> },
    AddM3uSource { name: String, url: String },
    AddXtreamSource { name: String, server: String, username: String, password: String },
    SourceOn { key: String, on: bool },
    RemoveSource { key: String },
    GuideAddress { key: String, url: String },
    GuideTime { key: String, minutes: i32 },
    Headers { key: String, user_agent: String, referrer: Option<String> },
}

impl ValidOp {
    /// Operations that change protected state need the PIN when one is set.
    pub fn needs_pin(&self) -> bool {
        matches!(
            self,
            ValidOp::Lock { .. }
                | ValidOp::AddM3uSource { .. }
                | ValidOp::AddXtreamSource { .. }
                | ValidOp::SourceOn { .. }
                | ValidOp::RemoveSource { .. }
                | ValidOp::GuideAddress { .. }
                | ValidOp::GuideTime { .. }
                | ValidOp::Headers { .. }
        )
    }
}

fn req_str<'a>(op: &'a Value, field: &str) -> Option<&'a str> {
    op.get(field).and_then(|v| v.as_str())
}

fn req_nonempty(op: &Value, field: &str) -> Result<String, &'static str> {
    match req_str(op, field) {
        Some(s) if !s.is_empty() => Ok(s.to_string()),
        _ => Err("missing or empty text field"),
    }
}

fn req_bool(op: &Value, field: &str) -> Result<bool, &'static str> {
    op.get(field).and_then(|v| v.as_bool()).ok_or("missing or non-boolean field")
}

/// Parses one operation. The error names what was wrong, never the payload.
pub fn parse_op(op: &Value) -> Result<ValidOp, &'static str> {
    let kind = req_str(op, "op").ok_or("missing op")?;
    Ok(match kind {
        "rename" => ValidOp::Rename {
            channel_ref: req_nonempty(op, "ref")?,
            name: req_str(op, "name").ok_or("missing name")?.to_string(),
        },
        "favourite" => ValidOp::Favourite { channel_ref: req_nonempty(op, "ref")?, on: req_bool(op, "on")? },
        "hide" => ValidOp::Hide { channel_ref: req_nonempty(op, "ref")?, on: req_bool(op, "on")? },
        "lock" => ValidOp::Lock { channel_ref: req_nonempty(op, "ref")?, on: req_bool(op, "on")? },
        "move" => {
            let to = req_str(op, "to").unwrap_or("");
            if !matches!(to, "up" | "down" | "top") {
                return Err("move target must be up, down or top");
            }
            ValidOp::Move { channel_ref: req_nonempty(op, "ref")?, to: to.to_string() }
        }
        "favouriteOrder" => {
            let refs = op.get("refs").and_then(|v| v.as_array()).ok_or("missing refs")?;
            let refs: Option<Vec<String>> = refs.iter().map(|r| r.as_str().map(String::from)).collect();
            ValidOp::FavouriteOrder { refs: refs.ok_or("non-text ref")? }
        }
        "groups" => {
            let source = req_nonempty(op, "source")?;
            let shown = op.get("shown").and_then(|v| v.as_array()).ok_or("missing shown")?;
            let mut out = Vec::with_capacity(shown.len());
            for item in shown {
                let name = req_str(item, "name").ok_or("group without a name")?.to_string();
                let id = match item.get("id") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(_) => return Err("non-text group id"),
                };
                out.push((id, name));
            }
            ValidOp::Groups { source, shown: out }
        }
        "nameCleanup" => {
            let prefixes = op.get("prefixes").and_then(|v| v.as_array()).ok_or("missing prefixes")?;
            let prefixes: Option<Vec<String>> = prefixes.iter().map(|p| p.as_str().map(String::from)).collect();
            ValidOp::NameCleanup {
                country_prefixes: req_bool(op, "countryPrefixes")?,
                prefixes: prefixes.ok_or("non-text prefix")?,
            }
        }
        "addSource" => {
            let name = match op.get("name") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(_) => return Err("non-text name"),
            };
            match req_str(op, "type") {
                Some("M3U") => {
                    let url = req_str(op, "url").filter(|u| is_valid_http_url(u)).ok_or("invalid playlist URL")?;
                    ValidOp::AddM3uSource { name, url: url.to_string() }
                }
                Some("XTREAM") => {
                    let server = req_str(op, "server").filter(|u| is_valid_http_url(u)).ok_or("invalid server URL")?;
                    ValidOp::AddXtreamSource {
                        name,
                        server: server.to_string(),
                        username: req_nonempty(op, "username")?,
                        password: req_nonempty(op, "password")?,
                    }
                }
                _ => return Err("unknown source type"),
            }
        }
        "sourceOn" => ValidOp::SourceOn { key: req_nonempty(op, "key")?, on: req_bool(op, "on")? },
        "removeSource" => ValidOp::RemoveSource { key: req_nonempty(op, "key")? },
        "guideAddress" => {
            let url = req_str(op, "url").ok_or("missing url")?;
            if !(url.is_empty() || is_valid_http_url(url)) {
                return Err("invalid guide URL");
            }
            ValidOp::GuideAddress { key: req_nonempty(op, "key")?, url: url.to_string() }
        }
        "guideTime" => {
            let minutes = op.get("minutes").and_then(|v| v.as_i64()).ok_or("missing or non-integer minutes")?;
            if !(-1440..=1440).contains(&minutes) {
                return Err("minutes out of range");
            }
            ValidOp::GuideTime { key: req_nonempty(op, "key")?, minutes: minutes as i32 }
        }
        "headers" => {
            let referrer = match op.get("referrer") {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Null) => None,
                _ => return Err("referrer must be text or null"),
            };
            ValidOp::Headers {
                key: req_nonempty(op, "key")?,
                user_agent: req_str(op, "userAgent").ok_or("missing userAgent")?.to_string(),
                referrer,
            }
        }
        _ => return Err("unknown op"),
    })
}

/// Validates and filters change ops per specs/remote_edit_ops.json.
pub fn parse_change_list(n: u32, list: &Value) -> ParsedEditBatch {
    let base = list.get("base").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let mut valid_ops = Vec::new();
    let mut needs_pin = false;

    if let Some(arr) = list.get("ops").and_then(|v| v.as_array()) {
        for op in arr {
            if let Ok(valid) = parse_op(op) {
                needs_pin |= valid.needs_pin();
                valid_ops.push(op.clone());
            }
        }
    }

    let summary = summarize_ops(&valid_ops);
    ParsedEditBatch {
        n,
        base,
        valid_ops,
        summary,
        needs_pin,
    }
}

pub fn summarize_ops(ops: &[Value]) -> String {
    if ops.is_empty() {
        return "No changes".into();
    }
    let mut rename = 0usize;
    let mut fav_add = 0usize;
    let mut fav_rem = 0usize;
    let mut fav_order = false;
    let mut mv = 0usize;
    let mut hide = 0usize;
    let mut show = 0usize;
    let mut lock = 0usize;
    let mut unlock = 0usize;
    let mut groups = false;
    let mut cleanup = false;
    let mut add_src = 0usize;
    let mut src_on = 0usize;
    let mut rem_src = 0usize;
    let mut guide_addr = false;
    let mut guide_time = false;
    let mut headers = false;

    for op in ops {
        match op.get("op").and_then(|v| v.as_str()).unwrap_or("") {
            "rename" => rename += 1,
            "favourite" => {
                if op.get("on").and_then(|v| v.as_bool()) == Some(true) {
                    fav_add += 1;
                } else {
                    fav_rem += 1;
                }
            }
            "favouriteOrder" => fav_order = true,
            "move" => mv += 1,
            "hide" => {
                if op.get("on").and_then(|v| v.as_bool()) == Some(true) {
                    hide += 1;
                } else {
                    show += 1;
                }
            }
            "lock" => {
                if op.get("on").and_then(|v| v.as_bool()) == Some(true) {
                    lock += 1;
                } else {
                    unlock += 1;
                }
            }
            "groups" => groups = true,
            "nameCleanup" => cleanup = true,
            "addSource" => add_src += 1,
            "sourceOn" => src_on += 1,
            "removeSource" => rem_src += 1,
            "guideAddress" => guide_addr = true,
            "guideTime" => guide_time = true,
            "headers" => headers = true,
            _ => {}
        }
    }

    let ch = |n: usize| {
        if n == 1 {
            "1 channel".to_string()
        } else {
            format!("{n} channels")
        }
    };
    let mut parts = Vec::new();
    if rename > 0 {
        parts.push(format!("rename {}", ch(rename)));
    }
    if fav_add > 0 {
        parts.push(format!("add {} to Favourites", ch(fav_add)));
    }
    if fav_rem > 0 {
        parts.push(format!("remove {} from Favourites", ch(fav_rem)));
    }
    if fav_order {
        parts.push("reorder Favourites".into());
    }
    if mv > 0 {
        parts.push(format!("move {}", ch(mv)));
    }
    if hide > 0 {
        parts.push(format!("hide {}", ch(hide)));
    }
    if show > 0 {
        parts.push(format!("show {} again", ch(show)));
    }
    if lock > 0 {
        parts.push(format!("lock {}", ch(lock)));
    }
    if unlock > 0 {
        parts.push(format!("unlock {}", ch(unlock)));
    }
    if groups {
        parts.push("change the groups shown".into());
    }
    if cleanup {
        parts.push("change the name clean-up".into());
    }
    if add_src > 0 {
        parts.push(if add_src == 1 {
            "add a source".into()
        } else {
            format!("add {add_src} sources")
        });
    }
    if src_on > 0 {
        parts.push(if src_on == 1 {
            "switch a source on or off".into()
        } else {
            format!("switch {src_on} sources on or off")
        });
    }
    if rem_src > 0 {
        parts.push(if rem_src == 1 {
            "remove a source".into()
        } else {
            format!("remove {rem_src} sources")
        });
    }
    if guide_addr {
        parts.push("change a guide address".into());
    }
    if guide_time {
        parts.push("change the guide time".into());
    }
    if headers {
        parts.push("change User-Agent / Referrer".into());
    }

    if parts.is_empty() {
        return "No changes".into();
    }
    let mut joined = parts.join(", ");
    if let Some(first) = joined.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_without_a_boolean_is_rejected_never_defaulted() {
        use serde_json::json;
        for bad in [
            json!({"op": "lock", "ref": "x", "on": null}),
            json!({"op": "lock", "ref": "x"}),
            json!({"op": "lock", "ref": "x", "on": "false"}),
            json!({"op": "lock", "ref": "x", "on": 0}),
            json!({"op": "lock", "ref": "", "on": false}),
        ] {
            assert!(parse_op(&bad).is_err(), "{bad}");
        }
        let batch = parse_change_list(1, &json!({"base": 0, "ops": [{"op": "lock", "ref": "x", "on": null}]}));
        assert!(batch.valid_ops.is_empty());

        let unlock = parse_op(&json!({"op": "lock", "ref": "x", "on": false})).unwrap();
        assert_eq!(unlock, ValidOp::Lock { channel_ref: "x".into(), on: false });
        assert!(unlock.needs_pin());
        let batch = parse_change_list(1, &json!({"base": 0, "ops": [{"op": "lock", "ref": "x", "on": false}]}));
        assert!(batch.needs_pin);
    }

    #[test]
    fn protected_ops_reject_wrong_types() {
        use serde_json::json;
        for bad in [
            json!({"op": "sourceOn", "key": "k", "on": null}),
            json!({"op": "sourceOn", "key": "k", "on": "true"}),
            json!({"op": "guideTime", "key": "k", "minutes": "60"}),
            json!({"op": "guideTime", "key": "k", "minutes": 5000}),
            json!({"op": "guideTime", "key": "k"}),
            json!({"op": "headers", "key": "k", "userAgent": "UA", "referrer": 5}),
            json!({"op": "headers", "key": "k", "userAgent": null}),
            json!({"op": "addSource", "type": "XTREAM", "server": "http://h", "username": "u", "password": null}),
            json!({"op": "addSource", "type": "M3U", "url": "ftp://h/list.m3u"}),
            json!({"op": "addSource", "type": "M3U", "url": "http://h/list.m3u", "name": 7}),
            json!({"op": "removeSource"}),
            json!({"op": "groups", "source": "s", "shown": [{"name": "News", "id": 3}]}),
        ] {
            assert!(parse_op(&bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse_op(&json!({"op": "headers", "key": "k", "userAgent": "UA", "referrer": null})).unwrap(),
            ValidOp::Headers { key: "k".into(), user_agent: "UA".into(), referrer: None }
        );
        assert_eq!(
            parse_op(&json!({"op": "guideTime", "key": "k", "minutes": -60})).unwrap(),
            ValidOp::GuideTime { key: "k".into(), minutes: -60 }
        );
        assert!(!parse_op(&json!({"op": "rename", "ref": "x", "name": "N"})).unwrap().needs_pin());
    }
    use crate::db::sqlite::{ChannelInsert, GroupInsert};
    use crate::models::SourceSummary;
    use crate::relay::crypto::normalize_edit_code;

    fn specs_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("EchoStreamTV")
            .join("specs")
    }

    #[test]
    fn remote_edit_ops_spec_cases() {
        let spec_path = specs_dir().join("remote_edit_ops.json");
        let spec_raw = std::fs::read_to_string(&spec_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", spec_path.display()));
        let spec: Value = serde_json::from_str(&spec_raw).expect("parse remote_edit_ops.json");

        let summary_cases = spec["summaryCases"].as_array().expect("summaryCases");
        assert!(!summary_cases.is_empty());
        for (idx, case) in summary_cases.iter().enumerate() {
            let ops = case["ops"].as_array().expect("ops array");
            let expected = case["expected"].as_str().expect("expected string");
            assert_eq!(summarize_ops(ops), expected, "summaryCase #{idx}");
        }

        let parse_cases = spec["parseCases"].as_array().expect("parseCases");
        assert!(!parse_cases.is_empty());
        for (idx, case) in parse_cases.iter().enumerate() {
            let parsed = parse_change_list((idx + 1) as u32, &case["list"]);
            let expected_base = case["base"].as_u64().expect("base") as u32;
            let expected_valid = case["valid"].as_u64().expect("valid") as usize;
            let expected_pin = case["needsPin"].as_bool().expect("needsPin");
            assert_eq!(parsed.base, expected_base, "parseCase #{idx} base");
            assert_eq!(parsed.valid_ops.len(), expected_valid, "parseCase #{idx} valid");
            assert_eq!(parsed.needs_pin, expected_pin, "parseCase #{idx} needsPin");
        }
    }

    #[test]
    fn remote_edit_edge_validation_cases() {
        let batch = parse_change_list(
            1,
            &serde_json::json!({
                "base": 1,
                "ops": [
                    { "op": "move", "ref": "x:h|s:1", "to": "bottom" },
                    { "op": "favouriteOrder", "refs": [123] },
                    { "op": "groups", "source": "x:h", "shown": [{ "id": "1" }] },
                    { "op": "nameCleanup", "countryPrefixes": true, "prefixes": [42] },
                    { "op": "addSource", "type": "M3U", "name": "NoHost", "url": "http:///a.m3u" },
                    { "op": "addSource", "type": "M3U", "name": "Upper", "url": "HTTPS://lists.example/a.m3u" },
                    { "op": "guideTime", "key": "x:h", "minutes": -1440 },
                    { "op": "guideTime", "key": "x:h", "minutes": 1440 },
                    { "op": "headers", "key": "x:h", "userAgent": "VLC", "referrer": null }
                ]
            }),
        );
        assert_eq!(batch.valid_ops.len(), 4);
        assert!(batch.needs_pin);
    }

    #[test]
    fn edit_session_spec_vectors() {
        let spec_path = specs_dir().join("edit_session.json");
        let spec_raw = std::fs::read_to_string(&spec_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", spec_path.display()));
        let spec: Value = serde_json::from_str(&spec_raw).expect("parse edit_session.json");

        for case in spec["deriveCases"].as_array().expect("deriveCases") {
            let code = case["code"].as_str().unwrap();
            let (sid, key) = derive_edit_session(code);
            assert_eq!(sid, case["sessionId"].as_str().unwrap());
            assert_eq!(key, case["key"].as_str().unwrap());
        }

        for case in spec["typedCases"].as_array().expect("typedCases") {
            let typed = case["typed"].as_str().unwrap();
            let expected = case["code"].as_str().unwrap();
            assert_eq!(normalize_edit_code(typed), expected);
        }

        for case in spec["sealedCases"].as_array().expect("sealedCases") {
            let code = case["code"].as_str().unwrap();
            let (sid, key) = derive_edit_session(code);
            let blob = SealedBlob {
                iv: case["blob"]["iv"].as_str().unwrap().to_string(),
                ciphertext: case["blob"]["ciphertext"].as_str().unwrap().to_string(),
            };
            let env: Value = decrypt_v1(&key, &sid, &blob).expect("decrypt sealedCase");
            assert_eq!(env["kind"], case["kind"]);
            assert_eq!(env["data"], case["data"]);
        }
    }

    #[test]
    fn split_snapshot_pieces_chunks_and_preserves_iv() {
        let iv = "AbCdEfGhIjKlMnOp".to_string();
        let blob = SealedBlob {
            iv: iv.clone(),
            ciphertext: "A".repeat(125_000),
        };
        let pieces = split_snapshot_pieces(&blob).expect("split 125k");
        assert_eq!(pieces.len(), 3);
        assert_eq!(pieces[0].0, 0);
        assert_eq!(pieces[0].1, 3);
        assert_eq!(pieces[0].2, iv);
        assert_eq!(pieces[0].3.len(), 60_000);
        assert_eq!(pieces[1].0, 1);
        assert_eq!(pieces[1].1, 3);
        assert_eq!(pieces[1].2, iv);
        assert_eq!(pieces[1].3.len(), 60_000);
        assert_eq!(pieces[2].0, 2);
        assert_eq!(pieces[2].1, 3);
        assert_eq!(pieces[2].2, iv);
        assert_eq!(pieces[2].3.len(), 5_000);

        let too_big = SealedBlob {
            iv,
            ciphertext: "A".repeat(EDIT_PIECE_CHARS * EDIT_MAX_PIECES + 1),
        };
        assert!(split_snapshot_pieces(&too_big).is_err());
    }

    #[test]
    fn build_edit_snapshot_schema_and_zero_credentials() {
        let db = Database::open_in_memory().expect("in-memory db");
        let xtream_src = SourceSummary {
            id: "x:xtream.example.com:8080".into(),
            name: "Main Xtream".into(),
            source_type: SourceType::Xtream,
            display_host: "xtream.example.com:8080".into(),
            slot: 0,
            is_active: true,
            is_primary: true,
            epg_offset_minutes: -60,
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
        };
        let m3u_src = SourceSummary {
            id: "m:m3u.example.com".into(),
            name: "Backup M3U".into(),
            source_type: SourceType::M3u,
            display_host: "m3u.example.com".into(),
            slot: 1,
            is_active: false,
            is_primary: false,
            epg_offset_minutes: 0,
            user_agent: String::new(),
            referrer: String::new(),
            last_sync_ms: 0,
            expiry_epoch: None,
            max_connections: None,
            server_offset_sec: 0,
            has_epg_url: true,
            channel_count: 0,
            vod_count: 0,
            allow_insecure_tls: false,
        };
        db.upsert_source(&xtream_src).unwrap();
        db.upsert_source(&m3u_src).unwrap();

        db.replace_catalog(
            &xtream_src.id,
            &[
                GroupInsert {
                    id: "g1".into(),
                    source_id: xtream_src.id.clone(),
                    raw_id: "10".into(),
                    name: "News".into(),
                    order_index: 0,
                },
                GroupInsert {
                    id: "g2".into(),
                    source_id: xtream_src.id.clone(),
                    raw_id: "20".into(),
                    name: "Hidden Group".into(),
                    order_index: 1,
                },
            ],
            &[
                ChannelInsert {
                    id: "c1".into(),
                    source_id: xtream_src.id.clone(),
                    group_id: "g1".into(),
                    group_title: "News".into(),
                    provider_name: "CNN".into(),
                    stream_id: "101".into(),
                    raw_m3u_url: Some("http://secret-user:secret-pass@xtream.example.com:8080/live/101.ts".into()),
                    logo_url: String::new(),
                    tvg_id: "cnn".into(),
                    tvg_name: "CNN".into(),
                    channel_number: 1,
                    user_agent: String::new(),
                    http_referrer: String::new(),
                    catchup_type: String::new(),
                    catchup_days: 0,
                    catchup_source: String::new(),
                    tvg_shift_minutes: 0,
                },
                ChannelInsert {
                    id: "c2".into(),
                    source_id: xtream_src.id.clone(),
                    group_id: "g2".into(),
                    group_title: "Hidden Group".into(),
                    provider_name: "Fav In Hidden".into(),
                    stream_id: "102".into(),
                    raw_m3u_url: None,
                    logo_url: String::new(),
                    tvg_id: String::new(),
                    tvg_name: String::new(),
                    channel_number: 2,
                    user_agent: String::new(),
                    http_referrer: String::new(),
                    catchup_type: String::new(),
                    catchup_days: 0,
                    catchup_source: String::new(),
                    tvg_shift_minutes: 0,
                },
                ChannelInsert {
                    id: "c3".into(),
                    source_id: xtream_src.id.clone(),
                    group_id: "g2".into(),
                    group_title: "Hidden Group".into(),
                    provider_name: "Unfav In Hidden".into(),
                    stream_id: "103".into(),
                    raw_m3u_url: None,
                    logo_url: String::new(),
                    tvg_id: String::new(),
                    tvg_name: String::new(),
                    channel_number: 3,
                    user_agent: String::new(),
                    http_referrer: String::new(),
                    catchup_type: String::new(),
                    catchup_days: 0,
                    catchup_source: String::new(),
                    tvg_shift_minutes: 0,
                },
            ],
            0,
        )
        .unwrap();

        db.set_group_hidden("g2", true).unwrap();
        db.upsert_channel_edit(&crate::models::ChannelEditInput {
            channel_ref: "x:xtream.example.com:8080|s:102".into(),
            is_favorite: Some(true),
            favorite_order: None,
            is_hidden: None,
            custom_name: None,
            group_order: None,
            is_locked: None,
        })
        .unwrap();

        let mut custom_epg = HashSet::new();
        custom_epg.insert(xtream_src.id.clone());

        let snap = build_edit_snapshot(&db, &custom_epg).expect("build snapshot");
        assert_eq!(snap["from"], "windows");
        assert_eq!(snap["can"].as_array().unwrap().len(), 12);
        assert_eq!(snap["sources"].as_array().unwrap().len(), 2);
        assert_eq!(snap["sources"][0]["main"], false);
        assert_eq!(snap["sources"][0]["hasGuideAddress"], true);
        assert_eq!(snap["sources"][1]["type"], "M3U");
        assert_eq!(snap["sources"][1]["on"], false);
        assert_eq!(snap["sources"][1]["hasGuideAddress"], true);

        let groups = snap["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["shown"], true);
        assert_eq!(groups[0]["id"], "10");
        assert_eq!(groups[0]["channels"].as_array().unwrap().len(), 1);
        assert_eq!(groups[1]["shown"], false);
        // Hidden group includes ONLY favourited channels
        let hidden_chs = groups[1]["channels"].as_array().unwrap();
        assert_eq!(hidden_chs.len(), 1);
        assert_eq!(hidden_chs[0]["provider"], "Fav In Hidden");

        let favs = snap["favourites"].as_array().unwrap();
        assert_eq!(favs.len(), 1);
        assert_eq!(favs[0], "x:xtream.example.com:8080|s:102");

        let serialized = serde_json::to_string(&snap).unwrap();
        assert!(!serialized.contains("secret-user"));
        assert!(!serialized.contains("secret-pass"));
        assert!(!serialized.contains("/live/101.ts"));
    }
}
