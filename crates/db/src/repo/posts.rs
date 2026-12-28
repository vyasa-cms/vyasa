//! Posts repository.

use crate::repo::content_proposals::{self, ProposalGuard};
use sqlx::PgPool;
use vyasa_common::AppError;

use crate::content_models::{ListingCandidateRow, PostRow, PostStatus, PostType};

const POST_COLUMNS: &str = "id, type AS post_type, status, slug, title, content, layout, excerpt,
                            author_id, parent_id, meta, published_at, scheduled_for,
                            password_hash, created_at, updated_at, sticky, lang, translation_group, position, path";

/// [`POST_COLUMNS`] for a navigation tree: no blocks, layout or excerpt, and
/// of `meta` only the field values ([`PostsRepo::published_tree`]).
const TREE_COLUMNS: &str = "id, type AS post_type, status, slug, title, '{}'::jsonb AS content,
                            NULL::jsonb AS layout, NULL::text AS excerpt, author_id, parent_id,
                            CASE WHEN jsonb_typeof(meta->'fields') = 'object'
                                 THEN jsonb_build_object('fields', meta->'fields')
                                 ELSE '{}'::jsonb END AS meta,
                            published_at, scheduled_for, password_hash, created_at, updated_at,
                            sticky, lang, translation_group, position, path";

/// Filter + pagination for post listing.
#[derive(Clone, Debug, Default)]
pub struct PostFilter {
    /// Filter by status.
    pub status: Option<PostStatus>,
    /// Row order; [`PostSort::Newest`] is what every existing caller got.
    pub sort: PostSort,
    /// Filter by type.
    pub post_type: Option<PostType>,
    /// Filter by author.
    pub author_id: Option<i64>,
    /// Filter by term (any taxonomy).
    pub term_id: Option<i64>,
    /// Full-text-ish title/substring match.
    pub search: Option<String>,
    /// Restrict to entries published in `(year, month)`.
    pub published_month: Option<(i32, u32)>,
    /// Page size (default 20, max 100 enforced by callers).
    pub limit: u32,
    /// Row offset.
    pub offset: u32,
    /// Pinned posts first (the home listing); other sorts unchanged.
    pub sticky_first: bool,
    /// Only pinned (`Some(true)`) or only unpinned (`Some(false)`) posts;
    /// `None` keeps both.
    pub sticky: Option<bool>,
    /// Restrict to `post`, `page` and these custom types: what a reader who
    /// does not edit content may see (custom types served publicly).
    /// `None` leaves every type in.
    pub readable_types: Option<Vec<String>>,
}

/// What a bound section lists: published entries of one type, filtered
/// and ordered by custom field values (`meta.fields`) as well as the
/// usual ways.
#[derive(Debug, Clone)]
pub struct BoundQuery<'a> {
    /// The type listed.
    pub post_type: PostType,
    /// Only entries carrying this term.
    pub term_id: Option<i64>,
    /// Order when `field_sort` is not set.
    pub sort: PostSort,
    /// Order by this field's value (`true`: highest first); entries
    /// without a value come last.
    pub field_sort: Option<(&'a str, bool)>,
    /// Field key and value each entry's field must equal (or, holding
    /// several values, include).
    pub filters: &'a [(String, serde_json::Value)],
    /// At most this many.
    pub limit: u32,
    /// Skipping this many first.
    pub offset: u32,
}

/// How a listing orders its rows.
///
/// A closed set compiled into the query — never request text — so the
/// ORDER BY can be interpolated without carrying author input into SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PostSort {
    /// Most recently published first; a draft, which has no publication
    /// time yet, sorts by when it was created.
    #[default]
    Newest,
    /// Oldest published first.
    Oldest,
    /// Alphabetical by title.
    Title,
    /// Most recently updated first.
    Updated,
}

impl PostSort {
    /// The ORDER BY fragment for this sort. `p.id` breaks every tie so
    /// pagination never sees the same row twice.
    #[must_use]
    pub const fn order_sql(self) -> &'static str {
        match self {
            Self::Newest => "COALESCE(p.published_at, p.created_at) DESC, p.id DESC",
            Self::Oldest => "COALESCE(p.published_at, p.created_at) ASC, p.id ASC",
            Self::Title => "p.title ASC, p.id ASC",
            Self::Updated => "p.updated_at DESC, p.id DESC",
        }
    }
}

/// Data access for the `posts` table.
#[derive(Clone, Debug)]
pub struct PostsRepo {
    pool: PgPool,
}

impl PostsRepo {
    /// Creates a repo bound to `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Returns the underlying pool.
    #[must_use]
    pub fn pool(&self) -> PgPool {
        self.pool.clone()
    }

    /// Inserts a post row.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Conflict`] when the slug is taken for the type
    /// (the partial unique index decides, so a racing insert is caught
    /// too), [`AppError::Db`] on other database failures.
    pub async fn insert(&self, post: &NewPost) -> Result<PostRow, AppError> {
        self.insert_with_terms(post, None).await
    }

    /// Inserts a post row and, when `term_ids` is given, its term
    /// assignments, in one transaction: either both land or neither does.
    ///
    /// # Errors
    ///
    /// As [`Self::insert`]; an unknown term id is a database error (the
    /// foreign key refuses it) and rolls the post back with it.
    pub async fn insert_with_terms(
        &self,
        post: &NewPost,
        term_ids: Option<&[i64]>,
    ) -> Result<PostRow, AppError> {
        let mut tx = self.begin().await?;
        let row = insert_in(
            &mut tx,
            post,
            &post.slug,
            post.path_prefix.as_deref(),
            term_ids,
        )
        .await?;
        commit(tx).await?;
        Ok(row)
    }

    /// Inserts an imported entry together with what it was converted from
    /// (`imported_sources`) and the addresses it had before
    /// (`imported_addresses`; one already recorded keeps the entry it has),
    /// in one transaction: a later import skips the entry, so it must not
    /// exist without them.
    ///
    /// # Errors
    ///
    /// As [`Self::insert`]; a source or address the database refuses rolls the
    /// entry back with it.
    pub async fn insert_imported(
        &self,
        post: &NewPost,
        html: &str,
        warnings: &[String],
        old_addresses: &[String],
    ) -> Result<PostRow, AppError> {
        let mut tx = self.begin().await?;
        let row = insert_in(&mut tx, post, &post.slug, post.path_prefix.as_deref(), None).await?;
        sqlx::query("INSERT INTO imported_sources (post_id, html, warnings) VALUES ($1, $2, $3)")
            .bind(row.id)
            .bind(html)
            .bind(sqlx::types::Json(warnings))
            .execute(&mut *tx)
            .await
            .map_err(|err| AppError::db(format!("keeping the source failed: {err}")))?;
        sqlx::query(
            "INSERT INTO imported_addresses (address, post_id) \
             SELECT a, $1 FROM unnest($2::text[]) AS a ON CONFLICT DO NOTHING",
        )
        .bind(row.id)
        .bind(old_addresses)
        .execute(&mut *tx)
        .await
        .map_err(|err| AppError::db(format!("keeping the old addresses failed: {err}")))?;
        commit(tx).await?;
        Ok(row)
    }

    /// Inserts a post under the first free slug derived from `post.slug`
    /// (the base, suffixed `-2`, `-3`, ... as [`vyasa_common::unique_slug`]
    /// does), plus its term assignments, in one transaction.
    ///
    /// The probe and the insert run under a transaction-scoped advisory
    /// lock keyed on `(type, base)`, so concurrent creates from one base
    /// slug take turns instead of all probing the same free suffix.
    /// Trashed posts do not hold their slug, matching the partial unique
    /// index. The probe is one index lookup when the base is free, and one
    /// `slug = ANY(candidates)` index scan otherwise (see `free_slug_in`),
    /// not a scan of every post of the type (the planner may still pick a
    /// scan while the table is small enough for that to be cheaper). If
    /// all 999 candidates are taken, the slug is `base-<post id>`, which
    /// the snowflake id keeps unique.
    ///
    /// # Errors
    ///
    /// As [`Self::insert_with_terms`]. A Conflict is still possible when a
    /// writer outside this lock (an update renaming a slug, a create from
    /// another base) takes the chosen slug first.
    pub async fn insert_with_unique_slug(
        &self,
        post: &NewPost,
        term_ids: Option<&[i64]>,
    ) -> Result<PostRow, AppError> {
        let mut tx = self.begin().await?;
        let row = Self::insert_with_unique_slug_in(&mut tx, post, term_ids).await?;
        commit(tx).await?;
        Ok(row)
    }

    /// [`Self::insert_with_unique_slug`] executed on an existing transaction.
    ///
    /// # Errors
    /// Same as [`Self::insert_with_unique_slug`].
    pub async fn insert_with_unique_slug_in(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        post: &NewPost,
        term_ids: Option<&[i64]>,
    ) -> Result<PostRow, AppError> {
        let effective_prefix = if post.path_prefix.is_some() {
            // Take the per-type tree lock before any row or slug lock so
            // hierarchical child creation cannot overlap parent renames/moves
            // or deadlock with full-tree `ORDER BY id FOR UPDATE` locks.
            Self::lock_tree_in(tx, post.post_type).await?;
            match post.parent_id {
                Some(pid) => {
                    let parent: Option<(PostType, PostStatus, String, Option<String>)> =
                        sqlx::query_as(
                            "SELECT type, status, slug, path FROM posts WHERE id = $1 FOR UPDATE",
                        )
                        .bind(pid)
                        .fetch_optional(&mut **tx)
                        .await
                        .map_err(|err| AppError::db(format!("parent lock failed: {err}")))?;
                    let Some((parent_type, parent_status, parent_slug, parent_path)) = parent
                    else {
                        return Err(AppError::validation(
                            "parent must be a live entry of the same type",
                        ));
                    };
                    if parent_type != post.post_type || parent_status == PostStatus::Trash {
                        return Err(AppError::validation(
                            "parent must be a live entry of the same type",
                        ));
                    }
                    Some(format!(
                        "{}/",
                        parent_path.as_deref().unwrap_or(&parent_slug)
                    ))
                }
                None => post.path_prefix.clone(),
            }
        } else {
            None
        };
        let base = format!("{}{}", effective_prefix.as_deref().unwrap_or(""), post.slug);
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1 || ':' || $2, 0))")
            .bind(post.post_type.as_str())
            .bind(&base)
            .execute(&mut **tx)
            .await
            .map_err(|err| AppError::db(format!("slug lock failed: {err}")))?;
        let slug = free_slug_in(tx, post, effective_prefix.as_deref()).await?;
        insert_in(tx, post, &slug, effective_prefix.as_deref(), term_ids).await
    }

    async fn begin(&self) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, AppError> {
        self.pool
            .begin()
            .await
            .map_err(|err| AppError::db(format!("tx begin failed: {err}")))
    }

    /// Fetches a post by id on an existing transaction.
    ///
    /// # Errors
    /// Returns [`AppError::NotFound`] when missing.
    pub async fn get_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        id: i64,
    ) -> Result<PostRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|err| AppError::db(format!("post lookup failed: {err}")))?
        .ok_or_else(|| AppError::not_found("post", id))
    }

    /// Fetches and row-locks (`FOR UPDATE`) a post by id on an existing
    /// transaction.
    ///
    /// # Errors
    /// Returns [`AppError::NotFound`] when missing.
    pub async fn get_for_update_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        id: i64,
    ) -> Result<PostRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts WHERE id = $1 FOR UPDATE"
        )))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|err| AppError::db(format!("post lock lookup failed: {err}")))?
        .ok_or_else(|| AppError::not_found("post", id))
    }

    /// Fetches a post by id.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing.
    pub async fn get(&self, id: i64) -> Result<PostRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("post lookup failed: {err}")))?
        .ok_or_else(|| AppError::not_found("post", id))
    }

    /// Fetches a post by type + slug (trash excluded).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing.
    pub async fn get_by_slug(&self, post_type: PostType, slug: &str) -> Result<PostRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts
             WHERE type = $1 AND slug = $2 AND status <> 'trash'"
        )))
        .bind(post_type.as_str())
        .bind(slug)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("post lookup failed: {err}")))?
        .ok_or_else(|| AppError::not_found("post", slug))
    }

    /// [`Self::slug_taken`] executed on an existing transaction.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn slug_taken_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_type: PostType,
        slug: &str,
        exclude_id: Option<i64>,
    ) -> Result<bool, AppError> {
        let taken: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM posts
             WHERE type = $1 AND slug = $2 AND status <> 'trash'
               AND ($3::bigint IS NULL OR id <> $3)
             LIMIT 1",
        )
        .bind(post_type.as_str())
        .bind(slug)
        .bind(exclude_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|err| AppError::db(format!("slug check failed: {err}")))?;
        Ok(taken.is_some())
    }

    /// Whether a slug is taken for `post_type` (trash excluded).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn slug_taken(
        &self,
        post_type: PostType,
        slug: &str,
        exclude_id: Option<i64>,
    ) -> Result<bool, AppError> {
        let taken: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM posts
             WHERE type = $1 AND slug = $2 AND status <> 'trash'
               AND ($3::bigint IS NULL OR id <> $3)
             LIMIT 1",
        )
        .bind(post_type.as_str())
        .bind(slug)
        .bind(exclude_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("slug check failed: {err}")))?;
        Ok(taken.is_some())
    }

    /// Published-entry counts per post type, for the content-types listing.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn count_by_type(&self) -> Result<Vec<(String, i64)>, AppError> {
        sqlx::query_as(
            "SELECT type, COUNT(*) FROM posts WHERE status = 'published' \
             GROUP BY type ORDER BY type",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("type counts failed: {err}")))
    }

    /// Lists posts matching a filter, in the filter's order.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list(&self, filter: &PostFilter) -> Result<Vec<PostRow>, AppError> {
        self.list_visible(filter, true, None).await
    }

    /// Lists lightweight projections of public, unprotected entries that can
    /// render listing blocks (`latest-posts`, `collection`):
    /// - any non-block entry with a non-empty stored `layout`,
    /// - any entry whose type is in `inherited_types` (e.g. `"page"` when the
    ///   theme `page` template resolves a listing block, or custom types whose
    ///   effective theme/plugin type layout holds a listing block),
    /// - when `include_single_entries` is true (theme `single` template
    ///   resolves a listing block in any region), every non-block, non-page
    ///   entry.
    ///
    /// Omits `content`, `excerpt`, `meta` and other heavy columns. Returns at
    /// most `limit` rows with an id above `after_id`, in id order; pass the
    /// last id back to read the next batch (start at 0).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn published_listing_candidates(
        &self,
        inherited_types: &[String],
        include_single_entries: bool,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<ListingCandidateRow>, AppError> {
        sqlx::query_as(
            "SELECT p.id, p.type AS post_type, p.slug, p.parent_id, p.path,
                    p.layout, p.published_at, p.created_at
             FROM posts p
             WHERE p.status = 'published'
               AND p.password_hash IS NULL
               AND p.type <> 'block'
               AND (
                   (p.layout IS NOT NULL
                    AND jsonb_typeof(p.layout) = 'array'
                    AND jsonb_array_length(p.layout) > 0)
                   OR p.type = ANY($1)
                   OR ($2 AND p.type <> 'page')
               )
               AND p.id > $3
             ORDER BY p.id ASC
             LIMIT $4",
        )
        .bind(inherited_types)
        .bind(include_single_entries)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("listing composed candidates failed: {err}")))
    }

    /// Returns at most `limit` published entries, protected ones included,
    /// with an id above `after_id`, in id order. Unlike an offset, this skips
    /// no entry when another one is removed between two batches.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn published_after(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<PostRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts
             WHERE status = 'published' AND id > $1
             ORDER BY id LIMIT $2"
        )))
        .bind(after_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("post list failed: {err}")))
    }

    /// Like [`Self::published_after`], for one type of entry.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn published_of_type_after(
        &self,
        post_type: &str,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<PostRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts
             WHERE status = 'published' AND type = $1 AND id > $2
             ORDER BY id LIMIT $3"
        )))
        .bind(post_type)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("post list failed: {err}")))
    }

    /// Opens a read-only `REPEATABLE READ` transaction so multi-page reads
    /// observe one consistent snapshot without rows shifting between queries.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn begin_repeatable_read(
        &self,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, AppError> {
        let mut tx = self.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(|err| AppError::db(format!("repeatable read tx failed: {err}")))?;
        Ok(tx)
    }

    /// Lists matching posts, restricted to unprotected published rows and
    /// the supplied author unless `all` is true. Visibility precedes pagination.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list_visible(
        &self,
        filter: &PostFilter,
        all: bool,
        author: Option<i64>,
    ) -> Result<Vec<PostRow>, AppError> {
        Self::list_visible_in(&self.pool, filter, all, author).await
    }

    /// Lists matching posts against `executor` (a pool or transaction),
    /// restricted to unprotected published rows and the supplied author unless
    /// `all` is true. Visibility precedes pagination.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list_visible_in<'e, E>(
        executor: E,
        filter: &PostFilter,
        all: bool,
        author: Option<i64>,
    ) -> Result<Vec<PostRow>, AppError>
    where
        E: sqlx::PgExecutor<'e>,
    {
        let order = filter.sort.order_sql();
        let sticky = if filter.sticky_first {
            "p.sticky DESC, "
        } else {
            ""
        };
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts p
             WHERE ($1::text IS NULL OR p.status = $1)
               AND ($2::text IS NULL OR p.type = $2)
               AND ($3::bigint IS NULL OR p.author_id = $3)
               AND ($4::bigint IS NULL OR EXISTS (
                    SELECT 1 FROM term_relationships tr
                    WHERE tr.post_id = p.id AND tr.term_id = $4))
               AND ($5::text IS NULL OR p.title ILIKE '%' || $5 || '%')
               AND ($8::int IS NULL OR (
                    EXTRACT(YEAR FROM COALESCE(p.published_at, p.created_at)) = $8
                    AND EXTRACT(MONTH FROM COALESCE(p.published_at, p.created_at)) = $9))
               AND ($10 OR (p.status = 'published' AND p.password_hash IS NULL)
                    OR p.author_id = $11)
               AND ($12::text[] IS NULL OR p.type IN ('post', 'page') OR p.type = ANY($12))
               AND ($13::boolean IS NULL OR p.sticky = $13)
             ORDER BY {sticky}{order}
             LIMIT $6 OFFSET $7"
        )))
        .bind(filter.status.map(PostStatus::as_str))
        .bind(filter.post_type.map(PostType::as_str))
        .bind(filter.author_id)
        .bind(filter.term_id)
        .bind(filter.search.as_deref())
        .bind(i64::from(filter.limit))
        .bind(i64::from(filter.offset))
        .bind(filter.published_month.map(|(y, _)| y))
        .bind(
            filter
                .published_month
                .map(|(_, m)| i32::try_from(m).unwrap_or(1)),
        )
        .bind(all)
        .bind(author)
        .bind(filter.readable_types.as_deref())
        .bind(filter.sticky)
        .fetch_all(executor)
        .await
        .map_err(|err| AppError::db(format!("post list failed: {err}")))
    }

    /// Replaces an entry's field values (`meta.fields`) with `values`,
    /// already validated by the caller; `{}` removes them. Leaves
    /// `updated_at` alone: an import writing the values it just inserted
    /// the entry without is not an edit.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set_field_values(
        &self,
        id: i64,
        values: &serde_json::Value,
    ) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE posts SET meta = CASE
                 WHEN $2::jsonb = '{}'::jsonb THEN COALESCE(meta, '{}'::jsonb) - 'fields'
                 ELSE jsonb_set(COALESCE(meta, '{}'::jsonb), '{fields}', $2::jsonb)
             END
             WHERE id = $1",
        )
        .bind(id)
        .bind(values)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("field values update failed: {err}")))?;
        Ok(())
    }

    /// The entries among `ids` that exist, in any status (one query, for
    /// resolving many references at once).
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn get_many(&self, ids: &[i64]) -> Result<Vec<PostRow>, AppError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts WHERE id = ANY($1)"
        )))
        .bind(ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("post lookup failed: {err}")))
    }

    /// Published entries for a bound section ([`BoundQuery`]).
    ///
    /// Password-protected entries are left out: a binding's field filter
    /// must not become an oracle on what a protected entry holds.
    ///
    /// Field keys and values are bound parameters, never SQL text; the
    /// only interpolated pieces are fixed ORDER BY fragments.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list_bound(&self, q: &BoundQuery<'_>) -> Result<Vec<PostRow>, AppError> {
        let conditions: Vec<serde_json::Value> = q
            .filters
            .iter()
            .map(|(k, v)| serde_json::json!([k, v]))
            .collect();
        let order = match q.field_sort {
            Some((_, true)) => "(p.meta->'fields'->$5) DESC NULLS LAST, p.id DESC",
            Some((_, false)) => "(p.meta->'fields'->$5) ASC NULLS LAST, p.id ASC",
            None => q.sort.order_sql(),
        };
        let sql = format!(
            "SELECT {POST_COLUMNS} FROM posts p
             WHERE p.status = 'published' AND p.password_hash IS NULL AND p.type = $1
               AND ($2::bigint IS NULL OR EXISTS (
                    SELECT 1 FROM term_relationships tr
                    WHERE tr.post_id = p.id AND tr.term_id = $2))
               AND NOT EXISTS (
                    SELECT 1 FROM jsonb_array_elements($3::jsonb) c
                    WHERE NOT COALESCE((p.meta->'fields'->(c->>0)) @> (c->1), false))
             ORDER BY {order}
             LIMIT $4 OFFSET {offset}",
            // An integer, so formatting it in cannot inject anything; the
            // optional `$5` above keeps the numbered binds from taking it.
            offset = q.offset
        );
        let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(q.post_type.as_str())
            .bind(q.term_id)
            .bind(serde_json::Value::Array(conditions))
            .bind(i64::from(q.limit));
        if let Some((key, _)) = q.field_sort {
            query = query.bind(key);
        }
        query
            .fetch_all(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("bound list failed: {err}")))
    }

    /// Counts posts matching a filter (same criteria, ignoring paging).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn count(&self, filter: &PostFilter) -> Result<i64, AppError> {
        self.count_visible(filter, true, None).await
    }

    /// Counts the same visible rows as [`Self::list_visible`], before pagination.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn count_visible(
        &self,
        filter: &PostFilter,
        all: bool,
        author: Option<i64>,
    ) -> Result<i64, AppError> {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM posts p
             WHERE ($1::text IS NULL OR p.status = $1)
               AND ($2::text IS NULL OR p.type = $2)
               AND ($3::bigint IS NULL OR p.author_id = $3)
               AND ($4::bigint IS NULL OR EXISTS (
                    SELECT 1 FROM term_relationships tr
                    WHERE tr.post_id = p.id AND tr.term_id = $4))
               AND ($5::text IS NULL OR p.title ILIKE '%' || $5 || '%')
               AND ($6 OR (p.status = 'published' AND p.password_hash IS NULL)
                    OR p.author_id = $7)
               AND ($8::int IS NULL OR (
                    EXTRACT(YEAR FROM COALESCE(p.published_at, p.created_at)) = $8
                    AND EXTRACT(MONTH FROM COALESCE(p.published_at, p.created_at)) = $9))
               AND ($10::text[] IS NULL OR p.type IN ('post', 'page') OR p.type = ANY($10))
               AND ($11::boolean IS NULL OR p.sticky = $11)",
        )
        .bind(filter.status.map(PostStatus::as_str))
        .bind(filter.post_type.map(PostType::as_str))
        .bind(filter.author_id)
        .bind(filter.term_id)
        .bind(filter.search.as_deref())
        .bind(all)
        .bind(author)
        .bind(filter.published_month.map(|(y, _)| y))
        .bind(
            filter
                .published_month
                .map(|(_, m)| i32::try_from(m).unwrap_or(1)),
        )
        .bind(filter.readable_types.as_deref())
        .bind(filter.sticky)
        .fetch_one(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("post count failed: {err}")))
    }

    /// Lists due scheduled posts (for the publisher worker).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list_scheduled_due(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        limit: i64,
    ) -> Result<Vec<PostRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts
             WHERE status = 'scheduled' AND scheduled_for <= $1
             ORDER BY scheduled_for ASC
             LIMIT $2"
        )))
        .bind(now)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("scheduled due list failed: {err}")))
    }

    /// Publishes due scheduled posts and returns the rows it published.
    ///
    /// One statement claims and flips them: the inner select locks due
    /// rows with `SKIP LOCKED`, so concurrent publishers split the batch
    /// instead of sharing it, and the outer `status = 'scheduled'` guard
    /// re-checks each row after the lock -- a post someone moved back to
    /// draft a moment earlier is left alone. Each post comes back from
    /// exactly one call, so the caller announces it exactly once.
    ///
    /// `updated_at` is not touched: going live on schedule is not an edit.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn publish_scheduled_due(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        limit: i64,
    ) -> Result<Vec<PostRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "UPDATE posts SET
                status = 'published',
                published_at = COALESCE(published_at, now())
             WHERE id IN (
                 SELECT id FROM posts
                 WHERE status = 'scheduled' AND scheduled_for <= $1
                 ORDER BY scheduled_for ASC
                 LIMIT $2
                 FOR UPDATE SKIP LOCKED)
               AND status = 'scheduled'
             RETURNING {POST_COLUMNS}"
        )))
        .bind(now)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("scheduled publish failed: {err}")))
    }

    /// Sets the password hash for a post (private posts).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set_password_hash(
        &self,
        id: i64,
        password_hash: Option<&str>,
    ) -> Result<(), AppError> {
        sqlx::query("UPDATE posts SET password_hash = $1 WHERE id = $2")
            .bind(password_hash)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("password update failed: {err}")))?;
        Ok(())
    }

    /// Updates the mutable fields of a post, and its password and terms
    /// when asked, in one transaction.
    ///
    /// With [`PostUpdate::expect_status`] set, the row is only written
    /// while it still has that status; a post that changed underneath the
    /// caller is a conflict rather than a silent overwrite of the newer
    /// state (the scheduled publisher racing an editor, say).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing, [`AppError::Conflict`]
    /// for a taken slug or a status that moved, [`AppError::Db`] otherwise.
    pub async fn update(&self, post: &PostUpdate) -> Result<PostRow, AppError> {
        self.update_guarded(post, None).await
    }

    /// [`PostsRepo::update`], which also accepts the proposal of `guard`
    /// when one is given: in one transaction, and only while the post
    /// still matches the proposal's base.
    ///
    /// # Errors
    ///
    /// As [`PostsRepo::update`], and [`AppError::Conflict`] when the post
    /// moved or the proposal was already decided.
    pub async fn update_guarded(
        &self,
        post: &PostUpdate,
        guard: Option<&ProposalGuard>,
    ) -> Result<PostRow, AppError> {
        self.update_with_prior_guarded(post, guard)
            .await
            .map(|u| u.row)
    }

    /// Updates a single post in one transaction, locking the target row
    /// (`FOR UPDATE`) first so the returned [`PostPrior`] reflects the exact
    /// committed status, slug and path replaced by this write.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing, [`AppError::Conflict`]
    /// for a taken slug or a status that moved, [`AppError::Db`] otherwise.
    pub async fn update_with_prior(&self, post: &PostUpdate) -> Result<UpdatedPost, AppError> {
        self.update_with_prior_guarded(post, None).await
    }

    /// [`PostsRepo::update_with_prior`], which also accepts the proposal of
    /// `guard` when one is given, as [`PostsRepo::update_guarded`] does.
    ///
    /// # Errors
    ///
    /// As [`PostsRepo::update_guarded`].
    pub async fn update_with_prior_guarded(
        &self,
        post: &PostUpdate,
        guard: Option<&ProposalGuard>,
    ) -> Result<UpdatedPost, AppError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|err| AppError::db(format!("tx begin failed: {err}")))?;
        claim_guard_in(&mut tx, post.id, guard).await?;
        let Some((prior_status, prior_slug, prior_path)) = lock_post_prior(&mut tx, post).await?
        else {
            return Err(AppError::not_found("post", post.id));
        };
        let out = finish_update_in(
            &mut tx,
            post,
            prior_status,
            prior_slug,
            prior_path,
            Vec::new(),
            true,
        )
        .await?;
        commit(tx).await?;
        Ok(out)
    }

    /// Updates a post and its planned hierarchical subtree in one transaction.
    /// Acquires the per-type tree lock before any row locks, verifies that the
    /// live non-trashed tree matches `expected`, applies `changes`, then writes
    /// the post update. Returns `Ok(None)` without writing when the tree changed
    /// since `expected` was read.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing, [`AppError::Conflict`]
    /// for a taken slug or a status that moved, [`AppError::Db`] otherwise.
    pub async fn update_with_prior_checked(
        &self,
        post: &PostUpdate,
        post_type: PostType,
        expected: &[TreeSnapshot],
        changes: &[TreeChange],
        guard: Option<&ProposalGuard>,
    ) -> Result<Option<UpdatedPost>, AppError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|err| AppError::db(format!("tx begin failed: {err}")))?;
        Self::lock_tree_in(&mut tx, post_type).await?;
        if !lock_and_verify_tree_in(&mut tx, post_type, expected).await? {
            return Ok(None);
        }
        claim_guard_in(&mut tx, post.id, guard).await?;
        let Some((prior_status, prior_slug, prior_path)) = lock_post_prior(&mut tx, post).await?
        else {
            return Err(AppError::not_found("post", post.id));
        };
        let tree_priors = Self::apply_tree_in(&mut tx, post_type, changes).await?;
        let out = finish_update_in(
            &mut tx,
            post,
            prior_status,
            prior_slug,
            prior_path,
            tree_priors,
            true,
        )
        .await?;
        commit(tx).await?;
        Ok(Some(out))
    }

    /// Updates a post on an existing transaction. When `clear_plugin_deleted`
    /// is true and `post.status` is set, any `managed_entries.plugin_deleted`
    /// flag for the post is cleared in the same transaction (Admin/non-plugin
    /// status transitions); plugin-managed writes pass `false` and update
    /// `managed_entries` atomically in the same transaction.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing, [`AppError::Conflict`]
    /// for a taken slug or a status that moved, [`AppError::Db`] otherwise.
    pub async fn update_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post: &PostUpdate,
        clear_plugin_deleted: bool,
    ) -> Result<PostRow, AppError> {
        let row: Option<PostRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "UPDATE posts SET
                status = COALESCE($2, status),
                slug = COALESCE($3, slug),
                title = COALESCE($4, title),
                content = COALESCE($5, content),
                excerpt = COALESCE($6, excerpt),
                parent_id = CASE WHEN $16 THEN $7 ELSE parent_id END,
                position = COALESCE($17, position),
                meta = {META_WITH_FIELDS},
                scheduled_for = CASE WHEN $13 THEN NULL ELSE COALESCE($9, scheduled_for) END,
                password_hash = CASE WHEN $14 THEN $10 ELSE password_hash END,
                layout = COALESCE($12, layout),
                published_at = CASE
                    WHEN $2 = 'published' AND published_at IS NULL THEN now()
                    ELSE published_at END,
                updated_at = CASE WHEN $11 THEN now() ELSE updated_at END
             WHERE id = $1 AND ($18::text IS NULL OR status = $18)
             RETURNING {POST_COLUMNS}"
        )))
        .bind(post.id)
        .bind(post.status.map(PostStatus::as_str))
        .bind(&post.slug)
        .bind(&post.title)
        .bind(&post.content)
        .bind(&post.excerpt)
        .bind(post.parent_id.flatten())
        .bind(&post.meta)
        .bind(post.scheduled_for)
        .bind(post.password_hash.as_ref().and_then(Option::as_deref))
        .bind(post.touch_updated_at)
        .bind(&post.layout)
        .bind(post.clear_schedule)
        .bind(post.password_hash.is_some())
        .bind(&post.fields)
        .bind(post.parent_id.is_some())
        .bind(post.position)
        .bind(post.expect_status.map(PostStatus::as_str))
        .fetch_optional(&mut **tx)
        .await
        .map_err(|err| {
            write_err(
                &err,
                "post update failed",
                post.slug.as_deref().unwrap_or("(current)"),
            )
        })?;
        let Some(row) = row else {
            let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM posts WHERE id = $1")
                .bind(post.id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(|err| AppError::db(format!("post lookup failed: {err}")))?;
            return Err(if exists.is_some() {
                AppError::conflict("the post changed while saving; reload and try again")
            } else {
                AppError::not_found("post", post.id)
            });
        };
        if clear_plugin_deleted && post.status.is_some() {
            clear_plugin_deleted_in(tx, post.id).await?;
        }
        if let Some(ids) = &post.term_ids {
            crate::repo::terms::replace_post_terms(tx, post.id, ids).await?;
        }
        Ok(row)
    }

    /// Deletes a post permanently.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn hard_delete(&self, id: i64) -> Result<(), AppError> {
        sqlx::query("DELETE FROM posts WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("post delete failed: {err}")))?;
        Ok(())
    }
}

/// Picks the first free slug for `post` (base, `base-2` ... `base-999`,
/// then `base-<id>`), inside the caller's transaction.
///
/// Both probes match `(type, slug)` by equality so they use the partial
/// unique index `posts_type_slug_uniq` (whose predicate, `status <>
/// 'trash'`, they repeat). A prefix match (`left(slug, ...)`, `LIKE`) or a
/// string range would not: the first cannot use the index, and a range
/// is collation-dependent.
async fn free_slug_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    post: &NewPost,
    path_prefix: Option<&str>,
) -> Result<String, AppError> {
    let base = post.slug.as_str();
    if let Some(prefix) = path_prefix {
        let base_path = format!("{prefix}{base}");
        let base_taken: bool = sqlx::query_scalar(BASE_PATH_TAKEN_SQL)
            .bind(post.post_type.as_str())
            .bind(&base_path)
            .fetch_one(&mut **tx)
            .await
            .map_err(|err| AppError::db(format!("slug check failed: {err}")))?;
        if !base_taken {
            return Ok(base.to_string());
        }
        let candidates: Vec<String> = vyasa_common::slug_candidates(base).collect();
        let paths: Vec<String> = candidates.iter().map(|c| format!("{prefix}{c}")).collect();
        let taken: std::collections::HashSet<String> = sqlx::query_scalar(TAKEN_PATHS_SQL)
            .bind(post.post_type.as_str())
            .bind(&paths)
            .fetch_all(&mut **tx)
            .await
            .map_err(|err| AppError::db(format!("slug check failed: {err}")))?
            .into_iter()
            .collect();
        return Ok(candidates
            .into_iter()
            .find(|candidate| !taken.contains(&format!("{prefix}{candidate}")))
            .unwrap_or_else(|| format!("{base}-{}", post.id)));
    }
    let base_taken: bool = sqlx::query_scalar(BASE_SLUG_TAKEN_SQL)
        .bind(post.post_type.as_str())
        .bind(base)
        .fetch_one(&mut **tx)
        .await
        .map_err(|err| AppError::db(format!("slug check failed: {err}")))?;
    if !base_taken {
        return Ok(base.to_string());
    }
    let candidates: Vec<String> = vyasa_common::slug_candidates(base).collect();
    let taken: std::collections::HashSet<String> = sqlx::query_scalar(TAKEN_SLUGS_SQL)
        .bind(post.post_type.as_str())
        .bind(&candidates)
        .fetch_all(&mut **tx)
        .await
        .map_err(|err| AppError::db(format!("slug check failed: {err}")))?
        .into_iter()
        .collect();
    Ok(candidates
        .into_iter()
        .find(|candidate| !taken.contains(candidate))
        .unwrap_or_else(|| format!("{base}-{}", post.id)))
}

/// Inserts `post` and, when given, its term assignments inside `tx`.
async fn insert_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    post: &NewPost,
    slug: &str,
    path_prefix: Option<&str>,
    term_ids: Option<&[i64]>,
) -> Result<PostRow, AppError> {
    let row: PostRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO posts (id, type, status, slug, title, content, excerpt,
                            author_id, parent_id, meta, published_at, scheduled_for,
                            password_hash, layout, position, path)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         RETURNING {POST_COLUMNS}"
    )))
    .bind(post.id)
    .bind(post.post_type.as_str())
    .bind(post.status.as_str())
    .bind(slug)
    .bind(&post.title)
    .bind(&post.content)
    .bind(&post.excerpt)
    .bind(post.author_id)
    .bind(post.parent_id)
    .bind(&post.meta)
    .bind(post.published_at)
    .bind(post.scheduled_for)
    .bind(&post.password_hash)
    .bind(&post.layout)
    .bind(post.position)
    .bind(path_prefix.map(|prefix| format!("{prefix}{slug}")))
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| write_err(&err, "post insert failed", slug))?;
    if let Some(ids) = term_ids {
        crate::repo::terms::replace_post_terms(tx, row.id, ids).await?;
    }
    Ok(row)
}

async fn commit(tx: sqlx::Transaction<'static, sqlx::Postgres>) -> Result<(), AppError> {
    tx.commit()
        .await
        .map_err(|err| AppError::db(format!("tx commit failed: {err}")))
}

/// Maps a write failure: the per-type slug index is a conflict the caller
/// can act on (pick another slug, retry); anything else is a database
/// fault.
fn write_err(err: &sqlx::Error, what: &str, slug: &str) -> AppError {
    if let sqlx::Error::Database(db) = err {
        if db.is_unique_violation() && matches!(db.constraint(), Some(SLUG_INDEX | PATH_INDEX)) {
            return AppError::conflict(format!("slug {slug:?} is already in use"));
        }
    }
    AppError::db(format!("{what}: {err}"))
}

/// The new `meta` of [`PostsRepo::update_with_prior`], with `$8` the given
/// meta and `$15` the given field values.
///
/// `meta.fields` belongs to the field values alone: with `$15` set they
/// replace the stored ones (an empty object removes the key); without it
/// the stored values are carried over whatever `$8` says, so a meta write
/// (SEO fields and the like) neither drops them nor smuggles in values
/// that never went through validation. One statement, so a concurrent
/// fields write is not undone by a meta write that read the row earlier.
const META_WITH_FIELDS: &str = "CASE
        WHEN $15::jsonb IS NOT NULL THEN
            (CASE WHEN jsonb_typeof(COALESCE($8::jsonb, meta)) = 'object'
                  THEN COALESCE($8::jsonb, meta) ELSE '{}'::jsonb END - 'fields')
            || CASE WHEN $15::jsonb = '{}'::jsonb THEN '{}'::jsonb
                    ELSE jsonb_build_object('fields', $15::jsonb) END
        WHEN $8::jsonb IS NOT NULL AND jsonb_typeof($8::jsonb) = 'object' THEN
            ($8::jsonb - 'fields')
            || CASE WHEN jsonb_typeof(meta) = 'object' AND jsonb_typeof(meta->'fields') = 'object'
                    THEN jsonb_build_object('fields', meta->'fields') ELSE '{}'::jsonb END
        ELSE COALESCE($8::jsonb, meta)
    END";

/// The partial unique index on `(type, slug)` for non-trashed posts.
pub const SLUG_INDEX: &str = "posts_type_slug_uniq";

/// Whether slug `$2` is held by a non-trashed post of type `$1`: the
/// first probe of [`PostsRepo::insert_with_unique_slug`]. Public so a test
/// can check its plan uses [`SLUG_INDEX`].
pub const BASE_SLUG_TAKEN_SQL: &str = "SELECT EXISTS(SELECT 1 FROM posts
                   WHERE type = $1 AND slug = $2 AND status <> 'trash' AND path IS NULL)";

/// Which of the slugs in `$2` are held by non-trashed posts of type `$1`:
/// the second probe of [`PostsRepo::insert_with_unique_slug`]. Public so a
/// test can check its plan uses [`SLUG_INDEX`].
pub const TAKEN_SLUGS_SQL: &str = "SELECT slug FROM posts
     WHERE type = $1 AND slug = ANY($2) AND status <> 'trash' AND path IS NULL";

/// The partial unique index on `(type, path)` for non-trashed hierarchical entries.
pub const PATH_INDEX: &str = "posts_type_path_uniq";

/// Whether path `$2` is held by a non-trashed post of type `$1`.
pub const BASE_PATH_TAKEN_SQL: &str = "SELECT EXISTS(SELECT 1 FROM posts
                   WHERE type = $1 AND path = $2 AND status <> 'trash')";

/// Which of the paths in `$2` are held by non-trashed posts of type `$1`.
pub const TAKEN_PATHS_SQL: &str = "SELECT path FROM posts
     WHERE type = $1 AND path = ANY($2) AND status <> 'trash'";

/// Parameters for inserting a post.
pub struct NewPost {
    /// Snowflake id.
    pub id: i64,
    /// Content type.
    pub post_type: PostType,
    /// Initial status.
    pub status: PostStatus,
    /// Slug (caller ensures uniqueness; the base to suffix for
    /// [`PostsRepo::insert_with_unique_slug`]).
    pub slug: String,
    /// Title.
    pub title: String,
    /// Block document JSON.
    pub content: serde_json::Value,
    /// Optional excerpt.
    pub excerpt: Option<String>,
    /// Author.
    pub author_id: i64,
    /// Optional parent.
    pub parent_id: Option<i64>,
    /// Extension metadata.
    pub meta: serde_json::Value,
    /// Set when inserting directly as published.
    pub published_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Set when inserting as scheduled.
    pub scheduled_for: Option<chrono::DateTime<chrono::Utc>>,
    /// Optional access password hash.
    pub password_hash: Option<String>,
    /// Section tree composing this entry, when it has one.
    pub layout: Option<serde_json::Value>,
    /// Order among siblings.
    pub position: i32,
    /// `Some(prefix)` for a hierarchical type: the parent's path plus `/`
    /// (empty at the root). The row's path is the prefix plus its slug.
    pub path_prefix: Option<String>,
}

/// Partial update for a post; `None` fields keep their current values.
pub struct PostUpdate {
    /// Post id.
    pub id: i64,
    /// New status.
    pub status: Option<PostStatus>,
    /// New slug.
    pub slug: Option<String>,
    /// New title.
    pub title: Option<String>,
    /// New content.
    pub content: Option<serde_json::Value>,
    /// New excerpt.
    pub excerpt: Option<String>,
    /// New parent: `None` keeps, `Some(None)` clears.
    pub parent_id: Option<Option<i64>>,
    /// New position among siblings.
    pub position: Option<i32>,
    /// New meta (a JSON object). Its own `fields` key is ignored: the
    /// stored field values are kept unless [`PostUpdate::fields`] is set.
    pub meta: Option<serde_json::Value>,
    /// New field values (`meta.fields`, a JSON object of already
    /// validated values) replacing the stored ones; an empty object
    /// removes them, `None` keeps them. Applied in the same statement as
    /// `meta`, so a meta write can never drop values it did not mean to.
    pub fields: Option<serde_json::Value>,
    /// Remove the schedule outright.
    ///
    /// `scheduled_for: None` means "leave it", as every other field's
    /// `None` does, so there was no way to say "no schedule": a post moved
    /// back to draft kept its old date, and on the next tick or the next
    /// re-schedule that stale date published it.
    pub clear_schedule: bool,
    /// New scheduled time.
    pub scheduled_for: Option<chrono::DateTime<chrono::Utc>>,
    /// New password hash: `None` keeps, `Some(None)` clears,
    /// `Some(Some(hash))` sets. Written in the same transaction as the
    /// other fields.
    pub password_hash: Option<Option<String>>,
    /// Replacement term ids (`None` keeps). Written in the same
    /// transaction; callers validate the ids first for a clean error.
    pub term_ids: Option<Vec<i64>>,
    /// Only write while the row still has this status.
    pub expect_status: Option<PostStatus>,
    /// Whether updated_at should be bumped (content actually changed).
    pub touch_updated_at: bool,
    /// New section tree. An empty array clears the composition, which is
    /// why this is not modelled as "`None` means clear" like the others —
    /// `COALESCE` cannot express both "leave alone" and "set to null".
    pub layout: Option<serde_json::Value>,
}

impl PostsRepo {
    /// Published-post counts per calendar month, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn month_counts(&self, months: u32) -> Result<Vec<(i16, u8, i64)>, AppError> {
        sqlx::query_as::<_, (sqlx::types::chrono::NaiveDate, i64)>(
            "SELECT date_trunc('month', COALESCE(p.published_at, p.created_at))::date, COUNT(*)::bigint
             FROM posts p WHERE p.status = 'published'
             GROUP BY 1 ORDER BY 1 DESC LIMIT $1",
        )
        .bind(i64::from(months))
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|(d, c)| {
                    use chrono::Datelike as _;
                    (
                        i16::try_from(d.year()).unwrap_or(i16::MAX),
                        u8::try_from(d.month()).unwrap_or(12),
                        c,
                    )
                })
                .collect()
        })
        .map_err(|err| AppError::db(format!("month counts failed: {err}")))
    }
}

impl PostsRepo {
    /// The published entries, readable by anyone, that hold a timed block at
    /// any depth.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn published_with_timed_blocks(&self) -> Result<Vec<i64>, AppError> {
        sqlx::query_scalar::<_, i64>(
            r#"SELECT id FROM posts
               WHERE status = 'published' AND password_hash IS NULL
                 AND jsonb_path_exists(content, '$.** ? (@.kind == "timed")')"#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("timed block lookup failed: {err}")))
    }

    /// Finds a post id whose meta records the given importer key.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn find_id_by_import_key(&self, key: &str) -> Result<Option<i64>, AppError> {
        sqlx::query_scalar::<_, i64>("SELECT id FROM posts WHERE meta ? $1 LIMIT 1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("post import lookup failed: {err}")))
    }

    /// Sets the language and, optionally, joins a translation group.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set_language(
        &self,
        id: i64,
        lang: &str,
        translation_group: Option<i64>,
    ) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE posts SET lang = $2, translation_group = COALESCE($3, translation_group) WHERE id = $1",
        )
        .bind(id)
        .bind(lang)
        .bind(translation_group)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("language update failed: {err}")))?;
        Ok(())
    }

    /// Every member of a translation group, in any status, by language.
    /// Callers decide which of them their reader may see.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn translations(&self, group: i64) -> Result<Vec<PostRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts WHERE translation_group = $1 ORDER BY lang, id"
        )))
        .bind(group)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("translations failed: {err}")))
    }

    /// The published, unprotected entries of `post`'s type and language
    /// next to it in publication order: `(newer, older)`. Ties on the
    /// date are broken by id, so every entry has one place in the order.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn neighbours(
        &self,
        post: &PostRow,
    ) -> Result<(Option<PostRow>, Option<PostRow>), AppError> {
        let when = post.published_at.unwrap_or(post.created_at);
        let side = |newer: bool| {
            let (cmp, dir) = if newer { (">", "ASC") } else { ("<", "DESC") };
            format!(
                "SELECT {POST_COLUMNS} FROM posts
                 WHERE type = $1 AND lang = $2 AND status = 'published'
                   AND password_hash IS NULL
                   AND (COALESCE(published_at, created_at), id) {cmp} ($3, $4)
                 ORDER BY COALESCE(published_at, created_at) {dir}, id {dir}
                 LIMIT 1"
            )
        };
        let mut out = [None, None];
        for (slot, newer) in out.iter_mut().zip([true, false]) {
            *slot = sqlx::query_as(sqlx::AssertSqlSafe(side(newer)))
                .bind(post.post_type.as_str())
                .bind(&post.lang)
                .bind(when)
                .bind(post.id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|err| AppError::db(format!("neighbour lookup failed: {err}")))?;
        }
        let [newer, older] = out;
        Ok((newer, older))
    }

    /// Up to `limit` published, unprotected entries of `post`'s type and
    /// language that share a category or tag with it: most shared terms
    /// first, then newest. Empty when the entry has no terms.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn related_by_terms(
        &self,
        post: &PostRow,
        limit: u32,
    ) -> Result<Vec<PostRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts
             JOIN (SELECT tr.post_id, COUNT(*) AS shared
                   FROM term_relationships tr
                   WHERE tr.term_id IN (SELECT term_id FROM term_relationships WHERE post_id = $1)
                     AND tr.post_id <> $1
                   GROUP BY tr.post_id) s ON s.post_id = posts.id
             WHERE type = $2 AND lang = $3 AND status = 'published' AND password_hash IS NULL
             ORDER BY s.shared DESC, COALESCE(published_at, created_at) DESC, id DESC
             LIMIT $4"
        )))
        .bind(post.id)
        .bind(post.post_type.as_str())
        .bind(&post.lang)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("related posts failed: {err}")))
    }

    /// Pins or unpins a post on the home listing.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set_sticky(&self, id: i64, sticky: bool) -> Result<(), AppError> {
        sqlx::query("UPDATE posts SET sticky = $2 WHERE id = $1")
            .bind(id)
            .bind(sticky)
            .execute(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("sticky update failed: {err}")))?;
        Ok(())
    }
}
/// One entry of a hierarchical type, as the hierarchy rules need it.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct TreeRow {
    /// Row id.
    pub id: i64,
    /// Parent row.
    pub parent_id: Option<i64>,
    /// Order among siblings.
    pub position: i32,
    /// URL segment.
    pub slug: String,
    /// Stored path.
    pub path: Option<String>,
    /// Lifecycle status.
    pub status: PostStatus,
    /// Title.
    pub title: String,
    /// Whether the entry is password-protected.
    pub locked: bool,
    /// Author.
    pub author_id: i64,
}

/// Row state captured immediately before a tree write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreePathPrior {
    /// Post id.
    pub id: i64,
    /// Committed status before the write.
    pub status: PostStatus,
    /// Committed slug before the write.
    pub slug: String,
    /// Committed hierarchical path before the write.
    pub prior_path: Option<String>,
    /// Committed new path written by the tree update.
    pub new_path: String,
}

/// Tree geometry snapshot used for optimistic concurrency in [`PostsRepo::apply_tree_checked`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeSnapshot {
    /// Post id.
    pub id: i64,
    /// Parent row id.
    pub parent_id: Option<i64>,
    /// Sibling order.
    pub position: i32,
    /// Entry slug.
    pub slug: String,
    /// Stored path.
    pub path: Option<String>,
}

/// A new place for one entry.
#[derive(Clone, Debug)]
pub struct TreeChange {
    /// Row id.
    pub id: i64,
    /// New parent.
    pub parent_id: Option<i64>,
    /// New position.
    pub position: i32,
    /// New path.
    pub path: String,
}

impl PostsRepo {
    /// [`Self::tree_rows`] on an existing transaction.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn tree_rows_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_type: PostType,
    ) -> Result<Vec<TreeRow>, AppError> {
        sqlx::query_as(
            "SELECT id, parent_id, position, slug, path, status, title,
                    password_hash IS NOT NULL AS locked, author_id FROM posts
             WHERE type = $1 AND status <> 'trash'
             ORDER BY parent_id NULLS FIRST, position, id",
        )
        .bind(post_type.as_str())
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| AppError::db(format!("tree read failed: {e}")))
    }

    /// Every live (not trashed) entry of `post_type`, with the fields the
    /// tree rules need.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn tree_rows(&self, post_type: PostType) -> Result<Vec<TreeRow>, AppError> {
        sqlx::query_as(
            "SELECT id, parent_id, position, slug, path, status, title,
                    password_hash IS NOT NULL AS locked, author_id FROM posts
             WHERE type = $1 AND status <> 'trash'
             ORDER BY parent_id NULLS FIRST, position, id",
        )
        .bind(post_type.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("tree read failed: {e}")))
    }

    /// [`Self::tree_depth`] executed on an existing transaction.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn tree_depth_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_type: PostType,
        id: i64,
        limit: i32,
    ) -> Result<Option<i32>, AppError> {
        let depth: Option<i32> = sqlx::query_scalar(
            "WITH RECURSIVE up(id, parent_id, depth) AS (
                 SELECT id, parent_id, 1 FROM posts
                  WHERE id = $2 AND type = $1 AND status <> 'trash'
                 UNION ALL
                 SELECT p.id, p.parent_id, up.depth + 1
                   FROM posts p JOIN up ON p.id = up.parent_id
                  WHERE p.type = $1 AND p.status <> 'trash' AND up.depth < $3
             )
             SELECT MAX(depth) FROM up",
        )
        .bind(post_type.as_str())
        .bind(id)
        .bind(limit)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| AppError::db(format!("tree depth read failed: {e}")))?;
        Ok(depth)
    }

    /// How deep the live entry `id` of `post_type` sits (a root entry, or an
    /// orphan whose parent is trashed, is 1), counting at most `limit`
    /// levels; `None` when `id` is not a live entry of that type.
    ///
    /// Walks the parents only, so a create in a large tree reads a handful
    /// of rows instead of the whole tree ([`Self::tree_rows`]). A loop stops
    /// at `limit`.
    ///
    /// # Errors
    /// [`AppError::Db`] when the query fails.
    pub async fn tree_depth(
        &self,
        post_type: PostType,
        id: i64,
        limit: i32,
    ) -> Result<Option<i32>, AppError> {
        let depth: Option<i32> = sqlx::query_scalar(
            "WITH RECURSIVE up(id, parent_id, depth) AS (
                 SELECT id, parent_id, 1 FROM posts
                  WHERE id = $2 AND type = $1 AND status <> 'trash'
                 UNION ALL
                 SELECT p.id, p.parent_id, up.depth + 1
                   FROM posts p JOIN up ON p.id = up.parent_id
                  WHERE p.type = $1 AND p.status <> 'trash' AND up.depth < $3
             )
             SELECT MAX(depth) FROM up",
        )
        .bind(post_type.as_str())
        .bind(id)
        .bind(limit)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("tree depth read failed: {e}")))?;
        Ok(depth)
    }

    /// [`Self::max_sibling_position`] executed on an existing transaction.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn max_sibling_position_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_type: PostType,
        parent_id: Option<i64>,
    ) -> Result<Option<i32>, AppError> {
        let query = match parent_id {
            Some(pid) => sqlx::query_scalar(
                "SELECT MAX(position) FROM posts
                  WHERE type = $1 AND status <> 'trash' AND parent_id = $2",
            )
            .bind(post_type.as_str())
            .bind(pid),
            None => sqlx::query_scalar(
                "SELECT MAX(position) FROM posts
                  WHERE type = $1 AND status <> 'trash' AND parent_id IS NULL",
            )
            .bind(post_type.as_str()),
        };
        query
            .fetch_one(&mut **tx)
            .await
            .map_err(|e| AppError::db(format!("sibling position read failed: {e}")))
    }

    /// The highest position among the live children of `parent_id` (the
    /// root entries for `None`) of `post_type`, or `None` when there are no
    /// such children. Both forms are answered by `posts_parent_position_idx`
    /// (`IS NOT DISTINCT FROM` would not be).
    ///
    /// # Errors
    /// [`AppError::Db`] when the query fails.
    pub async fn max_sibling_position(
        &self,
        post_type: PostType,
        parent_id: Option<i64>,
    ) -> Result<Option<i32>, AppError> {
        let query = match parent_id {
            Some(pid) => sqlx::query_scalar(
                "SELECT MAX(position) FROM posts
                  WHERE type = $1 AND status <> 'trash' AND parent_id = $2",
            )
            .bind(post_type.as_str())
            .bind(pid),
            None => sqlx::query_scalar(
                "SELECT MAX(position) FROM posts
                  WHERE type = $1 AND status <> 'trash' AND parent_id IS NULL",
            )
            .bind(post_type.as_str()),
        };
        query
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("sibling position read failed: {e}")))
    }

    /// Serialises tree operations on `post_type` inside an existing
    /// transaction. Callers holding both the tree lock and post row locks must
    /// take this before any row lock.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn lock_tree_in(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        post_type: PostType,
    ) -> Result<(), AppError> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('tree:' || $1, 0))")
            .bind(post_type.as_str())
            .execute(&mut **tx)
            .await
            .map_err(|e| AppError::db(format!("tree lock failed: {e}")))?;
        Ok(())
    }

    /// Writes new parents, positions and paths on an existing transaction and
    /// returns each row's committed prior state captured under `FOR UPDATE`.
    ///
    /// # Errors
    /// [`AppError::Conflict`] for a taken path, [`AppError::Db`] otherwise.
    pub async fn apply_tree_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_type: PostType,
        changes: &[TreeChange],
    ) -> Result<Vec<TreePathPrior>, AppError> {
        #[derive(sqlx::FromRow)]
        struct PriorRow {
            id: i64,
            status: PostStatus,
            slug: String,
            path: Option<String>,
        }
        let ids: Vec<i64> = changes.iter().map(|c| c.id).collect();
        let prior_rows: Vec<PriorRow> = sqlx::query_as(
            "SELECT id, status, slug, path
             FROM posts
             WHERE type = $1 AND id = ANY($2)
             ORDER BY id
             FOR UPDATE",
        )
        .bind(post_type.as_str())
        .bind(&ids)
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| AppError::db(format!("tree prior read failed: {e}")))?;
        let mut prior_by_id: std::collections::HashMap<i64, PriorRow> =
            prior_rows.into_iter().map(|r| (r.id, r)).collect();
        let mut priors = Vec::with_capacity(changes.len());
        for c in changes {
            if let Some(p) = prior_by_id.remove(&c.id) {
                priors.push(TreePathPrior {
                    id: p.id,
                    status: p.status,
                    slug: p.slug,
                    prior_path: p.path,
                    new_path: c.path.clone(),
                });
            }
        }
        sqlx::query("UPDATE posts SET path = '~' || id WHERE type = $1 AND id = ANY($2)")
            .bind(post_type.as_str())
            .bind(&ids)
            .execute(&mut **tx)
            .await
            .map_err(|e| AppError::db(format!("tree write failed: {e}")))?;
        for c in changes {
            sqlx::query(
                "UPDATE posts SET parent_id = $2, position = $3, path = $4 WHERE id = $1 AND type = $5",
            )
            .bind(c.id)
            .bind(c.parent_id)
            .bind(c.position)
            .bind(&c.path)
            .bind(post_type.as_str())
            .execute(&mut **tx)
            .await
            .map_err(|e| write_err(&e, "tree write failed", &c.path))?;
        }
        Ok(priors)
    }

    /// Writes new parents, positions and paths in one transaction.
    ///
    /// Two entries may be exchanging addresses, so writing them one by one
    /// could briefly give two live rows the same path. Every affected path
    /// is first moved to a unique placeholder (`~<id>`), then to its final
    /// value; a collision with an entry outside the change set rolls
    /// everything back as a [`AppError::Conflict`].
    ///
    /// # Errors
    /// [`AppError::Conflict`] for a taken path, [`AppError::Db`] otherwise.
    pub async fn apply_tree(
        &self,
        post_type: PostType,
        changes: &[TreeChange],
    ) -> Result<(), AppError> {
        let mut tx = self.begin().await?;
        Self::lock_tree_in(&mut tx, post_type).await?;
        let _ = Self::apply_tree_in(&mut tx, post_type, changes).await?;
        commit(tx).await
    }

    /// Serialises tree operations on `post_type`, locks every non-trashed row
    /// (`FOR UPDATE`), checks that the committed tree matches `expected`, and
    /// applies `changes` in one transaction. Returns `Ok(None)` without writing
    /// when the tree changed since `expected` was read.
    ///
    /// # Errors
    /// [`AppError::Conflict`] for a taken path, [`AppError::Db`] otherwise.
    pub async fn apply_tree_checked(
        &self,
        post_type: PostType,
        expected: &[TreeSnapshot],
        changes: &[TreeChange],
    ) -> Result<Option<Vec<TreePathPrior>>, AppError> {
        let mut tx = self.begin().await?;
        Self::lock_tree_in(&mut tx, post_type).await?;
        if !lock_and_verify_tree_in(&mut tx, post_type, expected).await? {
            return Ok(None);
        }
        let priors = Self::apply_tree_in(&mut tx, post_type, changes).await?;
        commit(tx).await?;
        Ok(Some(priors))
    }

    /// The published, unprotected entries of a hierarchical type in
    /// reading order (parents before children, siblings by position then
    /// id), at most `limit`. An entry whose parent is not itself published
    /// and open is left out with everything below it.
    ///
    /// The rows are navigation rows: `content` is `{}`, `layout` and
    /// `excerpt` are `None` and `meta` holds only its `fields` object. A
    /// docs site's tree spans every page, and decoding each page's blocks
    /// per tree build held hundreds of MiB live on a 1,300-page site.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn published_tree(
        &self,
        post_type: PostType,
        limit: usize,
    ) -> Result<Vec<PostRow>, AppError> {
        let flat: Vec<(i64, Option<i64>, i32)> = sqlx::query_as(
            "SELECT id, parent_id, position FROM posts
             WHERE type = $1 AND status = 'published' AND password_hash IS NULL
             ORDER BY position, id",
        )
        .bind(post_type.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("published tree failed: {e}")))?;
        let mut kids: std::collections::HashMap<Option<i64>, Vec<i64>> =
            std::collections::HashMap::new();
        for (id, parent, _) in &flat {
            kids.entry(*parent).or_default().push(*id);
        }
        // Depth-first from the roots; a parent that is not in the set
        // (draft, protected, deleted) simply is never reached.
        let mut order = Vec::with_capacity(flat.len().min(limit));
        let mut stack: Vec<i64> = kids.remove(&None).unwrap_or_default();
        stack.reverse();
        while let Some(id) = stack.pop() {
            if order.len() >= limit {
                break;
            }
            order.push(id);
            if let Some(mut children) = kids.remove(&Some(id)) {
                children.reverse();
                stack.extend(children);
            }
        }
        let rows: Vec<PostRow> = if order.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT {TREE_COLUMNS} FROM posts WHERE id = ANY($1)"
            )))
            .bind(&order)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("published tree failed: {e}")))?
        };
        let mut rows: std::collections::HashMap<i64, PostRow> =
            rows.into_iter().map(|p| (p.id, p)).collect();
        Ok(order
            .into_iter()
            .filter_map(|id| rows.remove(&id))
            .collect())
    }

    /// The published, unprotected children of entry `parent_id`, in reading
    /// order (`position`, then id).
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn published_children(&self, parent_id: i64) -> Result<Vec<PostRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts
             WHERE parent_id = $1 AND status = 'published' AND password_hash IS NULL
               AND type = (SELECT type FROM posts WHERE id = $1)
             ORDER BY position, id"
        )))
        .bind(parent_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("children lookup failed: {e}")))
    }

    /// The live entry of `post_type` at `path`.
    ///
    /// # Errors
    /// [`AppError::NotFound`] when there is none (a trashed entry has no address).
    pub async fn get_by_path(&self, post_type: PostType, path: &str) -> Result<PostRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts WHERE type = $1 AND path = $2 AND status <> 'trash'"
        )))
        .bind(post_type.as_str())
        .bind(path)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("path lookup failed: {e}")))?
        .ok_or_else(|| AppError::not_found("post", path))
    }

    /// The first published, unprotected root entry in reading order: where
    /// the type's archive address redirects.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn first_root(&self, post_type: PostType) -> Result<Option<PostRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {POST_COLUMNS} FROM posts
             WHERE type = $1 AND status = 'published' AND password_hash IS NULL
               AND (parent_id IS NULL OR NOT EXISTS (SELECT 1 FROM posts q WHERE q.id = posts.parent_id))
             ORDER BY position, id LIMIT 1"
        )))
        .bind(post_type.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("first root failed: {e}")))
    }

    /// Gives every entry of a type that has no path one equal to its slug
    /// (the type just became hierarchical). Returns how many.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn backfill_paths(&self, post_type: PostType) -> Result<u64, AppError> {
        sqlx::query("UPDATE posts SET path = slug WHERE type = $1 AND path IS NULL")
            .bind(post_type.as_str())
            .execute(&self.pool)
            .await
            .map(|r| r.rows_affected())
            .map_err(|e| AppError::db(format!("backfill failed: {e}")))
    }

    /// Clears every path of a type that stopped being hierarchical.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn clear_paths(&self, post_type: PostType) -> Result<u64, AppError> {
        sqlx::query("UPDATE posts SET path = NULL WHERE type = $1 AND path IS NOT NULL")
            .bind(post_type.as_str())
            .execute(&self.pool)
            .await
            .map(|r| r.rows_affected())
            .map_err(|e| AppError::db(format!("clear failed: {e}")))
    }

    /// Whether `post_id` has at least one `published` descendant anywhere
    /// below it in the `parent_id` tree.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn has_published_descendants(&self, post_id: i64) -> Result<bool, AppError> {
        sqlx::query_scalar(
            "WITH RECURSIVE descendants(id, status) AS (
                 SELECT id, status FROM posts WHERE parent_id = $1
                 UNION
                 SELECT p.id, p.status
                 FROM posts p
                 INNER JOIN descendants d ON p.parent_id = d.id
             )
             SELECT EXISTS (SELECT 1 FROM descendants WHERE status = 'published')",
        )
        .bind(post_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("published descendants check failed: {e}")))
    }

    /// Updates a post owned by `patch.plugin_id` in a single transaction,
    /// locking the `posts` row (`FOR UPDATE OF p`) so the returned prior
    /// state reflects the committed row immediately before this write.
    ///
    /// Returns `Ok(Some(prior))` when the update committed, or
    /// `Ok(None)` when the post does not exist or is not owned by
    /// `patch.plugin_id`.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn update_plugin_owned(
        &self,
        patch: &PluginPostPatch<'_>,
    ) -> Result<Option<PluginPostPrior>, AppError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AppError::db(format!("plugin post update begin failed: {e}")))?;
        let prior: Option<LockedPluginPost> = sqlx::query_as(
            "SELECT p.status, p.slug, p.path, p.title, p.excerpt, p.content
             FROM posts p
             INNER JOIN plugin_posts pp ON pp.post_id = p.id
             WHERE p.id = $1 AND pp.plugin_id = $2
             FOR UPDATE OF p",
        )
        .bind(patch.post_id)
        .bind(patch.plugin_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::db(format!("plugin post ownership lock failed: {e}")))?;
        let Some(LockedPluginPost {
            status,
            slug,
            path: prior_path,
            title: prior_title,
            excerpt: prior_excerpt,
            content: prior_content,
        }) = prior
        else {
            return Ok(None);
        };
        let status_changed = patch.status.is_some_and(|s| s != status);
        let title_changed = patch.title.is_some_and(|t| t != prior_title);
        let excerpt_changed = patch
            .excerpt
            .is_some_and(|e| prior_excerpt.as_deref() != Some(e));
        let content_changed = patch.content.is_some_and(|c| *c != prior_content);
        let any_changed = status_changed || title_changed || excerpt_changed || content_changed;
        // Any field change advances `updated_at`, which changes `collection`
        // blocks sorted by `"updated"`. Only true no-op saves (`!any_changed`)
        // skip listing invalidation.
        let listing_changed = any_changed;
        sqlx::query(
            "UPDATE posts SET
                title = COALESCE($2, title),
                content = COALESCE($3, content),
                excerpt = COALESCE($4, excerpt),
                status = COALESCE($5, status),
                published_at = CASE WHEN $5 = 'published' AND published_at IS NULL
                                    THEN now() ELSE published_at END,
                updated_at = CASE WHEN $6 THEN now() ELSE updated_at END
             WHERE id = $1",
        )
        .bind(patch.post_id)
        .bind(patch.title)
        .bind(patch.content)
        .bind(patch.excerpt)
        .bind(patch.status)
        .bind(any_changed)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::db(format!("plugin post update failed: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| AppError::db(format!("plugin post update commit failed: {e}")))?;
        Ok(Some(PluginPostPrior {
            status,
            slug,
            path: prior_path,
            listing_changed,
        }))
    }
}

/// Committed state of a post immediately before an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostPrior {
    /// Prior `posts.status`.
    pub status: PostStatus,
    /// Prior `posts.slug`.
    pub slug: String,
    /// Prior hierarchical `posts.path`, when set.
    pub path: Option<String>,
    /// Prior `posts.title`.
    pub title: String,
    /// Prior `posts.content`.
    pub content: serde_json::Value,
    /// Prior `posts.excerpt`.
    pub excerpt: Option<String>,
    /// Prior `posts.layout`.
    pub layout: Option<serde_json::Value>,
    /// Prior `posts.meta`.
    pub meta: serde_json::Value,
}

/// Result of [`PostsRepo::update_with_prior`]: the written row and the
/// committed state locked immediately before the update.
#[derive(Debug, Clone)]
pub struct UpdatedPost {
    /// Updated row returned by the `UPDATE`.
    pub row: PostRow,
    /// Prior fields read under `FOR UPDATE` in the same transaction before the
    /// write.
    pub prior: PostPrior,
    /// Whether `updated_at` was bumped by this write under the row lock.
    pub updated_at_touched: bool,
    /// Committed prior status/path pairs for every row touched by `tree`,
    /// captured under lock before paths were rewritten.
    pub tree_priors: Vec<TreePathPrior>,
}

async fn clear_plugin_deleted_in(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    post_id: i64,
) -> Result<(), AppError> {
    // Any non-plugin status transition (e.g. an editor restoring or
    // trashing the entry in Admin) ends plugin-deleted ownership of
    // the trash state and restores the normal source-hash rule.
    sqlx::query(
        "UPDATE managed_entries
         SET plugin_deleted = FALSE, updated_at = now()
         WHERE post_id = $1 AND plugin_deleted",
    )
    .bind(post_id)
    .execute(&mut **tx)
    .await
    .map_err(|err| AppError::db(format!("managed status sync failed: {err}")))?;
    Ok(())
}

async fn lock_and_verify_tree_in(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    post_type: PostType,
    expected: &[TreeSnapshot],
) -> Result<bool, AppError> {
    #[derive(sqlx::FromRow)]
    struct LockedTreeRow {
        id: i64,
        parent_id: Option<i64>,
        position: i32,
        slug: String,
        path: Option<String>,
    }
    let locked: Vec<LockedTreeRow> = sqlx::query_as(
        "SELECT id, parent_id, position, slug, path
         FROM posts
         WHERE type = $1 AND status <> 'trash'
         ORDER BY id
         FOR UPDATE",
    )
    .bind(post_type.as_str())
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| AppError::db(format!("tree lock failed: {e}")))?;
    let mut expected_sorted = expected.to_vec();
    expected_sorted.sort_by_key(|row| row.id);
    Ok(locked.len() == expected_sorted.len()
        && locked.iter().zip(&expected_sorted).all(|(a, b)| {
            a.id == b.id
                && a.parent_id == b.parent_id
                && a.position == b.position
                && a.slug == b.slug
                && a.path == b.path
        }))
}

/// Claims the proposal of `guard`, if any, and checks under the row lock
/// that the post still matches the base the proposal was made on.
async fn claim_guard_in(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    id: i64,
    guard: Option<&ProposalGuard>,
) -> Result<(), AppError> {
    let Some(guard) = guard else {
        return Ok(());
    };
    content_proposals::claim(tx, guard).await?;
    let current: PostRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {POST_COLUMNS} FROM posts WHERE id = $1 FOR UPDATE"
    )))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| AppError::db(format!("post lock failed: {err}")))?
    .ok_or_else(|| AppError::not_found("post", id))?;
    if content_proposals::post_base(&current) != guard.base {
        return Err(content_proposals::moved_base());
    }
    Ok(())
}

async fn lock_post_prior(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    post: &PostUpdate,
) -> Result<Option<(PostStatus, String, Option<String>)>, AppError> {
    let prior: Option<(PostStatus, String, Option<String>)> =
        sqlx::query_as("SELECT status, slug, path FROM posts WHERE id = $1 FOR UPDATE")
            .bind(post.id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|err| AppError::db(format!("post lock failed: {err}")))?;
    let Some((prior_status, prior_slug, prior_path)) = prior else {
        return Ok(None);
    };
    if let Some(expected) = post.expect_status {
        if prior_status != expected {
            return Err(AppError::conflict(
                "the post changed while saving; reload and try again",
            ));
        }
    }
    Ok(Some((prior_status, prior_slug, prior_path)))
}

async fn finish_update_in(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    post: &PostUpdate,
    prior_status: PostStatus,
    prior_slug: String,
    prior_path: Option<String>,
    tree_priors: Vec<TreePathPrior>,
    clear_plugin_deleted: bool,
) -> Result<UpdatedPost, AppError> {
    let prior = read_locked_prior(tx, post.id, prior_status, prior_slug, prior_path).await?;
    let updated_at_touched = post.touch_updated_at || post_touches_updated_at(post, &prior);
    let row: PostRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE posts SET
            status = COALESCE($2, status),
            slug = COALESCE($3, slug),
            title = COALESCE($4, title),
            content = COALESCE($5, content),
            excerpt = COALESCE($6, excerpt),
            parent_id = CASE WHEN $16 THEN $7 ELSE parent_id END,
            position = COALESCE($17, position),
            meta = {META_WITH_FIELDS},
            scheduled_for = CASE WHEN $13 THEN NULL ELSE COALESCE($9, scheduled_for) END,
            password_hash = CASE WHEN $14 THEN $10 ELSE password_hash END,
            layout = COALESCE($12, layout),
            published_at = CASE
                WHEN $2 = 'published' AND published_at IS NULL THEN now()
                ELSE published_at END,
            updated_at = CASE WHEN $11 THEN now() ELSE updated_at END
         WHERE id = $1
         RETURNING {POST_COLUMNS}"
    )))
    .bind(post.id)
    .bind(post.status.map(PostStatus::as_str))
    .bind(&post.slug)
    .bind(&post.title)
    .bind(&post.content)
    .bind(&post.excerpt)
    .bind(post.parent_id.flatten())
    .bind(&post.meta)
    .bind(post.scheduled_for)
    .bind(post.password_hash.as_ref().and_then(Option::as_deref))
    .bind(updated_at_touched)
    .bind(&post.layout)
    .bind(post.clear_schedule)
    .bind(post.password_hash.is_some())
    .bind(&post.fields)
    .bind(post.parent_id.is_some())
    .bind(post.position)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| {
        write_err(
            &err,
            "post update failed",
            post.slug.as_deref().unwrap_or("(current)"),
        )
    })?;
    if clear_plugin_deleted && post.status.is_some() {
        clear_plugin_deleted_in(tx, post.id).await?;
    }
    if let Some(ids) = &post.term_ids {
        crate::repo::terms::replace_post_terms(tx, post.id, ids).await?;
    }
    Ok(UpdatedPost {
        row,
        prior,
        updated_at_touched,
        tree_priors,
    })
}

async fn read_locked_prior(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    id: i64,
    status: PostStatus,
    slug: String,
    path: Option<String>,
) -> Result<PostPrior, AppError> {
    let (title, content, excerpt, layout, meta): (
        String,
        serde_json::Value,
        Option<String>,
        Option<serde_json::Value>,
        serde_json::Value,
    ) = sqlx::query_as("SELECT title, content, excerpt, layout, meta FROM posts WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|err| AppError::db(format!("post prior read failed: {err}")))?;
    Ok(PostPrior {
        status,
        slug,
        path,
        title,
        content,
        excerpt,
        layout,
        meta,
    })
}

fn post_touches_updated_at(post: &PostUpdate, prior: &PostPrior) -> bool {
    let title_changed = post.title.as_deref().is_some_and(|t| t != prior.title);
    let excerpt_changed = post
        .excerpt
        .as_deref()
        .is_some_and(|e| prior.excerpt.as_deref() != Some(e));
    let content_changed = post.content.as_ref().is_some_and(|c| *c != prior.content);
    let layout_changed = post
        .layout
        .as_ref()
        .is_some_and(|l| prior.layout.as_ref() != Some(l));
    let fields_changed = post.fields.as_ref().is_some_and(|f| {
        prior.meta.get("fields") != Some(f)
            && !(f.as_object().is_some_and(serde_json::Map::is_empty)
                && prior.meta.get("fields").is_none())
    });
    let slug_changed = post.slug.as_deref().is_some_and(|s| s != prior.slug);
    title_changed
        || excerpt_changed
        || content_changed
        || layout_changed
        || fields_changed
        || slug_changed
}

#[derive(sqlx::FromRow)]
struct LockedPluginPost {
    status: String,
    slug: String,
    path: Option<String>,
    title: String,
    excerpt: Option<String>,
    content: serde_json::Value,
}

/// Committed state of a plugin-owned post immediately before an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPostPrior {
    /// Prior `posts.status`.
    pub status: String,
    /// Prior `posts.slug`.
    pub slug: String,
    /// Prior hierarchical `posts.path`, when set.
    pub path: Option<String>,
    /// Whether this patch changed any field visible in listing blocks or
    /// archive cards (status, title, excerpt, or body when no explicit excerpt
    /// is set).
    pub listing_changed: bool,
}

/// Fields a plugin may update on a post it created.
#[derive(Debug, Clone)]
pub struct PluginPostPatch<'a> {
    /// Post id.
    pub post_id: i64,
    /// Owning plugin id (checked against `plugin_posts.plugin_id`).
    pub plugin_id: i64,
    /// Replacement title, when set.
    pub title: Option<&'a str>,
    /// Replacement block document JSON, when set.
    pub content: Option<&'a serde_json::Value>,
    /// Replacement excerpt, when set.
    pub excerpt: Option<&'a str>,
    /// Replacement status string (`draft` or `published`), when set.
    pub status: Option<&'a str>,
}
