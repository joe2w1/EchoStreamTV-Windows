pub mod crypto;
pub mod pairing;
pub mod remote_edit;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rand::RngCore;

use crate::error::{AppError, AppResult};

pub const RELAY_BASE_URLS: [&str; 2] = [
    "https://echostream-relay.modernmansmatrix.com",
    "https://echostream-relay.joe-craddock2w1.workers.dev",
];

/// Relays to try, in order. Debug builds may replace them with `ECHOSTREAM_DEBUG_RELAY_BASE`
/// (a local mock) so tests never reach the real relay.
pub fn relay_base_urls() -> Vec<String> {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("ECHOSTREAM_DEBUG_RELAY_BASE") {
        let v = v.trim().trim_end_matches('/').to_string();
        if !v.is_empty() {
            return vec![v];
        }
    }
    RELAY_BASE_URLS.iter().map(|s| s.to_string()).collect()
}

/// Second check before any relay request (P1-29): the base must be one of the known relays.
pub fn ensure_allowed_base(base: &str) -> AppResult<()> {
    let b = base.trim_end_matches('/');
    if relay_base_urls().iter().any(|a| a == b) {
        Ok(())
    } else {
        Err(AppError::Relay("Relay address is not an EchoStreamTV relay".into()))
    }
}

/// Relay secrets stay in Rust (P1-29); the UI only holds an opaque handle.
#[derive(Clone)]
pub enum RelaySession {
    Pairing { base_url: String, pairing_id: String, key: String },
    Edit { base_url: String, session_id: String, key: String, tv_token: String },
}

const MAX_RELAY_SESSIONS: usize = 16;
const RELAY_SESSION_TTL: Duration = Duration::from_secs(6 * 3600);

#[derive(Default)]
pub struct RelaySessions {
    inner: Mutex<HashMap<String, (Instant, RelaySession)>>,
}

impl RelaySessions {
    pub fn insert(&self, session: RelaySession) -> String {
        let mut bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut bytes);
        let handle: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut map = self.inner.lock();
        let now = Instant::now();
        map.retain(|_, (t, _)| now.duration_since(*t) < RELAY_SESSION_TTL);
        while map.len() >= MAX_RELAY_SESSIONS {
            let oldest = map.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    map.remove(&k);
                }
                None => break,
            }
        }
        map.insert(handle.clone(), (now, session));
        handle
    }

    pub fn get(&self, handle: &str) -> AppResult<RelaySession> {
        let map = self.inner.lock();
        map.get(handle)
            .filter(|(t, _)| t.elapsed() < RELAY_SESSION_TTL)
            .map(|(_, s)| s.clone())
            .ok_or_else(|| AppError::Relay("Relay session not found or expired".into()))
    }

    pub fn remove(&self, handle: &str) {
        self.inner.lock().remove(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_relays_are_allowed() {
        for ok in RELAY_BASE_URLS {
            assert!(ensure_allowed_base(ok).is_ok());
            assert!(ensure_allowed_base(&format!("{ok}/")).is_ok());
        }
        for bad in [
            "https://evil.example",
            "https://echostream-relay.modernmansmatrix.com.evil.example",
            "http://echostream-relay.modernmansmatrix.com",
            "https://echostream-relay.modernmansmatrix.com@evil.example",
            "",
        ] {
            assert!(ensure_allowed_base(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn handles_are_opaque_and_bounded() {
        let s = RelaySessions::default();
        let h = s.insert(RelaySession::Pairing { base_url: "b".into(), pairing_id: "p".into(), key: "k".into() });
        assert_eq!(h.len(), 32);
        assert!(s.get(&h).is_ok());
        assert!(s.get("nope").is_err());
        s.remove(&h);
        assert!(s.get(&h).is_err());
        let hs: Vec<String> = (0..20)
            .map(|i| s.insert(RelaySession::Pairing { base_url: "b".into(), pairing_id: i.to_string(), key: "k".into() }))
            .collect();
        assert!(s.get(&hs[0]).is_err(), "oldest evicted");
        assert!(s.get(&hs[19]).is_ok());
        assert!(s.inner.lock().len() <= MAX_RELAY_SESSIONS);
    }
}
