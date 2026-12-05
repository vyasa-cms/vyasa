//! `POST /api/v1/docs/bundles`: import a versioned docs bundle from its release URL (docs bundles stage 2b).
//!
//! The same import as `vyasa docs import` ([`crate::docs_import::import_url`]): the URL must be below a configured
//! release prefix, the archive must hash to the given sha256, and the bundle is stored and recorded as `uploaded`.
//! A bundle left `uploaded` is then verified in the background ([`crate::docs_verify`]). It takes the `publish_docs`
//! capability, which only administrators hold by default and which an API key can carry for a deploy step. The route answers 404 while docs bundles are off (`VYASA_DOCS_BUNDLES`).

use axum::extract::State;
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
