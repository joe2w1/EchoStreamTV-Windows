//! External player handoff (P4-10): the stream that is playing (or failed) goes to mpv or VLC.
//!
//! mpv is started idle with a JSON IPC named pipe and VLC with its rc interface on
//! 127.0.0.1. The stream URL and its headers go over that channel, never on the command line,
//! where any process can read them (`Get-CimInstance Win32_Process`). While the player runs its
//! position is read every 5 s into the resume storage, and once more when it closes. One
//! session at a time: a new handoff closes the previous player (3 s to quit, then killed).
//!
//! After IPTVnator's `mpv-session.service.ts`, `mpv-position-polling.ts`, `vlc-rc.ts` and
//! `vlc-session.service.ts`, except that IPTVnator passes the URL to VLC on its command line.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use crate::error::{AppError, AppResult};
use crate::models::VodResumeEntry;

/// How often a running player's position is read and saved.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// How long a player has to quit before it is killed.
pub const GRACEFUL_CLOSE: Duration = Duration::from_secs(3);
/// How long a started player has to open its control channel.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// One request on the control channel.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// The frontend's resume rules (`vodContinuity.ts`): positions under 10 s are not saved, and a
/// title is finished at 95 % or within its last 120 s.
const MIN_RESUME_SEC: f64 = 10.0;
const FINISHED_FRACTION: f64 = 0.95;
const FINISHED_TAIL_SEC: f64 = 120.0;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn is_finished(position_sec: f64, duration_sec: f64) -> bool {
    duration_sec > 0.0
        && (position_sec >= duration_sec * FINISHED_FRACTION || duration_sec - position_sec <= FINISHED_TAIL_SEC)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayerKind {
    Mpv,
    Vlc,
}

impl PlayerKind {
    pub fn exe_name(self) -> &'static str {
        match self {
            PlayerKind::Mpv => "mpv.exe",
            PlayerKind::Vlc => "vlc.exe",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PlayerKind::Mpv => "mpv",
            PlayerKind::Vlc => "VLC",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mpv" => Some(PlayerKind::Mpv),
            "vlc" => Some(PlayerKind::Vlc),
            _ => None,
        }
    }
}

/// Stored under its own settings key, not in `PlaybackSettings`: a backup restore writes
/// those, and these paths name a program the app starts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExternalPlayerSettings {
    /// "auto" (mpv if found, else VLC), "mpv" or "vlc".
    pub preferred: String,
    pub mpv_path: String,
    pub vlc_path: String,
}

impl Default for ExternalPlayerSettings {
    fn default() -> Self {
        Self { preferred: "auto".into(), mpv_path: String::new(), vlc_path: String::new() }
    }
}

impl ExternalPlayerSettings {
    /// Checks the paths (see `configured_path`) and the preference; returns the stored form.
    pub fn validated(&self) -> AppResult<Self> {
        let preferred = match self.preferred.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => "auto".to_string(),
            "mpv" => "mpv".to_string(),
            "vlc" => "vlc".to_string(),
            other => return Err(AppError::Invalid(format!("Unknown external player '{other}'"))),
        };
        configured_path(PlayerKind::Mpv, &self.mpv_path)?;
        configured_path(PlayerKind::Vlc, &self.vlc_path)?;
        Ok(Self { preferred, mpv_path: self.mpv_path.trim().into(), vlc_path: self.vlc_path.trim().into() })
    }

    pub fn path_for(&self, kind: PlayerKind) -> &str {
        match kind {
            PlayerKind::Mpv => &self.mpv_path,
            PlayerKind::Vlc => &self.vlc_path,
        }
    }
}

/// A path entered in Settings: empty, or the full path of an existing `mpv.exe` / `vlc.exe`.
/// Only those file names, so a changed setting cannot make the app start another program.
pub fn configured_path(kind: PlayerKind, raw: &str) -> AppResult<Option<PathBuf>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let p = PathBuf::from(raw);
    let named_right = p
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(kind.exe_name()));
    if !p.is_absolute() || !named_right {
        return Err(AppError::Invalid(format!(
            "The {} path must be the full path of {}",
            kind.label(),
            kind.exe_name()
        )));
    }
    if !p.is_file() {
        return Err(AppError::Invalid(format!("{} was not found at {}", kind.exe_name(), raw)));
    }
    Ok(Some(p))
}

/// Where a player is looked for after the configured path: each absolute PATH entry, then
/// the usual install folders.
pub fn candidates(kind: PlayerKind) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.is_absolute() {
                out.push(dir.join(kind.exe_name()));
            }
        }
    }
    let env_dir = |k: &str| std::env::var_os(k).map(PathBuf::from);
    match kind {
        PlayerKind::Mpv => {
            if let Some(pf) = env_dir("ProgramFiles") {
                out.push(pf.join("mpv").join("mpv.exe"));
            }
            if let Some(la) = env_dir("LOCALAPPDATA") {
                out.push(la.join("Programs").join("mpv").join("mpv.exe"));
            }
            if let Some(home) = env_dir("USERPROFILE") {
                out.push(home.join("scoop").join("apps").join("mpv").join("current").join("mpv.exe"));
            }
            if let Some(pd) = env_dir("ProgramData") {
                out.push(pd.join("chocolatey").join("bin").join("mpv.exe"));
            }
        }
        PlayerKind::Vlc => {
            for k in ["ProgramFiles", "ProgramFiles(x86)"] {
                if let Some(pf) = env_dir(k) {
                    out.push(pf.join("VideoLAN").join("VLC").join("vlc.exe"));
                }
            }
        }
    }
    out
}

pub fn discover(kind: PlayerKind, configured: &str) -> Option<PathBuf> {
    if let Ok(Some(p)) = configured_path(kind, configured) {
        return Some(p);
    }
    candidates(kind).into_iter().find(|p| p.is_file())
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalPlayersFound {
    pub mpv: Option<String>,
    pub vlc: Option<String>,
    pub preferred: String,
}

pub fn find_players(settings: &ExternalPlayerSettings) -> ExternalPlayersFound {
    let show = |p: Option<PathBuf>| p.map(|p| p.display().to_string());
    ExternalPlayersFound {
        mpv: show(discover(PlayerKind::Mpv, &settings.mpv_path)),
        vlc: show(discover(PlayerKind::Vlc, &settings.vlc_path)),
        preferred: settings.preferred.clone(),
    }
}

/// The player to use: the one asked for, else the preferred one, else mpv, then VLC.
pub fn choose_player(
    settings: &ExternalPlayerSettings,
    asked: Option<PlayerKind>,
) -> AppResult<(PlayerKind, PathBuf)> {
    let order: Vec<PlayerKind> = match asked.or_else(|| PlayerKind::parse(&settings.preferred)) {
        Some(k) => vec![k],
        None => vec![PlayerKind::Mpv, PlayerKind::Vlc],
    };
    for k in &order {
        if let Some(p) = discover(*k, settings.path_for(*k)) {
            return Ok((*k, p));
        }
    }
    let names: Vec<&str> = order.iter().map(|k| k.label()).collect();
    Err(AppError::Invalid(format!(
        "{} was not found. Install it, or set its path in Settings › Playback",
        names.join(" or ")
    )))
}

/// What is handed to the player.
#[derive(Debug, Clone)]
pub struct HandoffMedia {
    pub url: String,
    pub title: String,
    pub user_agent: String,
    pub referrer: String,
    pub extra_headers: Vec<(String, String)>,
    pub start_sec: Option<f64>,
}

fn has_control_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

/// The mpv IPC requests that set up and load the media, in order.
pub fn mpv_load_requests(m: &HandoffMedia) -> Vec<Value> {
    let mut out = Vec::new();
    if !m.user_agent.is_empty() {
        out.push(json!(["set_property", "user-agent", m.user_agent]));
    }
    if !m.referrer.is_empty() {
        out.push(json!(["set_property", "referrer", m.referrer]));
    }
    let fields: Vec<String> = m.extra_headers.iter().map(|(k, v)| format!("{k}: {v}")).collect();
    if !fields.is_empty() {
        out.push(json!(["set_property", "http-header-fields", fields]));
    }
    if !m.title.is_empty() {
        out.push(json!(["set_property", "force-media-title", m.title]));
    }
    if let Some(s) = m.start_sec.filter(|s| *s >= 1.0) {
        out.push(json!(["set_property", "start", format!("{}", s.floor() as i64)]));
    }
    out.push(json!(["loadfile", m.url, "replace"]));
    out
}

/// VLC's rc `add` line: the URL, then item options. Values are quoted, and anything that
/// could end the line or the quote is refused or dropped, so no value can add a command.
pub fn vlc_add_line(m: &HandoffMedia) -> AppResult<String> {
    if m.url.is_empty() || has_control_chars(&m.url) || m.url.contains('"') {
        return Err(AppError::Invalid("This stream's URL cannot be handed to VLC".into()));
    }
    // A downloaded file (P4-11) is a Windows path: VLC takes a path as it is, so "%20" there
    // would not be a space. A file:/// URL is percent-encoded, like a stream URL.
    let url = match local_file_url(&m.url) {
        Some(u) => u,
        None => m.url.replace(' ', "%20"),
    };
    let opt = |name: &str, v: &str| -> Option<String> {
        let v: String = v.chars().filter(|c| !c.is_control() && *c != '"').collect();
        let v = v.trim();
        (!v.is_empty()).then(|| format!(" :{name}=\"{v}\""))
    };
    let mut line = format!("add {url}");
    if let Some(s) = m.start_sec.filter(|s| *s >= 1.0) {
        line.push_str(&format!(" :start-time={}", s.floor() as i64));
    }
    line.extend(opt("http-user-agent", &m.user_agent));
    line.extend(opt("http-referrer", &m.referrer));
    line.extend(opt("meta-title", &m.title));
    Ok(line)
}

/// `file:///` URL of an absolute Windows path (`C:\…`, `C:/…` or `\\server\share\…`).
fn local_file_url(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let drive = b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    let unc = s.starts_with("\\\\");
    if !drive && !unc {
        return None;
    }
    let path = s.replace('/', "\\");
    url::Url::from_file_path(&path).ok().map(String::from)
}

/// The last line of an rc answer that is a number (VLC prints status lines in between).
pub fn rc_number(answer: &str) -> Option<f64> {
    answer
        .lines()
        .map(|l| l.trim().trim_start_matches('>').trim())
        .filter(|l| !l.is_empty())
        .filter_map(|l| l.parse::<f64>().ok())
        .next_back()
}

// --- Control channels ---

#[cfg(windows)]
type PipeReader = tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeClient>;
#[cfg(windows)]
type PipeWriter = tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeClient>;

/// mpv's JSON IPC: one JSON object per line, answers matched by `request_id`, events between.
#[cfg(windows)]
pub struct MpvIpc {
    reader: BufReader<PipeReader>,
    writer: PipeWriter,
    next_id: u64,
    eof_seen: bool,
}

#[cfg(windows)]
impl MpvIpc {
    pub async fn connect(pipe: &str, child: Option<&mut Child>) -> AppResult<Self> {
        use tokio::net::windows::named_pipe::ClientOptions;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut child = child;
        loop {
            match ClientOptions::new().open(pipe) {
                Ok(client) => {
                    let (r, w) = tokio::io::split(client);
                    return Ok(Self { reader: BufReader::new(r), writer: w, next_id: 1, eof_seen: false });
                }
                Err(e) if e.raw_os_error() == Some(2) || e.raw_os_error() == Some(231) => {}
                Err(e) => return Err(AppError::Io(e)),
            }
            if let Some(c) = child.as_deref_mut() {
                if let Ok(Some(status)) = c.try_wait() {
                    return Err(AppError::Invalid(format!("mpv closed as it started ({status})")));
                }
            }
            if Instant::now() >= deadline {
                return Err(AppError::Invalid("mpv did not open its control pipe".into()));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn request(&mut self, command: Value) -> AppResult<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({ "command": command, "request_id": id }).to_string() + "\n";
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            self.writer.write_all(line.as_bytes()).await?;
            self.writer.flush().await?;
            loop {
                let mut buf = String::new();
                if self.reader.read_line(&mut buf).await? == 0 {
                    return Err(AppError::Invalid("mpv closed its control pipe".into()));
                }
                let Ok(v) = serde_json::from_str::<Value>(&buf) else { continue };
                if v.get("event").and_then(Value::as_str) == Some("end-file")
                    && v.get("reason").and_then(Value::as_str) == Some("eof")
                {
                    self.eof_seen = true;
                }
                if v.get("request_id").and_then(Value::as_u64) == Some(id) {
                    return match v.get("error").and_then(Value::as_str) {
                        Some("success") => Ok(v.get("data").cloned().unwrap_or(Value::Null)),
                        Some(err) => Err(AppError::Invalid(format!("mpv: {err}"))),
                        None => Err(AppError::Invalid("mpv: malformed answer".into())),
                    };
                }
            }
        })
        .await
        .map_err(|_| AppError::Invalid("mpv did not answer".into()))?
    }

    async fn number(&mut self, prop: &str) -> Option<f64> {
        self.request(json!(["get_property", prop])).await.ok().and_then(|v| v.as_f64())
    }
}

/// VLC's rc interface over TCP: a line per command. VLC 3 with `--rc-quiet` sends no greeting
/// and no prompt, so an answer is read until the line expected arrives (a number for
/// `get_time`), or briefly for commands that answer nothing. Status lines VLC prints between
/// answers are skipped, and never logged: they can quote the URL.
pub struct VlcRc {
    stream: tokio::net::TcpStream,
}

/// How long a command that answers nothing is given to answer anyway.
const RC_QUIET_WAIT: Duration = Duration::from_millis(300);

impl VlcRc {
    pub async fn connect(port: u16, child: Option<&mut Child>) -> AppResult<Self> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut child = child;
        loop {
            if let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                return Ok(Self { stream });
            }
            if let Some(c) = child.as_deref_mut() {
                if let Ok(Some(status)) = c.try_wait() {
                    return Err(AppError::Invalid(format!("VLC closed as it started ({status})")));
                }
            }
            if Instant::now() >= deadline {
                return Err(AppError::Invalid("VLC did not open its control port".into()));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// Drops what VLC printed since the last command (status lines).
    fn drain(&mut self) -> AppResult<()> {
        let mut chunk = [0u8; 4096];
        loop {
            match self.stream.try_read(&mut chunk) {
                Ok(0) => return Err(AppError::Invalid("VLC closed its control port".into())),
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(AppError::Io(e)),
            }
        }
    }

    /// Sends `line`; reads until `done` accepts what came back, a prompt ("> ", older VLC), or
    /// `wait` passes. Returns what came back.
    async fn send(&mut self, line: &str, done: fn(&str) -> bool, wait: Duration) -> AppResult<String> {
        if has_control_chars(line) {
            return Err(AppError::Invalid("refused an rc command with a line break".into()));
        }
        self.drain()?;
        self.stream.write_all(format!("{line}\n").as_bytes()).await?;
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + wait;
        let mut chunk = [0u8; 4096];
        loop {
            let read = tokio::time::timeout_at(deadline, self.stream.read(&mut chunk)).await;
            match read {
                Err(_) => break, // the wait passed
                Ok(Ok(0)) => {
                    if out.is_empty() {
                        return Err(AppError::Invalid("VLC closed its control port".into()));
                    }
                    break;
                }
                Ok(Ok(n)) => {
                    out.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&out);
                    if text.ends_with("> ") || done(&text) {
                        break;
                    }
                }
                Ok(Err(e)) => return Err(AppError::Io(e)),
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// A command that answers nothing (`add`, `seek`, `quit`).
    pub async fn command(&mut self, line: &str) -> AppResult<String> {
        self.send(line, |_| false, RC_QUIET_WAIT).await
    }

    /// A command that answers a number (`get_time`, `get_length`).
    pub async fn number(&mut self, line: &str) -> Option<f64> {
        let answer = self.send(line, |t| rc_number(t).is_some() && t.ends_with('\n'), REQUEST_TIMEOUT).await.ok()?;
        rc_number(&answer)
    }
}

enum Control {
    #[cfg(windows)]
    Mpv(MpvIpc),
    Vlc(VlcRc),
}

impl Control {
    /// (position, duration) once the media plays.
    async fn position(&mut self) -> Option<(f64, f64)> {
        match self {
            #[cfg(windows)]
            Control::Mpv(ipc) => {
                let pos = ipc.number("time-pos").await?;
                let dur = ipc.number("duration").await.unwrap_or(0.0);
                Some((pos, dur))
            }
            Control::Vlc(rc) => {
                let pos = rc.number("get_time").await?;
                let dur = rc.number("get_length").await.unwrap_or(0.0);
                Some((pos, dur))
            }
        }
    }

    async fn seek(&mut self, sec: f64) -> AppResult<()> {
        match self {
            #[cfg(windows)]
            Control::Mpv(ipc) => ipc.request(json!(["set_property", "time-pos", sec])).await.map(|_| ()),
            Control::Vlc(rc) => rc.command(&format!("seek {}", sec.floor() as i64)).await.map(|_| ()),
        }
    }

    async fn quit(&mut self) {
        match self {
            #[cfg(windows)]
            Control::Mpv(ipc) => {
                let _ = ipc.request(json!(["quit"])).await;
            }
            Control::Vlc(rc) => {
                let _ = rc.command("quit").await;
            }
        }
    }

    fn eof_seen(&self) -> bool {
        match self {
            #[cfg(windows)]
            Control::Mpv(ipc) => ipc.eof_seen,
            Control::Vlc(_) => false,
        }
    }
}

// --- Sessions ---

/// Where a session reports to: the resume storage, the UI and the player log.
pub trait ExternalSink: Send + Sync + 'static {
    fn save_progress(&self, entry: VodResumeEntry);
    /// Called once, after the last save, with everything written.
    fn ended(&self, ended: ExternalEnded);
    fn log(&self, line: &str);
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalStatus {
    pub running: bool,
    pub player: String,
    pub pid: u32,
    pub title: String,
    pub item_key: String,
    pub position_sec: f64,
    pub duration_sec: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalEnded {
    pub player: String,
    pub title: String,
    pub item_key: String,
    pub position_sec: f64,
    pub duration_sec: f64,
    pub finished: bool,
    /// The position went to the resume storage (a VOD title, played at least 10 s).
    pub saved: bool,
}

struct Running {
    close_tx: Option<oneshot::Sender<()>>,
    done_rx: oneshot::Receiver<()>,
    seek_tx: tokio::sync::mpsc::UnboundedSender<f64>,
}

#[derive(Default)]
pub struct ExternalPlayers {
    /// Launches one at a time (IPTVnator's `mpv-launch-queue.ts`).
    launch_lock: AsyncMutex<()>,
    running: Mutex<Option<Running>>,
    status: Arc<Mutex<ExternalStatus>>,
}

impl ExternalPlayers {
    pub fn status(&self) -> ExternalStatus {
        self.status.lock().clone()
    }

    /// Asks the running player to quit, kills it after 3 s, and waits for its last save.
    pub async fn close(&self) {
        let running = self.running.lock().take();
        if let Some(mut r) = running {
            if let Some(tx) = r.close_tx.take() {
                let _ = tx.send(());
            }
            let _ = tokio::time::timeout(GRACEFUL_CLOSE + Duration::from_secs(3), &mut r.done_rx).await;
        }
    }

    /// Moves the running player (debug builds only expose this, for tests).
    pub fn seek(&self, sec: f64) -> AppResult<()> {
        let running = self.running.lock();
        let r = running.as_ref().ok_or_else(|| AppError::Invalid("No external player is running".into()))?;
        r.seek_tx.send(sec).map_err(|_| AppError::Invalid("The external player has closed".into()))
    }

    /// Starts `kind` on `media`. Resolves once the player has the media; the session then runs
    /// until the player closes or another handoff replaces it.
    pub async fn launch(
        &self,
        kind: PlayerKind,
        exe: &Path,
        media: HandoffMedia,
        resume: Option<VodResumeEntry>,
        sink: Arc<dyn ExternalSink>,
    ) -> AppResult<ExternalStatus> {
        let _queue = self.launch_lock.lock().await;
        self.close().await;

        let t0 = Instant::now();
        let (mut child, control) = match kind {
            PlayerKind::Mpv => start_mpv(exe, &media).await?,
            PlayerKind::Vlc => start_vlc(exe, &media).await?,
        };
        let pid = child.id().unwrap_or(0);
        sink.log(&format!(
            "External player: {} started (pid {pid}) and given the media in {} ms{}",
            kind.label(),
            t0.elapsed().as_millis(),
            media.start_sec.filter(|s| *s >= 1.0).map(|s| format!(", from {}", fmt_clock(s))).unwrap_or_default()
        ));
        let item_key = resume.as_ref().map(|r| r.item_key.clone()).unwrap_or_default();
        *self.status.lock() = ExternalStatus {
            running: true,
            player: kind.label().into(),
            pid,
            title: media.title.clone(),
            item_key,
            position_sec: media.start_sec.unwrap_or(0.0),
            duration_sec: 0.0,
        };

        let (close_tx, close_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        let (seek_tx, seek_rx) = tokio::sync::mpsc::unbounded_channel();
        let status = Arc::clone(&self.status);
        let title = media.title.clone();
        let start = media.start_sec.unwrap_or(0.0);
        tokio::spawn(async move {
            run_session(kind, &mut child, control, close_rx, seek_rx, resume, title, start, status, sink).await;
            let _ = done_tx.send(());
        });
        *self.running.lock() = Some(Running { close_tx: Some(close_tx), done_rx, seek_tx });
        Ok(self.status())
    }
}

fn fmt_clock(sec: f64) -> String {
    let s = sec.max(0.0).floor() as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

fn spawn_player(exe: &Path, args: &[String]) -> AppResult<Child> {
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(false);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.spawn().map_err(|e| AppError::Invalid(format!("Could not start {}: {e}", exe.display())))
}

async fn kill_quietly(child: &mut Child) {
    let _ = child.kill().await;
}

#[cfg(windows)]
async fn start_mpv(exe: &Path, media: &HandoffMedia) -> AppResult<(Child, Control)> {
    let pipe = format!(r"\\.\pipe\echostream-mpv-{}", uuid::Uuid::new_v4().simple());
    let args = vec![
        "--idle=once".to_string(),
        "--force-window=yes".to_string(),
        format!("--input-ipc-server={pipe}"),
        "--save-position-on-quit=no".to_string(),
        "--resume-playback=no".to_string(),
        "--no-terminal".to_string(),
    ];
    let mut child = spawn_player(exe, &args)?;
    let mut ipc = match MpvIpc::connect(&pipe, Some(&mut child)).await {
        Ok(ipc) => ipc,
        Err(e) => {
            kill_quietly(&mut child).await;
            return Err(e);
        }
    };
    for req in mpv_load_requests(media) {
        if let Err(e) = ipc.request(req).await {
            kill_quietly(&mut child).await;
            return Err(e);
        }
    }
    Ok((child, Control::Mpv(ipc)))
}

#[cfg(not(windows))]
async fn start_mpv(_exe: &Path, _media: &HandoffMedia) -> AppResult<(Child, Control)> {
    Err(AppError::Invalid("mpv handoff needs Windows".into()))
}

async fn start_vlc(exe: &Path, media: &HandoffMedia) -> AppResult<(Child, Control)> {
    let add = vlc_add_line(media)?;
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let args = vec![
        "--extraintf=rc".to_string(),
        format!("--rc-host=127.0.0.1:{port}"),
        "--rc-quiet".to_string(),
        // Not handed to a VLC that is already open (it would not have this control port).
        "--no-one-instance".to_string(),
        "--no-playlist-enqueue".to_string(),
        // VLC keeps recently played MRLs in its own settings: not this URL.
        "--no-qt-recentplay".to_string(),
        "--no-qt-privacy-ask".to_string(),
        "--play-and-exit".to_string(),
    ];
    let mut child = spawn_player(exe, &args)?;
    let mut rc = match VlcRc::connect(port, Some(&mut child)).await {
        Ok(rc) => rc,
        Err(e) => {
            kill_quietly(&mut child).await;
            return Err(e);
        }
    };
    if let Err(e) = rc.command(&add).await {
        kill_quietly(&mut child).await;
        return Err(e);
    }
    Ok((child, Control::Vlc(rc)))
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    kind: PlayerKind,
    child: &mut Child,
    mut control: Control,
    mut close_rx: oneshot::Receiver<()>,
    mut seek_rx: tokio::sync::mpsc::UnboundedReceiver<f64>,
    resume: Option<VodResumeEntry>,
    title: String,
    start_sec: f64,
    status: Arc<Mutex<ExternalStatus>>,
    sink: Arc<dyn ExternalSink>,
) {
    let mut last: Option<(f64, f64)> = None;
    // The first read soon after the start, then every POLL_INTERVAL.
    let mut next_poll = Instant::now() + Duration::from_secs(1);
    let closed_by_app = loop {
        if close_rx.try_recv().is_ok() {
            break true;
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            break false;
        }
        while let Ok(sec) = seek_rx.try_recv() {
            if control.seek(sec).await.is_ok() {
                next_poll = Instant::now() + Duration::from_millis(500);
            }
        }
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + POLL_INTERVAL;
            if let Some((pos, dur)) = control.position().await {
                last = Some((pos, dur));
                {
                    let mut st = status.lock();
                    st.position_sec = pos;
                    st.duration_sec = dur;
                }
                if let Some(entry) = resume.as_ref().filter(|_| pos >= MIN_RESUME_SEC) {
                    sink.save_progress(entry_at(entry, pos, dur, is_finished(pos, dur)));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };

    if closed_by_app {
        // A last read, then quit; killed if it has not closed within 3 s.
        if let Some(p) = control.position().await {
            last = Some(p);
        }
        control.quit().await;
        if tokio::time::timeout(GRACEFUL_CLOSE, child.wait()).await.is_err() {
            sink.log(&format!("External player: {} did not quit within 3 s; killed", kind.label()));
            kill_quietly(child).await;
        }
    }

    let (pos, dur) = last.unwrap_or((start_sec, 0.0));
    let finished = is_finished(pos, dur) || control.eof_seen();
    let saved = match resume.as_ref() {
        Some(entry) if pos >= MIN_RESUME_SEC || finished => {
            sink.save_progress(entry_at(entry, pos, dur, finished));
            true
        }
        _ => false,
    };
    {
        let mut st = status.lock();
        st.running = false;
        st.position_sec = pos;
        st.duration_sec = dur;
    }
    sink.log(&format!(
        "External player: {} closed at {}{}{}",
        kind.label(),
        fmt_clock(pos),
        if dur > 0.0 { format!(" of {}", fmt_clock(dur)) } else { String::new() },
        if saved { "; position saved" } else { "" }
    ));
    sink.ended(ExternalEnded {
        player: kind.label().into(),
        title,
        item_key: resume.map(|r| r.item_key).unwrap_or_default(),
        position_sec: pos,
        duration_sec: dur,
        finished,
        saved,
    });
}

fn entry_at(entry: &VodResumeEntry, pos: f64, dur: f64, finished: bool) -> VodResumeEntry {
    let mut e = entry.clone();
    e.position_sec = pos;
    if dur > 0.0 {
        e.duration_sec = dur;
    }
    e.finished = finished;
    e.updated_at_ms = chrono::Utc::now().timestamp_millis();
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media() -> HandoffMedia {
        HandoffMedia {
            url: "http://h.example/movie/user/pass/1.mkv".into(),
            title: "A \"Film\"".into(),
            user_agent: "Mozilla/5.0 (Windows NT 10.0)".into(),
            referrer: "http://ref.example/".into(),
            extra_headers: vec![("X-Token".into(), "abc".into())],
            start_sec: Some(600.4),
        }
    }

    #[test]
    fn finished_matches_the_frontend_rule() {
        assert!(!is_finished(100.0, 0.0));
        assert!(is_finished(950.0, 1000.0));
        assert!(is_finished(3500.0, 3600.0)); // within the last 120 s
        assert!(!is_finished(1500.0, 3600.0));
    }

    #[test]
    fn mpv_gets_headers_and_the_start_before_the_file() {
        let reqs = mpv_load_requests(&media());
        let names: Vec<String> = reqs.iter().map(|r| r[1].as_str().unwrap_or("").to_string()).collect();
        assert_eq!(names, ["user-agent", "referrer", "http-header-fields", "force-media-title", "start", "http://h.example/movie/user/pass/1.mkv"]);
        assert_eq!(reqs[2][2], json!(["X-Token: abc"]));
        assert_eq!(reqs[4][2], json!("600"));
        assert_eq!(reqs.last().unwrap(), &json!(["loadfile", "http://h.example/movie/user/pass/1.mkv", "replace"]));
        let mut live = media();
        live.start_sec = None;
        live.user_agent.clear();
        assert!(!mpv_load_requests(&live).iter().any(|r| r[1] == "start" || r[1] == "user-agent"));
    }

    #[test]
    fn the_vlc_add_line_quotes_values_and_refuses_line_breaks() {
        let line = vlc_add_line(&media()).unwrap();
        assert_eq!(
            line,
            "add http://h.example/movie/user/pass/1.mkv :start-time=600 :http-user-agent=\"Mozilla/5.0 (Windows NT 10.0)\" :http-referrer=\"http://ref.example/\" :meta-title=\"A Film\""
        );
        let mut bad = media();
        bad.url = "http://h.example/a\nquit".into();
        assert!(vlc_add_line(&bad).is_err());
        let mut sneaky = media();
        sneaky.user_agent = "UA\r\nshutdown".into();
        let l = vlc_add_line(&sneaky).unwrap();
        assert!(!l.contains('\n') && !l.contains('\r') && l.contains(":http-user-agent=\"UAshutdown\""));
        let mut spaced = media();
        spaced.url = "http://h.example/a b.mkv".into();
        assert!(vlc_add_line(&spaced).unwrap().starts_with("add http://h.example/a%20b.mkv "));
        // P4-11: a downloaded file
        let mut local = media();
        local.url = r"C:\Users\Me\EchoStreamTV\downloads\Mock Movie #2 (1).mkv".into();
        assert!(vlc_add_line(&local)
            .unwrap()
            .starts_with("add file:///C:/Users/Me/EchoStreamTV/downloads/Mock%20Movie%20%232%20(1).mkv :start-time=600"));
        assert_eq!(local_file_url("http://h.example/x"), None);
    }

    #[test]
    fn rc_numbers_skip_status_lines_and_the_prompt() {
        assert_eq!(rc_number("status change: ( play state: 3 )\r\n612\r\n> "), Some(612.0));
        assert_eq!(rc_number("> 25\r\n> "), Some(25.0));
        assert_eq!(rc_number("\r\n> "), None);
    }

    #[test]
    fn a_configured_path_must_be_an_existing_player_exe() {
        let dir = tempfile::tempdir().unwrap();
        let mpv = dir.path().join("mpv.exe");
        std::fs::write(&mpv, b"").unwrap();
        let other = dir.path().join("calc.exe");
        std::fs::write(&other, b"").unwrap();
        assert_eq!(configured_path(PlayerKind::Mpv, "").unwrap(), None);
        assert_eq!(configured_path(PlayerKind::Mpv, mpv.to_str().unwrap()).unwrap(), Some(mpv.clone()));
        assert!(configured_path(PlayerKind::Mpv, other.to_str().unwrap()).is_err());
        assert!(configured_path(PlayerKind::Vlc, mpv.to_str().unwrap()).is_err());
        assert!(configured_path(PlayerKind::Mpv, "mpv.exe").is_err()); // relative
        assert!(configured_path(PlayerKind::Mpv, dir.path().join("x").join("mpv.exe").to_str().unwrap()).is_err());
        let s = ExternalPlayerSettings { preferred: "MPV".into(), mpv_path: format!(" {} ", mpv.display()), vlc_path: String::new() };
        let v = s.validated().unwrap();
        assert_eq!(v.preferred, "mpv");
        assert_eq!(v.mpv_path, mpv.display().to_string());
        assert!(ExternalPlayerSettings { preferred: "winamp".into(), ..Default::default() }.validated().is_err());
        // the configured path wins over PATH and the install folders
        assert_eq!(discover(PlayerKind::Mpv, mpv.to_str().unwrap()), Some(mpv));
    }

    #[test]
    fn candidates_skip_relative_path_entries() {
        for c in candidates(PlayerKind::Vlc) {
            assert!(c.is_absolute(), "{}", c.display());
        }
        assert!(candidates(PlayerKind::Vlc).iter().any(|c| c.ends_with("VideoLAN/VLC/vlc.exe")));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn the_mpv_ipc_matches_answers_and_notes_the_end_of_file() {
        use tokio::net::windows::named_pipe::ServerOptions;
        let name = format!(r"\\.\pipe\echostream-mpv-test-{}", uuid::Uuid::new_v4().simple());
        let server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
        let srv = tokio::spawn(async move {
            server.connect().await.unwrap();
            let (r, mut w) = tokio::io::split(server);
            let mut lines = BufReader::new(r).lines();
            while let Some(l) = lines.next_line().await.unwrap() {
                let v: Value = serde_json::from_str(&l).unwrap();
                let id = v["request_id"].as_u64().unwrap();
                let out = match v["command"][1].as_str() {
                    Some("time-pos") => format!(
                        "{{\"event\":\"end-file\",\"reason\":\"eof\"}}\n{{\"data\":1499.5,\"request_id\":{id},\"error\":\"success\"}}\n"
                    ),
                    Some("nope") => format!("{{\"request_id\":{id},\"error\":\"property not found\"}}\n"),
                    _ => format!("{{\"data\":null,\"request_id\":{id},\"error\":\"success\"}}\n"),
                };
                w.write_all(out.as_bytes()).await.unwrap();
            }
        });
        let mut ipc = MpvIpc::connect(&name, None).await.unwrap();
        assert_eq!(ipc.request(json!(["set_property", "start", "600"])).await.unwrap(), Value::Null);
        assert_eq!(ipc.number("time-pos").await, Some(1499.5));
        assert!(ipc.eof_seen);
        assert!(ipc.request(json!(["get_property", "nope"])).await.is_err());
        drop(ipc);
        let _ = srv.await;
    }

    #[tokio::test]
    async fn the_vlc_rc_reads_answers_without_a_prompt() {
        // VLC 3.0.23 with --rc-quiet: no greeting, no prompt, status lines in between.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut lines = BufReader::new(r).lines();
            let mut seen = Vec::new();
            while let Some(l) = lines.next_line().await.unwrap() {
                let reply: &[u8] = match l.as_str() {
                    "get_time" => b"status change: ( play state: 3 )\r\n1500\r\n",
                    "get_length" => b"> 1800\r\n> ", // an older VLC, with prompts
                    _ => b"status change: ( new input: http://x/y.mkv )\r\n",
                };
                seen.push(l);
                w.write_all(reply).await.unwrap();
            }
            seen
        });
        let mut rc = VlcRc::connect(port, None).await.unwrap();
        let t = Instant::now();
        rc.command("add http://x/y.mkv :start-time=600").await.unwrap();
        assert!(t.elapsed() < Duration::from_secs(1));
        // the status line the add printed is not taken for the answer to get_time
        assert_eq!(rc.number("get_time").await, Some(1500.0));
        assert_eq!(rc.number("get_length").await, Some(1800.0));
        assert!(rc.command("quit\nshutdown").await.is_err());
        drop(rc);
        assert_eq!(srv.await.unwrap(), ["add http://x/y.mkv :start-time=600", "get_time", "get_length"]);
    }
}
