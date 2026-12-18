//! Per-host circuit breaker (P4-13), after IPTVnator's `HostConnectivityGuard`.
//!
//! A host whose connection fails twice within two minutes, before any byte of HTTP comes back
//! (refused, unreachable, no DNS answer, connect timeout), is taken as down for 30 s: requests to
//! it fail at once instead of each waiting out its own connect timeout. After the 30 s one
//! request goes through as a trial while the others keep failing fast; any HTTP answer, whatever
//! its status, closes the breaker, and a failed trial opens it for another 30 s.
//!
//! Shared by the Xtream API calls, the guide fallback (short EPG), the M3U playlist and XMLTV
//! downloads (Sprint 13) and the player and its Multi-View tiles, which report their own
//! connection failures and wait out an open breaker before an automatic reconnect. Downloads
//! (P4-11) stay outside it: each has its own reconnect budget and a user who started it.
//! Keyed by origin (`scheme://host:port`). `ECHOSTREAM_DISABLE_HOST_GUARD=1` turns it off.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use reqwest::{Client, Response};

use crate::error::{AppError, AppResult};

/// Failures within `FAILURE_WINDOW` that open the breaker.
pub const FAILURE_THRESHOLD: u32 = 2;
pub const FAILURE_WINDOW: Duration = Duration::from_secs(120);
pub const OPEN_DURATION: Duration = Duration::from_secs(30);
const MAX_TRACKED_HOSTS: usize = 256;
const IDLE_TTL: Duration = Duration::from_secs(600);
/// Connect timeout for requests with their own short deadline (`get` with `timeout`), so a host
/// that never answers the connection fails as a connect error, which counts, before the
/// request's deadline, which doesn't (a slow host that did connect is not down).
pub const QUICK_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const GUARD_DISABLED_ENV: &str = "ECHOSTREAM_DISABLE_HOST_GUARD";

/// What a finished request says about its host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Any HTTP response came back.
    Answered,
    /// The connection itself failed: the host did not answer at all.
    HostDown,
    /// Says nothing about the host (a reset mid-transfer, a TLS error, the request's own deadline).
    Inconclusive,
}

#[derive(Debug, Clone)]
pub struct Token {
    endpoint: String,
    epoch: u64,
    admission_id: u64,
    /// The half-open slot this request holds, or 0.
    trial_id: u64,
}

#[derive(Debug)]
pub enum Admission {
    Allowed(Token),
    /// The breaker is open (or a trial is in flight): fail now.
    Open { retry_after: Duration },
}

#[derive(Debug)]
struct HostState {
    consecutive_failures: u32,
    last_failure_at: Option<Instant>,
    last_failure_admission: u64,
    /// Set when the breaker opens; kept (half-open) after the window until an answer clears it.
    open_until: Option<Instant>,
    trial_in_flight: bool,
    trial_id: u64,
    epoch: u64,
    last_touched: Instant,
}

impl HostState {
    fn new(now: Instant) -> Self {
        Self {
            consecutive_failures: 0,
            last_failure_at: None,
            last_failure_admission: 0,
            open_until: None,
            trial_in_flight: false,
            trial_id: 0,
            epoch: 0,
            last_touched: now,
        }
    }
}

/// What the report and the UI show about one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStatus {
    /// Nothing recorded, or the last request answered.
    Answering,
    /// Failed to connect `failures` times; still allowed.
    Failing { failures: u32 },
    Open { retry_after: Duration },
    /// The open window elapsed; the next request is the trial.
    HalfOpen,
}

pub struct HostGuard {
    states: Mutex<HashMap<String, HostState>>,
    admission: AtomicU64,
}

impl Default for HostGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl HostGuard {
    pub fn new() -> Self {
        Self { states: Mutex::new(HashMap::new()), admission: AtomicU64::new(0) }
    }

    /// Whether a request to `endpoint` may go out now.
    pub fn check_at(&self, endpoint: &str, now: Instant) -> Admission {
        let mut states = self.states.lock();
        let state = Self::ensure_state(&mut states, endpoint, now);
        state.last_touched = now;
        if let Some(until) = state.open_until {
            if until > now {
                return Admission::Open { retry_after: until - now };
            }
            // Half-open: one request through, the rest held back until it settles.
            if state.trial_in_flight {
                return Admission::Open { retry_after: Duration::ZERO };
            }
            state.trial_in_flight = true;
            state.trial_id += 1;
            return Admission::Allowed(Token {
                endpoint: endpoint.to_string(),
                epoch: state.epoch,
                admission_id: self.admission.fetch_add(1, Ordering::SeqCst) + 1,
                trial_id: state.trial_id,
            });
        }
        Admission::Allowed(Token {
            endpoint: endpoint.to_string(),
            epoch: state.epoch,
            admission_id: self.admission.fetch_add(1, Ordering::SeqCst) + 1,
            trial_id: 0,
        })
    }

    /// Settles a request admitted by `check_at`.
    pub fn report_at(&self, token: &Token, outcome: Outcome, now: Instant) {
        let mut states = self.states.lock();
        let Some(state) = states.get_mut(&token.endpoint) else {
            return;
        };
        state.last_touched = now;
        let owns_trial = token.trial_id != 0 && state.trial_in_flight && state.trial_id == token.trial_id;
        match outcome {
            // A reachable host is a reachable host, whichever attempt said so.
            Outcome::Answered => {
                state.consecutive_failures = 0;
                state.last_failure_at = None;
                state.open_until = None;
                state.trial_in_flight = false;
            }
            Outcome::Inconclusive => {
                if owns_trial {
                    state.trial_in_flight = false;
                }
            }
            Outcome::HostDown => {
                if owns_trial {
                    state.trial_in_flight = false;
                }
                // Superseded by a reset (the user asked for a fresh attempt).
                if state.epoch != token.epoch {
                    return;
                }
                if state.consecutive_failures > 0
                    && state.last_failure_at.is_some_and(|t| now.duration_since(t) > FAILURE_WINDOW)
                {
                    state.consecutive_failures = 0;
                }
                // A request already in flight when the previous failure was recorded is its
                // sibling, not the next link: one outage failing a burst of parallel requests is
                // one piece of evidence.
                let counted = state.consecutive_failures == 0 || token.admission_id > state.last_failure_admission;
                if counted {
                    state.consecutive_failures += 1;
                    state.last_failure_at = Some(now);
                    state.last_failure_admission = self.admission.load(Ordering::SeqCst);
                }
                // A failed trial goes straight back to open: the host had its chance.
                if owns_trial || (counted && state.consecutive_failures >= FAILURE_THRESHOLD) {
                    let was_open = state.open_until.is_some_and(|u| u > now);
                    state.open_until = Some(now + OPEN_DURATION);
                    if !was_open {
                        tracing::warn!(
                            host = %token.endpoint,
                            failures = state.consecutive_failures,
                            "host not answering: failing its requests fast for {} s",
                            OPEN_DURATION.as_secs()
                        );
                    }
                }
            }
        }
    }

    /// A failure seen without an admission (the player's own connection): always a new link.
    pub fn record_at(&self, endpoint: &str, outcome: Outcome, now: Instant) {
        if outcome == Outcome::HostDown {
            let mut states = self.states.lock();
            Self::ensure_state(&mut states, endpoint, now);
        }
        let epoch = self.states.lock().get(endpoint).map(|s| s.epoch).unwrap_or(0);
        let token = Token {
            endpoint: endpoint.to_string(),
            epoch,
            admission_id: self.admission.fetch_add(1, Ordering::SeqCst) + 1,
            trial_id: 0,
        };
        self.report_at(&token, outcome, now);
    }

    /// Forgets `endpoint`'s record and invalidates its requests in flight: the user asked for a
    /// real attempt, or the address may now point elsewhere.
    pub fn reset(&self, endpoint: &str) {
        let now = Instant::now();
        let mut states = self.states.lock();
        let state = Self::ensure_state(&mut states, endpoint, now);
        state.consecutive_failures = 0;
        state.last_failure_at = None;
        state.open_until = None;
        state.trial_in_flight = false;
        state.epoch += 1;
        state.last_touched = now;
    }

    pub fn status_at(&self, endpoint: &str, now: Instant) -> HostStatus {
        let states = self.states.lock();
        let Some(state) = states.get(endpoint) else {
            return HostStatus::Answering;
        };
        match state.open_until {
            Some(until) if until > now => HostStatus::Open { retry_after: until - now },
            Some(_) => HostStatus::HalfOpen,
            None if state.consecutive_failures > 0 => HostStatus::Failing { failures: state.consecutive_failures },
            None => HostStatus::Answering,
        }
    }

    fn ensure_state<'a>(states: &'a mut HashMap<String, HostState>, endpoint: &str, now: Instant) -> &'a mut HostState {
        if !states.contains_key(endpoint) && states.len() >= MAX_TRACKED_HOSTS {
            states.retain(|_, s| now.duration_since(s.last_touched) < IDLE_TTL || s.open_until.is_some_and(|u| u > now));
            if states.len() >= MAX_TRACKED_HOSTS {
                if let Some(oldest) = states.iter().min_by_key(|(_, s)| s.last_touched).map(|(k, _)| k.clone()) {
                    states.remove(&oldest);
                }
            }
        }
        states.entry(endpoint.to_string()).or_insert_with(|| HostState::new(now))
    }
}

static GUARD: LazyLock<HostGuard> = LazyLock::new(HostGuard::new);

pub fn guard() -> &'static HostGuard {
    &GUARD
}

fn disabled() -> bool {
    std::env::var(GUARD_DISABLED_ENV).is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

/// `scheme://host[:port]` of an http(s) URL; `None` for anything else (files, udp, rtmp).
pub fn origin_of(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    u.host_str()?;
    Some(u.origin().ascii_serialization())
}

/// What a `reqwest` error says about the host: only a failed connection (refused, unreachable,
/// no DNS answer, connect timeout) is `HostDown`.
pub fn classify(e: &reqwest::Error) -> Outcome {
    if e.is_status() {
        return Outcome::Answered;
    }
    if !e.is_connect() {
        return Outcome::Inconclusive;
    }
    if e.is_timeout() {
        return Outcome::HostDown;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            if matches!(
                io.kind(),
                ConnectionRefused | TimedOut | HostUnreachable | NetworkUnreachable | AddrNotAvailable | NetworkDown
            ) {
                return Outcome::HostDown;
            }
            // WSAENETUNREACH, WSAETIMEDOUT, WSAECONNREFUSED, WSAEHOSTDOWN, WSAEHOSTUNREACH,
            // WSAHOST_NOT_FOUND, WSATRY_AGAIN, WSANO_RECOVERY, WSANO_DATA.
            if io.raw_os_error().is_some_and(|c| matches!(c, 10051 | 10060 | 10061 | 10064 | 10065 | 11001..=11004)) {
                return Outcome::HostDown;
            }
        }
        // hyper-util's resolver: "dns error: ...".
        if err.to_string().starts_with("dns error") {
            return Outcome::HostDown;
        }
        source = err.source();
    }
    Outcome::Inconclusive
}

/// A request admitted to its host; reports `Inconclusive` if dropped unsettled.
pub struct Permit {
    token: Option<Token>,
}

impl Permit {
    fn free() -> Self {
        Self { token: None }
    }

    pub fn settle(mut self, outcome: Outcome) {
        if let Some(t) = self.token.take() {
            guard().report_at(&t, outcome, Instant::now());
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(t) = self.token.take() {
            guard().report_at(&t, Outcome::Inconclusive, Instant::now());
        }
    }
}

/// The error for a request held back by an open breaker. It names the host, never the URL.
pub fn open_error(endpoint: &str, retry_after: Duration) -> AppError {
    let host = endpoint.split_once("://").map(|(_, h)| h).unwrap_or(endpoint);
    let secs = retry_after.as_secs_f64().ceil() as u64;
    if secs == 0 {
        AppError::Http(format!("{host} is not answering; checking it again now"))
    } else {
        AppError::Http(format!("{host} is not answering; trying it again in {secs} s"))
    }
}

/// Admits a request to `url`'s host, or fails at once while its breaker is open.
pub fn admit(url: &str) -> AppResult<Permit> {
    if disabled() {
        return Ok(Permit::free());
    }
    let Some(endpoint) = origin_of(url) else {
        return Ok(Permit::free());
    };
    match guard().check_at(&endpoint, Instant::now()) {
        Admission::Allowed(token) => Ok(Permit { token: Some(token) }),
        Admission::Open { retry_after } => Err(open_error(&endpoint, retry_after)),
    }
}

/// Records the player's own connection outcome for `url`'s host.
pub fn record_for_url(url: &str, outcome: Outcome) {
    if disabled() || outcome == Outcome::Inconclusive {
        return;
    }
    if let Some(endpoint) = origin_of(url) {
        guard().record_at(&endpoint, outcome, Instant::now());
    }
}

/// How long `url`'s breaker stays open, if it is.
pub fn open_for_url(url: &str) -> Option<Duration> {
    if disabled() {
        return None;
    }
    match guard().status_at(&origin_of(url)?, Instant::now()) {
        HostStatus::Open { retry_after } => Some(retry_after),
        _ => None,
    }
}

pub fn status_for_url(url: &str) -> Option<HostStatus> {
    if disabled() {
        return None;
    }
    Some(guard().status_at(&origin_of(url)?, Instant::now()))
}

pub fn reset_url(url: &str) {
    if let Some(endpoint) = origin_of(url) {
        guard().reset(&endpoint);
    }
}

fn quick_client() -> &'static Client {
    static QUICK: LazyLock<Client> = LazyLock::new(|| {
        Client::builder()
            .connect_timeout(QUICK_CONNECT_TIMEOUT)
            .read_timeout(Duration::from_secs(90))
            .user_agent(crate::USER_AGENT)
            .build()
            .unwrap_or_default()
    });
    &QUICK
}

/// GET `url` through the host's breaker. Any HTTP response counts as an answer and is returned
/// whatever its status. With `timeout`, the request runs on a client whose connect timeout
/// (`QUICK_CONNECT_TIMEOUT`) is shorter, so a dead host is told apart from a slow one.
pub async fn get(
    client: &Client,
    url: &str,
    user_agent: &str,
    referrer: &str,
    timeout: Option<Duration>,
) -> AppResult<Response> {
    let permit = admit(url)?;
    let mut req = match timeout {
        Some(t) => quick_client().get(url).timeout(t),
        None => client.get(url),
    };
    if !user_agent.trim().is_empty() {
        req = req.header("User-Agent", user_agent.trim());
    }
    if !referrer.trim().is_empty() {
        req = req.header("Referer", referrer.trim());
    }
    match req.send().await {
        Ok(resp) => {
            permit.settle(Outcome::Answered);
            Ok(resp)
        }
        Err(e) => {
            permit.settle(classify(&e));
            Err(e.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "http://dead.test:8080";

    fn allowed(a: Admission) -> Token {
        match a {
            Admission::Allowed(t) => t,
            Admission::Open { retry_after } => panic!("open for {retry_after:?}"),
        }
    }

    fn is_open(a: &Admission) -> bool {
        matches!(a, Admission::Open { .. })
    }

    #[test]
    fn two_connect_failures_open_it_for_thirty_seconds_then_one_trial() {
        let g = HostGuard::new();
        let t0 = Instant::now();
        let a = allowed(g.check_at(H, t0));
        g.report_at(&a, Outcome::HostDown, t0);
        assert_eq!(g.status_at(H, t0), HostStatus::Failing { failures: 1 });
        let b = allowed(g.check_at(H, t0 + Duration::from_secs(1)));
        g.report_at(&b, Outcome::HostDown, t0 + Duration::from_secs(1));
        let t1 = t0 + Duration::from_secs(1);
        match g.check_at(H, t1 + Duration::from_secs(10)) {
            Admission::Open { retry_after } => assert_eq!(retry_after, Duration::from_secs(20)),
            _ => panic!("should be open"),
        }
        assert!(is_open(&g.check_at(H, t1 + Duration::from_millis(29_999))));
        // Half-open: one trial, the rest still fail fast.
        let trial = allowed(g.check_at(H, t1 + Duration::from_secs(30)));
        assert!(is_open(&g.check_at(H, t1 + Duration::from_secs(31))));
        assert_eq!(g.status_at(H, t1 + Duration::from_secs(31)), HostStatus::HalfOpen);
        // A failed trial opens it again at once.
        g.report_at(&trial, Outcome::HostDown, t1 + Duration::from_secs(33));
        assert!(is_open(&g.check_at(H, t1 + Duration::from_secs(62))));
        let trial2 = allowed(g.check_at(H, t1 + Duration::from_secs(63)));
        // Any answer closes it.
        g.report_at(&trial2, Outcome::Answered, t1 + Duration::from_secs(64));
        assert_eq!(g.status_at(H, t1 + Duration::from_secs(64)), HostStatus::Answering);
        allowed(g.check_at(H, t1 + Duration::from_secs(64)));
        allowed(g.check_at(H, t1 + Duration::from_secs(64)));
    }

    #[test]
    fn failures_further_apart_than_the_window_do_not_open_it() {
        let g = HostGuard::new();
        let t0 = Instant::now();
        let a = allowed(g.check_at(H, t0));
        g.report_at(&a, Outcome::HostDown, t0);
        let later = t0 + FAILURE_WINDOW + Duration::from_secs(1);
        let b = allowed(g.check_at(H, later));
        g.report_at(&b, Outcome::HostDown, later);
        assert_eq!(g.status_at(H, later), HostStatus::Failing { failures: 1 });
        allowed(g.check_at(H, later));
    }

    #[test]
    fn a_burst_of_parallel_requests_failing_together_is_one_failure() {
        let g = HostGuard::new();
        let t0 = Instant::now();
        let burst: Vec<Token> = (0..5).map(|_| allowed(g.check_at(H, t0))).collect();
        for t in &burst {
            g.report_at(t, Outcome::HostDown, t0 + Duration::from_millis(5));
        }
        assert_eq!(g.status_at(H, t0 + Duration::from_millis(5)), HostStatus::Failing { failures: 1 });
        // The next request admitted after that failure is the second link.
        let next = allowed(g.check_at(H, t0 + Duration::from_secs(1)));
        g.report_at(&next, Outcome::HostDown, t0 + Duration::from_secs(2));
        assert!(is_open(&g.check_at(H, t0 + Duration::from_secs(2))));
    }

    #[test]
    fn inconclusive_outcomes_and_answers_never_open_it() {
        let g = HostGuard::new();
        let t0 = Instant::now();
        for i in 0..10 {
            let t = allowed(g.check_at(H, t0 + Duration::from_secs(i)));
            g.report_at(&t, if i % 2 == 0 { Outcome::Inconclusive } else { Outcome::Answered }, t0 + Duration::from_secs(i));
        }
        assert_eq!(g.status_at(H, t0 + Duration::from_secs(10)), HostStatus::Answering);
        // An answer between two failures breaks the streak.
        let a = allowed(g.check_at(H, t0));
        g.report_at(&a, Outcome::HostDown, t0);
        let b = allowed(g.check_at(H, t0));
        g.report_at(&b, Outcome::Answered, t0);
        let c = allowed(g.check_at(H, t0));
        g.report_at(&c, Outcome::HostDown, t0);
        allowed(g.check_at(H, t0));
    }

    #[test]
    fn an_abandoned_trial_frees_the_slot_and_a_reset_forgets_everything() {
        let g = HostGuard::new();
        let t0 = Instant::now();
        g.record_at(H, Outcome::HostDown, t0);
        g.record_at(H, Outcome::HostDown, t0);
        let after = t0 + OPEN_DURATION;
        let trial = allowed(g.check_at(H, after));
        assert!(is_open(&g.check_at(H, after)));
        g.report_at(&trial, Outcome::Inconclusive, after);
        let trial2 = allowed(g.check_at(H, after));
        // A reset ends the open state, and a request from before it doesn't count.
        g.reset(H);
        g.report_at(&trial2, Outcome::HostDown, after);
        assert_eq!(g.status_at(H, after), HostStatus::Answering);
        allowed(g.check_at(H, after));
        allowed(g.check_at(H, after));
    }

    #[test]
    fn hosts_are_kept_apart_and_only_http_urls_have_an_origin() {
        assert_eq!(origin_of("http://Dead.Test:8080/live/u/p/1.ts").as_deref(), Some("http://dead.test:8080"));
        assert_eq!(origin_of("https://a.test/x").as_deref(), Some("https://a.test"));
        assert_eq!(origin_of("C:\\Videos\\a.ts"), None);
        assert_eq!(origin_of("udp://239.0.0.1:1234"), None);
        let g = HostGuard::new();
        let t0 = Instant::now();
        g.record_at(H, Outcome::HostDown, t0);
        g.record_at(H, Outcome::HostDown, t0);
        assert!(is_open(&g.check_at(H, t0)));
        allowed(g.check_at("http://alive.test", t0));
    }

    #[test]
    fn the_error_names_the_host_not_the_url() {
        let e = open_error("http://dead.test:8080", Duration::from_millis(20_100)).to_string();
        assert!(e.contains("dead.test:8080 is not answering; trying it again in 21 s"), "{e}");
    }

    #[test]
    fn the_host_table_stays_bounded() {
        let g = HostGuard::new();
        let t0 = Instant::now();
        for i in 0..(MAX_TRACKED_HOSTS + 50) {
            g.record_at(&format!("http://h{i}.test"), Outcome::HostDown, t0 + Duration::from_millis(i as u64));
        }
        assert!(g.states.lock().len() <= MAX_TRACKED_HOSTS);
    }

    /// Real sockets, all on this machine: a refused port and a connect timeout are the host
    /// being down; a host that accepted the connection but answered too slowly is not.
    #[test]
    fn classifies_real_connection_failures() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            // A port nothing listens on: refused (Windows retries the SYN for ~2 s first).
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let refused = format!("http://{}/", free.local_addr().unwrap());
            drop(free);
            let c = Client::builder().build().unwrap();
            let e = c.get(&refused).send().await.unwrap_err();
            assert_eq!(classify(&e), Outcome::HostDown, "{e:?}");

            // The same port with a 1 ms connect timeout: a connect timeout.
            let quick = Client::builder().connect_timeout(Duration::from_millis(1)).build().unwrap();
            let e = quick.get(&refused).send().await.unwrap_err();
            assert!(e.is_connect(), "{e:?}");
            assert_eq!(classify(&e), Outcome::HostDown, "{e:?}");

            // A listener that never accepts still completes the handshake (the backlog), so
            // the request's own deadline fires after the connection: not the host being down.
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let slow = format!("http://{}/", silent.local_addr().unwrap());
            let e = c.get(&slow).timeout(Duration::from_millis(300)).send().await.unwrap_err();
            assert!(e.is_timeout(), "{e:?}");
            assert_eq!(classify(&e), Outcome::Inconclusive, "{e:?}");
            drop(silent);
        });
    }
}
