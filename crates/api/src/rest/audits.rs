//! Site audits. Behind `VYASA_CMS_ASSISTANT`: with it off every route here
//! answers `404`.
//!
//! An audit reads every page a signed-out reader can open and reports what
//! is wrong. It changes nothing. A report covers every author's pages, so
//! it needs `edit_others_posts` and a signed-in person, not an API key.

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use vyasa_ai::audit::rules::Detail;
use vyasa_common::AppError;
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::{PostsRepo, SiteAuditRow, SiteAuditsRepo};

use crate::error::{ApiError, ApiErrorBody, ApiResult};
use crate::middleware::CurrentUser;
use crate::state::AppState;

/// Findings per page unless asked for fewer or more.
const PAGE: i64 = 100;
/// Most findings per page.
const MOST: i64 = 500;

/// The audit that was queued.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SiteAuditQueuedResponse {
    /// Ask for the report with this id.
    pub id: String,
}

/// One audit.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SiteAuditSummary {
    /// Its id.
    pub id: String,
    /// `running`, `done`, `failed` or `cancelled`.
    pub status: String,
    /// When it was asked for.
    pub created_at: DateTime<Utc>,
    /// When it ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Pages audited.
    pub pages: i32,
    /// Entries left out: behind a password, or with content that cannot be read.
    pub skipped: i32,
    /// Why it failed, or what a finished one did not check.
    pub note: Option<String>,
}

impl From<SiteAuditRow> for SiteAuditSummary {
    fn from(row: SiteAuditRow) -> Self {
        Self {
            id: row.id.to_string(),
            status: row.status,
            created_at: row.created_at,
            finished_at: row.finished_at,
            pages: row.pages,
            skipped: row.skipped,
            note: row.error,
        }
    }
}

/// An audit with what it found.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SiteAuditResponse {
    /// The audit.
    #[serde(flatten)]
    pub audit: SiteAuditSummary,
    /// Findings per kind.
    pub counts: BTreeMap<String, i64>,
    /// Published entries with a broken link to another site, from the
    /// nightly link check. The audit itself does not follow such links.
    pub posts_with_broken_outbound_links: i64,
    /// What the report does not cover for this site.
    pub limits: Vec<String>,
}

/// One thing that is wrong.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SiteAuditFinding {
    /// Its id.
    pub id: String,
    /// The rule: `broken_link`, `orphan`, `missing_alt`,
    /// `skipped_heading`, `table_without_header`, `vague_link`, `contrast`
    /// or `duplicate`.
    pub kind: String,
    /// The page. Missing for a finding about the theme.
    pub post_id: Option<String>,
    /// The other page of a duplicate pair.
    pub other_post_id: Option<String>,
    /// Where the block is: its index, then the index inside it, and so on.
    #[schema(value_type = Vec<usize>)]
    pub block: Value,
    /// What is wrong. Texts in it are plain text written by people: do not
    /// show them as HTML.
    #[schema(value_type = std::collections::HashMap<String, Value>)]
    pub detail: Value,
    /// The page changed or went away since the audit read it.
    pub stale: bool,
}

/// Findings, in the order found.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SiteAuditFindingsResponse {
    /// This page of findings.
    pub findings: Vec<SiteAuditFinding>,
    /// Pass as `after` for the next page. Missing on the last one.
    pub next: Option<String>,
}

/// Which findings to show.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
pub struct SiteAuditFindingsQuery {
    /// Only this rule.
    pub kind: Option<String>,
    /// Only this page.
    #[param(value_type = Option<String>)]
    pub post_id: Option<i64>,
    /// Findings after this id.
    #[param(value_type = Option<String>)]
    pub after: Option<i64>,
    /// How many, at most 500 (100 if not given).
    pub limit: Option<i64>,
}

fn repo(state: &AppState) -> ApiResult<SiteAuditsRepo> {
    if state.config.cms_assistant {
        Ok(SiteAuditsRepo::new(state.pool.clone()))
    } else {
        Err(ApiError(AppError::not_found("route", "site assistant")))
    }
}

/// Start an audit of the whole site.
///
/// Answers `202` at once; read the report with `GET /api/v1/audits/{id}`.
/// One audit runs at a time.
#[utoipa::path(post, path = "/api/v1/audits", tag = "assistant",
    security(("session_cookie" = [])),
    responses(
        (status = 202, body = SiteAuditQueuedResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody)))]
pub async fn start(
    State(state): State<AppState>,
    current: CurrentUser,
) -> ApiResult<(StatusCode, Json<SiteAuditQueuedResponse>)> {
    let repo = repo(&state)?;
    let Some(row) = repo.start(Some(current.user.id)).await? else {
        return Err(ApiError(AppError::conflict("an audit is already running")));
    };
    let payload = json!({ "audit_id": row.id });
    let kind = crate::site_audit::JOB_KIND;
    if let Err(err) = vyasa_jobs::queue::enqueue(&state.pool, kind, payload, None).await {
        repo.fail(row.id, "the audit could not be queued").await?;
        return Err(ApiError(err));
    }
    state.publisher_notify.notify_one();
    let queued = SiteAuditQueuedResponse {
        id: row.id.to_string(),
    };
    Ok((StatusCode::ACCEPTED, Json(queued)))
}

/// The last audits, newest first.
#[utoipa::path(get, path = "/api/v1/audits", tag = "assistant",
    operation_id = "site_audit_list",
    security(("session_cookie" = [])),
    responses(
        (status = 200, body = Vec<SiteAuditSummary>),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody)))]
pub async fn list(
    State(state): State<AppState>,
    _current: CurrentUser,
) -> ApiResult<Json<Vec<SiteAuditSummary>>> {
    let rows = repo(&state)?.list().await?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

/// One audit and how many findings it has of each kind.
#[utoipa::path(get, path = "/api/v1/audits/{id}", tag = "assistant",
    operation_id = "site_audit_get",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "The audit's id")),
    responses(
        (status = 200, body = SiteAuditResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody)))]
pub async fn get(
    State(state): State<AppState>,
    _current: CurrentUser,
    Path(id): Path<i64>,
) -> ApiResult<Json<SiteAuditResponse>> {
    let repo = repo(&state)?;
    let row = repo.get(id).await?;
    let mut limits = Vec::new();
    let language = state.options.get("site_language").await.ok();
    let language = language.as_ref().and_then(Value::as_str).unwrap_or("en");
    if !language.starts_with("en") {
        limits.push("Vague link texts are only recognized in English.".to_owned());
    }
    Ok(Json(SiteAuditResponse {
        counts: repo.counts(id).await?.into_iter().collect(),
        posts_with_broken_outbound_links: crate::seo::posts_with_broken_links(&state.pool).await?,
        limits,
        audit: row.into(),
    }))
}

/// What an audit found.
#[utoipa::path(get, path = "/api/v1/audits/{id}/findings", tag = "assistant",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "The audit's id"), SiteAuditFindingsQuery),
    responses(
        (status = 200, body = SiteAuditFindingsResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody)))]
pub async fn findings(
    State(state): State<AppState>,
    _current: CurrentUser,
    Path(id): Path<i64>,
    Query(query): Query<SiteAuditFindingsQuery>,
) -> ApiResult<Json<SiteAuditFindingsResponse>> {
    let repo = repo(&state)?;
    let audit = repo.get(id).await?;
    if let Some(kind) = query.kind.as_deref() {
        if !Detail::KINDS.contains(&kind) {
            return Err(AppError::validation(format!("no rule is called {kind}")).into());
        }
    }
    let limit = query.limit.unwrap_or(PAGE).clamp(1, MOST);
    let rows = repo
        .findings(id, query.kind.as_deref(), query.post_id, query.after, limit)
        .await?;
    let full = i64::try_from(rows.len()).is_ok_and(|len| len == limit);
    let next = rows.last().filter(|_| full).map(|row| row.id.to_string());
    // When the audit began reading; nothing is found before that.
    let read_from = audit.started_at.unwrap_or(audit.created_at);
    // The pages named here, as they are now.
    let named: Vec<i64> = rows
        .iter()
        .flat_map(|row| [row.post_id, row.other_post_id])
        .flatten()
        .collect();
    let now: HashMap<i64, _> = PostsRepo::new(state.pool.clone())
        .get_many(&named)
        .await?
        .into_iter()
        .map(|found| (found.id, (post_base(&found), found.updated_at)))
        .collect();
    let mut findings = Vec::with_capacity(rows.len());
    for row in rows {
        let changed = row
            .post_id
            .is_some_and(|post| now.get(&post).map(|(hash, _)| hash) != row.read_hash.as_ref());
        // The other page of a pair has no fingerprint: its edit time does.
        let outdated = changed
            || row.other_post_id.is_some_and(|other| {
                now.get(&other)
                    .is_none_or(|(_, updated)| *updated > read_from)
            });
        findings.push(SiteAuditFinding {
            id: row.id.to_string(),
            kind: row.kind,
            post_id: row.post_id.map(|id| id.to_string()),
            other_post_id: row.other_post_id.map(|id| id.to_string()),
            block: row.block,
            detail: row.detail,
            stale: outdated,
        });
    }
    Ok(Json(SiteAuditFindingsResponse { findings, next }))
}

/// Stop a running audit. It keeps no findings.
#[utoipa::path(post, path = "/api/v1/audits/{id}/cancel", tag = "assistant",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "The audit's id")),
    responses(
        (status = 204, description = "Cancelled"),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody)))]
pub async fn cancel(
    State(state): State<AppState>,
    _current: CurrentUser,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let repo = repo(&state)?;
    repo.get(id).await?;
    if repo.cancel(id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(AppError::conflict("the audit is not running")))
    }
}
