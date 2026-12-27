//! What people asked the content assistant to do to posts, and how each
//! request ended.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use vyasa_common::AppError;

const COLUMNS: &str = "id, post_id, task_kind, input, read_hash, status, proposal_id, note,
     result, created_by, created_at, finished_at";

/// Minutes after which a started request counts as abandoned. The job that
/// runs it gives up well before this.
const STALE_MINUTES: i32 = 30;
/// Minutes a request may wait in the job queue, which can be long behind other
/// work, before it counts as lost.
const LOST_MINUTES: i32 = 24 * 60;

/// A row of `assistant_requests`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct AssistantRequestRow {
    /// Snowflake id.
    pub id: i64,
    /// The post asked about.
    pub post_id: i64,
    /// Which assistant task runs it.
    pub task_kind: String,
    /// What was asked, as the task reads it.
    pub input: Value,
    /// Fingerprint of the post the person was looking at.
    pub read_hash: String,
    /// `queued`, `running`, `done` or `failed`.
    pub status: String,
    /// The proposal the run stored, if it changed something.
    pub proposal_id: Option<i64>,
    /// Why nothing was proposed, or why the run failed.
    pub note: Option<String>,
    /// What the run wrote and where each part comes from, for the person who
    /// reviews it. Only tasks that name their sources store it.
    pub result: Option<Value>,
    /// Who asked.
    pub created_by: Option<i64>,
    /// When it was asked.
    pub created_at: DateTime<Utc>,
    /// When the run ended.
    pub finished_at: Option<DateTime<Utc>>,
}

/// A request to store.
#[derive(Debug)]
pub struct NewAssistantRequest<'a> {
    /// The post asked about.
    pub post_id: i64,
    /// Which assistant task runs it.
    pub task_kind: &'a str,
    /// What was asked.
    pub input: &'a Value,
    /// Fingerprint of the post the person was looking at.
    pub read_hash: &'a str,
    /// Who asked.
    pub created_by: Option<i64>,
}

/// Data access for `assistant_requests`.
#[derive(Clone, Debug)]
pub struct AssistantRequestsRepo {
    pool: PgPool,
}

impl AssistantRequestsRepo {
    /// Builds the repo.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Stores a queued request: `None` when the post already has one of this
    /// task that has not ended.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn create(
        &self,
        new: &NewAssistantRequest<'_>,
    ) -> Result<Option<AssistantRequestRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO assistant_requests (id, post_id, task_kind, input, read_hash, created_by)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (post_id, task_kind) WHERE status IN ('queued', 'running') DO NOTHING
             RETURNING {COLUMNS}"
        )))
        .bind(vyasa_common::next_id_i64())
        .bind(new.post_id)
        .bind(new.task_kind)
        .bind(new.input)
        .bind(new.read_hash)
        .bind(new.created_by)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("assistant request insert failed: {err}")))
    }

    /// Whether a request of this task about the post has not ended.
    /// [`Self::create`] is what holds the place; this only spares the work
    /// before it.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn in_flight(&self, post_id: i64, task_kind: &str) -> Result<bool, AppError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM assistant_requests
             WHERE post_id = $1 AND task_kind = $2 AND status IN ('queued', 'running'))",
        )
        .bind(post_id)
        .bind(task_kind)
        .fetch_one(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("assistant request lookup failed: {err}")))
    }

    /// One request.
    ///
    /// # Errors
    /// [`AppError::NotFound`] when missing.
    pub async fn get(&self, id: i64) -> Result<AssistantRequestRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM assistant_requests WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("assistant request lookup failed: {err}")))?
        .ok_or_else(|| AppError::not_found("assistant request", id))
    }

    /// Takes a queued request to run it: `None` when it is not queued, so a
    /// job delivered twice calls the model once.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn start(&self, id: i64) -> Result<Option<AssistantRequestRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "UPDATE assistant_requests SET status = 'running', started_at = now()
             WHERE id = $1 AND status = 'queued'
             RETURNING {COLUMNS}"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("assistant request start failed: {err}")))
    }

    /// Fails the requests of a post that were started too long ago to still
    /// be running, or have waited so long that no job will take them.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn end_abandoned(&self, post_id: i64) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE assistant_requests
             SET status = 'failed', note = 'the run was interrupted; ask again',
                 finished_at = now()
             WHERE post_id = $1
               AND ((status = 'running' AND started_at < now() - make_interval(mins => $2))
                 OR (status = 'queued' AND created_at < now() - make_interval(mins => $3)))",
        )
        .bind(post_id)
        .bind(STALE_MINUTES)
        .bind(LOST_MINUTES)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("assistant request cleanup failed: {err}")))?;
        Ok(())
    }

    /// Ends a run that has not ended: `done` with a proposal or a reason, or
    /// `failed` with what went wrong.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn finish(
        &self,
        id: i64,
        failed: bool,
        proposal_id: Option<i64>,
        note: Option<&str>,
    ) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE assistant_requests
             SET status = CASE WHEN $2 THEN 'failed' ELSE 'done' END,
                 proposal_id = $3, note = $4, finished_at = now()
             WHERE id = $1 AND status IN ('queued', 'running')",
        )
        .bind(id)
        .bind(failed)
        .bind(proposal_id)
        .bind(note)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("assistant request update failed: {err}")))?;
        Ok(())
    }

    /// Replaces what a request was stored with, to record what its run did.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set_input(&self, id: i64, input: &Value) -> Result<(), AppError> {
        sqlx::query("UPDATE assistant_requests SET input = $2 WHERE id = $1")
            .bind(id)
            .bind(input)
            .execute(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("assistant request update failed: {err}")))?;
        Ok(())
    }

    /// Stores what a run wrote, with its sources.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set_result(&self, id: i64, result: &Value) -> Result<(), AppError> {
        sqlx::query("UPDATE assistant_requests SET result = $2 WHERE id = $1")
            .bind(id)
            .bind(result)
            .execute(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("assistant result not stored: {err}")))?;
        Ok(())
    }

    /// The requests of one task about one post.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn for_post(
        &self,
        post_id: i64,
        task_kind: &str,
    ) -> Result<Vec<AssistantRequestRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM assistant_requests WHERE post_id = $1 AND task_kind = $2"
        )))
        .bind(post_id)
        .bind(task_kind)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("assistant request list failed: {err}")))
    }
}
