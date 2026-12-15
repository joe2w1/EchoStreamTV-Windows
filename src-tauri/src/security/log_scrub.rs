use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use parking_lot::Mutex;
use std::sync::OnceLock;

use chrono::Local;
use regex::Regex;

pub const PLAYBACK_LOG_MAX_LINES: usize = 300;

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
                Regex::new(r"(?i)([?&](?:username|user|password|pass|token|auth|tvtoken)=)[^&\s]+")
                    .unwrap(),
                "${1}<redacted>",
            ),
            (
                Regex::new(r#"(?i)(\btvtoken["']?\s*[:=]\s*["']?)[^\s"',&]+"#).unwrap(),
                "${1}<redacted>",
            ),
            (
                Regex::new(r"(?i)(https?://)[^:@/\s]+:[^@/\s]+@").unwrap(),
                "${1}<redacted>@",
            ),
            // LiveShare's per-process token (P4-05): `http://127.0.0.1:PORT/s/<token>/...`.
            (
                Regex::new(r"(?i)(/s/)[0-9a-f]{32}(/)").unwrap(),
                "${1}<token>${2}",
            ),
            (
                Regex::new(r"(?i)(\bAuthorization\s*:\s*(?:(?:Bearer|Basic|Digest|Token)\s+)?)[^\s,;]+")
                    .unwrap(),
                "${1}<redacted>",
            ),
            // Cookie and Set-Cookie header values (mpv's http-header-fields is comma-separated).
            (
                Regex::new(r"(?i)(\b(?:Set-)?Cookie\s*:\s*)[^\r\n,]+").unwrap(),
                "${1}<redacted>",
            ),
            // A credential written as key=value or key: value in free text, such as a panic
            // message (P1-16). Query-string forms are already handled above.
            (
                Regex::new(r#"(?i)(\b(?:password|passwd|pwd|secret|api[_-]?key|access[_-]?token)\s*[=:]\s*)[^\s&,;"']+"#).unwrap(),
                "${1}<redacted>",
            ),
            // Credentials as JSON fields, for example in a provider's error body.
            (
                Regex::new(
                    r#"(?i)("(?:password|passwd|pass|username|user|token|tv_?token|edit_?code|cookie)"\s*:\s*")[^"]*"#,
                )
                .unwrap(),
                "${1}<redacted>",
            ),
        ]
    });

    let mut out = input.to_string();
    for (re, rep) in pats {
        out = re.replace_all(&out, *rep).into_owned();
    }
    redact_short_xtream_paths(&redact_fragment_keys(&out))
}

/// Relay pairing and edit links carry their key and edit code in the fragment
/// (`#k=<key>&c=<code>`, in either order): every `k=` and `c=` value of a fragment is redacted.
fn redact_fragment_keys(input: &str) -> String {
    static FRAGMENT: OnceLock<Regex> = OnceLock::new();
    static PAIR: OnceLock<Regex> = OnceLock::new();
    let fragment = FRAGMENT.get_or_init(|| Regex::new(r"#[^\s#]+").unwrap());
    let pair = PAIR.get_or_init(|| Regex::new(r"(?i)([#&](?:k|c)=)[^&]*").unwrap());
    fragment
        .replace_all(input, |c: &regex::Captures| pair.replace_all(&c[0], "${1}<redacted>").into_owned())
        .into_owned()
}

/// Xtream also serves streams without a type prefix: `http://host:port/<user>/<pass>/<id>.ts`.
/// A two-segment path followed by a numeric stream id is treated as credentials, unless the
/// first segment is a known prefix (already handled above) or a placeholder.
fn redact_short_xtream_paths(input: &str) -> String {
    static SHORT: OnceLock<Regex> = OnceLock::new();
    let re = SHORT.get_or_init(|| {
        Regex::new(r"(?i)(https?://[^/\s]+/)([^/\s?#]+)/([^/\s?#]+)/(\d+(?:\.[a-z0-9]{1,5})?)(\b|$)").unwrap()
    });
    re.replace_all(input, |c: &regex::Captures| {
        let first = c[2].to_ascii_lowercase();
        if matches!(first.as_str(), "live" | "movie" | "series" | "timeshift" | "<user>") {
            c[0].to_string()
        } else {
            format!("{}<user>/<pass>/{}{}", &c[1], &c[4], &c[5])
        }
    })
    .into_owned()
}

/// Scrubs credentials and collapses whitespace/newlines into single spaces for log lines.
pub fn scrub_log_line(input: &str) -> String {
    scrub_sensitive(input)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

enum WriteMsg {
    Snapshot(Vec<String>),
    Flush(Sender<()>),
}

/// Rolling 300-line playback log backed by a lightweight background writer thread.
pub struct DiskPlaybackLog {
    file_path: PathBuf,
    lines: Mutex<VecDeque<String>>,
    writer_tx: Mutex<Sender<WriteMsg>>,
}

impl DiskPlaybackLog {
    pub fn open(file_path: PathBuf) -> Self {
        let mut initial = VecDeque::with_capacity(PLAYBACK_LOG_MAX_LINES);
        if let Ok(content) = std::fs::read_to_string(&file_path) {
            for line in content.lines() {
                if !line.is_empty() {
                    initial.push_back(line.to_string());
                }
            }
            while initial.len() > PLAYBACK_LOG_MAX_LINES {
                initial.pop_front();
            }
        }

        let (tx, rx) = mpsc::channel::<WriteMsg>();
        let writer_path = file_path.clone();
        let _ = std::thread::Builder::new()
            .name("playback-log-writer".into())
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    match msg {
                        WriteMsg::Snapshot(mut latest) => {
                            let mut pending_flush: Option<Sender<()>> = None;
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    WriteMsg::Snapshot(newer) => latest = newer,
                                    WriteMsg::Flush(reply) => {
                                        pending_flush = Some(reply);
                                        break;
                                    }
                                }
                            }
                            Self::write_snapshot(&writer_path, &latest);
                            if let Some(reply) = pending_flush {
                                let _ = reply.send(());
                            }
                        }
                        WriteMsg::Flush(reply) => {
                            let _ = reply.send(());
                        }
                    }
                }
            });

        Self {
            file_path,
            lines: Mutex::new(initial),
            writer_tx: Mutex::new(tx),
        }
    }

    fn write_snapshot(path: &Path, lines: &[String]) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut body = lines.join("\n");
        if !body.is_empty() {
            body.push('\n');
        }
        let _ = std::fs::write(path, body);
    }

    pub fn push(&self, raw: &str) {
        let scrubbed = scrub_log_line(raw);
        let formatted = format!("{}  {}", Local::now().format("%m-%d %H:%M:%S"), scrubbed);
        let snapshot = {
            let mut guard = self.lines.lock();
            guard.push_back(formatted);
            while guard.len() > PLAYBACK_LOG_MAX_LINES {
                guard.pop_front();
            }
            guard.iter().cloned().collect::<Vec<String>>()
        };
        let _ = self.writer_tx.lock().send(WriteMsg::Snapshot(snapshot));
    }

    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().iter().cloned().collect()
    }

    pub fn path(&self) -> &Path {
        &self.file_path
    }

    pub fn flush(&self) {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .writer_tx
            .lock()
            .send(WriteMsg::Flush(reply_tx))
            .is_ok()
        {
            let _ = reply_rx.recv();
        }
    }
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

        let b = "GET https://user1:pass1@tv.example/stream.ts";
        let mb = scrub_sensitive(b);
        assert!(!mb.contains("user1"));
        assert!(!mb.contains("pass1"));
        assert!(mb.contains("https://<redacted>@tv.example/stream.ts"));
    }

    #[test]
    fn masks_relay_fragments() {
        let pair = scrub_sensitive("open https://relay.example/p/abc123#k=Zm9vYmFyS2V5 now");
        assert!(!pair.contains("Zm9vYmFyS2V5"), "{pair}");
        assert!(pair.contains("/p/abc123#k=<redacted>"), "{pair}");
        let edit = scrub_sensitive("https://relay.example/e/s1#k=KEYVALUE&c=EDITCODE9");
        assert!(!edit.contains("KEYVALUE") && !edit.contains("EDITCODE9"), "{edit}");
        let edit2 = scrub_sensitive("https://relay.example/e/s1#c=EDITCODE9&k=KEYVALUE");
        assert!(!edit2.contains("KEYVALUE") && !edit2.contains("EDITCODE9"), "{edit2}");
    }

    #[test]
    fn masks_xtream_type_paths() {
        for kind in ["live", "movie", "series", "timeshift"] {
            let s = scrub_sensitive(&format!("http://tv.example:8080/{kind}/alice/s3cr3t/42.mkv"));
            assert!(!s.contains("alice") && !s.contains("s3cr3t"), "{s}");
            assert!(s.contains(&format!("/{kind}/<user>/<pass>/42.mkv")), "{s}");
        }
    }

    #[test]
    fn masks_short_xtream_paths() {
        let s = scrub_sensitive("Opening http://tv.example:8080/alice/s3cr3t/1234.ts failed");
        assert!(!s.contains("alice") && !s.contains("s3cr3t"), "{s}");
        assert!(s.contains("http://tv.example:8080/<user>/<pass>/1234.ts failed"), "{s}");
        let bare = scrub_sensitive("http://tv.example/alice/s3cr3t/1234");
        assert!(!bare.contains("s3cr3t"), "{bare}");
        // A placeholder is left as it is.
        let done = scrub_sensitive("http://tv.example/live/<user>/<pass>/1.ts");
        assert_eq!(done, "http://tv.example/live/<user>/<pass>/1.ts");
    }

    #[test]
    fn masks_basic_auth_and_cookies() {
        let s = scrub_sensitive("Authorization: Basic YWxpY2U6czNjcjN0");
        assert!(!s.contains("YWxpY2U6czNjcjN0"), "{s}");
        assert!(s.contains("Authorization: Basic <redacted>"), "{s}");
        let c = scrub_sensitive("http-header-fields=Cookie: session=abc123; theme=dark,Origin: https://x");
        assert!(!c.contains("abc123"), "{c}");
        assert!(c.contains("Cookie: <redacted>,Origin: https://x"), "{c}");
        let sc = scrub_sensitive("Set-Cookie: sid=zzz999; HttpOnly");
        assert!(!sc.contains("zzz999"), "{sc}");
    }

    #[test]
    fn masks_json_credential_fields() {
        let s = scrub_sensitive(r#"{"user_info":{"username":"alice","password":"s3cr3t","status":"Active"}}"#);
        assert!(!s.contains("alice") && !s.contains("s3cr3t"), "{s}");
        assert!(s.contains(r#""status":"Active""#), "{s}");
    }

    #[test]
    fn reqwest_errors_lose_their_url() {
        // A connection to a port that was just freed is refused at once, giving a reqwest::Error
        // that carries the URL.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let err = rt
            .block_on(async {
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(5))
                    .build()
                    .unwrap();
                client.get(format!("http://127.0.0.1:{port}/live/alice/s3cr3t/1.ts")).send().await
            })
            .expect_err("a freed port refuses");
        assert!(err.to_string().contains("s3cr3t"), "reqwest puts the URL in its message");
        let app: crate::error::AppError = err.into();
        let text = app.to_string();
        assert!(!text.contains("s3cr3t") && !text.contains("alice") && !text.contains("127.0.0.1"), "{text}");
        assert!(text.starts_with("Network error: "), "{text}");
        let ipc = serde_json::to_string(&crate::error::AppError::Invalid(
            "bad url http://tv.example/live/alice/s3cr3t/1.ts".into(),
        ))
        .unwrap();
        assert!(!ipc.contains("s3cr3t"), "{ipc}");
    }

    #[test]
    fn masks_the_live_share_token() {
        let line = "Playing http://127.0.0.1:51234/s/0123456789abcdef0123456789abcdef/rec/rec_1";
        assert_eq!(scrub_log_line(line), "Playing http://127.0.0.1:51234/s/<token>/rec/rec_1");
    }

    #[test]
    fn masks_bearer_and_tv_token_and_collapses_whitespace() {
        let raw = "Header\n  Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abc\t  &tvToken=secret_tv_tok ";
        let cleaned = scrub_log_line(raw);
        assert!(!cleaned.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!cleaned.contains("secret_tv_tok"));
        assert!(cleaned.contains("Authorization: Bearer <redacted>"));
        assert!(cleaned.contains("tvToken=<redacted>"));
        assert!(!cleaned.contains('\n'));
        assert!(!cleaned.contains("  "));
    }

    #[test]
    fn disk_log_truncates_to_300_lines_and_reloads() {
        let path = std::env::temp_dir().join(format!(
            "echostream_disk_log_test_{}_{}.txt",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&path);

        {
            let log = DiskPlaybackLog::open(path.clone());
            for i in 0..350 {
                log.push(&format!("entry-{i:03}"));
            }
            log.flush();

            let mem_lines = log.lines();
            assert_eq!(mem_lines.len(), PLAYBACK_LOG_MAX_LINES);
            assert!(mem_lines.first().unwrap().ends_with("entry-050"));
            assert!(mem_lines.last().unwrap().ends_with("entry-349"));

            let disk_content = std::fs::read_to_string(&path).unwrap();
            let disk_lines: Vec<&str> = disk_content.lines().collect();
            assert_eq!(disk_lines.len(), PLAYBACK_LOG_MAX_LINES);
            assert!(disk_lines.first().unwrap().ends_with("entry-050"));
            assert!(disk_lines.last().unwrap().ends_with("entry-349"));
        }

        let reloaded = DiskPlaybackLog::open(path.clone());
        let reloaded_lines = reloaded.lines();
        assert_eq!(reloaded_lines.len(), PLAYBACK_LOG_MAX_LINES);
        assert!(reloaded_lines.first().unwrap().ends_with("entry-050"));
        assert!(reloaded_lines.last().unwrap().ends_with("entry-349"));

        let _ = std::fs::remove_file(&path);
    }
}
