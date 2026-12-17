use std::fmt;
use std::io::{BufReader, Read};
use std::sync::Arc;

use base64::Engine as _;
use chrono::{NaiveDateTime, Utc};
use reqwest::Client;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use url::Url;

use crate::db::sqlite::{ChannelInsert, Database, GroupInsert};
use crate::error::{AppError, AppResult};
use crate::models::{
    ConnectionTestResult, EpgProgram, VodCategory, VodEpisode, VodMovieDetail, VodSeason,
    VodSeriesDetail, VodTitle, XtreamCredentials,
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
        epg_url: String::new(),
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
    // Login works, the plan is active and a connection is free: the refusal was about the
    // channel, not the account. Unknown limits (0 or missing) stay "" (P1-14).
    if max_cons > 0 && status_str.eq_ignore_ascii_case("Active") {
        return "free";
    }
    ""
}

/// Checks provider account status via `player_api.php` with an 8s timeout and optional headers.
pub async fn check_provider_status(
    client: &Client,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
) -> (&'static str, String) {
    let base = creds.server.trim().trim_end_matches('/');
    if base.is_empty() || creds.username.trim().is_empty() || creds.password.is_empty() {
        return ("loginRejected", "missing credentials".to_string());
    }
    let url = format!(
        "{base}/player_api.php?username={}&password={}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password)
    );
    let sent = crate::net::host_guard::get(
        client,
        &url,
        user_agent,
        referrer,
        Some(std::time::Duration::from_secs(8)),
    )
    .await;
    match sent {
        Ok(resp) => {
            let code = resp.status().as_u16() as i32;
            let body = resp.text().await.unwrap_or_default();
            let status = summarize_provider_status(code, &body);
            (status, format!("HTTP {code}"))
        }
        Err(e) => ("unreachable", e.to_string()),
    }
}

/// A JSON scalar as text, read the way `value_as_str` reads a `Value`: strings trimmed, numbers
/// printed, anything else empty. Providers send ids and numbers either way (P2-20).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Text(pub String);

impl Text {
    /// What `value_as_i64` reads from the same JSON value.
    pub fn as_i64(&self) -> Option<i64> {
        self.0.parse().ok()
    }
}

impl<'de> serde::Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Text;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_str<E>(self, v: &str) -> Result<Text, E> {
                Ok(Text(v.trim().to_string()))
            }
            fn visit_string<E>(self, v: String) -> Result<Text, E> {
                Ok(if v.trim().len() == v.len() { Text(v) } else { Text(v.trim().to_string()) })
            }
            fn visit_i64<E>(self, v: i64) -> Result<Text, E> {
                Ok(Text(v.to_string()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Text, E> {
                Ok(Text(v.to_string()))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Text, E> {
                Ok(Text(serde_json::Number::from_f64(v).map(|n| n.to_string()).unwrap_or_default()))
            }
            fn visit_bool<E>(self, _v: bool) -> Result<Text, E> {
                Ok(Text::default())
            }
            fn visit_unit<E>(self) -> Result<Text, E> {
                Ok(Text::default())
            }
            fn visit_none<E>(self) -> Result<Text, E> {
                Ok(Text::default())
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Text, D2::Error> {
                <Text as serde::Deserialize>::deserialize(d)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Text, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Text::default())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Text, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Text::default())
            }
        }
        d.deserialize_any(V)
    }
}

/// One element of a `get_live_streams`, `get_vod_streams` or `get_series` list: only the
/// fields the app reads, each as [`Text`]. Read straight from the stream instead of through a
/// `serde_json::Value` per item (P2-20). A repeated key keeps its last value and an element
/// that is not an object reads as empty, as with `Value`.
#[derive(Debug, Default)]
pub struct XtreamItem {
    pub stream_id: Text,
    pub series_id: Text,
    pub name: Text,
    pub category_id: Text,
    pub category_name: Text,
    pub tv_archive: Text,
    pub tv_archive_duration: Text,
    pub stream_icon: Text,
    pub epg_channel_id: Text,
    pub num: Text,
    pub year: Text,
    pub releasedate: Text,
    pub release_date_camel: Text,
    pub release_date: Text,
    pub container_extension: Text,
    pub cover: Text,
    pub rating: Text,
    pub plot: Text,
    pub added: Text,
    pub last_modified: Text,
}

impl<'de> serde::Deserialize<'de> for XtreamItem {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        enum Key {
            StreamId, SeriesId, Name, CategoryId, CategoryName, TvArchive, TvArchiveDuration,
            StreamIcon, EpgChannelId, Num, Year, Releasedate, ReleaseDateCamel, ReleaseDate,
            ContainerExtension, Cover, Rating, Plot, Added, LastModified, Other,
        }
        impl<'de> serde::Deserialize<'de> for Key {
            fn deserialize<D2: Deserializer<'de>>(d: D2) -> Result<Self, D2::Error> {
                struct KV;
                impl<'de> Visitor<'de> for KV {
                    type Value = Key;
                    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                        f.write_str("a key")
                    }
                    fn visit_str<E>(self, k: &str) -> Result<Key, E> {
                        Ok(match k {
                            "stream_id" => Key::StreamId,
                            "series_id" => Key::SeriesId,
                            "name" => Key::Name,
                            "category_id" => Key::CategoryId,
                            "category_name" => Key::CategoryName,
                            "tv_archive" => Key::TvArchive,
                            "tv_archive_duration" => Key::TvArchiveDuration,
                            "stream_icon" => Key::StreamIcon,
                            "epg_channel_id" => Key::EpgChannelId,
                            "num" => Key::Num,
                            "year" => Key::Year,
                            "releasedate" => Key::Releasedate,
                            "releaseDate" => Key::ReleaseDateCamel,
                            "release_date" => Key::ReleaseDate,
                            "container_extension" => Key::ContainerExtension,
                            "cover" => Key::Cover,
                            "rating" => Key::Rating,
                            "plot" => Key::Plot,
                            "added" => Key::Added,
                            "last_modified" => Key::LastModified,
                            _ => Key::Other,
                        })
                    }
                }
                d.deserialize_str(KV)
            }
        }

        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = XtreamItem;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<XtreamItem, A::Error> {
                let mut it = XtreamItem::default();
                while let Some(k) = map.next_key::<Key>()? {
                    let slot = match k {
                        Key::StreamId => &mut it.stream_id,
                        Key::SeriesId => &mut it.series_id,
                        Key::Name => &mut it.name,
                        Key::CategoryId => &mut it.category_id,
                        Key::CategoryName => &mut it.category_name,
                        Key::TvArchive => &mut it.tv_archive,
                        Key::TvArchiveDuration => &mut it.tv_archive_duration,
                        Key::StreamIcon => &mut it.stream_icon,
                        Key::EpgChannelId => &mut it.epg_channel_id,
                        Key::Num => &mut it.num,
                        Key::Year => &mut it.year,
                        Key::Releasedate => &mut it.releasedate,
                        Key::ReleaseDateCamel => &mut it.release_date_camel,
                        Key::ReleaseDate => &mut it.release_date,
                        Key::ContainerExtension => &mut it.container_extension,
                        Key::Cover => &mut it.cover,
                        Key::Rating => &mut it.rating,
                        Key::Plot => &mut it.plot,
                        Key::Added => &mut it.added,
                        Key::LastModified => &mut it.last_modified,
                        Key::Other => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    *slot = map.next_value::<Text>()?;
                }
                Ok(it)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<XtreamItem, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(XtreamItem::default())
            }
            fn visit_str<E>(self, _v: &str) -> Result<XtreamItem, E> {
                Ok(XtreamItem::default())
            }
            fn visit_i64<E>(self, _v: i64) -> Result<XtreamItem, E> {
                Ok(XtreamItem::default())
            }
            fn visit_u64<E>(self, _v: u64) -> Result<XtreamItem, E> {
                Ok(XtreamItem::default())
            }
            fn visit_f64<E>(self, _v: f64) -> Result<XtreamItem, E> {
                Ok(XtreamItem::default())
            }
            fn visit_bool<E>(self, _v: bool) -> Result<XtreamItem, E> {
                Ok(XtreamItem::default())
            }
            fn visit_unit<E>(self) -> Result<XtreamItem, E> {
                Ok(XtreamItem::default())
            }
            fn visit_none<E>(self) -> Result<XtreamItem, E> {
                Ok(XtreamItem::default())
            }
        }
        d.deserialize_any(V)
    }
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
    test_xtream_connection_with_headers(client, creds, "", "").await
}

pub async fn test_xtream_connection_with_headers(
    client: &Client,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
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
        // The user asked for a real attempt: start this host from a clean record (P4-13).
        crate::net::host_guard::reset_url(&url);
        match crate::net::host_guard::get(client, &url, user_agent, referrer, None).await {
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
                            // "free" (P1-14) is a healthy account with a connection to spare.
                            status: if st.is_empty() || st == "free" { "ok".into() } else { st.into() },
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

/// Reads a response body that `spawn_response_reader` pumps over a channel. A download error
/// reaches the parser as an I/O error, never as a clean end of file, so a cut-off body cannot
/// be mistaken for a short one (P1-01).
pub struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, String>>,
    buf: bytes::Bytes,
    pos: usize,
}

impl ChannelReader {
    /// A reader over a fixed sequence of chunks (tests).
    #[cfg(test)]
    pub fn from_chunks(chunks: Vec<Result<Vec<u8>, String>>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(chunks.len().max(1));
        for c in chunks {
            tx.try_send(c.map(bytes::Bytes::from)).expect("channel sized for every chunk");
        }
        ChannelReader { rx, buf: bytes::Bytes::new(), pos: 0 }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.pos >= self.buf.len() {
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    self.buf = chunk;
                    self.pos = 0;
                }
                Some(Err(msg)) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        format!("download failed: {msg}"),
                    ))
                }
                // The pump drops the sender only after the body ended cleanly.
                None => return Ok(0),
            }
        }
        let avail = self.buf.len() - self.pos;
        let n = avail.min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

pub fn spawn_response_reader(
    mut resp: reqwest::Response,
) -> (ChannelReader, tokio::task::JoinHandle<Result<(), String>>) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, String>>(16);
    // Inside a job (P2-12) the pump reports downloaded bytes against Content-Length and stops
    // the download as soon as the job is cancelled; the reader then fails like a cut-off body.
    let job = crate::jobs::current();
    let total = resp.content_length().unwrap_or(0);
    let handle = tokio::spawn(async move {
        let mut got: u64 = 0;
        loop {
            let next = match &job {
                Some(j) => tokio::select! {
                    biased;
                    _ = j.cancelled() => {
                        let _ = tx.send(Err("cancelled".into())).await;
                        return Err("cancelled".into());
                    }
                    r = resp.chunk() => r,
                },
                None => resp.chunk().await,
            };
            match next {
                Ok(Some(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    got += chunk.len() as u64;
                    if let Some(j) = &job {
                        j.progress(got, total);
                    }
                    if tx.send(Ok(chunk)).await.is_err() {
                        return Ok(());
                    }
                }
                Ok(None) => return Ok(()),
                Err(e) => {
                    // without_url: the URL carries the account's username and password.
                    let msg = e.without_url().to_string();
                    let _ = tx.send(Err(msg.clone())).await;
                    return Err(msg);
                }
            }
        }
    });
    (
        ChannelReader {
            rx,
            buf: bytes::Bytes::new(),
            pos: 0,
        },
        handle,
    )
}

/// Calls `on_item` for each element of a top-level JSON array read from `reader`, one at a
/// time; a body that is not an array (an error object, `null`) has no elements.
pub fn stream_json_array<T, R, F>(reader: R, mut on_item: F) -> AppResult<usize>
where
    T: serde::de::DeserializeOwned,
    R: Read,
    F: FnMut(T) -> AppResult<()>,
{
    struct ArraySeed<'a, T, F>(&'a mut F, std::marker::PhantomData<T>);

    impl<'de, 'a, T, F> DeserializeSeed<'de> for ArraySeed<'a, T, F>
    where
        T: serde::de::DeserializeOwned,
        F: FnMut(T) -> AppResult<()>,
    {
        type Value = usize;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct SeqVisitor<'a, T, F>(&'a mut F, std::marker::PhantomData<T>);

            impl<'de, 'a, T, F> Visitor<'de> for SeqVisitor<'a, T, F>
            where
                T: serde::de::DeserializeOwned,
                F: FnMut(T) -> AppResult<()>,
            {
                type Value = usize;

                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("a JSON array")
                }

                fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
                where
                    A: SeqAccess<'de>,
                {
                    let mut count = 0usize;
                    while let Some(val) = seq.next_element::<T>()? {
                        (self.0)(val).map_err(serde::de::Error::custom)?;
                        count += 1;
                    }
                    Ok(count)
                }

                fn visit_unit<E>(self) -> Result<Self::Value, E> {
                    Ok(0)
                }
                fn visit_none<E>(self) -> Result<Self::Value, E> {
                    Ok(0)
                }
                fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
                    Ok(0)
                }
                fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
                    Ok(0)
                }
                fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
                    Ok(0)
                }
                fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
                    Ok(0)
                }
                fn visit_str<E>(self, _v: &str) -> Result<Self::Value, E> {
                    Ok(0)
                }
                fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
                where
                    A: MapAccess<'de>,
                {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(0)
                }
            }

            deserializer.deserialize_any(SeqVisitor(self.0, std::marker::PhantomData))
        }
    }

    let buf_reader = BufReader::with_capacity(64 * 1024, reader);
    let mut de = serde_json::Deserializer::from_reader(buf_reader);
    match ArraySeed(&mut on_item, std::marker::PhantomData).deserialize(&mut de) {
        Ok(count) => Ok(count),
        Err(e) if e.is_eof() && e.line() <= 1 && e.column() == 0 => Ok(0),
        Err(e) => Err(AppError::Invalid(format!("JSON stream parse error: {e}"))),
    }
}

/// Parses a `get_live_streams` body into channels, adding a group for each category the
/// category list did not name.
pub fn parse_live_streams<R: Read>(
    reader: R,
    source_id: &str,
    user_agent: &str,
    referrer: &str,
    mut groups: Vec<GroupInsert>,
    mut seen_group_ids: std::collections::HashSet<String>,
    mut group_names: std::collections::HashMap<String, String>,
) -> AppResult<(Vec<GroupInsert>, Vec<ChannelInsert>)> {
    let (source_id_owned, ua_owned, ref_owned) = (source_id.to_string(), user_agent.to_string(), referrer.to_string());
    let mut channels = Vec::new();
    let mut seen_stream_ids = std::collections::HashSet::new();
    let mut idx = 0usize;

    stream_json_array(reader, |item: XtreamItem| {
        let cur_idx = idx;
        idx += 1;
        let XtreamItem {
            stream_id: Text(sid),
            name: Text(name),
            category_id: Text(cid),
            category_name,
            tv_archive,
            tv_archive_duration,
            stream_icon,
            epg_channel_id,
            num,
            ..
        } = item;
        if sid.is_empty() || name.is_empty() {
            return Ok(());
        }
        let (raw_cid, group_id) = if cid.is_empty() {
            ("general".to_string(), format!("{source_id_owned}|general"))
        } else {
            (cid.clone(), format!("{source_id_owned}|{cid}"))
        };
        let group_title = if let Some(existing_name) = group_names.get(&raw_cid) {
            existing_name.clone()
        } else {
            let derived = category_name.0;
            let fallback_name = if !derived.is_empty() {
                derived
            } else if raw_cid == "general" || raw_cid == "0" {
                "General".to_string()
            } else {
                format!("Category {raw_cid}")
            };
            group_names.insert(raw_cid.clone(), fallback_name.clone());
            if seen_group_ids.insert(group_id.clone()) {
                groups.push(GroupInsert {
                    id: group_id.clone(),
                    source_id: source_id_owned.clone(),
                    raw_id: raw_cid.clone(),
                    name: fallback_name.clone(),
                    order_index: groups.len() as i32,
                });
            }
            fallback_name
        };
        let tv_archive = tv_archive.as_i64().unwrap_or(0) as i32;
        let tv_arch_dur = tv_archive_duration.as_i64().unwrap_or(0) as i32;
        let days = archive_days(tv_archive, tv_arch_dur);

        let ch_id = if seen_stream_ids.insert(sid.clone()) {
            format!("{source_id_owned}:{sid}")
        } else {
            format!("{source_id_owned}:{sid}:{cur_idx}")
        };

        channels.push(ChannelInsert {
            id: ch_id,
            source_id: source_id_owned.clone(),
            group_id,
            group_title,
            provider_name: name.clone(),
            stream_id: sid,
            raw_m3u_url: None,
            logo_url: stream_icon.0,
            tvg_id: epg_channel_id.0,
            tvg_name: name,
            channel_number: num.as_i64().unwrap_or(0) as i32,
            user_agent: ua_owned.clone(),
            http_referrer: ref_owned.clone(),
            catchup_type: if days > 0 { "xc".into() } else { String::new() },
            catchup_days: days,
            catchup_source: String::new(),
            tvg_shift_minutes: 0,
        });
        Ok(())
    })?;

    Ok((groups, channels))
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

    // Both requests at once (P2-20); the category list is optional, as before.
    let (cats_json, streams_resp) = tokio::join!(
        get_json_with_headers(client, &cats_url, user_agent, referrer),
        send_with_headers(client, &streams_url, user_agent, referrer),
    );
    let cats_json = cats_json.ok();
    let streams_resp = streams_resp?;

    let mut groups = Vec::new();
    let mut seen_group_ids = std::collections::HashSet::new();
    let mut group_names = std::collections::HashMap::new();
    if let Some(arr) = cats_json.as_ref().and_then(|v| v.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let cid = value_as_str(item.get("category_id"));
            let cname = value_as_str(item.get("category_name"));
            if cid.is_empty() || cname.is_empty() {
                continue;
            }
            let gid = format!("{source_id}|{cid}");
            if !seen_group_ids.insert(gid.clone()) {
                continue;
            }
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

    let (reader, pump_handle) = spawn_response_reader(streams_resp);
    let source_id_owned = source_id.to_string();
    let ua_owned = user_agent.to_string();
    let ref_owned = referrer.to_string();

    let parse_handle = tokio::task::spawn_blocking(move || {
        parse_live_streams(reader, &source_id_owned, &ua_owned, &ref_owned, groups, seen_group_ids, group_names)
    });

    let parse_res = parse_handle
        .await
        .map_err(|e| AppError::Invalid(format!("Live catalog task failed: {e}")))?;
    if let Ok(Err(pump_err)) = pump_handle.await {
        return Err(AppError::Invalid(format!("Live catalog download failed: {pump_err}")));
    }
    parse_res
}

async fn send_with_headers(
    client: &Client,
    url: &str,
    user_agent: &str,
    referrer: &str,
) -> AppResult<reqwest::Response> {
    let resp = crate::net::host_guard::get(client, url, user_agent, referrer, None).await?;
    if !resp.status().is_success() {
        return Err(AppError::Invalid(format!("Provider returned HTTP {}", resp.status())));
    }
    Ok(resp)
}

/// Bodies above this are parsed on a blocking thread, not the Tokio worker (P2-19).
const JSON_OFF_WORKER_BYTES: usize = 256 * 1024;

async fn get_json_with_headers(
    client: &Client,
    url: &str,
    user_agent: &str,
    referrer: &str,
) -> AppResult<Value> {
    let resp = send_with_headers(client, url, user_agent, referrer).await?;
    let body = resp.bytes().await?;
    if body.len() <= JSON_OFF_WORKER_BYTES {
        return Ok(serde_json::from_slice::<Value>(&body)?);
    }
    tokio::task::spawn_blocking(move || serde_json::from_slice::<Value>(&body))
        .await
        .map_err(|e| AppError::Invalid(format!("JSON parse task failed: {e}")))?
        .map_err(AppError::from)
}

fn vod_title(item: XtreamItem, is_series: bool) -> Option<VodTitle> {
    let XtreamItem {
        stream_id, series_id, name, year, releasedate, release_date_camel, release_date,
        container_extension, cover, stream_icon, rating, plot, category_id, added, last_modified, ..
    } = item;
    let id = if is_series { series_id.0 } else { stream_id.0 };
    let name = name.0;
    if id.is_empty() || name.is_empty() {
        return None;
    }
    let year = year
        .0
        .if_empty_then(|| releasedate.0)
        .if_empty_then(|| release_date_camel.0)
        .if_empty_then(|| release_date.0)
        .chars()
        .take(4)
        .collect::<String>();
    let raw_ext = container_extension.0;
    let ext = if !is_series && raw_ext.is_empty() {
        "mp4".to_string()
    } else {
        raw_ext
    };
    Some(VodTitle {
        id,
        name,
        poster: if is_series { cover.0 } else { stream_icon.0 },
        rating: rating.0,
        year,
        ext,
        plot: plot.0,
        is_series,
        category_id: category_id.0,
        added: added.0.if_empty_then(|| last_modified.0),
    })
}

/// Parses a `get_vod_streams` / `get_series` body; items without an id or name are skipped.
pub fn parse_vod_titles<R: Read>(
    reader: R,
    is_series: bool,
    mut on_title: impl FnMut(VodTitle) -> AppResult<()>,
) -> AppResult<usize> {
    stream_json_array(reader, |item: XtreamItem| match vod_title(item, is_series) {
        Some(title) => on_title(title),
        None => Ok(()),
    })
}

pub async fn fetch_vod_categories(
    client: &Client,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
    is_series: bool,
) -> AppResult<Vec<VodCategory>> {
    let action = if is_series { "get_series_categories" } else { "get_vod_categories" };
    let base = creds.server.trim_end_matches('/');
    let url = format!(
        "{base}/player_api.php?username={}&password={}&action={action}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
    );
    let json = get_json_with_headers(client, &url, user_agent, referrer).await?;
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
    user_agent: &str,
    referrer: &str,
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
    let json = get_json_with_headers(client, &url, user_agent, referrer).await?;
    let mut out = Vec::new();
    if let Some(arr) = json.as_array() {
        for item in arr.iter().take(400) {
            let item = <XtreamItem as serde::Deserialize>::deserialize(item).unwrap_or_default();
            if let Some(title) = vod_title(item, is_series) {
                out.push(title);
            }
        }
    }
    Ok(out)
}

/// Downloads one Xtream VOD list (movies or series) and makes it the list shown (P2-09).
/// Returns the result and a generation the caller deletes in the background: the previous list
/// after a flip, or this import's rows after a failure or a cancel.
pub async fn sync_xtream_vod_cache(
    client: &Client,
    db: Arc<Database>,
    source_id: &str,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
    is_series: bool,
    now_ms: i64,
) -> (AppResult<(usize, usize)>, Option<i64>) {
    let action = if is_series { "get_series" } else { "get_vod_streams" };
    let base = creds.server.trim_end_matches('/');
    let titles_url = format!(
        "{base}/player_api.php?username={}&password={}&action={action}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
    );

    let (categories, titles_resp) = match tokio::try_join!(
        fetch_vod_categories(client, creds, user_agent, referrer, is_series),
        send_with_headers(client, &titles_url, user_agent, referrer),
    ) {
        Ok(lists) => lists,
        Err(e) => return (Err(e), None),
    };

    let (reader, pump_handle) = spawn_response_reader(titles_resp);
    let source_id_owned = source_id.to_string();
    let cat_count = categories.len();
    let cat_names = crate::db::sqlite::vod_category_names(&categories);
    let categories_for_commit = categories;

    // New titles go in as a new generation beside the list shown, which changes only at the
    // flip, after the whole body arrived and parsed (P1-01, P2-09).
    let db_for_parse = Arc::clone(&db);
    let job = crate::jobs::current();
    let parse_handle = tokio::task::spawn_blocking(move || {
        let _job = job.map(crate::jobs::enter);
        let db = db_for_parse;
        let gen = db.begin_xtream_vod_stage(&source_id_owned, is_series)?;
        let parsed = (|| -> AppResult<(usize, usize)> {
            let mut batch: Vec<VodTitle> = Vec::with_capacity(5000);
            let mut start_order = 0usize;
            let mut total_titles = 0usize;
            parse_vod_titles(reader, is_series, |title| {
                {
                    batch.push(title);
                    if batch.len() >= 5000 {
                        crate::jobs::check()?; // Cancel lands between batches (P2-12)
                        db.stage_xtream_vod_title_batch(&source_id_owned, is_series, gen, &batch, start_order, &cat_names)?;
                        start_order += batch.len();
                        total_titles += batch.len();
                        batch.clear();
                    }
                }
                Ok(())
            })?;
            if !batch.is_empty() {
                db.stage_xtream_vod_title_batch(&source_id_owned, is_series, gen, &batch, start_order, &cat_names)?;
                total_titles += batch.len();
            }
            Ok((cat_count, total_titles))
        })();
        Ok::<_, AppError>((gen, parsed))
    });

    let (gen, parse_res) = match parse_handle.await {
        Ok(Ok((gen, parsed))) => (Some(gen), parsed),
        Ok(Err(e)) => (None, Err(e)),
        Err(e) => (None, Err(AppError::Invalid(format!("VOD cache sync task failed: {e}")))),
    };
    let pump_res = pump_handle.await;
    let source_id_owned = source_id.to_string();
    let outcome = match (parse_res, pump_res) {
        (_, Ok(Err(pump_err))) => Err(AppError::Invalid(format!("VOD download failed: {pump_err}"))),
        (_, Err(join_err)) => Err(AppError::Invalid(format!("VOD download failed: {join_err}"))),
        (Err(e), _) => Err(e),
        (Ok(counts), Ok(Ok(()))) => Ok(counts),
    };
    // Cancelled after the last batch: discard rather than flip.
    let outcome = outcome.and_then(|c| crate::jobs::check().map(|_| c));
    let Some(gen) = gen else {
        return (outcome, None);
    };
    let counts = match outcome {
        Ok(counts) => counts,
        Err(e) => return (Err(e), Some(gen)),
    };
    if let Some(j) = crate::jobs::current() {
        j.phase("Saving titles", 0);
    }
    let flipped = tokio::task::spawn_blocking(move || {
        db.flip_xtream_vod_stage(&source_id_owned, is_series, gen, &categories_for_commit, now_ms)
    })
    .await
    .map_err(|e| AppError::Invalid(format!("VOD cache commit task failed: {e}")))
    .and_then(|r| r);
    match flipped {
        Ok(old) => (Ok(counts), Some(old)),
        Err(e) => (Err(e), Some(gen)),
    }
}

pub fn clock_to_secs(s: &str) -> i32 {
    let parts: Vec<&str> = s.trim().split(':').collect();
    match parts.len() {
        3 => {
            let h = parts[0].trim().parse::<i32>().unwrap_or(0);
            let m = parts[1].trim().parse::<i32>().unwrap_or(0);
            let sec = parts[2]
                .trim()
                .split('.')
                .next()
                .and_then(|v| v.parse::<i32>().ok())
                .unwrap_or(0);
            if h < 0 || m < 0 || sec < 0 {
                0
            } else {
                h * 3600 + m * 60 + sec
            }
        }
        2 => {
            let h = parts[0].trim().parse::<i32>().unwrap_or(0);
            let m = parts[1].trim().parse::<i32>().unwrap_or(0);
            if h < 0 || m < 0 {
                0
            } else {
                h * 3600 + m * 60
            }
        }
        _ => 0,
    }
}

pub fn runtime_text(secs: i32) -> String {
    if secs <= 0 {
        return String::new();
    }
    let total_mins = (secs + 59) / 60;
    let h = total_mins / 60;
    let m = total_mins % 60;
    if h > 0 && m > 0 {
        format!("{h} h {m} min")
    } else if h > 0 {
        format!("{h} h")
    } else {
        format!("{m} min")
    }
}

pub fn quality_of(height: i64) -> String {
    if height >= 2000 {
        "4K".to_string()
    } else if height >= 1000 {
        "1080p HD".to_string()
    } else if height >= 700 {
        "720p HD".to_string()
    } else if height > 0 {
        "SD".to_string()
    } else {
        String::new()
    }
}

pub fn is_cover_art_codec(codec: &str) -> bool {
    matches!(
        codec.trim().to_ascii_lowercase().as_str(),
        "png" | "mjpeg" | "bmp" | "gif" | "webp"
    )
}

pub fn friendly_codec_name(codec: &str) -> String {
    let c = codec.trim().to_ascii_lowercase();
    match c.as_str() {
        "" => String::new(),
        "h264" | "avc" | "avc1" => "H.264".to_string(),
        "hevc" | "h265" | "hev1" | "hvc1" => "HEVC".to_string(),
        "vp9" => "VP9".to_string(),
        "av1" => "AV1".to_string(),
        "mpeg2video" | "mpeg2" => "MPEG-2".to_string(),
        "ac3" => "Dolby Digital".to_string(),
        "eac3" => "Dolby Digital Plus".to_string(),
        "dts" => "DTS".to_string(),
        "truehd" => "Dolby TrueHD".to_string(),
        "aac" => "AAC".to_string(),
        "mp3" => "MP3".to_string(),
        "opus" => "Opus".to_string(),
        "flac" => "FLAC".to_string(),
        "vorbis" => "Vorbis".to_string(),
        _ => codec.trim().to_uppercase(),
    }
}

pub fn layout_name(layout: &str, channels: i64) -> String {
    let l = layout.trim().to_ascii_lowercase();
    if l == "mono" {
        return "Mono".to_string();
    }
    if l == "stereo" {
        return "Stereo".to_string();
    }
    if l.starts_with("5.1") {
        return "5.1".to_string();
    }
    if l.starts_with("7.1") {
        return "7.1".to_string();
    }
    match channels {
        1 => "Mono".to_string(),
        2 => "Stereo".to_string(),
        6 => "5.1".to_string(),
        8 => "7.1".to_string(),
        _ => String::new(),
    }
}

pub fn extract_backdrop(info: &Value) -> String {
    match info.get("backdrop_path") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.trim())
            .find(|s| !s.is_empty())
            .unwrap_or("")
            .to_string(),
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    }
}

fn value_as_stream_list(val: Option<&Value>) -> Vec<&Value> {
    match val {
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(obj @ Value::Object(_)) => vec![obj],
        _ => Vec::new(),
    }
}

fn extract_stream_language(stream: &Value) -> String {
    let raw = value_as_str(stream.get("tags").and_then(|t| t.get("language")))
        .if_empty_then(|| value_as_str(stream.get("language")));
    if raw.is_empty() {
        String::new()
    } else {
        crate::parsers::language_names::name(&raw)
    }
}

pub fn parse_movie_detail_json(vod_id: &str, json: &Value) -> VodMovieDetail {
    let info = json.get("info").unwrap_or(&Value::Null);
    let movie_data = json.get("movie_data").unwrap_or(&Value::Null);

    let raw_duration = value_as_str(info.get("duration"));
    let mut duration_secs = value_as_i64(info.get("duration_secs")).unwrap_or(0) as i32;
    if duration_secs <= 0 {
        duration_secs = clock_to_secs(&raw_duration);
    }
    let duration = runtime_text(duration_secs).if_empty_then(|| raw_duration);

    let video_streams: Vec<&Value> = value_as_stream_list(info.get("video"))
        .into_iter()
        .filter(|v| !is_cover_art_codec(&value_as_str(v.get("codec_name"))))
        .collect();
    let primary_video = video_streams.first().copied().unwrap_or(&Value::Null);
    let v_codec = friendly_codec_name(&value_as_str(primary_video.get("codec_name")));
    let v_height = value_as_i64(primary_video.get("height")).unwrap_or(0);
    let q = quality_of(v_height);
    let picture = [q.as_str(), v_codec.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" • ");

    let audio_streams = value_as_stream_list(info.get("audio"));
    let mut audio_languages: Vec<String> = Vec::new();
    let mut primary_sound = String::new();
    for (idx, a) in audio_streams.iter().enumerate() {
        let lang = extract_stream_language(a);
        if !lang.is_empty() && !audio_languages.contains(&lang) {
            audio_languages.push(lang.clone());
        }
        if idx == 0 {
            let layout = layout_name(
                &value_as_str(a.get("channel_layout")),
                value_as_i64(a.get("channels")).unwrap_or(0),
            );
            let codec = friendly_codec_name(&value_as_str(a.get("codec_name")));
            primary_sound = [lang.as_str(), layout.as_str(), codec.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" • ");
        }
    }
    let audio_language = audio_languages.first().cloned().unwrap_or_default();

    let mut subtitles: Vec<String> = Vec::new();
    let sub_val = info.get("subtitles").or_else(|| info.get("subtitle"));
    if let Some(arr) = sub_val.and_then(|v| v.as_array()) {
        for item in arr {
            let lang_name = if let Some(s) = item.as_str() {
                crate::parsers::language_names::name(s)
            } else {
                extract_stream_language(item)
            };
            if !lang_name.is_empty() && !subtitles.contains(&lang_name) {
                subtitles.push(lang_name);
            }
        }
    }

    let release_date = value_as_str(info.get("releasedate"))
        .if_empty_then(|| value_as_str(info.get("release_date")));
    let year = release_date
        .chars()
        .take(4)
        .collect::<String>()
        .if_empty_then(|| value_as_str(info.get("year")).chars().take(4).collect());

    let poster = value_as_str(info.get("movie_image"))
        .if_empty_then(|| value_as_str(info.get("cover_big")))
        .if_empty_then(|| value_as_str(movie_data.get("stream_icon")));

    VodMovieDetail {
        id: vod_id.to_string(),
        name: value_as_str(movie_data.get("name"))
            .if_empty_then(|| value_as_str(info.get("name"))),
        plot: value_as_str(info.get("plot")).if_empty_then(|| value_as_str(info.get("description"))),
        duration,
        genre: value_as_str(info.get("genre")),
        cast: value_as_str(info.get("cast")).if_empty_then(|| value_as_str(info.get("actors"))),
        director: value_as_str(info.get("director")),
        year,
        rating: value_as_str(info.get("rating")),
        poster,
        ext: value_as_str(movie_data.get("container_extension")).if_empty_then(|| "mp4".into()),
        picture,
        sound: primary_sound,
        duration_secs,
        audio_language,
        audio_languages,
        subtitles,
        country: value_as_str(info.get("country")),
        backdrop: extract_backdrop(info),
        release_date,
        tmdb_id: tmdb_id_of(&[info, movie_data]),
    }
}

/// A provider's TMDB id (`tmdb_id` or `tmdb`, number or text), when it is a plain number.
fn tmdb_id_of(objs: &[&Value]) -> String {
    for o in objs {
        for k in ["tmdb_id", "tmdb"] {
            let v = value_as_str(o.get(k));
            let v = v.trim();
            if !v.is_empty() && v.len() <= 10 && v.bytes().all(|b| b.is_ascii_digit()) && v != "0" {
                return v.to_string();
            }
        }
    }
    String::new()
}

pub async fn fetch_movie_detail(
    client: &Client,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
    vod_id: &str,
) -> AppResult<VodMovieDetail> {
    let base = creds.server.trim_end_matches('/');
    let url = format!(
        "{base}/player_api.php?username={}&password={}&action=get_vod_info&vod_id={}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
        urlencoding_component(vod_id),
    );
    let json = get_json_with_headers(client, &url, user_agent, referrer).await?;
    Ok(parse_movie_detail_json(vod_id, &json))
}

fn parse_episode_item(ep: &Value, default_season: i32) -> Option<VodEpisode> {
    let id = value_as_str(ep.get("id"));
    if id.is_empty() {
        return None;
    }
    let ep_info = ep.get("info").unwrap_or(&Value::Null);
    let season = value_as_i64(ep.get("season")).unwrap_or(default_season as i64) as i32;
    let num = value_as_i64(ep.get("episode_num")).unwrap_or(0) as i32;
    let raw_duration = value_as_str(ep_info.get("duration"));
    let mut duration_secs = value_as_i64(ep_info.get("duration_secs")).unwrap_or(0) as i32;
    if duration_secs <= 0 {
        duration_secs = clock_to_secs(&raw_duration);
    }
    let duration = runtime_text(duration_secs).if_empty_then(|| raw_duration);
    let image = value_as_str(ep_info.get("movie_image"))
        .if_empty_then(|| value_as_str(ep.get("movie_image")));

    Some(VodEpisode {
        id,
        title: value_as_str(ep.get("title")).if_empty_then(|| format!("Episode {num}")),
        ext: value_as_str(ep.get("container_extension")).if_empty_then(|| "mp4".into()),
        plot: value_as_str(ep_info.get("plot")),
        duration,
        num,
        image,
        season,
        duration_secs,
    })
}

pub fn parse_series_detail_json(series_id: &str, json: &Value) -> VodSeriesDetail {
    let info = json.get("info").unwrap_or(&Value::Null);
    let mut by_season: std::collections::BTreeMap<i32, Vec<VodEpisode>> =
        std::collections::BTreeMap::new();

    match json.get("episodes") {
        Some(Value::Object(obj)) => {
            for (k, v) in obj {
                let s_num = k.parse::<i32>().unwrap_or(1);
                if let Some(arr) = v.as_array() {
                    for ep in arr {
                        if let Some(parsed) = parse_episode_item(ep, s_num) {
                            by_season.entry(parsed.season).or_default().push(parsed);
                        }
                    }
                }
            }
        }
        Some(Value::Array(arr)) => {
            for (idx, elem) in arr.iter().enumerate() {
                if let Some(sub_arr) = elem.as_array() {
                    let default_s = (idx + 1) as i32;
                    for ep in sub_arr {
                        if let Some(parsed) = parse_episode_item(ep, default_s) {
                            by_season.entry(parsed.season).or_default().push(parsed);
                        }
                    }
                } else if elem.is_object() {
                    if let Some(parsed) = parse_episode_item(elem, 1) {
                        by_season.entry(parsed.season).or_default().push(parsed);
                    }
                }
            }
        }
        _ => {}
    }

    let seasons: Vec<VodSeason> = by_season
        .into_iter()
        .filter_map(|(season, mut episodes)| {
            if episodes.is_empty() {
                None
            } else {
                episodes.sort_by_key(|e| e.num);
                Some(VodSeason { season, episodes })
            }
        })
        .collect();

    let release_date = value_as_str(info.get("releaseDate"))
        .if_empty_then(|| value_as_str(info.get("release_date")));
    let year = release_date
        .chars()
        .take(4)
        .collect::<String>()
        .if_empty_then(|| value_as_str(info.get("year")).chars().take(4).collect());
    let poster = value_as_str(info.get("cover"))
        .if_empty_then(|| value_as_str(info.get("movie_image")));

    VodSeriesDetail {
        id: series_id.to_string(),
        name: value_as_str(info.get("name")),
        plot: value_as_str(info.get("plot")),
        genre: value_as_str(info.get("genre")),
        cast: value_as_str(info.get("cast")),
        director: value_as_str(info.get("director")),
        year,
        rating: value_as_str(info.get("rating")),
        poster,
        seasons,
        backdrop: extract_backdrop(info),
        episode_run_time: value_as_i64(info.get("episode_run_time")).unwrap_or(0) as i32,
        release_date,
        tmdb_id: tmdb_id_of(&[info]),
    }
}

pub async fn fetch_series_detail(
    client: &Client,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
    series_id: &str,
) -> AppResult<VodSeriesDetail> {
    let base = creds.server.trim_end_matches('/');
    let url = format!(
        "{base}/player_api.php?username={}&password={}&action=get_series_info&series_id={}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
        urlencoding_component(series_id),
    );
    let json = get_json_with_headers(client, &url, user_agent, referrer).await?;
    Ok(parse_series_detail_json(series_id, &json))
}

pub fn decode_base64_safe(text: &str) -> String {
    let s = text.trim();
    if s.is_empty() || s.len() % 4 != 0 {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let pad_count = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad_count > 2 {
        return s.to_string();
    }
    let body = &bytes[..bytes.len() - pad_count];
    if !body
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return s.to_string();
    }
    let decoded_bytes = match base64::engine::general_purpose::STANDARD.decode(s) {
        Ok(b) => b,
        Err(_) => return s.to_string(),
    };
    let decoded = match String::from_utf8(decoded_bytes) {
        Ok(d) => d,
        Err(_) => return s.to_string(),
    };
    if decoded.trim().is_empty()
        || decoded.chars().any(|c| {
            matches!(
                c,
                '\u{0000}'..='\u{0008}'
                    | '\u{000B}'
                    | '\u{000C}'
                    | '\u{000E}'..='\u{001F}'
                    | '\u{007F}'
            )
        })
    {
        return s.to_string();
    }
    decoded
}

fn parse_utc_datetime_secs(v: Option<&Value>) -> Option<i64> {
    let s = value_as_str(v);
    if s.is_empty() {
        return None;
    }
    NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|dt| dt.and_utc().timestamp())
}

pub fn parse_short_epg(body: &str, source_id: &str, guide_key: &str, now_ms: i64) -> Vec<EpgProgram> {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(arr) = val.get("epg_listings").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut by_start: std::collections::BTreeMap<i64, EpgProgram> = std::collections::BTreeMap::new();
    for item in arr {
        let Some(start_sec) = value_as_i64(item.get("start_timestamp")) else {
            continue;
        };
        let stop_sec = match value_as_i64(item.get("stop_timestamp")) {
            Some(s) if s > start_sec => s,
            _ => start_sec + 3600,
        };
        let start_ms = start_sec.saturating_mul(1000);
        let stop_ms = stop_sec.saturating_mul(1000);
        if stop_ms <= now_ms {
            continue;
        }
        let title = decode_base64_safe(&value_as_str(item.get("title")));
        if title.trim().is_empty() {
            continue;
        }
        let desc_raw = value_as_str(item.get("description"))
            .if_empty_then(|| value_as_str(item.get("desc")));
        let description = decode_base64_safe(&desc_raw);

        by_start.entry(start_ms).or_insert_with(|| EpgProgram {
            id: format!("short:{source_id}:{guide_key}:{start_sec}"),
            source_id: source_id.to_string(),
            channel_tvg_id: guide_key.to_string(),
            title,
            description,
            start_utc_ms: start_ms,
            stop_utc_ms: stop_ms,
            category: String::new(),
            episode: String::new(),
            poster_url: String::new(),
        });
    }

    by_start.into_values().collect()
}

pub fn parse_simple_data_table(
    body: &str,
    source_id: &str,
    guide_key: &str,
    from_ms: i64,
    to_ms: i64,
) -> Vec<EpgProgram> {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(arr) = val.get("epg_listings").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut by_start: std::collections::BTreeMap<i64, EpgProgram> = std::collections::BTreeMap::new();
    for item in arr {
        let Some(start_sec) = value_as_i64(item.get("start_timestamp"))
            .or_else(|| parse_utc_datetime_secs(item.get("start")))
        else {
            continue;
        };
        let parsed_stop = value_as_i64(item.get("stop_timestamp"))
            .or_else(|| parse_utc_datetime_secs(item.get("end").or_else(|| item.get("stop"))));
        let stop_sec = match parsed_stop {
            Some(s) if s > start_sec => s,
            _ => start_sec + 3600,
        };
        let start_ms = start_sec.saturating_mul(1000);
        let stop_ms = stop_sec.saturating_mul(1000);
        if !(stop_ms > from_ms && start_ms < to_ms) {
            continue;
        }
        let title = decode_base64_safe(&value_as_str(item.get("title")));
        if title.trim().is_empty() {
            continue;
        }
        let desc_raw = value_as_str(item.get("description"))
            .if_empty_then(|| value_as_str(item.get("desc")));
        let description = decode_base64_safe(&desc_raw);

        by_start.entry(start_ms).or_insert_with(|| EpgProgram {
            id: format!("short:{source_id}:{guide_key}:{start_sec}"),
            source_id: source_id.to_string(),
            channel_tvg_id: guide_key.to_string(),
            title,
            description,
            start_utc_ms: start_ms,
            stop_utc_ms: stop_ms,
            category: String::new(),
            episode: String::new(),
            poster_url: String::new(),
        });
    }

    by_start.into_values().collect()
}

async fn get_text_with_headers_timeout(
    client: &Client,
    url: &str,
    user_agent: &str,
    referrer: &str,
    timeout_secs: u64,
) -> AppResult<String> {
    let resp = crate::net::host_guard::get(
        client,
        url,
        user_agent,
        referrer,
        Some(std::time::Duration::from_secs(timeout_secs)),
    )
    .await?;
    if !resp.status().is_success() {
        return Err(AppError::Invalid(format!(
            "Provider returned HTTP {}",
            resp.status()
        )));
    }
    Ok(resp.text().await?)
}

pub async fn fetch_short_epg(
    client: &Client,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
    source_id: &str,
    stream_id: &str,
    guide_key: &str,
    limit: usize,
) -> AppResult<Vec<EpgProgram>> {
    let base = creds.server.trim_end_matches('/');
    let url = format!(
        "{base}/player_api.php?username={}&password={}&action=get_short_epg&stream_id={}&limit={limit}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
        urlencoding_component(stream_id),
    );
    let body = get_text_with_headers_timeout(client, &url, user_agent, referrer, 4).await?;
    let now_ms = Utc::now().timestamp_millis();
    Ok(parse_short_epg(&body, source_id, guide_key, now_ms))
}

pub async fn fetch_simple_data_table(
    client: &Client,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
    source_id: &str,
    stream_id: &str,
    guide_key: &str,
    from_ms: i64,
    to_ms: i64,
) -> AppResult<Vec<EpgProgram>> {
    let base = creds.server.trim_end_matches('/');
    let url = format!(
        "{base}/player_api.php?username={}&password={}&action=get_simple_data_table&stream_id={}",
        urlencoding_component(&creds.username),
        urlencoding_component(&creds.password),
        urlencoding_component(stream_id),
    );
    let body = get_text_with_headers_timeout(client, &url, user_agent, referrer, 8).await?;
    Ok(parse_simple_data_table(
        &body,
        source_id,
        guide_key,
        from_ms,
        to_ms,
    ))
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

    /// A body that breaks off mid-download (P1-01).
    fn cut_off(body: &str) -> ChannelReader {
        ChannelReader::from_chunks(vec![Ok(body.as_bytes().to_vec()), Err("connection reset".into())])
    }

    #[test]
    fn a_cut_off_download_fails_every_parser_instead_of_ending_early() {
        let m3u = "#EXTM3U\n#EXTINF:-1 group-title=\"G\",A\nhttp://h/a.ts\n#EXTINF:-1,B\nhttp://h/b.ts\n";
        let err = crate::parsers::m3u::parse_m3u_reader(cut_off(m3u)).unwrap_err().to_string();
        assert!(err.contains("download failed"), "{err}");

        let xml = "<?xml version=\"1.0\"?><tv><programme start=\"20260101000000 +0000\" stop=\"20260101010000 +0000\" channel=\"c\"><title>T</title></programme>";
        let allowed: std::collections::HashSet<String> = ["c".to_string()].into_iter().collect();
        let res = crate::parsers::xmltv::parse_xmltv_stream("s", cut_off(xml), &allowed, 0, i64::MAX, 1, |_| Ok(()));
        assert!(res.is_err(), "XMLTV: {res:?}");

        let json = "[{\"stream_id\":1,\"name\":\"A\"},{\"stream_id\":2,";
        assert!(stream_json_array(cut_off(json), |_: XtreamItem| Ok(())).is_err());
    }

    #[test]
    fn a_clean_download_still_parses() {
        let ok = ChannelReader::from_chunks(vec![Ok(b"#EXTM3U\n#EXTINF:-1,A\nhttp://h/a.ts\n".to_vec())]);
        assert_eq!(crate::parsers::m3u::parse_m3u_reader(ok).unwrap().channels.len(), 1);
    }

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

        let usa_cases = [
            ("AM | USA ENTERTAINMENT", true),
            ("AM | USA NEWS", true),
            ("TR | ULUSAL KANALLAR", false),
            ("EU | UK SPORTS", false),
            ("AR | BEIN SPORTS", false),
            ("AR | KIDS", false),
            ("EU | NEWS", false),
            ("US | NEWS", true),
        ];
        for (cat, expected) in usa_cases {
            assert_eq!(
                crate::parsers::cleanup::is_us_category(cat),
                expected,
                "category={cat}"
            );
        }
    }

    /// P2-20: every field of the typed item reads what `value_as_str` / `value_as_i64` read from
    /// the same element, for numbers, floats, padded strings, nulls, nested values, repeated
    /// keys and elements that are not objects.
    #[test]
    fn typed_items_read_what_the_value_path_read() {
        let body = r#"[
            {"stream_id":101,"name":"  A  ","category_id":"7","tv_archive":1,"tv_archive_duration":"5","num":3,"stream_icon":null,"epg_channel_id":"a.uk"},
            {"stream_id":"102","name":"B","category_id":7,"tv_archive":"1","tv_archive_duration":7.0,"num":"  4 ","rating":7.25,"added":"1600000000"},
            {"stream_id":18446744073709551615,"name":"C","num":-2,"rating":"8","year":2019,"plot":{"x":1},"cover":[1,2],"container_extension":true},
            {"series_id":9,"name":"D","releaseDate":"2021-05-01","release_date":"1999","last_modified":1700000000,"name":"D2","num":1e3},
            {"stream_id":5,"name":"","category_name":"Sport"},
            "not an object", 17, null, [1,2],
            {"stream_id":"  ","name":"E","tv_archive":"x","num":"3.5","releasedate":" 2020-01-01 "}
        ]"#;
        let values: Vec<Value> = serde_json::from_str(body).unwrap();
        let mut items: Vec<XtreamItem> = Vec::new();
        stream_json_array(body.as_bytes(), |it: XtreamItem| {
            items.push(it);
            Ok(())
        })
        .unwrap();
        assert_eq!(items.len(), values.len());
        let fields: [(&str, fn(&XtreamItem) -> &Text); 20] = [
            ("stream_id", |i| &i.stream_id), ("series_id", |i| &i.series_id), ("name", |i| &i.name),
            ("category_id", |i| &i.category_id), ("category_name", |i| &i.category_name),
            ("tv_archive", |i| &i.tv_archive), ("tv_archive_duration", |i| &i.tv_archive_duration),
            ("stream_icon", |i| &i.stream_icon), ("epg_channel_id", |i| &i.epg_channel_id), ("num", |i| &i.num),
            ("year", |i| &i.year), ("releasedate", |i| &i.releasedate), ("releaseDate", |i| &i.release_date_camel),
            ("release_date", |i| &i.release_date), ("container_extension", |i| &i.container_extension),
            ("cover", |i| &i.cover), ("rating", |i| &i.rating), ("plot", |i| &i.plot), ("added", |i| &i.added),
            ("last_modified", |i| &i.last_modified),
        ];
        for (k, (v, it)) in values.iter().zip(&items).enumerate() {
            for (name, get) in fields {
                assert_eq!(get(it).0, value_as_str(v.get(name)), "element {k}, {name}");
                assert_eq!(get(it).as_i64(), value_as_i64(v.get(name)), "element {k}, {name} as a number");
            }
        }
        // A repeated key keeps the last value, as serde_json's map does.
        assert_eq!(items[3].name.0, "D2");
    }

    /// P2-20: the live and VOD parsers on a mixed body.
    #[test]
    fn live_and_vod_lists_parse_from_typed_items() {
        let live = r#"[{"stream_id":1,"name":"One","category_id":"4","tv_archive":1,"tv_archive_duration":"3","num":"12","stream_icon":"http://l/1.png","epg_channel_id":"one.uk"},
                       {"stream_id":"1","name":"One again","category_name":"Extra","category_id":"9"},
                       {"stream_id":2,"name":""}, "x"]"#;
        let (groups, ch) = parse_live_streams(
            live.as_bytes(), "s", "ua", "ref", Vec::new(), std::collections::HashSet::new(), std::collections::HashMap::new(),
        )
        .unwrap();
        assert_eq!(ch.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["s:1", "s:1:1"]);
        assert_eq!((ch[0].channel_number, ch[0].catchup_days, ch[0].catchup_type.as_str()), (12, 3, "xc"));
        assert_eq!((ch[0].logo_url.as_str(), ch[0].tvg_id.as_str(), ch[0].group_title.as_str()), ("http://l/1.png", "one.uk", "Category 4"));
        assert_eq!(ch[1].group_title, "Extra");
        assert_eq!(groups.iter().map(|g| g.raw_id.as_str()).collect::<Vec<_>>(), vec!["4", "9"]);

        let vod = r#"[{"stream_id":7,"name":"M","releaseDate":"2011-02-03","rating":6.5,"stream_icon":"p","last_modified":"9"},
                      {"series_id":8,"name":"S","cover":"c","year":"1990"},{"stream_id":9}]"#;
        let mut movies = Vec::new();
        assert_eq!(parse_vod_titles(vod.as_bytes(), false, |t| { movies.push(t); Ok(()) }).unwrap(), 3);
        assert_eq!(movies.len(), 1);
        let m = &movies[0];
        assert_eq!((m.id.as_str(), m.year.as_str(), m.rating.as_str(), m.ext.as_str(), m.poster.as_str(), m.added.as_str()), ("7", "2011", "6.5", "mp4", "p", "9"));
        let mut series = Vec::new();
        parse_vod_titles(vod.as_bytes(), true, |t| { series.push(t); Ok(()) }).unwrap();
        assert_eq!(series.iter().map(|t| (t.id.as_str(), t.poster.as_str(), t.year.as_str(), t.ext.as_str())).collect::<Vec<_>>(), vec![("8", "c", "1990", "")]);
    }

    #[test]
    fn stream_json_array_handles_arrays_and_non_arrays() {
        let mut items = Vec::new();
        let count = stream_json_array(
            std::io::Cursor::new(br#"[{"id":1},{"id":2}]"#),
            |v: Value| {
                items.push(v);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(count, 2);
        assert_eq!(items.len(), 2);

        assert_eq!(
            stream_json_array(std::io::Cursor::new(b""), |_: XtreamItem| Ok(())).unwrap(),
            0
        );
        assert_eq!(
            stream_json_array(std::io::Cursor::new(br#"{"user_info":{}}"#), |_: XtreamItem| Ok(())).unwrap(),
            0
        );
        assert_eq!(
            stream_json_array(std::io::Cursor::new(b"null"), |_: XtreamItem| Ok(())).unwrap(),
            0
        );
    }

    #[test]
    fn provider_status_spec_cases() {
        let cases = [
            (0, "", "unreachable"),
            (-1, "", "unreachable"),
            (401, "", "loginRejected"),
            (403, "{}", "loginRejected"),
            (500, "", ""),
            (404, "", ""),
            (200, "<html>", ""),
            (200, "{}", "loginRejected"),
            (200, r#"{"user_info":{"auth":0}}"#, "loginRejected"),
            (
                200,
                r#"{"user_info":{"auth":"0","status":"Active"}}"#,
                "loginRejected",
            ),
            (
                200,
                r#"{"user_info":{"auth":1,"status":"Active","active_cons":"0","max_connections":"1"}}"#,
                "free",
            ),
            (
                200,
                r#"{"user_info":{"auth":1,"status":"Active","active_cons":1,"max_connections":3}}"#,
                "free",
            ),
            (
                200,
                r#"{"user_info":{"auth":1,"status":"Active","active_cons":1,"max_connections":1}}"#,
                "connectionLimit",
            ),
            (
                200,
                r#"{"user_info":{"auth":1,"status":"Active","active_cons":"3","max_connections":"2"}}"#,
                "connectionLimit",
            ),
            (
                200,
                r#"{"user_info":{"auth":1,"status":"Active","active_cons":"5","max_connections":"0"}}"#,
                "",
            ),
            (
                200,
                r#"{"user_info":{"auth":1,"status":"Expired"}}"#,
                "inactive",
            ),
            (
                200,
                r#"{"user_info":{"auth":1,"status":"Disabled"}}"#,
                "inactive",
            ),
            (
                200,
                r#"{"user_info":{"auth":1,"status":"Banned","active_cons":1,"max_connections":1}}"#,
                "inactive",
            ),
            (200, r#"{"user_info":{"auth":1}}"#, "inactive"),
            (200, r#"{"user_info":{"status":"Active"}}"#, ""),
        ];
        for (code, body, expected) in cases {
            assert_eq!(
                summarize_provider_status(code, body),
                expected,
                "httpCode={code} body={body}"
            );
        }
    }

    #[test]
    fn parse_movie_detail_json_extracts_rich_metadata() {
        let json = serde_json::json!({
            "info": {
                "name": "Inception",
                "plot": "Dream heist.",
                "duration": "02:28:00",
                "duration_secs": 8880,
                "genre": "Sci-Fi",
                "cast": "Leonardo DiCaprio",
                "director": "Christopher Nolan",
                "releasedate": "2010-07-16",
                "rating": "8.8",
                "country": "United States",
                "movie_image": "https://img.example/poster.jpg",
                "backdrop_path": ["https://img.example/backdrop.jpg"],
                "video": [
                    { "codec_name": "png", "height": 500 },
                    { "codec_name": "hevc", "height": 2160 }
                ],
                "audio": [
                    {
                        "codec_name": "ac3",
                        "channels": 6,
                        "channel_layout": "5.1(side)",
                        "tags": { "language": "eng" }
                    },
                    {
                        "codec_name": "aac",
                        "channels": 2,
                        "tags": { "language": "spa" }
                    }
                ],
                "subtitles": [
                    { "tags": { "language": "eng" } },
                    { "tags": { "language": "fre" } }
                ]
            },
            "movie_data": {
                "name": "Inception",
                "container_extension": "mkv"
            }
        });

        let detail = parse_movie_detail_json("55", &json);
        assert_eq!(detail.id, "55");
        assert_eq!(detail.name, "Inception");
        assert_eq!(detail.duration_secs, 8880);
        assert_eq!(detail.duration, "2 h 28 min");
        assert_eq!(detail.picture, "4K • HEVC");
        assert_eq!(detail.sound, "English • 5.1 • Dolby Digital");
        assert_eq!(detail.audio_language, "English");
        assert_eq!(detail.audio_languages, vec!["English", "Spanish"]);
        assert_eq!(detail.subtitles, vec!["English", "French"]);
        assert_eq!(detail.country, "United States");
        assert_eq!(detail.backdrop, "https://img.example/backdrop.jpg");
        assert_eq!(detail.release_date, "2010-07-16");
        assert_eq!(detail.year, "2010");
        assert_eq!(detail.ext, "mkv");

        // 1080p HD + clock_to_secs fallback when duration_secs omitted
        let json_1080 = serde_json::json!({
            "info": {
                "duration": "00:48:00",
                "video": { "codec_name": "h264", "height": 1080 }
            },
            "movie_data": {}
        });
        let d2 = parse_movie_detail_json("56", &json_1080);
        assert_eq!(d2.duration_secs, 2880);
        assert_eq!(d2.duration, "48 min");
        assert_eq!(d2.picture, "1080p HD • H.264");
        assert_eq!(d2.ext, "mp4");
    }

    #[test]
    fn parse_series_detail_json_handles_object_and_array_episodes() {
        let obj_json = serde_json::json!({
            "info": {
                "name": "Dark",
                "plot": "Time travel.",
                "releaseDate": "2017-12-01",
                "episode_run_time": 53,
                "cover": "https://img.example/dark.jpg",
                "backdrop_path": ["https://img.example/dark-bg.jpg"]
            },
            "episodes": {
                "1": [
                    {
                        "id": "101",
                        "episode_num": 1,
                        "title": "Secrets",
                        "container_extension": "mkv",
                        "info": {
                            "plot": "A boy vanishes.",
                            "duration": "00:51:00",
                            "movie_image": "https://img.example/ep1.jpg"
                        }
                    }
                ]
            }
        });
        let s1 = parse_series_detail_json("10", &obj_json);
        assert_eq!(s1.episode_run_time, 53);
        assert_eq!(s1.backdrop, "https://img.example/dark-bg.jpg");
        assert_eq!(s1.release_date, "2017-12-01");
        assert_eq!(s1.year, "2017");
        assert_eq!(s1.seasons.len(), 1);
        assert_eq!(s1.seasons[0].episodes[0].plot, "A boy vanishes.");
        assert_eq!(s1.seasons[0].episodes[0].duration_secs, 3060);
        assert_eq!(s1.seasons[0].episodes[0].duration, "51 min");
        assert_eq!(s1.seasons[0].episodes[0].image, "https://img.example/ep1.jpg");
        assert_eq!(s1.seasons[0].episodes[0].season, 1);

        // Flat array of episode objects
        let arr_json = serde_json::json!({
            "info": { "name": "Mini" },
            "episodes": [
                { "id": "201", "season": 2, "episode_num": 1, "title": "S2E1" },
                { "id": "202", "season": 1, "episode_num": 1, "title": "S1E1" }
            ]
        });
        let s2 = parse_series_detail_json("20", &arr_json);
        assert_eq!(s2.seasons.len(), 2);
        assert_eq!(s2.seasons[0].season, 1);
        assert_eq!(s2.seasons[0].episodes[0].id, "202");
        assert_eq!(s2.seasons[1].season, 2);
        assert_eq!(s2.seasons[1].episodes[0].id, "201");
    }

    #[test]
    fn decode_base64_safe_handles_plain_valid_and_invalid() {
        assert_eq!(decode_base64_safe("Hannity"), "Hannity");
        assert_eq!(decode_base64_safe("News"), "News");
        assert_eq!(decode_base64_safe("  V29ybGQgTmV3cw==  "), "World News");
        // Invalid UTF-8 bytes (0xFF, 0xFE, 0xFD) -> "/+79"
        assert_eq!(decode_base64_safe("//79"), "//79");
        // Control byte 0x01 in decoded string ("A\x01B" -> "QQFC")
        assert_eq!(decode_base64_safe("QQFC"), "QQFC");
        // Whitespace-only decoded ("   " -> "ICAg")
        assert_eq!(decode_base64_safe("ICAg"), "ICAg");
    }

    #[test]
    fn parse_short_epg_decodes_filters_dedups_and_sorts() {
        let body = r#"{
            "epg_listings": [
                {
                    "title": "TGF0ZSBTaG93",
                    "description": "TmlnaHRseSByZWNhcA==",
                    "start_timestamp": "1700007200",
                    "stop_timestamp": "1700010800"
                },
                {
                    "title": "Expired Show",
                    "description": "Old",
                    "start_timestamp": 1700000000,
                    "stop_timestamp": 1700003600
                },
                {
                    "title": "Hannity",
                    "description": "",
                    "start_timestamp": 1700003600
                },
                {
                    "title": "Duplicate Start",
                    "description": "Ignored",
                    "start_timestamp": "1700003600",
                    "stop_timestamp": "1700007200"
                },
                {
                    "title": "   ",
                    "description": "No title",
                    "start_timestamp": 1700010800,
                    "stop_timestamp": 1700014400
                }
            ]
        }"#;
        let progs = parse_short_epg(body, "src1", "cnn.us", 1700003600 * 1000);
        assert_eq!(progs.len(), 2);
        assert_eq!(progs[0].id, "short:src1:cnn.us:1700003600");
        assert_eq!(progs[0].channel_tvg_id, "cnn.us");
        assert_eq!(progs[0].title, "Hannity");
        assert_eq!(progs[0].start_utc_ms, 1700003600 * 1000);
        assert_eq!(progs[0].stop_utc_ms, 1700007200 * 1000);

        assert_eq!(progs[1].id, "short:src1:cnn.us:1700007200");
        assert_eq!(progs[1].title, "Late Show");
        assert_eq!(progs[1].description, "Nightly recap");
    }

    #[test]
    fn parse_simple_data_table_supports_utc_strings_and_window() {
        let body = r#"{
            "epg_listings": [
                {
                    "title": "V29ybGQgTmV3cw==",
                    "description": "Live coverage",
                    "start": "2026-12-03 12:00:00",
                    "end": "2026-12-03 13:00:00"
                },
                {
                    "title": "Outside Window",
                    "start": "2026-12-03 09:00:00",
                    "end": "2026-12-03 10:00:00"
                },
                {
                    "title": "Morning Briefing",
                    "start": "2026-12-03 11:00:00"
                }
            ]
        }"#;
        let from_ms = NaiveDateTime::parse_from_str("2026-12-03 10:30:00", "%Y-%m-%d %H:%M:%S")
            .unwrap()
            .and_utc()
            .timestamp_millis();
        let to_ms = NaiveDateTime::parse_from_str("2026-12-03 14:00:00", "%Y-%m-%d %H:%M:%S")
            .unwrap()
            .and_utc()
            .timestamp_millis();
        let progs = parse_simple_data_table(body, "src1", "bbc.uk", from_ms, to_ms);
        assert_eq!(progs.len(), 2);
        assert_eq!(progs[0].title, "Morning Briefing");
        assert_eq!(progs[0].stop_utc_ms - progs[0].start_utc_ms, 3600 * 1000);
        assert_eq!(progs[1].title, "World News");
        assert_eq!(progs[1].description, "Live coverage");
    }
}
