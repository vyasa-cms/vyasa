//! The answer-engine assistant as a job: one request on a post becomes one
//! agent run and, when the run writes something, one proposal a person
//! reviews. Nothing here writes to the post.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use vyasa_ai::aeo::{AeoChange, AeoOutcome, AeoRequest, Backed};
use vyasa_common::AppError;
use vyasa_core::ai_models::ModelKind;
use vyasa_core::block::BlockDocument;
use vyasa_core::proposal::{ProposalService, Propose, Target, TaskKind};
use vyasa_db::content_models::PostRow;
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::{AssistantRequestRow, AssistantRequestsRepo, NewAssistantRequest};

use crate::ai_registry;
use crate::state::AppState;

/// The job kind.
pub const JOB_KIND: &str = "ai_aeo";
/// What a person reads when the post changed under a queued request.
const MOVED: &str = "the post changed after you asked; ask again";

/// What a person asked, as stored with the request.
#[derive(Debug, Serialize, Deserialize)]
pub struct AeoInput {
    /// In their own words, if they said anything.
    pub text: Option<String>,
}

/// How a run ended.
struct Done {
    proposal_id: Option<i64>,
    note: Option<String>,
}

async fn request_for(
    state: &AppState,
    post: &PostRow,
    input: AeoInput,
) -> Result<AeoRequest, AppError> {
    let site = state.options_service.site_identity().await?;
    let content = BlockDocument::from_json(post.content.clone())?;
    let has_faq = !crate::seo::faq_pairs(post, &content.blocks).is_empty();
    Ok(AeoRequest {
        site_name: site.title,
        site_description: site.tagline,
        title: post.title.clone(),
        content,
        meta: post.meta.clone(),
        has_faq,
        request: input.text,
    })
}

/// Stores a request and queues its run. Everything that can be refused
/// without a model is refused here, so the person hears it at once.
///
/// # Errors
/// [`AppError::Conflict`] when the post is not the one the person read or a
/// request about it is still running, and [`AppError::Validation`] for a
/// request no run could answer or a site with no usable model.
pub async fn ask(
    state: &AppState,
    post: &PostRow,
    input: AeoInput,
    read_hash: &str,
    asked_by: i64,
) -> Result<i64, AppError> {
    if post_base(post) != read_hash {
        return Err(AppError::conflict(
            "the post changed since you opened it; reload and ask again",
        ));
    }
    let stored = serde_json::to_value(&input)
        .map_err(|e| AppError::internal_msg(format!("answer request not stored: {e}")))?;
    request_for(state, post, input).await?.validate()?;
    ai_registry::chain(state, ModelKind::Text).await?;

    let repo = AssistantRequestsRepo::new(state.pool.clone());
    repo.end_abandoned(post.id).await?;
    let row = repo
        .create(&NewAssistantRequest {
            post_id: post.id,
            task_kind: TaskKind::Aeo.as_str(),
            input: &stored,
            read_hash,
            created_by: Some(asked_by),
        })
        .await?
        .ok_or_else(|| {
            AppError::conflict("a request about this post is still running; wait for it")
        })?;
    let payload = json!({ "request_id": row.id });
    if let Err(err) = vyasa_jobs::queue::enqueue(&state.pool, JOB_KIND, payload, None).await {
        // Nothing would ever run it, and it would hold the post's one place.
        repo.finish(row.id, true, None, Some("could not be queued; ask again"))
            .await?;
        return Err(err);
    }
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
    // Delivered again while it runs, or after it ended: left alone. A run that
    // was cut off is ended by `end_abandoned`.
    let Some(row) = repo.start(request_id).await? else {
        return Ok(());
    };
    match run_started(state, &repo, &row).await {
        Ok(done) => {
            repo.finish(row.id, false, done.proposal_id, done.note.as_deref())
                .await
        }
        Err(err) => {
            tracing::warn!(request_id, error = %err, "answer-engine assistant run failed");
            repo.finish(row.id, true, None, Some(&err.client_message()))
                .await
        }
    }
}

/// What the panel shows beside the proposal: each text with its blocks.
fn result_of(change: &AeoChange, left: &[String]) -> Value {
    let backed = |part: &Option<Backed>| {
        part.as_ref()
            .map(|p| json!({ "text": p.text, "blocks": p.blocks }))
    };
    let questions: Vec<Value> = change
        .questions
        .iter()
        .map(|q| json!({ "question": q.question, "answer": q.answer, "block": q.block }))
        .collect();
    json!({
        "answer": backed(&change.answer),
        "questions": questions,
        "entry_text": backed(&change.entry_text),
        "left": left,
    })
}

/// One line for the list of proposals.
fn summary_of(change: &AeoChange) -> String {
    let mut parts = Vec::new();
    if change.answer.is_some() {
        parts.push("a direct answer".to_owned());
    }
    if !change.questions.is_empty() {
        parts.push(format!("{} questions and answers", change.questions.len()));
    }
    if change.entry_text.is_some() {
        parts.push("a line for llms.txt".to_owned());
    }
    format!("For answer engines: {}", parts.join(", "))
}

/// The fields the run changed. The content and the meta are each replaced
/// whole when the proposal is accepted, so one that is as it was stays out.
fn change_of(post: &PostRow, change: &AeoChange) -> Result<Value, AppError> {
    let mut fields = Map::new();
    if change.answer.is_some() || !change.questions.is_empty() {
        let content = serde_json::to_value(&change.content)
            .map_err(|e| AppError::internal_msg(format!("edited post not stored: {e}")))?;
        fields.insert("content".into(), content);
    }
    if change.meta != post.meta {
        fields.insert("meta".into(), change.meta.clone());
    }
    Ok(Value::Object(fields))
}

async fn run_started(
    state: &AppState,
    repo: &AssistantRequestsRepo,
    row: &AssistantRequestRow,
) -> Result<Done, AppError> {
    let post = state.posts.get(row.post_id).await?;
    crate::writing_assistant::still_may_edit(state, &post, row.created_by).await?;
    if post_base(&post) != row.read_hash {
        return Err(AppError::conflict(MOVED));
    }
    let input = AeoInput::deserialize(&row.input)
        .map_err(|e| AppError::internal_msg(format!("stored request is unreadable: {e}")))?;
    let request = request_for(state, &post, input).await?;

    let provider = ai_registry::chain(state, ModelKind::Text).await?;
    let sink = ai_registry::sink(state).await;
    let (harness, sarathi) = crate::theme_assistant::pick_harness(state, ModelKind::Text).await;
    let model = provider.primary_model().to_owned();
    let ran = vyasa_ai::aeo::run(
        harness,
        &provider,
        sarathi.as_ref(),
        &sink,
        &model,
        &request,
    )
    .await?;
    // The model takes minutes. What it read must still be the page, or the
    // proposal could never be accepted.
    if post_base(&state.posts.get(row.post_id).await?) != row.read_hash {
        return Err(AppError::conflict(MOVED));
    }

    let note = match ran.outcome {
        AeoOutcome::Changed(change) => {
            // First, so that no proposal is ever shown without its sources.
            repo.set_result(row.id, &result_of(&change, &ran.left))
                .await?;
            let proposal = ProposalService::new(
                state.pool.clone(),
                state.posts.clone(),
                state.terms.clone(),
                state.options_service.clone(),
            )
            .propose(
                Propose {
                    target: Target::Post(post.id),
                    task: TaskKind::Aeo,
                    summary: summary_of(&change),
                    change: change_of(&post, &change)?,
                    base: Some(row.read_hash.clone()),
                },
                row.created_by,
            )
            .await?;
            return Ok(Done {
                proposal_id: Some(proposal.id),
                note: None,
            });
        }
        AeoOutcome::NoAnswer { reason } | AeoOutcome::NoChange { reason } => {
            // What was tried and dropped is said too, a line each.
            let mut lines = vec![reason];
            lines.extend(ran.left);
            lines.join("\n")
        }
        AeoOutcome::Nothing if ran.left.is_empty() => "the assistant made no change".into(),
        AeoOutcome::Nothing => ran.left.join("\n"),
    };
    Ok(Done {
        proposal_id: None,
        note: Some(note),
    })
}
