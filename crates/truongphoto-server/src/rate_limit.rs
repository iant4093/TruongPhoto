use axum::http::HeaderMap;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use truongphoto_core::ClientKind;

const WINDOW_DURATION: Duration = Duration::from_secs(15 * 60);
const STALE_BUCKET_AGE: Duration = Duration::from_secs(30 * 60);
const FREE_ATTEMPTS: u32 = 5;
const MAX_BACKOFF_SECS: u64 = 300;
const MAX_BUCKETS: usize = 8_192;

/// Rate-limiting bucket key derived from peer network identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RateKey {
    TailscaleUser(String),
    ForwardedIp(IpAddr),
    DirectIp(IpAddr),
}

impl RateKey {
    /// Canonical string representation used when binding `tp_gate` cookies to a peer.
    pub fn canonical_str(&self) -> String {
        match self {
            Self::TailscaleUser(login) => format!("ts:{login}"),
            Self::ForwardedIp(ip) => format!("xff:{ip}"),
            Self::DirectIp(ip) => format!("ip:{ip}"),
        }
    }
}

/// Resolved peer identity and trust flags for an incoming HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    pub peer_ip: IpAddr,
    pub rate_key: RateKey,
    pub is_proxied_tailscale: bool,
    pub is_direct_loopback: bool,
    pub is_https: bool,
}

/// The Host header's name, lower-cased, without port or brackets. `None` when absent.
fn host_name(headers: &HeaderMap) -> Option<String> {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())?;
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.rsplit_once(':').map_or(host, |(name, port)| {
            if port.chars().all(|c| c.is_ascii_digit()) {
                name
            } else {
                host
            }
        })
    };
    Some(name.trim_end_matches('.').to_ascii_lowercase())
}

/// Whether the request is addressed to this computer by a loopback name (the desktop app).
/// A web page that rebinds its own domain to 127.0.0.1 keeps its own name in Host. Browsers
/// always send Host, so a request without one can't come from such a page.
pub(crate) fn host_is_local(headers: &HeaderMap) -> bool {
    let Some(name) = host_name(headers) else {
        return true;
    };
    matches!(
        name.as_str(),
        "localhost" | "127.0.0.1" | "::1" | "tauri.localhost"
    ) || name.ends_with(".localhost")
}

/// Whether the request's Host is a name Tailscale Serve forwards: a Tailscale name or address,
/// or a loopback name. Nobody else can point these names at this computer.
fn host_is_tailscale_or_local(headers: &HeaderMap) -> bool {
    let Some(name) = host_name(headers) else {
        return false;
    };
    let tailscale_ip = match name.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback() || (a == 100 && (64..128).contains(&b))
        }
        Ok(IpAddr::V6(ip)) => {
            let seg = ip.segments();
            ip.is_loopback() || (seg[0] == 0xfd7a && seg[1] == 0x115c && seg[2] == 0xa1e0)
        }
        Err(_) => false,
    };
    tailscale_ip
        || name == "localhost"
        || name.ends_with(".localhost")
        || name.ends_with(".ts.net")
        || name.ends_with(".beta.tailscale.net")
}

/// The address a lockout bucket is kept for. IPv6 devices pick from a whole /64 of addresses,
/// so all of them count as one device.
fn rate_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) if !v6.is_loopback() && v6.to_ipv4_mapped().is_none() => {
            let seg = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(
                seg[0], seg[1], seg[2], seg[3], 0, 0, 0, 0,
            ))
        }
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

impl PeerIdentity {
    /// Resolves peer identity from socket peer IP, request headers, and URI scheme.
    ///
    /// Proxy headers (`Tailscale-User-Login`, `X-Forwarded-For`, `X-Forwarded-Proto`)
    /// are honored **only** when the underlying TCP peer is loopback.
    pub fn from_request(peer_ip: IpAddr, headers: &HeaderMap, is_uri_https: bool) -> Self {
        let forwarded_proto_https = peer_ip.is_loopback()
            && headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("https"));
        let is_https = forwarded_proto_https || is_uri_https;

        if !peer_ip.is_loopback() {
            return Self {
                peer_ip,
                rate_key: RateKey::DirectIp(rate_ip(peer_ip)),
                is_proxied_tailscale: false,
                is_direct_loopback: false,
                is_https,
            };
        }

        // A web page that rebinds its own domain to 127.0.0.1 can send these headers too, and
        // would get a fresh lockout bucket for every made-up value. Proxies the app is meant
        // to sit behind (Tailscale Serve) keep a recognisable Host, so for any other name all
        // such requests share one bucket (and never count as this computer's own app).
        let has_proxy_headers =
            headers.contains_key("tailscale-user-login") || headers.contains_key("x-forwarded-for");
        if has_proxy_headers && !host_is_tailscale_or_local(headers) {
            return Self {
                peer_ip,
                rate_key: RateKey::DirectIp(peer_ip),
                is_proxied_tailscale: false,
                is_direct_loopback: false,
                is_https,
            };
        }

        if let Some(login) = headers
            .get("tailscale-user-login")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Self {
                peer_ip,
                rate_key: RateKey::TailscaleUser(login.to_ascii_lowercase()),
                is_proxied_tailscale: true,
                is_direct_loopback: false,
                is_https,
            };
        }

        if let Some(xff_val) = headers.get("x-forwarded-for") {
            // Use the rightmost entry appended by the local trusted reverse proxy so clients
            // cannot spoof a fresh leftmost IP per attempt.
            let rate_key = xff_val
                .to_str()
                .ok()
                .and_then(|raw| raw.rsplit(',').next())
                .map(str::trim)
                .and_then(|last| last.parse::<IpAddr>().ok())
                .map(|ip| RateKey::ForwardedIp(rate_ip(ip)))
                .unwrap_or(RateKey::DirectIp(peer_ip));

            return Self {
                peer_ip,
                rate_key,
                is_proxied_tailscale: false,
                is_direct_loopback: false,
                is_https,
            };
        }

        Self {
            peer_ip,
            rate_key: RateKey::DirectIp(peer_ip),
            is_proxied_tailscale: false,
            // Only the desktop app, which addresses this computer by a loopback name.
            is_direct_loopback: host_is_local(headers),
            is_https,
        }
    }

    pub fn client_kind(&self) -> ClientKind {
        if self.is_proxied_tailscale {
            ClientKind::Tailscale
        } else {
            ClientKind::Web
        }
    }

    pub fn ip_string(&self) -> String {
        match &self.rate_key {
            RateKey::ForwardedIp(ip) => ip.to_string(),
            RateKey::DirectIp(ip) => ip.to_string(),
            RateKey::TailscaleUser(login) => format!("tailscale:{login}"),
        }
    }
}

#[derive(Debug, Clone)]
struct Bucket {
    failures: u32,
    window_start: Instant,
    last_attempt: Instant,
    locked_until: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ScopedBucketKey {
    scope: String,
    key: RateKey,
}

/// Wrong profile PINs allowed per account (from any device) before it starts locking.
const ACCOUNT_FREE_FAILURES: u32 = 10;
/// Longest single account lock.
const ACCOUNT_MAX_LOCK: Duration = Duration::from_secs(6 * 60 * 60);
/// An account's failure count only resets after this long with no wrong PIN.
const ACCOUNT_FAILURE_MEMORY: Duration = Duration::from_secs(24 * 60 * 60);

/// Wrong-PIN history of one account, across every device.
struct AccountGuard {
    failures: u32,
    last_failure: Instant,
    locked_until: Option<Instant>,
}

/// Per-peer, per-stage exponential backoff rate limiter for PIN authentication endpoints, plus a
/// per-account limit so guessing a 4-digit profile PIN from several devices (or by waiting out
/// the per-device window) stays impractical.
pub struct AuthRateLimiter {
    buckets: Mutex<HashMap<ScopedBucketKey, Bucket>>,
    accounts: Mutex<HashMap<String, AccountGuard>>,
    /// Wrong server PINs from every device together: `(count, window start)`.
    server_pin_global: Mutex<(u32, Instant)>,
}

/// Wrong server PINs allowed per [`SERVER_PIN_GLOBAL_WINDOW`] from all other devices together,
/// so many devices (or made-up addresses) can't each guess at full speed.
const SERVER_PIN_GLOBAL_FAILURES: u32 = 100;
const SERVER_PIN_GLOBAL_WINDOW: Duration = Duration::from_secs(60 * 60);

impl AuthRateLimiter {
    pub fn new() -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            accounts: Mutex::new(HashMap::new()),
            server_pin_global: Mutex::new((0, Instant::now())),
        }
    }

    /// `Err(seconds)` while too many wrong server PINs came in this hour from other devices.
    pub fn check_server_pin_global(&self) -> Result<(), u64> {
        let now = Instant::now();
        let (count, start) = *self.server_pin_global.lock();
        let elapsed = now.duration_since(start);
        if count >= SERVER_PIN_GLOBAL_FAILURES && elapsed < SERVER_PIN_GLOBAL_WINDOW {
            return Err((SERVER_PIN_GLOBAL_WINDOW - elapsed).as_secs().max(1));
        }
        Ok(())
    }

    /// Counts a wrong server PIN from a device other than this computer.
    pub fn record_server_pin_global_failure(&self) {
        let now = Instant::now();
        let mut guard = self.server_pin_global.lock();
        if now.duration_since(guard.1) >= SERVER_PIN_GLOBAL_WINDOW {
            *guard = (0, now);
        }
        guard.0 = guard.0.saturating_add(1);
    }

    /// Whether `account` is locked after too many wrong PINs; `Err(seconds)` while locked.
    pub fn check_account(&self, account: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut accounts = self.accounts.lock();
        let Some(guard) = accounts.get(account) else {
            return Ok(());
        };
        if now.duration_since(guard.last_failure) >= ACCOUNT_FAILURE_MEMORY {
            accounts.remove(account);
            return Ok(());
        }
        match guard.locked_until {
            Some(until) if until > now => Err(until.duration_since(now).as_secs().max(1)),
            _ => Ok(()),
        }
    }

    /// Records a wrong PIN for `account`. After [`ACCOUNT_FREE_FAILURES`], each further one locks
    /// the account for a doubling time (1 minute, 2, 4, ... up to 6 hours).
    pub fn record_account_failure(&self, account: &str) -> Option<u64> {
        let now = Instant::now();
        let mut accounts = self.accounts.lock();
        if accounts.len() >= MAX_BUCKETS && !accounts.contains_key(account) {
            accounts.retain(|_, g| now.duration_since(g.last_failure) < ACCOUNT_FAILURE_MEMORY);
        }
        let guard = accounts.entry(account.to_string()).or_insert(AccountGuard {
            failures: 0,
            last_failure: now,
            locked_until: None,
        });
        if now.duration_since(guard.last_failure) >= ACCOUNT_FAILURE_MEMORY {
            guard.failures = 0;
        }
        guard.failures = guard.failures.saturating_add(1);
        guard.last_failure = now;
        if guard.failures <= ACCOUNT_FREE_FAILURES {
            return None;
        }
        let k = (guard.failures - ACCOUNT_FREE_FAILURES - 1).min(20);
        let lock = Duration::from_secs(60u64.saturating_mul(1u64 << k)).min(ACCOUNT_MAX_LOCK);
        guard.locked_until = Some(now + lock);
        Some(lock.as_secs())
    }

    /// Clears `account`'s wrong-PIN history after a correct PIN.
    /// A right PIN forgives most earlier mistakes, but not all: a full reset would hand someone
    /// guessing a fresh set of free tries after every real sign-in. The rest fades after
    /// [`ACCOUNT_FAILURE_MEMORY`].
    pub fn record_account_success(&self, account: &str) {
        if let Some(guard) = self.accounts.lock().get_mut(account) {
            guard.locked_until = None;
            guard.failures = guard.failures.min(ACCOUNT_FREE_FAILURES / 2);
        }
    }

    /// Checks whether `key` is currently locked out in the default scope.
    pub fn check(&self, key: &RateKey) -> Result<(), u64> {
        self.check_scoped("default", key)
    }

    /// Checks whether `(scope, key)` is currently locked out.
    pub fn check_scoped(&self, scope: &str, key: &RateKey) -> Result<(), u64> {
        let bucket_key = ScopedBucketKey {
            scope: scope.to_string(),
            key: key.clone(),
        };
        self.check_scoped_at(&bucket_key, Instant::now())
    }

    /// Records a failed attempt for `key` in the default scope.
    pub fn record_failure(&self, key: &RateKey) -> Option<u64> {
        self.record_failure_scoped("default", key)
    }

    /// Records a failed attempt for `(scope, key)`.
    ///
    /// The first 5 failures in a 15-minute window return `None` (0 lock delay).
    /// Failure #6+ sets an exponential backoff lock (`2^k` capped at 300s) and returns `Some(secs)`.
    pub fn record_failure_scoped(&self, scope: &str, key: &RateKey) -> Option<u64> {
        let bucket_key = ScopedBucketKey {
            scope: scope.to_string(),
            key: key.clone(),
        };
        self.record_failure_scoped_at(&bucket_key, Instant::now())
    }

    /// Clears rate-limit state for `key` in the default scope after successful verification.
    pub fn record_success(&self, key: &RateKey) {
        self.record_success_scoped("default", key);
    }

    /// Clears rate-limit state for `(scope, key)` after successful verification.
    pub fn record_success_scoped(&self, scope: &str, key: &RateKey) {
        let bucket_key = ScopedBucketKey {
            scope: scope.to_string(),
            key: key.clone(),
        };
        self.buckets.lock().remove(&bucket_key);
    }

    #[cfg(test)]
    fn check_at(&self, key: &RateKey, now: Instant) -> Result<(), u64> {
        let bucket_key = ScopedBucketKey {
            scope: "default".to_string(),
            key: key.clone(),
        };
        self.check_scoped_at(&bucket_key, now)
    }

    #[cfg(test)]
    fn record_failure_at(&self, key: &RateKey, now: Instant) -> Option<u64> {
        let bucket_key = ScopedBucketKey {
            scope: "default".to_string(),
            key: key.clone(),
        };
        self.record_failure_scoped_at(&bucket_key, now)
    }

    fn check_scoped_at(&self, key: &ScopedBucketKey, now: Instant) -> Result<(), u64> {
        let mut buckets = self.buckets.lock();
        let Some(bucket) = buckets.get(key) else {
            return Ok(());
        };

        if now.duration_since(bucket.window_start) >= WINDOW_DURATION {
            buckets.remove(key);
            return Ok(());
        }

        if let Some(until) = bucket.locked_until {
            if until > now {
                let remaining = until.duration_since(now);
                let secs = remaining
                    .as_secs()
                    .saturating_add(u64::from(remaining.subsec_nanos() > 0))
                    .max(1);
                return Err(secs);
            }
        }

        Ok(())
    }

    fn record_failure_scoped_at(&self, key: &ScopedBucketKey, now: Instant) -> Option<u64> {
        let mut buckets = self.buckets.lock();
        buckets.retain(|_, b| now.duration_since(b.last_attempt) < STALE_BUCKET_AGE);
        if buckets.len() >= MAX_BUCKETS && !buckets.contains_key(key) {
            // Evict the oldest 25% of buckets to bound memory under spoofed-IP/key floods.
            let mut entries: Vec<(ScopedBucketKey, Instant)> = buckets
                .iter()
                .map(|(k, v)| (k.clone(), v.last_attempt))
                .collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let drop_n = (MAX_BUCKETS / 4).max(1);
            for (old_k, _) in entries.into_iter().take(drop_n) {
                buckets.remove(&old_k);
            }
        }

        let bucket = buckets.entry(key.clone()).or_insert_with(|| Bucket {
            failures: 0,
            window_start: now,
            last_attempt: now,
            locked_until: None,
        });

        if now.duration_since(bucket.window_start) >= WINDOW_DURATION {
            bucket.failures = 0;
            bucket.window_start = now;
            bucket.locked_until = None;
        }

        bucket.failures = bucket.failures.saturating_add(1);
        bucket.last_attempt = now;

        if bucket.failures <= FREE_ATTEMPTS {
            None
        } else {
            let k = bucket.failures - FREE_ATTEMPTS;
            let lock_secs = 2u64.saturating_pow(k.min(9)).min(MAX_BACKOFF_SECS);
            bucket.locked_until = Some(now + Duration::from_secs(lock_secs));
            Some(lock_secs)
        }
    }
}

impl Default for AuthRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn peer_identity_trusts_proxy_headers_only_on_loopback() {
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));

        let mut headers = HeaderMap::new();
        headers.insert("tailscale-user-login", "Alice@Example.com".parse().unwrap());
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        headers.insert("host", "photos.tail1234.ts.net".parse().unwrap());

        let ts_peer = PeerIdentity::from_request(loopback, &headers, false);
        assert_eq!(
            ts_peer.rate_key,
            RateKey::TailscaleUser("alice@example.com".to_string())
        );
        assert!(ts_peer.is_proxied_tailscale);
        assert!(!ts_peer.is_direct_loopback);
        assert!(ts_peer.is_https);

        let lan_spoofed = PeerIdentity::from_request(lan, &headers, false);
        assert_eq!(lan_spoofed.rate_key, RateKey::DirectIp(lan));
        assert!(!lan_spoofed.is_proxied_tailscale);
        assert!(!lan_spoofed.is_direct_loopback);
        assert!(!lan_spoofed.is_https);

        // A rebound web page (Host: its own domain) can't pick its own lockout bucket.
        let mut rebound = headers.clone();
        rebound.insert("host", "evil.example.com:38421".parse().unwrap());
        let rebound = PeerIdentity::from_request(loopback, &rebound, false);
        assert_eq!(rebound.rate_key, RateKey::DirectIp(loopback));
        assert!(!rebound.is_proxied_tailscale);
        assert!(!rebound.is_direct_loopback);

        let direct = PeerIdentity::from_request(loopback, &HeaderMap::new(), false);
        assert_eq!(direct.rate_key, RateKey::DirectIp(loopback));
        assert!(direct.is_direct_loopback);
        assert!(!direct.is_https);

        // A rebound page without proxy headers is still not this computer's own app.
        let mut evil = HeaderMap::new();
        evil.insert("host", "evil.example.com".parse().unwrap());
        assert!(!PeerIdentity::from_request(loopback, &evil, false).is_direct_loopback);
        let mut app = HeaderMap::new();
        app.insert("host", "127.0.0.1:47123".parse().unwrap());
        assert!(PeerIdentity::from_request(loopback, &app, false).is_direct_loopback);

        // `.local` names can be answered by anyone on the network: no made-up buckets.
        let mut mdns = headers.clone();
        mdns.insert("host", "evil.local".parse().unwrap());
        let mdns = PeerIdentity::from_request(loopback, &mdns, false);
        assert_eq!(mdns.rate_key, RateKey::DirectIp(loopback));
    }

    #[test]
    fn rate_limiter_allows_five_failures_then_exponentially_backs_off() {
        let limiter = AuthRateLimiter::new();
        let key = RateKey::DirectIp(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)));
        let base = Instant::now();

        for _ in 0..5 {
            assert!(limiter.check_at(&key, base).is_ok());
            assert_eq!(limiter.record_failure_at(&key, base), None);
        }

        // Failure #6 -> 2s lock
        assert_eq!(limiter.record_failure_at(&key, base), Some(2));
        assert_eq!(limiter.check_at(&key, base), Err(2));

        // After 3s, lock expires; failure #7 -> 4s lock
        let t1 = base + Duration::from_secs(3);
        assert!(limiter.check_at(&key, t1).is_ok());
        assert_eq!(limiter.record_failure_at(&key, t1), Some(4));

        // Success clears bucket
        limiter.record_success(&key);
        assert!(limiter.check_at(&key, t1).is_ok());
    }
}
