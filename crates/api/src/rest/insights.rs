//! The weekly notes on the site's traffic: read them, or ask for one now.
//! Session only: an API key cannot reach them.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Serialize;
use vyasa_common::AppError;
use vyasa_db::repo::insight_notes::InsightNoteRow;

use crate::error::{ApiError, ApiErrorBody, ApiResult};
use crate::middleware::auth::CurrentUser;
use crate::state::AppState;

/// One note.
#[derive(Serialize, utoipa::ToSchema)]
pub struct InsightNote {
    /// Id.
    pub id: String,
    /// When the run started, RFC 3339.
    pub created_at: String,
    /// The last day the note looks at, `YYYY-MM-DD`.
    pub week_end: String,
    /// `running`, `done` or `failed`.
    pub status: String,
    /// What the rules found, once the run is done.
    #[schema(value_type = Option<std::collections::HashMap<String, serde_json::Value>>)]
    pub report: Option<serde_json::Value>,
    /// The note in words, when one was written.
    pub text: Option<String>,
    /// Why a part of the note is missing.
    pub not_done: Option<String>,
}

impl From<InsightNoteRow> for InsightNote {
    fn from(row: InsightNoteRow) -> Self {
        Self {
            id: row.id.to_string(),
            created_at: row.created_at.to_rfc3339(),
            week_end: row.week_end.to_string(),
            status: row.status,
            report: row.findings,
            text: row.text,
            not_done: row.not_done,
        }
    }
}

/// The routes are not there unless the server has the assistant.
fn served(state: &AppState) -> Result<(), ApiError> {
    if state.config.cms_assistant {
        Ok(())
    } else {
        Err(ApiError(AppError::not_found("route", "traffic notes")))
    }
}

/// `GET /api/v1/insights` — the notes kept, the latest week first.
///
/// # Errors
/// 401 without a session; 403 below Editor; 404 when not served.
#[utoipa::path(
    get, path = "/api/v1/insights", operation_id = "insights_list", tag = "analytics",
    security(("session_cookie" = [])),
    responses(
        (status = 200, description = "Notes", body = Vec<InsightNote>),
        (status = 401, description = "Not authenticated", body = ApiErrorBody),
        (status = 404, description = "Not served", body = ApiErrorBody),
    )
)]
pub async fn list(
    State(state): State<AppState>,
    _session: CurrentUser,
) -> ApiResult<Json<Vec<InsightNote>>> {
    served(&state)?;
    let rows = crate::insights::notes(&state).list().await?;
    Ok(Json(rows.into_iter().map(InsightNote::from).collect()))
}

/// `GET /api/v1/insights/{id}` — one note.
///
/// # Errors
/// As the list; 404 for an unknown id.
#[utoipa::path(
    get, path = "/api/v1/insights/{id}", operation_id = "insights_read", tag = "analytics",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "Note id")),
    responses(
        (status = 200, description = "Note", body = InsightNote),
        (status = 404, description = "No such note", body = ApiErrorBody),
    )
)]
pub async fn read(
    State(state): State<AppState>,
    _session: CurrentUser,
    Path(id): Path<i64>,
) -> ApiResult<Json<InsightNote>> {
    served(&state)?;
    let row = crate::insights::notes(&state)
        .get(id)
        .await?
        .ok_or_else(|| AppError::not_found("insight_note", id))?;
    Ok(Json(row.into()))
}

/// `POST /api/v1/insights` — make this week's note now.
///
/// # Errors
/// 400 while the site has the note turned off or the history is too short;
/// 409 while a run is running.
#[utoipa::path(
    post, path = "/api/v1/insights", operation_id = "insights_make", tag = "analytics",
    security(("session_cookie" = [])),
    responses(
        (status = 202, description = "Run queued", body = InsightNote),
        (status = 400, description = "Turned off, or too little history", body = ApiErrorBody),
        (status = 409, description = "A run is running", body = ApiErrorBody),
    )
)]
pub async fn make(
    State(state): State<AppState>,
    _session: CurrentUser,
) -> ApiResult<(StatusCode, Json<InsightNote>)> {
    served(&state)?;
    if !crate::insights::switched_on(&state).await? {
        return Err(AppError::validation("the weekly traffic note is turned off").into());
    }
    let note = crate::insights::start(&state)
        .await?
        .ok_or_else(|| AppError::conflict("a note is being made"))?;
    Ok((StatusCode::ACCEPTED, Json(note.into())))
}
