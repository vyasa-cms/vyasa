//! Newsroom assignments and their runs (migration `0069_newsroom_assignments`).
//!
//! The rules live in the newsroom crate; this repository moves rows. Every
//! change goes through [`LockedAssignment`]: it holds the row's lock from the
//! read to the write, so two workers never apply a step to the same state.
//! Dropping it without [`LockedAssignment::commit`] changes nothing.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use vyasa_common::AppError;

/// Advisory lock key that serialises releases, so that two at the same time
/// cannot both take the last place of the day.
const RELEASE_LOCK: i64 = 0x6e65_7773_7265_6c73;

/// Kind of the job that tells a person about a stopped assignment. Payload:
/// `{"assignment_id": …}`.
pub const NOTICE_JOB: &str = "newsroom_notice";

/// Every value of [`AssignmentRow::stop_reason`]. The newsroom crate writes
/// them and the notice worker explains them; both test against this list.
pub const STOP_REASONS: [&str; 5] = ["topic", "fact-check", "cost", "rejected", "agent-failed"];

/// One stored assignment.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct AssignmentRow {
    /// Id.
    pub id: i64,
    /// The topic.
    pub topic: String,
    /// `assigned`, `drafted`, `checked`, `proposed`, `released` or `stopped`.
    pub state: String,
    /// Why it stopped; `None` in every other state.
    pub stop_reason: Option<String>,
    /// The current round, from 1.
    pub round: i32,
    /// Spent on model calls, in millionths of a US dollar.
    pub spent_micros: i64,
    /// The whole assignment, as the newsroom crate wrote it.
    pub doc: Value,
    /// When it was released.
    pub released_at: Option<DateTime<Utc>>,
    /// When it was assigned.
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
}

/// An assignment to store. The columns must repeat what `doc` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignmentWrite {
    /// The topic (1 to 500 characters).
    pub topic: String,
    /// State, as in [`AssignmentRow::state`].
    pub state: &'static str,
    /// Why it stopped, only in state `stopped`.
    pub stop_reason: Option<&'static str>,
    /// The current round, from 1.
    pub round: i32,
    /// Hash of the current draft.
    pub draft_hash: Option<String>,
    /// Hash of the text that passed the fact-check.
    pub checked_hash: Option<String>,
    /// Hash of the released text.
    pub released_hash: Option<String>,
    /// The person who released it.
    pub released_by: Option<i64>,
    /// Spent on model calls, in millionths of a US dollar.
    pub spent_micros: i64,
    /// The whole assignment.
    pub doc: Value,
}

/// One start of an agent for a step.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct RunRow {
    /// `running`, `done` or `failed`.
    pub status: String,
    /// Starts so far.
    pub attempts: i32,
    /// Set aside for this start, in millionths of a US dollar.
    pub reserved_micros: i64,
    /// Seconds since the last start.
    pub age_seconds: i64,
}

/// Repository over `newsroom_assignments` and `newsroom_runs`.
#[derive(Debug, Clone)]
pub struct NewsroomAssignmentsRepo {
    pool: PgPool,
}

impl NewsroomAssignmentsRepo {
    /// Creates a repository over the pool.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Stores a new assignment. With `notify`, a person is told about it in
    /// the same transaction.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn insert(
        &self,
        id: i64,
        new: &AssignmentWrite,
        notify: bool,
    ) -> Result<(), AppError> {
        let failed = |e: sqlx::Error| AppError::db(format!("insert assignment failed: {e}"));
        let mut tx = self.pool.begin().await.map_err(failed)?;
        sqlx::query(
            "INSERT INTO newsroom_assignments
                 (id, topic, state, stop_reason, round, spent_micros, doc)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id)
        .bind(&new.topic)
        .bind(new.state)
        .bind(new.stop_reason)
        .bind(new.round)
        .bind(new.spent_micros)
        .bind(&new.doc)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        if notify {
            queue_notice(&mut tx, id).await?;
        }
        tx.commit().await.map_err(failed)
    }

    /// One assignment, without a lock: for showing it.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn get(&self, id: i64) -> Result<Option<AssignmentRow>, AppError> {
        sqlx::query_as("SELECT * FROM newsroom_assignments WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("read assignment failed: {e}")))
    }

    /// Assignments in one state, last changed first.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn list(&self, state: &str, limit: i64) -> Result<Vec<AssignmentRow>, AppError> {
        sqlx::query_as(
            "SELECT * FROM newsroom_assignments WHERE state = $1
             ORDER BY updated_at DESC, id DESC LIMIT $2",
        )
        .bind(state)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("list assignments failed: {e}")))
    }

    /// Reads one assignment and holds its lock, waiting for another holder.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn lock(&self, id: i64) -> Result<Option<LockedAssignment>, AppError> {
        let failed = |e: sqlx::Error| AppError::db(format!("lock assignment failed: {e}"));
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let row: Option<AssignmentRow> =
            sqlx::query_as("SELECT * FROM newsroom_assignments WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(failed)?;
        Ok(row.map(|row| LockedAssignment { tx, row }))
    }
}

/// An assignment whose row lock this value holds.
#[derive(Debug)]
pub struct LockedAssignment {
    tx: Transaction<'static, Postgres>,
    row: AssignmentRow,
}

impl LockedAssignment {
    /// The assignment as it was when the lock was taken.
    #[must_use]
    pub fn row(&self) -> &AssignmentRow {
        &self.row
    }

    /// How many posts were released today (UTC). Holds back every other
    /// release until this transaction ends, so the number stays true.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn released_today(&mut self) -> Result<i64, AppError> {
        let failed = |e: sqlx::Error| AppError::db(format!("count releases failed: {e}"));
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(RELEASE_LOCK)
            .execute(&mut *self.tx)
            .await
            .map_err(failed)?;
        sqlx::query_scalar(
            "SELECT count(*) FROM newsroom_assignments
             WHERE released_at >= date_trunc('day', clock_timestamp(), 'UTC')",
        )
        .fetch_one(&mut *self.tx)
        .await
        .map_err(failed)
    }

    /// The run of a step in a round, if it was ever started.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn run(&mut self, step: &str, round: i32) -> Result<Option<RunRow>, AppError> {
        sqlx::query_as(
            "SELECT status, attempts, reserved_micros,
                    EXTRACT(EPOCH FROM clock_timestamp() - started_at)::BIGINT AS age_seconds
             FROM newsroom_runs WHERE assignment_id = $1 AND step = $2 AND round = $3",
        )
        .bind(self.row.id)
        .bind(step)
        .bind(round)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(|e| AppError::db(format!("read run failed: {e}")))
    }

    /// Starts a run, or starts a failed one again. Returns which start this
    /// is, or `None` when the run is under way or done.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn start_run(
        &mut self,
        step: &str,
        round: i32,
        reserved_micros: i64,
    ) -> Result<Option<i32>, AppError> {
        sqlx::query_scalar(
            "INSERT INTO newsroom_runs AS r (assignment_id, step, round, reserved_micros)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (assignment_id, step, round) DO UPDATE
                 SET status = 'running', attempts = r.attempts + 1,
                     reserved_micros = EXCLUDED.reserved_micros,
                     started_at = clock_timestamp(), finished_at = NULL
                 WHERE r.status = 'failed'
             RETURNING attempts",
        )
        .bind(self.row.id)
        .bind(step)
        .bind(round)
        .bind(reserved_micros)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(|e| AppError::db(format!("start run failed: {e}")))
    }

    /// Ends the start `attempt` of a run. Returns the amount that was set
    /// aside for it, or `None` when it has already ended.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure.
    pub async fn end_run(
        &mut self,
        step: &str,
        round: i32,
        attempt: i32,
        done: bool,
    ) -> Result<Option<i64>, AppError> {
        sqlx::query_scalar(
            "UPDATE newsroom_runs SET status = $5, finished_at = clock_timestamp()
             WHERE assignment_id = $1 AND step = $2 AND round = $3
               AND attempts = $4 AND status = 'running'
             RETURNING reserved_micros",
        )
        .bind(self.row.id)
        .bind(step)
        .bind(round)
        .bind(attempt)
        .bind(if done { "done" } else { "failed" })
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(|e| AppError::db(format!("end run failed: {e}")))
    }

    /// Stores the assignment with everything done under this lock. With
    /// `notify`, a person is told about it in the same transaction.
    ///
    /// # Errors
    /// [`AppError::Db`] on database failure; nothing is stored then.
    pub async fn commit(mut self, new: &AssignmentWrite, notify: bool) -> Result<(), AppError> {
        let failed = |e: sqlx::Error| AppError::db(format!("store assignment failed: {e}"));
        sqlx::query(
            "UPDATE newsroom_assignments SET
                 topic = $2, state = $3, stop_reason = $4, round = $5, draft_hash = $6,
                 checked_hash = $7, released_hash = $8, released_by = $9, spent_micros = $10,
                 doc = $11, updated_at = clock_timestamp(),
                 released_at = CASE WHEN $3 = 'released'
                                    THEN COALESCE(released_at, clock_timestamp()) END
             WHERE id = $1",
        )
        .bind(self.row.id)
        .bind(&new.topic)
        .bind(new.state)
        .bind(new.stop_reason)
        .bind(new.round)
        .bind(&new.draft_hash)
        .bind(&new.checked_hash)
        .bind(&new.released_hash)
        .bind(new.released_by)
        .bind(new.spent_micros)
        .bind(&new.doc)
        .execute(&mut *self.tx)
        .await
        .map_err(failed)?;
        if notify {
            queue_notice(&mut self.tx, self.row.id).await?;
        }
        self.tx.commit().await.map_err(failed)
    }
}

/// Queues the notice inside the caller's transaction: a stop and its notice
/// are stored together or not at all. Inserted directly because `jobs` sits
/// above this crate.
async fn queue_notice(tx: &mut Transaction<'static, Postgres>, id: i64) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO jobs (id, kind, payload, run_at, status) VALUES ($1, $2, $3, now(), 'queued')",
    )
    .bind(vyasa_common::next_id_i64())
    .bind(NOTICE_JOB)
    .bind(serde_json::json!({ "assignment_id": id }))
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|e| AppError::db(format!("queue newsroom notice failed: {e}")))
}
