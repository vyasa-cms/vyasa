//! Changing the site by asking in plain words. Behind `VYASA_CMS_ASSISTANT`:
//! with it off every route here answers `404`.
//!
//! Asking makes a plan and changes nothing. Only the person who asked sees
//! the plan, and only signed in: an API key is refused on every route. To
//! everyone else, administrators included, it does not exist.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use vyasa_common::AppError;
use vyasa_core::admin_plan::{Item, Line, TermRef};

use crate::admin_plan::job;
use crate::admin_plan::run::{self, Entry, View};
use crate::error::{ApiError, ApiErrorBody, ApiResult};
use crate::middleware::rate_limit;
use crate::middleware::Principal;
use crate::state::AppState;

/// A request in plain words.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AdminPlanAskRequest {
    /// What to change, in your own words (1 to 2000 characters).
    pub request: String,
}

/// The request that was queued.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AdminPlanQueuedResponse {
    /// Ask for the plan with this id.
    pub id: String,
}

/// What the person confirms with an accept.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AdminPlanAcceptRequest {
    /// Must be `true` when a line of the preview cannot be undone.
    #[serde(default)]
    pub confirm_permanent: bool,
}

/// One change, as shown before the accept. All texts are plain text written
/// by people: do not show them as HTML.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AdminPlanLine {
    /// `post`, `term` or `comment`.
    pub kind: &'static str,
    /// The item's id. Missing for a term the plan itself creates.
    pub id: Option<String>,
    /// The step of the plan that creates the term, from 1.
    pub new_in_step: Option<usize>,
    /// What people know it by.
    pub title: String,
    /// The part that changes, as it is now.
    pub now: String,
    /// The same part after the plan.
    pub will_be: String,
    /// What else there is to know.
    pub note: Option<String>,
    /// Whether this change is for good.
    pub cannot_be_undone: bool,
}

/// What became of one change.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AdminPlanResult {
    /// The step it belongs to, from 1.
    pub step: usize,
    /// `post`, `term` or `comment`.
    pub kind: &'static str,
    /// The item's id. Missing for a term the plan was to create.
    pub id: Option<String>,
    /// The step of the plan that creates the term, from 1. With `kind` and
    /// `id` it names the line of the preview this belongs to.
    pub new_in_step: Option<usize>,
    /// `waiting`, `changing`, `changed`, `failed`, `not_tried` or `unsure`
    /// (the run was cut off during it, so it may have been made).
    #[schema(value_type = String)]
    pub outcome: run::Outcome,
    /// Why it failed.
    pub error: Option<String>,
}

/// A question asked back instead of a plan.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AdminPlanQuestion {
    /// The question.
    pub question: String,
    /// What the request could mean.
    pub readings: Vec<String>,
}

/// A request and what came of it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AdminPlanResponse {
    /// Its id.
    pub id: String,
    /// The request as typed.
    pub request: String,
    /// `queued` and `asking` while the assistant works on it; then `ready`,
    /// or without a plan `question`, `refused`, `nothing` or `failed`. An
    /// accepted plan is `running`, then `done` or `stopped`. One that was not
    /// accepted ends as `discarded` or `expired`.
    pub status: String,
    /// Why it was refused, failed, or stopped.
    pub reason: Option<String>,
    /// What the assistant asked back.
    pub question: Option<AdminPlanQuestion>,
    /// Every change the plan would make.
    pub preview: Vec<AdminPlanLine>,
    /// Every change by step, `waiting` until accepted, then what became of it.
    /// An item changed in several steps is here once for each.
    pub results: Vec<AdminPlanResult>,
    /// When you asked.
    pub created_at: DateTime<Utc>,
    /// Until when the plan can be accepted.
    pub expires_at: DateTime<Utc>,
}

/// Your newest request.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AdminPlanLatestResponse {
    /// Missing when you never asked for anything.
    pub latest: Option<AdminPlanResponse>,
}

/// Kind, id, and the step that creates it. Ids are strings: they can be
/// larger than the integers a browser holds exactly.
fn item(item: Item) -> (&'static str, Option<String>, Option<usize>) {
    match item {
        Item::Post(id) => ("post", Some(id.to_string()), None),
        Item::Comment(id) => ("comment", Some(id.to_string()), None),
        Item::Term(TermRef::Id(id)) => ("term", Some(id.to_string()), None),
        Item::Term(TermRef::Step(step)) => ("term", None, Some(step)),
    }
}

impl From<Line> for AdminPlanLine {
    fn from(line: Line) -> Self {
        let (kind, id, new_in_step) = item(line.item);
        Self {
            kind,
            id,
            new_in_step,
            title: line.title,
            now: line.now,
            will_be: line.will_be,
            note: line.note,
            cannot_be_undone: line.cannot_be_undone,
        }
    }
}

impl From<Entry> for AdminPlanResult {
    fn from(entry: Entry) -> Self {
        let (kind, id, new_in_step) = item(entry.item);
        Self {
            step: entry.step,
            kind,
            id,
            new_in_step,
            outcome: entry.outcome,
            error: entry.error,
        }
    }
}

impl From<View> for AdminPlanResponse {
    fn from(view: View) -> Self {
        Self {
            id: view.id.to_string(),
            request: view.request,
            status: view.status,
            reason: view.reason,
            question: view.question.map(|asked| AdminPlanQuestion {
                question: asked.question,
                readings: asked.readings,
            }),
            preview: view.preview.into_iter().map(Into::into).collect(),
            results: view.results.into_iter().map(Into::into).collect(),
            created_at: view.created_at,
            expires_at: view.expires_at,
        }
    }
}

fn switched_on(state: &AppState) -> ApiResult<()> {
    if state.config.cms_assistant {
        Ok(())
    } else {
        Err(ApiError(AppError::not_found("route", "site assistant")))
    }
}

/// Ask for a change of the site in plain words.
///
/// Answers `202` at once. The plan, a question or a refusal follows; read it
/// with `GET /api/v1/admin-plans/{id}`. Nothing changes until you accept the
/// plan. At most 10 requests in 10 minutes.
#[utoipa::path(post, path = "/api/v1/admin-plans", tag = "assistant",
    security(("session_cookie" = [])),
    request_body = AdminPlanAskRequest,
    responses(
        (status = 202, body = AdminPlanQueuedResponse),
        (status = 400, body = ApiErrorBody),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 429, body = ApiErrorBody)))]
pub async fn ask(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<AdminPlanAskRequest>,
) -> ApiResult<(StatusCode, Json<AdminPlanQueuedResponse>)> {
    switched_on(&state)?;
    // Before the limit: a refused API key must not use up its owner's requests.
    job::ensure_may_ask(&principal)?;
    let user = principal.user().id.to_string();
    if !state.rate_limiter.check(rate_limit::ADMIN_PLAN, &user) {
        return Err(ApiError(AppError::rate_limited(
            "too many requests to the assistant; try again in a few minutes",
        )));
    }
    let id = job::ask(&state, &principal, &body.request).await?;
    let queued = AdminPlanQueuedResponse { id: id.to_string() };
    Ok((StatusCode::ACCEPTED, Json(queued)))
}

/// Your newest request, to go on with it after leaving the page.
///
/// `404` when the site has the assistant switched off.
#[utoipa::path(get, path = "/api/v1/admin-plans", tag = "assistant",
    security(("session_cookie" = [])),
    responses(
        (status = 200, body = AdminPlanLatestResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody)))]
pub async fn latest(
    State(state): State<AppState>,
    principal: Principal,
) -> ApiResult<Json<AdminPlanLatestResponse>> {
    switched_on(&state)?;
    run::ensure_session(&principal)?;
    let latest = run::latest(&state, &principal).await?.map(Into::into);
    Ok(Json(AdminPlanLatestResponse { latest }))
}

/// Your request: where it stands, its preview, and what became of it.
#[utoipa::path(get, path = "/api/v1/admin-plans/{id}", tag = "assistant",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "The request's id")),
    responses(
        (status = 200, body = AdminPlanResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody)))]
pub async fn get(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<AdminPlanResponse>> {
    switched_on(&state)?;
    run::ensure_session(&principal)?;
    Ok(Json(run::view(&state, &principal, id).await?.into()))
}

/// Accept your plan and make its changes.
///
/// Answers `202` when the run has started. Only a signed-in person can
/// accept, not an API key. A plan with a change that cannot be undone needs
/// `confirm_permanent`.
#[utoipa::path(post, path = "/api/v1/admin-plans/{id}/accept", tag = "assistant",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "The request's id")),
    request_body = AdminPlanAcceptRequest,
    responses(
        (status = 202, body = AdminPlanResponse),
        (status = 400, body = ApiErrorBody),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody)))]
pub async fn accept(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
    Json(body): Json<AdminPlanAcceptRequest>,
) -> ApiResult<(StatusCode, Json<AdminPlanResponse>)> {
    switched_on(&state)?;
    // Before the confirmation: no confirmation helps an API key.
    run::ensure_session(&principal)?;
    // A stored preview never changes, so what is read here is what runs.
    let shown = run::view(&state, &principal, id).await?;
    if !body.confirm_permanent && shown.preview.iter().any(|line| line.cannot_be_undone) {
        return Err(ApiError(AppError::validation(
            "this plan has a change that cannot be undone; confirm it with confirm_permanent",
        )));
    }
    // The run goes on by itself; its progress is in the plan.
    drop(run::accept(&state, &principal, id).await?);
    // Not read again: a short run may have ended by now, and the screen
    // forgets what it loaded only for a run it has seen running.
    let started = run::View {
        status: "running".into(),
        reason: None,
        ..shown
    };
    Ok((StatusCode::ACCEPTED, Json(started.into())))
}

/// Throw your plan away. Nothing was changed, and it cannot be accepted any
/// more.
#[utoipa::path(post, path = "/api/v1/admin-plans/{id}/discard", tag = "assistant",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "The request's id")),
    responses(
        (status = 204, description = "Discarded"),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody)))]
pub async fn discard(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    switched_on(&state)?;
    run::ensure_session(&principal)?;
    run::discard(&state, &principal, id).await?;
    Ok(StatusCode::NO_CONTENT)
}
