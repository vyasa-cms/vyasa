//! `GET /api/v1/site-audit` — on-site SEO findings over published content.

use axum::extract::State;
use axum::Json;

use crate::error::{ApiErrorBody, ApiResult};
use crate::site_audit::{self, Report};
use crate::state::AppState;

/// `GET /api/v1/site-audit` — audit the site now.
#[utoipa::path(
    get, path = "/api/v1/site-audit", tag = "seo",
    security(("session_cookie" = [])),
    responses(
        (status = 200, description = "What the audit found", body = Report),
        (status = 403, description = "Forbidden", body = ApiErrorBody),
    )
)]
pub async fn get(State(state): State<AppState>) -> ApiResult<Json<Report>> {
    Ok(Json(site_audit::run(&state).await?))
}
