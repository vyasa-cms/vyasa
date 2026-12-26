//! The social assistant as a job: one request on a post becomes one agent
//! run that drafts the texts announcing it. The drafts stay on the request
//! for the person who asked. Nothing here writes to the post, proposes a
//! change to it, or sends anything.

use serde::{Deserialize, Serialize};
use serde_json::json;
use vyasa_ai::social::{LeftOut, SocialRequest};
use vyasa_common::AppError;
use vyasa_core::ai_models::ModelKind;
use vyasa_core::block::BlockDocument;
use vyasa_core::social::Drafts;
use vyasa_db::content_models::PostRow;
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::{AssistantRequestRow, AssistantRequestsRepo, NewAssistantRequest};

use crate::ai_registry;
use crate::state::AppState;

/// The job kind.
pub const JOB_KIND: &str = "ai_social";
/// The request's task kind. Not one of the proposal kinds: a run never
/// proposes a change.
const TASK_KIND: &str = "social";
/// What a person reads when the post changed under a queued request.
const MOVED: &str = "the post changed after you asked; ask again";

/// What a person asked, as stored with the request.
#[derive(Debug, Serialize, Deserialize)]
pub struct SocialInput {
    /// In their own words, if they said anything.
    pub text: Option<String>,
}

/// What the panel shows.
#[derive(Debug, Serialize)]
struct SocialResult<'a> {
    /// The texts. One that was left out is empty.
    drafts: &'a Drafts,
    /// The texts left out.
    left: Vec<Left<'a>>,
    /// The address the texts carry.
    address: &'a str,
}

#[derive(Debug, Serialize)]
struct Left<'a> {
    /// The text's place in the drafts, such as `newsletter.subject`.
    part: &'static str,
    /// Why there is none.
    why: &'a str,
}

/// The post's public address. The texts are read away from the site, so a
/// path alone is of no use.
async fn address_of(state: &AppState, post: &PostRow) -> Result<String, AppError> {
    let base = state.options_service.site_url().await?;
    if base.is_empty() {
        return Err(AppError::validation(
            "set the site's address in the settings first; the texts link to the post",
        ));
    }
    let path = crate::permalinks::path(state, post).await;
    Ok(format!("{base}{path}"))
}

async fn request_for(
    state: &AppState,
    post: &PostRow,
    input: SocialInput,
) -> Result<SocialRequest, AppError> {
    let site = state.options_service.site_identity().await?;
    Ok(SocialRequest {
        site_name: site.title,
        site_description: site.tagline,
        site_voice: state.options_service.brand_kit_prompt().await?,
        title: post.title.clone(),
        content: BlockDocument::from_json(post.content.clone())?,
        address: address_of(state, post).await?,
        request: input.text,
    })
}

/// Stores a request and queues its run. Everything that can be refused
/// without a model is refused here, so the person hears it at once.
///
/// # Errors
/// [`AppError::Conflict`] when the post is not the one the person read or a
/// request about it is still running, and [`AppError::Validation`] for a
/// request no run could answer, or a site with no address or no usable model.
pub async fn ask(
    state: &AppState,
    post: &PostRow,
    input: SocialInput,
    read_hash: &str,
    asked_by: i64,
) -> Result<i64, AppError> {
    if post_base(post) != read_hash {
        return Err(AppError::conflict(
            "the post changed since you opened it; reload and ask again",
        ));
    }
    let stored = serde_json::to_value(&input)
        .map_err(|e| AppError::internal_msg(format!("social request not stored: {e}")))?;
    request_for(state, post, input).await?.validate()?;
    ai_registry::chain(state, ModelKind::Text).await?;

    let repo = AssistantRequestsRepo::new(state.pool.clone());
    repo.end_abandoned(post.id).await?;
    let row = repo
        .create(&NewAssistantRequest {
            post_id: post.id,
            task_kind: TASK_KIND,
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
        Ok(note) => repo.finish(row.id, false, None, note.as_deref()).await,
        Err(err) => {
            tracing::warn!(request_id, error = %err, "social assistant run failed");
            repo.finish(row.id, true, None, Some(&err.client_message()))
                .await
        }
    }
}

/// Runs the assistant and stores its drafts. Returns what to say when there
/// are none.
async fn run_started(
    state: &AppState,
    repo: &AssistantRequestsRepo,
    row: &AssistantRequestRow,
) -> Result<Option<String>, AppError> {
    let post = state.posts.get(row.post_id).await?;
    crate::writing_assistant::still_may_edit(state, &post, row.created_by).await?;
    if post_base(&post) != row.read_hash {
        return Err(AppError::conflict(MOVED));
    }
    let input = SocialInput::deserialize(&row.input)
        .map_err(|e| AppError::internal_msg(format!("stored request is unreadable: {e}")))?;
    let request = request_for(state, &post, input).await?;

    let provider = ai_registry::chain(state, ModelKind::Text).await?;
    let sink = ai_registry::sink(state).await;
    let (harness, sarathi) = crate::theme_assistant::pick_harness(state, ModelKind::Text).await;
    let model = provider.primary_model().to_owned();
    let ran = vyasa_ai::social::run(
        harness,
        &provider,
        sarathi.as_ref(),
        &sink,
        &model,
        &request,
    )
    .await?;

    // Drafts of a text that is gone would announce what the post no longer says.
    if post_base(&state.posts.get(row.post_id).await?) != row.read_hash {
        return Err(AppError::conflict(MOVED));
    }
    if ran.drafts == Drafts::default() {
        return Ok(Some(nothing(&ran.left)));
    }
    let result = serde_json::to_value(SocialResult {
        drafts: &ran.drafts,
        left: ran
            .left
            .iter()
            .map(|l| Left {
                part: l.part.key(),
                why: &l.why,
            })
            .collect(),
        address: &request.address,
    })
    .map_err(|e| AppError::internal_msg(format!("social drafts not stored: {e}")))?;
    repo.set_result(row.id, &result).await?;
    Ok(None)
}

/// Why a run wrote no text at all, a line for each.
fn nothing(left: &[LeftOut]) -> String {
    let mut lines = vec!["the assistant wrote no text that could be used".to_owned()];
    lines.extend(left.iter().map(|l| format!("{}: {}", l.part, l.why)));
    lines.join("\n")
}
