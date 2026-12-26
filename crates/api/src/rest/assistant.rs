//! Asking the content assistant about a post. Behind
//! `VYASA_CMS_ASSISTANT`: with it off every route here answers `404`.
//!
//! Asking needs the right to edit the post. The answer is a proposal in the
//! review queue; nothing here writes to the post.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

use vyasa_ai::writing::{Span, WritingKind};
use vyasa_common::AppError;
use vyasa_db::content_models::PostRow;
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::AssistantRequestsRepo;

use crate::access_assistant;
use crate::aeo_assistant::{self, AeoInput};
use crate::error::{ApiError, ApiErrorBody, ApiResult};
use crate::middleware::Principal;
use crate::policy;
use crate::seo_assistant::{self, SeoInput};
use crate::state::AppState;
use crate::writing_assistant::{self, WritingInput};

/// What to ask about a post first.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AssistantPostResponse {
    /// Fingerprint of the post as it is now; send it back with a request.
    pub read_hash: String,
    /// What the accessibility check finds in the post as it is now, each with
    /// its `rule`, the `path` of its block (counted from 0), the `link` in
    /// that block, its `subject` and the `media_id` of an image.
    #[schema(value_type = Vec<Object>)]
    pub faults: Vec<serde_json::Value>,
}

/// The shape of [`Span`] in the API description.
#[derive(utoipa::ToSchema)]
#[expect(dead_code, reason = "only described, never built")]
pub struct WritingSpan {
    /// Index of the first top-level block.
    start: usize,
    /// How many blocks.
    len: usize,
}

/// A request for an edit.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WritingAskRequest {
    /// `draft`, `rewrite`, `shorten`, `expand`, `continue` or `fix`.
    #[schema(value_type = String)]
    pub kind: WritingKind,
    /// What you want, in your own words (1 to 2000 characters).
    pub text: String,
    /// The top-level blocks it applies to; length 0 for `draft` and
    /// `continue`.
    #[schema(value_type = WritingSpan)]
    pub span: Span,
    /// The post's fingerprint when you read it.
    pub read_hash: String,
}

/// A request for search repairs.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SeoAskRequest {
    /// The post's fingerprint when you read it.
    pub read_hash: String,
    /// Anything to keep in mind (up to 2000 characters).
    #[serde(default)]
    pub text: Option<String>,
}

/// A request to repair the accessibility faults of a post.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AccessAskRequest {
    /// The post's fingerprint when you read it.
    pub read_hash: String,
}

/// A request for the parts answer engines quote.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AeoAskRequest {
    /// The post's fingerprint when you read it.
    pub read_hash: String,
    /// Anything to keep in mind (up to 2000 characters).
    #[serde(default)]
    pub text: Option<String>,
}

/// The request that was queued.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AssistantQueuedResponse {
    /// Ask for its status with this id.
    pub id: i64,
}

/// Where a request stands.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AssistantRequestResponse {
    /// Request id.
    pub id: i64,
    /// `queued`, `running`, `done` or `failed`.
    pub status: String,
    /// The proposal to review, when the run changed something.
    pub proposal_id: Option<i64>,
    /// Why nothing was proposed, or why the run failed.
    pub note: Option<String>,
    /// What an answer-engine run wrote: `answer`, `questions` and
    /// `entry_text`, each with the numbers of the blocks it comes from
    /// (counted from 1), and `left`, the parts not written and why. Of an
    /// accessibility run: `repairs`, each with its `rule`, its place, `how` it
    /// was repaired and the text `before` and `after`, and `left`, the faults
    /// that stay and `why`.
    #[schema(value_type = Option<Object>)]
    pub result: Option<serde_json::Value>,
}

/// The post, for someone who may ask about it.
async fn askable(state: &AppState, principal: &Principal, id: i64) -> ApiResult<PostRow> {
    if !state.config.cms_assistant {
        return Err(ApiError(AppError::not_found("route", "content assistant")));
    }
    policy::post_for_edit(state, principal, id).await
}

#[utoipa::path(
    get,
    path = "/api/v1/posts/{id}/assistant",
    operation_id = "assistant_post",
    tag = "assistant",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Post id")),
    responses(
        (status = 200, body = AssistantPostResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
    )
)]
/// The fingerprint a request about this post must carry, and the
/// accessibility faults a request could repair.
pub async fn post(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<AssistantPostResponse>> {
    let post = askable(&state, &principal, id).await?;
    Ok(Json(AssistantPostResponse {
        read_hash: post_base(&post),
        faults: access_assistant::faults_of(&post)?,
    }))
}

#[utoipa::path(
    post,
    path = "/api/v1/posts/{id}/assistant/writing",
    tag = "assistant",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Post id")),
    request_body = WritingAskRequest,
    responses(
        (status = 202, body = AssistantQueuedResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 400, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody),
        (status = 422, body = ApiErrorBody),
    )
)]
/// Asks for an edit of part of a post.
pub async fn writing(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
    Json(body): Json<WritingAskRequest>,
) -> ApiResult<(StatusCode, Json<AssistantQueuedResponse>)> {
    let post = askable(&state, &principal, id).await?;
    crate::rest::posts::refuse_managed(&state, &[id]).await?;
    let input = WritingInput {
        kind: body.kind,
        text: body.text,
        span: body.span,
    };
    let id =
        writing_assistant::ask(&state, &post, input, &body.read_hash, principal.user().id).await?;
    Ok((StatusCode::ACCEPTED, Json(AssistantQueuedResponse { id })))
}

#[utoipa::path(
    post,
    path = "/api/v1/posts/{id}/assistant/seo",
    tag = "assistant",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Post id")),
    request_body = SeoAskRequest,
    responses(
        (status = 202, body = AssistantQueuedResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 400, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody),
        (status = 422, body = ApiErrorBody),
    )
)]
/// Asks for search repairs to a post: titles, descriptions and links.
pub async fn seo(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
    Json(body): Json<SeoAskRequest>,
) -> ApiResult<(StatusCode, Json<AssistantQueuedResponse>)> {
    let post = askable(&state, &principal, id).await?;
    crate::rest::posts::refuse_managed(&state, &[id]).await?;
    let input = SeoInput::new(body.text);
    let id = seo_assistant::ask(&state, &post, input, &body.read_hash, principal.user().id).await?;
    Ok((StatusCode::ACCEPTED, Json(AssistantQueuedResponse { id })))
}

#[utoipa::path(
    post,
    path = "/api/v1/posts/{id}/assistant/access",
    tag = "assistant",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Post id")),
    request_body = AccessAskRequest,
    responses(
        (status = 202, body = AssistantQueuedResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 400, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody),
        (status = 422, body = ApiErrorBody),
    )
)]
/// Asks for repairs of the accessibility faults the check finds in a post:
/// image texts, heading levels, table headers and the words of links.
///
/// The run changes nothing. It ends with one proposal for a person to review.
///
/// # Errors
///
/// 400 when the post has no faults or no model is set up, 403 without the
/// right to edit the post, 404 when the assistant is off, and 409 when the
/// post changed or a request about it is running.
pub async fn access(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
    Json(body): Json<AccessAskRequest>,
) -> ApiResult<(StatusCode, Json<AssistantQueuedResponse>)> {
    let post = askable(&state, &principal, id).await?;
    crate::rest::posts::refuse_managed(&state, &[id]).await?;
    let id = access_assistant::ask(&state, &post, &body.read_hash, principal.user().id).await?;
    Ok((StatusCode::ACCEPTED, Json(AssistantQueuedResponse { id })))
}

#[utoipa::path(
    post,
    path = "/api/v1/posts/{id}/assistant/aeo",
    tag = "assistant",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Post id")),
    request_body = AeoAskRequest,
    responses(
        (status = 202, body = AssistantQueuedResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody),
        (status = 422, body = ApiErrorBody),
    )
)]
/// Asks for the missing parts of a post that answer engines quote: a direct
/// answer, questions with answers, and a line for `llms.txt`.
pub async fn aeo(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
    Json(body): Json<AeoAskRequest>,
) -> ApiResult<(StatusCode, Json<AssistantQueuedResponse>)> {
    let post = askable(&state, &principal, id).await?;
    crate::rest::posts::refuse_managed(&state, &[id]).await?;
    let input = AeoInput { text: body.text };
    let id = aeo_assistant::ask(&state, &post, input, &body.read_hash, principal.user().id).await?;
    Ok((StatusCode::ACCEPTED, Json(AssistantQueuedResponse { id })))
}

#[utoipa::path(
    get,
    path = "/api/v1/posts/{id}/assistant/requests/{request_id}",
    tag = "assistant",
    security(("session_cookie" = []), ("api_key" = [])),
    params(
        ("id" = i64, Path, description = "Post id"),
        ("request_id" = i64, Path, description = "Request id"),
    ),
    responses(
        (status = 200, body = AssistantRequestResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
    )
)]
/// Where a request stands.
pub async fn request(
    State(state): State<AppState>,
    principal: Principal,
    Path((id, request_id)): Path<(i64, i64)>,
) -> ApiResult<Json<AssistantRequestResponse>> {
    askable(&state, &principal, id).await?;
    let repo = AssistantRequestsRepo::new(state.pool.clone());
    repo.end_abandoned(id).await?;
    let row = repo.get(request_id).await?;
    if row.post_id != id {
        return Err(ApiError(AppError::not_found(
            "assistant request",
            request_id,
        )));
    }
    Ok(Json(AssistantRequestResponse {
        id: row.id,
        status: row.status,
        proposal_id: row.proposal_id,
        note: row.note,
        result: row.result,
    }))
}
