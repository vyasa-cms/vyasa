//! Checking a post against the facts sheet. Behind `VYASA_CMS_FRESHNESS`:
//! with it off the route here answers `404`.
//!
//! The sheet is the `facts_sheet` option. Corrections become one proposal
//! in the review queue; nothing here writes to the post.

use axum::extract::{Path, State};
use axum::Json;
use serde::Serialize;

use vyasa_common::AppError;
use vyasa_core::block::BlockDocument;
use vyasa_core::freshness::{self, Edit, Fact, SHEET_OPTION};
use vyasa_core::proposal::{ProposalService, Propose, Target, TaskKind};
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::OptionsRepo;

use crate::error::{ApiError, ApiErrorBody, ApiResult};
use crate::middleware::Principal;
use crate::policy;
use crate::state::AppState;

/// The longest summary a proposal keeps.
const MAX_SUMMARY: usize = 2000;

/// An outdated value and the entry that shows it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct FreshnessEdit {
    /// Path of child indexes to the block.
    pub block: Vec<usize>,
    /// The words as they are.
    pub find: String,
    /// The words proposed.
    pub replace: String,
    /// `id` of the entry.
    pub fact: String,
    /// What the entry was checked against.
    pub source: String,
    /// The day it was checked, `YYYY-MM-DD`.
    pub checked: String,
}

/// A value no entry covers.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct FreshnessCheck {
    /// Path of child indexes to the block.
    pub block: Vec<usize>,
    /// The value as it is written.
    pub words: String,
}

/// What a run found.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct FreshnessResponse {
    /// Entries in the facts sheet. With none, values can only be listed.
    pub facts: usize,
    /// The proposal to review, when anything is outdated.
    pub proposal_id: Option<i64>,
    /// The changes it holds.
    pub edits: Vec<FreshnessEdit>,
    /// Values to check by hand.
    pub check: Vec<FreshnessCheck>,
}

fn cited(edit: &Edit, facts: &[Fact]) -> FreshnessEdit {
    let fact = facts.iter().find(|fact| fact.id == edit.fact);
    FreshnessEdit {
        block: edit.block.clone(),
        find: edit.find.clone(),
        replace: edit.replace.clone(),
        fact: edit.fact.clone(),
        source: fact.map(|f| f.source.clone()).unwrap_or_default(),
        checked: fact.map(|f| f.checked.to_string()).unwrap_or_default(),
    }
}

/// Each change with the day its entry was checked, cut to what is kept.
fn summary(edits: &[FreshnessEdit]) -> String {
    let changes: Vec<String> = edits
        .iter()
        .map(|e| {
            format!(
                "\"{}\" to \"{}\" (checked {}, {})",
                e.find, e.replace, e.checked, e.source
            )
        })
        .collect();
    format!("Outdated by the facts sheet: {}", changes.join("; "))
        .chars()
        .take(MAX_SUMMARY)
        .collect()
}

#[utoipa::path(
    post,
    path = "/api/v1/posts/{id}/freshness",
    tag = "freshness",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = i64, Path, description = "Post id")),
    responses(
        (status = 200, body = FreshnessResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 400, body = ApiErrorBody),
    )
)]
/// Compares a post with the facts sheet and proposes the corrections.
pub async fn run(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<FreshnessResponse>> {
    if !state.config.cms_freshness {
        return Err(ApiError(AppError::not_found("route", "content freshness")));
    }
    let post = policy::post_for_edit(&state, &principal, id).await?;
    crate::rest::posts::refuse_managed(&state, &[id]).await?;
    let stored = OptionsRepo::new(state.pool.clone())
        .stored(SHEET_OPTION)
        .await?;
    let facts = freshness::check_sheet(&stored.unwrap_or_default())?;
    let mut content = BlockDocument::from_json(post.content.clone())?;
    let report = freshness::find(&content.blocks, &facts, chrono::Utc::now().date_naive());
    let skipped = freshness::apply(&mut content.blocks, &report.edits);
    let edits: Vec<FreshnessEdit> = report
        .edits
        .iter()
        .filter(|edit| !skipped.contains(edit))
        .map(|edit| cited(edit, &facts))
        .collect();
    let check = report
        .check
        .into_iter()
        .map(|c| (c.block, c.words))
        .chain(skipped.iter().map(|e| (e.block.clone(), e.find.clone())))
        .map(|(block, words)| FreshnessCheck { block, words })
        .collect();
    let proposal_id = if edits.is_empty() {
        None
    } else {
        let proposals = ProposalService::new(
            state.pool.clone(),
            state.posts.clone(),
            state.terms.clone(),
            state.options_service.clone(),
        );
        let row = proposals
            .propose(
                Propose {
                    target: Target::Post(id),
                    task: TaskKind::Audit,
                    summary: summary(&edits),
                    change: serde_json::json!({ "content": content }),
                    base: Some(post_base(&post)),
                },
                Some(principal.user().id),
            )
            .await?;
        Some(row.id)
    };
    Ok(Json(FreshnessResponse {
        facts: facts.len(),
        proposal_id,
        edits,
        check,
    }))
}
