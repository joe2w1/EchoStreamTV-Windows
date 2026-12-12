use regex::Regex;
use std::sync::OnceLock;

/// Strips country tags and user-defined prefixes from the front of a channel name,
/// repeatedly, never leaving the name empty (specs/name_cleanup.json).
pub fn clean_name(raw: &str, country_tags: bool, prefixes: &[String]) -> String {
    static COUNTRY_RE: OnceLock<Regex> = OnceLock::new();
    let country_re = COUNTRY_RE.get_or_init(|| {
        // 2-4 capital ASCII letters before | or :, in [ ] or ( ), or before ' -'
        Regex::new(
            r"^(?:\[[A-Z]{2,4}\]|\([A-Z]{2,4}\)|[A-Z]{2,4}\s*[|:]|[A-Z]{2,4}\s+-)\s*",
        )
        .unwrap()
    });

    let mut cur = raw.trim().to_string();
    if cur.is_empty() {
        return raw.to_string();
    }

    loop {
        let prev = cur.clone();
        if country_tags {
            if let Some(m) = country_re.find(&cur) {
                let candidate = cur[m.end()..].trim_start().to_string();
                if !candidate.is_empty() {
                    cur = candidate;
                }
            }
        }

        let cur_lower = cur.to_lowercase();
        for p in prefixes {
            let p_trim = p.trim();
            if p_trim.is_empty() {
                continue;
            }
            if cur_lower.starts_with(&p_trim.to_lowercase()) {
                let candidate = cur[p_trim.len()..].trim_start().to_string();
                if !candidate.is_empty() {
                    cur = candidate;
                    break;
                }
            }
        }

        if cur == prev {
            break;
        }
    }

    if cur.is_empty() {
        raw.trim().to_string()
    } else {
        cur
    }
}

pub fn parse_prefixes(typed: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for part in typed.split(',') {
        let t = part.trim();
        if t.is_empty() {
            continue;
        }
        let low = t.to_lowercase();
        if seen.insert(low) {
            out.push(t.to_string());
        }
    }
    out
}

/// US category rule aligned 1:1 with `CategoryFilter.kt` (`isUsCategory`).
pub fn is_us_category(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    // Turkish "ULUSAL" (national) contains "USA".
    if upper.is_empty() || upper.contains("ULUSAL") {
        return false;
    }
    if upper.contains("USA") {
        return true;
    }
    if let Some((before_bar, _)) = upper.split_once('|') {
        return before_bar.trim() == "US";
    }
    false
}

/// Group quick-pick preset filter aligned 1:1 with `CategoryFilter.kt` (`presetIncludes`).
pub fn group_preset_includes(preset: &str, name: &str) -> bool {
    if preset == "all" {
        return true;
    }
    if preset == "none" || !is_us_category(name) {
        return false;
    }
    let upper = name.to_ascii_uppercase();
    let words: &[&str] = match preset {
        "us" => return true,
        "us_sports" => &[
            "SPORT",
            "ESPN",
            "NFL",
            "NBA",
            "MLB",
            "NHL",
            "NCAA",
            "UFC",
            "FANDUEL",
            "GOLF",
            "TENNIS",
            "BOXING",
            "WWE",
            "NASCAR",
            "RACING",
            "DAZN",
            "BEIN",
            "SEC NETWORK",
            "BIG TEN",
        ],
        "us_movies" => &[
            "MOVIE",
            "CINEMA",
            "FILM",
            "HBO",
            "CINEMAX",
            "SHOWTIME",
            "STARZ",
            "EPIX",
            "MGM",
            "TCM",
        ],
        "us_ppv" => &["PPV", "PAY PER VIEW", "EVENT"],
        _ => return false,
    };
    words.iter().any(|k| upper.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_cleanup_spec_cases() {
        assert_eq!(clean_name("US| ESPN", true, &[]), "ESPN");
        assert_eq!(clean_name("UK: BBC One", true, &[]), "BBC One");
        assert_eq!(clean_name("[EN] CNN", true, &[]), "CNN");
        assert_eq!(clean_name("(UK) Sky News", true, &[]), "Sky News");
        assert_eq!(clean_name("EN - Discovery", true, &[]), "Discovery");
        assert_eq!(clean_name("USA: FOX", true, &[]), "FOX");
        assert_eq!(clean_name("US | UK: Mix", true, &[]), "Mix");
        assert_eq!(clean_name("ESPN 2", true, &[]), "ESPN 2");
        assert_eq!(clean_name("HBO", true, &[]), "HBO");
        assert_eq!(clean_name("us| lower case", true, &[]), "us| lower case");
        assert_eq!(clean_name("US|", true, &[]), "US|");
        assert_eq!(clean_name("  US| Padded  ", true, &[]), "Padded");
        assert_eq!(clean_name("US| ESPN", false, &[]), "US| ESPN");
        assert_eq!(clean_name("[vip] Movies", false, &["[VIP]".into()]), "Movies");
        assert_eq!(clean_name("[VIP]", false, &["[VIP]".into()]), "[VIP]");
        assert_eq!(clean_name("VIP | US| ESPN", true, &["VIP |".into()]), "ESPN");
        assert_eq!(clean_name("HD: HD: Film", false, &["HD:".into()]), "Film");

        assert_eq!(parse_prefixes("US| , [VIP] , us|,"), vec!["US|", "[VIP]"]);
        assert!(parse_prefixes("").is_empty());
        assert!(parse_prefixes(" , ,").is_empty());
    }

    #[test]
    fn group_rules_spec_cases() {
        assert!(is_us_category("AM | USA ENTERTAINMENT"));
        assert!(is_us_category("USA NEWS"));
        assert!(is_us_category("us| news"));
        assert!(is_us_category("US | SPORTS"));
        assert!(is_us_category("  US|KIDS  "));
        assert!(!is_us_category("TR | ULUSAL"));
        assert!(!is_us_category("EU | SPORTS"));
        assert!(!is_us_category("AR | BEIN SPORTS"));
        assert!(!is_us_category("SPORTS"));
        assert!(!is_us_category("USB DRIVE"));
        assert!(!is_us_category(""));

        assert!(group_preset_includes("all", "XX | ANY"));
        assert!(!group_preset_includes("none", "US| NEWS"));
        assert!(group_preset_includes("us", "US| NEWS"));
        assert!(!group_preset_includes("us", "EU | NEWS"));
        assert!(group_preset_includes("us_sports", "AM | USA ESPN+"));
        assert!(group_preset_includes("us_sports", "US| FANDUEL"));
        assert!(group_preset_includes("us_sports", "AM | USA SEC NETWORK"));
        assert!(!group_preset_includes("us_sports", "AR | BEIN SPORTS"));
        assert!(!group_preset_includes("us_sports", "AM | USA NEWS"));
        assert!(group_preset_includes("us_movies", "AM | USA HBO MAX"));
        assert!(group_preset_includes("us_movies", "AM | USA CINEMANIA"));
        assert!(!group_preset_includes("us_movies", "AM | USA TELEMUNDO"));
        assert!(group_preset_includes("us_ppv", "AM | USA MAX PPV"));
        assert!(group_preset_includes("us_ppv", "US | PAY PER VIEW"));
        assert!(!group_preset_includes("us_ppv", "EU | PPV"));
        assert!(!group_preset_includes("unknown_pick", "US| NEWS"));
    }
}
