//! Secure defaults for a server that is reachable beyond localhost: which
//! cookie attributes to use, who the client is, and the in-memory rate limits.
//!
//! # Rate limits
//!
//! Per process and in memory: a restart resets every counter. Rejections are
//! not durable writes and produce no event; at most one summary log line per
//! minute says how many were refused.
//!
//! * **Failed sign-ins** are counted in a sliding window per user name and per
//!   client address. Over the limit a sign-in is refused with 429 before any
//!   password is checked, so the answer and the timing do not depend on
//!   whether the name exists. A successful sign-in clears the counter of that
//!   user name, never the one of the address.
//! * **API calls** use a token bucket per API key (a session counts as its
//!   user) and, for requests without valid credentials, per client address.
//!
//! Every table is capped; when it is full the oldest entry is dropped, so
//! sending many different names or keys cannot grow memory without bound.
//!
//! # Client address
//!
//! The socket peer. `X-Forwarded-For` is read only when `trust_proxy` is set,
//! and then only its last entry, the one the nearest proxy appended: the
//! earlier entries are whatever the client sent.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::FromRequestParts;
use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap};
use axum::serve::IncomingStream;

use crate::tls::SecureListener;

/// How long a failed sign-in counts.
pub const SIGNIN_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Entries kept per table.
pub const MAX_TRACKED: usize = 10_000;
const SUMMARY_EVERY: Duration = Duration::from_secs(60);

/// The cookie that carries a session, with `Secure` it gets the `__Host-`
/// prefix, which a browser only accepts from a secure origin, without a
/// `Domain` and for the whole site.
pub fn session_cookie_name(secure: bool) -> &'static str {
    if secure {
        "__Host-aurora_session"
    } else {
        "aurora_session"
    }
}

/// The remote end of a connection, put in the request extensions by the server.
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub SocketAddr);

impl Connected<IncomingStream<'_, SecureListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, SecureListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

/// The shield of the running server and the client address of this request;
/// a router built without a server (some tests) gets a default shield.
#[derive(Clone)]
pub struct Guard {
    pub shield: Arc<Shield>,
    pub ip: IpAddr,
}

impl Guard {
    pub fn of(extensions: &Extensions, headers: &HeaderMap) -> Guard {
        let shield = extensions.get::<Arc<Shield>>().cloned().unwrap_or_default();
        let ip = shield.client_ip(extensions, headers);
        Guard { shield, ip }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Guard {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Guard, Infallible> {
        Ok(Guard::of(&parts.extensions, &parts.headers))
    }
}

/// How many attempts are allowed; 0 turns a limit off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Failed sign-ins per user name in [`SIGNIN_WINDOW`].
    pub signin_per_user: u32,
    /// Failed sign-ins per client address in [`SIGNIN_WINDOW`].
    pub signin_per_address: u32,
    /// API calls per minute per key.
    pub api_per_key: u32,
    /// API calls per minute per client address without valid credentials.
    pub api_per_address: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            signin_per_user: 5,
            signin_per_address: 20,
            api_per_key: 600,
            api_per_address: 120,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Session cookies get `Secure` and the `__Host-` prefix.
    pub secure_cookies: bool,
    /// Answer with `Strict-Transport-Security` (only when this server does TLS).
    pub hsts: bool,
    pub trust_proxy: bool,
    pub limits: Limits,
    pub max_tracked: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            secure_cookies: false,
            hsts: false,
            trust_proxy: false,
            limits: Limits::default(),
            max_tracked: MAX_TRACKED,
        }
    }
}

/// What the server needs to know to run securely: the [`Settings`] and the
/// TLS acceptor, if any.
#[derive(Clone, Default)]
pub struct Security {
    pub settings: Settings,
    pub tls: Option<tokio_rustls::TlsAcceptor>,
    /// What a webhook URL may be; applied when one is created or changed.
    pub webhook_policy: aurora_store::webhooks::UrlPolicy,
    /// The worker program to offer for download; `None` looks beside the server.
    pub worker_program: Option<std::path::PathBuf>,
}

impl Security {
    /// Loads the certificate (a bad one is an error that names the file, never its contents).
    /// Cookies are `Secure` when this server does TLS or the public URL is https
    /// (a reverse proxy that terminates TLS); HSTS only when this server does TLS.
    pub fn from_config(config: &crate::config::Config) -> anyhow::Result<Security> {
        let tls = match (&config.tls_cert, &config.tls_key) {
            (Some(cert), Some(key)) => Some(crate::tls::load_acceptor(cert, key)?),
            _ => None,
        };
        let https_url = config
            .public_url
            .as_deref()
            .is_some_and(|url| url.starts_with("https://"));
        let settings = Settings {
            secure_cookies: tls.is_some() || https_url,
            hsts: tls.is_some(),
            trust_proxy: config.trust_proxy,
            limits: config.limits,
            ..Settings::default()
        };
        if tls.is_some() && config.public_url.is_none() {
            tracing::warn!(
                "TLS is on but --public-url is not set: agent runs are told to use http:// and the listen address, which will not work; set --public-url to the https address the certificate is valid for"
            );
        }
        if tls.is_none() && !config.host.is_loopback() {
            tracing::warn!(
                host = %config.host,
                "listening on a non-loopback address without TLS: passwords and keys cross the network in clear text; use --tls-cert and --tls-key or put a TLS-terminating proxy in front"
            );
        }
        Ok(Security {
            settings,
            tls,
            webhook_policy: config.webhooks.url_policy(),
            worker_program: config.worker_program.clone(),
        })
    }
}

/// Refused for now; retry after this many seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Throttled {
    pub retry_after_secs: u64,
}

/// Who an API call is counted against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Subject {
    /// A hash of the presented key; the key itself is never kept.
    Key(u64),
    User(i64),
}

impl Subject {
    pub fn key(token: &str) -> Subject {
        let mut hasher = DefaultHasher::new();
        token.hash(&mut hasher);
        Subject::Key(hasher.finish())
    }
}

/// A map that drops its oldest entry (by insertion) instead of growing past `cap`.
struct Bounded<K, V> {
    cap: usize,
    next: u64,
    map: HashMap<K, (u64, V)>,
    order: VecDeque<(u64, K)>,
}

impl<K: Hash + Eq + Clone, V> Bounded<K, V> {
    fn new(cap: usize) -> Self {
        Bounded {
            cap: cap.max(1),
            next: 0,
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get_or_insert_with(&mut self, key: &K, make: impl FnOnce() -> V) -> &mut V {
        if !self.map.contains_key(key) {
            while self.map.len() >= self.cap {
                self.evict_oldest();
            }
        }
        // Removed keys leave stale queue entries behind; drop them now and then.
        if self.order.len() > self.cap.saturating_mul(2) {
            let map = &self.map;
            self.order
                .retain(|(seq, key)| map.get(key).is_some_and(|(s, _)| s == seq));
        }
        let seq = self.next;
        let slot = self.map.entry(key.clone()).or_insert_with(|| (seq, make()));
        if slot.0 == seq {
            self.next += 1;
            self.order.push_back((seq, key.clone()));
        }
        &mut slot.1
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.map.get_mut(key).map(|(_, value)| value)
    }

    fn remove(&mut self, key: &K) {
        self.map.remove(key);
    }

    fn evict_oldest(&mut self) {
        while let Some((seq, key)) = self.order.pop_front() {
            if self.map.get(&key).is_some_and(|(s, _)| *s == seq) {
                self.map.remove(&key);
                return;
            }
        }
        // The queue and the map disagree; start over rather than loop.
        self.map.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

/// Failures that are still inside the window, oldest first.
#[derive(Default)]
struct Failures(VecDeque<Instant>);

impl Failures {
    fn prune(&mut self, now: Instant) {
        while self
            .0
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= SIGNIN_WINDOW)
        {
            self.0.pop_front();
        }
    }

    fn check(&mut self, now: Instant, limit: u32) -> Result<(), Throttled> {
        self.prune(now);
        if limit == 0 || self.0.len() < limit as usize {
            return Ok(());
        }
        let oldest = self.0.front().copied().unwrap_or(now);
        let wait = SIGNIN_WINDOW.saturating_sub(now.saturating_duration_since(oldest));
        Err(Throttled {
            retry_after_secs: wait.as_secs().saturating_add(1),
        })
    }

    fn record(&mut self, now: Instant, limit: u32) {
        self.0.push_back(now);
        while self.0.len() > (limit as usize).max(1) {
            self.0.pop_front();
        }
    }
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn full(now: Instant, per_minute: u32) -> Self {
        Bucket {
            tokens: f64::from(per_minute),
            at: now,
        }
    }

    fn take(&mut self, now: Instant, per_minute: u32) -> Result<(), Throttled> {
        let capacity = f64::from(per_minute);
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * capacity / 60.0).min(capacity);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            return Ok(());
        }
        let wait = (1.0 - self.tokens) * 60.0 / capacity;
        Err(Throttled {
            retry_after_secs: (wait.ceil() as u64).max(1),
        })
    }
}

struct Summary {
    since: Instant,
    refused: u64,
}

pub struct Shield {
    settings: Settings,
    /// The public address in effect; an https one makes cookies `Secure` too.
    public_url: Option<aurora_store::settings::LiveUrl>,
    signin_users: Mutex<Bounded<String, Failures>>,
    signin_addresses: Mutex<Bounded<IpAddr, Failures>>,
    api_subjects: Mutex<Bounded<Subject, Bucket>>,
    api_addresses: Mutex<Bounded<IpAddr, Bucket>>,
    summary: Mutex<Summary>,
}

impl Default for Shield {
    fn default() -> Self {
        Shield::new(Settings::default())
    }
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the limits treat as one user name.
fn name_key(name: &str) -> String {
    name.trim()
        .chars()
        .take(128)
        .collect::<String>()
        .to_lowercase()
}

impl Shield {
    pub fn new(settings: Settings) -> Shield {
        let cap = settings.max_tracked;
        Shield {
            settings,
            public_url: None,
            signin_users: Mutex::new(Bounded::new(cap)),
            signin_addresses: Mutex::new(Bounded::new(cap)),
            api_subjects: Mutex::new(Bounded::new(cap)),
            api_addresses: Mutex::new(Bounded::new(cap)),
            summary: Mutex::new(Summary {
                since: Instant::now(),
                refused: 0,
            }),
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Follows the public address in effect, so saving an https address makes
    /// new session cookies `Secure` without a restart.
    pub fn with_public_url(mut self, public_url: aurora_store::settings::LiveUrl) -> Shield {
        self.public_url = Some(public_url);
        self
    }

    /// Whether session cookies get `Secure` and the `__Host-` prefix now: the
    /// settings say so (TLS here, or an https start flag), or the public
    /// address in effect is https.
    pub fn secure_cookies(&self) -> bool {
        self.settings.secure_cookies
            || self.public_url.as_ref().is_some_and(|live| {
                live.current()
                    .is_some_and(|url| url.starts_with("https://"))
            })
    }

    pub fn cookie_name(&self) -> &'static str {
        session_cookie_name(self.secure_cookies())
    }

    /// The address the limits count a request against; see the module docs.
    pub fn client_ip(&self, extensions: &Extensions, headers: &HeaderMap) -> IpAddr {
        let peer = extensions
            .get::<ConnectInfo<Peer>>()
            .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |info| info.0.0.ip());
        if !self.settings.trust_proxy {
            return peer;
        }
        headers
            .get_all("x-forwarded-for")
            .iter()
            .rev()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|line| line.rsplit(','))
            .find_map(|part| part.trim().parse::<IpAddr>().ok())
            .unwrap_or(peer)
    }

    /// Call before looking at a password. `Err` means answer 429.
    pub fn check_sign_in(&self, ip: IpAddr, name: &str) -> Result<(), Throttled> {
        self.check_sign_in_at(Instant::now(), ip, name)
    }

    fn check_sign_in_at(&self, now: Instant, ip: IpAddr, name: &str) -> Result<(), Throttled> {
        let limits = self.settings.limits;
        let by_user = if limits.signin_per_user == 0 {
            Ok(())
        } else {
            let mut users = locked(&self.signin_users);
            match users.get_mut(&name_key(name)) {
                Some(failures) => failures.check(now, limits.signin_per_user),
                None => Ok(()),
            }
        };
        let by_address = if limits.signin_per_address == 0 {
            Ok(())
        } else {
            let mut addresses = locked(&self.signin_addresses);
            match addresses.get_mut(&ip) {
                Some(failures) => failures.check(now, limits.signin_per_address),
                None => Ok(()),
            }
        };
        let result = match (by_user, by_address) {
            (Ok(()), Ok(())) => return Ok(()),
            (Err(a), Err(b)) => Err(Throttled {
                retry_after_secs: a.retry_after_secs.max(b.retry_after_secs),
            }),
            (Err(only), Ok(())) | (Ok(()), Err(only)) => Err(only),
        };
        self.note_refusal();
        result
    }

    pub fn record_sign_in_failure(&self, ip: IpAddr, name: &str) {
        self.record_sign_in_failure_at(Instant::now(), ip, name);
    }

    fn record_sign_in_failure_at(&self, now: Instant, ip: IpAddr, name: &str) {
        let limits = self.settings.limits;
        if limits.signin_per_user > 0 {
            locked(&self.signin_users)
                .get_or_insert_with(&name_key(name), Failures::default)
                .record(now, limits.signin_per_user);
        }
        if limits.signin_per_address > 0 {
            locked(&self.signin_addresses)
                .get_or_insert_with(&ip, Failures::default)
                .record(now, limits.signin_per_address);
        }
    }

    /// Clears the user name's counter. The address counter stays: one
    /// account's password must not buy a guessing allowance on others.
    pub fn record_sign_in_success(&self, name: &str) {
        locked(&self.signin_users).remove(&name_key(name));
    }

    /// Counts one API call. `subject` is the authenticated key or user; `None`
    /// means no valid credentials, counted against the address.
    pub fn check_api(&self, ip: IpAddr, subject: Option<Subject>) -> Result<(), Throttled> {
        self.check_api_at(Instant::now(), ip, subject)
    }

    fn check_api_at(
        &self,
        now: Instant,
        ip: IpAddr,
        subject: Option<Subject>,
    ) -> Result<(), Throttled> {
        let limits = self.settings.limits;
        let result = match subject {
            Some(subject) if limits.api_per_key > 0 => locked(&self.api_subjects)
                .get_or_insert_with(&subject, || Bucket::full(now, limits.api_per_key))
                .take(now, limits.api_per_key),
            None if limits.api_per_address > 0 => locked(&self.api_addresses)
                .get_or_insert_with(&ip, || Bucket::full(now, limits.api_per_address))
                .take(now, limits.api_per_address),
            _ => Ok(()),
        };
        if result.is_err() {
            self.note_refusal();
        }
        result
    }

    fn note_refusal(&self) {
        let mut summary = locked(&self.summary);
        summary.refused += 1;
        let now = Instant::now();
        if now.saturating_duration_since(summary.since) >= SUMMARY_EVERY {
            tracing::warn!(
                refused = summary.refused,
                "rate limits refused requests in the last minute"
            );
            summary.refused = 0;
            summary.since = now;
        }
    }

    #[cfg(test)]
    fn tracked(&self) -> [usize; 4] {
        [
            locked(&self.signin_users).len(),
            locked(&self.signin_addresses).len(),
            locked(&self.api_subjects).len(),
            locked(&self.api_addresses).len(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, last))
    }

    fn shield(limits: Limits) -> Shield {
        Shield::new(Settings {
            limits,
            ..Settings::default()
        })
    }

    #[test]
    fn sign_in_locks_a_user_name_after_the_limit_and_frees_it_after_the_window() {
        let shield = shield(Limits::default());
        let start = Instant::now();
        for n in 0..5 {
            // A different address each time: only the name is counted.
            assert!(shield.check_sign_in_at(start, ip(n), "Alice").is_ok());
            shield.record_sign_in_failure_at(start, ip(n), "Alice");
        }
        let blocked = shield
            .check_sign_in_at(start, ip(99), " alice ")
            .unwrap_err();
        assert!(blocked.retry_after_secs > 14 * 60);
        assert!(shield.check_sign_in_at(start, ip(99), "bob").is_ok());

        let later = start + SIGNIN_WINDOW + Duration::from_secs(1);
        assert!(shield.check_sign_in_at(later, ip(99), "alice").is_ok());
    }

    #[test]
    fn sign_in_locks_an_address_and_success_does_not_reset_it() {
        let shield = shield(Limits::default());
        let now = Instant::now();
        for n in 0..20 {
            let name = format!("user{n}");
            assert!(shield.check_sign_in_at(now, ip(1), &name).is_ok());
            shield.record_sign_in_failure_at(now, ip(1), &name);
            shield.record_sign_in_success(&name);
        }
        assert!(shield.check_sign_in_at(now, ip(1), "fresh").is_err());
        assert!(shield.check_sign_in_at(now, ip(2), "fresh").is_ok());
    }

    #[test]
    fn success_clears_the_user_counter() {
        let shield = shield(Limits::default());
        let now = Instant::now();
        for _ in 0..4 {
            shield.record_sign_in_failure_at(now, ip(1), "alice");
        }
        shield.record_sign_in_success("alice");
        for _ in 0..4 {
            shield.record_sign_in_failure_at(now, ip(2), "alice");
        }
        assert!(shield.check_sign_in_at(now, ip(3), "alice").is_ok());
    }

    #[test]
    fn zero_turns_a_limit_off() {
        let shield = shield(Limits {
            signin_per_user: 0,
            signin_per_address: 0,
            api_per_key: 0,
            api_per_address: 0,
        });
        let now = Instant::now();
        for _ in 0..1000 {
            shield.record_sign_in_failure_at(now, ip(1), "alice");
            assert!(shield.check_sign_in_at(now, ip(1), "alice").is_ok());
            assert!(shield.check_api_at(now, ip(1), None).is_ok());
            assert!(
                shield
                    .check_api_at(now, ip(1), Some(Subject::User(1)))
                    .is_ok()
            );
        }
        assert_eq!(shield.tracked(), [0, 0, 0, 0]);
    }

    #[test]
    fn api_bucket_refills_over_time() {
        let shield = shield(Limits {
            api_per_key: 60,
            api_per_address: 6,
            ..Limits::default()
        });
        let start = Instant::now();
        let key = Some(Subject::key("aur_secret"));
        for _ in 0..60 {
            assert!(shield.check_api_at(start, ip(1), key).is_ok());
        }
        let blocked = shield.check_api_at(start, ip(1), key).unwrap_err();
        assert_eq!(blocked.retry_after_secs, 1);
        // Another key and the anonymous bucket are separate.
        assert!(
            shield
                .check_api_at(start, ip(1), Some(Subject::key("other")))
                .is_ok()
        );
        for _ in 0..6 {
            assert!(shield.check_api_at(start, ip(1), None).is_ok());
        }
        let blocked = shield.check_api_at(start, ip(1), None).unwrap_err();
        assert_eq!(blocked.retry_after_secs, 10);
        assert!(shield.check_api_at(start, ip(2), None).is_ok());

        let later = start + Duration::from_secs(2);
        assert!(shield.check_api_at(later, ip(1), key).is_ok());
        assert!(shield.check_api_at(later, ip(1), key).is_ok());
        assert!(shield.check_api_at(later, ip(1), key).is_err());
    }

    #[test]
    fn memory_is_bounded_and_the_oldest_entries_go_first() {
        let shield = Shield::new(Settings {
            max_tracked: 50,
            ..Settings::default()
        });
        let now = Instant::now();
        for n in 0..5_000u32 {
            let name = format!("name-{n}");
            shield.record_sign_in_failure_at(now, ip(1), &name);
            let address = IpAddr::V4(Ipv4Addr::from(n));
            shield.record_sign_in_failure_at(now, address, &name);
            let _ = shield.check_api_at(now, address, None);
            let _ = shield.check_api_at(now, address, Some(Subject::User(i64::from(n))));
        }
        assert!(
            shield.tracked().iter().all(|&len| len <= 50),
            "{:?}",
            shield.tracked()
        );
        // The newest name is still tracked, the first one was evicted.
        for _ in 0..5 {
            shield.record_sign_in_failure_at(now, ip(7), "name-4999");
        }
        assert!(shield.check_sign_in_at(now, ip(8), "name-4999").is_err());
        assert!(shield.check_sign_in_at(now, ip(8), "name-0").is_ok());
    }

    #[test]
    fn forwarded_for_is_ignored_unless_the_proxy_is_trusted() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "6.6.6.6, 9.9.9.9".parse().unwrap());
        let mut extensions = Extensions::new();
        extensions.insert(ConnectInfo(Peer("192.0.2.1:5000".parse().unwrap())));

        let direct = Shield::default();
        assert_eq!(
            direct.client_ip(&extensions, &headers),
            "192.0.2.1".parse::<IpAddr>().unwrap()
        );

        let behind = Shield::new(Settings {
            trust_proxy: true,
            ..Settings::default()
        });
        assert_eq!(
            behind.client_ip(&extensions, &headers),
            "9.9.9.9".parse::<IpAddr>().unwrap()
        );
        headers.insert("x-forwarded-for", "not an address".parse().unwrap());
        assert_eq!(
            behind.client_ip(&extensions, &headers),
            "192.0.2.1".parse::<IpAddr>().unwrap()
        );
    }
}
