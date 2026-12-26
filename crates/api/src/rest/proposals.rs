//! The review queue for proposed changes to posts, terms and options.
//!
//! A proposal asks for the same rights as the write it stands for: who
//! may not make the change directly may not see, make, accept or reject
//! a proposal of it.

use axum::extract::{Path, Query, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use vyasa_common::AppError;
use vyasa_core::proposal::{ProposalService, Propose, Target, TaskKind};
use vyasa_db::repo::ContentProposalRow;

use crate::error::{ApiError, ApiErrorBody, ApiResult};
use crate::middleware::Principal;
use crate::policy;
use crate::state::AppState;

/// How many proposals a page of the queue reads.
const PAGE: i64 = 50;

/// One proposal.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ProposalResponse {
    /// Proposal id.
    pub id: i64,
    /// `post`, `term` or `option`.
    pub target_kind: String,
    /// Post or term id.
    pub target_id: Option<i64>,
    /// Option key.
    pub target_key: Option<String>,
    /// `writing`, `seo`, `aeo`, `audit`, `docs_sync` or `analytics`.
    pub task_kind: String,
    /// What it changes, in words.
    pub summary: String,
    /// The change.
    pub change: Value,
    /// The target's fingerprint the change was made from.
    pub base: String,
    /// `pending`, `accepted` or `rejected`.
    pub status: String,
    /// Why it was rejected.
    pub reject_reason: Option<String>,
    /// When it was made.
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// When it was accepted or rejected.
    pub decided_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl From<ContentProposalRow> for ProposalResponse {
    fn from(row: ContentProposalRow) -> Self {
        Self {
            id: row.id,
            target_kind: row.target_kind,
            target_id: row.target_id,
            target_key: row.target_key,
            task_kind: row.task_kind,
            summary: row.summary,
            change: row.proposal,
            base: row.proposal_base,
            status: row.status,
            reject_reason: row.reject_reason,
            created_at: row.created_at,
            decided_at: row.decided_at,
        }
    }
}

/// A proposal beside what its target holds now.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ProposalDetail {
    /// The proposal.
    pub proposal: ProposalResponse,
    /// The target's values now; null when the target is gone.
    pub current: Value,
    /// The target changed since the proposal was made: it cannot be
    /// accepted.
    pub moved: bool,
}

/// Body of `POST /api/v1/proposals`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateProposalRequest {
    /// `post`, `term` or `option`.
    pub target_kind: String,
    /// Post or term id.
    #[serde(default, deserialize_with = "crate::flexible_id::option")]
    pub target_id: Option<i64>,
    /// Option key.
    pub target_key: Option<String>,
    /// `writing`, `seo`, `aeo`, `audit`, `docs_sync` or `analytics`.
    pub task_kind: String,
    /// What it changes, in words.
    pub summary: String,
    /// The change.
    pub change: Value,
    /// The `current_base` the change was worked out from; the target as it
    /// is now when absent.
    pub base: Option<String>,
}

/// Body of `POST /api/v1/proposals/{id}/reject`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RejectProposalRequest {
    /// Why.
    pub reason: String,
}

/// Query of `GET /api/v1/proposals`.
#[derive(Debug, Deserialize)]
pub struct ProposalQuery {
    /// `pending` (default), `accepted` or `rejected`.
    pub status: Option<String>,
    /// Only proposals older than this id.
    #[serde(default, deserialize_with = "crate::flexible_id::option")]
    pub before: Option<i64>,
}

/// A page of the queue.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ProposalList {
    /// The proposals the caller may decide.
    pub proposals: Vec<ProposalResponse>,
    /// Pass as `before` for the next page; null at the end.
    pub next: Option<i64>,
}

fn service(state: &AppState) -> ProposalService {
    ProposalService::new(
        state.pool.clone(),
        state.posts.clone(),
        state.terms.clone(),
        state.options_service.clone(),
    )
}

/// The proposal `id` and its target, if the caller may write the target.
async fn for_decision(
    state: &AppState,
    principal: &Principal,
    id: i64,
) -> ApiResult<(ContentProposalRow, Target)> {
    let row = service(state).repo().get(id).await?;
    let target = Target::of(&row)?;
    policy::proposal_target(state, principal, &target).await?;
    Ok((row, target))
}

async fn detail(state: &AppState, row: ContentProposalRow) -> ApiResult<Json<ProposalDetail>> {
    let (current, moved) = match service(state).current(&Target::of(&row)?).await {
        Ok(current) => (current.values, current.base != row.proposal_base),
        Err(AppError::NotFound { .. }) => (Value::Null, true),
        Err(err) => return Err(ApiError(err)),
    };
    Ok(Json(ProposalDetail {
        proposal: row.into(),
        current,
        moved,
    }))
}

/// `GET /api/v1/proposals` — the review queue, newest first.
///
/// # Errors
/// 400 for an unknown status.
#[utoipa::path(
    get, path = "/api/v1/proposals", operation_id = "proposal_list", tag = "proposals",
    security(("session_cookie" = []), ("api_key" = [])),
    params(
        ("status" = Option<String>, Query, description = "pending, accepted or rejected"),
        ("before" = Option<i64>, Query, description = "Only proposals older than this id"),
    ),
    responses(
        (status = 200, description = "A page of proposals", body = ProposalList),
        (status = 400, description = "Unknown status", body = ApiErrorBody),
    )
)]
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ProposalQuery>,
) -> ApiResult<Json<ProposalList>> {
    let status = query.status.as_deref().unwrap_or("pending");
    if !matches!(status, "pending" | "accepted" | "rejected") {
        return Err(ApiError(AppError::validation("unknown proposal status")));
    }
    let rows = service(&state)
        .repo()
        .list(status, query.before, PAGE)
        .await?;
    let next = (rows.len() == usize::try_from(PAGE).unwrap_or(usize::MAX))
        .then(|| rows.last().map(|row| row.id))
        .flatten();
    let mut proposals = Vec::with_capacity(rows.len());
    for row in rows {
        match policy::proposal_target(&state, &principal, &Target::of(&row)?).await {
            Ok(()) => proposals.push(row.into()),
            Err(ApiError(AppError::Forbidden { .. } | AppError::NotFound { .. })) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(Json(ProposalList { proposals, next }))
}

/// `GET /api/v1/proposals/{id}` — a proposal beside its target.
///
/// # Errors
/// 403/404.
#[utoipa::path(
    get, path = "/api/v1/proposals/{id}", operation_id = "proposal_get", tag = "proposals",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Proposal id")),
    responses(
        (status = 200, description = "The proposal", body = ProposalDetail),
        (status = 403, description = "Forbidden", body = ApiErrorBody),
        (status = 404, description = "Not found", body = ApiErrorBody),
    )
)]
pub async fn get(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<ProposalDetail>> {
    let (row, _) = for_decision(&state, &principal, id).await?;
    detail(&state, row).await
}

/// `POST /api/v1/proposals` — propose a change. Writes no content.
///
/// # Errors
/// 403/404 for the target; 400 for a change it cannot take.
#[utoipa::path(
    post, path = "/api/v1/proposals", operation_id = "proposal_create", tag = "proposals",
    security(("session_cookie" = []), ("api_key" = [])),
    request_body = CreateProposalRequest,
    responses(
        (status = 200, description = "The pending proposal", body = ProposalResponse),
        (status = 403, description = "Forbidden", body = ApiErrorBody),
        (status = 404, description = "Target not found", body = ApiErrorBody),
        (status = 400, description = "Invalid change", body = ApiErrorBody),
    )
)]
pub async fn create(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateProposalRequest>,
) -> ApiResult<Json<ProposalResponse>> {
    let target = match (body.target_kind.as_str(), body.target_id, body.target_key) {
        ("post", Some(id), None) => Target::Post(id),
        ("term", Some(id), None) => Target::Term(id),
        ("option", None, Some(key)) => Target::Option(key),
        _ => {
            return Err(ApiError(AppError::validation(
                "give target_id for a post or term, target_key for an option",
            )))
        }
    };
    let task = TaskKind::ALL
        .into_iter()
        .find(|task| task.as_str() == body.task_kind)
        .ok_or_else(|| AppError::validation("unknown task kind"))?;
    policy::proposal_target(&state, &principal, &target).await?;
    let row = service(&state)
        .propose(
            Propose {
                target,
                task,
                summary: body.summary,
                change: body.change,
                base: body.base,
            },
            Some(principal.user().id),
        )
        .await?;
    Ok(Json(row.into()))
}

/// `POST /api/v1/proposals/{id}/accept` — write the change as the caller.
///
/// # Errors
/// 403/404; 409 when the target moved or the proposal was already decided;
/// 400 when the target can no longer take the change.
#[utoipa::path(
    post, path = "/api/v1/proposals/{id}/accept", operation_id = "proposal_accept", tag = "proposals",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Proposal id")),
    responses(
        (status = 200, description = "The accepted proposal", body = ProposalDetail),
        (status = 403, description = "Forbidden", body = ApiErrorBody),
        (status = 404, description = "Not found", body = ApiErrorBody),
        (status = 409, description = "Moved base or already decided", body = ApiErrorBody),
        (status = 400, description = "The target no longer takes this change", body = ApiErrorBody),
    )
)]
pub async fn accept(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<ProposalDetail>> {
    let (row, target) = for_decision(&state, &principal, id).await?;
    let by = principal.user().id;
    let service = service(&state);
    // A demo protects more keys than `propose` refuses.
    if let Target::Option(key) = &target {
        policy::demo_options(&state, [key.as_str()])?;
    }
    if let Target::Post(post_id) = target {
        super::posts::refuse_managed(&state, &[post_id]).await?;
        let before = state.posts.get(post_id).await?;
        if row.task_kind == TaskKind::Seo.as_str() {
            if let Some(content) = row.proposal.get("content") {
                crate::seo_assistant::check_links(&state, &row, &before, content).await?;
            }
        }
        // The row this write committed, not a later read: another save may
        // already have followed it.
        if let Some(after) = service.accept(&row, by).await? {
            crate::post_workflow::after_save(&state, by, Some(&before), &after).await;
        }
    } else {
        service.accept(&row, by).await?;
        if let Target::Option(key) = &target {
            super::options::after_write(&state, &principal, key);
        }
    }
    let row = service.repo().get(id).await?;
    detail(&state, row).await
}

/// `POST /api/v1/proposals/{id}/reject` — keep it, with the reason.
///
/// # Errors
/// 403/404; 409 when already decided; 400 without a reason.
#[utoipa::path(
    post, path = "/api/v1/proposals/{id}/reject", operation_id = "proposal_reject", tag = "proposals",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Proposal id")),
    request_body = RejectProposalRequest,
    responses(
        (status = 200, description = "The rejected proposal", body = ProposalResponse),
        (status = 403, description = "Forbidden", body = ApiErrorBody),
        (status = 404, description = "Not found", body = ApiErrorBody),
        (status = 409, description = "Already decided", body = ApiErrorBody),
        (status = 400, description = "No reason given", body = ApiErrorBody),
    )
)]
pub async fn reject(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
    Json(body): Json<RejectProposalRequest>,
) -> ApiResult<Json<ProposalResponse>> {
    for_decision(&state, &principal, id).await?;
    let row = service(&state)
        .reject(id, &body.reason, principal.user().id)
        .await?;
    Ok(Json(row.into()))
}
