//! P4-15: opt-in movie and series details from TMDB (themoviedb.org).
//!
//! Nothing here runs unless the user turned it on and gave their own API key, because it sends
//! titles to a third party. Wrong details are worse than none, so a title is accepted only on an
//! exact normalized title plus a compatible year, or as the single exact hit when no year is
//! known; anything else leaves the provider's details as they are. Every lookup and verdict is
//! cached under a versioned key: a match for 30 days, no match for 7. A 429 pauses every request
//! for its Retry-After, and failures that may pass (offline, 5xx, 429) are never cached.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// Bumped when a cached payload or verdict would be read differently: rows under an older
/// version are simply never read again (Clear Cache removes them).
pub const CACHE_VERSION: &str = "v1";
pub const POSITIVE_TTL_MS: i64 = 30 * 24 * 3600 * 1000;
pub const NEGATIVE_TTL_MS: i64 = 7 * 24 * 3600 * 1000;
pub const ATTRIBUTION: &str = "This product uses the TMDB API but is not endorsed or certified by TMDB.";
const API_BASE: &str = "https://api.themoviedb.org/3";
const IMAGE_BASE: &str = "https://image.tmdb.org/t/p";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_BACKOFF_SEC: u64 = 10;
const MAX_BACKOFF_SEC: u64 = 600;
const MAX_CAST: usize = 12;
const MAX_PARALLEL: usize = 4;

/// The API and image bases. Debug builds may point both at a local mock with
/// `ECHOSTREAM_DEBUG_TMDB_BASE` (API under `/3`, images under `/t/p`), so tests never reach TMDB.
pub fn bases() -> (String, String) {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("ECHOSTREAM_DEBUG_TMDB_BASE") {
        let v = v.trim().trim_end_matches('/');
        if !v.is_empty() {
            return (format!("{v}/3"), format!("{v}/t/p"));
        }
    }
    (API_BASE.to_string(), IMAGE_BASE.to_string())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TmdbSettings {
    pub enabled: bool,
    /// TMDB's language for overviews, taglines and genres, e.g. "en-US".
    pub language: String,
}

impl Default for TmdbSettings {
    fn default() -> Self {
        Self { enabled: false, language: "en-US".into() }
    }
}

impl TmdbSettings {
    pub fn validated(mut self) -> Result<Self, String> {
        let l = self.language.trim().to_string();
        let ok = {
            let b = l.as_bytes();
            (b.len() == 2 && b.iter().all(u8::is_ascii_lowercase))
                || (b.len() == 5
                    && b[..2].iter().all(u8::is_ascii_lowercase)
                    && b[2] == b'-'
                    && b[3..].iter().all(u8::is_ascii_uppercase))
        };
        if !ok {
            return Err("The language must look like en-US or de".into());
        }
        self.language = l;
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyKind {
    /// A v3 API key: 32 hex digits, sent as `api_key`.
    V3,
    /// A v4 read access token (a JWT), sent as `Authorization: Bearer`.
    V4,
}

pub fn key_kind(key: &str) -> Option<KeyKind> {
    if key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(KeyKind::V3);
    }
    let jwt_char = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let parts: Vec<&str> = key.split('.').collect();
    if key.starts_with("eyJ")
        && (60..=2000).contains(&key.len())
        && parts.len() == 3
        && parts.iter().all(|p| !p.is_empty() && p.bytes().all(jwt_char))
    {
        return Some(KeyKind::V4);
    }
    None
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TmdbPerson {
    pub name: String,
    /// The character played, or the job ("Director", "Creator").
    pub role: String,
    pub profile_url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TmdbInfo {
    pub tmdb_id: i64,
    /// "movie" or "tv".
    pub media: String,
    pub title: String,
    pub original_title: String,
    pub overview: String,
    pub tagline: String,
    pub year: i32,
    pub release_date: String,
    pub runtime_min: i32,
    pub genres: Vec<String>,
    pub vote_average: f64,
    pub vote_count: i64,
    pub backdrop_url: String,
    pub poster_url: String,
    pub cast: Vec<TmdbPerson>,
    /// Directors of a movie, creators of a series.
    pub directors: Vec<TmdbPerson>,
    /// A series' production status, when TMDB gives a known one ("Ended", "Returning Series"…).
    pub status: String,
    pub page_url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TmdbError {
    NotFound,
    /// The key was refused (401) or isn't a TMDB key.
    Unauthorized,
    /// 429, or still within the pause it asked for: seconds left.
    RateLimited(u64),
    /// Offline, timed out or a server error: worth trying again later.
    Unavailable(String),
}

impl std::fmt::Display for TmdbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TmdbError::NotFound => write!(f, "not found"),
            TmdbError::Unauthorized => write!(f, "TMDB refused the API key"),
            TmdbError::RateLimited(s) => write!(f, "TMDB asked to slow down; lookups resume in {s} s"),
            TmdbError::Unavailable(e) => write!(f, "TMDB is unavailable: {e}"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Titles
// ---------------------------------------------------------------------------------------------

const QUALITY_TAGS: &[&str] = &[
    "4k", "uhd", "fhd", "hd", "sd", "hdr", "hdr10", "hevc", "h264", "h265", "x264", "x265", "480p",
    "720p", "1080p", "2160p", "multi", "multisub", "vostfr", "vf", "dubbed",
];
const SEASON_WORDS: &[&str] = &["season", "staffel", "temporada", "saison", "stagione", "sezon", "seizoen"];

static WRAPPED_PREFIX: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\s*[|¦│┃｜]\s*[A-Z0-9+]{2,5}\s*[|¦│┃｜]\s*").unwrap());
static BRACKETS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\[[^\]\[]*\]|\([^()]*\)|\{[^{}]*\}").unwrap());
/// "EN - ", "DE: ", "4K-EN | ": an upper-case tag (with a letter) and a separator.
static LANGUAGE_PREFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(?:[A-Z0-9+]{2,5}(?:-[A-Z0-9+]{2,6}){0,2}\s*[|¦│┃｜]\s*|[A-Z0-9+]{2,3}(?:-[A-Z0-9+]{2,6}){0,2}\s*(?:-|:)\s+)")
        .unwrap()
});
static BRACKETED_YEAR: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[(\[{]\s*((?:19|20)\d{2})\s*[)\]}]").unwrap());
static DATE_YEAR: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?:19|20)\d{2}").unwrap());

fn fold_char(c: char, out: &mut String) {
    let s = match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'ç' | 'ć' | 'č' => "c",
        'ď' | 'đ' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => "e",
        'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' | 'ı' => "i",
        'ñ' | 'ń' | 'ň' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => "o",
        'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' | 'ų' => "u",
        'ý' | 'ÿ' => "y",
        'ś' | 'š' | 'ş' => "s",
        'ź' | 'ż' | 'ž' => "z",
        'ł' => "l",
        'ř' => "r",
        'ť' | 'ţ' => "t",
        'ß' => "ss",
        'æ' => "ae",
        'œ' => "oe",
        _ => {
            out.push(c);
            return;
        }
    };
    out.push_str(s);
}

fn is_year(t: &str) -> Option<i32> {
    let n: i32 = t.parse().ok()?;
    (t.len() == 4 && (1900..=2099).contains(&n)).then_some(n)
}

/// A title as words, without its release tags: brackets, a language prefix, quality markers, a
/// season marker and a trailing year. `fold` lower-cases, folds accents and splits on anything
/// but letters and digits (the comparison form); without it the words keep the provider's
/// spelling (the search query, which TMDB folds by its own rules).
/// Returns (words with a trailing year kept, words without it, that year).
fn title_words(raw: &str, fold: bool) -> (Vec<String>, Vec<String>, Option<i32>) {
    let s = WRAPPED_PREFIX.replace(raw, "");
    let s = BRACKETS.replace_all(&s, " ");
    let s = s.trim_start();
    // Only a tag with a letter: "24: Live Another Day" keeps its 24.
    let s = match LANGUAGE_PREFIX.find(s) {
        Some(m) if m.as_str().bytes().any(|b| b.is_ascii_uppercase()) => &s[m.end()..],
        _ => s,
    };
    let mut words: Vec<String> = if fold {
        let mut f = String::with_capacity(s.len());
        for c in s.chars().flat_map(char::to_lowercase) {
            match c {
                '\'' | '’' | '`' => {}
                '&' => f.push_str(" and "),
                _ => fold_char(c, &mut f),
            }
        }
        f.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
    } else {
        s.split_whitespace().map(String::from).collect()
    };
    let plain = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    words.retain(|w| !QUALITY_TAGS.contains(&plain(w).as_str()));
    // "Name S02", "Name Season 2"
    if let Some(last) = words.last().map(|w| plain(w)) {
        let b = last.as_bytes();
        if b.len() >= 2 && b.len() <= 3 && b[0] == b's' && b[1..].iter().all(u8::is_ascii_digit) && words.len() > 1 {
            words.pop();
        } else if words.len() > 2
            && last.bytes().all(|c| c.is_ascii_digit())
            && SEASON_WORDS.contains(&plain(&words[words.len() - 2]).as_str())
        {
            words.truncate(words.len() - 2);
        }
    }
    let exact = words.clone();
    let year = words.last().and_then(|w| is_year(&plain(w)));
    if year.is_some() && words.len() > 1 {
        words.pop();
        return (exact, words, year);
    }
    (exact, words, None)
}

/// The comparison form of a title, with a trailing year kept ("blade runner 2049").
pub fn exact_key(raw: &str) -> String {
    title_words(raw, true).0.join(" ")
}

/// The comparison form without a trailing year tag ("the matrix 1999" → "the matrix").
pub fn base_key(raw: &str) -> String {
    title_words(raw, true).1.join(" ")
}

/// What to search TMDB for: the tags removed, the spelling kept.
pub fn search_query(raw: &str) -> String {
    title_words(raw, false).1.join(" ")
}

/// A release year: from a date, else from a "(2010)" tag, else a trailing year in the title.
pub fn release_year(date: &str, raw_title: &str) -> Option<i32> {
    if let Some(m) = DATE_YEAR.find(date) {
        return m.as_str().parse().ok();
    }
    if let Some(c) = BRACKETED_YEAR.captures(raw_title) {
        return c[1].parse().ok();
    }
    title_words(raw_title, true).2
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub id: i64,
    pub title: String,
    pub original_title: String,
    pub year: Option<i32>,
}

pub fn candidates(results: &Value, tv: bool) -> Vec<Candidate> {
    let (t, o, d) = if tv { ("name", "original_name", "first_air_date") } else { ("title", "original_title", "release_date") };
    results
        .get("results")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    Some(Candidate {
                        id: r.get("id")?.as_i64()?,
                        title: str_of(r, t),
                        original_title: str_of(r, o),
                        year: release_year(&str_of(r, d), ""),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The provider title's comparison keys: the whole title, and the title without a trailing year
/// together with that year ("Blade Runner 2049" → "blade runner", 2049).
fn provider_keys(titles: &[&str]) -> Vec<(String, Option<i32>)> {
    let mut keys: Vec<(String, Option<i32>)> = Vec::new();
    for t in titles {
        let (exact, base, year) = title_words(t, true);
        for k in [(exact.join(" "), None), (base.join(" "), year)] {
            if !k.0.is_empty() && !keys.contains(&k) {
                keys.push(k);
            }
        }
    }
    keys
}

/// A title matches when its comparison form equals a provider key; a key that lost a trailing
/// year counts only if that year fits the candidate's, so "Blade Runner 2049" never claims
/// "Blade Runner" (1982).
fn titles_match(keys: &[(String, Option<i32>)], title: &str, original: &str, year: Option<i32>) -> bool {
    [title, original].iter().any(|t| {
        let k = exact_key(t);
        !k.is_empty()
            && keys.iter().any(|(key, stripped)| {
                *key == k
                    && match (stripped, year) {
                        (Some(a), Some(b)) => (a - b).abs() <= 1,
                        _ => true,
                    }
            })
    })
}

/// How well a release year supports a candidate: 0 the same year, 1 a year apart, 2 a series that
/// premiered before the provider's year (portals give the latest season's year).
fn year_tier(provider: i32, candidate: Option<i32>, tv: bool) -> Option<u8> {
    let c = candidate?;
    if c == provider {
        Some(0)
    } else if (c - provider).abs() == 1 {
        Some(1)
    } else if tv && c < provider {
        Some(2)
    } else {
        None
    }
}

/// The one confident match, if there is one. With a year, the best year tier must hold exactly
/// one exact-title result (a tie is ambiguous: popularity can't tell two namesakes apart);
/// without a year, exactly one result may have the exact title.
pub fn pick_match(cands: &[Candidate], provider_titles: &[&str], year: Option<i32>, tv: bool) -> Option<i64> {
    let keys = provider_keys(provider_titles);
    let exact: Vec<&Candidate> = cands.iter().filter(|c| titles_match(&keys, &c.title, &c.original_title, c.year)).collect();
    match year {
        None => (exact.len() == 1).then(|| exact[0].id),
        Some(y) => {
            let best = exact.iter().filter_map(|c| year_tier(y, c.year, tv)).min()?;
            let top: Vec<&&Candidate> = exact.iter().filter(|c| year_tier(y, c.year, tv) == Some(best)).collect();
            (top.len() == 1).then(|| top[0].id)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IdVerdict {
    /// The title matches, or the years agree.
    Corroborated,
    /// Both years are known and disagree: a stale or wrong id from the provider.
    Contradicted,
    /// The title differs and a year is missing: the id is kept (TMDB titles are localized).
    Inconclusive,
}

/// Weighs the details a provider-given TMDB id returned against the provider's own title and year.
pub fn assess_provider_id(info: &TmdbInfo, provider_titles: &[&str], provider_year: Option<i32>, tv: bool) -> IdVerdict {
    let keys = provider_keys(provider_titles);
    if titles_match(&keys, &info.title, &info.original_title, (info.year > 0).then_some(info.year)) {
        return IdVerdict::Corroborated;
    }
    match (provider_year, (info.year > 0).then_some(info.year)) {
        (Some(p), Some(_)) if year_tier(p, Some(info.year), tv).is_some() => IdVerdict::Corroborated,
        (Some(_), Some(_)) => IdVerdict::Contradicted,
        _ => IdVerdict::Inconclusive,
    }
}

// ---------------------------------------------------------------------------------------------
// Details
// ---------------------------------------------------------------------------------------------

fn str_of(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string()
}

/// An image URL from a TMDB path ("/abc.jpg"); anything else is dropped.
fn image(base: &str, size: &str, path: &str) -> String {
    let ok = path.len() > 1
        && path.len() < 200
        && path.starts_with('/')
        && path[1..].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-');
    if ok {
        format!("{base}/{size}{path}")
    } else {
        String::new()
    }
}

const KNOWN_STATUS: &[&str] = &["Returning Series", "Ended", "Canceled", "In Production", "Planned", "Pilot"];

pub fn parse_details(v: &Value, tv: bool, images: &str) -> TmdbInfo {
    let (t, o, d) = if tv { ("name", "original_name", "first_air_date") } else { ("title", "original_title", "release_date") };
    let id = v.get("id").and_then(Value::as_i64).unwrap_or(0);
    let release_date = str_of(v, d);
    let person = |p: &Value, role: String| TmdbPerson {
        name: str_of(p, "name"),
        role,
        profile_url: image(images, "w185", &str_of(p, "profile_path")),
    };
    let mut cast: Vec<TmdbPerson> = Vec::new();
    let aggregate = v.pointer("/aggregate_credits/cast").and_then(Value::as_array).filter(|a| tv && !a.is_empty());
    if let Some(a) = aggregate {
        for p in a.iter().take(MAX_CAST) {
            let role = p.pointer("/roles/0/character").and_then(Value::as_str).unwrap_or("").to_string();
            cast.push(person(p, role));
        }
    } else if let Some(a) = v.pointer("/credits/cast").and_then(Value::as_array) {
        let mut a: Vec<&Value> = a.iter().collect();
        a.sort_by_key(|p| p.get("order").and_then(Value::as_i64).unwrap_or(i64::MAX));
        for p in a.into_iter().take(MAX_CAST) {
            cast.push(person(p, str_of(p, "character")));
        }
    }
    cast.retain(|p| !p.name.is_empty());
    let mut directors: Vec<TmdbPerson> = Vec::new();
    if tv {
        for p in v.get("created_by").and_then(Value::as_array).into_iter().flatten() {
            directors.push(person(p, "Creator".into()));
        }
    } else {
        for p in v.pointer("/credits/crew").and_then(Value::as_array).into_iter().flatten() {
            if p.get("job").and_then(Value::as_str) == Some("Director") {
                directors.push(person(p, "Director".into()));
            }
        }
    }
    directors.retain(|p| !p.name.is_empty());
    directors.dedup_by(|a, b| a.name == b.name);
    let runtime_min = if tv {
        v.pointer("/episode_run_time/0").and_then(Value::as_i64).unwrap_or(0)
    } else {
        v.get("runtime").and_then(Value::as_i64).unwrap_or(0)
    } as i32;
    let status = str_of(v, "status");
    TmdbInfo {
        tmdb_id: id,
        media: if tv { "tv" } else { "movie" }.into(),
        title: str_of(v, t),
        original_title: str_of(v, o),
        overview: str_of(v, "overview"),
        tagline: str_of(v, "tagline"),
        year: release_year(&release_date, "").unwrap_or(0),
        release_date,
        runtime_min,
        genres: v
            .get("genres")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|g| str_of(g, "name")).filter(|n| !n.is_empty()).collect())
            .unwrap_or_default(),
        vote_average: v.get("vote_average").and_then(Value::as_f64).unwrap_or(0.0),
        vote_count: v.get("vote_count").and_then(Value::as_i64).unwrap_or(0),
        backdrop_url: image(images, "w1280", &str_of(v, "backdrop_path")),
        poster_url: image(images, "w500", &str_of(v, "poster_path")),
        cast,
        directors,
        status: if tv && KNOWN_STATUS.contains(&status.as_str()) { status } else { String::new() },
        page_url: if id > 0 { format!("https://www.themoviedb.org/{}/{id}", if tv { "tv" } else { "movie" }) } else { String::new() },
    }
}

// ---------------------------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------------------------

pub struct TmdbClient {
    http: reqwest::Client,
    api: String,
    images: String,
    /// While in the future, no request is sent (429's Retry-After).
    backoff_until_ms: AtomicI64,
    gate: tokio::sync::Semaphore,
}

impl Default for TmdbClient {
    fn default() -> Self {
        Self::new()
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Retry-After in seconds (the HTTP-date form falls back to the default).
pub fn retry_after_sec(v: Option<&str>) -> u64 {
    v.and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(DEFAULT_BACKOFF_SEC).clamp(1, MAX_BACKOFF_SEC)
}

/// A failed request in words, never with its URL (a v3 key travels in the query).
fn short_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "could not connect".into()
    } else if e.is_decode() || e.is_body() {
        "unreadable answer".into()
    } else {
        "request failed".into()
    }
}

impl TmdbClient {
    pub fn new() -> Self {
        let (api, images) = bases();
        Self::with_bases(api, images)
    }

    pub fn with_bases(api: String, images: String) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .user_agent("EchoStreamTV")
            .build()
            .unwrap_or_default();
        Self { http, api, images, backoff_until_ms: AtomicI64::new(0), gate: tokio::sync::Semaphore::new(MAX_PARALLEL) }
    }

    pub fn images(&self) -> &str {
        &self.images
    }

    /// Seconds left of a 429 pause (0 when none).
    pub fn backoff_remaining_sec(&self) -> u64 {
        let left = self.backoff_until_ms.load(Ordering::Relaxed) - now_ms();
        if left > 0 {
            (left as u64).div_ceil(1000)
        } else {
            0
        }
    }

    async fn get(&self, key: &str, path: &str, query: &[(&str, &str)]) -> Result<Value, TmdbError> {
        let kind = key_kind(key).ok_or(TmdbError::Unauthorized)?;
        let check = || match self.backoff_remaining_sec() {
            0 => Ok(()),
            s => Err(TmdbError::RateLimited(s)),
        };
        check()?;
        let _permit = self.gate.acquire().await.map_err(|_| TmdbError::Unavailable("closing".into()))?;
        check()?;
        let mut req = self.http.get(format!("{}{path}", self.api)).query(query);
        req = match kind {
            KeyKind::V3 => req.query(&[("api_key", key)]),
            KeyKind::V4 => req.bearer_auth(key),
        };
        let resp = req.send().await.map_err(|e| TmdbError::Unavailable(short_error(&e)))?;
        let status = resp.status().as_u16();
        match status {
            200..=299 => resp.json::<Value>().await.map_err(|e| TmdbError::Unavailable(short_error(&e))),
            401 => Err(TmdbError::Unauthorized),
            404 => Err(TmdbError::NotFound),
            429 => {
                let secs = retry_after_sec(resp.headers().get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()));
                let until = now_ms() + secs as i64 * 1000;
                self.backoff_until_ms.fetch_max(until, Ordering::Relaxed);
                Err(TmdbError::RateLimited(secs))
            }
            s => Err(TmdbError::Unavailable(format!("HTTP {s}"))),
        }
    }

    /// Checks a key against `/configuration`.
    pub async fn check_key(&self, key: &str) -> Result<(), TmdbError> {
        self.get(key, "/configuration", &[]).await.map(|_| ())
    }

    pub async fn search(&self, key: &str, tv: bool, query: &str, lang: &str) -> Result<Vec<Candidate>, TmdbError> {
        let path = if tv { "/search/tv" } else { "/search/movie" };
        let v = self.get(key, path, &[("query", query), ("language", lang), ("include_adult", "false"), ("page", "1")]).await?;
        Ok(candidates(&v, tv))
    }

    pub async fn details(&self, key: &str, tv: bool, id: i64, lang: &str) -> Result<TmdbInfo, TmdbError> {
        let (path, append) = if tv { (format!("/tv/{id}"), "credits,aggregate_credits") } else { (format!("/movie/{id}"), "credits") };
        let v = self.get(key, &path, &[("language", lang), ("append_to_response", append)]).await?;
        Ok(parse_details(&v, tv, &self.images))
    }
}

// ---------------------------------------------------------------------------------------------
// Lookups
// ---------------------------------------------------------------------------------------------

/// Where verdicts and payloads are kept (the `tmdb_metadata` table). Calls are blocking.
pub trait MetaCache: Send + Sync {
    /// A fresh row: (matched, payload). Positive rows live 30 days, negative 7.
    fn get(&self, key: &str) -> Option<(bool, String)>;
    fn put(&self, key: &str, ok: bool, payload: &str);
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EnrichRequest {
    /// "movie" or "series".
    pub kind: String,
    /// The provider's title for the item (the detail's name).
    pub title: String,
    /// Another provider title (the list's), tried after `title`.
    pub original_title: String,
    pub year: Option<i32>,
    /// A TMDB id the provider gave (Xtream `tmdb_id`), if any.
    pub tmdb_id: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrichOutcome {
    pub info: Option<TmdbInfo>,
    /// Answered from the cache, without a request.
    pub from_cache: bool,
    /// Why there is no info ("" when there is).
    pub note: String,
    /// Requests sent for this lookup.
    pub requests: u32,
    pub ms: u64,
}

async fn cache_get<C: MetaCache + 'static>(cache: &Arc<C>, key: String) -> Option<(bool, String)> {
    let c = Arc::clone(cache);
    tokio::task::spawn_blocking(move || c.get(&key)).await.ok().flatten()
}

async fn cache_put<C: MetaCache + 'static>(cache: &Arc<C>, key: String, ok: bool, payload: String) {
    let c = Arc::clone(cache);
    let _ = tokio::task::spawn_blocking(move || c.put(&key, ok, &payload)).await;
}

struct Lookup<'a, C: MetaCache + 'static> {
    cache: &'a Arc<C>,
    client: &'a TmdbClient,
    key: &'a str,
    lang: &'a str,
    tv: bool,
    media: &'static str,
    requests: u32,
}

impl<C: MetaCache + 'static> Lookup<'_, C> {
    /// Counts a request about to be sent; during a 429 pause none is sent, so none is counted.
    fn count_request(&mut self) -> Result<(), TmdbError> {
        match self.client.backoff_remaining_sec() {
            0 => {
                self.requests += 1;
                Ok(())
            }
            s => Err(TmdbError::RateLimited(s)),
        }
    }

    async fn details(&mut self, id: i64) -> Result<(TmdbInfo, bool), TmdbError> {
        let ck = format!("{CACHE_VERSION}|{}|id:{id}|{}", self.media, self.lang);
        if let Some((true, payload)) = cache_get(self.cache, ck.clone()).await {
            if let Ok(info) = serde_json::from_str::<TmdbInfo>(&payload) {
                return Ok((info, true));
            }
        }
        self.count_request()?;
        let info = self.client.details(self.key, self.tv, id, self.lang).await?;
        cache_put(self.cache, ck, true, serde_json::to_string(&info).unwrap_or_default()).await;
        Ok((info, false))
    }

    /// The search verdict for one query: Some(id), or None for no confident match.
    async fn search(&mut self, query: &str, titles: &[&str], year: Option<i32>) -> Result<(Option<i64>, bool), TmdbError> {
        let ck = format!(
            "{CACHE_VERSION}|{}|q:{}|y:{}|{}",
            self.media,
            query.to_lowercase(),
            year.map(|y| y.to_string()).unwrap_or_default(),
            self.lang
        );
        match cache_get(self.cache, ck.clone()).await {
            Some((true, p)) => {
                if let Ok(id) = p.parse::<i64>() {
                    return Ok((Some(id), true));
                }
            }
            Some((false, _)) => return Ok((None, true)),
            None => {}
        }
        self.count_request()?;
        let cands = self.client.search(self.key, self.tv, query, self.lang).await?;
        let id = pick_match(&cands, titles, year, self.tv);
        match id {
            Some(id) => cache_put(self.cache, ck, true, id.to_string()).await,
            None => cache_put(self.cache, ck, false, String::new()).await,
        }
        Ok((id, false))
    }
}

/// Finds the TMDB details of a provider's movie or series: the provider's TMDB id first (kept
/// unless the years contradict it; a 404 marks it dead), then a title search. Failures that may
/// pass are returned as a note and never cached.
pub async fn enrich<C: MetaCache + 'static>(
    cache: &Arc<C>,
    client: &TmdbClient,
    key: &str,
    lang: &str,
    req: &EnrichRequest,
) -> EnrichOutcome {
    let started = Instant::now();
    let tv = req.kind == "series";
    let mut l = Lookup { cache, client, key, lang, tv, media: if tv { "tv" } else { "movie" }, requests: 0 };
    let titles: Vec<&str> = [req.title.as_str(), req.original_title.as_str()].into_iter().filter(|t| !t.trim().is_empty()).collect();
    let year = req.year.filter(|y| (1900..=2099).contains(y));
    let result = async {
        let mut all_cached = true;
        let hint = req.tmdb_id.trim().parse::<i64>().ok().filter(|id| *id > 0);
        if let Some(id) = hint {
            let bad = format!("{CACHE_VERSION}|{}|bad:{id}", l.media);
            if cache_get(cache, bad.clone()).await.is_none() {
                match l.details(id).await {
                    Ok((info, cached)) => {
                        all_cached &= cached;
                        if assess_provider_id(&info, &titles, year, tv) != IdVerdict::Contradicted {
                            return Ok((Some(info), all_cached));
                        }
                    }
                    Err(TmdbError::NotFound) => {
                        all_cached = false;
                        cache_put(cache, bad, false, String::new()).await;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let mut queries: Vec<String> = Vec::new();
        for t in &titles {
            let q = search_query(t);
            if !q.is_empty() && !queries.iter().any(|x| x.to_lowercase() == q.to_lowercase()) {
                queries.push(q);
            }
        }
        for q in queries {
            let (id, cached) = l.search(&q, &titles, year).await?;
            all_cached &= cached;
            if let Some(id) = id {
                let (info, cached) = l.details(id).await?;
                return Ok((Some(info), all_cached && cached));
            }
        }
        Ok((None, all_cached))
    }
    .await;
    let ms = started.elapsed().as_millis() as u64;
    match result {
        Ok((Some(info), from_cache)) => EnrichOutcome { info: Some(info), from_cache, note: String::new(), requests: l.requests, ms },
        Ok((None, from_cache)) => EnrichOutcome { info: None, from_cache, note: "No confident TMDB match".into(), requests: l.requests, ms },
        Err(e) => EnrichOutcome { info: None, from_cache: false, note: e.to_string(), requests: l.requests, ms },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::io::{Read, Write};

    #[test]
    fn titles_lose_their_release_tags() {
        assert_eq!(base_key("EN - The Matrix (1999) 4K"), "the matrix");
        assert_eq!(base_key("|DE| Das Boot [Director's Cut]"), "das boot");
        assert_eq!(base_key("Amélie 2001"), "amelie");
        assert_eq!(exact_key("Blade Runner 2049"), "blade runner 2049");
        assert_eq!(base_key("Blade Runner 2049"), "blade runner");
        assert_eq!(base_key("2012"), "2012", "a year can be the whole title");
        assert_eq!(base_key("The Boys S05"), "the boys");
        assert_eq!(base_key("Dark Staffel 2"), "dark");
        assert_eq!(base_key("Tom & Jerry"), "tom and jerry");
        assert_eq!(base_key("It Follows"), "it follows", "a short word is not a language prefix");
        assert_eq!(base_key("24: Live Another Day"), "24 live another day", "a number is not a language tag");
        assert_eq!(search_query("EN - Amélie (2001) 1080p"), "Amélie", "the query keeps the spelling");
        assert_eq!(release_year("", "Dune (2021) HDR"), Some(2021));
        assert_eq!(release_year("2010-07-16", "x"), Some(2010));
        assert_eq!(release_year("", "Plain Title"), None);
    }

    fn cand(id: i64, title: &str, year: Option<i32>) -> Candidate {
        Candidate { id, title: title.into(), original_title: String::new(), year }
    }

    #[test]
    fn only_a_confident_match_is_taken() {
        let br = [cand(1, "Blade Runner", Some(1982)), cand(2, "Blade Runner 2049", Some(2017))];
        assert_eq!(pick_match(&br, &["Blade Runner 2049"], Some(2017), false), Some(2));
        assert_eq!(pick_match(&br, &["Blade Runner (1982)"], Some(1982), false), Some(1));
        assert_eq!(pick_match(&br, &["Blade Runner"], None, false), Some(1), "one exact title, no year needed");
        assert_eq!(pick_match(&br, &["Blade Runner"], Some(1990), false), None, "years too far apart");
        assert_eq!(pick_match(&br, &["The Blade Runner 1982"], None, false), None, "different words");
        assert_eq!(pick_match(&br, &["Blade Runner 1982"], None, false), Some(1), "a trailing year tag that fits");
        let twins = [cand(1, "Heat", Some(1995)), cand(2, "Heat", Some(1995)), cand(3, "Heat", Some(1986))];
        assert_eq!(pick_match(&twins, &["Heat"], Some(1995), false), None, "a tie stays unmatched");
        assert_eq!(pick_match(&twins, &["Heat"], Some(1986), false), Some(3));
        assert_eq!(pick_match(&twins, &["Heat"], None, false), None, "several hits without a year");
        let near = [cand(1, "Dune", Some(2021)), cand(2, "Dune", Some(1984))];
        assert_eq!(pick_match(&near, &["Dune"], Some(2022), false), Some(1), "a year apart");
        let shows = [cand(7, "Dark", Some(2017)), cand(8, "Dark", Some(2020))];
        assert_eq!(pick_match(&shows, &["Dark"], Some(2020), true), Some(8), "the exact year beats an earlier premiere");
        assert_eq!(pick_match(&shows[..1], &["Dark S03"], Some(2020), true), Some(7), "a series premiered before");
        assert_eq!(pick_match(&shows[..1], &["Dark"], Some(2020), false), None, "movies get no such tolerance");
        let orig = [Candidate { id: 9, title: "The Lives of Others".into(), original_title: "Das Leben der Anderen".into(), year: Some(2006) }];
        assert_eq!(pick_match(&orig, &["Das Leben der Anderen"], Some(2006), false), Some(9));
    }

    #[test]
    fn a_provider_id_is_kept_unless_the_years_disagree() {
        let info = TmdbInfo { title: "Blade Runner".into(), year: 1982, ..Default::default() };
        assert_eq!(assess_provider_id(&info, &["Blade Runner 2049"], Some(2017), false), IdVerdict::Contradicted);
        assert_eq!(assess_provider_id(&info, &["Blade Runner"], Some(2017), false), IdVerdict::Corroborated, "the title matches");
        assert_eq!(assess_provider_id(&info, &["Bladerunner"], Some(1983), false), IdVerdict::Corroborated, "the years agree");
        assert_eq!(assess_provider_id(&info, &["Bladerunner"], None, false), IdVerdict::Inconclusive);
    }

    #[test]
    fn keys_and_settings_are_checked() {
        assert_eq!(key_kind("0123456789abcdef0123456789ABCDEF"), Some(KeyKind::V3));
        assert_eq!(key_kind("0123456789abcdef"), None);
        let jwt = format!("eyJhbGciOiJIUzI1NiJ9.{}.sig_nature-1", "a".repeat(60));
        assert_eq!(key_kind(&jwt), Some(KeyKind::V4));
        assert_eq!(key_kind("eyJ.bad key.x"), None);
        assert!(TmdbSettings { enabled: true, language: "de-DE".into() }.validated().is_ok());
        assert!(TmdbSettings { enabled: true, language: "fr".into() }.validated().is_ok());
        assert!(TmdbSettings { enabled: true, language: "de_DE".into() }.validated().is_err());
        assert_eq!(retry_after_sec(Some("3")), 3);
        assert_eq!(retry_after_sec(Some("Wed, 21 Oct 2026 07:28:00 GMT")), DEFAULT_BACKOFF_SEC);
        assert_eq!(retry_after_sec(Some("99999")), MAX_BACKOFF_SEC);
    }

    #[test]
    fn details_keep_cast_directors_and_safe_images_only() {
        let v = serde_json::json!({
            "id": 603, "title": "The Matrix", "original_title": "The Matrix", "release_date": "1999-03-30",
            "runtime": 136, "tagline": "Welcome to the Real World.", "overview": "A hacker learns.",
            "genres": [{"name": "Action"}, {"name": "Science Fiction"}], "vote_average": 8.2, "vote_count": 25000,
            "backdrop_path": "/bd.jpg", "poster_path": "javascript:alert(1)",
            "credits": {
                "cast": [{"name": "Carrie-Anne Moss", "character": "Trinity", "order": 2, "profile_path": "/c.jpg"},
                         {"name": "Keanu Reeves", "character": "Neo", "order": 0, "profile_path": "/k.jpg"}],
                "crew": [{"name": "Lana Wachowski", "job": "Director"}, {"name": "Someone", "job": "Editor"}]
            }
        });
        let i = parse_details(&v, false, "http://img");
        assert_eq!((i.year, i.runtime_min, i.genres.len()), (1999, 136, 2));
        assert_eq!(i.backdrop_url, "http://img/w1280/bd.jpg");
        assert_eq!(i.poster_url, "", "not a TMDB image path");
        assert_eq!(i.cast[0].name, "Keanu Reeves", "billing order");
        assert_eq!(i.cast[0].profile_url, "http://img/w185/k.jpg");
        assert_eq!(i.directors.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["Lana Wachowski"]);
        assert_eq!(i.page_url, "https://www.themoviedb.org/movie/603");
        let s = serde_json::json!({
            "id": 70523, "name": "Dark", "first_air_date": "2017-12-01", "episode_run_time": [60], "status": "Ended",
            "created_by": [{"name": "Baran bo Odar"}],
            "credits": {"cast": [{"name": "Latest Only"}]},
            "aggregate_credits": {"cast": [{"name": "Louis Hofmann", "roles": [{"character": "Jonas"}]}]}
        });
        let s = parse_details(&s, true, "http://img");
        assert_eq!((s.year, s.runtime_min, s.status.as_str()), (2017, 60, "Ended"));
        assert_eq!((s.cast[0].name.as_str(), s.cast[0].role.as_str()), ("Louis Hofmann", "Jonas"), "the whole run's cast");
        assert_eq!(s.directors[0].role, "Creator");
    }

    #[derive(Default)]
    struct MemCache(Mutex<HashMap<String, (bool, String)>>);
    impl MetaCache for MemCache {
        fn get(&self, key: &str) -> Option<(bool, String)> {
            self.0.lock().get(key).cloned()
        }
        fn put(&self, key: &str, ok: bool, payload: &str) {
            self.0.lock().insert(key.into(), (ok, payload.into()));
        }
    }

    /// A one-thread HTTP stub: answers by path, and records each request's path and query.
    fn stub(routes: Vec<(&'static str, u16, &'static str, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = Arc::clone(&seen);
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let target = head.split_whitespace().nth(1).unwrap_or("").to_string();
                seen2.lock().push(target.clone());
                let path = target.split('?').next().unwrap_or("");
                let (code, extra, body) = routes
                    .iter()
                    .find(|r| r.0 == path)
                    .map(|r| (r.1, r.2, r.3.clone()))
                    .unwrap_or((404, "", "{}".into()));
                let _ = write!(
                    s,
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (addr, seen)
    }

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn a_miss_searches_then_the_cache_answers() {
        let search = serde_json::json!({"results": [
            {"id": 11, "title": "Mock Movie", "release_date": "2019-05-01"},
            {"id": 12, "title": "Mock Movie Returns", "release_date": "2021-01-01"}]})
        .to_string();
        let details = serde_json::json!({"id": 11, "title": "Mock Movie", "release_date": "2019-05-01",
            "backdrop_path": "/b.jpg", "credits": {"cast": [{"name": "A Lead", "character": "Hero"}]}})
        .to_string();
        let (base, seen) = stub(vec![("/3/search/movie", 200, "", search), ("/3/movie/11", 200, "", details), ("/3/movie/404", 404, "", "{}".into())]);
        let client = TmdbClient::with_bases(format!("{base}/3"), format!("{base}/t/p"));
        let cache = Arc::new(MemCache::default());
        let req = EnrichRequest { kind: "movie".into(), title: "Mock Movie".into(), original_title: "EN - Mock Movie (2019)".into(), year: Some(2019), tmdb_id: String::new() };
        let a = enrich(&cache, &client, KEY, "en-US", &req).await;
        let info = a.info.clone().expect("matched");
        assert_eq!((info.tmdb_id, a.requests, a.from_cache), (11, 2, false));
        assert_eq!(info.backdrop_url, format!("{base}/t/p/w1280/b.jpg"));
        assert_eq!(info.cast[0].name, "A Lead");
        let q = seen.lock()[0].clone();
        assert!(q.contains("query=Mock+Movie") && q.contains("api_key=") && q.contains("language=en-US"), "{q}");
        let b = enrich(&cache, &client, KEY, "en-US", &req).await;
        assert_eq!((b.info.map(|i| i.tmdb_id), b.requests, b.from_cache), (Some(11), 0, true));
        assert_eq!(seen.lock().len(), 2, "a hit sends nothing");

        // A dead provider id is marked once, then the search takes over.
        let dead = EnrichRequest { tmdb_id: "404".into(), ..req.clone() };
        let c = enrich(&cache, &client, KEY, "en-US", &dead).await;
        assert_eq!((c.info.map(|i| i.tmdb_id), c.requests), (Some(11), 1));
        let d = enrich(&cache, &client, KEY, "en-US", &dead).await;
        assert_eq!((d.requests, seen.lock().iter().filter(|p| p.starts_with("/3/movie/404")).count()), (0, 1));

        // No confident match is remembered too.
        let none = EnrichRequest { title: "Unknown Film".into(), original_title: String::new(), ..req };
        let e = enrich(&cache, &client, KEY, "en-US", &none).await;
        assert_eq!((e.info.is_none(), e.note.as_str(), e.requests), (true, "No confident TMDB match", 1));
        let f = enrich(&cache, &client, KEY, "en-US", &none).await;
        assert_eq!((f.requests, f.from_cache), (0, true));
    }

    #[tokio::test]
    async fn a_429_pauses_every_request_and_is_not_cached() {
        let (base, seen) = stub(vec![("/3/search/tv", 429, "Retry-After: 2\r\n", "{}".into())]);
        let client = TmdbClient::with_bases(format!("{base}/3"), format!("{base}/t/p"));
        let cache = Arc::new(MemCache::default());
        let req = EnrichRequest { kind: "series".into(), title: "Dark".into(), year: Some(2017), ..Default::default() };
        let a = enrich(&cache, &client, KEY, "en-US", &req).await;
        assert!(a.info.is_none() && a.note.contains("slow down") && a.requests == 1, "{a:?}");
        assert!((1..=2).contains(&client.backoff_remaining_sec()));
        let b = enrich(&cache, &client, KEY, "en-US", &req).await;
        assert!(b.note.contains("slow down") && b.requests == 0, "{b:?}");
        assert_eq!(seen.lock().len(), 1, "nothing is sent during the pause");
        assert!(cache.0.lock().is_empty(), "a 429 is not a verdict");
        assert_eq!(client.check_key("not a key").await, Err(TmdbError::Unauthorized));
    }
}
