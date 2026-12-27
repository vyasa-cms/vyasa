//! Cookieless analytics: the server counts its own pages.
//!
//! No beacon script, no cookies, no stored IPs — a request that leaves
//! with an HTML 200 on a public path increments day counters, and those
//! aggregates are all that ever exists:
//!
//! * a path × referrer-host view counter, bots counted on their own line;
//! * device class, browser family and `utm_*` tags as day counters;
//! * entry pages, 404s with their referrers and internal search terms;
//! * a unique-visitor count keyed by `sha256(day secret, client, agent,
//!   host)`. The secret is random, lives in memory for one UTC day and is
//!   never written anywhere; the day's hashes are deleted once the day
//!   ends (a purge at startup and every ten minutes). A restart mid-day starts a new secret, so a
//!   visitor can count twice that day, never twice across days.
//!
//! Not counted at all: requests carrying `X-Vyasa-Internal: 1` (link
//! checks, staging QA), `DNT: 1` or `Sec-GPC: 1`, and anyone holding a
//! session cookie (a signed-in author or admin). Bots are filtered by the
//! user agents they announce; the ones that lie are noise this feature can
//! afford.

use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use chrono::NaiveDate;
use sha2::{Digest, Sha256};
use vyasa_db::repo::audience::dim;

use crate::state::AppState;

/// Substrings that mark a self-declared crawler.
const BOT_MARKS: &[&str] = &[
    "bot",
    "crawl",
    "spider",
    "slurp",
    "preview",
    "headless",
    "curl",
    "wget",
    "python-requests",
    "monitor",
    "lighthouse",
    "pingdom",
    "facebookexternalhit",
    // Our own checks and the stock HTTP clients a probe or script uses.
    "vyasa",
    "uptime",
    "check_http",
    "go-http-client",
    "python-urllib",
    "node-fetch",
    "axios",
    "libwww",
    "scrapy",
];

/// True for a user agent that announces automation (or announces
/// nothing, which no browser does).
pub(crate) fn is_bot(user_agent: Option<&str>) -> bool {
    match user_agent {
        None => true,
        Some(ua) => {
            let lower = ua.to_ascii_lowercase();
            lower.is_empty() || BOT_MARKS.iter().any(|m| lower.contains(m))
        }
    }
}

/// A path worth counting: public HTML territory only.
fn countable_path(path: &str) -> bool {
    !(path.starts_with("/admin")
        || path.starts_with("/api")
        || path.starts_with("/preview")
        // Docs bundle previews: unreleased bundles seen by publishers and
        // checkers, never public page views.
        || path == "/docs/_preview"
        || path.starts_with("/docs/_preview/")
        || path.starts_with("/metrics")
        // Form posts and the confirm/delete pages behind a mailed link.
        || path == "/form"
        || path.starts_with("/form/")
        || path == "/favicon.ico")
}

/// The authority (host and port, no userinfo) of an `http(s)` URL, or `None`.
fn authority_of(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let auth = auth.rsplit('@').next().unwrap_or(auth);
    (!auth.is_empty()).then_some(auth)
}

/// True when the `Referer` names this same host (port included, case-insensitive).
fn same_site_referrer(referer: Option<&str>, own_host: &str) -> bool {
    !own_host.is_empty()
        && referer
            .and_then(authority_of)
            .is_some_and(|h| h.eq_ignore_ascii_case(own_host))
}

/// The referring *host*, and only when it is a different site — the
/// visitor's journey inside this site is not the analytics' business.
fn referrer_host(referer: Option<&str>, own_host: &str) -> String {
    let Some(auth) = referer.and_then(authority_of) else {
        return String::new();
    };
    if same_site_referrer(referer, own_host) {
        return String::new();
    }
    let host = auth.rsplit_once(':').map_or(auth, |(h, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            auth
        }
    });
    host.chars().take(100).collect()
}

/// Why a request is not counted at all (not even as a bot).
pub(crate) fn opted_out(headers: &HeaderMap) -> bool {
    let is_one = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == "1")
    };
    is_one("x-vyasa-internal")
        || is_one("dnt")
        || is_one("sec-gpc")
        || headers
            .get_all(axum::http::header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|c| {
                c.split(';').any(|kv| {
                    kv.trim()
                        .strip_prefix(crate::middleware::SESSION_COOKIE)
                        .is_some_and(|rest| rest.starts_with('='))
                })
            })
}

/// `desktop`, `mobile` or `tablet`, from the announced user agent.
fn device_class(user_agent: &str) -> &'static str {
    let ua = user_agent.to_ascii_lowercase();
    if ua.contains("ipad")
        || ua.contains("tablet")
        || (ua.contains("android") && !ua.contains("mobile"))
    {
        "tablet"
    } else if ua.contains("mobi") || ua.contains("iphone") || ua.contains("android") {
        "mobile"
    } else {
        "desktop"
    }
}

/// The browser family, from the announced user agent. Order matters: Edge, Opera and Chrome all say "Chrome".
fn browser_family(user_agent: &str) -> &'static str {
    let ua = user_agent.to_ascii_lowercase();
    if ua.contains("edg/") || ua.contains("edga/") || ua.contains("edgios/") {
        "Edge"
    } else if ua.contains("opr/") || ua.contains("opera") {
        "Opera"
    } else if ua.contains("firefox") || ua.contains("fxios") {
        "Firefox"
    } else if ua.contains("chrome") || ua.contains("crios") {
        "Chrome"
    } else if ua.contains("safari") {
        "Safari"
    } else {
        "Other"
    }
}

/// A tag value kept for the day counters: trimmed, lower-cased, at most 60 characters. The whole value is checked
/// before the cut, so personal text past the 60th character still redacts it.
fn tag_value(raw: &str) -> Option<String> {
    let v = raw.trim();
    if v.is_empty() {
        return None;
    }
    if looks_personal(v) {
        return Some(REDACTED.to_owned());
    }
    Some(v.chars().take(60).collect::<String>().to_lowercase())
}

/// What a stored free-text value becomes when it may name a person.
const REDACTED: &str = "(redacted)";

/// Whether free text a visitor typed or linked to may carry personal data: an email address (any `@`, the fullwidth
/// `＠` included) or a phone or account number (nine or more digits in a row, of any script, spaces, `-`, `.`, `(`,
/// `)` and `+` between them allowed). Dates and version numbers stay below that.
fn looks_personal(text: &str) -> bool {
    let mut text = std::borrow::Cow::Borrowed(text);
    for _ in 0..ENCODING_LAYERS {
        if holds_personal(&text) {
            return true;
        }
        let decoded = percent_decoded(&text);
        if decoded == *text {
            return false;
        }
        text = decoded.into();
    }
    holds_personal(&text)
}

/// Layers of percent-encoding [`looks_personal`] looks through, so `%2540` does not hide an `@`.
const ENCODING_LAYERS: usize = 3;

/// The check itself, on one layer of the text.
fn holds_personal(text: &str) -> bool {
    if text.contains(['@', '\u{FF20}']) {
        return true;
    }
    let mut run = 0;
    for c in text.chars() {
        if c.is_numeric() {
            run += 1;
            if run >= 9 {
                return true;
            }
        } else if !matches!(c, ' ' | '-' | '.' | '(' | ')' | '+') {
            run = 0;
        }
    }
    false
}

/// Characters of a path kept in a counter.
const PATH_CHARS: usize = 200;

/// The path kept for a missing page: as requested (at most [`PATH_CHARS`] characters), unless it may name a person.
/// The check reads the whole path and looks through its percent-encoding, so `%40` for `@` or `%20` between digits does not hide it.
fn stored_path(path: &str) -> String {
    if looks_personal(path) {
        REDACTED.to_owned()
    } else {
        path.chars().take(PATH_CHARS).collect()
    }
}

/// `text` with every `%XX` escape decoded (invalid UTF-8 replaced); a `%` without two hex digits is kept as typed.
fn percent_decoded(text: &str) -> String {
    let hex = |b: u8| char::from(b).to_digit(16);
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let pair = bytes
            .get(i + 1)
            .zip(bytes.get(i + 2))
            .and_then(|(&h, &l)| Some((hex(h)?, hex(l)?)));
        match (bytes[i], pair) {
            (b'%', Some((h, l))) => {
                // Two hex digits: at most 0xFF.
                out.push(u8::try_from(h * 16 + l).unwrap_or(b'%'));
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Bytes of a query string read for tags and search terms.
const QUERY_BYTES: usize = 2000;

/// The query string, cut to [`QUERY_BYTES`] at the end of a `key=value` pair: a value cut in half could hide what
/// would mark it personal, so the pair the cut runs through is dropped whole.
fn kept_query(query: &str) -> &str {
    if query.len() <= QUERY_BYTES {
        return query;
    }
    let head = &query.as_bytes()[..=QUERY_BYTES];
    // `&` is ASCII, so the byte before it ends a character.
    match head.iter().rposition(|&b| b == b'&') {
        Some(i) => &query[..i],
        None => "",
    }
}

/// The `utm_source`, `utm_medium` and `utm_campaign` values of a query string, as `(dimension, value)`.
fn utm_tags(query: &str) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        let d = match k.as_ref() {
            "utm_source" => dim::UTM_SOURCE,
            "utm_medium" => dim::UTM_MEDIUM,
            "utm_campaign" => dim::UTM_CAMPAIGN,
            _ => continue,
        };
        // One value per dimension per request: a query string cannot fan out into many writes.
        if out.iter().all(|(od, _)| *od != d) {
            if let Some(v) = tag_value(&v) {
                out.push((d, v));
            }
        }
    }
    out
}

/// The internal search term (`/search?s=...`), tidied for counting.
fn search_term(path: &str, query: &str) -> Option<String> {
    if path != "/search" {
        return None;
    }
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "s")
        .and_then(|(_, v)| tag_value(&v))
}

/// The day's visitor secret: random, in memory only, replaced when the UTC day changes.
static DAY_SECRET: Mutex<Option<(NaiveDate, [u8; 32])>> = Mutex::new(None);

/// `sha256(day secret, client, agent, host)` for `day`. The secret of an earlier day is dropped on the way, so
/// yesterday's hashes can no longer be recomputed by anyone.
fn visitor_hash(day: NaiveDate, client: &str, user_agent: &str, host: &str) -> [u8; 32] {
    let secret = {
        let mut guard = DAY_SECRET
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *guard {
            // A task that read the day before midnight keeps the new day's secret rather than putting its own day
            // back (which would change the secret twice and count the boundary's visitors twice).
            Some((d, s)) if d >= day => s,
            _ => {
                let s: [u8; 32] = rand::random();
                *guard = Some((day, s));
                s
            }
        }
    };
    let mut h = Sha256::new();
    h.update(secret);
    for part in [client, user_agent, host] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    h.finalize().into()
}

/// Everything read from the request before the handler consumes it.
struct Facts {
    is_get: bool,
    path: String,
    /// The path a 404 is counted under: [`stored_path`] of the whole request path.
    missing_path: String,
    query: String,
    ua: Option<String>,
    referer: Option<String>,
    host: String,
    skip: bool,
    client: String,
}

fn facts(state: &AppState, req: &Request) -> Facts {
    let header = |name: &str| {
        req.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let peer: Option<IpAddr> = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    let client = crate::client_ip::for_request(state, peer, req.headers());
    Facts {
        is_get: req.method() == axum::http::Method::GET,
        path: req.uri().path().chars().take(PATH_CHARS).collect(),
        missing_path: stored_path(req.uri().path()),
        query: kept_query(req.uri().query().unwrap_or_default()).to_owned(),
        ua: header("user-agent"),
        referer: header("referer"),
        // HTTP/2 carries the host in `:authority`, not in a `Host` header.
        host: header("host")
            .or_else(|| req.uri().authority().map(|a| a.as_str().to_owned()))
            .unwrap_or_default(),
        skip: opted_out(req.headers()),
        client,
    }
}

/// Counters and view rows older than this many days are deleted.
const KEEP_DAYS: i32 = 400;

/// Counter writes that may wait at once; past it a count is dropped, not queued (a lost count is
/// accepted, a queue that grows with a burst is not).
const MAX_QUEUED_VIEWS: usize = 256;

/// Views writing at once, each on one pool connection, so a burst cannot take the connections pages render with.
const MAX_WRITING_VIEWS: usize = 2;

/// Views spawned and not yet written.
static QUEUED_VIEWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Permits to write, [`MAX_WRITING_VIEWS`] of them.
static WRITING_VIEWS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_WRITING_VIEWS);

/// Adds one to `counter` unless it is at `max`; true when it did.
fn take_one(counter: &std::sync::atomic::AtomicUsize, max: usize) -> bool {
    use std::sync::atomic::Ordering;
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < max).then_some(n + 1)
        })
        .is_ok()
}

/// A taken queue slot; dropping it frees the slot, whether the write ran, failed or its task was cancelled.
struct QueueSlot(&'static std::sync::atomic::AtomicUsize);

impl Drop for QueueSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Spawns an analytics counter write without blocking the caller. At most [`MAX_WRITING_VIEWS`] run at once and
/// [`MAX_QUEUED_VIEWS`] wait; past that the write is dropped and `false` returned. Every counter a visitor can
/// trigger goes through here: page views, outbound clicks and conversions.
pub(crate) fn spawn_bounded<F>(write: F) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    spawn_on(&QUEUED_VIEWS, MAX_QUEUED_VIEWS, write)
}

/// [`spawn_bounded`] against a given queue counter.
fn spawn_on<F>(counter: &'static std::sync::atomic::AtomicUsize, max: usize, write: F) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if !take_one(counter, max) {
        tracing::debug!("count not recorded: {max} writes already wait");
        return false;
    }
    let slot = QueueSlot(counter);
    tokio::spawn(async move {
        let _slot = slot;
        let Ok(_permit) = WRITING_VIEWS.acquire().await else {
            return;
        };
        write.await;
    });
    true
}

/// Spawns the purge: at startup and every ten minutes it deletes visitor hashes of earlier UTC days, and day counters
/// and view rows past [`KEEP_DAYS`], so no identifier outlives its day even when no visit arrives to trigger it.
pub fn spawn_purge(audience: vyasa_db::repo::AudienceRepo) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(600));
        loop {
            tick.tick().await;
            if let Err(err) = audience
                .purge(chrono::Utc::now().date_naive(), KEEP_DAYS)
                .await
            {
                tracing::warn!("audience purge failed: {err}");
            }
        }
    })
}

/// Counts the response on its way out. Never blocks it: the writes are
/// spawned, and a failed write is a lost view, not a lost page.
pub async fn middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    // Scoped: the request's body is !Sync, and keeping a borrow of it across the await below would make this future
    // !Send — which axum's layer bound rejects. `Facts` owns what it read.
    let f = facts(&state, &req);
    let response = next.run(req).await;

    if f.skip || !f.is_get || !countable_path(&f.path) {
        return response;
    }
    let status = response.status();
    let html = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/html"));
    if !html
        || !(status == axum::http::StatusCode::OK || status == axum::http::StatusCode::NOT_FOUND)
    {
        return response;
    }
    let audience = state.audience.clone();
    spawn_bounded(async move {
        if let Err(err) = record(&audience, &f, status == axum::http::StatusCode::OK).await {
            tracing::debug!("view not recorded: {err}");
        }
    });
    response
}

/// The counters one counted response moves.
async fn record(
    audience: &vyasa_db::repo::AudienceRepo,
    f: &Facts,
    ok: bool,
) -> Result<(), vyasa_common::AppError> {
    // One UTC day, read once, for the secret, the visitor row, the view row and every counter of this view.
    let day = chrono::Utc::now().date_naive();
    if is_bot(f.ua.as_deref()) {
        return audience.count_on(day, dim::BOT, "", "", 1).await;
    }
    let from_host = referrer_host(f.referer.as_deref(), &f.host);
    if !ok {
        return audience
            .count_on(day, dim::NOT_FOUND, &f.missing_path, &from_host, 1)
            .await;
    }
    let ua = f.ua.as_deref().unwrap_or_default();
    let tags = utm_tags(&f.query);
    let search = search_term(&f.path, &f.query);
    let hash = visitor_hash(day, &f.client, ua, &f.host);
    let view = vyasa_db::repo::audience::PageView {
        path: &f.path,
        referrer: &from_host,
        device: device_class(ua),
        browser: browser_family(ua),
        tags: &tags,
        // An entry page is the first page of a visit: nothing on this site sent the visitor.
        entry: !same_site_referrer(f.referer.as_deref(), &f.host),
        search: search.as_deref(),
        hash: &hash,
    };
    audience.record_page_view(day, &view).await
}

#[cfg(test)]
mod tests {
    use super::{countable_path, is_bot, referrer_host};

    #[test]
    fn bots_and_blank_agents_do_not_count() {
        assert!(is_bot(None));
        assert!(is_bot(Some("Googlebot/2.1")));
        assert!(is_bot(Some("Mozilla/5.0 (compatible; bingbot/2.0)")));
        assert!(is_bot(Some("curl/8.5")));
        assert!(is_bot(Some("vyasa/0.4.5")));
        assert!(is_bot(Some("Vyasa-Webhook/1")));
        assert!(is_bot(Some("Go-http-client/2.0")));
        assert!(!is_bot(Some(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/126 Safari/537.36"
        )));
    }

    #[test]
    fn only_public_pages_count() {
        assert!(countable_path("/"));
        assert!(countable_path("/post/hello"));
        assert!(!countable_path("/admin/posts"));
        assert!(!countable_path("/api/v1/posts"));
        assert!(!countable_path("/favicon.ico"));
        assert!(!countable_path("/docs/_preview"));
        assert!(!countable_path("/docs/_preview/42"));
        assert!(!countable_path("/docs/_preview/42/latest/sql/select.html"));
        assert!(countable_path("/docs/latest/sql/select.html"));
        assert!(countable_path("/docs/_previews"));
        assert!(!countable_path("/form"));
        assert!(!countable_path("/form/confirm"));
        assert!(countable_path("/forms-guide"));
    }

    #[test]
    fn referrers_keep_the_host_and_drop_self_traffic() {
        assert_eq!(
            referrer_host(
                Some("https://news.ycombinator.com/item?id=1"),
                "blog.example"
            ),
            "news.ycombinator.com"
        );
        assert_eq!(
            referrer_host(Some("https://blog.example/post/a"), "blog.example"),
            ""
        );
        assert_eq!(referrer_host(None, "blog.example"), "");
        assert_eq!(referrer_host(Some("garbage"), "x"), "");
    }

    #[test]
    fn opt_outs_and_internal_traffic_are_not_counted() {
        use axum::http::HeaderMap;
        let h = |pairs: &[(&'static str, &str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.append(*k, v.parse().unwrap());
            }
            m
        };
        assert!(!super::opted_out(&h(&[("user-agent", "Mozilla/5.0")])));
        assert!(super::opted_out(&h(&[("dnt", "1")])));
        assert!(super::opted_out(&h(&[("sec-gpc", "1")])));
        assert!(super::opted_out(&h(&[("x-vyasa-internal", "1")])));
        assert!(!super::opted_out(&h(&[("dnt", "0")])));
        let cookie = format!("a=b; {}=token", crate::middleware::SESSION_COOKIE);
        assert!(super::opted_out(&h(&[("cookie", cookie.as_str())])));
        assert!(!super::opted_out(&h(&[("cookie", "other=1")])));
    }

    #[test]
    fn devices_and_browsers_are_classed() {
        let iphone =
            "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0) AppleWebKit Mobile/15E148 Safari/604.1";
        let ipad = "Mozilla/5.0 (iPad; CPU OS 17_0) AppleWebKit Safari/604.1";
        let desk = "Mozilla/5.0 (X11; Linux x86_64) Gecko/20100101 Firefox/126.0";
        let edge = "Mozilla/5.0 (Windows NT 10.0) Chrome/126 Safari/537.36 Edg/126";
        assert_eq!(super::device_class(iphone), "mobile");
        assert_eq!(super::device_class(ipad), "tablet");
        assert_eq!(super::device_class(desk), "desktop");
        assert_eq!(super::browser_family(desk), "Firefox");
        assert_eq!(super::browser_family(edge), "Edge");
        assert_eq!(super::browser_family(iphone), "Safari");
        assert_eq!(super::browser_family("something"), "Other");
    }

    #[test]
    fn campaign_tags_and_search_terms_are_read_and_tidied() {
        let tags =
            super::utm_tags("utm_source=Newsletter&utm_medium=email&x=1&utm_campaign=%20Launch%20");
        assert_eq!(
            tags,
            vec![
                ("utm_source", "newsletter".to_owned()),
                ("utm_medium", "email".to_owned()),
                ("utm_campaign", "launch".to_owned()),
            ]
        );
        assert!(super::utm_tags("utm_source=").is_empty());
        assert_eq!(
            super::search_term("/search", "s=Rust+CMS"),
            Some("rust cms".to_owned())
        );
        assert_eq!(super::search_term("/search", "s="), None);
        assert_eq!(super::search_term("/post/a", "s=x"), None);
    }

    #[test]
    fn free_text_that_may_name_a_person_is_kept_as_redacted() {
        assert_eq!(
            super::search_term("/search", "s=jane.doe%40example.com"),
            Some("(redacted)".to_owned())
        );
        assert_eq!(
            super::search_term("/search", "s=call+%2B1+555-123-4567"),
            Some("(redacted)".to_owned())
        );
        assert_eq!(
            super::utm_tags("utm_source=me@example.com"),
            vec![("utm_source", "(redacted)".to_owned())]
        );
        assert_eq!(super::stored_path("/users/jane@example.com"), "(redacted)");
        assert_eq!(super::stored_path("/order/123456789"), "(redacted)");
        // Percent-encoded: `%40` is `@`, `%20` a space between digits.
        assert_eq!(
            super::stored_path("/users/jane%40example.com"),
            "(redacted)"
        );
        assert_eq!(super::stored_path("/tel/555%20123%204567"), "(redacted)");
        // Past the cut: a path longer than the kept 200 characters is checked whole.
        let long = format!("/{}/jane@example.com", "a".repeat(220));
        assert_eq!(super::stored_path(&long), "(redacted)");
        assert_eq!(super::stored_path(&"/a".repeat(150)).chars().count(), 200);
        // Past the 60-character tag cut: the address and a phone number that crosses it still redact.
        let s = format!("s={}+jane.doe%40example.com", "x".repeat(52));
        assert_eq!(
            super::search_term("/search", &s),
            Some("(redacted)".to_owned())
        );
        let s = format!("s={}+555+123+4567", "x".repeat(55));
        assert_eq!(
            super::search_term("/search", &s),
            Some("(redacted)".to_owned())
        );
        // Fullwidth `＠` and non-ASCII digits.
        assert_eq!(
            super::stored_path("/u/jane%EF%BC%A0example.com"),
            "(redacted)"
        );
        assert_eq!(
            super::search_term(
                "/search",
                "s=%D9%A5%D9%A5%D9%A5%D9%A1%D9%A2%D9%A3%D9%A4%D9%A5%D9%A6"
            ),
            Some("(redacted)".to_owned())
        );
        // Dates, versions and short numbers are not personal.
        assert_eq!(
            super::search_term("/search", "s=release+2026-12-10"),
            Some("release 2026-12-10".to_owned())
        );
        assert_eq!(
            super::stored_path("/2026/12/10/post-42"),
            "/2026/12/10/post-42"
        );
        assert_eq!(
            super::search_term("/search", "s=vyasa+0.4.7"),
            Some("vyasa 0.4.7".to_owned())
        );
    }

    #[test]
    fn a_visitor_hash_is_stable_within_a_day_and_new_on_the_next() {
        let d1 = chrono::NaiveDate::from_ymd_opt(2026, 11, 15).unwrap();
        let d2 = chrono::NaiveDate::from_ymd_opt(2026, 11, 16).unwrap();
        let a = super::visitor_hash(d1, "203.0.113.7", "UA", "site");
        assert_eq!(a, super::visitor_hash(d1, "203.0.113.7", "UA", "site"));
        assert_ne!(a, super::visitor_hash(d1, "203.0.113.8", "UA", "site"));
        assert_ne!(a, super::visitor_hash(d1, "203.0.113.7", "UA2", "site"));
        // The boundaries are part of the hash: moving a character between fields changes it.
        assert_ne!(
            super::visitor_hash(d1, "ab", "c", "site"),
            super::visitor_hash(d1, "a", "bc", "site")
        );
        assert_ne!(a, super::visitor_hash(d2, "203.0.113.7", "UA", "site"));
    }

    #[test]
    fn a_host_with_a_port_matches_its_own_referrer() {
        assert!(super::same_site_referrer(
            Some("http://localhost:3000/a"),
            "localhost:3000"
        ));
        assert_eq!(
            super::referrer_host(Some("http://localhost:3000/a"), "localhost:3000"),
            ""
        );
        assert_eq!(
            super::referrer_host(Some("https://news.example:8443/a"), "blog.example"),
            "news.example"
        );
        // No Host at all: nothing is "same site", and nothing panics.
        assert!(!super::same_site_referrer(Some("https://x.example/"), ""));
    }

    #[test]
    fn percent_escapes_are_decoded() {
        assert_eq!(super::percent_decoded("a%40b%20c"), "a@b c");
        assert_eq!(super::percent_decoded("%E2%82%AC"), "€");
        assert_eq!(super::percent_decoded("100%"), "100%");
        assert_eq!(super::percent_decoded("%zz%4"), "%zz%4");
        assert_eq!(super::percent_decoded("%FF"), "\u{FFFD}");
    }

    #[test]
    fn a_long_query_is_cut_between_pairs() {
        let q = format!("utm_source=a&s={}", "x".repeat(3000));
        assert_eq!(super::kept_query(&q), "utm_source=a");
        let q = format!("{}&utm_source=jane%40example.com", "x=1&".repeat(497));
        // The cut lands inside the address: the pair goes whole, nothing of it is read.
        let kept = super::kept_query(&q);
        assert!(kept.len() <= 2000 && !kept.contains("utm_source"), "{kept}");
        assert_eq!(super::kept_query("a=1&b=2"), "a=1&b=2");
        assert_eq!(super::kept_query(&"x".repeat(2001)), "");
    }

    #[test]
    fn the_queue_is_bounded() {
        let n = std::sync::atomic::AtomicUsize::new(0);
        assert!((0..3).all(|_| super::take_one(&n, 3)));
        assert!(!super::take_one(&n, 3));
        n.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        assert!(super::take_one(&n, 3));
    }

    #[tokio::test]
    async fn a_write_past_the_queue_limit_is_dropped() {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
        assert!(!super::spawn_on(&N, 1, async { panic!("must not run") }));
    }

    #[tokio::test]
    async fn a_finished_write_frees_its_queue_slot() {
        use std::sync::atomic::Ordering;
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (done, ran) = tokio::sync::oneshot::channel();
        assert!(super::spawn_on(&N, 1, async move {
            let _ = done.send(());
        }));
        ran.await.expect("the write runs");
        while N.load(Ordering::Acquire) != 0 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn an_address_encoded_twice_is_redacted() {
        assert_eq!(super::stored_path("/u/jane%2540example.com"), "(redacted)");
        assert_eq!(
            super::tag_value("jane%252540example.com").as_deref(),
            Some("(redacted)")
        );
    }

    #[test]
    fn one_campaign_value_per_dimension() {
        let tags = super::utm_tags("utm_source=a&utm_source=b&utm_source=c");
        assert_eq!(tags, vec![("utm_source", "a".to_owned())]);
    }

    #[test]
    fn a_same_site_referrer_is_not_an_entry() {
        assert!(super::same_site_referrer(
            Some("https://blog.example/a"),
            "blog.example"
        ));
        assert!(!super::same_site_referrer(
            Some("https://news.example/a"),
            "blog.example"
        ));
        assert!(!super::same_site_referrer(None, "blog.example"));
    }
}
