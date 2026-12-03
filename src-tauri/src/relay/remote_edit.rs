use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::relay::crypto::{
    decrypt_v1, derive_edit_session, encrypt_v1, format_edit_code, new_edit_code, SealedBlob,
};
use crate::relay::pairing::render_qr_svg;
use crate::relay::RELAY_BASE_URLS;

const EDIT_PIECE_CHARS: usize = 32_768;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditSessionInfo {
    pub formatted_code: String,
    pub session_id: String,
    pub key: String,
    pub tv_token: String,
    pub base_url: String,
    pub edit_url: String,
    pub qr_svg: String,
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
) -> AppResult<EditSessionInfo> {
    let code = new_edit_code();
    let (session_id, key) = derive_edit_session(&code);
    let mut last_err = String::from("Could not reach relay");

    for base in RELAY_BASE_URLS {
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

                return Ok(EditSessionInfo {
                    formatted_code,
                    session_id,
                    key,
                    tv_token,
                    base_url: base.to_string(),
                    edit_url,
                    qr_svg,
                });
            }
            Ok(r) => last_err = format!("Relay {base} HTTP {}", r.status()),
            Err(e) => last_err = format!("Relay {base} error: {e}"),
        }
    }

    Err(AppError::Relay(last_err))
}

async fn upload_snapshot(
    client: &Client,
    base: &str,
    session_id: &str,
    key: &str,
    tv_token: &str,
    rev: u32,
    snapshot_json: &Value,
) -> AppResult<()> {
    let envelope = serde_json::json!({
        "v": 1,
        "kind": "snapshot",
        "data": snapshot_json
    });
    let sealed = encrypt_v1(key, session_id, &envelope)?;
    // Piece splitting if ciphertext exceeds EDIT_PIECE_CHARS
    let ct_bytes = sealed.ciphertext.as_bytes();
    let total = ((ct_bytes.len().max(1) + EDIT_PIECE_CHARS - 1) / EDIT_PIECE_CHARS).max(1);
    for (idx, chunk) in ct_bytes.chunks(EDIT_PIECE_CHARS).enumerate() {
        let data_part = std::str::from_utf8(chunk).unwrap_or("");
        let iv = if idx == 0 {
            sealed.iv.clone()
        } else {
            URL_SAFE_NO_PAD.encode([0u8; 12])
        };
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

pub async fn poll_edit_changes(
    client: &Client,
    base: &str,
    session_id: &str,
    key: &str,
    tv_token: &str,
    after: u32,
) -> AppResult<Vec<ParsedEditBatch>> {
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
    let url = format!("{base}/api/e/{session_id}");
    let _ = client.delete(&url).bearer_auth(tv_token).send().await?;
    Ok(())
}

/// Validates and filters change ops per specs/remote_edit_ops.json.
pub fn parse_change_list(n: u32, list: &Value) -> ParsedEditBatch {
    let base = list.get("base").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let mut valid_ops = Vec::new();
    let mut needs_pin = false;

    if let Some(arr) = list.get("ops").and_then(|v| v.as_array()) {
        for op in arr {
            let Some(kind) = op.get("op").and_then(|v| v.as_str()) else {
                continue;
            };
            let ok = match kind {
                "rename" => {
                    op.get("ref").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty())
                        && op.get("name").and_then(|v| v.as_str()).is_some()
                }
                "favourite" | "hide" => {
                    op.get("ref").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty())
                        && op.get("on").and_then(|v| v.as_bool()).is_some()
                }
                "lock" => {
                    let valid = op.get("ref").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty())
                        && op.get("on").and_then(|v| v.as_bool()).is_some();
                    if valid {
                        needs_pin = true;
                    }
                    valid
                }
                "move" => {
                    let to = op.get("to").and_then(|v| v.as_str()).unwrap_or("");
                    op.get("ref").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty())
                        && matches!(to, "up" | "down" | "top" | "bottom")
                }
                "favouriteOrder" => op.get("refs").and_then(|v| v.as_array()).is_some(),
                "groups" => {
                    op.get("source").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty())
                        && op.get("shown").and_then(|v| v.as_array()).is_some()
                }
                "nameCleanup" => {
                    op.get("countryPrefixes").and_then(|v| v.as_bool()).is_some()
                        && op.get("prefixes").and_then(|v| v.as_array()).is_some()
                }
                "addSource" => {
                    let st = op.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let valid = if st == "M3U" {
                        let u = op.get("url").and_then(|v| v.as_str()).unwrap_or("");
                        u.starts_with("http://") || u.starts_with("https://")
                    } else if st == "XTREAM" {
                        let srv = op.get("server").and_then(|v| v.as_str()).unwrap_or("");
                        let usr = op.get("username").and_then(|v| v.as_str()).unwrap_or("");
                        let pwd = op.get("password").and_then(|v| v.as_str()).unwrap_or("");
                        (srv.starts_with("http://") || srv.starts_with("https://"))
                            && !usr.is_empty()
                            && !pwd.is_empty()
                    } else {
                        false
                    };
                    if valid {
                        needs_pin = true;
                    }
                    valid
                }
                "sourceOn" => {
                    let valid = op.get("key").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty())
                        && op.get("on").and_then(|v| v.as_bool()).is_some();
                    if valid {
                        needs_pin = true;
                    }
                    valid
                }
                "removeSource" => {
                    let valid = op.get("key").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty());
                    if valid {
                        needs_pin = true;
                    }
                    valid
                }
                "guideAddress" => {
                    let u = op.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    let valid = op.get("key").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty())
                        && (u.is_empty() || u.starts_with("http://") || u.starts_with("https://"));
                    if valid {
                        needs_pin = true;
                    }
                    valid
                }
                "guideTime" => {
                    let mins = op.get("minutes").and_then(|v| v.as_i64()).unwrap_or(9999);
                    let valid = op.get("key").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty())
                        && (-720..=720).contains(&mins);
                    if valid {
                        needs_pin = true;
                    }
                    valid
                }
                "headers" => {
                    let valid = op.get("key").and_then(|v| v.as_str()).map_or(false, |s| !s.is_empty())
                        && op.get("userAgent").and_then(|v| v.as_str()).is_some()
                        && op.get("referrer").and_then(|v| v.as_str()).is_some();
                    if valid {
                        needs_pin = true;
                    }
                    valid
                }
                _ => false,
            };
            if ok {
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
    let mut fav_add = 0usize;
    let mut fav_rem = 0usize;
    let mut hide = 0usize;
    let mut show = 0usize;
    let mut lock = 0usize;
    let mut unlock = 0usize;
    let mut rename = 0usize;
    let mut mv = 0usize;
    let mut fav_order = false;
    let mut groups = false;
    let mut cleanup = false;
    let mut add_src = 0usize;
    let mut rem_src = 0usize;
    let mut src_on = false;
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
            "move" => mv += 1,
            "favouriteOrder" => fav_order = true,
            "groups" => groups = true,
            "nameCleanup" => cleanup = true,
            "addSource" => add_src += 1,
            "removeSource" => rem_src += 1,
            "sourceOn" => src_on = true,
            "guideAddress" => guide_addr = true,
            "guideTime" => guide_time = true,
            "headers" => headers = true,
            _ => {}
        }
    }

    let ch = |n: usize| if n == 1 { "1 channel".into() } else { format!("{n} channels") };
    let mut parts = Vec::new();
    if fav_order { parts.push("reorder Favourites".into()); }
    if mv > 0 { parts.push(format!("move {}", ch(mv))); }
    if rename > 0 { parts.push(format!("rename {}", ch(rename))); }
    if fav_add > 0 { parts.push(format!("add {} to Favourites", ch(fav_add))); }
    if fav_rem > 0 { parts.push(format!("remove {} from Favourites", ch(fav_rem))); }
    if hide > 0 { parts.push(format!("hide {}", ch(hide))); }
    if show > 0 { parts.push(format!("show {} again", ch(show))); }
    if lock > 0 { parts.push(format!("lock {}", ch(lock))); }
    if unlock > 0 { parts.push(format!("unlock {}", ch(unlock))); }
    if groups { parts.push("change the groups shown".into()); }
    if cleanup { parts.push("change the name clean-up".into()); }
    if src_on { parts.push("switch a source on or off".into()); }
    if add_src > 0 {
        parts.push(if add_src == 1 { "add a source".into() } else { format!("add {add_src} sources") });
    }
    if rem_src > 0 {
        parts.push(if rem_src == 1 { "remove 1 source".into() } else { format!("remove {rem_src} sources") });
    }
    if guide_addr { parts.push("change a guide address".into()); }
    if guide_time { parts.push("change the guide time".into()); }
    if headers { parts.push("change User-Agent / Referrer".into()); }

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
    fn remote_edit_ops_spec_cases() {
        let p1 = parse_change_list(
            1,
            &serde_json::json!({
                "base": 1,
                "ops": [
                    { "op": "teleport", "ref": "x:h|s:1" },
                    { "op": "rename", "name": "no ref" },
                    { "op": "hide", "ref": "x:h|s:1" }
                ]
            }),
        );
        assert_eq!(p1.valid_ops.len(), 0);
        assert!(!p1.needs_pin);

        let p2 = parse_change_list(
            2,
            &serde_json::json!({
                "base": 2,
                "ops": [{ "op": "lock", "ref": "x:h|s:1", "on": true }]
            }),
        );
        assert_eq!(p2.valid_ops.len(), 1);
        assert!(p2.needs_pin);

        let p3 = parse_change_list(
            3,
            &serde_json::json!({
                "base": 5,
                "ops": [
                    { "op": "addSource", "type": "M3U", "name": "Bad", "url": "ftp://lists.example/a.m3u" },
                    { "op": "guideTime", "key": "x:h", "minutes": 2000 }
                ]
            }),
        );
        assert_eq!(p3.valid_ops.len(), 0);
    }
}
