use regex::Regex;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// The language of a Movies & Series category, read from its name, for the Languages filter.
/// Ported 1:1 from `VodLanguages.kt`.
pub const NONE: &str = "NONE";
pub const MULTI: &str = "MULTI";

fn lookup_code(code: &str) -> Option<&'static str> {
    let normalized;
    let key = if code.contains('-') {
        normalized = code.replace('-', "");
        normalized.as_str()
    } else {
        code
    };
    match key {
        "EN" | "ENG" | "US" | "USA" | "UK" | "GB" | "CA" | "AU" => Some("EN"),
        "FR" | "FRA" | "FRE" | "VF" | "VOSTFR" => Some("FR"),
        "ES" | "SPA" | "ESP" | "LAT" | "MX" => Some("ES"),
        "AR" | "ARA" => Some("AR"),
        "DE" | "GER" | "DEU" | "GE" => Some("DE"),
        "IT" | "ITA" => Some("IT"),
        "PT" | "POR" | "BR" => Some("PT"),
        "TR" | "TUR" => Some("TR"),
        "HI" | "HIN" | "IN" => Some("HI"),
        "RU" | "RUS" => Some("RU"),
        "PL" | "POL" => Some("PL"),
        "NL" | "NLD" | "DUT" => Some("NL"),
        "SE" | "SV" | "SWE" | "SW" => Some("SV"),
        "NO" | "NOR" => Some("NO"),
        "DK" | "DA" => Some("DA"),
        "FI" | "FIN" => Some("FI"),
        "GR" | "EL" | "GRE" => Some("EL"),
        "RO" | "ROM" => Some("RO"),
        "AL" | "ALB" | "SQ" => Some("SQ"),
        "KR" | "KO" | "KOR" => Some("KO"),
        "JP" | "JA" | "JPN" => Some("JA"),
        "CN" | "ZH" | "CHI" | "CH" => Some("ZH"),
        "IR" | "FA" | "PER" => Some("FA"),
        "PK" | "UR" | "URD" => Some("UR"),
        "PH" | "TL" => Some("TL"),
        "VN" | "VI" => Some("VI"),
        "TH" | "THA" => Some("TH"),
        "HR" => Some("HR"),
        "RS" | "SR" | "EXYU" => Some("SR"),
        "BG" => Some("BG"),
        "HU" => Some("HU"),
        "CZ" | "CS" => Some("CS"),
        "IL" | "HE" => Some("HE"),
        "KU" | "KUR" => Some("KU"),
        "SO" => Some("SO"),
        "AF" => Some("AF"),
        "SC" => Some("SC"),
        "MT" => Some("MT"),
        "MY" => Some("MS"),
        "ID" => Some("ID"),
        _ => None,
    }
}

const WORDS: &[(&str, &str)] = &[
    ("ENGLISH", "EN"),
    ("FRENCH", "FR"),
    ("FRANCAIS", "FR"),
    ("SPANISH", "ES"),
    ("ESPANOL", "ES"),
    ("LATINO", "ES"),
    ("ARABIC", "AR"),
    ("GERMAN", "DE"),
    ("DEUTSCH", "DE"),
    ("ITALIAN", "IT"),
    ("ITALIANO", "IT"),
    ("PORTUGUESE", "PT"),
    ("BRAZIL", "PT"),
    ("TURKISH", "TR"),
    ("HINDI", "HI"),
    ("BOLLYWOOD", "HI"),
    ("INDIAN", "HI"),
    ("PUNJABI", "PA"),
    ("TAMIL", "TA"),
    ("TELUGU", "TE"),
    ("RUSSIAN", "RU"),
    ("POLISH", "PL"),
    ("DUTCH", "NL"),
    ("SWEDISH", "SV"),
    ("NORWEGIAN", "NO"),
    ("DANISH", "DA"),
    ("FINNISH", "FI"),
    ("GREEK", "EL"),
    ("ROMANIAN", "RO"),
    ("ALBANIAN", "SQ"),
    ("KOREAN", "KO"),
    ("JAPANESE", "JA"),
    ("ANIME", "JA"),
    ("CHINESE", "ZH"),
    ("PERSIAN", "FA"),
    ("FARSI", "FA"),
    ("URDU", "UR"),
    ("PAKISTAN", "UR"),
    ("FILIPINO", "TL"),
    ("VIETNAMESE", "VI"),
    ("THAI", "TH"),
    ("CROATIAN", "HR"),
    ("SERBIAN", "SR"),
    ("BULGARIAN", "BG"),
    ("HUNGARIAN", "HU"),
    ("CZECH", "CS"),
    ("HEBREW", "HE"),
    ("KURDISH", "KU"),
    ("SOMALI", "SO"),
    ("AFRICA", "AF"),
    ("NOLLYWOOD", "AF"),
];

fn lookup_name(code: &str) -> Option<&'static str> {
    match code {
        "EN" => Some("English"),
        "FR" => Some("French"),
        "ES" => Some("Spanish"),
        "AR" => Some("Arabic"),
        "DE" => Some("German"),
        "IT" => Some("Italian"),
        "PT" => Some("Portuguese"),
        "TR" => Some("Turkish"),
        "HI" => Some("Hindi"),
        "PA" => Some("Punjabi"),
        "TA" => Some("Tamil"),
        "TE" => Some("Telugu"),
        "RU" => Some("Russian"),
        "PL" => Some("Polish"),
        "NL" => Some("Dutch"),
        "SV" => Some("Swedish"),
        "NO" => Some("Norwegian"),
        "DA" => Some("Danish"),
        "FI" => Some("Finnish"),
        "EL" => Some("Greek"),
        "RO" => Some("Romanian"),
        "SQ" => Some("Albanian"),
        "KO" => Some("Korean"),
        "JA" => Some("Japanese"),
        "ZH" => Some("Chinese"),
        "FA" => Some("Persian"),
        "UR" => Some("Urdu"),
        "TL" => Some("Filipino"),
        "VI" => Some("Vietnamese"),
        "TH" => Some("Thai"),
        "HR" => Some("Croatian"),
        "SR" => Some("Serbian / Ex-Yu"),
        "BG" => Some("Bulgarian"),
        "HU" => Some("Hungarian"),
        "CS" => Some("Czech"),
        "HE" => Some("Hebrew"),
        "KU" => Some("Kurdish"),
        "SO" => Some("Somali"),
        "AF" => Some("African"),
        "MT" => Some("Maltese"),
        "MS" => Some("Malay"),
        "ID" => Some("Indonesian"),
        "SC" => Some("Nordic"),
        MULTI => Some("Multi-language"),
        NONE => Some("Not marked"),
        _ => None,
    }
}

/// The category's canonical language code (`MULTI`, or `NONE` when the name doesn't say).
pub fn language_of(category_name: &str) -> &'static str {
    static LEADING: OnceLock<Regex> = OnceLock::new();
    static BRACKETED: OnceLock<Regex> = OnceLock::new();
    static MULTI_MARK: OnceLock<Regex> = OnceLock::new();
    static WORD_REGEXES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();

    let leading = LEADING.get_or_init(|| {
        Regex::new(r"^\s*[\[(|]?\s*(EX-?YU|VOSTFR|[A-Z]{2,3})\s*[\])|:\-•]").unwrap()
    });
    let bracketed = BRACKETED.get_or_init(|| {
        Regex::new(r"[\[(|]\s*(EX-?YU|[A-Z]{2,3})\s*[\])|]").unwrap()
    });
    let multi_mark = MULTI_MARK.get_or_init(|| {
        Regex::new(r"\bMULTI[\s-]?(LANG|LANGUAGE|AUDIO|SUB|SUBS)?\b").unwrap()
    });
    let word_regexes = WORD_REGEXES.get_or_init(|| {
        WORDS
            .iter()
            .map(|&(word, code)| (Regex::new(&format!(r"\b{word}\b")).unwrap(), code))
            .collect()
    });

    let n = category_name.to_uppercase();

    // Stage 1: Leading code ("EN | Action", "[FR] Films", "AR - Aflam", "|DE| Filme")
    if let Some(caps) = leading.captures(&n) {
        if let Some(m) = caps.get(1) {
            if let Some(code) = lookup_code(m.as_str()) {
                return code;
            }
        }
    }

    // Stage 2: Multi-language marker ("MULTI-LANG", "MULTI-SUB", "MULTI")
    if multi_mark.is_match(&n) {
        return MULTI;
    }

    // Stage 3: Bracketed code anywhere ("TOP 2023 [EN]")
    for caps in bracketed.captures_iter(&n) {
        if let Some(m) = caps.get(1) {
            if let Some(code) = lookup_code(m.as_str()) {
                return code;
            }
        }
    }

    // Stage 4: Language word ("ENGLISH MOVIES", "LATINO", "BOLLYWOOD")
    for (re, code) in word_regexes {
        if re.is_match(&n) {
            return code;
        }
    }

    // Stage 5: Unmarked
    NONE
}

/// Human-readable display label for a canonical language code.
pub fn label(code: &str) -> String {
    lookup_name(code).unwrap_or(code).to_string()
}

/// Returns `true` if `allowed` is empty or `category_name`'s language is in `allowed`.
pub fn shows(category_name: &str, allowed: &HashSet<String>) -> bool {
    allowed.is_empty() || allowed.contains(language_of(category_name))
}

/// Expands language filter codes so English / US filters also include MULTI and untagged (NONE) VOD titles.
pub fn expand_allowed_languages(langs: &[String]) -> HashSet<String> {
    let mut set = HashSet::new();
    for l in langs {
        let code = l.trim().to_ascii_uppercase();
        if code.is_empty() || code == "ALL" {
            continue;
        }
        if matches!(code.as_str(), "EN" | "ENGLISH" | "US" | "US_ONLY") {
            set.insert("EN".to_string());
            set.insert(MULTI.to_string());
            set.insert(NONE.to_string());
        } else {
            set.insert(code);
        }
    }
    set
}

/// The languages found in `category_names` with their category counts, most frequent first,
/// with `NONE` sorted last and ties broken by display label.
pub fn found(category_names: &[String]) -> Vec<(String, usize)> {
    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    for name in category_names {
        *counts.entry(language_of(name)).or_insert(0) += 1;
    }
    let mut out: Vec<(String, usize)> = counts
        .into_iter()
        .map(|(code, count)| (code.to_string(), count))
        .collect();
    out.sort_by_key(|(code, count)| (code == NONE, Reverse(*count), label(code)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vod_languages_five_stages() {
        // Stage 1: Leading codes
        assert_eq!(language_of("EN | Action"), "EN");
        assert_eq!(language_of("[FR] Films"), "FR");
        assert_eq!(language_of("(DE) Filme"), "DE");
        assert_eq!(language_of("|AR| Aflam"), "AR");
        assert_eq!(language_of("ES - Peliculas"), "ES");
        assert_eq!(language_of("TR: Sinema"), "TR");
        assert_eq!(language_of("VOSTFR | Series"), "FR");
        assert_eq!(language_of("EX-YU | Filmovi"), "SR");
        assert_eq!(language_of("GE | Kino"), "DE");
        assert_eq!(language_of("SW | Film"), "SV");
        assert_eq!(language_of("CH | Movies"), "ZH");

        // Stage 2: Multi-language markers
        assert_eq!(language_of("4K MULTI-LANG MOVIES"), MULTI);
        assert_eq!(language_of("ACTION MULTI SUBS"), MULTI);
        assert_eq!(language_of("MULTI AUDIO"), MULTI);

        // Stage 3: Bracketed codes anywhere
        assert_eq!(language_of("TOP 2023 [EN]"), "EN");
        assert_eq!(language_of("[4K] SERIES (IT)"), "IT");
        assert_eq!(language_of("MOVIES |EXYU|"), "SR");

        // Stage 4: Language words
        assert_eq!(language_of("ENGLISH MOVIES"), "EN");
        assert_eq!(language_of("LATINO 2024"), "ES");
        assert_eq!(language_of("BOLLYWOOD HITS"), "HI");
        assert_eq!(language_of("ANIME SERIES"), "JA");
        assert_eq!(language_of("NOLLYWOOD"), "AF");

        // Stage 5: Unmarked
        assert_eq!(language_of("NEW RELEASES 2025"), NONE);
        assert_eq!(language_of("4K UHD MOVIES"), NONE);
    }

    #[test]
    fn vod_languages_labels_and_shows() {
        assert_eq!(label("EN"), "English");
        assert_eq!(label("SR"), "Serbian / Ex-Yu");
        assert_eq!(label(MULTI), "Multi-language");
        assert_eq!(label(NONE), "Not marked");
        assert_eq!(label("ZZ"), "ZZ");

        let empty = HashSet::new();
        assert!(shows("FR | Films", &empty));

        let mut allowed = HashSet::new();
        allowed.insert("EN".to_string());
        assert!(shows("US | Action", &allowed));
        assert!(!shows("FR | Films", &allowed));
    }

    #[test]
    fn vod_languages_found_sorting() {
        let cats: Vec<String> = vec![
            "NEW RELEASES".into(),
            "4K UHD".into(),
            "3D MOVIES".into(),
            "FR | Action".into(),
            "FR | Comedy".into(),
            "EN | Drama".into(),
            "DE | Thriller".into(),
            "DE | Sci-Fi".into(),
        ];
        // Counts: NONE=3 (must be last!), DE=2 ("German"), FR=2 ("French"), EN=1 ("English")
        // Tie between FR(2, "French") and DE(2, "German") -> French before German
        let res = found(&cats);
        assert_eq!(
            res,
            vec![
                ("FR".to_string(), 2),
                ("DE".to_string(), 2),
                ("EN".to_string(), 1),
                (NONE.to_string(), 3),
            ]
        );
    }
}
