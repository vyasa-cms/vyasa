//! Cleaning up an imported post. Behind `VYASA_CMS_IMPORT_CLEANUP`: with it
//! off the route here answers `404`.
//!
//! The model says which blocks to repair and writes an excerpt and `alt`
//! texts. Code makes the repairs and checks the words, and the result is one
//! proposal in the review queue; nothing here writes to the post.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, State};
use axum::Json;
use serde::Serialize;
use serde_json::{json, Value};

use vyasa_ai::import_cleanup::{finish, prompt, spec, Finished, Input, Plan};
use vyasa_common::AppError;
use vyasa_core::ai_models::ModelKind;
use vyasa_core::block::{Block, BlockDocument};
use vyasa_core::import_cleanup::{apply, links, set_library_alt, unnamed_images, Addresses};
use vyasa_core::proposal::{check_shape, ProposalService, Propose, Target, TaskKind};
use vyasa_db::content_models::{PostRow, PostStatus};
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::ImportedSourcesRepo;

use crate::ai_registry;
use crate::error::{ApiError, ApiErrorBody, ApiResult};
use crate::middleware::Principal;
use crate::policy;
use crate::state::AppState;

/// The longest summary a proposal keeps.
const MAX_SUMMARY: usize = 2000;

/// Something left for a person to look at.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ImportCleanupLeft {
    /// Position of the block in the proposed post.
    pub block: usize,
    /// What was left and why.
    pub reason: String,
}

/// What a run did.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ImportCleanupResponse {
    /// The proposal to review, when there is anything to change.
    pub proposal_id: Option<i64>,
    /// What a person still has to look at.
    pub left: Vec<ImportCleanupLeft>,
    /// What could not be written, and why.
    pub notes: Vec<String>,
}

/// The old site's address, read from the `?p=` address the importer keeps.
fn old_site(addresses: &[String]) -> Option<String> {
    addresses.iter().find_map(|address| {
        ["/?p=", "/?page_id="]
            .iter()
            .find_map(|mark| address.split_once(mark))
            .map(|(site, _)| site.to_string())
    })
}

/// Where the post's links to the old site lead now. Only addresses the
/// importer recorded are moved; none is guessed.
async fn addresses(
    state: &AppState,
    sources: &ImportedSourcesRepo,
    post: &PostRow,
    blocks: &[Block],
) -> ApiResult<Addresses> {
    let old_site = old_site(&sources.addresses_of(post.id).await?);
    let found = sources.posts_at(&links(blocks)).await?;
    let mut map = BTreeMap::new();
    let mut unpublished = BTreeSet::new();
    if !found.is_empty() {
        let pattern = crate::permalinks::pattern(state).await;
        for (address, id) in found {
            let target = state.posts.get(id).await?;
            // A link to an unpublished page would break, and its new path
            // would tell the reader of this post its title.
            if target.status == PostStatus::Published {
                map.insert(address, pattern.path_for(&target));
            } else {
                unpublished.insert(address);
            }
        }
    }
    Ok(Addresses {
        old_site,
        map,
        unpublished,
    })
}

/// Gives each image that is in the media library the `alt` it has there.
async fn copy_library_alts(state: &AppState, blocks: &mut [Block]) -> ApiResult<()> {
    // From the last image down: naming one does not move those before it.
    for (number, image) in unnamed_images(blocks).iter().enumerate().rev() {
        let Some(id) = image.media_id.as_deref().and_then(|id| id.parse().ok()) else {
            continue;
        };
        let alt = match state.media.get(id).await {
            Ok(row) => row.alt,
            Err(AppError::NotFound { .. }) => None,
            Err(err) => return Err(err.into()),
        };
        if let Some(alt) = alt.filter(|alt| !alt.trim().is_empty()) {
            set_library_alt(blocks, number, &alt);
        }
    }
    Ok(())
}

/// Files the proposal, or returns the waiting one that already says the same.
async fn file(
    state: &AppState,
    principal: &Principal,
    post: &PostRow,
    change: Value,
) -> ApiResult<i64> {
    let proposals = ProposalService::new(
        state.pool.clone(),
        state.posts.clone(),
        state.terms.clone(),
        state.options_service.clone(),
    );
    let target = Target::Post(post.id);
    let base = post_base(post);
    let waiting = proposals
        .repo()
        .pending_for_post(
            post.id,
            TaskKind::Audit.as_str(),
            &base,
            &check_shape(&target, &change)?,
        )
        .await?;
    if let Some(id) = waiting {
        return Ok(id);
    }
    let row = proposals
        .propose(
            Propose {
                target,
                task: TaskKind::Audit,
                summary: format!("Clean up the imported post \"{}\"", post.title)
                    .chars()
                    .take(MAX_SUMMARY)
                    .collect(),
                change,
                base: Some(base),
            },
            Some(principal.user().id),
        )
        .await?;
    Ok(row.id)
}

fn has_excerpt(post: &PostRow) -> bool {
    post.excerpt
        .as_deref()
        .is_some_and(|e| !e.trim().is_empty())
}

async fn ask(state: &AppState, user: String) -> Result<Plan, AppError> {
    let provider = ai_registry::chain(state, ModelKind::Text).await?;
    let spec = spec(provider.primary_model().to_owned(), user)?;
    let sink = ai_registry::sink(state).await;
    vyasa_ai::run_structured(&provider, &sink, &spec).await
}

#[utoipa::path(
    post,
    path = "/api/v1/posts/{id}/import-cleanup",
    operation_id = "run_import_cleanup",
    tag = "posts",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Post id")),
    responses(
        (status = 200, body = ImportCleanupResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody),
        (status = 400, body = ApiErrorBody),
    )
)]
/// Proposes repairs to an imported post.
pub async fn run(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<ImportCleanupResponse>> {
    if !state.config.cms_import_cleanup {
        return Err(ApiError(AppError::not_found("route", "import cleanup")));
    }
    let post = policy::post_for_edit(&state, &principal, id).await?;
    crate::rest::posts::refuse_managed(&state, &[id]).await?;
    if post.status == PostStatus::Trash {
        return Err(ApiError(AppError::conflict("this post is in the trash")));
    }
    let sources = ImportedSourcesRepo::new(state.pool.clone());
    let source = sources
        .get(post.id)
        .await?
        .ok_or_else(|| AppError::not_found("import_source", post.id))?;
    let mut blocks = BlockDocument::from_json(post.content.clone()).map_err(|err| {
        AppError::validation(format!("save this post again before cleaning it: {err}"))
    })?;
    copy_library_alts(&state, &mut blocks.blocks).await?;
    let user = prompt(&Input {
        title: &post.title,
        has_excerpt: has_excerpt(&post),
        blocks: &blocks.blocks,
        old_source: &source.html,
        warnings: json!(source.warnings.0),
    })?;
    let plan = ask(&state, user).await?;

    let mut notes = Vec::new();
    let repairs = plan.repairs(&mut notes);
    // The repairs make links of their own (a button from a shortcode), so the
    // links are read from the repaired blocks.
    let repaired = apply(&blocks.blocks, &repairs, &Addresses::default()).blocks;
    let addresses = addresses(&state, &sources, &post, &repaired).await?;
    if addresses.old_site.is_none() && links(&repaired).iter().any(|a| a.contains("://")) {
        notes.push(
            "the old site's address is not known, so links to it without a new address \
             were not checked"
                .to_string(),
        );
    }
    let Finished {
        blocks: cleaned,
        left,
        excerpt,
    } = finish(
        &post.title,
        has_excerpt(&post),
        &blocks.blocks,
        &repairs,
        &addresses,
        &plan,
        &mut notes,
    );
    blocks.blocks = cleaned;

    let content = serde_json::to_value(&blocks)
        .map_err(|err| AppError::internal(err, "writing the post failed"))?;
    let changed = content != post.content;
    let proposal_id = if changed || excerpt.is_some() {
        let mut change = serde_json::Map::new();
        if changed {
            change.insert("content".into(), content);
        }
        if let Some(excerpt) = excerpt {
            change.insert("excerpt".into(), excerpt.into());
        }
        Some(file(&state, &principal, &post, Value::Object(change)).await?)
    } else {
        None
    };
    Ok(Json(ImportCleanupResponse {
        proposal_id,
        left: left
            .into_iter()
            .map(|l| ImportCleanupLeft {
                block: l.block,
                reason: l.reason,
            })
            .collect(),
        notes,
    }))
}
