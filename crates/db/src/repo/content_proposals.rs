//! Proposed changes to posts, terms and options.
//!
//! This repository writes only `content_proposals`. The accepted change
//! is written by the target's own repository, which calls [`claim`] and
//! checks the base inside the same transaction as the write.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use vyasa_common::AppError;

use crate::content_models::{PostRow, TermRow};

const COLUMNS: &str = "id, target_kind, target_id, target_key, task_kind, summary, proposal,
     proposal_base, status, reject_reason, created_by, decided_by, created_at, decided_at";

/// A row of `content_proposals`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ContentProposalRow {
    /// Snowflake id.
    pub id: i64,
    /// `post`, `term` or `option`.
    pub target_kind: String,
    /// Post or term id.
    pub target_id: Option<i64>,
    /// Option key.
    pub target_key: Option<String>,
    /// Which assistant task made it.
    pub task_kind: String,
    /// What it changes, in words.
    pub summary: String,
    /// The change.
    pub proposal: Value,
    /// Fingerprint of the target the proposal was made from.
    pub proposal_base: String,
    /// `pending`, `accepted` or `rejected`.
    pub status: String,
    /// Why it was rejected.
    pub reject_reason: Option<String>,
    /// Who asked for it.
    pub created_by: Option<i64>,
    /// Who accepted or rejected it.
    pub decided_by: Option<i64>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
    /// When it was decided.
    pub decided_at: Option<DateTime<Utc>>,
}

/// A proposal to store.
#[derive(Debug)]
pub struct NewContentProposal<'a> {
    /// `post`, `term` or `option`.
    pub target_kind: &'a str,
    /// Post or term id.
    pub target_id: Option<i64>,
    /// Option key.
    pub target_key: Option<&'a str>,
    /// Which assistant task made it.
    pub task_kind: &'a str,
    /// What it changes, in words.
    pub summary: &'a str,
    /// The change.
    pub proposal: &'a Value,
    /// Fingerprint of the target.
    pub proposal_base: &'a str,
    /// Who asked for it.
    pub created_by: Option<i64>,
}

/// What an accepting write must prove before it may commit.
#[derive(Clone, Debug)]
pub struct ProposalGuard {
    /// The proposal being accepted.
    pub proposal_id: i64,
    /// Its `proposal_base`.
    pub base: String,
    /// Who accepts.
    pub decided_by: i64,
}

/// The refusal for a target that changed under a proposal.
#[must_use]
pub fn moved_base() -> AppError {
    AppError::conflict("this changed since the proposal was made; reject it and ask for a new one")
}

fn fingerprint(value: &Value) -> String {
    hex::encode(Sha256::digest(value.to_string().as_bytes()))
}

/// Fingerprint of the parts of a post a proposal may overwrite.
#[must_use]
pub fn post_base(post: &PostRow) -> String {
    fingerprint(&json!([
        post.status.as_str(),
        post.title,
        post.slug,
        post.excerpt,
        post.content,
        post.layout,
        post.meta,
    ]))
}

/// Fingerprint of a term.
#[must_use]
pub fn term_base(term: &TermRow) -> String {
    fingerprint(&json!([term.name, term.slug, term.parent_id, term.meta]))
}

/// Fingerprint of an option's stored value; `None` when it is not stored.
#[must_use]
pub fn option_base(value: Option<&Value>) -> String {
    fingerprint(&json!([value.is_some(), value]))
}

/// Marks the pending proposal accepted, in the transaction that writes it.
///
/// # Errors
/// [`AppError::Conflict`] when it was already decided.
pub(crate) async fn claim(tx: &mut PgConnection, guard: &ProposalGuard) -> Result<(), AppError> {
    let claimed = sqlx::query(
        "UPDATE content_proposals
         SET status = 'accepted', decided_by = $2, decided_at = now()
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(guard.proposal_id)
    .bind(guard.decided_by)
    .execute(tx)
    .await
    .map_err(|err| AppError::db(format!("proposal claim failed: {err}")))?;
    if claimed.rows_affected() == 0 {
        return Err(AppError::conflict("this proposal was already decided"));
    }
    Ok(())
}

/// Data access for `content_proposals`.
#[derive(Clone, Debug)]
pub struct ContentProposalsRepo {
    pool: PgPool,
}

impl ContentProposalsRepo {
    /// Builds the repo.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Stores a pending proposal.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn create(
        &self,
        new: &NewContentProposal<'_>,
    ) -> Result<ContentProposalRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO content_proposals
                 (id, target_kind, target_id, target_key, task_kind, summary, proposal,
                  proposal_base, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             RETURNING {COLUMNS}"
        )))
        .bind(vyasa_common::next_id_i64())
        .bind(new.target_kind)
        .bind(new.target_id)
        .bind(new.target_key)
        .bind(new.task_kind)
        .bind(new.summary)
        .bind(new.proposal)
        .bind(new.proposal_base)
        .bind(new.created_by)
        .fetch_one(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("proposal insert failed: {err}")))
    }

    /// One proposal.
    ///
    /// # Errors
    /// [`AppError::NotFound`] when missing.
    pub async fn get(&self, id: i64) -> Result<ContentProposalRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM content_proposals WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("proposal lookup failed: {err}")))?
        .ok_or_else(|| AppError::not_found("proposal", id))
    }

    /// Proposals with `status`, newest first, ids below `before`.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list(
        &self,
        status: &str,
        before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<ContentProposalRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM content_proposals
             WHERE status = $1 AND ($2::bigint IS NULL OR id < $2)
             ORDER BY id DESC LIMIT $3"
        )))
        .bind(status)
        .bind(before)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("proposal list failed: {err}")))
    }

    /// The pending proposal that already holds this change to a post, made
    /// by the same task from the same base.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn pending_for_post(
        &self,
        post: i64,
        task_kind: &str,
        base: &str,
        proposal: &Value,
    ) -> Result<Option<i64>, AppError> {
        sqlx::query_scalar(
            "SELECT id FROM content_proposals
             WHERE status = 'pending' AND target_kind = 'post' AND target_id = $1
               AND task_kind = $2 AND proposal_base = $3 AND proposal = $4
             ORDER BY id DESC LIMIT 1",
        )
        .bind(post)
        .bind(task_kind)
        .bind(base)
        .bind(proposal)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("proposal lookup failed: {err}")))
    }

    /// Rejects a pending proposal, keeping it and the reason.
    ///
    /// # Errors
    /// [`AppError::Conflict`] when it was already decided.
    pub async fn reject(
        &self,
        id: i64,
        reason: &str,
        decided_by: i64,
    ) -> Result<ContentProposalRow, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "UPDATE content_proposals
             SET status = 'rejected', reject_reason = $2, decided_by = $3, decided_at = now()
             WHERE id = $1 AND status = 'pending'
             RETURNING {COLUMNS}"
        )))
        .bind(id)
        .bind(reason)
        .bind(decided_by)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("proposal reject failed: {err}")))?
        .ok_or_else(|| AppError::conflict("this proposal was already decided"))
    }
}

#[cfg(test)]
mod tests {
    use super::option_base;

    #[test]
    fn an_absent_option_differs_from_a_stored_null() {
        assert_ne!(
            option_base(None),
            option_base(Some(&serde_json::Value::Null))
        );
    }
}
