//! The writing assistant as a job: one request on a post becomes one agent
//! run and, when the run changes something, one proposal a person reviews.
//! Nothing here writes to the post.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use vyasa_ai::writing::{Span, WritingKind, WritingOutcome, WritingRequest};
use vyasa_common::AppError;
use vyasa_core::ai_models::ModelKind;
use vyasa_core::block::{Block, BlockDocument, SCHEMA_VERSION};
use vyasa_core::proposal::{ProposalService, Propose, Target, TaskKind};
use vyasa_db::content_models::PostRow;
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::{AssistantRequestRow, AssistantRequestsRepo, NewAssistantRequest};

use crate::ai_registry;
use crate::state::AppState;

/// The job kind.
pub const JOB_KIND: &str = "ai_writing";
/// The longest summary stored with a proposal.
const SUMMARY_CHARS: usize = 500;
/// What a person reads when the post changed under a queued request.
const MOVED: &str = "the post changed after you asked; ask again";

/// What a person asked, as stored with the request.
#[derive(Debug, Serialize, Deserialize)]
pub struct WritingInput {
    /// What kind of edit.
    pub kind: WritingKind,
    /// In their own words.
    pub text: String,
    /// The blocks it applies to.
    pub span: Span,
}

/// How a run that did not fail ended.
struct Done {
    proposal_id: Option<i64>,
    note: Option<String>,
}

fn blocks_of(post: &PostRow) -> Result<Vec<Block>, AppError> {
    Ok(BlockDocument::from_json(post.content.clone())?.blocks)
}

/// The run's view of the post and site.
async fn request_for(
    state: &AppState,
    post: &PostRow,
    input: WritingInput,
) -> Result<WritingRequest, AppError> {
    let identity = state.options_service.site_identity().await?;
    let style = state.options_service.brand_kit_prompt().await?;
    Ok(WritingRequest {
        site_name: identity.title,
        site_description: identity.tagline,
        style_guide: (!style.trim().is_empty()).then_some(style),
        post_title: post.title.clone(),
        blocks: blocks_of(post)?,
        kind: input.kind,
        span: input.span,
        request: input.text,
    })
}

/// Stores a request and queues its run. Everything that can be refused
/// without a model is refused here, so the person hears it at once.
///
/// # Errors
/// [`AppError::Conflict`] when the post is not the one the person read, and
/// [`AppError::Validation`] for a request no run could answer or a site with
/// no usable model.
pub async fn ask(
    state: &AppState,
    post: &PostRow,
    input: WritingInput,
    read_hash: &str,
    asked_by: i64,
) -> Result<i64, AppError> {
    if post_base(post) != read_hash {
        return Err(AppError::conflict(
            "the post changed since you opened it; reload and ask again",
        ));
    }
    let stored = serde_json::to_value(&input)
        .map_err(|e| AppError::internal_msg(format!("writing request not stored: {e}")))?;
    request_for(state, post, input).await?.validate()?;
    ai_registry::chain(state, ModelKind::Text).await?;

    let row = AssistantRequestsRepo::new(state.pool.clone())
        .create(&NewAssistantRequest {
            post_id: post.id,
            task_kind: TaskKind::Writing.as_str(),
            input: &stored,
            read_hash,
            created_by: Some(asked_by),
        })
        .await?;
    vyasa_jobs::queue::enqueue(&state.pool, JOB_KIND, json!({ "request_id": row.id }), None)
        .await
        .map_err(|e| AppError::internal_msg(format!("could not queue the request: {e}")))?;
    state.publisher_notify.notify_one();
    Ok(row.id)
}

/// The job body. A run costs money, so it is made once: its failure is
/// recorded on the request, and a second delivery does not call the model.
///
/// # Errors
/// Only when the request itself cannot be read or written.
pub async fn run(state: &AppState, request_id: i64) -> Result<(), AppError> {
    let repo = AssistantRequestsRepo::new(state.pool.clone());
    let Some(row) = repo.start(request_id).await? else {
        // Delivered again: ends a run that was cut off, and leaves a
        // finished one alone.
        return repo
            .finish(
                request_id,
                true,
                None,
                Some("the run was interrupted; ask again"),
            )
            .await;
    };
    match run_started(state, &row).await {
        Ok(done) => {
            repo.finish(row.id, false, done.proposal_id, done.note.as_deref())
                .await
        }
        Err(err) => {
            tracing::warn!(request_id, error = %err, "writing assistant run failed");
            repo.finish(row.id, true, None, Some(&err.client_message()))
                .await
        }
    }
}

async fn run_started(state: &AppState, row: &AssistantRequestRow) -> Result<Done, AppError> {
    let post = state.posts.get(row.post_id).await?;
    if post_base(&post) != row.read_hash {
        return Err(AppError::conflict(MOVED));
    }
    let input = WritingInput::deserialize(&row.input)
        .map_err(|e| AppError::internal_msg(format!("stored request is unreadable: {e}")))?;
    let request = request_for(state, &post, input).await?;

    let provider = ai_registry::chain(state, ModelKind::Text).await?;
    let sink = ai_registry::sink(state).await;
    let (harness, sarathi) = crate::theme_assistant::pick_harness(state, ModelKind::Text).await;
    let model = provider.primary_model().to_owned();
    let ran = vyasa_ai::writing::run(
        harness,
        &provider,
        sarathi.as_ref(),
        &sink,
        &model,
        &request,
    )
    .await?;

    match ran.outcome {
        WritingOutcome::Changed { blocks, summary } => {
            let content: Value = serde_json::to_value(BlockDocument {
                schema_version: SCHEMA_VERSION,
                blocks,
            })
            .map_err(|e| AppError::internal_msg(format!("edited post not stored: {e}")))?;
            let summary: String = summary.chars().take(SUMMARY_CHARS).collect();
            let proposal = ProposalService::new(
                state.pool.clone(),
                state.posts.clone(),
                state.terms.clone(),
                state.options_service.clone(),
            )
            .propose(
                Propose {
                    target: Target::Post(post.id),
                    task: TaskKind::Writing,
                    summary,
                    change: json!({ "content": content }),
                    base: Some(row.read_hash.clone()),
                },
                row.created_by,
            )
            .await?;
            Ok(Done {
                proposal_id: Some(proposal.id),
                note: None,
            })
        }
        WritingOutcome::NoChange { reason } => Ok(Done {
            proposal_id: None,
            note: Some(reason),
        }),
        WritingOutcome::Nothing => Ok(Done {
            proposal_id: None,
            note: Some("the assistant made no change".into()),
        }),
    }
}
