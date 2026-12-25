//! What an imported entry was converted from: read it while cleaning the
//! entry up, remove it when done.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Serialize;
use vyasa_common::AppError;
use vyasa_db::repo::ImportedSourcesRepo;

use crate::error::{ApiErrorBody, ApiResult};
use crate::middleware::Principal;
use crate::policy;
use crate::state::AppState;

/// The source of an imported entry.
#[derive(Serialize, utoipa::ToSchema)]
pub struct ImportSourceResponse {
    /// The HTML the entry was converted from. It is the old site's markup
    /// as it was, scripts included: show it as text, never as a page.
    pub html: String,
    /// What the converter could not place.
    pub warnings: Vec<String>,
    /// When the entry was imported.
    pub imported_at: DateTime<Utc>,
}

/// `GET /api/v1/posts/{id}/import-source` — what an imported entry was
/// converted from.
///
/// # Errors
///
/// 401/403; 404 when there is no such entry or nothing is kept for it.
#[utoipa::path(
    get, path = "/api/v1/posts/{id}/import-source",
    operation_id = "get_import_source",
    tag = "posts",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Post id")),
    responses(
        (status = 200, description = "The kept source", body = ImportSourceResponse),
        (status = 401, description = "Not authenticated", body = ApiErrorBody),
        (status = 403, description = "Forbidden", body = ApiErrorBody),
        (status = 404, description = "Not found", body = ApiErrorBody),
    )
)]
pub async fn get(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<ImportSourceResponse>> {
    let post = policy::post_for_edit(&state, &principal, id).await?;
    let row = ImportedSourcesRepo::new(state.pool.clone())
        .get(post.id)
        .await?
        .ok_or_else(|| AppError::not_found("import_source", post.id))?;
    Ok(Json(ImportSourceResponse {
        html: row.html,
        warnings: row.warnings.0,
        imported_at: row.imported_at,
    }))
}

/// `DELETE /api/v1/posts/{id}/import-source` — the cleanup is finished:
/// forget what the entry was converted from. The entry is not changed.
///
/// # Errors
///
/// 401/403; 404 when there is no such entry or nothing is kept for it.
#[utoipa::path(
    delete, path = "/api/v1/posts/{id}/import-source",
    operation_id = "delete_import_source",
    tag = "posts",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Post id")),
    responses(
        (status = 204, description = "Removed"),
        (status = 401, description = "Not authenticated", body = ApiErrorBody),
        (status = 403, description = "Forbidden", body = ApiErrorBody),
        (status = 404, description = "Not found", body = ApiErrorBody),
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let post = policy::post_for_edit(&state, &principal, id).await?;
    if !ImportedSourcesRepo::new(state.pool.clone())
        .delete(post.id)
        .await?
    {
        return Err(AppError::not_found("import_source", post.id).into());
    }
    Ok(StatusCode::NO_CONTENT)
}
