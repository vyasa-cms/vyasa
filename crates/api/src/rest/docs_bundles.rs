//! `POST /api/v1/docs/bundles`: import a versioned docs bundle from its release URL (docs bundles stage 2b), and
//! `POST /api/v1/docs/bundles/{bundle_id}/preview-token`: a short-lived token for its preview, and
//! `POST /api/v1/docs/bundles/{bundle_id}/check`: the check that lets a channel serve it ([`crate::docs_check`]).
//!
//! The same import as `vyasa docs import` ([`crate::docs_import::import_url`]): the URL must be below a configured
//! release prefix, the archive must hash to the given sha256, and the bundle is stored and recorded as `uploaded`.
//! A bundle left `uploaded` is then verified in the background ([`crate::docs_verify`]). It takes the `publish_docs`
//! capability, which only administrators hold by default and which an API key can carry for a deploy step. The route answers 404 while docs bundles are off (`VYASA_DOCS_BUNDLES`).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use vyasa_common::AppError;

use crate::error::{ApiErrorBody, ApiResult};
use crate::state::AppState;

/// What to import.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ImportRequest {
    /// The release asset URL of the bundle's `.tar.zst`, below a `VYASA_DOCS_RELEASE_PREFIXES` prefix.
    pub url: String,
    /// The archive's expected sha256, 64 hex digits.
    pub sha256: String,
}

/// The bundle as recorded.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ImportedBundle {
    /// The bundle id: the sha256 of its manifest.
    pub bundle_id: String,
    /// The product it documents.
    pub product: String,
    /// The docs version it holds.
    pub version: String,
    /// The version's address segment, the channel slug it can serve.
    pub version_slug: String,
    /// Pages in the bundle.
    pub page_count: i64,
    /// Lifecycle state (`uploaded` for a new import).
    pub state: String,
    /// False when the site already held this bundle: nothing was stored or changed.
    pub new: bool,
}

/// `POST /api/v1/docs/bundles` — fetch, check and record a docs bundle.
#[utoipa::path(post, path = "/api/v1/docs/bundles", tag = "docs", request_body = ImportRequest,
    security(("session_cookie" = []), ("api_key" = [])),
    responses((status = 201, description = "Imported and recorded as uploaded", body = ImportedBundle),
              (status = 200, description = "Already held; nothing changed", body = ImportedBundle),
              (status = 400, description = "A malformed hash, a URL off the release prefixes, a hash mismatch or a bad manifest", body = ApiErrorBody),
              (status = 403, description = "Missing publish_docs", body = ApiErrorBody),
              (status = 404, description = "Docs bundles are off", body = ApiErrorBody),
              (status = 413, description = "The archive is over the size limit", body = ApiErrorBody),
              (status = 502, description = "The release host could not be fetched", body = ApiErrorBody)))]
pub async fn import(
    State(state): State<AppState>,
    Json(input): Json<ImportRequest>,
) -> ApiResult<(StatusCode, Json<ImportedBundle>)> {
    if state.config.docs_bundles.is_none() {
        return Err(AppError::not_found("docs bundles", "(off: VYASA_DOCS_BUNDLES)").into());
    }
    let imported = crate::docs_import::import_url(&state, &input.url, &input.sha256).await?;
    // A bundle still `uploaded` (new, or an earlier verify that did not finish) is verified off the request.
    if imported.bundle.state == "uploaded" {
        if let Some(docs) = &state.docs_bundles {
            crate::docs_verify::verify_in_background(
                docs,
                state.media_storage.clone(),
                imported.bundle.bundle_id.clone(),
            );
        }
    }
    let status = if imported.new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let b = imported.bundle;
    Ok((
        status,
        Json(ImportedBundle {
            bundle_id: b.bundle_id,
            product: b.product,
            version: b.version,
            version_slug: imported.version_slug,
            page_count: b.page_count,
            state: b.state,
            new: imported.new,
        }),
    ))
}

/// A preview token and where it opens.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PreviewToken {
    /// The token, for `?token=` on any preview address of the bundle.
    pub token: String,
    /// When it stops working (unix seconds).
    pub expires_at: i64,
    /// The bundle's preview root with the token.
    pub url: String,
}

/// `POST /api/v1/docs/bundles/{bundle_id}/preview-token` — a token that opens `/docs/_preview/{bundle_id}/…` for an
/// hour, for the check (design section 5, step 3). Only a bundle whose HTML passed verify has a preview.
#[utoipa::path(post, path = "/api/v1/docs/bundles/{bundle_id}/preview-token", tag = "docs",
    params(("bundle_id" = String, Path, description = "The bundle id, 64 hex digits")),
    security(("session_cookie" = []), ("api_key" = [])),
    responses((status = 200, description = "A token for the bundle's preview", body = PreviewToken),
              (status = 403, description = "Missing publish_docs", body = ApiErrorBody),
              (status = 404, description = "Docs bundles are off, or no previewable bundle has that id", body = ApiErrorBody)))]
pub async fn preview_token(
    State(state): State<AppState>,
    Path(bundle_id): Path<String>,
) -> ApiResult<Json<PreviewToken>> {
    use vyasa_core::docs_bundles::{is_bundle_id, preview};
    let Some(docs) = &state.docs_bundles else {
        return Err(AppError::not_found("docs bundles", "(off: VYASA_DOCS_BUNDLES)").into());
    };
    let previewable = is_bundle_id(&bundle_id)
        && docs
            .repo
            .bundle(&bundle_id)
            .await?
            .is_some_and(|b| preview::PREVIEWABLE.contains(&b.state.as_str()));
    if !previewable {
        return Err(AppError::not_found("docs bundle", bundle_id).into());
    }
    let (token, expires_at) = preview::mint(
        &bundle_id,
        &state.private_token_secret,
        chrono::Utc::now().timestamp(),
        preview::TOKEN_TTL_SECS,
    )?;
    let url = format!("{}?token={token}", preview::address(&bundle_id, ""));
    Ok(Json(PreviewToken {
        token,
        expires_at,
        url,
    }))
}

/// How to check.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CheckParams {
    /// Skip the 10% page-count and size gate against the bundle the channel serves now.
    #[serde(default)]
    pub force: bool,
}

/// What the check found.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CheckReport {
    /// The bundle id.
    pub bundle_id: String,
    /// The state after the check: `checked` (it can be activated), `failed` (it never will), or the state it was in
    /// when it had passed before.
    pub state: String,
    /// False when the bundle had already passed or another check decided first.
    pub ran: bool,
    /// Pages opened.
    pub pages: usize,
    /// Links into the bundle's version resolved.
    pub links: usize,
    /// The first problems found (at most 20).
    pub problems: Vec<String>,
    /// All problems found.
    pub problem_count: usize,
}

/// `POST /api/v1/docs/bundles/{bundle_id}/check` — crawl a verified bundle from this node's cache (every page opens,
/// every link into its version resolves, search answers) and record `checked` or `failed` (design section 5, step 3).
#[utoipa::path(post, path = "/api/v1/docs/bundles/{bundle_id}/check", tag = "docs",
    params(("bundle_id" = String, Path, description = "The bundle id, 64 hex digits"), CheckParams),
    security(("session_cookie" = []), ("api_key" = [])),
    responses((status = 200, description = "Checked: `state` is checked or failed", body = CheckReport),
              (status = 403, description = "Missing publish_docs", body = ApiErrorBody),
              (status = 404, description = "Docs bundles are off, or no bundle has that id", body = ApiErrorBody),
              (status = 409, description = "Not verified, still being unpacked, or more than 10% from the active bundle without force", body = ApiErrorBody)))]
pub async fn check(
    State(state): State<AppState>,
    Path(bundle_id): Path<String>,
    Query(params): Query<CheckParams>,
) -> ApiResult<Json<CheckReport>> {
    let Some(docs) = &state.docs_bundles else {
        return Err(AppError::not_found("docs bundles", "(off: VYASA_DOCS_BUNDLES)").into());
    };
    if !vyasa_core::docs_bundles::is_bundle_id(&bundle_id) {
        return Err(AppError::not_found("docs bundle", bundle_id).into());
    }
    let report =
        crate::docs_check::check(docs, state.media_storage.as_ref(), &bundle_id, params.force)
            .await?;
    Ok(Json(CheckReport {
        bundle_id,
        state: report.state,
        ran: report.ran,
        pages: report.crawl.pages,
        links: report.crawl.links,
        problems: report.crawl.problems,
        problem_count: report.crawl.problem_count,
    }))
}
