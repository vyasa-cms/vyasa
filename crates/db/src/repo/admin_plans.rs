//! Stored plans of administrative changes.
//!
//! The row is made when somebody asks. Its job takes it once, so a second
//! delivery does nothing, and ends it with a plan, a question, a refusal,
//! nothing to do, or a failure.
//!
//! A plan is `ready` until its owner accepts it, puts it aside, or an hour
//! passes. Accepting claims the row in one statement, so two accepts at
//! once run it once. Every later write of the run asks for the row to be
//! `running` still, so a run that was marked as stopped cannot go on.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use vyasa_common::AppError;

/// How long a plan can be accepted, in minutes.
pub const READY_MINUTES: i32 = 60;

/// How long a run may be silent before it counts as interrupted, in seconds.
pub const SILENT_SECS: i32 = 120;

/// How long a started request may be without an answer, in minutes. Longer
/// than a run may take.
pub const ANSWER_MINUTES: i32 = 30;

/// How long a request may wait in the queue, in minutes. Other jobs can keep
/// it there for long, and it still runs after that: only a lost one is ended.
pub const QUEUE_MINUTES: i32 = 24 * 60;

/// How long a plan is kept, in days.
pub const KEEP_DAYS: i32 = 30;

/// The columns of [`AdminPlanRow`]. A plan past its time reads as expired
/// before the sweep has reached it.
const COLUMNS: &str = "id, owner_id, request, steps, preview, fingerprints, rights, \
    CASE WHEN status = 'ready' AND expires_at <= now() THEN 'expired' ELSE status END AS status, \
    reason, answer, results, created_at, expires_at";

/// One stored plan.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AdminPlanRow {
    /// Snowflake id.
    pub id: i64,
    /// The only user who can see or accept it.
    pub owner_id: i64,
    /// The request as typed.
    pub request: String,
    /// The steps as asked for.
    pub steps: serde_json::Value,
    /// What the owner was shown.
    pub preview: serde_json::Value,
    /// The state of every named item when it was shown.
    pub fingerprints: serde_json::Value,
    /// What the owner was allowed to do when it was shown.
    pub rights: serde_json::Value,
    /// Before there is a plan: `queued`, `asking`, `question`, `refused`,
    /// `nothing` or `failed`. Then `ready`, `running`, `done`, `stopped`,
    /// `discarded` or `expired`.
    pub status: String,
    /// Why it was refused, failed or stopped.
    pub reason: Option<String>,
    /// The question about the request, with its readings.
    pub answer: Option<serde_json::Value>,
    /// What happened to each item.
    pub results: serde_json::Value,
    /// When it was made.
    pub created_at: DateTime<Utc>,
    /// Until when it can be accepted.
    pub expires_at: DateTime<Utc>,
}

/// The plan that answers a request.
#[derive(Debug, Clone)]
pub struct NewAdminPlan {
    /// The steps as asked for.
    pub steps: serde_json::Value,
    /// What the owner is shown.
    pub preview: serde_json::Value,
    /// The state of every named item.
    pub fingerprints: serde_json::Value,
    /// What the owner is allowed to do.
    pub rights: serde_json::Value,
    /// One entry for each change, none of them tried yet.
    pub results: serde_json::Value,
}

/// How a request ended without a plan.
#[derive(Debug, Clone)]
pub enum AdminPlanEnd<'a> {
    /// It can be read in more than one way: the question and its readings.
    Question(serde_json::Value),
    /// It may not or cannot be done.
    Refused(&'a str),
    /// Everything is already as asked: the steps that would change nothing.
    Nothing(serde_json::Value),
    /// It got no answer.
    Failed(&'a str),
}

/// How many rows a sweep changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Swept {
    /// Runs that had fallen silent.
    pub interrupted: u64,
    /// Requests that got no answer in time.
    pub unanswered: u64,
    /// Plans nobody accepted in time.
    pub expired: u64,
    /// Plans past their keeping time.
    pub deleted: u64,
}

/// Plan repository.
#[derive(Clone, Debug)]
pub struct AdminPlansRepo {
    pool: PgPool,
}

impl AdminPlansRepo {
    /// Wraps a pool.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Stores a request as `queued`.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn ask(&self, owner_id: i64, request: &str) -> Result<i64, AppError> {
        let id = vyasa_common::next_id_i64();
        sqlx::query(
            "INSERT INTO admin_plans
                 (id, owner_id, request, status, steps, preview, fingerprints, rights, expires_at)
             VALUES ($1, $2, $3, 'queued', '[]', '[]', '{}', '[]',
                     now() + make_interval(mins => $4))",
        )
        .bind(id)
        .bind(owner_id)
        .bind(request)
        .bind(READY_MINUTES)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("store admin request: {e}")))?;
        Ok(id)
    }

    /// Takes a queued request for its one run. `None` when it was taken
    /// before, or is not there.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn start(&self, id: i64) -> Result<Option<AdminPlanRow>, AppError> {
        sqlx::query_as::<_, AdminPlanRow>(sqlx::AssertSqlSafe(format!(
            "UPDATE admin_plans SET status = 'asking', progress_at = now()
             WHERE id = $1 AND status = 'queued'
             RETURNING {COLUMNS}"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("start admin request: {e}")))
    }

    /// Answers a request that is being worked on with a plan, which can be
    /// accepted from now on. `None` when the request has ended meanwhile.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn make_ready(
        &self,
        id: i64,
        plan: NewAdminPlan,
    ) -> Result<Option<AdminPlanRow>, AppError> {
        sqlx::query_as::<_, AdminPlanRow>(sqlx::AssertSqlSafe(format!(
            "UPDATE admin_plans
             SET status = 'ready', steps = $2, preview = $3, fingerprints = $4, rights = $5,
                 results = $6, progress_at = NULL, expires_at = now() + make_interval(mins => $7)
             WHERE id = $1 AND status = 'asking'
             RETURNING {COLUMNS}"
        )))
        .bind(id)
        .bind(plan.steps)
        .bind(plan.preview)
        .bind(plan.fingerprints)
        .bind(plan.rights)
        .bind(plan.results)
        .bind(READY_MINUTES)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("store admin plan: {e}")))
    }

    /// Ends a request without a plan. `false` when it had ended before.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn end(&self, id: i64, end: AdminPlanEnd<'_>) -> Result<bool, AppError> {
        let (status, reason, answer, steps) = match end {
            AdminPlanEnd::Question(answer) => ("question", None, Some(answer), None),
            AdminPlanEnd::Refused(reason) => ("refused", Some(reason), None, None),
            AdminPlanEnd::Nothing(steps) => ("nothing", None, None, Some(steps)),
            AdminPlanEnd::Failed(reason) => ("failed", Some(reason), None, None),
        };
        let done = sqlx::query(
            "UPDATE admin_plans
             SET status = $2, reason = $3, answer = $4, steps = COALESCE($5, steps),
                 progress_at = now()
             WHERE id = $1 AND status IN ('queued', 'asking')",
        )
        .bind(id)
        .bind(status)
        .bind(reason)
        .bind(answer)
        .bind(steps)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("end admin request: {e}")))?;
        Ok(done.rows_affected() == 1)
    }

    /// Reads a plan of `owner_id`; `None` when there is none or it is
    /// somebody else's.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn get(&self, id: i64, owner_id: i64) -> Result<Option<AdminPlanRow>, AppError> {
        sqlx::query_as::<_, AdminPlanRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM admin_plans WHERE id = $1 AND owner_id = $2"
        )))
        .bind(id)
        .bind(owner_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("read admin plan: {e}")))
    }

    /// The newest request of `owner_id`, whatever became of it.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn latest(&self, owner_id: i64) -> Result<Option<AdminPlanRow>, AppError> {
        sqlx::query_as::<_, AdminPlanRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM admin_plans WHERE owner_id = $1
             ORDER BY created_at DESC, id DESC LIMIT 1"
        )))
        .bind(owner_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("read latest admin plan: {e}")))
    }

    /// Takes a ready plan for its run. `None` when it is not ready any more,
    /// is past its time, or is somebody else's.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn claim(&self, id: i64, owner_id: i64) -> Result<Option<AdminPlanRow>, AppError> {
        sqlx::query_as::<_, AdminPlanRow>(sqlx::AssertSqlSafe(format!(
            "UPDATE admin_plans SET status = 'running', reason = NULL, progress_at = now()
             WHERE id = $1 AND owner_id = $2 AND status = 'ready' AND expires_at > now()
             RETURNING {COLUMNS}"
        )))
        .bind(id)
        .bind(owner_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("claim admin plan: {e}")))
    }

    /// Gives a claimed plan back before anything ran, with the reason.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn release(&self, id: i64, reason: &str) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE admin_plans SET status = 'ready', reason = $2, progress_at = NULL
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(reason)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("release admin plan: {e}")))?;
        Ok(())
    }

    /// Writes how far a run is. `false` when the plan is not running any
    /// more: the run must then stop.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn progress(&self, id: i64, results: &serde_json::Value) -> Result<bool, AppError> {
        let done = sqlx::query(
            "UPDATE admin_plans SET results = $2, progress_at = now()
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(results)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("write admin plan progress: {e}")))?;
        Ok(done.rows_affected() == 1)
    }

    /// Ends a run: `done` without a reason, `stopped` with one. `false` when
    /// the plan was not running any more.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn finish(
        &self,
        id: i64,
        results: &serde_json::Value,
        stopped: Option<&str>,
    ) -> Result<bool, AppError> {
        let done = sqlx::query(
            "UPDATE admin_plans
             SET status = CASE WHEN $3::text IS NULL THEN 'done' ELSE 'stopped' END,
                 reason = $3, results = $2, progress_at = now()
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(results)
        .bind(stopped)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("finish admin plan: {e}")))?;
        Ok(done.rows_affected() == 1)
    }

    /// Puts a ready plan aside. `false` when it is not ready or not theirs.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn discard(&self, id: i64, owner_id: i64) -> Result<bool, AppError> {
        let done = sqlx::query(
            "UPDATE admin_plans SET status = 'discarded'
             WHERE id = $1 AND owner_id = $2 AND status = 'ready' AND expires_at > now()",
        )
        .bind(id)
        .bind(owner_id)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("discard admin plan: {e}")))?;
        Ok(done.rows_affected() == 1)
    }

    /// Marks silent runs as stopped with `reason`, requests without an answer
    /// as failed with `unanswered`, plans past their time as expired, and
    /// deletes plans past their keeping time. Safe with several servers on one
    /// database: a live run writes its progress, and a request that waits in
    /// the queue has far longer than one that was started.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn sweep(&self, reason: &str, unanswered: &str) -> Result<Swept, AppError> {
        let failed = |e: sqlx::Error| AppError::db(format!("sweep admin plans: {e}"));
        let interrupted = sqlx::query(
            "UPDATE admin_plans SET status = 'stopped', reason = $1
             WHERE status = 'running'
               AND COALESCE(progress_at, created_at) < now() - make_interval(secs => $2)",
        )
        .bind(reason)
        .bind(f64::from(SILENT_SECS))
        .execute(&self.pool)
        .await
        .map_err(failed)?
        .rows_affected();
        let unanswered = sqlx::query(
            "UPDATE admin_plans SET status = 'failed', reason = $1
             WHERE (status = 'asking'
                    AND COALESCE(progress_at, created_at) < now() - make_interval(mins => $2))
                OR (status = 'queued' AND created_at < now() - make_interval(mins => $3))",
        )
        .bind(unanswered)
        .bind(ANSWER_MINUTES)
        .bind(QUEUE_MINUTES)
        .execute(&self.pool)
        .await
        .map_err(failed)?
        .rows_affected();
        let expired = sqlx::query(
            "UPDATE admin_plans SET status = 'expired'
             WHERE status = 'ready' AND expires_at <= now()",
        )
        .execute(&self.pool)
        .await
        .map_err(failed)?
        .rows_affected();
        let deleted = sqlx::query(
            "DELETE FROM admin_plans
             WHERE status <> 'running' AND created_at < now() - make_interval(days => $1)",
        )
        .bind(KEEP_DAYS)
        .execute(&self.pool)
        .await
        .map_err(failed)?
        .rows_affected();
        Ok(Swept {
            interrupted,
            unanswered,
            expired,
            deleted,
        })
    }

    /// The state of the named entries, terms and comments, from one moment:
    /// `{"posts": {id: {…}}, "terms": {id: {…}}, "comments": {id: {…}}}`. An
    /// id that is not there is left out. Two answers are equal only when
    /// nothing a plan depends on has changed.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn fingerprints(
        &self,
        posts: &[i64],
        terms: &[i64],
        comments: &[i64],
    ) -> Result<serde_json::Value, AppError> {
        sqlx::query_scalar(
            "SELECT jsonb_build_object(
                'posts', (
                    SELECT COALESCE(jsonb_object_agg(p.id, jsonb_build_object(
                        'status', p.status::text,
                        'pinned', p.sticky,
                        'scheduled_for', extract(epoch FROM p.scheduled_for)::text,
                        'published_at', extract(epoch FROM p.published_at)::text,
                        'updated_at', extract(epoch FROM p.updated_at)::text,
                        'terms', (
                            SELECT COALESCE(jsonb_agg(r.term_id::text ORDER BY r.term_id), '[]')
                            FROM term_relationships r WHERE r.post_id = p.id
                        )
                    )), '{}')
                    FROM posts p WHERE p.id = ANY($1)
                ),
                'terms', (
                    SELECT COALESCE(jsonb_object_agg(t.id, jsonb_build_object(
                        'name', t.name,
                        'slug', t.slug,
                        'parent', t.parent_id::text,
                        'posts', (
                            SELECT md5(COALESCE(
                                string_agg(r.post_id::text, ',' ORDER BY r.post_id), ''))
                            FROM term_relationships r WHERE r.term_id = t.id
                        ),
                        'children', (
                            SELECT md5(COALESCE(
                                string_agg(c.id::text, ',' ORDER BY c.id), ''))
                            FROM terms c WHERE c.parent_id = t.id
                        )
                    )), '{}')
                    FROM terms t WHERE t.id = ANY($2)
                ),
                'comments', (
                    SELECT COALESCE(jsonb_object_agg(c.id, jsonb_build_object(
                        'status', c.status::text,
                        'text', md5(c.content)
                    )), '{}')
                    FROM comments c WHERE c.id = ANY($3)
                ))",
        )
        .bind(posts)
        .bind(terms)
        .bind(comments)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("read admin plan items: {e}")))
    }
}
