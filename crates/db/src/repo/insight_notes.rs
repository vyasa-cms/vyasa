//! The weekly notes on the site's own traffic.

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::PgPool;
use vyasa_common::AppError;

const COLUMNS: &str = "id, created_at, week_end, status, findings, text, not_done";

/// Notes kept: half a year of weeks.
const KEPT: i64 = 26;
/// Minutes after which a run that has not ended counts as cut off.
const STALE_MINUTES: i32 = 30;

/// A row of `insight_notes`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct InsightNoteRow {
    /// Snowflake id.
    pub id: i64,
    /// When the run started.
    pub created_at: DateTime<Utc>,
    /// The last day the note looks at.
    pub week_end: NaiveDate,
    /// `running`, `done` or `failed`.
    pub status: String,
    /// What the rules found, once the run is done.
    pub findings: Option<Value>,
    /// The note in words, when one was written.
    pub text: Option<String>,
    /// Why a part of the note is missing.
    pub not_done: Option<String>,
}

/// Data access for `insight_notes`.
#[derive(Clone, Debug)]
pub struct InsightNotesRepo {
    pool: PgPool,
}

impl InsightNotesRepo {
    /// Builds the repo.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Starts the note of the week ending on `week_end`, clearing what an
    /// earlier run of that week stored. `None` while any run is running.
    /// Every run has an id of its own, so a run that was replaced can no
    /// longer read or end the note.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn start(&self, week_end: NaiveDate) -> Result<Option<InsightNoteRow>, AppError> {
        let result = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO insight_notes (id, week_end) VALUES ($1, $2)
             ON CONFLICT (week_end) DO UPDATE SET id = EXCLUDED.id, created_at = now(),
                 status = 'running', findings = NULL, text = NULL, not_done = NULL
             WHERE insight_notes.status <> 'running'
             RETURNING {COLUMNS}"
        )))
        .bind(vyasa_common::next_id_i64())
        .bind(week_end)
        .fetch_optional(&self.pool)
        .await;
        match result {
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Ok(None),
            other => other.map_err(|e| AppError::db(format!("insight note start: {e}"))),
        }
    }

    /// The titles of the posts and pages with these ids.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn titles(&self, ids: &[i64]) -> Result<Vec<(i64, String)>, AppError> {
        sqlx::query_as("SELECT id, title FROM posts WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("insight titles: {e}")))
    }

    /// Ends a running note with what was found, its words and why a part is
    /// missing, and drops the notes older
    /// than the last 26. `false` when the run had already ended.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn finish(
        &self,
        id: i64,
        findings: &Value,
        text: Option<&str>,
        not_done: Option<&str>,
    ) -> Result<bool, AppError> {
        let done = sqlx::query(
            "UPDATE insight_notes SET status = 'done', findings = $2, text = $3, not_done = $4
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(findings)
        .bind(text)
        .bind(not_done)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("insight note finish: {e}")))?;
        self.trim().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Ends a running note as failed. `false` when the run had already ended.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn fail(&self, id: i64, why: &str) -> Result<bool, AppError> {
        let done = sqlx::query(
            "UPDATE insight_notes SET status = 'failed', not_done = $2
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(why)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("insight note fail: {e}")))?;
        self.trim().await?;
        Ok(done.rows_affected() > 0)
    }

    async fn trim(&self) -> Result<(), AppError> {
        sqlx::query(
            "DELETE FROM insight_notes WHERE id IN (
                 SELECT id FROM insight_notes ORDER BY week_end DESC OFFSET $1)",
        )
        .bind(KEPT)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("insight notes trim: {e}")))?;
        Ok(())
    }

    /// Marks failed every running note. For the server's start, before any
    /// job runs: whatever was running then has been cut off.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn end_interrupted(&self) -> Result<u64, AppError> {
        self.end_running_older_than(0).await
    }

    /// Marks failed the runs that a lost job left running.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn end_abandoned(&self) -> Result<u64, AppError> {
        self.end_running_older_than(STALE_MINUTES).await
    }

    async fn end_running_older_than(&self, minutes: i32) -> Result<u64, AppError> {
        Ok(sqlx::query(
            "UPDATE insight_notes SET status = 'failed', not_done = 'the run was cut off'
             WHERE status = 'running' AND created_at <= now() - make_interval(mins => $1)",
        )
        .bind(minutes)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("insight notes abandoned: {e}")))?
        .rows_affected())
    }

    /// Every redirect, as the old address and where it leads.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn redirects(&self) -> Result<Vec<(String, String)>, AppError> {
        sqlx::query_as("SELECT from_path, to_path FROM redirects")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("insight redirects: {e}")))
    }

    /// One note.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn get(&self, id: i64) -> Result<Option<InsightNoteRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM insight_notes WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("insight note: {e}")))
    }

    /// Every note kept, the latest week first.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list(&self) -> Result<Vec<InsightNoteRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM insight_notes ORDER BY week_end DESC"
        )))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("insight notes: {e}")))
    }

    /// The end of the latest week that has a note, whatever became of it.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn newest_week_end(&self) -> Result<Option<NaiveDate>, AppError> {
        sqlx::query_scalar("SELECT max(week_end) FROM insight_notes")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("newest insight note: {e}")))
    }
}
