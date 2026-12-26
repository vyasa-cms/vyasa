//! Site audits and their findings. This repository writes only
//! `site_audits` and `site_audit_findings`; it also reads the redirects an
//! audit follows.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use vyasa_common::AppError;

const COLUMNS: &str =
    "id, created_at, created_by, status, started_at, finished_at, pages, skipped, error";

/// Audits kept; older ones go when one finishes.
const KEPT: i64 = 10;
/// Findings stored by one statement.
const BATCH: usize = 1000;
/// Minutes after which a started run counts as cut off. The job that runs it
/// ends itself well before this.
const STALE_MINUTES: i32 = 15;
/// Minutes a run may wait in the job queue before it counts as lost.
const LOST_MINUTES: i32 = 60;

/// A row of `site_audits`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct SiteAuditRow {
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
    /// Pages audited.
    pub pages: i32,
    /// Entries left out because they need a password.
    pub skipped: i32,
    /// Why it failed, or what a finished one left out.
    pub error: Option<String>,
}

/// A finding to store.
#[derive(Debug)]
pub struct NewSiteAuditFinding {
    /// The rule.
    pub kind: &'static str,
    /// The page.
    pub post_id: Option<i64>,
    /// The other page of a pair.
    pub other_post_id: Option<i64>,
    /// Child indexes of the block.
    pub block: Value,
    /// What is wrong.
    pub detail: Value,
    /// Fingerprint of the page as read.
    pub read_hash: Option<String>,
}

/// A row of `site_audit_findings`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct SiteAuditFindingRow {
    /// Snowflake id, in the order found.
    pub id: i64,
    /// The rule.
    pub kind: String,
    /// The page.
    pub post_id: Option<i64>,
    /// The other page of a pair.
    pub other_post_id: Option<i64>,
    /// Child indexes of the block.
    pub block: Value,
    /// What is wrong.
    pub detail: Value,
    /// Fingerprint of the page as read.
    pub read_hash: Option<String>,
}

/// Data access for site audits.
#[derive(Clone, Debug)]
pub struct SiteAuditsRepo {
    pool: PgPool,
}

impl SiteAuditsRepo {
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
    pub async fn start(&self, created_by: Option<i64>) -> Result<Option<SiteAuditRow>, AppError> {
        sqlx::query(
            "UPDATE site_audits
             SET status = 'failed', finished_at = now(), error = 'the run was cut off'
             WHERE status = 'running'
               AND (started_at < now() - make_interval(mins => $1)
                    OR (started_at IS NULL AND created_at < now() - make_interval(mins => $2)))",
        )
        .bind(STALE_MINUTES)
        .bind(LOST_MINUTES)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("audit cleanup failed: {err}")))?;
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO site_audits (id, created_by) VALUES ($1, $2)
             ON CONFLICT ((true)) WHERE status = 'running' DO NOTHING
             RETURNING {COLUMNS}"
        )))
        .bind(vyasa_common::next_id_i64())
        .bind(created_by)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("audit insert failed: {err}")))
    }

    /// Every redirect, as `(from_path, to_path)`.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn redirects(&self) -> Result<Vec<(String, String)>, AppError> {
        sqlx::query_as("SELECT from_path, to_path FROM redirects")
            .fetch_all(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("redirect list failed: {err}")))
    }

    /// Takes a running audit up: `false` when it is no longer running or was
    /// taken up before.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn take_up(&self, id: i64) -> Result<bool, AppError> {
        let done = sqlx::query(
            "UPDATE site_audits SET started_at = now()
             WHERE id = $1 AND status = 'running' AND started_at IS NULL",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("audit claim failed: {err}")))?;
        Ok(done.rows_affected() == 1)
    }

    /// Ends a running audit as failed; one that already ended stays.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn fail(&self, id: i64, error: &str) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE site_audits SET status = 'failed', finished_at = now(), error = $2
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(error)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("audit update failed: {err}")))?;
        Ok(())
    }

    /// Ends as failed an audit that was taken up and never ended. For the
    /// queue giving its job a second time, which it does only after the first
    /// worker's lease ran out.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn fail_cut_off(&self, id: i64) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE site_audits
             SET status = 'failed', finished_at = now(), error = 'the run was cut off'
             WHERE id = $1 AND status = 'running' AND started_at IS NOT NULL",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("audit update failed: {err}")))?;
        Ok(())
    }

    /// Cancels a running audit: `false` when it had already ended.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn cancel(&self, id: i64) -> Result<bool, AppError> {
        let done = sqlx::query(
            "UPDATE site_audits SET status = 'cancelled', finished_at = now()
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("audit cancel failed: {err}")))?;
        Ok(done.rows_affected() == 1)
    }

    /// Stores the findings and ends the audit as done, then drops old audits.
    /// Nothing is stored for one that is no longer running.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn finish(
        &self,
        id: i64,
        pages: i32,
        skipped: i32,
        note: Option<&str>,
        findings: &[NewSiteAuditFinding],
    ) -> Result<(), AppError> {
        let failed = |err: sqlx::Error| AppError::db(format!("audit store failed: {err}"));
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let done = sqlx::query(
            "UPDATE site_audits
             SET status = 'done', finished_at = now(), pages = $2, skipped = $3, error = $4
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(pages)
        .bind(skipped)
        .bind(note)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        if done.rows_affected() == 0 {
            return Ok(());
        }
        for chunk in findings.chunks(BATCH) {
            // A page deleted since it was read takes no finding.
            sqlx::query(
                "INSERT INTO site_audit_findings
                     (id, audit_id, kind, post_id, other_post_id, block, detail, read_hash)
                 SELECT f.id, $1, f.kind, f.post_id, f.other_post_id, f.block, f.detail,
                        f.read_hash
                 FROM UNNEST($2::bigint[], $3::text[], $4::bigint[], $5::bigint[],
                             $6::jsonb[], $7::jsonb[], $8::text[])
                     AS f(id, kind, post_id, other_post_id, block, detail, read_hash)
                 WHERE (f.post_id IS NULL
                        OR EXISTS (SELECT 1 FROM posts WHERE id = f.post_id))
                   AND (f.other_post_id IS NULL
                        OR EXISTS (SELECT 1 FROM posts WHERE id = f.other_post_id))",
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
            .bind(chunk.iter().map(|f| f.other_post_id).collect::<Vec<_>>())
            .bind(chunk.iter().map(|f| f.block.clone()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|f| f.detail.clone()).collect::<Vec<_>>())
            .bind(
                chunk
                    .iter()
                    .map(|f| f.read_hash.as_deref())
                    .collect::<Vec<_>>(),
            )
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        }
        sqlx::query(
            "DELETE FROM site_audits
             WHERE id NOT IN (SELECT id FROM site_audits ORDER BY id DESC LIMIT $1)",
        )
        .bind(KEPT)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)
    }

    /// One audit.
    ///
    /// # Errors
    /// [`AppError::NotFound`] when missing.
    pub async fn get(&self, id: i64) -> Result<SiteAuditRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM site_audits WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("audit lookup failed: {err}")))?
        .ok_or_else(|| AppError::not_found("audit", id))
    }

    /// The kept audits, newest first.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list(&self) -> Result<Vec<SiteAuditRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM site_audits ORDER BY id DESC LIMIT $1"
        )))
        .bind(KEPT)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("audit list failed: {err}")))
    }

    /// How many findings an audit has of each kind.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn counts(&self, audit: i64) -> Result<Vec<(String, i64)>, AppError> {
        sqlx::query_as(
            "SELECT kind, count(*) FROM site_audit_findings
             WHERE audit_id = $1 GROUP BY kind ORDER BY kind",
        )
        .bind(audit)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("audit count failed: {err}")))
    }

    /// Findings of an audit with ids above `after`, optionally of one kind or
    /// about one page.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn findings(
        &self,
        audit: i64,
        kind: Option<&str>,
        post: Option<i64>,
        after: Option<i64>,
        limit: i64,
    ) -> Result<Vec<SiteAuditFindingRow>, AppError> {
        sqlx::query_as(
            "SELECT id, kind, post_id, other_post_id, block, detail, read_hash
             FROM site_audit_findings
             WHERE audit_id = $1
               AND ($2::text IS NULL OR kind = $2)
               AND ($3::bigint IS NULL OR post_id = $3 OR other_post_id = $3)
               AND ($4::bigint IS NULL OR id > $4)
             ORDER BY id LIMIT $5",
        )
        .bind(audit)
        .bind(kind)
        .bind(post)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("finding list failed: {err}")))
    }
}
