use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};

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
            (
                Regex::new(r"(?i)(Authorization:\s*Bearer\s+)[^\s,;]+").unwrap(),
                "${1}<redacted>",
            ),
        ]
    });

    let mut out = input.to_string();
    for (re, rep) in pats {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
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
            let mut guard = self.lines.lock().unwrap();
            guard.push_back(formatted);
            while guard.len() > PLAYBACK_LOG_MAX_LINES {
                guard.pop_front();
            }
            guard.iter().cloned().collect::<Vec<String>>()
        };
        let _ = self.writer_tx.lock().unwrap().send(WriteMsg::Snapshot(snapshot));
    }

    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().iter().cloned().collect()
    }

    pub fn path(&self) -> &Path {
        &self.file_path
    }

    pub fn flush(&self) {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .writer_tx
            .lock()
            .unwrap()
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
