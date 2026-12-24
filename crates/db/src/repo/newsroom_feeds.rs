//! Watched feeds and the links they suggest (migration `0063_newsroom_feeds`).
//!
//! The poll schedule lives in the source row, so several instances share it:
//! [`NewsroomFeedsRepo::claim_due`] hands each due source to one caller, which
//! reports back with one of the `record_*` calls. Suggestions only ever enter
//! as `suggested`; [`NewsroomFeedsRepo::decide_suggestion`] is a person's act.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use vyasa_common::AppError;

/// Longest stored failure text, in characters (the column's CHECK).
const ERROR_CHARS: usize = 500;

/// Advisory lock key that serialises claims, so the arXiv pacing below sees
/// every other claim. Held for two short statements, never during a fetch.
const CLAIM_LOCK: i64 = 0x6e65_7773_6665_6564;

/// One watched feed.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct FeedSourceRow {
    /// Id.
    pub id: i64,
    /// `feed`, `arxiv` or `github_releases`.
    pub kind: String,
    /// The name moderators see.
    pub name: String,
    /// The feed's address.
    pub url: String,
    /// Whether it is polled.
    pub enabled: bool,
    /// Minutes between two polls.
    pub poll_minutes: i32,
    /// `ETag` of the last full answer.
    pub etag: Option<String>,
    /// `Last-Modified` of the last full answer.
    pub last_modified: Option<String>,
    /// When the next poll is due.
    pub next_poll_at: DateTime<Utc>,
    /// When the last poll started.
    pub claimed_at: Option<DateTime<Utc>>,
    /// When the last poll ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Failures in a row.
    pub failures: i32,
    /// Why the last poll failed; `None` after a good one.
    pub last_error: Option<String>,
}

/// A feed to watch.
#[derive(Debug, Clone, Copy)]
pub struct NewFeedSource<'a> {
    /// Id.
    pub id: i64,
    /// `feed`, `arxiv` or `github_releases`.
    pub kind: &'a str,
    /// The name moderators see.
    pub name: &'a str,
    /// The feed's address.
    pub url: &'a str,
    /// Minutes between two polls (15 to 1440).
    pub poll_minutes: i32,
}

/// One suggested link.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct FeedSuggestionRow {
    /// Id.
    pub id: i64,
    /// The feed that brought it first, while that feed exists.
    pub source_id: Option<i64>,
    /// Canonical address.
    pub canonical_url: String,
    /// SHA-256 of the canonical address, lowercase hex.
    pub canonical_url_hash: String,
    /// Title, plain text from outside: escape it on output.
    pub title: String,
    /// Summary, plain text from outside: escape it on output.
    pub summary: String,
    /// Author names, plain text from outside: escape it on output.
    pub author: String,
    /// The date the feed gives.
    pub published_at: Option<DateTime<Utc>>,
    /// `suggested`, `promoted` or `dismissed`.
    pub status: String,
    /// When the feed brought it.
    pub created_at: DateTime<Utc>,
    /// Who decided, while that account exists.
    pub decided_by: Option<i64>,
    /// When it was decided.
    pub decided_at: Option<DateTime<Utc>>,
}

/// A link to suggest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFeedSuggestion {
    /// Id.
    pub id: i64,
    /// Canonical address.
    pub canonical_url: String,
    /// SHA-256 of the canonical address, lowercase hex.
    pub canonical_url_hash: String,
    /// Title (1 to 300 characters).
    pub title: String,
    /// Summary (at most 1000 characters).
    pub summary: String,
    /// Author names (at most 200 characters).
    pub author: String,
    /// The date the feed gives.
    pub published_at: Option<DateTime<Utc>>,
}

/// Repository over `newsroom_feed_sources` and `newsroom_feed_suggestions`.
#[derive(Debug, Clone)]
pub struct NewsroomFeedsRepo {
    pool: PgPool,
}

impl NewsroomFeedsRepo {
    /// Creates a repository over the pool.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Adds a feed; it is due at once.
    ///
    /// # Errors
    /// [`AppError::Conflict`] when the address is already watched,
    /// [`AppError::Db`] on database failure.
    pub async fn insert_source(&self, new: &NewFeedSource<'_>) -> Result<(), AppError> {
        let inserted = sqlx::query(
            "INSERT INTO newsroom_feed_sources (id, kind, name, url, poll_minutes)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (url) DO NOTHING",
        )
        .bind(new.id)
        .bind(new.kind)
        .bind(new.name)
        .bind(new.url)
        .bind(new.poll_minutes)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("insert feed source failed: {e}")))?;
        if inserted.rows_affected() == 0 {
            return Err(AppError::conflict("this feed is already watched"));
        }
        Ok(())
    }

    /// One feed.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn source(&self, id: i64) -> Result<Option<FeedSourceRow>, AppError> {
        sqlx::query_as("SELECT * FROM newsroom_feed_sources WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("read feed source failed: {e}")))
    }

    /// Claims the source that has been due longest, or `None` when nothing is
    /// due. The claim moves `next_poll_at` on, so a caller that dies costs one
    /// poll and never blocks the source.
    ///
    /// arXiv asks for one connection at a time and three seconds between two
    /// requests, across everything a client runs. An arXiv source is therefore
    /// passed over while another arXiv poll started less than three seconds
    /// ago or is still open (for at most 30 seconds, twice the fetch timeout).
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn claim_due(&self) -> Result<Option<FeedSourceRow>, AppError> {
        let failed = |e: sqlx::Error| AppError::db(format!("claim feed source failed: {e}"));
        let mut tx = self.pool.begin().await.map_err(failed)?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(CLAIM_LOCK)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        // clock_timestamp(): now() is the start of the transaction, which may
        // lie before the claim this one waited for.
        let row = sqlx::query_as(
            "UPDATE newsroom_feed_sources SET
                 claimed_at = clock_timestamp(),
                 next_poll_at = clock_timestamp() + make_interval(mins => poll_minutes)
             WHERE id = (
                 SELECT s.id FROM newsroom_feed_sources s
                 WHERE s.enabled AND s.next_poll_at <= clock_timestamp()
                   AND (s.kind <> 'arxiv' OR NOT EXISTS (
                       SELECT 1 FROM newsroom_feed_sources o
                       WHERE o.kind = 'arxiv'
                         AND (o.claimed_at > clock_timestamp() - interval '3 seconds'
                              OR (o.claimed_at > clock_timestamp() - interval '30 seconds'
                                  AND (o.finished_at IS NULL OR o.finished_at < o.claimed_at)))))
                 ORDER BY s.next_poll_at, s.id
                 LIMIT 1
                 FOR UPDATE SKIP LOCKED)
             RETURNING *",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(row)
    }

    /// Ends a good poll: stores the links nobody has suggested yet and the
    /// answer's validators, in one transaction. Returns how many were new.
    ///
    /// A claim that was overtaken (the source was removed or claimed again)
    /// stores nothing.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure; nothing is stored then.
    pub async fn record_items(
        &self,
        claimed: &FeedSourceRow,
        etag: Option<&str>,
        last_modified: Option<&str>,
        items: &[NewFeedSuggestion],
    ) -> Result<u64, AppError> {
        let failed = |e: sqlx::Error| AppError::db(format!("store feed items failed: {e}"));
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let ours = sqlx::query(
            "UPDATE newsroom_feed_sources SET
                 finished_at = clock_timestamp(), failures = 0, last_error = NULL,
                 etag = $3, last_modified = $4
             WHERE id = $1 AND claimed_at IS NOT DISTINCT FROM $2",
        )
        .bind(claimed.id)
        .bind(claimed.claimed_at)
        .bind(etag)
        .bind(last_modified)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        if ours.rows_affected() == 0 {
            return Ok(0);
        }
        let mut added = 0;
        for item in items {
            added += sqlx::query(
                "INSERT INTO newsroom_feed_suggestions
                     (id, source_id, canonical_url, canonical_url_hash, title, summary, author,
                      published_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT (canonical_url_hash) DO NOTHING",
            )
            .bind(item.id)
            .bind(claimed.id)
            .bind(&item.canonical_url)
            .bind(&item.canonical_url_hash)
            .bind(&item.title)
            .bind(&item.summary)
            .bind(&item.author)
            .bind(item.published_at)
            .execute(&mut *tx)
            .await
            .map_err(failed)?
            .rows_affected();
        }
        tx.commit().await.map_err(failed)?;
        Ok(added)
    }

    /// Ends a poll the server answered with "not modified".
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn record_unchanged(&self, claimed: &FeedSourceRow) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE newsroom_feed_sources SET
                 finished_at = clock_timestamp(), failures = 0, last_error = NULL
             WHERE id = $1 AND claimed_at IS NOT DISTINCT FROM $2",
        )
        .bind(claimed.id)
        .bind(claimed.claimed_at)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|e| AppError::db(format!("store unchanged feed failed: {e}")))
    }

    /// Ends a failed poll. Each failure in a row doubles the wait, up to a day.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn record_failure(
        &self,
        claimed: &FeedSourceRow,
        error: &str,
    ) -> Result<(), AppError> {
        let error: String = error
            .chars()
            .filter(|c| *c != '\0')
            .take(ERROR_CHARS)
            .collect();
        sqlx::query(
            "UPDATE newsroom_feed_sources SET
                 finished_at = clock_timestamp(), failures = failures + 1, last_error = $3,
                 next_poll_at = clock_timestamp() + make_interval(
                     mins => LEAST(poll_minutes * (1 << LEAST(failures + 1, 7)), 1440))
             WHERE id = $1 AND claimed_at IS NOT DISTINCT FROM $2",
        )
        .bind(claimed.id)
        .bind(claimed.claimed_at)
        .bind(error)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|e| AppError::db(format!("store feed failure failed: {e}")))
    }

    /// Suggestions in one state, newest first.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn suggestions(
        &self,
        status: &str,
        limit: i64,
    ) -> Result<Vec<FeedSuggestionRow>, AppError> {
        sqlx::query_as(
            "SELECT * FROM newsroom_feed_suggestions WHERE status = $1
             ORDER BY created_at DESC, id DESC LIMIT $2",
        )
        .bind(status)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("list feed suggestions failed: {e}")))
    }

    /// Records a person's decision on a waiting suggestion. Returns `false`
    /// when it does not exist or somebody decided first.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn decide_suggestion(
        &self,
        id: i64,
        promote: bool,
        user_id: i64,
    ) -> Result<bool, AppError> {
        sqlx::query(
            "UPDATE newsroom_feed_suggestions
             SET status = $2, decided_by = $3, decided_at = now()
             WHERE id = $1 AND status = 'suggested'",
        )
        .bind(id)
        .bind(if promote { "promoted" } else { "dismissed" })
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map(|done| done.rows_affected() == 1)
        .map_err(|e| AppError::db(format!("decide feed suggestion failed: {e}")))
    }
}
