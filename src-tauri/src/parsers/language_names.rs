/// Language codes (ISO 639-1/2, with or without a region: "eng", "es", "es-MX") as English names.
/// Ported 1:1 from `LanguageNames.kt` and checked against `specs/language_names.json`.

fn lookup(code: &str) -> Option<&'static str> {
    match code {
        "en" | "eng" => Some("English"),
        "es" | "spa" => Some("Spanish"),
        "fr" | "fra" | "fre" => Some("French"),
        "de" | "deu" | "ger" => Some("German"),
        "it" | "ita" => Some("Italian"),
        "pt" | "por" => Some("Portuguese"),
        "ar" | "ara" => Some("Arabic"),
        "hi" | "hin" => Some("Hindi"),
        "zh" | "zho" | "chi" => Some("Chinese"),
        "ja" | "jpn" => Some("Japanese"),
        "ko" | "kor" => Some("Korean"),
        "ru" | "rus" => Some("Russian"),
        "nl" | "nld" | "dut" => Some("Dutch"),
        "pl" | "pol" => Some("Polish"),
        "tr" | "tur" => Some("Turkish"),
        "el" | "ell" | "gre" => Some("Greek"),
        "sv" | "swe" => Some("Swedish"),
        "ur" | "urd" => Some("Urdu"),
        "fa" | "fas" | "per" => Some("Persian"),
        "he" | "heb" => Some("Hebrew"),
        "vi" | "vie" => Some("Vietnamese"),
        "cs" | "ces" | "cze" => Some("Czech"),
        "hr" | "hrv" => Some("Croatian"),
        "da" | "dan" => Some("Danish"),
        "ro" | "ron" | "rum" => Some("Romanian"),
        "bg" | "bul" => Some("Bulgarian"),
        "no" | "nor" | "nb" | "nob" => Some("Norwegian"),
        "uk" | "ukr" => Some("Ukrainian"),
        "id" | "ind" => Some("Indonesian"),
        "th" | "tha" => Some("Thai"),
        "tl" | "tgl" => Some("Tagalog"),
        "fil" => Some("Filipino"),
        "fi" | "fin" => Some("Finnish"),
        "hu" | "hun" => Some("Hungarian"),
        "sk" | "slk" | "slo" => Some("Slovak"),
        "sl" | "slv" => Some("Slovenian"),
        "sr" | "srp" => Some("Serbian"),
        "ms" | "msa" | "may" => Some("Malay"),
        "bn" | "ben" => Some("Bengali"),
        "ta" | "tam" => Some("Tamil"),
        "te" | "tel" => Some("Telugu"),
        "ca" | "cat" => Some("Catalan"),
        "et" | "est" => Some("Estonian"),
        "lv" | "lav" => Some("Latvian"),
        "lt" | "lit" => Some("Lithuanian"),
        "is" | "isl" | "ice" => Some("Icelandic"),
        "qaa" => Some("Original"),
        "mul" => Some("Multiple"),
        _ => None,
    }
}

/// The language's English name, or `""` when there's none to show (`"und"`, `"unk"`, `"mis"`, `"zxx"`, blank).
/// Unknown codes are returned upper-cased.
pub fn name(code: &str) -> String {
    let c = code.trim().to_ascii_lowercase();
    if c.is_empty() || matches!(c.as_str(), "und" | "unk" | "mis" | "zxx") {
        return String::new();
    }
    if let Some(n) = lookup(&c) {
        return n.to_string();
    }
    if let Some((base, _)) = c.split_once(['-', '_']) {
        if !base.is_empty() {
            if let Some(n) = lookup(base) {
                return n.to_string();
            }
        }
    }
    c.to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_names_spec_cases() {
        let cases = [
            ("eng", "English"),
            ("en", "English"),
            (" FRE ", "French"),
            ("fra", "French"),
            ("ger", "German"),
            ("spa", "Spanish"),
            ("es-MX", "Spanish"),
            ("en_US", "English"),
            ("pt-BR", "Portuguese"),
            ("chi", "Chinese"),
            ("nb", "Norwegian"),
            ("nob", "Norwegian"),
            ("fil", "Filipino"),
            ("tl", "Tagalog"),
            ("per", "Persian"),
            ("qaa", "Original"),
            ("mul", "Multiple"),
            ("und", ""),
            ("unk", ""),
            ("mis", ""),
            ("zxx", ""),
            ("", ""),
            ("   ", ""),
            ("xq", "XQ"),
            ("qzz", "QZZ"),
        ];
        for (input, expected) in cases {
            assert_eq!(name(input), expected, "failed for code {input:?}");
        }
    }
}
