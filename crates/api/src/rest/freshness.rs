//! Checking a post against the facts sheet. Behind `VYASA_CMS_FRESHNESS`:
//! with it off the route here answers `404`.
//!
//! The sheet is the `facts_sheet` option. Corrections become one proposal
//! in the review queue; nothing here writes to the post.

use axum::extract::{Path, State};
use axum::Json;
use chrono::NaiveDate;
use serde::Serialize;

use vyasa_common::AppError;
use vyasa_core::block::BlockDocument;
use vyasa_core::freshness::{self, Edit, Fact, SHEET_OPTION};
use vyasa_core::proposal::{check_shape, ProposalService, Propose, Target, TaskKind};
use vyasa_db::content_models::{PostRow, PostStatus};
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::OptionsRepo;

use crate::error::{ApiError, ApiErrorBody, ApiResult};
use crate::middleware::Principal;
use crate::policy;
use crate::state::AppState;

/// The most changes one run proposes; the rest are listed to check.
const MAX_EDITS: usize = 500;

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

/// A post's content with the corrections written into it.
struct Checked {
    facts: usize,
    content: BlockDocument,
    edits: Vec<FreshnessEdit>,
    check: Vec<FreshnessCheck>,
}

fn check_content(mut content: BlockDocument, facts: &[Fact], today: NaiveDate) -> Checked {
    let mut report = freshness::find(&content.blocks, facts, today);
    let over = report.edits.split_off(report.edits.len().min(MAX_EDITS));
    let mut skipped = freshness::apply(&mut content.blocks, &report.edits);
    let edits = report
        .edits
        .iter()
        .filter(|edit| !skipped.contains(edit))
        .map(|edit| cited(edit, facts))
        .collect();
    skipped.extend(&over);
    let check = report
        .check
        .into_iter()
        .map(|c| (c.block, c.words))
        .chain(skipped.iter().map(|e| (e.block.clone(), e.find.clone())))
        .map(|(block, words)| FreshnessCheck { block, words })
        .collect();
    Checked {
        facts: facts.len(),
        content,
        edits,
        check,
    }
}

/// Files the proposal, or returns the waiting one that already says the same.
async fn file(
    state: &AppState,
    principal: &Principal,
    post: &PostRow,
    checked: &Checked,
) -> ApiResult<i64> {
    let proposals = ProposalService::new(
        state.pool.clone(),
        state.posts.clone(),
        state.terms.clone(),
        state.options_service.clone(),
    );
    let target = Target::Post(post.id);
    let change = serde_json::json!({ "content": checked.content });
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
                summary: summary(&checked.edits),
                change,
                base: Some(base),
            },
            Some(principal.user().id),
        )
        .await?;
    Ok(row.id)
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
        (status = 409, body = ApiErrorBody),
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
    if post.status == PostStatus::Trash {
        return Err(ApiError(AppError::conflict("this post is in the trash")));
    }
    let stored = OptionsRepo::new(state.pool.clone())
        .stored(SHEET_OPTION)
        .await?;
    let facts = freshness::check_sheet(&stored.unwrap_or_default()).map_err(|err| {
        AppError::validation(format!(
            "the `{SHEET_OPTION}` option needs saving again: {err}"
        ))
    })?;
    let content = BlockDocument::from_json(post.content.clone()).map_err(|err| {
        AppError::validation(format!("save this post again before checking it: {err}"))
    })?;
    // A long page takes a while to read; keep that off the request workers.
    let today = chrono::Utc::now().date_naive();
    let checked = tokio::task::spawn_blocking(move || check_content(content, &facts, today))
        .await
        .map_err(|err| AppError::internal(err, "checking the post failed"))?;
    let proposal_id = if checked.edits.is_empty() {
        None
    } else {
        Some(file(&state, &principal, &post, &checked).await?)
    };
    Ok(Json(FreshnessResponse {
        facts: checked.facts,
        proposal_id,
        edits: checked.edits,
        check: checked.check,
    }))
}
