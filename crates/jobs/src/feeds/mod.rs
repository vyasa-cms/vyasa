//! Polls watched feeds (RSS, Atom, JSON Feed, arXiv queries, GitHub releases)
//! and stores the links they bring as suggestions.
//!
//! A suggestion is all a feed can cause: nothing here creates content, and
//! only a person's decision takes a suggestion further. No language model is
//! involved, so this runs whether or not any agent does.
//!
//! Every request goes through [`crate::net_guard`]: public addresses only,
//! checked again on each redirect and at connection time.

mod parse;
mod text;

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, ACCEPT, ETAG, LAST_MODIFIED};
use reqwest::header::{IF_MODIFIED_SINCE, IF_NONE_MATCH};
use reqwest::StatusCode;
use sqlx::PgPool;
use url::Url;
use vyasa_common::AppError;
use vyasa_db::repo::{FeedSourceRow, NewFeedSource, NewFeedSuggestion, NewsroomFeedsRepo};

use crate::net_guard;

/// How often the loop looks for due feeds. Each feed has its own interval.
pub const POLL_INTERVAL: Duration = Duration::from_mins(1);

/// Largest feed read, in bytes.
const MAX_BODY: usize = 2 * 1024 * 1024;
/// Limit on one whole request, redirects and body included.
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 3;
const USER_AGENT: &str = "Vyasa-feeds/1.0";
const ACCEPTED: &str =
    "application/atom+xml, application/rss+xml, application/feed+json, application/xml;q=0.9, */*;q=0.5";

/// The host of arXiv's API.
const ARXIV_API: &str = "export.arxiv.org";

/// Column limits of `newsroom_feed_sources`, in characters.
const NAME_CHARS: usize = 120;
const URL_CHARS: usize = 2048;
const ETAG_CHARS: usize = 1024;
const LAST_MODIFIED_CHARS: usize = 128;
/// Bounds of a feed's own interval, in minutes.
const POLL_MINUTES: std::ops::RangeInclusive<i32> = 15..=1440;

/// What a watched address is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedKind {
    /// Any RSS, Atom or JSON feed.
    Feed,
    /// A query to arXiv's API.
    Arxiv,
    /// The releases of one GitHub repository.
    GithubReleases,
}

impl FeedKind {
    /// The kind stored as `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "feed" => Self::Feed,
            "arxiv" => Self::Arxiv,
            "github_releases" => Self::GithubReleases,
            _ => return None,
        })
    }

    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Feed => "feed",
            Self::Arxiv => "arxiv",
            Self::GithubReleases => "github_releases",
        }
    }

    /// Whether `url` can be an address of this kind. The arXiv kind is what
    /// arXiv's pacing hangs on, so its host is fixed, and no other kind may
    /// name that host.
    fn fits(self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or("");
        match self {
            Self::Feed => !is_arxiv_api(url),
            Self::Arxiv => {
                url.scheme() == "https"
                    && host == ARXIV_API
                    && url.port().is_none()
                    && url.path() == "/api/query"
            }
            Self::GithubReleases => {
                let parts: Vec<_> = url.path().split('/').collect();
                url.scheme() == "https"
                    && host == "github.com"
                    && url.port().is_none()
                    && matches!(parts[..], ["", owner, repo, "releases.atom"]
                        if !owner.is_empty() && !repo.is_empty())
            }
        }
    }
}

/// Starts watching a feed. Returns its id; the next poll fetches it.
///
/// # Errors
/// [`AppError::Validation`] when a value is out of range or the address does
/// not fit the kind or is not public, [`AppError::Conflict`] when the address
/// is already watched, [`AppError::Db`] on database failure.
pub async fn add_source(
    pool: &PgPool,
    kind: FeedKind,
    name: &str,
    url: &str,
    poll_minutes: i32,
) -> Result<i64, AppError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > NAME_CHARS || name.chars().any(char::is_control) {
        return Err(AppError::validation(format!(
            "a feed needs a name of at most {NAME_CHARS} characters"
        )));
    }
    if !POLL_MINUTES.contains(&poll_minutes) {
        return Err(AppError::validation(format!(
            "a feed is polled every {} to {} minutes",
            POLL_MINUTES.start(),
            POLL_MINUTES.end()
        )));
    }
    let mut url = Url::parse(url.trim())
        .ok()
        .filter(net_guard::url_allowed)
        .ok_or_else(|| AppError::validation("a feed needs a public http or https address"))?;
    url.set_fragment(None);
    if url.as_str().chars().count() > URL_CHARS {
        return Err(AppError::validation("the feed address is too long"));
    }
    if !kind.fits(&url) {
        return Err(AppError::validation(match kind {
            FeedKind::Feed => "add an arXiv query as an arXiv feed",
            FeedKind::Arxiv => "an arXiv feed starts with https://export.arxiv.org/api/query",
            FeedKind::GithubReleases => {
                "a releases feed is https://github.com/{owner}/{repository}/releases.atom"
            }
        }));
    }
    let id = vyasa_common::ids::next_id_i64();
    NewsroomFeedsRepo::new(pool.clone())
        .insert_source(&NewFeedSource {
            id,
            kind: kind.as_str(),
            name,
            url: url.as_str(),
            poll_minutes,
        })
        .await?;
    Ok(id)
}

/// What a poll brought back.
enum Fetched {
    /// The server says nothing changed since the last full answer.
    Unchanged,
    Items {
        etag: Option<String>,
        last_modified: Option<String>,
        items: Vec<NewFeedSuggestion>,
    },
}

/// Fetches feeds through the network guard.
#[derive(Debug, Clone)]
pub struct Fetcher {
    client: reqwest::Client,
    allowed: fn(&Url) -> bool,
}

impl Fetcher {
    /// The production fetcher.
    ///
    /// # Errors
    /// [`AppError::Internal`] when the HTTP client cannot be built.
    pub fn new() -> Result<Self, AppError> {
        Self::build(
            net_guard::guarded_builder(MAX_REDIRECTS).redirect(redirects()),
            net_guard::url_allowed,
        )
    }

    /// May open loopback addresses given to it, but still follows redirects
    /// by the production rule.
    #[cfg(test)]
    fn for_tests() -> Self {
        let builder = reqwest::Client::builder().redirect(redirects()).no_proxy();
        Self::build(builder, |_| true).expect("client")
    }

    fn build(builder: reqwest::ClientBuilder, allowed: fn(&Url) -> bool) -> Result<Self, AppError> {
        let client = builder
            .timeout(TIMEOUT)
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| AppError::internal(e, "feed client"))?;
        Ok(Self { client, allowed })
    }

    async fn fetch(&self, source: &FeedSourceRow) -> Result<Fetched, String> {
        let kind = FeedKind::parse(&source.kind).ok_or("unknown kind of feed")?;
        let url = Url::parse(&source.url).map_err(|e| format!("bad address: {e}"))?;
        // The row may have been written by something other than `add_source`.
        if !(self.allowed)(&url) {
            return Err("the address is not public".to_owned());
        }
        // An arXiv address under another kind would escape arXiv's pacing.
        if !kind.fits(&url) {
            return Err("the address does not fit the kind of feed".to_owned());
        }
        let mut request = self.client.get(url).header(ACCEPT, ACCEPTED);
        if let Some(etag) = &source.etag {
            request = request.header(IF_NONE_MATCH, etag);
        }
        if let Some(date) = &source.last_modified {
            request = request.header(IF_MODIFIED_SINCE, date);
        }
        let response = request.send().await.map_err(|e| reason(&e.without_url()))?;
        match response.status() {
            StatusCode::NOT_MODIFIED => return Ok(Fetched::Unchanged),
            StatusCode::OK => {}
            status => return Err(format!("HTTP {}", status.as_u16())),
        }
        let etag = validator(response.headers(), &ETAG, ETAG_CHARS);
        let last_modified = validator(response.headers(), &LAST_MODIFIED, LAST_MODIFIED_CHARS);
        let address = response.url().clone();
        let body = net_guard::read_capped(response, MAX_BODY)
            .await
            .map_err(|e| match e {
                net_guard::BodyError::TooLarge => {
                    format!("larger than {} MB", MAX_BODY / (1024 * 1024))
                }
                net_guard::BodyError::Transport(e) => reason(&e.without_url()),
            })?;
        // Off the async threads: two megabytes of XML take a while, and a
        // panic in the parser ends this poll instead of the loop.
        let items = tokio::task::spawn_blocking(move || {
            parse::suggestions(kind, &address, &body, chrono::Utc::now())
        })
        .await
        .map_err(|_| "the feed could not be read".to_owned())??;
        Ok(Fetched::Items {
            etag,
            last_modified,
            items,
        })
    }
}

/// Whether `url` leads to arXiv's API, also when the host is written with the
/// final dot of a full DNS name.
fn is_arxiv_api(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| host.trim_end_matches('.') == ARXIV_API)
}

/// The guard's redirect rule, and no way to arXiv's API from another host:
/// such a request would escape the pacing that arXiv sources are held to.
fn redirects() -> reqwest::redirect::Policy {
    let guarded = net_guard::redirect_policy(MAX_REDIRECTS);
    reqwest::redirect::Policy::custom(move |attempt| {
        let from_arxiv = attempt.previous().first().is_some_and(is_arxiv_api);
        if is_arxiv_api(attempt.url()) && !from_arxiv {
            attempt.error("redirect to arXiv's API refused, add it as an arXiv feed")
        } else {
            guarded.redirect(attempt)
        }
    })
}

/// An error with its causes: the outermost of a request error only says that
/// sending failed.
fn reason(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut cause = std::error::Error::source(error);
    while let Some(error) = cause {
        text.push_str(": ");
        text.push_str(&error.to_string());
        cause = error.source();
    }
    text
}

/// A validator to send back next time, when it is text that fits its column.
fn validator(headers: &HeaderMap, name: &HeaderName, max: usize) -> Option<String> {
    let value = headers.get(name)?.to_str().ok()?;
    (!value.is_empty() && value.len() <= max).then(|| value.to_owned())
}

/// Polls every feed that is due, one after another. Returns how many new
/// suggestions they brought.
///
/// A feed that fails, or whose links cannot be stored, is recorded with the
/// reason and tried again later; it never keeps the others from being polled.
///
/// # Errors
/// [`AppError::Db`] when the database cannot record how a poll ended.
pub async fn poll_due_once(pool: &PgPool, fetcher: &Fetcher) -> Result<u64, AppError> {
    let repo = NewsroomFeedsRepo::new(pool.clone());
    let mut added = 0;
    while let Some(source) = repo.claim_due().await? {
        match fetcher.fetch(&source).await {
            Ok(Fetched::Unchanged) => repo.record_unchanged(&source).await?,
            Ok(Fetched::Items {
                etag,
                last_modified,
                items,
            }) => {
                let stored = repo
                    .record_items(&source, etag.as_deref(), last_modified.as_deref(), &items)
                    .await;
                match stored {
                    Ok(new) => added += new,
                    Err(error) => {
                        tracing::warn!("links of feed {} not stored: {error}", source.id);
                        repo.record_failure(&source, "the links could not be stored")
                            .await?;
                    }
                }
            }
            Err(error) => {
                tracing::warn!("feed {} failed: {error}", source.id);
                repo.record_failure(&source, &error).await?;
            }
        }
    }
    Ok(added)
}

/// Spawns the poll loop: once at start, then every [`POLL_INTERVAL`].
/// Without watched feeds it does nothing but look.
#[must_use]
pub fn spawn(pool: PgPool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let fetcher = match Fetcher::new() {
            Ok(fetcher) => fetcher,
            Err(err) => {
                tracing::warn!("feeds are not polled: {err}");
                return;
            }
        };
        let mut interval = tokio::time::interval(POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match poll_due_once(&pool, &fetcher).await {
                Ok(0) => {}
                Ok(n) => tracing::info!("feeds brought {n} new suggestion(s)"),
                Err(err) => tracing::warn!("feed poll failed: {err}"),
            }
        }
    })
}

#[cfg(test)]
mod tests;
