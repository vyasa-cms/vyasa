//! Postgres-backed WordPress source: a copy of the WordPress MySQL database
//! loaded into Postgres with pgloader's defaults (table prefix `wp_`,
//! identifiers lower-cased, `bigint unsigned` ids as `numeric`, zero dates
//! as NULL).
//!
//! Every query names its columns unquoted (so `ID` reads pgloader's `id`),
//! casts ids to `bigint` and aliases each column to the name its row mapper
//! reads. Opens its own connection pool with a read-only UTC session;
//! nothing in this module ever writes to the source.

use std::collections::HashMap;

use vyasa_common::AppError;

use super::addresses::{wp_addresses, Entry};
use super::wp::{WpComment, WpPost, WpSource, WpTerm, WpUser};

/// A read-only pool over the WP schema.
#[derive(Clone)]
pub struct PgWpSource {
    pool: sqlx::PgPool,
}

impl std::fmt::Debug for PgWpSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PgWpSource")
    }
}

impl PgWpSource {
    /// Connects read-only.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] when the connection fails.
    pub async fn connect(url: &str) -> Result<Self, AppError> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _meta| {
                Box::pin(async move {
                    sqlx::query("SET default_transaction_read_only = on")
                        .execute(&mut *conn)
                        .await?;
                    // `*_gmt` columns are UTC wall times; read them as such
                    // whether the copy holds them as timestamp or timestamptz.
                    sqlx::query("SET TIME ZONE 'UTC'")
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(url)
            .await
            .map_err(|e| AppError::db(format!("wp source connect: {e}")))?;
        Ok(Self { pool })
    }

    async fn rows<T>(&self, sql: &'static str) -> Result<Vec<T>, AppError>
    where
        T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
    {
        sqlx::query_as::<_, T>(sql)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("wp source query failed: {e}")))
    }
}

type Utc = chrono::DateTime<chrono::Utc>;

#[derive(sqlx::FromRow)]
struct WpUserRow {
    id: i64,
    login: String,
    email: String,
    display_name: String,
}

#[derive(sqlx::FromRow)]
struct WpTermRow {
    id: i64,
    taxonomy: String,
    name: String,
    slug: String,
}

#[derive(sqlx::FromRow)]
struct WpPostRow {
    id: i64,
    post_type: String,
    status: String,
    slug: Option<String>,
    title: Option<String>,
    content: Option<String>,
    excerpt: Option<String>,
    author_id: i64,
    published_at: Option<Utc>,
}

#[derive(sqlx::FromRow)]
struct WpRelationRow {
    post_id: i64,
    term_id: i64,
}

#[derive(sqlx::FromRow)]
struct WpCommentRow {
    id: i64,
    post_id: i64,
    parent_id: i64,
    author_name: Option<String>,
    author_email: Option<String>,
    content: Option<String>,
    created_at: Option<Utc>,
}

#[derive(sqlx::FromRow)]
struct WpAttachmentRow {
    id: i64,
    path: Option<String>,
}

const USERS_SQL: &str = "SELECT ID::bigint AS id, user_login AS login, user_email AS email, \
                display_name AS display_name
         FROM wp_users ORDER BY ID";

const POSTS_SQL: &str = "SELECT ID::bigint AS id, post_type AS post_type, post_status AS status, \
                post_name AS slug, post_title AS title, post_content AS content, \
                post_excerpt AS excerpt, post_author::bigint AS author_id, \
                (post_date_gmt::timestamp AT TIME ZONE 'UTC') AS published_at
         FROM wp_posts
         WHERE post_type IN ('post', 'page')
           AND post_status NOT IN ('trash', 'auto-draft', 'inherit')
         ORDER BY ID";

const RELATIONS_SQL: &str = "SELECT r.object_id::bigint AS post_id, \
                r.term_taxonomy_id::bigint AS term_id
         FROM wp_term_relationships r
         JOIN wp_term_taxonomy tt ON tt.term_taxonomy_id = r.term_taxonomy_id
         WHERE tt.taxonomy IN ('category', 'post_tag')
         ORDER BY r.object_id, r.term_order, r.term_taxonomy_id";

const TERMS_SQL: &str = "SELECT tt.term_taxonomy_id::bigint AS id, tt.taxonomy AS taxonomy, \
                t.name AS name, t.slug AS slug
         FROM wp_terms t JOIN wp_term_taxonomy tt ON tt.term_id = t.term_id
         WHERE tt.taxonomy IN ('category', 'post_tag')
         ORDER BY tt.term_taxonomy_id";

// Only approved comments: Vyasa imports every comment as approved, so a
// pending one ('0') would be published by the import.
const COMMENTS_SQL: &str = "SELECT comment_ID::bigint AS id, comment_post_ID::bigint AS post_id, \
                comment_parent::bigint AS parent_id, comment_author AS author_name, \
                comment_author_email AS author_email, comment_content AS content, \
                (comment_date_gmt::timestamp AT TIME ZONE 'UTC') AS created_at
         FROM wp_comments
         WHERE comment_approved = '1' \
           AND COALESCE(comment_type, '') NOT IN ('pingback', 'trackback')
         ORDER BY comment_ID";

const ATTACHMENTS_SQL: &str = "SELECT p.ID::bigint AS id, pm.meta_value AS path
         FROM wp_posts p
         JOIN wp_postmeta pm ON pm.post_id = p.ID AND pm.meta_key = '_wp_attached_file'
         WHERE p.post_type = 'attachment' AND p.post_status <> 'trash'
         ORDER BY p.ID";

const OPTIONS_SQL: &str = "SELECT option_name, option_value
         FROM wp_options WHERE option_name IN ('home', 'permalink_structure')";

const ENTRIES_SQL: &str = "SELECT ID::bigint AS id, post_type, post_status AS status, \
                COALESCE(post_name, '') AS slug, \
                COALESCE(post_parent, 0)::bigint AS parent, \
                post_date::timestamp AS local_date
         FROM wp_posts
         WHERE post_type NOT IN ('revision', 'attachment', 'nav_menu_item')";

impl WpSource for PgWpSource {
    async fn users(&self) -> Result<Vec<WpUser>, AppError> {
        let rows = self.rows::<WpUserRow>(USERS_SQL).await?;
        Ok(rows
            .into_iter()
            .map(|r| WpUser {
                id: r.id,
                login: r.login,
                email: r.email,
                display_name: r.display_name,
            })
            .collect())
    }

    async fn posts(&self) -> Result<Vec<WpPost>, AppError> {
        let rows = self.rows::<WpPostRow>(POSTS_SQL).await?;
        let mut terms: HashMap<i64, Vec<i64>> = HashMap::new();
        for rel in self.rows::<WpRelationRow>(RELATIONS_SQL).await? {
            terms.entry(rel.post_id).or_default().push(rel.term_id);
        }
        Ok(rows
            .into_iter()
            .map(|r| WpPost {
                id: r.id,
                post_type: r.post_type,
                status: r.status,
                slug: r
                    .slug
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("wp-{}", r.id)),
                title: r
                    .title
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Untitled {}", r.id)),
                content_html: r.content.unwrap_or_default(),
                excerpt: r.excerpt.unwrap_or_default(),
                author_id: r.author_id,
                meta: Vec::new(),
                term_ids: terms.remove(&r.id).unwrap_or_default(),
                published_at: r.published_at,
            })
            .collect())
    }

    async fn terms(&self) -> Result<Vec<WpTerm>, AppError> {
        let rows = self.rows::<WpTermRow>(TERMS_SQL).await?;
        Ok(rows
            .into_iter()
            .map(|r| WpTerm {
                id: r.id,
                taxonomy: r.taxonomy,
                name: r.name,
                slug: r.slug,
            })
            .collect())
    }

    async fn comments(&self) -> Result<Vec<WpComment>, AppError> {
        let rows = self.rows::<WpCommentRow>(COMMENTS_SQL).await?;
        Ok(rows
            .into_iter()
            .map(|r| WpComment {
                id: r.id,
                post_id: r.post_id,
                parent_id: (r.parent_id > 0).then_some(r.parent_id),
                author_name: r.author_name.unwrap_or_default(),
                author_email: r.author_email.unwrap_or_default(),
                content_html: r.content.unwrap_or_default(),
                created_at: r.created_at,
            })
            .collect())
    }

    async fn attachments(&self) -> Result<Vec<(i64, String, String)>, AppError> {
        let rows = self.rows::<WpAttachmentRow>(ATTACHMENTS_SQL).await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let path = r.path.filter(|p| !p.is_empty())?;
                let name = path.rsplit('/').next().unwrap_or("file").to_owned();
                Some((r.id, name, path))
            })
            .collect())
    }

    async fn addresses(&self) -> Result<Vec<(i64, Vec<String>)>, AppError> {
        // A copy of the content tables alone has no settings to work from.
        let present: bool = sqlx::query_scalar("SELECT to_regclass('wp_options') IS NOT NULL")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("wp source query failed: {e}")))?;
        if !present {
            return Ok(Vec::new());
        }
        let options: HashMap<String, String> = sqlx::query_as(OPTIONS_SQL)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("wp source query failed: {e}")))?
            .into_iter()
            .collect();
        let option = |name: &str| options.get(name).map_or("", String::as_str);
        Ok(wp_addresses(
            option("home"),
            option("permalink_structure"),
            &self.rows::<Entry>(ENTRIES_SQL).await?,
        ))
    }
}
