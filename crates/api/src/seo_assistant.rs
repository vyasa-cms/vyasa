//! The search assistant as a job: one request on a post becomes one agent run
//! and, when the run repairs something, one proposal a person reviews.
//! Nothing here writes to the post.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use vyasa_ai::seo::{Linkable, Other, SeoOutcome, SeoPost, SeoRequest};
use vyasa_common::AppError;
use vyasa_core::ai_models::ModelKind;
use vyasa_core::block::{Block, BlockDocument, SCHEMA_VERSION};
use vyasa_core::proposal::{ProposalService, Propose, Target, TaskKind};
use vyasa_db::content_models::{PostRow, PostStatus, PostType};
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::posts::PostFilter;
use vyasa_db::repo::{
    AssistantRequestRow, AssistantRequestsRepo, ContentProposalRow, NewAssistantRequest,
};

use crate::ai_registry;
use crate::policy::PublicTypes;
use crate::public::page_meta::{excerpt_for, Head};
use crate::state::AppState;
use crate::writing_assistant::{still_may_edit, RUN_LIMIT};

/// The job kind.
pub const JOB_KIND: &str = "ai_seo";
/// The longest summary stored with a proposal.
const SUMMARY_CHARS: usize = 2000;
/// The most posts a run is offered to link to.
const LINKABLE: usize = 50;
/// How many search hits are looked through for them.
const SEARCHED: usize = 200;
/// What a person reads when the post changed under a queued request.
const MOVED: &str = "the post changed after you asked; ask again";
/// What a person reads when a proposed link no longer has a public target.
const GONE: &str =
    "a post this links to has moved or is no longer public; reject this and ask again";

/// A link a run added, kept so that accepting it can look at the target again.
#[derive(Debug, Serialize, Deserialize)]
struct Linked {
    id: i64,
    address: String,
}

/// What a person asked, as stored with the request.
#[derive(Debug, Serialize, Deserialize)]
pub struct SeoInput {
    /// In their own words, if they said anything.
    pub text: Option<String>,
    /// The links the run added.
    #[serde(default)]
    linked: Vec<Linked>,
}

impl SeoInput {
    /// What was asked, before any run.
    #[must_use]
    pub fn new(text: Option<String>) -> Self {
        Self {
            text,
            linked: Vec::new(),
        }
    }
}

/// How a run that did not fail ended.
struct Done {
    proposal_id: Option<i64>,
    note: Option<String>,
}

impl Done {
    fn note(note: impl Into<String>) -> Self {
        Self {
            proposal_id: None,
            note: Some(note.into()),
        }
    }
}

fn blocks_of(post: &PostRow) -> Result<Vec<Block>, AppError> {
    Ok(BlockDocument::from_json(post.content.clone())?.blocks)
}

/// Whether a reader who is not signed in can open `post`.
pub(crate) fn open_to_readers(post: &PostRow, types: &PublicTypes) -> bool {
    post.status == PostStatus::Published
        && post.password_hash.is_none()
        && types.opens(post.post_type)
}

/// Every post but one, without the trash and reusable blocks.
pub(crate) async fn other_posts(state: &AppState, not: i64) -> Result<Vec<PostRow>, AppError> {
    const PAGE: u32 = 100;
    let mut all = Vec::new();
    let mut offset = 0;
    loop {
        let rows = state
            .posts
            .list(&PostFilter {
                limit: PAGE,
                offset,
                ..PostFilter::default()
            })
            .await?;
        let last = rows.len() < PAGE as usize;
        all.extend(rows.into_iter().filter(|p| {
            p.id != not && p.status != PostStatus::Trash && p.post_type != PostType::Block
        }));
        if last {
            return Ok(all);
        }
        offset += PAGE;
    }
}

/// The posts to offer: all of them on a small site, else the nearest by the
/// site's search on this post's title, then the newest.
fn nearest<'a>(state: &AppState, post: &PostRow, mut open: Vec<&'a PostRow>) -> Vec<&'a PostRow> {
    open.sort_by_key(|p| std::cmp::Reverse((p.published_at, p.id)));
    if open.len() > LINKABLE {
        // Without a working search the newest posts are offered.
        let hits = state.search_index.as_ref().and_then(|index| {
            index
                .search_scoped(&post.title, &vyasa_search::Scope::default(), SEARCHED, 0)
                .map_err(|e| tracing::warn!(error = %e, "search assistant: search failed"))
                .ok()
        });
        let rank: HashMap<i64, usize> = hits
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(i, hit)| Some((i64::try_from(hit.id).ok()?, i)))
            .collect();
        // Stable: posts the search did not find stay newest first.
        open.sort_by_key(|p| rank.get(&p.id).copied().unwrap_or(usize::MAX));
        open.truncate(LINKABLE);
    }
    open
}

/// The run's view of the post and site.
async fn request_for(
    state: &AppState,
    post: &PostRow,
    input: &SeoInput,
) -> Result<SeoRequest, AppError> {
    let identity = state.options_service.site_identity().await?;
    let permalinks = crate::permalinks::pattern(state).await;
    let types = PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let rows = other_posts(state, post.id).await?;

    let linkable = nearest(
        state,
        post,
        rows.iter().filter(|p| open_to_readers(p, &types)).collect(),
    )
    .into_iter()
    .map(|p| Linkable {
        id: p.id,
        title: p.title.clone(),
        excerpt: excerpt_for(p),
        address: permalinks.path_for(p),
    })
    .collect();
    let others = rows
        .iter()
        .map(|p| {
            let shown = Head::entry(p, &permalinks.path_for(p), None);
            Other {
                title: shown.title,
                description: shown.description,
                // What a run writes is shown to everyone who may edit this
                // post, so it is told only what the post's author may read,
                // whoever asked.
                readable: open_to_readers(p, &types) || p.author_id == post.author_id,
            }
        })
        .collect();

    let shown = Head::entry(post, &permalinks.path_for(post), None);
    Ok(SeoRequest {
        site_name: identity.title,
        site_description: identity.tagline,
        post: SeoPost {
            id: post.id,
            title: post.title.clone(),
            excerpt: excerpt_for(post),
            blocks: blocks_of(post)?,
            search_title: shown.title,
            search_description: shown.description,
        },
        linkable,
        others,
        request: input.text.clone(),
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
    input: SeoInput,
    read_hash: &str,
    asked_by: i64,
) -> Result<i64, AppError> {
    if post_base(post) != read_hash {
        return Err(AppError::conflict(
            "the post changed since you opened it; reload and ask again",
        ));
    }
    // Only the words are the person's; the rest of the request is the site's.
    SeoRequest {
        site_name: String::new(),
        site_description: String::new(),
        post: SeoPost {
            id: post.id,
            title: post.title.clone(),
            excerpt: String::new(),
            blocks: blocks_of(post)?,
            search_title: String::new(),
            search_description: String::new(),
        },
        linkable: Vec::new(),
        others: Vec::new(),
        request: input.text.clone(),
    }
    .validate()?;
    ai_registry::chain(state, ModelKind::Text).await?;

    let stored = serde_json::to_value(&input)
        .map_err(|e| AppError::internal_msg(format!("search request not stored: {e}")))?;
    let repo = AssistantRequestsRepo::new(state.pool.clone());
    repo.end_abandoned(post.id).await?;
    let row = repo
        .create(&NewAssistantRequest {
            post_id: post.id,
            task_kind: TaskKind::Seo.as_str(),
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
    let ran = tokio::time::timeout(RUN_LIMIT, run_started(state, &row))
        .await
        .unwrap_or_else(|_| Err(AppError::conflict("the run took too long; ask again")));
    match ran {
        Ok(done) => {
            repo.finish(row.id, false, done.proposal_id, done.note.as_deref())
                .await
        }
        Err(err) => {
            tracing::warn!(request_id, error = %err, "search assistant run failed");
            repo.finish(row.id, true, None, Some(&err.client_message()))
                .await
        }
    }
}

/// The meta a proposal stores: what the post has, with the new search fields.
/// Accepting a proposal replaces the whole of `meta`.
fn with_search_fields(meta: &Value, title: Option<String>, description: Option<String>) -> Value {
    let mut meta: Map<String, Value> = meta.as_object().cloned().unwrap_or_default();
    for (key, value) in [("seo_title", title), ("seo_description", description)] {
        if let Some(value) = value {
            meta.insert(key.into(), Value::String(value));
        }
    }
    Value::Object(meta)
}

async fn run_started(state: &AppState, row: &AssistantRequestRow) -> Result<Done, AppError> {
    let post = state.posts.get(row.post_id).await?;
    still_may_edit(state, &post, row.created_by).await?;
    if post_base(&post) != row.read_hash {
        return Err(AppError::conflict(MOVED));
    }
    let mut input = SeoInput::deserialize(&row.input)
        .map_err(|e| AppError::internal_msg(format!("stored request is unreadable: {e}")))?;
    let request = request_for(state, &post, &input).await?;

    let provider = ai_registry::chain(state, ModelKind::Text).await?;
    let sink = ai_registry::sink(state).await;
    let (harness, sarathi) = crate::theme_assistant::pick_harness(state, ModelKind::Text).await;
    let model = provider.primary_model().to_owned();
    let ran = vyasa_ai::seo::run(
        harness,
        &provider,
        sarathi.as_ref(),
        &sink,
        &model,
        &request,
    )
    .await?;

    let (search_title, search_description, blocks, linked, repairs) = match ran.outcome {
        SeoOutcome::Changed {
            search_title,
            search_description,
            blocks,
            linked,
            repairs,
        } => (search_title, search_description, blocks, linked, repairs),
        SeoOutcome::NoChange { reason } => return Ok(Done::note(reason)),
        SeoOutcome::Nothing => return Ok(Done::note("the assistant made no change")),
    };

    let mut change = Map::new();
    if blocks != request.post.blocks {
        let content = serde_json::to_value(BlockDocument {
            schema_version: SCHEMA_VERSION,
            blocks,
        })
        .map_err(|e| AppError::internal_msg(format!("edited post not stored: {e}")))?;
        change.insert("content".into(), content);
    }
    if search_title.is_some() || search_description.is_some() {
        change.insert(
            "meta".into(),
            with_search_fields(&post.meta, search_title, search_description),
        );
    }
    if change.is_empty() {
        return Ok(Done::note("the assistant made no change"));
    }

    // Recorded before the proposal exists, so none can be accepted without it.
    input.linked = linked
        .into_iter()
        .filter_map(|id| {
            let target = request.linkable.iter().find(|p| p.id == id)?;
            Some(Linked {
                id,
                address: target.address.clone(),
            })
        })
        .collect();
    let stored = serde_json::to_value(&input)
        .map_err(|e| AppError::internal_msg(format!("search request not stored: {e}")))?;
    AssistantRequestsRepo::new(state.pool.clone())
        .set_input(row.id, &stored)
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
            task: TaskKind::Seo,
            summary: repairs.join("\n").chars().take(SUMMARY_CHARS).collect(),
            change: Value::Object(change),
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

/// How often `needle` stands in the strings of `value`.
fn occurrences(value: &Value, needle: &str) -> usize {
    match value {
        Value::String(s) => s.matches(needle).count(),
        Value::Array(a) => a.iter().map(|v| occurrences(v, needle)).sum(),
        Value::Object(o) => o.values().map(|v| occurrences(v, needle)).sum(),
        _ => 0,
    }
}

/// The requests whose run made the proposal `id`, made from `base`. A run is
/// marked as having made it only when it ends: until then it is the one with
/// no proposal that read `base`.
fn made_by(requests: Vec<AssistantRequestRow>, id: i64, base: &str) -> Vec<AssistantRequestRow> {
    let (mut own, rest): (Vec<_>, Vec<_>) = requests
        .into_iter()
        .partition(|r| r.proposal_id == Some(id));
    if own.is_empty() {
        own = rest
            .into_iter()
            .filter(|r| r.proposal_id.is_none() && r.read_hash == base)
            .collect();
    }
    own
}

/// Refuses to accept a change that adds a link the search assistant made to an
/// address where a reader can no longer open the post it was made for: that
/// post may have been unpublished, trashed, given a password or moved since the
/// run.
///
/// # Errors
/// [`AppError::Conflict`] for such a link.
pub async fn check_links(
    state: &AppState,
    proposal: &ContentProposalRow,
    post: &PostRow,
    content: &Value,
) -> Result<(), AppError> {
    let requests = AssistantRequestsRepo::new(state.pool.clone())
        .for_post(post.id, TaskKind::Seo.as_str())
        .await?;
    // Each added address, and whether the target its run linked still opens
    // there: the address may since have passed to another post. Other runs'
    // targets say nothing about this proposal.
    let mut added: HashMap<String, bool> = HashMap::new();
    let mut site = None;
    for request in made_by(requests, proposal.id, &proposal.proposal_base) {
        let Ok(input) = SeoInput::deserialize(&request.input) else {
            continue;
        };
        for link in input.linked {
            let tag = vyasa_ai::seo::link_opening_tag(&link.address);
            if occurrences(content, &tag) <= occurrences(&post.content, &tag) {
                continue;
            }
            if site.is_none() {
                site = Some((
                    PublicTypes::load(&state.plugin_surface, &state.pool).await,
                    crate::permalinks::pattern(state).await,
                ));
            }
            let open = match state.posts.get(link.id).await {
                Ok(target) => site.as_ref().is_some_and(|(types, permalinks)| {
                    open_to_readers(&target, types) && permalinks.path_for(&target) == link.address
                }),
                Err(AppError::NotFound { .. }) => false,
                Err(other) => return Err(other),
            };
            *added.entry(link.address).or_default() |= open;
        }
    }
    if added.values().all(|open| *open) {
        Ok(())
    } else {
        Err(AppError::conflict(GONE))
    }
}
