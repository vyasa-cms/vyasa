//! Lists entries, terms and comments for the administration assistant.
//!
//! Every query takes who is asking as an [`Eye`], and counts and lists only
//! what that person may see. Text from the caller is matched as it is:
//! nothing in it works as a pattern.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use vyasa_common::AppError;

/// What a person may see: published entries without a password, and more.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Eye {
    /// Everything.
    pub all: bool,
    /// Every entry of this author.
    pub own: Option<i64>,
}

/// Which entries to list. Fields that are set must all fit.
#[derive(Clone, Debug, Default)]
pub struct EntryFilter {
    /// Each of these is in the title.
    pub words: Vec<String>,
    /// Status; without it, everything outside the trash.
    pub status: Option<&'static str>,
    /// Content type.
    pub kind: Option<String>,
    /// A term the entry is in.
    pub term: Option<i64>,
    /// A taxonomy of which the entry has no term.
    pub without: Option<&'static str>,
    /// Part of the author's name.
    pub author: Option<String>,
    /// The entry's date is not before this.
    pub from: Option<DateTime<Utc>>,
    /// The entry's date is before this.
    pub until: Option<DateTime<Utc>>,
    /// Pinned or not.
    pub pinned: Option<bool>,
}

/// Which comments to list. Fields that are set must all fit.
#[derive(Clone, Debug, Default)]
pub struct CommentFilter {
    /// Each of these is in the text.
    pub words: Vec<String>,
    /// Status.
    pub status: Option<&'static str>,
    /// Part of the author's name.
    pub author: Option<String>,
    /// The entry it belongs to.
    pub post: Option<i64>,
    /// It was not written before this.
    pub from: Option<DateTime<Utc>>,
    /// It was written before this.
    pub until: Option<DateTime<Utc>>,
}

/// An entry in a list.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct EntryHit {
    /// Id.
    pub id: i64,
    /// Title.
    pub title: String,
    /// Content type.
    pub kind: String,
    /// Status.
    pub status: String,
    /// The name shown for the author.
    pub author: String,
    /// When it is or was made public, else when it was made.
    pub date: DateTime<Utc>,
    /// Pinned to the top of the list.
    pub pinned: bool,
}

/// A category or tag in a list.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct TermHit {
    /// Id.
    pub id: i64,
    /// Name.
    pub name: String,
    /// `category` or `tag`.
    pub taxonomy: String,
    /// Entries in it that the person sees, outside the trash.
    pub posts: i64,
}

/// A comment in a list. It has no e-mail address.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct CommentHit {
    /// Id.
    pub id: i64,
    /// Name of its author.
    pub author: String,
    /// Text.
    pub text: String,
    /// Status.
    pub status: String,
    /// When it was written.
    pub date: DateTime<Utc>,
    /// Title of its entry; `None` when the person does not see the entry.
    pub post: Option<String>,
}

/// One part of a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hits<T> {
    /// Rows in the whole list.
    pub total: i64,
    /// The rows of this part.
    pub rows: Vec<T>,
}

/// The entries an [`Eye`] sees: `$1` is `all`, `$2` is `own`. Blocks are
/// parts of other entries and are left out.
const SEEN: &str = "p.type <> 'block' AND ($1 OR p.author_id = $2
    OR (p.status = 'published' AND p.password_hash IS NULL))";

/// The date of an entry.
const DATE: &str = "COALESCE(CASE WHEN p.status = 'scheduled' THEN p.scheduled_for END,
    p.published_at, p.created_at)";

/// The name shown for an author.
const NAME: &str = "COALESCE(NULLIF(btrim(u.display_name), ''), u.username)";

/// Queries behind the find tools of the administration assistant.
#[derive(Clone, Debug)]
pub struct AdminFindRepo {
    pool: PgPool,
}

impl AdminFindRepo {
    /// Wraps a pool.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Entries `eye` sees, newest first.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn entries(
        &self,
        eye: Eye,
        filter: &EntryFilter,
        skip: u32,
        limit: u32,
    ) -> Result<Hits<EntryHit>, AppError> {
        let from = format!(
            "FROM posts p JOIN users u ON u.id = p.author_id
             WHERE {SEEN}
               AND NOT EXISTS (SELECT 1 FROM unnest($3::text[]) w
                               WHERE position(lower(w) IN lower(p.title)) = 0)
               AND CASE WHEN $4::text IS NULL THEN p.status <> 'trash' ELSE p.status = $4 END
               AND ($5::text IS NULL OR p.type = $5)
               AND ($6::bigint IS NULL OR EXISTS (
                    SELECT 1 FROM term_relationships r WHERE r.post_id = p.id AND r.term_id = $6))
               AND ($7::text IS NULL OR NOT EXISTS (
                    SELECT 1 FROM term_relationships r JOIN terms t ON t.id = r.term_id
                    WHERE r.post_id = p.id AND t.taxonomy = $7))
               AND ($8::text IS NULL OR position(lower($8) IN lower({NAME})) > 0)
               AND ($9::timestamptz IS NULL OR {DATE} >= $9)
               AND ($10::timestamptz IS NULL OR {DATE} < $10)
               AND ($11::boolean IS NULL OR p.sticky = $11)"
        );
        let count = format!("SELECT COUNT(*) {from}");
        let list = format!(
            "SELECT p.id, p.title, p.type AS kind, p.status, {NAME} AS author,
                    {DATE} AS date, p.sticky AS pinned
             {from} ORDER BY {DATE} DESC, p.id DESC OFFSET $12 LIMIT $13"
        );
        let failed = |e| AppError::db(format!("find entries: {e}"));
        let total = sqlx::query_scalar(sqlx::AssertSqlSafe(count))
            .bind(eye.all)
            .bind(eye.own)
            .bind(&filter.words)
            .bind(filter.status)
            .bind(&filter.kind)
            .bind(filter.term)
            .bind(filter.without)
            .bind(&filter.author)
            .bind(filter.from)
            .bind(filter.until)
            .bind(filter.pinned)
            .fetch_one(&self.pool)
            .await
            .map_err(failed)?;
        let rows = sqlx::query_as(sqlx::AssertSqlSafe(list))
            .bind(eye.all)
            .bind(eye.own)
            .bind(&filter.words)
            .bind(filter.status)
            .bind(&filter.kind)
            .bind(filter.term)
            .bind(filter.without)
            .bind(&filter.author)
            .bind(filter.from)
            .bind(filter.until)
            .bind(filter.pinned)
            .bind(i64::from(skip))
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await
            .map_err(failed)?;
        Ok(Hits { total, rows })
    }

    /// Categories and tags, by name. Each `word` is in the name.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn terms(
        &self,
        eye: Eye,
        words: &[String],
        taxonomy: Option<&str>,
        skip: u32,
        limit: u32,
    ) -> Result<Hits<TermHit>, AppError> {
        // The numbers its two values have in the query it is part of.
        let from = |words: u8, taxonomy: u8| {
            format!(
                "FROM terms t
             WHERE t.taxonomy IN ('category', 'tag')
               AND NOT EXISTS (SELECT 1 FROM unnest(${words}::text[]) w
                               WHERE position(lower(w) IN lower(t.name)) = 0)
               AND (${taxonomy}::text IS NULL OR t.taxonomy = ${taxonomy})"
            )
        };
        let failed = |e| AppError::db(format!("find terms: {e}"));
        let total = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) {}",
            from(1, 2)
        )))
        .bind(words)
        .bind(taxonomy)
        .fetch_one(&self.pool)
        .await
        .map_err(failed)?;
        // `SEEN` has the first two numbers.
        let from = from(3, 4);
        let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT t.id, t.name, t.taxonomy,
                    (SELECT COUNT(*) FROM term_relationships r JOIN posts p ON p.id = r.post_id
                     WHERE r.term_id = t.id AND p.status <> 'trash' AND {SEEN}) AS posts
             {from} ORDER BY lower(t.name), t.id OFFSET $5 LIMIT $6"
        )))
        .bind(eye.all)
        .bind(eye.own)
        .bind(words)
        .bind(taxonomy)
        .bind(i64::from(skip))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(failed)?;
        Ok(Hits { total, rows })
    }

    /// Comments, newest first. Only for a person who may moderate them;
    /// `eye` decides whether they are told the title of the entry.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn comments(
        &self,
        eye: Eye,
        filter: &CommentFilter,
        skip: u32,
        limit: u32,
    ) -> Result<Hits<CommentHit>, AppError> {
        // $1 and $2 are typed here, so the count can be given them unused.
        let from = "FROM comments c JOIN posts p ON p.id = c.post_id
             WHERE ($1::boolean IS NOT NULL OR $2::bigint IS NULL)
               AND NOT EXISTS (SELECT 1 FROM unnest($3::text[]) w
                               WHERE position(lower(w) IN lower(c.content)) = 0)
               AND ($4::text IS NULL OR c.status = $4)
               AND ($5::text IS NULL OR position(lower($5) IN lower(c.author_name)) > 0)
               AND ($6::bigint IS NULL OR c.post_id = $6)
               AND ($7::timestamptz IS NULL OR c.created_at >= $7)
               AND ($8::timestamptz IS NULL OR c.created_at < $8)";
        let failed = |e| AppError::db(format!("find comments: {e}"));
        let total = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) {from}")))
            .bind(eye.all)
            .bind(eye.own)
            .bind(&filter.words)
            .bind(filter.status)
            .bind(&filter.author)
            .bind(filter.post)
            .bind(filter.from)
            .bind(filter.until)
            .fetch_one(&self.pool)
            .await
            .map_err(failed)?;
        let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT c.id, c.author_name AS author, c.content AS text, c.status,
                    c.created_at AS date, CASE WHEN {SEEN} THEN p.title END AS post
             {from} ORDER BY c.created_at DESC, c.id DESC OFFSET $9 LIMIT $10"
        )))
        .bind(eye.all)
        .bind(eye.own)
        .bind(&filter.words)
        .bind(filter.status)
        .bind(&filter.author)
        .bind(filter.post)
        .bind(filter.from)
        .bind(filter.until)
        .bind(i64::from(skip))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(failed)?;
        Ok(Hits { total, rows })
    }
}
