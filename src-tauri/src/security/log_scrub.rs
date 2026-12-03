use regex::Regex;
use std::sync::OnceLock;

/// Scrubs credentials from URLs and diagnostic log lines before storing or displaying them.
pub fn scrub_sensitive(input: &str) -> String {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let pats = PATTERNS.get_or_init(|| {
        vec![
            (
                Regex::new(r"(?i)(/(?:live|movie|series|timeshift)/)[^/\s]+/[^/\s]+/").unwrap(),
                "${1}<user>/<pass>/",
            ),
            (
                Regex::new(r"(?i)([?&](?:username|user|password|pass|token|auth)=)[^&\s]+").unwrap(),
                "${1}<redacted>",
            ),
            (
                Regex::new(r"(?i)(https?://)[^:@/\s]+:[^@/\s]+@").unwrap(),
                "${1}<redacted>@",
            ),
        ]
    });

    let mut out = input.to_string();
    for (re, rep) in pats {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_xtream_and_query_creds() {
        let s = "Failed http://tv.example:8080/live/alice/s3cr3t/1234.ts?token=xyz99";
        let masked = scrub_sensitive(s);
        assert!(!masked.contains("alice"));
        assert!(!masked.contains("s3cr3t"));
        assert!(!masked.contains("xyz99"));
        assert!(masked.contains("/live/<user>/<pass>/1234.ts"));
        assert!(masked.contains("token=<redacted>"));

        let q = "GET http://tv.example/get.php?username=bob&password=p%26ss&type=m3u_plus";
        let mq = scrub_sensitive(q);
        assert!(!mq.contains("bob"));
        assert!(!mq.contains("p%26ss"));
    }
}
