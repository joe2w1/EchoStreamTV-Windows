//! Search normalization, ranking, FTS5 query building, and EPG programme sorting/formatting.
//!
//! Ports canonical `LiveSearch.kt`, `ProgrammeSearch.kt`, and `GuideShift.kt` logic into pure
//! zero-extra-dependency Rust (using only `std` and existing `chrono`).

use chrono::{DateTime, Local};

/// Default per-category result limit matching canonical `LiveSearch.LIMIT` / `ProgrammeSearch.LIMIT`.
pub const SEARCH_LIMIT: usize = 40;

/// Fold Unicode combining diacritical marks and precomposed Latin accented characters to base
/// ASCII equivalents, lowercasing every character.
pub fn fold_accents_and_lower(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        for lc in ch.to_lowercase() {
            if is_combining_mark(lc) {
                continue;
            }
            if let Some(mapped) = fold_latin_char(lc) {
                out.push_str(mapped);
            } else {
                out.push(lc);
            }
        }
    }
    out
}

#[inline]
fn is_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

#[inline]
fn fold_latin_char(c: char) -> Option<&'static str> {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'ǎ' => Some("a"),
        'æ' => Some("ae"),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => Some("c"),
        'ď' | 'đ' | 'ð' => Some("d"),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => Some("e"),
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => Some("g"),
        'ĥ' | 'ħ' => Some("h"),
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'ǐ' => Some("i"),
        'ĳ' => Some("ij"),
        'ĵ' => Some("j"),
        'ķ' | 'ĸ' => Some("k"),
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => Some("l"),
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŉ' | 'ŋ' => Some("n"),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ǒ' => Some("o"),
        'œ' => Some("oe"),
        'ŕ' | 'ŗ' | 'ř' => Some("r"),
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' | 'ſ' => Some("s"),
        'ß' => Some("ss"),
        'ţ' | 'ť' | 'ŧ' | 'ț' | 'þ' => Some("t"),
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ǔ' => Some("u"),
        'ŵ' => Some("w"),
        'ý' | 'ÿ' | 'ŷ' => Some("y"),
        'ź' | 'ż' | 'ž' => Some("z"),
        _ => None,
    }
}

/// Lowercase, fold accents, collapse runs of non-alphanumeric characters to a single ASCII space,
/// and trim leading/trailing whitespace.
pub fn normalize(value: &str) -> String {
    let folded = fold_accents_and_lower(value);
    let mut out = String::with_capacity(folded.len());
    let mut prev_space = true;
    for c in folded.chars() {
        if c.is_alphanumeric() {
            out.push(c);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Extract the name after a `"US | "` style prefix and normalize it (empty string when no `'|'`).
pub fn bare(value: &str) -> String {
    match value.find('|') {
        Some(idx) => normalize(&value[idx + 1..]),
        None => String::new(),
    }
}

/// Rank a pre-normalized candidate `(norm, bare)` against a pre-normalized query `q`:
/// - `-1`: no match (or `q` is empty)
/// - `0`: `norm` or non-empty `bare` starts with `q`
/// - `1`: every word of `q` starts a word in `norm`
/// - `2`: every word of `q` appears somewhere in `norm`
pub fn rank_normalized(norm: &str, bare: &str, q: &str) -> i32 {
    if q.is_empty() {
        return -1;
    }
    if norm.starts_with(q) || (!bare.is_empty() && bare.starts_with(q)) {
        return 0;
    }
    let spaced = format!(" {norm}");
    let mut result = 1;
    for w in q.split(' ') {
        if w.is_empty() {
            continue;
        }
        if !norm.contains(w) {
            return -1;
        }
        if !spaced.contains(&format!(" {w}")) {
            result = 2;
        }
    }
    result
}

/// Rank a raw `name` against a raw `query`.
pub fn rank_name(name: &str, query: &str) -> i32 {
    rank_normalized(&normalize(name), &bare(name), &normalize(query))
}

/// Evaluate all non-empty candidate `names` against pre-normalized `q_norm`, returning the best
/// `(rank, norm)` ordered by `(rank ASC, norm.len() ASC, norm ASC)`.
pub fn best_rank_for_names(names: &[&str], q_norm: &str) -> Option<(i32, String)> {
    if q_norm.is_empty() {
        return None;
    }
    let mut best: Option<(i32, String)> = None;
    for &name in names {
        if name.is_empty() {
            continue;
        }
        let n = normalize(name);
        let b = bare(name);
        let r = rank_normalized(&n, &b, q_norm);
        if r >= 0 {
            let is_better = match &best {
                None => true,
                Some((br, bn)) => (r, n.len(), n.as_str()) < (*br, bn.len(), bn.as_str()),
            };
            if is_better {
                best = Some((r, n));
            }
        }
    }
    best
}

/// Filter, rank, sort, and truncate `items` for `query`, taking up to `limit` items.
/// Items are scored via `best_rank_for_names` over the candidate names returned by `names_fn`,
/// then sorted by `(rank ASC, norm.len() ASC, norm ASC)`.
pub fn ranked<T, F>(items: Vec<T>, query: &str, limit: usize, mut names_fn: F) -> Vec<T>
where
    F: FnMut(&T) -> Vec<String>,
{
    let q_norm = normalize(query);
    if q_norm.is_empty() || limit == 0 {
        return Vec::new();
    }

    struct Hit<T> {
        item: T,
        rank: i32,
        norm: String,
    }

    let mut hits = Vec::new();
    for item in items {
        let candidate_strings = names_fn(&item);
        let candidate_refs: Vec<&str> = candidate_strings.iter().map(String::as_str).collect();
        if let Some((rank, norm)) = best_rank_for_names(&candidate_refs, &q_norm) {
            hits.push(Hit { item, rank, norm });
        }
    }

    hits.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| a.norm.len().cmp(&b.norm.len()))
            .then_with(|| a.norm.cmp(&b.norm))
    });

    hits.into_iter().take(limit).map(|h| h.item).collect()
}

/// Build an FTS5-safe prefix query from `query` by normalizing, taking up to 6 non-empty
/// whitespace-delimited tokens, and quoting each as `"tok"*`. Returns `None` if no tokens remain.
pub fn build_fts5_query(query: &str) -> Option<String> {
    let norm = normalize(query);
    let tokens: Vec<String> = norm
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .take(6)
        .map(|tok| format!("\"{tok}\"*"))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

/// The match expression for the title search tables (P2-13). With the trigram tokenizer each
/// normalized word of three or more characters must appear anywhere in a title (`"max"` finds
/// "Cinemax"); shorter words cannot be looked up there, so they are left to the ranking and the
/// LIKE fallback, and a query of only short words gets `None`. Without trigram (an SQLite build
/// that lacks it) this is `build_fts5_query`'s word-prefix match.
pub fn build_fts5_title_query(query: &str, trigram: bool) -> Option<String> {
    if !trigram {
        return build_fts5_query(query);
    }
    let norm = normalize(query);
    let tokens: Vec<String> = norm
        .split_whitespace()
        .filter(|t| t.chars().count() >= 3)
        .take(6)
        .map(|tok| format!("\"{tok}\""))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

/// Temporal bucket of an EPG programme relative to `now_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProgrammeWhen {
    Now = 0,
    Later = 1,
    Past = 2,
}

/// Classify an EPG programme's `[start_ms, stop_ms)` window relative to `now_ms`.
pub fn programme_when(start_ms: i64, stop_ms: i64, now_ms: i64) -> ProgrammeWhen {
    if start_ms > now_ms {
        ProgrammeWhen::Later
    } else if stop_ms > now_ms {
        ProgrammeWhen::Now
    } else {
        ProgrammeWhen::Past
    }
}

/// Sort EPG programme hits in place: `Now` first (start ASC), then `Later` (start ASC), then
/// `Past` (most recent first, i.e., start DESC).
pub fn sort_epg_hits<T, F>(hits: &mut [T], now_ms: i64, times_fn: F)
where
    F: Fn(&T) -> (i64, i64),
{
    hits.sort_by(|a, b| {
        let (a_start, a_stop) = times_fn(a);
        let (b_start, b_stop) = times_fn(b);
        let a_when = programme_when(a_start, a_stop, now_ms);
        let b_when = programme_when(b_start, b_stop, now_ms);
        (a_when as u8).cmp(&(b_when as u8)).then_with(|| {
            if a_when == ProgrammeWhen::Past {
                b_start.cmp(&a_start)
            } else {
                a_start.cmp(&b_start)
            }
        })
    });
}

/// Format an EPG programme's time label in `chrono::Local`:
/// `"Now"`, `"Today h:mm AM/PM"`, `"Tomorrow h:mm AM/PM"`, `"Yesterday h:mm AM/PM"`, or
/// `"Mon h:mm AM/PM"`.
pub fn format_programme_time_label(start_ms: i64, stop_ms: i64, now_ms: i64) -> String {
    if programme_when(start_ms, stop_ms, now_ms) == ProgrammeWhen::Now {
        return "Now".to_string();
    }
    let Some(now_utc) = DateTime::from_timestamp_millis(now_ms) else {
        return String::new();
    };
    let Some(start_utc) = DateTime::from_timestamp_millis(start_ms) else {
        return String::new();
    };
    let now_local = now_utc.with_timezone(&Local);
    let start_local = start_utc.with_timezone(&Local);

    let diff_days = (start_local.date_naive() - now_local.date_naive()).num_days();
    let day_name = match diff_days {
        0 => "Today".to_string(),
        1 => "Tomorrow".to_string(),
        -1 => "Yesterday".to_string(),
        _ => start_local.format("%a").to_string(),
    };
    let time_str = start_local.format("%-I:%M %p").to_string();
    format!("{day_name} {time_str}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn test_accent_folding_and_normalize() {
        assert_eq!(normalize("Café Espãñol"), normalize("cafe espanol"));
        assert_eq!(normalize("Café Espãñol"), "cafe espanol");
        // Combining marks (NFD decomposed)
        assert_eq!(fold_accents_and_lower("Cafe\u{0301} Espa\u{0303}n\u{0303}ol"), "cafe espanol");
        // Ligatures and special Latin chars
        assert_eq!(fold_accents_and_lower("Æther Œuvre Straße Łódź İstanbul"), "aether oeuvre strasse lodz istanbul");
    }

    #[test]
    fn test_punctuation_to_space() {
        assert_eq!(normalize("US | CNN HD"), "us cnn hd");
        assert_eq!(normalize("us| cnn"), "us cnn");
        assert!(rank_name("US | CNN HD", "us| cnn") >= 0);
        assert_eq!(rank_name("US | CNN HD", "us| cnn"), 0);
    }

    #[test]
    fn test_bare_prefix_extraction() {
        assert_eq!(bare("US | ESPN"), "espn");
        assert_eq!(bare("CNN HD"), "");
        assert_eq!(rank_name("US | ESPN", "espn"), 0);
    }

    #[test]
    fn test_four_tier_ranking() {
        // Tier 0: prefix of full name or bare name
        assert_eq!(rank_name("ESPN 2", "espn"), 0);
        assert_eq!(rank_name("US | ESPN 2", "espn"), 0);
        // Tier 1: every query word starts a word in norm, but not full/bare prefix
        assert_eq!(rank_name("Fox Sports News", "news"), 1);
        assert_eq!(rank_name("Fox Sports News", "sports fox"), 1);
        // Tier 2: every query word is contained, but at least one is mid-word
        assert_eq!(rank_name("Supernews Channel", "news"), 2);
        // -1: missing word or empty query
        assert_eq!(rank_name("CNN HD", "bbc"), -1);
        assert_eq!(rank_name("CNN HD", ""), -1);
    }

    #[test]
    fn test_ranked_tie_breaking_and_ordering() {
        let items = vec![
            "Supernews Channel",  // rank 2
            "BBC News",           // rank 1, len 8
            "Fox News",           // rank 1, len 8 ("bbc news" < "fox news")
            "News 24",            // rank 0, len 7
            "News",               // rank 0, len 4
            "US | News",          // rank 0 (bare), len 7 ("news 24" < "us news")
            "CNN",                // -1 excluded
        ];
        let result = ranked(items, "news", 10, |s| vec![(*s).to_string()]);
        assert_eq!(
            result,
            vec![
                "News",
                "News 24",
                "US | News",
                "BBC News",
                "Fox News",
                "Supernews Channel",
            ]
        );
    }

    #[test]
    fn test_best_rank_for_names_picks_best_candidate() {
        let names = ["Provider A | Channel 9", "ESPN Deportes"];
        let best = best_rank_for_names(&names, "espn").expect("should match");
        assert_eq!(best, (0, "espn deportes".to_string()));
    }

    #[test]
    fn test_build_fts5_query_safety_and_limit() {
        assert_eq!(
            build_fts5_query("CNN: 24/7 (HD)"),
            Some("\"cnn\"* \"24\"* \"7\"* \"hd\"*".to_string())
        );
        assert_eq!(build_fts5_query("   ---   "), None);
        assert_eq!(build_fts5_title_query("Cine-MAX hd", true).as_deref(), Some("\"cine\" \"max\""));
        assert_eq!(build_fts5_title_query("hd tv", true), None, "words under 3 characters are left to LIKE");
        assert_eq!(build_fts5_title_query("Ñandú", true).as_deref(), Some("\"nandu\""));
        assert_eq!(build_fts5_title_query("ニュース", true).as_deref(), Some("\"ニュース\""));
        assert_eq!(build_fts5_title_query("max", false).as_deref(), Some("\"max\"*"));
        // Truncates at 6 tokens
        assert_eq!(
            build_fts5_query("one two three four five six seven eight"),
            Some("\"one\"* \"two\"* \"three\"* \"four\"* \"five\"* \"six\"*".to_string())
        );
    }

    #[test]
    fn test_programme_when_and_sort_epg_hits() {
        let now = 1_000_000_i64;
        assert_eq!(programme_when(900_000, 1_100_000, now), ProgrammeWhen::Now);
        assert_eq!(programme_when(1_000_001, 1_200_000, now), ProgrammeWhen::Later);
        assert_eq!(programme_when(500_000, 1_000_000, now), ProgrammeWhen::Past);

        // Tuple: (label, start_ms, stop_ms)
        let mut hits = vec![
            ("past_older", 100_000, 200_000),
            ("later_2", 1_500_000, 1_600_000),
            ("now_2", 950_000, 1_100_000),
            ("past_recent", 700_000, 800_000),
            ("later_1", 1_200_000, 1_300_000),
            ("now_1", 900_000, 1_050_000),
        ];
        sort_epg_hits(&mut hits, now, |h| (h.1, h.2));
        let labels: Vec<&str> = hits.into_iter().map(|h| h.0).collect();
        assert_eq!(
            labels,
            vec!["now_1", "now_2", "later_1", "later_2", "past_recent", "past_older"]
        );
    }

    #[test]
    fn test_format_programme_time_label() {
        let now_dt = Local.with_ymd_and_hms(2026, 6, 15, 14, 0, 0).unwrap();
        let now_ms = now_dt.timestamp_millis();

        // Now
        assert_eq!(
            format_programme_time_label(now_ms - 60_000, now_ms + 60_000, now_ms),
            "Now"
        );

        // Today later
        let today_later = Local.with_ymd_and_hms(2026, 6, 15, 21, 30, 0).unwrap().timestamp_millis();
        assert_eq!(
            format_programme_time_label(today_later, today_later + 3_600_000, now_ms),
            "Today 9:30 PM"
        );

        // Tomorrow
        let tomorrow = Local.with_ymd_and_hms(2026, 6, 16, 7, 5, 0).unwrap().timestamp_millis();
        assert_eq!(
            format_programme_time_label(tomorrow, tomorrow + 3_600_000, now_ms),
            "Tomorrow 7:05 AM"
        );

        // Yesterday
        let yesterday = Local.with_ymd_and_hms(2026, 6, 14, 8, 0, 0).unwrap().timestamp_millis();
        assert_eq!(
            format_programme_time_label(yesterday, yesterday + 3_600_000, now_ms),
            "Yesterday 8:00 AM"
        );
    }
}
