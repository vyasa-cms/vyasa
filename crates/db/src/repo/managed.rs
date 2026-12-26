//! Managed entries: posts a plugin keeps in step with an outside source.

use crate::content_models::{PostStatus, PostType};
use sqlx::PgPool;
use vyasa_common::AppError;

/// One managed entry's bookkeeping row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ManagedRow {
    /// The entry.
    pub post_id: i64,
    /// The owning plugin.
    pub plugin_id: i64,
    /// The plugin's own identity for it.
    pub ext_key: String,
    /// What the plugin last wrote.
    pub source_hash: String,
    /// Where editors go to change it (empty for nowhere).
    pub edit_url: String,
    /// An author took the entry over; the plugin leaves it alone.
    pub detached: bool,
    /// The owning plugin itself moved this entry to the trash via
    /// `delete-entry`. Separate from `source_hash` (which may be empty) and
    /// cleared on any non-plugin status transition or subsequent `put-entry`.
    pub plugin_deleted: bool,
}

/// An entry's managed state with its plugin's name, for the editor.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ManagedInfoRow {
    /// Plugin name.
    pub plugin: String,
    /// The plugin's key for the entry.
    pub ext_key: String,
    /// Where editors go to change it.
    pub edit_url: String,
    /// Whether an author took it over.
    pub detached: bool,
}

/// An entry's managed row combined with its post's status, type, and meta
/// read from a single consistent database snapshot.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ManagedPostSnapshot {
    /// The managed bookkeeping row.
    #[sqlx(flatten)]
    pub managed: ManagedRow,
    /// Current `posts.status`.
    pub post_status: PostStatus,
    /// Current `posts.type`.
    pub post_type: PostType,
    /// Current `posts.meta`.
    pub post_meta: serde_json::Value,
}

const COLUMNS: &str =
    "post_id, plugin_id, ext_key, source_hash, edit_url, detached, plugin_deleted";
const QUALIFIED_COLUMNS: &str =
    "m.post_id, m.plugin_id, m.ext_key, m.source_hash, m.edit_url, m.detached, m.plugin_deleted";

/// Transaction-scoped PostgreSQL advisory lock serialising `put-entry` and
/// `delete-entry` calls for one `(plugin_id, ext_key)` across tasks and nodes.
///
/// Exposed via [`ManagedRepo::lock_key`] for integration tests and admin
/// tooling; runtime plugin operations use [`ManagedRepo::lock_key_in`] on
/// their own transaction.
///
/// The advisory lock is released when [`Self::release`] commits the lock
/// transaction or when the guard is dropped.
pub struct ManagedKeyLock {
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
}

impl ManagedKeyLock {
    /// Releases the advisory lock promptly by closing its transaction.
    pub async fn release(self) {
        let _ = self.tx.commit().await;
    }
}

/// Data access for `managed_entries`.
#[derive(Clone, Debug)]
pub struct ManagedRepo {
    pool: PgPool,
}

impl ManagedRepo {
    /// Creates a repo bound to `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Acquires a transaction-scoped advisory lock for `(plugin_id, key)` on
    /// the caller's transaction `tx`, serialising concurrent `put-entry` and
    /// `delete-entry` calls on the same managed key without consuming a second
    /// pool connection.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn lock_key_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        plugin_id: i64,
        key: &str,
    ) -> Result<(), AppError> {
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('managed_entry:' || $1::text || ':' || $2, 0))",
        )
        .bind(plugin_id)
        .bind(key)
        .execute(&mut **tx)
        .await
        .map_err(|e| AppError::db(format!("managed key lock failed: {e}")))?;
        Ok(())
    }

    /// Acquires a transaction-scoped advisory lock for `(plugin_id, key)` on a
    /// dedicated transaction. Exists for integration tests and admin tooling;
    /// runtime callers performing work on the same pool must use
    /// [`Self::lock_key_in`] so a 1-connection pool never deadlocks.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn lock_key(&self, plugin_id: i64, key: &str) -> Result<ManagedKeyLock, AppError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AppError::db(format!("managed key lock failed: {e}")))?;
        Self::lock_key_in(&mut tx, plugin_id, key).await?;
        Ok(ManagedKeyLock { tx })
    }

    /// The row for a plugin's key, read on an existing transaction.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn find_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        plugin_id: i64,
        key: &str,
    ) -> Result<Option<ManagedRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM managed_entries WHERE plugin_id = $1 AND ext_key = $2"
        )))
        .bind(plugin_id)
        .bind(key)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| AppError::db(format!("managed lookup failed: {e}")))
    }

    /// Locks (`FOR UPDATE`) and reads the row for a plugin's key on an existing
    /// transaction. Callers locking both a post and its managed row must lock
    /// the post first (`PostsRepo::get_for_update_in`) to preserve Admin's
    /// post-then-managed lock order.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn find_for_update_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        plugin_id: i64,
        key: &str,
    ) -> Result<Option<ManagedRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM managed_entries WHERE plugin_id = $1 AND ext_key = $2 FOR UPDATE"
        )))
        .bind(plugin_id)
        .bind(key)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| AppError::db(format!("managed lock failed: {e}")))
    }

    /// The row for a plugin's key.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn find(&self, plugin_id: i64, key: &str) -> Result<Option<ManagedRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM managed_entries WHERE plugin_id = $1 AND ext_key = $2"
        )))
        .bind(plugin_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("managed lookup failed: {e}")))
    }

    /// The row for a plugin's key, joined to its post so callers inspect
    /// `plugin_deleted` and `posts.status` from one consistent snapshot.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn find_with_post(
        &self,
        plugin_id: i64,
        key: &str,
    ) -> Result<Option<ManagedPostSnapshot>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {QUALIFIED_COLUMNS}, p.status AS post_status, p.type AS post_type, p.meta AS post_meta
             FROM managed_entries m JOIN posts p ON p.id = m.post_id
             WHERE m.plugin_id = $1 AND m.ext_key = $2"
        )))
        .bind(plugin_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("managed lookup failed: {e}")))
    }

    /// The managed state of an entry, when it has one.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn for_post(&self, post_id: i64) -> Result<Option<ManagedInfoRow>, AppError> {
        sqlx::query_as(
            "SELECT p.name AS plugin, m.ext_key, m.edit_url, m.detached
             FROM managed_entries m JOIN plugins p ON p.id = m.plugin_id
             WHERE m.post_id = $1",
        )
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("managed lookup failed: {e}")))
    }

    /// Which of `ids` are managed and not detached (read-only in the editor).
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn locked_among(&self, ids: &[i64]) -> Result<Vec<(i64, String, String)>, AppError> {
        sqlx::query_as(
            "SELECT m.post_id, p.name, m.edit_url
             FROM managed_entries m JOIN plugins p ON p.id = m.plugin_id
             WHERE m.post_id = ANY($1) AND NOT m.detached",
        )
        .bind(ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("managed lookup failed: {e}")))
    }

    /// Every entry of `post_type` a plugin manages that has not been detached
    /// by an author or deleted by the plugin via `delete-entry`.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn list(&self, plugin_id: i64, post_type: &str) -> Result<Vec<ManagedRow>, AppError> {
        sqlx::query_as(
            "SELECT m.post_id, m.plugin_id, m.ext_key, m.source_hash, m.edit_url, m.detached, m.plugin_deleted
             FROM managed_entries m JOIN posts p ON p.id = m.post_id
             WHERE m.plugin_id = $1 AND p.type = $2 AND NOT m.detached AND NOT m.plugin_deleted
             ORDER BY m.ext_key",
        )
        .bind(plugin_id)
        .bind(post_type)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("managed list failed: {e}")))
    }

    /// Records (or updates) a plugin's key for an entry on an existing
    /// transaction, clearing `plugin_deleted`.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn upsert_row_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_id: i64,
        plugin_id: i64,
        key: &str,
        source_hash: &str,
        edit_url: &str,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO managed_entries (post_id, plugin_id, ext_key, source_hash, edit_url, plugin_deleted)
             VALUES ($1, $2, $3, $4, $5, FALSE)
             ON CONFLICT (post_id) DO UPDATE
                SET source_hash = $4, edit_url = $5, plugin_deleted = FALSE, updated_at = now()",
        )
        .bind(post_id)
        .bind(plugin_id)
        .bind(key)
        .bind(source_hash)
        .bind(edit_url)
        .execute(&mut **tx)
        .await
        .map_err(|e| AppError::db(format!("managed write failed: {e}")))?;
        Ok(())
    }

    /// Records `plugin_posts` ownership on an existing transaction.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn record_plugin_post_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_id: i64,
        plugin_id: i64,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO plugin_posts (post_id, plugin_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(post_id)
        .bind(plugin_id)
        .execute(&mut **tx)
        .await
        .map_err(|e| AppError::db(format!("plugin post link failed: {e}")))?;
        Ok(())
    }

    /// Records (or updates) a plugin's key for an entry.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn upsert_row(
        &self,
        post_id: i64,
        plugin_id: i64,
        key: &str,
        source_hash: &str,
        edit_url: &str,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO managed_entries (post_id, plugin_id, ext_key, source_hash, edit_url, plugin_deleted)
             VALUES ($1, $2, $3, $4, $5, FALSE)
             ON CONFLICT (post_id) DO UPDATE
                SET source_hash = $4, edit_url = $5, plugin_deleted = FALSE, updated_at = now()",
        )
        .bind(post_id)
        .bind(plugin_id)
        .bind(key)
        .bind(source_hash)
        .bind(edit_url)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("managed write failed: {e}")))?;
        Ok(())
    }

    /// Marks an entry detached (an author took it over) or attached again.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn set_detached(&self, post_id: i64, detached: bool) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE managed_entries SET detached = $2, updated_at = now() WHERE post_id = $1",
        )
        .bind(post_id)
        .bind(detached)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("managed write failed: {e}")))?;
        Ok(())
    }

    /// Records that the owning plugin itself trashed this entry on an existing
    /// transaction (committed atomically with `posts.status = 'trash'`),
    /// leaving `source_hash` intact so an author who later restores and
    /// re-trashes it in Admin gets the hash-guarded trash behaviour back.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn mark_plugin_deleted_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_id: i64,
    ) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE managed_entries m
             SET plugin_deleted = TRUE, updated_at = now()
             FROM posts p
             WHERE m.post_id = $1
               AND p.id = m.post_id
               AND p.status = 'trash'",
        )
        .bind(post_id)
        .execute(&mut **tx)
        .await
        .map_err(|e| AppError::db(format!("managed write failed: {e}")))?;
        Ok(())
    }

    /// Bumps `updated_at` without changing anything else.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn touch(&self, post_id: i64) -> Result<(), AppError> {
        sqlx::query("UPDATE managed_entries SET updated_at = now() WHERE post_id = $1")
            .bind(post_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("managed write failed: {e}")))?;
        Ok(())
    }
}
