//! `POST /api/v1/docs/bundles`: import a versioned docs bundle from its release URL (docs bundles stage 2b), and
//! `POST /api/v1/docs/bundles/{bundle_id}/preview-token`: a short-lived token for its preview, and
//! `POST /api/v1/docs/bundles/{bundle_id}/check`: the check that lets a channel serve it ([`crate::docs_check`]),
//! `POST /api/v1/docs/bundles/{bundle_id}/activate`: put a checked bundle live on its version's channel, and
//! `POST /api/v1/docs/channels/{product}/{slug}/rollback`: switch a channel back to its previous bundle
//! ([`crate::docs_activate`]).
//!
//! The same import as `vyasa docs import` ([`crate::docs_import::import_url`]): the URL must be below a configured
//! release prefix, the archive must hash to the given sha256, and the bundle is stored and recorded as `uploaded`.
//! A bundle left `uploaded` is then verified in the background ([`crate::docs_verify`]). It takes the `publish_docs`
//! capability, which only administrators hold by default and which an API key can carry for a deploy step. The route answers 404 while docs bundles are off (`VYASA_DOCS_BUNDLES`).

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use vyasa_common::AppError;

use crate::error::{ApiErrorBody, ApiResult};
use crate::middleware::Principal;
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
#[utoipa::path(post, path = "/api/v1/docs/bundles", operation_id = "docs_bundle_import", tag = "docs", request_body = ImportRequest,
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
    principal: Principal,
    Json(input): Json<ImportRequest>,
) -> ApiResult<(StatusCode, Json<ImportedBundle>)> {
    if state.config.docs_bundles.is_none() {
        return Err(AppError::not_found("docs bundles", "(off: VYASA_DOCS_BUNDLES)").into());
    }
    let imported = crate::docs_import::import_url(&state, &input.url, &input.sha256).await?;
    // A server-side fetch on an API key's word: who asked for which URL is worth keeping.
    crate::audit::record(
        &state,
        principal.user(),
        "docs.import",
        format!("docs-bundle:{}", imported.bundle.bundle_id),
        serde_json::json!({ "url": input.url, "new": imported.new }),
    );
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
#[utoipa::path(post, path = "/api/v1/docs/bundles/{bundle_id}/preview-token", operation_id = "docs_bundle_preview_token", tag = "docs",
    params(("bundle_id" = String, Path, description = "The bundle id, 64 hex digits")),
    security(("session_cookie" = []), ("api_key" = [])),
    responses((status = 200, description = "A token for the bundle's preview", body = PreviewToken),
              (status = 403, description = "Missing publish_docs", body = ApiErrorBody),
              (status = 404, description = "Docs bundles are off, or no previewable bundle has that id", body = ApiErrorBody)))]
pub async fn preview_token(
    State(state): State<AppState>,
    principal: Principal,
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
    // A bearer credential that opens unreleased pages to anyone holding it until it expires.
    crate::audit::record(
        &state,
        principal.user(),
        "docs.preview_token",
        format!("docs-bundle:{bundle_id}"),
        serde_json::json!({ "expires_at": expires_at }),
    );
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
#[utoipa::path(post, path = "/api/v1/docs/bundles/{bundle_id}/check", operation_id = "docs_bundle_check", tag = "docs",
    params(("bundle_id" = String, Path, description = "The bundle id, 64 hex digits"), CheckParams),
    security(("session_cookie" = []), ("api_key" = [])),
    responses((status = 200, description = "Checked: `state` is checked or failed", body = CheckReport),
              (status = 403, description = "Missing publish_docs", body = ApiErrorBody),
              (status = 404, description = "Docs bundles are off, or no bundle has that id", body = ApiErrorBody),
              (status = 409, description = "Not verified, still being unpacked, or more than 10% from the active bundle without force", body = ApiErrorBody)))]
pub async fn check(
    State(state): State<AppState>,
    principal: Principal,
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
    // Only a check that decided moves the bundle (to `checked` or `failed`); a repeat changes nothing.
    if report.ran {
        crate::audit::record(
            &state,
            principal.user(),
            "docs.check",
            format!("docs-bundle:{bundle_id}"),
            serde_json::json!({
                "state": report.state,
                "force": params.force,
                "problem_count": report.crawl.problem_count,
            }),
        );
    }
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

/// Channel settings an activation may change; all optional (a new channel takes the bundle's label and position 0).
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
pub struct ActivateBody {
    /// The version switcher's label.
    #[serde(default)]
    pub label: Option<String>,
    /// The switcher position (ascending).
    #[serde(default)]
    pub position: Option<i32>,
    /// Make the channel its product's latest, where `/docs/<product>` goes.
    #[serde(default)]
    pub latest: bool,
}

/// What an activation did.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ActivateReport {
    /// The bundle id.
    pub bundle_id: String,
    /// The product.
    pub product: String,
    /// The channel, the bundle's version slug.
    pub slug: String,
    /// False when the channel already served the bundle. The served bundle did not change; the channel settings may
    /// have (recorded as `docs.activate`).
    pub activated: bool,
    /// Live pages the post-activation probe asked, the version root included (0 when no probe ran).
    pub probed_pages: usize,
}

/// Records a settings-only activation (the channel already served the bundle; its label, position or latest mark
/// changed) as `docs.activate` with the settings changed. The bundle served is the same, so nothing is probed.
fn audit_settings(
    state: &AppState,
    principal: &Principal,
    target: &str,
    bundle_id: &str,
    activation: vyasa_db::repo::Activation,
) {
    if let vyasa_db::repo::Activation::Updated {
        label,
        position,
        latest,
    } = activation
    {
        crate::audit::record(
            state,
            principal.user(),
            "docs.activate",
            target.to_owned(),
            serde_json::json!({
                "bundle_id": bundle_id,
                "settings": { "label": label, "position": position, "latest": latest },
            }),
        );
    }
}

/// `POST /api/v1/docs/bundles/{bundle_id}/activate` — serve a checked bundle on the channel of its version, creating
/// the channel on first use; the bundle it served is kept as last-good, and the edge cache is purged (design section
/// 5, step 4). The live channel is then probed (step 5): its root, up to 20 pages and one search. When the probe
/// fails the answer is a conflict, and the channel is switched back to the bundle it served before only where it can
/// be: a first activation has no previous bundle and keeps serving the new one, and the switch back itself can fail
/// (the previous bundle cannot be unpacked on this node, the channel is frozen, or another activation came first),
/// which leaves the probed bundle live; the conflict's message says which. A probe during which the channels changed
/// is not judged (also a conflict, nothing switched back).
#[utoipa::path(post, path = "/api/v1/docs/bundles/{bundle_id}/activate", operation_id = "docs_bundle_activate", tag = "docs",
    params(("bundle_id" = String, Path, description = "The bundle id, 64 hex digits")),
    request_body(content = ActivateBody, description = "Optional channel settings"),
    security(("session_cookie" = []), ("api_key" = [])),
    responses((status = 200, description = "The channel serves the bundle", body = ActivateReport),
              (status = 403, description = "Missing publish_docs", body = ApiErrorBody),
              (status = 404, description = "Docs bundles are off, or no bundle has that id", body = ApiErrorBody),
              (status = 409, description = "Not checked, still being unpacked, the channel is frozen, or the post-activation probe failed (the channel was switched back where it could be)", body = ApiErrorBody)))]
pub async fn activate(
    State(state): State<AppState>,
    principal: Principal,
    Path(bundle_id): Path<String>,
    body: Option<Json<ActivateBody>>,
) -> ApiResult<Json<ActivateReport>> {
    let Some(docs) = &state.docs_bundles else {
        return Err(AppError::not_found("docs bundles", "(off: VYASA_DOCS_BUNDLES)").into());
    };
    if !vyasa_core::docs_bundles::is_bundle_id(&bundle_id) {
        return Err(AppError::not_found("docs bundle", bundle_id).into());
    }
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let settings = crate::docs_activate::Settings {
        label: body.label,
        position: body.position,
        latest: body.latest,
    };
    // The switch commits inside this workflow, so the purge, the probe, the switch back and their audit records run in
    // a task of their own: a request cancelled after the commit (client gone, outer timeout) cannot stop half-way and
    // leave a probed-never bundle live. The handler only waits for the task.
    let docs = Arc::clone(docs);
    let task = tokio::spawn(async move {
        let docs = &docs;
        let done = crate::docs_activate::activate(
            docs,
            state.media_storage.as_ref(),
            state.cdn.as_ref(),
            &bundle_id,
            &settings,
        )
        .await?;
        let activated = matches!(
            done.activation,
            vyasa_db::repo::Activation::Activated { .. }
        );
        let target = format!("docs:{}/{}", done.product, done.slug);
        let mut probed_pages = 0;
        audit_settings(&state, &principal, &target, &bundle_id, done.activation);
        if activated {
            crate::audit::record(
                &state,
                principal.user(),
                "docs.activate",
                target.clone(),
                serde_json::json!({ "bundle_id": bundle_id }),
            );
            let (product, slug) = (done.product.as_str(), done.slug.as_str());
            let after = crate::docs_activate::probe_after(
                docs,
                state.media_storage.as_ref(),
                state.cdn.as_ref(),
                &state.metrics,
                &done,
                &bundle_id,
                |ask| crate::docs_probe::in_process(&state, product, slug, ask),
            )
            .await;
            match after {
                crate::docs_activate::AfterProbe::Passed(probe) => probed_pages = probe.pages,
                crate::docs_activate::AfterProbe::RolledBack { probe, to } => {
                    crate::audit::record(
                        &state,
                        principal.user(),
                        "docs.rollback",
                        target,
                        serde_json::json!({ "bundle_id": to, "from": bundle_id, "probe": probe.problems }),
                    );
                    return Err(AppError::conflict(format!(
                        "the post-activation probe of {product}/{slug} failed ({}); the channel serves {to} again",
                        probe.problems.join("; ")
                    ))
                    .into());
                }
                crate::docs_activate::AfterProbe::Superseded(probe) => {
                    return Err(AppError::conflict(format!(
                        "docs channel {product}/{slug} changed while the post-activation probe of {bundle_id} ran \
                         (another activation or rollback); the probe is not judged ({} problems seen) and nothing was \
                         switched back: check the channel",
                        probe.problems.len()
                    ))
                    .into());
                }
                crate::docs_activate::AfterProbe::Kept { probe, reason } => {
                    return Err(AppError::conflict(format!(
                        "the post-activation probe of {product}/{slug} failed ({}); the channel was not switched back from {bundle_id}: {reason}",
                        probe.problems.join("; ")
                    ))
                    .into());
                }
            }
        }
        Ok(Json(ActivateReport {
            bundle_id,
            product: done.product,
            slug: done.slug,
            activated,
            probed_pages,
        }))
    });
    task.await
        .map_err(|e| AppError::internal_msg(format!("docs activation task failed: {e}")))?
}

/// What a rollback did.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RollbackReport {
    /// The product.
    pub product: String,
    /// The channel.
    pub slug: String,
    /// The bundle the channel serves now (its last-good).
    pub active_bundle: String,
    /// The bundle it served before, kept as the roll-forward target.
    pub previous_bundle: Option<String>,
}

/// `POST /api/v1/docs/channels/{product}/{slug}/rollback` — switch a channel back to its previous bundle and purge
/// the edge cache (design section 5, step 6).
#[utoipa::path(post, path = "/api/v1/docs/channels/{product}/{slug}/rollback", operation_id = "docs_channel_rollback", tag = "docs",
    params(("product" = String, Path, description = "The product"),
           ("slug" = String, Path, description = "The channel slug")),
    security(("session_cookie" = []), ("api_key" = [])),
    responses((status = 200, description = "The channel serves its previous bundle", body = RollbackReport),
              (status = 403, description = "Missing publish_docs", body = ApiErrorBody),
              (status = 404, description = "Docs bundles are off, or no such channel", body = ApiErrorBody),
              (status = 409, description = "No previous bundle, the channel is frozen, or the previous bundle is still being unpacked", body = ApiErrorBody)))]
pub async fn rollback(
    State(state): State<AppState>,
    principal: Principal,
    Path((product, slug)): Path<(String, String)>,
) -> ApiResult<Json<RollbackReport>> {
    let Some(docs) = &state.docs_bundles else {
        return Err(AppError::not_found("docs bundles", "(off: VYASA_DOCS_BUNDLES)").into());
    };
    // As for activation: the switch commits inside, so the edge purge and the audit record run in a task of their
    // own that a cancelled request cannot stop half-way.
    let docs = Arc::clone(docs);
    let task = tokio::spawn(async move {
        let done = crate::docs_activate::rollback(
            &docs,
            state.media_storage.as_ref(),
            state.cdn.as_ref(),
            &product,
            &slug,
        )
        .await?;
        crate::audit::record(
            &state,
            principal.user(),
            "docs.rollback",
            format!("docs:{product}/{slug}"),
            serde_json::json!({ "bundle_id": done.active_bundle, "from": done.previous_bundle }),
        );
        Ok(Json(RollbackReport {
            product,
            slug,
            active_bundle: done.active_bundle,
            previous_bundle: done.previous_bundle,
        }))
    });
    task.await
        .map_err(|e| AppError::internal_msg(format!("docs rollback task failed: {e}")))?
}
