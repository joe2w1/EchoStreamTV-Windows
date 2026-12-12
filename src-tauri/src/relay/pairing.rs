use qrcode::render::svg;
use qrcode::QrCode;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::relay::crypto::{decrypt_v1, new_pairing, SealedBlob};
use crate::relay::{ensure_allowed_base, relay_base_urls, RelaySession};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingSessionInfo {
    /// Opaque id for the session kept in Rust; the key and relay address never reach the UI.
    pub handle: String,
    pub link_url: String,
    pub qr_svg: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncomingPairingAccount {
    pub kind: String,
    pub server: String,
    pub username: String,
    pub password: String,
    pub playlist_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingPollResponse {
    pub status: String,
    pub account: Option<IncomingPairingAccount>,
}

pub fn render_qr_svg(url: &str) -> AppResult<String> {
    let code = QrCode::new(url.as_bytes())
        .map_err(|e| AppError::Relay(format!("QR encode failed: {e}")))?;
    let svg_str = code
        .render::<svg::Color>()
        .min_dimensions(200, 200)
        .dark_color(svg::Color("#04070d"))
        .light_color(svg::Color("#f8fafc"))
        .build();
    Ok(svg_str)
}

pub async fn start_pairing(client: &Client) -> AppResult<(PairingSessionInfo, RelaySession)> {
    let keys = new_pairing();
    let mut last_err = String::from("Could not reach Cloudflare relay");

    for base in relay_base_urls() {
        let url = format!("{base}/api/p");
        let resp = client
            .post(&url)
            .json(&serde_json::json!({ "pairingId": keys.pairing_id }))
            .send()
            .await;

        match resp {
            Ok(r) if r.status().as_u16() == 201 => {
                let link_url = format!("{base}/p/{}#k={}", keys.pairing_id, keys.key_b64u);
                let qr_svg = render_qr_svg(&link_url)?;
                return Ok((
                    PairingSessionInfo { handle: String::new(), link_url, qr_svg },
                    RelaySession::Pairing {
                        base_url: base.to_string(),
                        pairing_id: keys.pairing_id,
                        key: keys.key_b64u,
                    },
                ));
            }
            Ok(r) => {
                last_err = format!("Relay {base} returned HTTP {}", r.status());
            }
            Err(e) => {
                last_err = format!("Relay {base} error: {e}");
            }
        }
    }

    Err(AppError::Relay(last_err))
}

pub(crate) fn parse_pairing_payload(payload: &Value) -> AppResult<IncomingPairingAccount> {
    let v = payload.get("v").and_then(|x| x.as_u64()).unwrap_or(0);
    if v != 1 {
        return Err(AppError::Relay("Unsupported pairing payload version".into()));
    }
    let playlist_url = payload
        .get("playlistUrl")
        .or_else(|| payload.get("playlist_url"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let server = payload
        .get("server")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let username = payload
        .get("username")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let password = payload
        .get("password")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();

    if !playlist_url.is_empty() {
        if let Some(xc) = crate::parsers::xtream::parse_xtream_from_url(&playlist_url) {
            Ok(IncomingPairingAccount {
                kind: "xtream".into(),
                server: xc.server,
                username: xc.username,
                password: xc.password,
                playlist_url,
            })
        } else {
            Ok(IncomingPairingAccount {
                kind: "m3u".into(),
                server: String::new(),
                username: String::new(),
                password: String::new(),
                playlist_url,
            })
        }
    } else if !server.is_empty() {
        Ok(IncomingPairingAccount {
            kind: "xtream".into(),
            server,
            username,
            password,
            playlist_url: String::new(),
        })
    } else {
        Err(AppError::Relay(
            "Pairing payload missing server or playlistUrl".into(),
        ))
    }
}

pub async fn poll_pairing(
    client: &Client,
    base_url: &str,
    pairing_id: &str,
    key_b64u: &str,
) -> AppResult<PairingPollResponse> {
    ensure_allowed_base(base_url)?;
    let url = format!("{base_url}/api/p/{pairing_id}");
    let resp = client.get(&url).send().await?;
    let code = resp.status().as_u16();
    match code {
        204 => Ok(PairingPollResponse {
            status: "waiting".into(),
            account: None,
        }),
        404 | 410 => Ok(PairingPollResponse {
            status: "expired".into(),
            account: None,
        }),
        200 => {
            let blob: SealedBlob = resp.json().await?;
            let payload: Value = decrypt_v1(key_b64u, pairing_id, &blob)?;
            let account = parse_pairing_payload(&payload)?;
            Ok(PairingPollResponse {
                status: "received".into(),
                account: Some(account),
            })
        }
        _ => Err(AppError::Relay(format!("Unexpected HTTP {code}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_qr_svg_produces_valid_svg() {
        let svg = render_qr_svg("https://echostream-relay.example/p/abc#k=xyz")
            .expect("render QR SVG");
        assert!(svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
    }

    #[test]
    fn parse_pairing_payload_handles_m3u_xtream_and_errors() {
        let m3u = parse_pairing_payload(&serde_json::json!({
            "v": 1,
            "playlistUrl": "https://lists.example.com/tv.m3u"
        }))
        .expect("m3u payload");
        assert_eq!(m3u.kind, "m3u");
        assert_eq!(m3u.playlist_url, "https://lists.example.com/tv.m3u");

        let xc_url = parse_pairing_payload(&serde_json::json!({
            "v": 1,
            "playlist_url": "http://line.example.com:8080/get.php?username=alice&password=secret&type=m3u_plus"
        }))
        .expect("xtream url payload");
        assert_eq!(xc_url.kind, "xtream");
        assert_eq!(xc_url.username, "alice");
        assert_eq!(xc_url.password, "secret");

        let xc_fields = parse_pairing_payload(&serde_json::json!({
            "v": 1,
            "server": "http://line.example.com:8080",
            "username": "bob",
            "password": "pw"
        }))
        .expect("xtream fields payload");
        assert_eq!(xc_fields.kind, "xtream");
        assert_eq!(xc_fields.server, "http://line.example.com:8080");
        assert_eq!(xc_fields.username, "bob");
        assert_eq!(xc_fields.password, "pw");

        assert!(parse_pairing_payload(&serde_json::json!({ "v": 2, "server": "http://h" })).is_err());
        assert!(parse_pairing_payload(&serde_json::json!({ "v": 1 })).is_err());
    }
}
