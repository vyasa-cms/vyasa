//! Docs syncs, what they found and the docs versions they last saw. This
//! repository writes only `docs_syncs`, `docs_sync_findings` and
//! `docs_sync_versions`.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use vyasa_common::AppError;

const COLUMNS: &str =
    "id, created_at, created_by, status, started_at, finished_at, changes, entries, error";

/// Runs kept; older ones go when one finishes.
const KEPT: i64 = 10;
/// Drops ended runs beyond the newest `$1`; a running one stays.
const PRUNE: &str = "DELETE FROM docs_syncs
     WHERE status <> 'running'
       AND id NOT IN (SELECT id FROM docs_syncs ORDER BY id DESC LIMIT $1)";
/// Findings stored by one statement.
const BATCH: usize = 1000;
/// Minutes after which a started run counts as cut off. The job that runs it
/// ends itself well before this.
const STALE_MINUTES: i32 = 15;
/// Minutes a run may wait in the job queue before it counts as lost.
const LOST_MINUTES: i32 = 60;

/// A row of `docs_syncs`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct DocsSyncRow {
    /// Snowflake id.
    pub id: i64,
    /// When it was asked for.
    pub created_at: DateTime<Utc>,
    /// Who asked.
    pub created_by: Option<i64>,
    /// `running`, `done`, `failed` or `cancelled`.
    pub status: String,
    /// When a worker took it up.
    pub started_at: Option<DateTime<Utc>>,
    /// When it ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Docs versions found changed.
    pub changes: i32,
    /// Entries read.
    pub entries: i32,
    /// Why it failed.
    pub error: Option<String>,
}

/// A finding to store.
#[derive(Debug)]
pub struct NewDocsSyncFinding {
    /// `moved_link` or `gone_link`.
    pub kind: &'static str,
    /// The entry that holds the link.
    pub post_id: Option<i64>,
    /// The menu item that holds it.
    pub menu_item_id: Option<i64>,
    /// Child indexes of the block.
    pub block: Value,
    /// The address as written.
    pub href: String,
    /// The link's text.
    pub link_text: String,
    /// The new address of a moved page.
    pub target: Option<String>,
    /// Fingerprint of the entry as read.
    pub read_hash: Option<String>,
    /// A person has to see to it.
    pub flag: bool,
}

/// A row of `docs_sync_findings`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct DocsSyncFindingRow {
    /// Snowflake id, in the order found.
    pub id: i64,
    /// `moved_link` or `gone_link`.
    pub kind: String,
    /// The entry that holds the link.
    pub post_id: Option<i64>,
    /// The menu item that holds it.
    pub menu_item_id: Option<i64>,
    /// Child indexes of the block.
    pub block: Value,
    /// The address as written.
    pub href: String,
    /// The link's text.
    pub link_text: String,
    /// The new address of a moved page.
    pub target: Option<String>,
    /// Fingerprint of the entry as read.
    pub read_hash: Option<String>,
    /// A person has to see to it.
    pub flag: bool,
}

/// Data access for docs syncs.
#[derive(Clone, Debug)]
pub struct DocsSyncsRepo {
    pool: PgPool,
}

impl DocsSyncsRepo {
    /// Builds the repo.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Fails runs that were cut off or lost, then stores a new running one:
    /// `None` while another still runs.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn start(&self, created_by: Option<i64>) -> Result<Option<DocsSyncRow>, AppError> {
        sqlx::query(
            "UPDATE docs_syncs
             SET status = 'failed', finished_at = now(), error = 'the run was cut off'
             WHERE status = 'running'
               AND (started_at < now() - make_interval(mins => $1)
                    OR (started_at IS NULL AND created_at < now() - make_interval(mins => $2)))",
        )
        .bind(STALE_MINUTES)
        .bind(LOST_MINUTES)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs sync cleanup failed: {err}")))?;
        self.prune().await?;
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO docs_syncs (id, created_by) VALUES ($1, $2)
             ON CONFLICT ((true)) WHERE status = 'running' DO NOTHING
             RETURNING {COLUMNS}"
        )))
        .bind(vyasa_common::next_id_i64())
        .bind(created_by)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs sync insert failed: {err}")))
    }

    /// Whether a running run has not been taken up yet.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn is_waiting(&self, id: i64) -> Result<bool, AppError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM docs_syncs
             WHERE id = $1 AND status = 'running' AND started_at IS NULL)",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs sync lookup failed: {err}")))
    }

    /// Takes a running run up: `false` when it is no longer running or was
    /// taken up before.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn take_up(&self, id: i64) -> Result<bool, AppError> {
        let done = sqlx::query(
            "UPDATE docs_syncs SET started_at = now()
             WHERE id = $1 AND status = 'running' AND started_at IS NULL",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs sync claim failed: {err}")))?;
        Ok(done.rows_affected() == 1)
    }

    /// Ends a running run as failed; one that already ended stays.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn fail(&self, id: i64, error: &str) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE docs_syncs SET status = 'failed', finished_at = now(), error = $2
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(error)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs sync update failed: {err}")))?;
        self.prune().await
    }

    /// Cancels a running run: `false` when it had already ended.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn cancel(&self, id: i64) -> Result<bool, AppError> {
        let done = sqlx::query(
            "UPDATE docs_syncs SET status = 'cancelled', finished_at = now()
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs sync cancel failed: {err}")))?;
        self.prune().await?;
        Ok(done.rows_affected() == 1)
    }

    /// Drops the ended runs older than the last [`KEPT`] runs.
    async fn prune(&self) -> Result<(), AppError> {
        sqlx::query(PRUNE)
            .bind(KEPT)
            .execute(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("docs sync retention failed: {err}")))?;
        Ok(())
    }

    /// Every docs version as the last good run saw it, as `(base, version)`.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn versions(&self) -> Result<Vec<(String, Value)>, AppError> {
        sqlx::query_as("SELECT base, version FROM docs_sync_versions ORDER BY base")
            .fetch_all(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("docs version list failed: {err}")))
    }

    /// Stores the findings and the versions seen, forgets the `gone` ones, ends the run as done, then
    /// drops old runs. Nothing is stored for one that is no longer running, so
    /// a failed run loses no change.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    #[expect(clippy::too_many_arguments, reason = "one per part of the report")]
    pub async fn finish(
        &self,
        id: i64,
        changes: i32,
        entries: i32,
        findings: &[NewDocsSyncFinding],
        seen: &[(String, Value)],
        gone: &[String],
        note: Option<&str>,
    ) -> Result<(), AppError> {
        let failed = |err: sqlx::Error| AppError::db(format!("docs sync store failed: {err}"));
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let done = sqlx::query(
            "UPDATE docs_syncs
             SET status = 'done', finished_at = now(), changes = $2, entries = $3,
                 error = $4
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(changes)
        .bind(entries)
        .bind(note)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        if done.rows_affected() == 0 {
            return Ok(());
        }
        for chunk in findings.chunks(BATCH) {
            // A link whose entry or menu item is gone takes no finding.
            sqlx::query(
                "INSERT INTO docs_sync_findings
                     (id, sync_id, kind, post_id, menu_item_id, block, href, link_text,
                      target, read_hash, flag)
                 SELECT f.id, $1, f.kind, f.post_id, f.menu_item_id, f.block, f.href,
                        f.link_text, f.target, f.read_hash, f.flag
                 FROM UNNEST($2::bigint[], $3::text[], $4::bigint[], $5::bigint[],
                             $6::jsonb[], $7::text[], $8::text[], $9::text[], $10::text[], $11::boolean[])
                     AS f(id, kind, post_id, menu_item_id, block, href, link_text,
                          target, read_hash, flag)
                 WHERE (f.post_id IS NULL
                        OR EXISTS (SELECT 1 FROM posts WHERE id = f.post_id))
                   AND (f.menu_item_id IS NULL
                        OR EXISTS (SELECT 1 FROM menu_items WHERE id = f.menu_item_id))",
            )
            .bind(id)
            .bind(
                chunk
                    .iter()
                    .map(|_| vyasa_common::next_id_i64())
                    .collect::<Vec<_>>(),
            )
            .bind(chunk.iter().map(|f| f.kind).collect::<Vec<_>>())
            .bind(chunk.iter().map(|f| f.post_id).collect::<Vec<_>>())
            .bind(chunk.iter().map(|f| f.menu_item_id).collect::<Vec<_>>())
            .bind(chunk.iter().map(|f| f.block.clone()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|f| f.href.as_str()).collect::<Vec<_>>())
            .bind(
                chunk
                    .iter()
                    .map(|f| f.link_text.as_str())
                    .collect::<Vec<_>>(),
            )
            .bind(
                chunk
                    .iter()
                    .map(|f| f.target.as_deref())
                    .collect::<Vec<_>>(),
            )
            .bind(
                chunk
                    .iter()
                    .map(|f| f.read_hash.as_deref())
                    .collect::<Vec<_>>(),
            )
            .bind(chunk.iter().map(|f| f.flag).collect::<Vec<_>>())
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        }
        for (base, version) in seen {
            sqlx::query(
                "INSERT INTO docs_sync_versions (base, version) VALUES ($1, $2)
                 ON CONFLICT (base) DO UPDATE SET version = $2, taken_at = now()",
            )
            .bind(base)
            .bind(version)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        }
        sqlx::query("DELETE FROM docs_sync_versions WHERE base = ANY($1)")
            .bind(gone)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        sqlx::query(PRUNE)
            .bind(KEPT)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)
    }

    /// One run.
    ///
    /// # Errors
    /// [`AppError::NotFound`] when missing.
    pub async fn get(&self, id: i64) -> Result<DocsSyncRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM docs_syncs WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs sync lookup failed: {err}")))?
        .ok_or_else(|| AppError::not_found("docs sync", id))
    }

    /// The kept runs, newest first.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list(&self) -> Result<Vec<DocsSyncRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM docs_syncs ORDER BY id DESC LIMIT $1"
        )))
        .bind(KEPT)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs sync list failed: {err}")))
    }

    /// How many findings a run has of each kind.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn counts(&self, sync: i64) -> Result<Vec<(String, i64)>, AppError> {
        sqlx::query_as(
            "SELECT kind, count(*) FROM docs_sync_findings
             WHERE sync_id = $1 GROUP BY kind ORDER BY kind",
        )
        .bind(sync)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs sync count failed: {err}")))
    }

    /// Findings of a run with ids above `after`, optionally of one kind or
    /// about one entry.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn findings(
        &self,
        sync: i64,
        kind: Option<&str>,
        post: Option<i64>,
        after: Option<i64>,
        limit: i64,
    ) -> Result<Vec<DocsSyncFindingRow>, AppError> {
        sqlx::query_as(
            "SELECT id, kind, post_id, menu_item_id, block, href, link_text, target, read_hash,
                    flag
             FROM docs_sync_findings
             WHERE sync_id = $1
               AND ($2::text IS NULL OR kind = $2)
               AND ($3::bigint IS NULL OR post_id = $3)
               AND ($4::bigint IS NULL OR id > $4)
             ORDER BY id LIMIT $5",
        )
        .bind(sync)
        .bind(kind)
        .bind(post)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("docs finding list failed: {err}")))
    }
}
