//! In-process per-IP rate limiting (single-node; Redis noted for multi-instance).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::state::AppState;

/// Sliding-window counter per IP per bucket.
#[derive(Default)]
struct Window {
    count: u32,
    window_start: Option<Instant>,
}
/// Rate limiter with named buckets and configurable limits.
pub struct RateLimiter {
    buckets: Arc<Mutex<HashMap<(String, String), Window>>>,
    /// When expired windows were last swept out.
    last_sweep: Mutex<Option<Instant>>,
    limits: HashMap<String, (u32, Duration)>,
}

impl RateLimiter {
    /// Creates a limiter from `(bucket, max_requests, window)` triples.
    #[must_use]
    pub fn new(limits: Vec<(&str, u32, u64)>) -> Self {
        Self {
            buckets: Arc::new(Mutex::new(HashMap::new())),
            last_sweep: Mutex::new(None),
            limits: limits
                .into_iter()
                .map(|(name, max, secs)| (name.to_owned(), (max, Duration::from_secs(secs))))
                .collect(),
        }
    }

    /// Checks whether `ip` is allowed for `bucket`; returns false when
    /// rate exceeded.
    #[must_use]
    pub fn check(&self, bucket: &str, ip: &str) -> bool {
        let Some(&(max, window)) = self.limits.get(bucket) else {
            return true;
        };
        let mut map = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (bucket.to_owned(), ip.to_owned());
        let now = Instant::now();
        // Opportunistic sweep: keys include addresses a stranger types,
        // so without it the map only ever grows. At most once per
        // interval, so a map that stays large is not scanned per request.
        if map.len() >= SWEEP_ABOVE && self.sweep_due(now) {
            let limits = &self.limits;
            map.retain(|(name, _), w| {
                let window = limits.get(name).map_or(Duration::ZERO, |l| l.1);
                w.window_start
                    .is_some_and(|start| now.duration_since(start) <= window)
            });
        }
        let entry = map.entry(key).or_insert_with(|| Window {
            count: 0,
            window_start: Some(now),
        });
        let start = entry.window_start.unwrap_or(now);
        if now.duration_since(start) > window {
            entry.count = 0;
            entry.window_start = Some(now);
        }
        if entry.count >= max {
            return false;
        }
        entry.count += 1;
        true
    }

    /// How long until the window of `ip` in `bucket` is over; zero when it
    /// has none.
    #[must_use]
    pub fn wait(&self, bucket: &str, ip: &str) -> Duration {
        let Some(&(_, window)) = self.limits.get(bucket) else {
            return Duration::ZERO;
        };
        let map = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(&(bucket.to_owned(), ip.to_owned()))
            .and_then(|w| w.window_start)
            .map_or(Duration::ZERO, |start| {
                window.saturating_sub(start.elapsed())
            })
    }
}

#[cfg(test)]
impl RateLimiter {
    /// Every `(bucket, key)` the limiter holds a window for.
    pub(crate) fn keys(&self) -> Vec<(String, String)> {
        self.buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }
}

/// Windows kept before expired ones are swept out.
const SWEEP_ABOVE: usize = 10_000;

/// Requests carrying an API key (`Authorization: Bearer vy_...`) one
/// client address may make a minute on `/api/v1/` (outside `/api/v1/plugin/`)
/// and `/api/graphql` / `/api/graphql/ws`, after strict credential and
/// `/form` buckets.
///
/// Picked by [`bucket_for`] from the path and header alone before auth runs;
/// `api-key` is a separate per-address counter from `write` and `global`.
/// Any route that does not verify and reject an invalid key (`Access::Public`
/// REST endpoints, `/api/graphql` and `/api/graphql/ws` when the key does
/// not resolve, and 404 fallbacks) also charges its ordinary header-less
/// bucket via [`ChargedApiKey::enforce_ordinary`], so an unknown key cannot
/// bypass `write` or `global`. On guarded `/api/v1/` routes an unknown key is
/// rejected with 401 at the `api-key` limit (600/min per address); key
/// guessing is not a concern at this rate because keys are `vy_` plus 64
/// hex characters (32 random bytes) looked up by their SHA-256 digest in
/// one indexed query with no slow hash.
pub const API_KEY: &str = "api-key";

/// Registrations one client address may make an hour (phase 98). Checked
/// by the handler, which knows a request is a well-formed registration.
pub const REGISTER: &str = "register";

/// Requests to send a confirmation again one client address may make an
/// hour.
pub const REGISTER_RESEND: &str = "register-resend";

/// Registration confirmation mails one email address may be sent an hour, whichever
/// route and client address ask. Keyed by the address ([`address_key`]),
/// not the client. A password-reset request for an unconfirmed account
/// counts here too.
pub const CONFIRMATION_MAIL: &str = "confirmation-mail";

/// Form confirmation mails one email address may be sent an hour, over all
/// forms. Keyed by [`address_key`]. Apart from [`CONFIRMATION_MAIL`], so
/// form entries and registrations never use up each other's mails.
pub const FORM_CONFIRMATION_MAIL: &str = "form-confirmation-mail";

/// Password-reset requests (`/auth/forgot`) one email address may make an
/// hour, whatever the account and whoever asks. Keyed by
/// [`address_key`].
pub const RESET_MAIL: &str = "reset-mail";

/// Requests to the administration assistant one person may make in ten
/// minutes. Keyed by the user, wherever they are signed in.
pub const ADMIN_PLAN: &str = "admin-plan";

/// Questions one client address may ask the site (`/api/v1/ask`) a minute.
pub const ASK_SITE: &str = "ask-site";

/// Questions one client address may ask the site a day.
pub const ASK_SITE_DAY: &str = "ask-site-day";

/// The key an email address is counted under by every per-address bucket:
/// [`address_digest`] in hex, so 64 bytes whatever was typed. `None` for
/// anything that is not an address by registration's rule
/// ([`vyasa_core::user::normalized_email`]: at most 254 bytes, an `@`
/// between a local part and a domain, no whitespace), applied to the
/// folded address ([`fold_address`]) so every spelling the database finds
/// the account by is judged alike. A caller answers such a request exactly
/// as any other and counts nothing: no mail can go to it, and counting it
/// would have the limiter hold, for an hour, whatever a client typed.
#[must_use]
pub fn address_key(email: &str) -> Option<String> {
    let folded = fold_address(email);
    vyasa_core::user::normalized_email(&folded).ok()?;
    Some(hex::encode(digest(&folded)))
}

/// The SHA-256 of an address as the database compares it
/// ([`fold_address`]): every spelling that finds the account is one
/// digest. Not checked: the sign-in lockout counts every attempt by it,
/// whatever was typed.
#[must_use]
pub fn address_digest(email: &str) -> [u8; 32] {
    digest(&fold_address(email))
}

/// An address as `citext` compares it: surrounding whitespace dropped and
/// each character lowercased as PostgreSQL's `lower()` does, one character
/// for one. Rust's full mapping turns 'İ' (U+0130) into two characters
/// ("i" and a combining dot); the database makes it 'i', so the first is
/// taken. The Kelvin sign (U+212A) is 'k' either way.
/// One definition, shared with registration's length rule
/// ([`vyasa_core::user::fold_email`]).
#[must_use]
pub fn fold_address(email: &str) -> String {
    vyasa_core::user::fold_email(email)
}

fn digest(folded: &str) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(folded.as_bytes()).into()
}

/// The least time between two sweeps.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

impl RateLimiter {
    /// Whether a sweep may run now; records it when so.
    fn sweep_due(&self, now: Instant) -> bool {
        let mut last = self
            .last_sweep
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.is_some_and(|at| now.duration_since(at) < SWEEP_INTERVAL) {
            return false;
        }
        *last = Some(now);
        true
    }
}

/// Buckets, chosen so a brute-force attempt on the login endpoint is limited
/// far more tightly than ordinary reads.
///
/// `(bucket, max requests, window seconds)`. [`REGISTER`],
/// [`REGISTER_RESEND`], [`CONFIRMATION_MAIL`], [`FORM_CONFIRMATION_MAIL`],
/// [`RESET_MAIL`], [`ASK_SITE`], [`ASK_SITE_DAY`] and [`ADMIN_PLAN`] are not
/// picked by [`bucket_for`]: handlers check them where the key is known.
pub const DEFAULT_LIMITS: [(&str, u32, u64); 13] = [
    (ASK_SITE, 5, 60),
    (ASK_SITE_DAY, 30, 86_400),
    // Credential endpoints: enough for a person who mistypes, not enough to
    // grind through a password list.
    ("auth", 10, 60),
    // Public lead/newsletter forms: a person submits once, maybe twice.
    ("form", 5, 60),
    // Anything that changes state.
    ("write", 60, 60),
    // Everything else, as a backstop against scraping.
    ("global", 300, 60),
    // Requests that carry an API key (`Authorization: Bearer vy_...`): a
    // deploy or sync job makes many writes in a burst and must not share
    // the 60/min `write` bucket with a person's browser.
    (API_KEY, 600, 60),
    (REGISTER, 5, 3600),
    (REGISTER_RESEND, 5, 3600),
    (CONFIRMATION_MAIL, 3, 3600),
    (FORM_CONFIRMATION_MAIL, 3, 3600),
    (RESET_MAIL, 3, 3600),
    (ADMIN_PLAN, 10, 600),
];

/// Whether the request carries an API key (`Authorization: Bearer vy_...`).
fn has_api_key(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| t.starts_with("vy_"))
}

/// Whether the path can authenticate with an API key and reject an invalid
/// one (either at `authz::authorize` or in GraphQL's `resolve_principal`
/// fallback check). Plugin routes (`/api/v1/plugin/...`) use `MaybePrincipal`
/// and stay on their ordinary buckets.
fn is_api_key_path(path: &str) -> bool {
    (path.starts_with("/api/v1/") && !path.starts_with("/api/v1/plugin/"))
        || path == "/api/graphql"
        || path == "/api/graphql/ws"
}

/// Picks the ordinary (header-less) bucket for a request.
fn ordinary_bucket(method: &Method, path: &str) -> &'static str {
    if path.starts_with("/api/v1/auth/login")
        || path.starts_with("/api/v1/users") && method == Method::POST
    {
        "auth"
    } else if path == "/form" && method == Method::POST {
        "form"
    } else if matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        "write"
    } else {
        "global"
    }
}

/// Picks the bucket for a request. Most specific path rules win first.
fn bucket_for(method: &Method, path: &str, headers: &HeaderMap) -> &'static str {
    let ordinary = ordinary_bucket(method, path);
    if ordinary == "auth" || ordinary == "form" {
        ordinary
    } else if is_api_key_path(path) && has_api_key(headers) {
        API_KEY
    } else {
        ordinary
    }
}

/// Marker attached when [`rate_limit_middleware`] charged [`API_KEY`] rather
/// than the ordinary bucket, so an endpoint that accepts unauthenticated or
/// invalid-key requests still enforces the ordinary per-address limit.
#[derive(Clone, Debug)]
pub(crate) struct ChargedApiKey {
    ip: String,
    ordinary_bucket: &'static str,
    charged_ordinary: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ChargedApiKey {
    /// Charges the request's ordinary (header-less) bucket at most once,
    /// returning `Some(429)` if that bucket is exhausted.
    #[must_use]
    pub(crate) fn enforce_ordinary(&self, state: &AppState) -> Option<Response> {
        if self
            .charged_ordinary
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        (!state.rate_limiter.check(self.ordinary_bucket, &self.ip)).then(too_many_requests)
    }
}

/// Enforces per-IP limits, rejecting with 429 once a bucket is exhausted.
///
/// The client address comes from [`crate::client_ip`]: the socket peer,
/// unless that peer is a configured trusted proxy. A request that reaches
/// the port directly could otherwise write any address it liked into a
/// forwarding header and take a fresh bucket per request.
pub async fn rate_limit_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());
    let ip = crate::client_ip::for_request(&state, peer, req.headers());
    let method = req.method();
    let path = req.uri().path();
    let bucket = bucket_for(method, path, req.headers());
    if !state.rate_limiter.check(bucket, &ip) {
        if bucket == "form" && crate::public::form_submit::wants_json(req.headers()) {
            return crate::public::form_submit::rate_limited_json();
        }
        return too_many_requests();
    }
    if bucket == API_KEY {
        let ordinary = ordinary_bucket(method, path);
        req.extensions_mut().insert(ChargedApiKey {
            ip,
            ordinary_bucket: ordinary,
            charged_ordinary: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
    }
    next.run(req).await
}

/// Returns 429 Too Many Requests with Retry-After.
#[must_use]
pub fn too_many_requests() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(axum::http::header::RETRY_AFTER, "60")],
        "rate limited",
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_up_to_the_limit_then_rejects() {
        let limiter = RateLimiter::new(vec![("auth", 3, 60)]);
        for attempt in 1..=3 {
            assert!(
                limiter.check("auth", "1.2.3.4"),
                "attempt {attempt} allowed"
            );
        }
        assert!(!limiter.check("auth", "1.2.3.4"), "fourth is rejected");
    }

    #[test]
    fn the_wait_is_what_is_left_of_the_window() {
        let limiter = RateLimiter::new(vec![("auth", 1, 60)]);
        assert_eq!(limiter.wait("auth", "1.1.1.1"), Duration::ZERO);
        assert!(limiter.check("auth", "1.1.1.1"));
        let first = limiter.wait("auth", "1.1.1.1");
        assert!(first > Duration::ZERO && first <= Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
        assert!(!limiter.check("auth", "1.1.1.1"));
        assert!(limiter.wait("auth", "1.1.1.1") < first);
        assert_eq!(limiter.wait("auth", "2.2.2.2"), Duration::ZERO);
        assert_eq!(limiter.wait("no-such-bucket", "1.1.1.1"), Duration::ZERO);
    }

    #[test]
    fn limits_are_per_ip_and_per_bucket() {
        let limiter = RateLimiter::new(vec![("auth", 1, 60), ("write", 1, 60)]);
        assert!(limiter.check("auth", "1.1.1.1"));
        assert!(!limiter.check("auth", "1.1.1.1"));
        // A different address is unaffected...
        assert!(limiter.check("auth", "2.2.2.2"));
        // ...and so is a different bucket for the same address.
        assert!(limiter.check("write", "1.1.1.1"));
    }

    #[test]
    fn expired_windows_are_swept_once_the_map_is_large() {
        let limiter = RateLimiter::new(vec![("short", 1, 0), ("long", 1, 3600)]);
        assert!(limiter.check("long", "kept"));
        for n in 0..SWEEP_ABOVE {
            let _ = limiter.check("short", &n.to_string());
        }
        std::thread::sleep(Duration::from_millis(5));
        // Past the threshold: the expired short windows go, the live one
        // stays and still counts.
        let _ = limiter.check("short", "trigger");
        let len = limiter.buckets.lock().unwrap().len();
        assert!(len <= 3, "{len}");
        assert!(!limiter.check("long", "kept"));
        // Refilled past the threshold at once: no second sweep until the
        // interval has passed, so a full map is not scanned on every check.
        for n in 0..SWEEP_ABOVE {
            let _ = limiter.check("short", &format!("again-{n}"));
        }
        std::thread::sleep(Duration::from_millis(5));
        let _ = limiter.check("short", "trigger-again");
        let len = limiter.buckets.lock().unwrap().len();
        assert!(len > SWEEP_ABOVE, "{len}");
    }

    #[test]
    fn an_address_is_counted_by_its_digest_and_nothing_else_is_counted() {
        let key = address_key("Ada@Example.test").expect("an address");
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        // Every spelling that finds the account is one key.
        assert_eq!(address_key("  ada@example.TEST ").as_ref(), Some(&key));
        assert_ne!(address_key("bob@example.test").as_ref(), Some(&key));
        let long = format!("{}@example.test", "a".repeat(250));
        for bad in [
            "",
            "   ",
            "no-at-sign",
            "@example.test",
            "a@",
            "two words@x.test",
            &long,
        ] {
            assert!(address_key(bad).is_none(), "{bad:?}");
        }
        // At the limit is still an address.
        let at_limit = format!("{}@x.test", "a".repeat(254 - "@x.test".len()));
        assert_eq!(address_key(&at_limit).map(|k| k.len()), Some(64));
    }

    #[test]
    fn addresses_fold_as_the_database_compares_them() {
        // citext compares by PostgreSQL's lower(), one character for one:
        // 'İ' is 'i' there, where Rust's full mapping gives "i\u{307}".
        let info = address_key("info@example.test").unwrap();
        assert_eq!(address_key("\u{130}nfo@example.test"), Some(info.clone()));
        assert_eq!(address_key("\u{130}NFO@EXAMPLE.TEST"), Some(info));
        assert_eq!(
            address_digest("\u{130}nfo@example.test"),
            address_digest("info@example.test")
        );
        // The Kelvin sign is 'k'.
        assert_eq!(
            address_key("\u{212A}ate@example.test"),
            address_key("kate@example.test")
        );
        // The length rule is the folded address's: a Kelvin spelling of an
        // address at the limit is that address (and finds its account),
        // and one character more is past it however it is spelt.
        let at_limit = format!("{}@x.test", "k".repeat(254 - "@x.test".len()));
        let kelvin = at_limit.replace('k', "\u{212A}");
        assert!(kelvin.len() > 254);
        assert!(address_key(&at_limit).is_some());
        assert_eq!(address_key(&kelvin), address_key(&at_limit));
        let past = format!("k{at_limit}");
        assert!(address_key(&past).is_none());
        assert!(address_key(&past.replace('k', "\u{212A}")).is_none());
    }

    /// An address registration accepts always has a bucket: the rule is
    /// the folded address's in both places. 'Ⱥ' (U+023A) grows by a byte
    /// when folded, so a spelling that fits as typed can be past the limit
    /// folded — and registration refuses it rather than accepting an
    /// account that could never be sent a link.
    #[test]
    fn an_address_registration_accepts_always_gets_a_bucket() {
        let domain = "@x.test";
        for n in 100..=130 {
            let raw = format!("{}{domain}", "\u{23A}".repeat(n));
            let accepted = vyasa_core::user::normalized_email(&raw).is_ok();
            if accepted {
                assert!(address_key(&raw).is_some(), "accepted but no bucket: {n}");
            }
        }
        let fits = format!("{}{domain}", "\u{23A}".repeat(82));
        assert!(fold_address(&fits).len() <= 254);
        assert!(vyasa_core::user::normalized_email(&fits).is_ok());
        assert!(address_key(&fits).is_some());
        let grows = format!("{}{domain}", "\u{23A}".repeat(123));
        assert!(grows.len() <= 254 && fold_address(&grows).len() > 254);
        assert!(vyasa_core::user::normalized_email(&grows).is_err());
        assert!(address_key(&grows).is_none());
    }

    /// The fold is checked against the database it stands in for.
    #[tokio::test]
    async fn the_fold_is_what_the_database_does() {
        let db = vyasa_testkit::TestDb::new().await;
        for raw in [
            "\u{130}nfo@Example.TEST",
            "\u{212A}ate@example.test",
            "\u{c5}SA@\u{d6}RE.TEST",
            "  Ada@Example.Test ",
        ] {
            let lowered: String = sqlx::query_scalar("SELECT lower(btrim($1))")
                .bind(raw)
                .fetch_one(db.pool())
                .await
                .unwrap();
            assert_eq!(fold_address(raw), lowered, "{raw:?}");
            let same: bool = sqlx::query_scalar("SELECT $1::citext = $2::citext")
                .bind(raw.trim())
                .bind(fold_address(raw))
                .fetch_one(db.pool())
                .await
                .unwrap();
            assert!(same, "{raw:?}");
        }
    }

    #[test]
    fn an_unknown_bucket_is_never_limited() {
        let limiter = RateLimiter::new(vec![("auth", 1, 60)]);
        for _ in 0..100 {
            assert!(limiter.check("not-configured", "1.1.1.1"));
        }
    }

    #[test]
    fn login_is_bucketed_more_tightly_than_reads() {
        let none = HeaderMap::new();
        assert_eq!(
            bucket_for(&Method::POST, "/api/v1/auth/login", &none),
            "auth"
        );
        assert_eq!(bucket_for(&Method::POST, "/api/v1/posts", &none), "write");
        assert_eq!(
            bucket_for(&Method::DELETE, "/api/v1/posts/1", &none),
            "write"
        );
        assert_eq!(bucket_for(&Method::GET, "/api/v1/posts", &none), "global");
        assert_eq!(bucket_for(&Method::GET, "/", &none), "global");
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        h
    }

    #[test]
    fn a_request_with_an_api_key_has_its_own_bucket() {
        let key = bearer("vy_abc");
        assert_eq!(bucket_for(&Method::POST, "/api/v1/posts", &key), API_KEY);
        assert_eq!(bucket_for(&Method::GET, "/api/v1/posts", &key), API_KEY);
        assert_eq!(bucket_for(&Method::POST, "/api/graphql", &key), API_KEY);
        assert_eq!(bucket_for(&Method::GET, "/api/graphql", &key), API_KEY);
        // Not an API key: a session or another scheme keeps its bucket.
        assert_eq!(
            bucket_for(&Method::POST, "/api/v1/posts", &bearer("eyJ")),
            "write"
        );
        // Credential endpoints stay strict whatever the header says.
        assert_eq!(
            bucket_for(&Method::POST, "/api/v1/auth/login", &key),
            "auth"
        );
        // Public forms, public site writes, public reads and plugin routes
        // never switch to the api-key bucket from the header alone.
        assert_eq!(bucket_for(&Method::POST, "/form", &key), "form");
        assert_eq!(bucket_for(&Method::POST, "/unlock", &key), "write");
        assert_eq!(
            bucket_for(&Method::POST, "/post/hello/password", &key),
            "write"
        );
        assert_eq!(bucket_for(&Method::POST, "/comment", &key), "write");
        assert_eq!(bucket_for(&Method::GET, "/", &key), "global");
        assert_eq!(
            bucket_for(&Method::GET, "/api/v1/plugin/docs/status", &key),
            "global"
        );
        assert_eq!(
            bucket_for(&Method::POST, "/api/v1/plugin/docs/sync", &key),
            "write"
        );
        // Exhausting the write bucket leaves the key's bucket untouched.
        let limiter = RateLimiter::new(DEFAULT_LIMITS.to_vec());
        for _ in 0..60 {
            assert!(limiter.check("write", "9.9.9.9"));
        }
        assert!(!limiter.check("write", "9.9.9.9"));
        assert!(limiter.check(API_KEY, "9.9.9.9"));
    }

    fn test_config(dir: &std::path::Path) -> vyasa_common::VyasaConfig {
        vyasa_common::VyasaConfig {
            secret_key: None,
            database_url: vyasa_common::Secret::new("postgres://dummy".to_owned()),
            bind_addr: "127.0.0.1:0".to_owned(),
            media_dir: dir.join("media"),
            index_dir: dir.join("index"),
            registry_dir: dir.join("registry"),
            run_dir: dir.join(".run"),
            debug: true,
            package_trusted_keys: Vec::new(),
            docs_release_prefixes: Vec::new(),
            cms_assistant: false,
            cms_freshness: false,
            cms_import_cleanup: false,
            plugin_quotas: Vec::new(),
            marketplace: vyasa_common::config::SourceConfig::default(),
            updates: vyasa_common::config::SourceConfig::default(),
            db: vyasa_common::DbConfig {
                max_connections: 4,
                acquire_timeout_secs: 5,
                statement_timeout_secs: 30,
            },
            log: vyasa_common::LogConfig::default(),
            jobs: vyasa_common::JobsConfig::default(),
            ai: vyasa_common::AiConfig::default(),
            smtp: None,
            cdn: None,
            storage: None,
            trusted_proxies: Vec::new(),
            trust_cf_connecting_ip: false,
            csp_cloudflare_web_analytics: false,
            social_card_cache_bytes: vyasa_common::config::DEFAULT_SOCIAL_CARD_CACHE_BYTES,
            docs_bundles: None,
            demo: vyasa_common::config::DemoConfig::default(),
        }
    }

    fn fresh_router(db: &vyasa_testkit::TestDb) -> (axum::Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = AppState::new(test_config(dir.path()), db.pool().clone());
        (crate::app_router(&state), dir)
    }

    async fn send_post(
        app: &axum::Router,
        path: &str,
        bearer_token: Option<&str>,
        content_type: &str,
        body: &str,
    ) -> StatusCode {
        use axum::body::Body;
        use tower::ServiceExt as _;
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(axum::http::header::CONTENT_TYPE, content_type);
        if let Some(tok) = bearer_token {
            req = req.header(axum::http::header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        app.clone()
            .oneshot(req.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn forged_api_key_hits_ordinary_limits_at_the_router() {
        let db = vyasa_testkit::TestDb::new().await;
        let fake = Some("vy_made_up");

        // POST /form stays capped at 5/60s (`form`).
        let (app, _d1) = fresh_router(&db);
        for attempt in 1..=5 {
            let s = send_post(&app, "/form", fake, "application/x-www-form-urlencoded", "").await;
            assert_ne!(s, StatusCode::TOO_MANY_REQUESTS, "form #{attempt}");
        }
        assert_eq!(
            send_post(&app, "/form", fake, "application/x-www-form-urlencoded", "").await,
            StatusCode::TOO_MANY_REQUESTS
        );

        // POST /unlock stays capped at 60/60s (`write`).
        let (app, _d2) = fresh_router(&db);
        for attempt in 1..=60 {
            let s = send_post(
                &app,
                "/unlock",
                fake,
                "application/x-www-form-urlencoded",
                "",
            )
            .await;
            assert_ne!(s, StatusCode::TOO_MANY_REQUESTS, "unlock #{attempt}");
        }
        assert_eq!(
            send_post(
                &app,
                "/unlock",
                fake,
                "application/x-www-form-urlencoded",
                ""
            )
            .await,
            StatusCode::TOO_MANY_REQUESTS
        );

        // Access::Public `/api/v1/auth/mfa` still charges `write` (60/60s).
        let (app, _d3) = fresh_router(&db);
        let mfa_body = r#"{"challenge":"c","code":"000000"}"#;
        for attempt in 1..=60 {
            let s = send_post(&app, "/api/v1/auth/mfa", fake, "application/json", mfa_body).await;
            assert_ne!(s, StatusCode::TOO_MANY_REQUESTS, "mfa #{attempt}");
        }
        assert_eq!(
            send_post(&app, "/api/v1/auth/mfa", fake, "application/json", mfa_body).await,
            StatusCode::TOO_MANY_REQUESTS
        );

        // `/api/graphql` with an unverified key falls back to `write` (60/60s).
        let (app, _d4) = fresh_router(&db);
        let gql_body = r#"{"query":"{ __typename }"}"#;
        for attempt in 1..=60 {
            let s = send_post(&app, "/api/graphql", fake, "application/json", gql_body).await;
            assert_ne!(s, StatusCode::TOO_MANY_REQUESTS, "graphql #{attempt}");
        }
        assert_eq!(
            send_post(&app, "/api/graphql", fake, "application/json", gql_body).await,
            StatusCode::TOO_MANY_REQUESTS
        );

        // `/api/v1/auth/login` keeps `auth` (10/60s).
        let (app, _d5) = fresh_router(&db);
        let login_body = r#"{"email":"nobody@example.test","password":"wrong"}"#;
        for attempt in 1..=10 {
            let s = send_post(
                &app,
                "/api/v1/auth/login",
                fake,
                "application/json",
                login_body,
            )
            .await;
            assert_ne!(s, StatusCode::TOO_MANY_REQUESTS, "login #{attempt}");
        }
        assert_eq!(
            send_post(
                &app,
                "/api/v1/auth/login",
                fake,
                "application/json",
                login_body
            )
            .await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn real_api_key_gets_600_per_minute_on_guarded_routes() {
        let db = vyasa_testkit::TestDb::new().await;
        let users = vyasa_db::repo::UsersRepo::new(db.pool().clone());
        let keys = vyasa_db::repo::ApiKeysRepo::new(db.pool().clone());
        let raw_key = "vy_rate_limit_router_test_key_0001";
        let pw = vyasa_core::user::password::hash_password("pw-secret-1").expect("hash");
        users
            .insert(&vyasa_db::repo::NewUser {
                id: 96_801,
                email: "ratelimit@example.test",
                username: "ratelimit",
                display_name: "RateLimit",
                password_hash: Some(&pw),
                role: vyasa_db::models::Role::Editor,
                bio: "",
            })
            .await
            .expect("insert editor");
        keys.insert(
            96_802,
            96_801,
            "router rate limit key",
            &crate::middleware::api_key::ApiKeyPrincipal::hash_raw(raw_key),
            &serde_json::json!(["edit_posts"]),
        )
        .await
        .expect("insert api key");

        let (app, _dir) = fresh_router(&db);
        // Guarded mutating `/api/v1/posts/{id}` with a valid API key bypasses
        // the 60/min `write` bucket and gets the full 600/min `api-key` allowance.
        for attempt in 1..=600 {
            let s = send_post(
                &app,
                "/api/v1/posts/999999/detach",
                Some(raw_key),
                "application/json",
                "{}",
            )
            .await;
            assert_ne!(s, StatusCode::TOO_MANY_REQUESTS, "api-key #{attempt}");
            assert_ne!(s, StatusCode::UNAUTHORIZED, "api-key #{attempt}");
        }
        assert_eq!(
            send_post(
                &app,
                "/api/v1/posts/999999/detach",
                Some(raw_key),
                "application/json",
                "{}"
            )
            .await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[test]
    fn the_login_bucket_is_strictest() {
        let by_name = |name: &str| {
            DEFAULT_LIMITS
                .iter()
                .find(|(b, _, _)| *b == name)
                .map(|(_, max, _)| *max)
                .expect("bucket present")
        };
        assert!(by_name("auth") < by_name("write"));
        assert!(by_name("write") < by_name("global"));
    }
}
