use std::collections::HashSet;
use parking_lot::Mutex;
use std::sync::OnceLock;

use base64::{engine::general_purpose::STANDARD, Engine};
use hmac::Hmac;
use pbkdf2::pbkdf2;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::error::{AppError, AppResult};
use crate::security::vault;

const PIN_VAULT_KEY: &str = "parental_pin";

/// Credential Manager entry of the PIN record. Debug builds can point it elsewhere with
/// `ECHOSTREAM_DEBUG_PIN_KEY_NAME`, so app tests never set or clear the real PIN.
fn pin_key_name() -> String {
    #[cfg(debug_assertions)]
    if let Ok(name) = std::env::var("ECHOSTREAM_DEBUG_PIN_KEY_NAME") {
        if !name.is_empty() {
            return name;
        }
    }
    PIN_VAULT_KEY.to_string()
}
pub const PIN_LENGTH: usize = 6;
pub const MAX_TRIES: u32 = 5;
pub const LOCKOUT_SECONDS: i64 = 300;
const PBKDF2_ROUNDS: u32 = 120_000;

#[derive(Default)]
struct ParentalSessionState {
    unlocked_scopes: HashSet<String>,
    unlocked_channels: HashSet<String>,
    watching_grace_channel_id: Option<String>,
}

static SESSION: OnceLock<Mutex<ParentalSessionState>> = OnceLock::new();

thread_local! {
    static DOWNLOAD_GRANT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with the channel, title and "vod" locks taken as passed, on this thread only. The
/// download queue uses it for a download that passed them when it was queued in this session,
/// so it still starts when its turn comes after the session relocked (Sprint 12 finding: it
/// failed with a PIN error and Retry asked again). Nothing else is granted: no settings scope,
/// no unlock that playback would see.
pub fn with_download_grant<T>(f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            DOWNLOAD_GRANT.with(|g| g.set(false));
        }
    }
    DOWNLOAD_GRANT.with(|g| g.set(true));
    let _reset = Reset;
    f()
}

fn download_granted() -> bool {
    DOWNLOAD_GRANT.with(|g| g.get())
}

fn download_grant_covers(scope: &str) -> bool {
    scope == "vod" && download_granted()
}

fn session() -> parking_lot::MutexGuard<'static, ParentalSessionState> {
    SESSION
        .get_or_init(|| Mutex::new(ParentalSessionState::default()))
        .lock()
}

pub fn is_pin_set() -> AppResult<bool> {
    Ok(load_record()?.is_some())
}

pub fn mark_unlocked(scope: Option<&str>, channel_id: Option<&str>) {
    let mut st = session();
    if let Some(s) = scope {
        st.unlocked_scopes.insert(s.to_string());
        if s == "settings" {
            st.unlocked_scopes.insert("lock_toggle".to_string());
        }
    }
    if let Some(cid) = channel_id {
        st.unlocked_channels.insert(cid.to_string());
    }
}

pub fn is_channel_unlocked(channel_id: &str) -> bool {
    let st = session();
    st.unlocked_channels.contains(channel_id)
        || st.watching_grace_channel_id.as_deref() == Some(channel_id)
}

pub fn is_scope_unlocked(scope: &str) -> bool {
    session().unlocked_scopes.contains(scope)
}

pub fn set_watching_grace(channel_id: Option<&str>) {
    session().watching_grace_channel_id = channel_id.map(|s| s.to_string());
}

pub fn update_active_watching_channel(channel_id: Option<&str>) {
    let mut st = session();
    if st.watching_grace_channel_id.as_deref() != channel_id {
        st.watching_grace_channel_id = None;
    }
}

pub fn reset_session_unlocks() {
    let mut st = session();
    st.unlocked_scopes.clear();
    st.unlocked_channels.clear();
    st.watching_grace_channel_id = None;
}

pub fn require_channel_access(channel_id: &str, is_locked: bool) -> AppResult<()> {
    if download_granted() {
        return Ok(());
    }
    if is_locked && is_pin_set()? && !is_channel_unlocked(channel_id) {
        return Err(AppError::Security(
            "PIN_REQUIRED: Channel is locked behind Parental PIN.".into(),
        ));
    }
    Ok(())
}

pub fn require_vod_access(item_key: &str, is_locked: bool) -> AppResult<()> {
    if download_granted() {
        return Ok(());
    }
    if is_locked && is_pin_set()? && !is_channel_unlocked(item_key) {
        return Err(AppError::Security(
            "PIN_REQUIRED: Title is locked behind Parental PIN.".into(),
        ));
    }
    Ok(())
}

/// The settings lock (P1-28): with "Lock settings" on and a PIN set, commands that change
/// settings, sources or backups need the `settings` scope, whatever the UI did.
pub fn require_settings_access(db: &crate::db::sqlite::Database) -> AppResult<()> {
    if db.get_display_settings()?.parental_lock_settings && is_pin_set()? {
        return require_scope_access("settings");
    }
    Ok(())
}

pub fn require_scope_access(scope: &str) -> AppResult<()> {
    if download_grant_covers(scope) {
        return Ok(());
    }
    if is_pin_set()? && !is_scope_unlocked(scope) {
        return Err(AppError::Security(
            "PIN_REQUIRED: Parental PIN verification required.".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PinRecord {
    salt_b64: String,
    hash_b64: String,
    failed_tries: u32,
    locked_until_epoch: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParentalStatus {
    pub is_set: bool,
    pub failed_tries: u32,
    pub max_tries: u32,
    pub locked_until_epoch: i64,
    pub remaining_lockout_sec: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinVerifyResult {
    pub ok: bool,
    pub locked_out: bool,
    pub remaining_lockout_sec: i64,
    pub remaining_tries: u32,
}

pub fn is_valid_new_pin(pin: &str) -> bool {
    pin.len() == PIN_LENGTH && pin.bytes().all(|b| b.is_ascii_digit())
}

fn hash_pin(pin: &str, salt: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2::<Hmac<Sha256>>(pin.as_bytes(), salt, PBKDF2_ROUNDS, &mut out)
        .expect("HMAC-SHA256 PBKDF2");
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Held for every read-modify-write of the PIN record (P1-26). Without it, concurrent wrong-PIN
/// calls each read the same `failed_tries` and the lockout never triggers.
static PIN_RECORD_LOCK: Mutex<()> = Mutex::new(());

fn load_record() -> AppResult<Option<PinRecord>> {
    match vault::load_secret(&pin_key_name())? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        None => Ok(None),
    }
}

fn save_record(rec: &PinRecord) -> AppResult<()> {
    let bytes = serde_json::to_vec(rec)?;
    vault::store_secret(&pin_key_name(), &bytes)
}

pub fn get_status(now_epoch: i64) -> AppResult<ParentalStatus> {
    match load_record()? {
        None => Ok(ParentalStatus {
            is_set: false,
            failed_tries: 0,
            max_tries: MAX_TRIES,
            locked_until_epoch: 0,
            remaining_lockout_sec: 0,
        }),
        Some(rec) => {
            let rem = (rec.locked_until_epoch - now_epoch).max(0);
            Ok(ParentalStatus {
                is_set: true,
                failed_tries: if rem == 0 && rec.failed_tries >= MAX_TRIES {
                    0
                } else {
                    rec.failed_tries
                },
                max_tries: MAX_TRIES,
                locked_until_epoch: rec.locked_until_epoch,
                remaining_lockout_sec: rem,
            })
        }
    }
}

pub fn set_pin(new_pin: &str, current_pin: Option<&str>, now_epoch: i64) -> AppResult<()> {
    if !is_valid_new_pin(new_pin) {
        return Err(AppError::Invalid(
            "Parental PIN must be exactly 6 digits (0-9).".into(),
        ));
    }
    let _record = PIN_RECORD_LOCK.lock();
    if let Some(existing) = load_record()? {
        if existing.locked_until_epoch > now_epoch {
            return Err(AppError::Security(
                "PIN entry is temporarily locked due to too many failed attempts.".into(),
            ));
        }
        let cur = current_pin.unwrap_or("");
        let res = verify_pin_locked(cur, now_epoch)?;
        if !res.ok {
            return Err(AppError::Security("Current PIN is incorrect.".into()));
        }
    }
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let digest = hash_pin(new_pin, &salt);
    let rec = PinRecord {
        salt_b64: STANDARD.encode(salt),
        hash_b64: STANDARD.encode(digest),
        failed_tries: 0,
        locked_until_epoch: 0,
    };
    save_record(&rec)?;
    reset_session_unlocks();
    Ok(())
}

pub fn set_pin_confirmed(
    new_pin: &str,
    confirm_pin: &str,
    current_pin: Option<&str>,
    now_epoch: i64,
) -> AppResult<()> {
    if !is_valid_new_pin(new_pin) {
        return Err(AppError::Invalid(
            "Parental PIN must be exactly 6 digits (0-9).".into(),
        ));
    }
    if new_pin != confirm_pin {
        return Err(AppError::Invalid(
            "PIN confirmation does not match.".into(),
        ));
    }
    set_pin(new_pin, current_pin, now_epoch)?;
    reset_session_unlocks();
    Ok(())
}

pub fn clear_pin(current_pin: &str, now_epoch: i64) -> AppResult<()> {
    let _record = PIN_RECORD_LOCK.lock();
    let res = verify_pin_locked(current_pin, now_epoch)?;
    if !res.ok {
        return Err(AppError::Security("Current PIN is incorrect.".into()));
    }
    vault::delete_secret(&pin_key_name())?;
    reset_session_unlocks();
    Ok(())
}

pub fn verify_pin(pin: &str, now_epoch: i64) -> AppResult<PinVerifyResult> {
    let _record = PIN_RECORD_LOCK.lock();
    verify_pin_locked(pin, now_epoch)
}

/// `verify_pin` for a caller that already holds `PIN_RECORD_LOCK`.
fn verify_pin_locked(pin: &str, now_epoch: i64) -> AppResult<PinVerifyResult> {
    let Some(mut rec) = load_record()? else {
        return Ok(PinVerifyResult {
            ok: true,
            locked_out: false,
            remaining_lockout_sec: 0,
            remaining_tries: MAX_TRIES,
        });
    };

    if rec.locked_until_epoch > now_epoch {
        return Ok(PinVerifyResult {
            ok: false,
            locked_out: true,
            remaining_lockout_sec: rec.locked_until_epoch - now_epoch,
            remaining_tries: 0,
        });
    }

    if rec.locked_until_epoch > 0 && rec.locked_until_epoch <= now_epoch {
        rec.failed_tries = 0;
        rec.locked_until_epoch = 0;
    }

    let salt = STANDARD
        .decode(&rec.salt_b64)
        .map_err(|e| AppError::Security(e.to_string()))?;
    let expected = STANDARD
        .decode(&rec.hash_b64)
        .map_err(|e| AppError::Security(e.to_string()))?;
    let actual = hash_pin(pin, &salt);

    if constant_time_eq(&actual, &expected) {
        rec.failed_tries = 0;
        rec.locked_until_epoch = 0;
        save_record(&rec)?;
        return Ok(PinVerifyResult {
            ok: true,
            locked_out: false,
            remaining_lockout_sec: 0,
            remaining_tries: MAX_TRIES,
        });
    }

    rec.failed_tries += 1;
    if rec.failed_tries >= MAX_TRIES {
        rec.locked_until_epoch = now_epoch + LOCKOUT_SECONDS;
        save_record(&rec)?;
        return Ok(PinVerifyResult {
            ok: false,
            locked_out: true,
            remaining_lockout_sec: LOCKOUT_SECONDS,
            remaining_tries: 0,
        });
    }

    save_record(&rec)?;
    Ok(PinVerifyResult {
        ok: false,
        locked_out: false,
        remaining_lockout_sec: 0,
        remaining_tries: MAX_TRIES - rec.failed_tries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    static VAULT_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct NewPinCase {
        pin: String,
        valid: bool,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ParentalPinSpec {
        length: usize,
        max_tries: u32,
        lockout_seconds: i64,
        new_pin_cases: Vec<NewPinCase>,
    }

    #[test]
    fn parental_pin_spec_cases() {
        let spec_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("EchoStreamTV")
            .join("specs")
            .join("parental_pin.json");
        let raw = std::fs::read_to_string(&spec_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", spec_path.display()));
        let spec: ParentalPinSpec = serde_json::from_str(&raw).expect("parse parental_pin.json");

        assert_eq!(PIN_LENGTH, spec.length);
        assert_eq!(MAX_TRIES, spec.max_tries);
        assert_eq!(LOCKOUT_SECONDS, spec.lockout_seconds);

        for case in &spec.new_pin_cases {
            assert_eq!(
                is_valid_new_pin(&case.pin),
                case.valid,
                "case pin={:?} expected valid={}",
                case.pin,
                case.valid
            );
        }
    }

    #[test]
    fn set_pin_confirmed_rejects_mismatch() {
        let _guard = VAULT_TEST_LOCK.lock();
        let err = set_pin_confirmed("123456", "654321", None, 1_000).unwrap_err();
        match err {
            AppError::Invalid(msg) => assert!(msg.contains("match"), "unexpected msg: {msg}"),
            other => panic!("expected Invalid error, got {other:?}"),
        }
    }

    #[test]
    fn a_download_grant_covers_its_own_locks_on_its_own_thread_only() {
        assert!(!download_granted());
        // Granted: passes before the PIN record is read.
        assert!(with_download_grant(|| require_vod_access("movie:s1:7", true)).is_ok());
        assert!(with_download_grant(|| require_channel_access("s1:42", true)).is_ok());
        assert!(with_download_grant(|| download_grant_covers("vod")));
        assert!(!with_download_grant(|| download_grant_covers("settings")), "never the settings scope");
        assert!(!download_granted(), "ends with the call");
        let other = with_download_grant(|| std::thread::spawn(download_granted).join().unwrap());
        assert!(!other, "another thread is not granted");
        assert!(!is_channel_unlocked("movie:s1:7"), "playback sees no unlock");
    }

    #[test]
    fn session_unlock_cache_and_watching_grace() {
        let _guard = VAULT_TEST_LOCK.lock();
        reset_session_unlocks();
        assert!(!is_scope_unlocked("settings"));
        assert!(!is_scope_unlocked("lock_toggle"));
        assert!(!is_channel_unlocked("ch1"));

        mark_unlocked(Some("settings"), None);
        assert!(is_scope_unlocked("settings"));
        assert!(is_scope_unlocked("lock_toggle"));

        mark_unlocked(None, Some("ch1"));
        assert!(is_channel_unlocked("ch1"));
        assert!(!is_channel_unlocked("ch2"));

        set_watching_grace(Some("ch2"));
        assert!(is_channel_unlocked("ch2"));
        update_active_watching_channel(Some("ch2"));
        assert!(is_channel_unlocked("ch2"));

        // Switching to a different channel clears the watching grace
        update_active_watching_channel(Some("ch3"));
        assert!(!is_channel_unlocked("ch2"));

        // Stopping playback (None) also clears watching grace
        set_watching_grace(Some("ch4"));
        assert!(is_channel_unlocked("ch4"));
        update_active_watching_channel(None);
        assert!(!is_channel_unlocked("ch4"));

        reset_session_unlocks();
        assert!(!is_scope_unlocked("settings"));
        assert!(!is_channel_unlocked("ch1"));
    }

    #[test]
    fn lockout_countdown_and_reset_on_pin_change() {
        let _guard = VAULT_TEST_LOCK.lock();
        let _ = vault::delete_secret(PIN_VAULT_KEY);
        reset_session_unlocks();

        let t0 = 10_000;
        set_pin_confirmed("123456", "123456", None, t0).expect("set_pin_confirmed");
        assert!(is_pin_set().unwrap());

        // Locked channel requires PIN until unlocked
        assert!(require_channel_access("ch1", true).is_err());
        assert!(require_channel_access("ch1", false).is_ok());
        assert!(require_scope_access("settings").is_err());

        for attempt in 1..MAX_TRIES {
            let res = verify_pin("000000", t0 + attempt as i64).unwrap();
            assert!(!res.ok);
            assert!(!res.locked_out);
            assert_eq!(res.remaining_tries, MAX_TRIES - attempt);
        }

        // 5th wrong try triggers 300s lockout
        let lock_at = t0 + MAX_TRIES as i64;
        let res = verify_pin("000000", lock_at).unwrap();
        assert!(!res.ok);
        assert!(res.locked_out);
        assert_eq!(res.remaining_lockout_sec, LOCKOUT_SECONDS);
        assert_eq!(res.remaining_tries, 0);

        // Countdown at +100s
        let mid = verify_pin("123456", lock_at + 100).unwrap();
        assert!(!mid.ok);
        assert!(mid.locked_out);
        assert_eq!(mid.remaining_lockout_sec, LOCKOUT_SECONDS - 100);

        // After lockout expires, correct PIN succeeds
        let ok = verify_pin("123456", lock_at + LOCKOUT_SECONDS).unwrap();
        assert!(ok.ok);
        assert!(!ok.locked_out);

        mark_unlocked(Some("settings"), Some("ch1"));
        assert!(require_channel_access("ch1", true).is_ok());
        assert!(require_scope_access("settings").is_ok());

        // Changing or clearing PIN resets session unlocks
        set_pin("654321", Some("123456"), lock_at + LOCKOUT_SECONDS + 1).unwrap();
        assert!(!is_scope_unlocked("settings"));
        assert!(!is_channel_unlocked("ch1"));

        clear_pin("654321", lock_at + LOCKOUT_SECONDS + 2).unwrap();
        assert!(!is_pin_set().unwrap());
        reset_session_unlocks();
    }

    #[test]
    fn settings_lock_requires_the_settings_scope() {
        let _guard = VAULT_TEST_LOCK.lock();
        let _ = vault::delete_secret(&pin_key_name());
        reset_session_unlocks();
        let db = crate::db::sqlite::Database::open_in_memory().unwrap();
        let mut display = db.get_display_settings().unwrap();

        // No PIN: open.
        display.parental_lock_settings = true;
        db.set_setting("display", &display).unwrap();
        assert!(require_settings_access(&db).is_ok());

        set_pin_confirmed("123456", "123456", None, 70_000).unwrap();
        let err = require_settings_access(&db).unwrap_err();
        assert!(err.to_string().contains("PIN_REQUIRED"), "{err}");
        mark_unlocked(Some("settings"), None);
        assert!(require_settings_access(&db).is_ok());
        reset_session_unlocks();
        assert!(require_settings_access(&db).is_err());

        // Lock off: open even with a PIN.
        display.parental_lock_settings = false;
        db.set_setting("display", &display).unwrap();
        assert!(require_settings_access(&db).is_ok());

        let _ = vault::delete_secret(&pin_key_name());
        reset_session_unlocks();
    }

    #[test]
    fn concurrent_wrong_pins_lock_out_exactly_at_the_fifth_attempt() {
        let _guard = VAULT_TEST_LOCK.lock();
        let _ = vault::delete_secret(PIN_VAULT_KEY);
        reset_session_unlocks();
        let t0 = 50_000;
        set_pin_confirmed("123456", "123456", None, t0).expect("set_pin_confirmed");

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(20));
        let handles: Vec<_> = (0..20)
            .map(|_| {
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    verify_pin("000000", t0 + 1).expect("verify_pin")
                })
            })
            .collect();
        let results: Vec<PinVerifyResult> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        assert!(results.iter().all(|r| !r.ok));
        let mut tries_left: Vec<u32> = results
            .iter()
            .filter(|r| !r.locked_out)
            .map(|r| r.remaining_tries)
            .collect();
        tries_left.sort_unstable();
        assert_eq!(tries_left, vec![1, 2, 3, 4], "attempts 1-4 count down once each");
        let fresh_lockouts = results
            .iter()
            .filter(|r| r.locked_out && r.remaining_lockout_sec == LOCKOUT_SECONDS)
            .count();
        assert_eq!(results.iter().filter(|r| r.locked_out).count(), 16);
        assert!(fresh_lockouts >= 1, "the fifth attempt starts the lockout");

        let rec = load_record().unwrap().expect("record");
        assert_eq!(rec.failed_tries, MAX_TRIES);
        assert_eq!(rec.locked_until_epoch, t0 + 1 + LOCKOUT_SECONDS);

        let _ = vault::delete_secret(PIN_VAULT_KEY);
        reset_session_unlocks();
    }
}
