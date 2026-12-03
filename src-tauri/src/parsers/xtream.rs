use reqwest::Client;
use serde_json::Value;
use url::Url;

use crate::db::sqlite::{ChannelInsert, GroupInsert};
use crate::error::{AppError, AppResult};
use crate::models::{
    ConnectionTestResult, VodCategory, VodEpisode, VodMovieDetail, VodSeason, VodSeriesDetail,
    VodTitle, XtreamCredentials,
};
use crate::parsers::catchup::{
    archive_days, compute_server_offset_sec, urlencoding_component,
};

pub fn parse_xtream_from_url(input: &str) -> Option<XtreamCredentials> {
    let url = Url::parse(input.trim()).ok()?;
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = url.host_str()?;
    let mut server = format!("{scheme}://{host}");
    if let Some(port) = url.port() {
        server.push(':');
        server.push_str(&port.to_string());
    }
    let mut username = String::new();
    let mut password = String::new();
    for (k, v) in url.query_pairs() {
        if k.eq_ignore_ascii_case("username") {
            username = v.into_owned();
        } else if k.eq_ignore_ascii_case("password") {
            password = v.into_owned();
        }
    }
    if username.is_empty() || password.is_empty() {
        return None;
    }
    Some(XtreamCredentials {
        server,
        username,
        password,
    })
}

pub fn build_live_stream_url(
    creds: &XtreamCredentials,
    stream_id: &str,
    format: &str,
) -> String {
    let base = creds.server.trim_end_matches('/');
    let u = urlencoding_component(&creds.username);
    let p = urlencoding_component(&creds.password);
    let sid = urlencoding_component(stream_id);
    let ext = if format.eq_ignore_ascii_case("m3u8") {
        "m3u8"
    } else {
        "ts"
    };
    format!("{base}/live/{u}/{p}/{sid}.{ext}")
}

pub fn build_movie_url(creds: &XtreamCredentials, stream_id: &str, ext: &str) -> String {
    let base = creds.server.trim_end_matches('/');
    let u = urlencoding_component(&creds.username);
    let p = urlencoding_component(&creds.password);
    let sid = urlencoding_component(stream_id);
    let e = if ext.trim().is_empty() { "mp4" } else { ext.trim() };
    format!("{base}/movie/{u}/{p}/{sid}.{e}")
}

pub fn build_episode_url(creds: &XtreamCredentials, episode_id: &str, ext: &str) -> String {
    let base = creds.server.trim_end_matches('/');
    let u = urlencoding_component(&creds.username);
    let p = urlencoding_component(&creds.password);
    let eid = urlencoding_component(episode_id);
    let e = if ext.trim().is_empty() { "mp4" } else { ext.trim() };
    format!("{base}/series/{u}/{p}/{eid}.{e}")
}

pub fn build_xmltv_url(creds: &XtreamCredentials) -> String {
    let base = creds.server.trim_end_matches('/');
    let u = urlencoding_component(&creds.username);
    let p = urlencoding_component(&creds.password);
    format!("{base}/xmltv.php?username={u}&password={p}")
}

/// Evaluates HTTP code + body per specs/provider_status.json.
pub fn summarize_provider_status(http_code: i32, body: &str) -> &'static str {
    if http_code <= 0 {
        return "unreachable";
    }
    if http_code == 401 || http_code == 403 {
        return "loginRejected";
    }
    if http_code != 200 {
        return "";
    }
    let trimmed = body.trim();
    if !trimmed.starts_with('{') {
        return "";
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return "";
    };
    let Some(ui) = val.get("user_info").and_then(|v| v.as_object()) else {
        return "loginRejected";
    };

    if let Some(auth_v) = ui.get("auth") {
        let auth_ok = match auth_v {
            Value::Number(n) => n.as_i64() == Some(1),
            Value::String(s) => s.trim() == "1",
            _ => false,
        };
        if !auth_ok {
            return "loginRejected";
        }
    }

    let status_str = ui
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if status_str.is_empty() || !status_str.eq_ignore_ascii_case("Active") {
        if ui.contains_key("auth") {
            return "inactive";
        }
    }

    let active_cons = value_as_i64(ui.get("active_cons")).unwrap_or(0);
    let max_cons = value_as_i64(ui.get("max_connections")).unwrap_or(0);
    if max_cons > 0 && active_cons >= max_cons {
        return "connectionLimit";
    }
    ""
}

fn value_as_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_as_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub async fn test_xtream_connection(
    client: &Client,
    creds: &XtreamCredentials,
) -> ConnectionTestResult {
    let base = creds.server.trim().trim_end_matches('/').to_string();
    if base.is_empty() || creds.username.trim().is_empty() || creds.password.is_empty() {
        return ConnectionTestResult {
            status: "incomplete".into(),
            summary: "Enter a server URL, username, and password.".into(),
            resolved_server: None,
            expiry_epoch: None,
            max_connections: None,
            active_connections: None,
            server_offset_sec: 0,
        };
    }

    let mut candidates = vec![base.clone()];
    if let Some(rest) = base.strip_prefix("https://") {
        candidates.push(format!("http://{rest}"));
    }

    let mut rejected: Option<ConnectionTestResult> = None;

    for cand in candidates {
        let url = format!(
            "{cand}/player_api.php?username={}&password={}",
            urlencoding_component(&creds.username),
            urlencoding_component(&creds.password)
        );
        match client.get(&url).send().await {
            Ok(resp) => {
                let code = resp.status().as_u16() as i32;
                let body = resp.text().await.unwrap_or_default();
                let st = summarize_provider_status(code, &body);
                if st == "loginRejected" {
                    rejected = Some(ConnectionTestResult {
                        status: "loginRejected".into(),
                        summary: "Server rejected the username or password.".into(),
                        resolved_server: Some(cand),
                        expiry_epoch: None,
                        max_connections: None,
                        active_connections: None,
                        server_offset_sec: 0,
                    });
                    continue;
                }
                if code == 200 {
                    if let Ok(val) = serde_json::from_str::<Value>(&body) {
                        let ui = val.get("user_info");
                        let si = val.get("server_info");
                        let exp = value_as_i64(ui.and_then(|u| u.get("exp_date")));
                        let max_c = value_as_i64(ui.and_then(|u| u.get("max_connections")))
                            .map(|v| v as i32);
                        let act_c = value_as_i64(ui.and_then(|u| u.get("active_cons")))
                            .map(|v| v as i32);
                        let time_now = value_as_str(si.and_then(|s| s.get("time_now")));
                        let ts_now = value_as_i64(si.and_then(|s| s.get("timestamp_now"))).unwrap_or(0);
                        let offset_sec = compute_server_offset_sec(&time_now, ts_now);

                        let summary = if st == "inactive" {
                            "Account is inactive or expired.".into()
                        } else if st == "connectionLimit" {
                            format!(
                                "Connected (all {} stream slots currently in use).",
                                max_c.unwrap_or(1)
                            )
                        } else {
                            let mut s = "Connected and active.".to_string();
                            if let Some(mc) = max_c {
                                s.push_str(&format!(" Max streams: {mc}."));
                            }
                            s
                        };

                        return ConnectionTestResult {
                            status: if st.is_empty() { "ok".into() } else { st.into() },
                            summary,
                            resolved_server: Some(cand),
                            expiry_epoch: exp,
                            max_connections: max_c,
                            active_connections: act_c,
                            server_offset_sec: offset_sec,
                        };
                    }
                }
            }
            Err(_) => continue,
        }
    }

    rejected.unwrap_or(ConnectionTestResult {
        status: "unreachable".into(),
        summary: "Could not reach the server. Check the address and port.".into(),
        resolved_server: None,
        expiry_epoch: None,
        max_connections: None,
        active_connections: None,
        server_offset_sec: 0,
    })
}

pub async fn fetch_live_catalog(
    client: &Client,
    source_id: &str,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
) -> AppResult<(Vec<GroupInsert>, Vec<ChannelInsert>)> {
    let base = creds.server.trim_end_matches('/');
    let u = urlencoding_component(&creds.username);
    let p = urlencoding_component(&creds.password);

    let cats_url = format!("{base}/player_api.php?username={u}&password={p}&action=get_live_categories");
    let streams_url = format!("{base}/player_api.php?username={u}&password={p}&action=get_live_streams");

    let cats_json: Value = get_json_with_headers(client, &cats_url, user_agent, referrer).await?;
    let streams_json: Value = get_json_with_headers(client, &streams_url, user_agent, referrer).await?;

    let mut groups = Vec::new();
    let mut group_names = std::collections::HashMap::new();
    if let Some(arr) = cats_json.as_array() {
        for (idx, item) in arr.iter().enumerate() {
            let cid = value_as_str(item.get("category_id"));
            let cname = value_as_str(item.get("category_name"));
            if cid.is_empty() || cname.is_empty() {
                continue;
            }
            let gid = format!("{source_id}|{cid}");
            group_names.insert(cid.clone(), cname.clone());
            groups.push(GroupInsert {
                id: gid,
                source_id: source_id.to_string(),
                raw_id: cid,
                name: cname,
                order_index: idx as i32,
            });
        }
    }

    let mut channels = Vec::new();
    if let Some(arr) = streams_json.as_array() {
        for item in arr {
            let sid = value_as_str(item.get("stream_id"));
            let name = value_as_str(item.get("name"));
            if sid.is_empty() || name.is_empty() {
                continue;
            }
            let cid = value_as_str(item.get("category_id"));
            let group_id = if cid.is_empty() {
                format!("{source_id}|general")
            } else {
                format!("{source_id}|{cid}")
            };
            let group_title = group_names
                .get(&cid)
                .cloned()
                .unwrap_or_else(|| "General".to_string());
            let tv_archive = value_as_i64(item.get("tv_archive")).unwrap_or(0) as i32;
            let tv_arch_dur = value_as_i64(item.get("tv_archive_duration")).unwrap_or(0) as i32;
            let days = archive_days(tv_archive, tv_arch_dur);

            channels.push(ChannelInsert {
                id: format!("{source_id}:{sid}"),
                source_id: source_id.to_string(),
                group_id,
                group_title,
                provider_name: name.clone(),
                stream_id: sid,
                raw_m3u_url: None,
                logo_url: value_as_str(item.get("stream_icon")),
                tvg_id: value_as_str(item.get("epg_channel_id")),
                tvg_name: name,
                channel_number: value_as_i64(item.get("num")).unwrap_or(0) as i32,
                user_agent: user_agent.to_string(),
                http_referrer: referrer.to_string(),
                catchup_type: if days > 0 { "xc".into() } else { String::new() },
                catchup_days: days,
                catchup_source: String::new(),
                tvg_shift_minutes: 0,
            });
        }
    }

    Ok((groups, channels))
}

async fn get_json_with_headers(
    client: &Client,
    url: &str,
    user_agent: &str,
    referrer: &str,
) -> AppResult<Value> {
    let mut req = client.get(url);
    if !user_agent.trim().is_empty() {
        req = req.header("User-Agent", user_agent.trim());
    }
    if !referrer.trim().is_empty() {
        req = req.header("Referer", referrer.trim());
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(AppError::Invalid(format!("Provider returned HTTP {}", resp.status())));
    }
    Ok(resp.json::<Value>().await?)
}

pub async fn fetch_vod_categories(
    client: &Client,
    creds: &XtreamCredentials,
    is_series: bool,
) -> AppResult<Vec<VodCategory>> {
    let action = if is_series { "get_series_categories" } else { "get_vod_categories" };
    let base = creds.server.trim_end_matches('/');
    let url = format!(
        "{base}/player_api.php?username={}&password={}&action={action}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
    );
    let json = get_json_with_headers(client, &url, "", "").await?;
    let mut out = Vec::new();
    if let Some(arr) = json.as_array() {
        for item in arr {
            let id = value_as_str(item.get("category_id"));
            let name = value_as_str(item.get("category_name"));
            if !id.is_empty() && !name.is_empty() {
                out.push(VodCategory { id, name });
            }
        }
    }
    Ok(out)
}

pub async fn fetch_vod_titles(
    client: &Client,
    creds: &XtreamCredentials,
    category_id: &str,
    is_series: bool,
) -> AppResult<Vec<VodTitle>> {
    let action = if is_series { "get_series" } else { "get_vod_streams" };
    let base = creds.server.trim_end_matches('/');
    let cat_q = if category_id.is_empty() || category_id == "all" {
        String::new()
    } else {
        format!("&category_id={}", urlencoding_component(category_id))
    };
    let url = format!(
        "{base}/player_api.php?username={}&password={}&action={action}{cat_q}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
    );
    let json = get_json_with_headers(client, &url, "", "").await?;
    let mut out = Vec::new();
    if let Some(arr) = json.as_array() {
        for item in arr.iter().take(400) {
            let id = value_as_str(if is_series {
                item.get("series_id")
            } else {
                item.get("stream_id")
            });
            let name = value_as_str(item.get("name"));
            if id.is_empty() || name.is_empty() {
                continue;
            }
            let year = value_as_str(item.get("year"))
                .chars()
                .take(4)
                .collect::<String>();
            let year = if year.is_empty() {
                value_as_str(item.get("releaseDate"))
                    .chars()
                    .take(4)
                    .collect()
            } else {
                year
            };
            out.push(VodTitle {
                id,
                name,
                poster: value_as_str(if is_series {
                    item.get("cover")
                } else {
                    item.get("stream_icon")
                }),
                rating: value_as_str(item.get("rating")),
                year,
                ext: value_as_str(item.get("container_extension")),
                plot: value_as_str(item.get("plot")),
                is_series,
            });
        }
    }
    Ok(out)
}

pub async fn fetch_movie_detail(
    client: &Client,
    creds: &XtreamCredentials,
    vod_id: &str,
) -> AppResult<VodMovieDetail> {
    let base = creds.server.trim_end_matches('/');
    let url = format!(
        "{base}/player_api.php?username={}&password={}&action=get_vod_info&vod_id={}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
        urlencoding_component(vod_id),
    );
    let json = get_json_with_headers(client, &url, "", "").await?;
    let info = json.get("info").unwrap_or(&Value::Null);
    let movie_data = json.get("movie_data").unwrap_or(&Value::Null);
    let video = info.get("video").unwrap_or(&Value::Null);
    let audio = info.get("audio").unwrap_or(&Value::Null);

    let v_codec = value_as_str(video.get("codec_name")).to_uppercase();
    let v_height = value_as_i64(video.get("height")).unwrap_or(0);
    let q = if v_height >= 2000 {
        "4K"
    } else if v_height >= 1000 {
        "1080p HD"
    } else if v_height >= 700 {
        "720p HD"
    } else {
        ""
    };
    let picture = [q, v_codec.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" • ");

    let a_codec = value_as_str(audio.get("codec_name")).to_uppercase();
    let a_ch = value_as_i64(audio.get("channels")).unwrap_or(0);
    let a_lay = match a_ch {
        6 => "5.1",
        8 => "7.1",
        2 => "Stereo",
        _ => "",
    };
    let sound = [a_lay, a_codec.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" • ");

    Ok(VodMovieDetail {
        id: vod_id.to_string(),
        name: value_as_str(movie_data.get("name"))
            .if_empty_then(|| value_as_str(info.get("name"))),
        plot: value_as_str(info.get("plot")).if_empty_then(|| value_as_str(info.get("description"))),
        duration: value_as_str(info.get("duration")),
        genre: value_as_str(info.get("genre")),
        cast: value_as_str(info.get("cast")).if_empty_then(|| value_as_str(info.get("actors"))),
        director: value_as_str(info.get("director")),
        year: value_as_str(info.get("releasedate")).chars().take(4).collect(),
        rating: value_as_str(info.get("rating")),
        poster: value_as_str(info.get("movie_image")),
        ext: value_as_str(movie_data.get("container_extension")).if_empty_then(|| "mp4".into()),
        picture,
        sound,
    })
}

pub async fn fetch_series_detail(
    client: &Client,
    creds: &XtreamCredentials,
    series_id: &str,
) -> AppResult<VodSeriesDetail> {
    let base = creds.server.trim_end_matches('/');
    let url = format!(
        "{base}/player_api.php?username={}&password={}&action=get_series_info&series_id={}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
        urlencoding_component(series_id),
    );
    let json = get_json_with_headers(client, &url, "", "").await?;
    let info = json.get("info").unwrap_or(&Value::Null);

    let mut seasons: Vec<VodSeason> = Vec::new();
    if let Some(obj) = json.get("episodes").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let s_num = k.parse::<i32>().unwrap_or(1);
            let mut eps = Vec::new();
            if let Some(arr) = v.as_array() {
                for ep in arr {
                    let id = value_as_str(ep.get("id"));
                    if id.is_empty() {
                        continue;
                    }
                    let ep_info = ep.get("info").unwrap_or(&Value::Null);
                    let num = value_as_i64(ep.get("episode_num")).unwrap_or(0) as i32;
                    eps.push(VodEpisode {
                        id,
                        title: value_as_str(ep.get("title"))
                            .if_empty_then(|| format!("Episode {num}")),
                        ext: value_as_str(ep.get("container_extension"))
                            .if_empty_then(|| "mp4".into()),
                        plot: value_as_str(ep_info.get("plot")),
                        duration: value_as_str(ep_info.get("duration")),
                        num,
                        image: value_as_str(ep_info.get("movie_image")),
                    });
                }
            }
            eps.sort_by_key(|e| e.num);
            if !eps.is_empty() {
                seasons.push(VodSeason {
                    season: s_num,
                    episodes: eps,
                });
            }
        }
    }
    seasons.sort_by_key(|s| s.season);

    Ok(VodSeriesDetail {
        id: series_id.to_string(),
        name: value_as_str(info.get("name")),
        plot: value_as_str(info.get("plot")),
        genre: value_as_str(info.get("genre")),
        cast: value_as_str(info.get("cast")),
        director: value_as_str(info.get("director")),
        year: value_as_str(info.get("releaseDate")).chars().take(4).collect(),
        rating: value_as_str(info.get("rating")),
        poster: value_as_str(info.get("cover")),
        seasons,
    })
}

trait StrFallback {
    fn if_empty_then<F: FnOnce() -> String>(self, f: F) -> String;
}

impl StrFallback for String {
    fn if_empty_then<F: FnOnce() -> String>(self, f: F) -> String {
        if self.trim().is_empty() {
            f()
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xtream_url_and_filter_spec_cases() {
        let c1 = parse_xtream_from_url(
            "http://example.iptv.local:8080/get.php?username=TEST_USER&password=TEST_PASS&type=m3u_plus&output=mpegts",
        )
        .unwrap();
        assert_eq!(c1.server, "http://example.iptv.local:8080");
        assert_eq!(c1.username, "TEST_USER");
        assert_eq!(c1.password, "TEST_PASS");

        let c2 = parse_xtream_from_url(
            "https://stream.provider.net:8443/get.php?username=user%40mail.com&password=p%26ss%23123&type=m3u_plus",
        )
        .unwrap();
        assert_eq!(c2.server, "https://stream.provider.net:8443");
        assert_eq!(c2.username, "user@mail.com");
        assert_eq!(c2.password, "p&ss#123");

        assert_eq!(
            build_live_stream_url(&c1, "4421", "m3u8"),
            "http://example.iptv.local:8080/live/TEST_USER/TEST_PASS/4421.m3u8"
        );
        assert_eq!(
            build_live_stream_url(&c2, "9901", "ts"),
            "https://stream.provider.net:8443/live/user%40mail.com/p%26ss%23123/9901.ts"
        );
    }

    #[test]
    fn provider_status_spec_cases() {
        assert_eq!(summarize_provider_status(0, ""), "unreachable");
        assert_eq!(summarize_provider_status(401, ""), "loginRejected");
        assert_eq!(summarize_provider_status(403, "{}"), "loginRejected");
        assert_eq!(summarize_provider_status(500, ""), "");
        assert_eq!(summarize_provider_status(200, "<html>"), "");
        assert_eq!(summarize_provider_status(200, "{}"), "loginRejected");
        assert_eq!(
            summarize_provider_status(200, r#"{"user_info":{"auth":0}}"#),
            "loginRejected"
        );
        assert_eq!(
            summarize_provider_status(
                200,
                r#"{"user_info":{"auth":1,"status":"Active","active_cons":"0","max_connections":"1"}}"#
            ),
            ""
        );
        assert_eq!(
            summarize_provider_status(
                200,
                r#"{"user_info":{"auth":1,"status":"Active","active_cons":1,"max_connections":1}}"#
            ),
            "connectionLimit"
        );
        assert_eq!(
            summarize_provider_status(200, r#"{"user_info":{"auth":1,"status":"Expired"}}"#),
            "inactive"
        );
        assert_eq!(
            summarize_provider_status(200, r#"{"user_info":{"auth":1}}"#),
            "inactive"
        );
    }
}
