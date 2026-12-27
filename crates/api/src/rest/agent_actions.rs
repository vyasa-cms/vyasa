//! The agent action log for people, and taking an action back.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::HeaderMap;
use axum::{Extension, Json};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use vyasa_common::AppError;
use vyasa_core::agents::{
    action_label, AgentActions, Comment, Post, PostTerms, Term, Undo, UndoRefusal, Undoable,
    UNDO_DAYS,
};
use vyasa_core::events;
use vyasa_core::user::Capability;
use vyasa_db::content_models::{CommentStatus, PostRow, PostStatus};
use vyasa_db::repo::agent_actions::AgentActionListRow;

use super::agents::LogQuery;
use crate::error::{ApiErrorBody, ApiResult};
use crate::middleware::Principal;
use crate::policy;
use crate::state::AppState;

/// One write by an agent, as a person who may act on it sees it.
#[derive(Serialize, utoipa::ToSchema)]
pub struct AgentActionResponse {
    /// Action id.
    pub id: String,
    /// The agent's user id.
    pub agent_user_id: String,
    /// The agent's name.
    pub agent_name: String,
    /// The tool that wrote.
    pub tool: String,
    /// What kind of thing was done.
    pub action: String,
    /// Which kind of item: `post`, `post_terms`, `term` or `comment`.
    pub item_kind: String,
    /// The item.
    pub item_id: String,
    /// When.
    pub at: DateTime<Utc>,
    /// When it was undone.
    pub undone_at: Option<DateTime<Utc>>,
    /// Not undone yet and recent enough. The undo still refuses when the item
    /// has changed since.
    pub undoable: bool,
}

impl From<AgentActionListRow> for AgentActionResponse {
    fn from(row: AgentActionListRow) -> Self {
        let a = row.action;
        Self {
            id: a.id.to_string(),
            agent_user_id: a.agent_user_id.to_string(),
            agent_name: row.agent_name,
            tool: a.tool,
            action: action_label(&a.item_kind).to_owned(),
            item_id: a.item_id.to_string(),
            item_kind: a.item_kind,
            at: a.created_at,
            undone_at: a.undone_at,
            undoable: a.undone_at.is_none()
                && Utc::now() - a.created_at < Duration::days(UNDO_DAYS),
        }
    }
}

/// The capability a change to an item of `kind` needs.
fn capability(kind: &str) -> Option<Capability> {
    match kind {
        k if k == Post::KIND || k == PostTerms::KIND => Some(Capability::EditPosts),
        k if k == Term::KIND => Some(Capability::ManageCategories),
        k if k == Comment::KIND => Some(Capability::ModerateComments),
        _ => None,
    }
}

fn actions(state: &AppState) -> AgentActions {
    AgentActions::new(state.pool.clone())
}

/// `GET /api/v1/agent-actions` — what agents did to the kinds of item the
/// caller may change, newest first. Without `edit_others`, actions on posts are
/// only those on the caller's own.
///
/// # Errors
///
/// 401 or 403 without `edit_posts`.
#[utoipa::path(
    get, operation_id = "list_agent_actions", path = "/api/v1/agent-actions",
    tag = "agents",
    security(("session_cookie" = []), ("api_key" = [])),
    params(LogQuery),
    responses(
        (status = 200, description = "The actions", body = [AgentActionResponse]),
        (status = 403, description = "Missing edit_posts", body = ApiErrorBody),
    )
)]
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<LogQuery>,
) -> ApiResult<Json<Vec<AgentActionResponse>>> {
    let kinds: Vec<&str> = [Post::KIND, PostTerms::KIND, Term::KIND, Comment::KIND]
        .into_iter()
        .filter(|kind| capability(kind).is_some_and(|cap| principal.ensure(cap).is_ok()))
        .collect();
    let per_page = query.per_page.unwrap_or(20).clamp(1, 100);
    let author = principal
        .ensure(Capability::EditOthers)
        .is_err()
        .then(|| principal.user().id);
    let rows = actions(&state)
        .list(&kinds, author, query.page.unwrap_or(1), per_page)
        .await?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

/// Refuses unless the caller could make this change by hand. Returns the
/// entry as it is now, when the action is on one.
async fn may_undo(
    state: &AppState,
    principal: &Principal,
    row: &AgentActionListRow,
) -> ApiResult<Option<PostRow>> {
    let action = &row.action;
    let cap = capability(&action.item_kind)
        .ok_or_else(|| AppError::conflict("this kind of action cannot be undone"))?;
    principal.ensure(cap)?;
    if action.item_kind != Post::KIND && action.item_kind != PostTerms::KIND {
        return Ok(None);
    }
    let post = match policy::post_for_edit(state, principal, action.item_id).await {
        Ok(post) => post,
        // The undo answers that it is gone, to someone who may know that.
        Err(crate::error::ApiError(AppError::NotFound { .. }))
            if principal.ensure(Capability::EditOthers).is_ok() =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    if action.item_kind == Post::KIND {
        let back_to = action
            .before
            .as_ref()
            .and_then(|before| before["status"].as_str());
        if matches!(back_to, Some("published" | "scheduled"))
            && back_to != Some(post.status.as_str())
        {
            principal.ensure(Capability::PublishPosts)?;
        }
        super::posts::refuse_managed(state, &[post.id]).await?;
    }
    Ok(Some(post))
}

/// What a direct write of the same change does after it commits.
async fn after_undo(state: &AppState, by: i64, before: PostRow) -> ApiResult<()> {
    let after = state.posts.get(before.id).await?;
    let was_public = before.status == PostStatus::Published;
    let prior_path = was_public.then(|| before.path.clone().unwrap_or_else(|| before.slug.clone()));
    match after.status {
        PostStatus::Published if !was_public => {
            events::emit_published(after.id, after.author_id);
        }
        PostStatus::Trash if before.status != PostStatus::Trash => {
            events::emit_trashed(after.id, was_public, prior_path);
        }
        _ if before.status == PostStatus::Trash => events::emit_restored(after.id),
        _ => events::emit_updated(after.id, was_public, prior_path),
    }
    // The pages below a moved one moved with it; purge every page.
    if before.path != after.path {
        events::emit(events::Event::MenuChanged);
    }
    crate::post_workflow::after_save(state, by, Some(&before), &after).await;
    Ok(())
}

/// Announces a comment an undo made public again, as moderation does.
async fn comment_restored(state: &AppState, id: i64) -> ApiResult<()> {
    let comment = state.comments.get(id).await?;
    if comment.status == CommentStatus::Approved {
        events::emit_comment_approved(comment.id, comment.post_id);
        crate::plugin_hooks::emit(
            state,
            crate::plugin_hooks::events::COMMENT_APPROVED,
            serde_json::json!({ "comment_id": comment.id, "post_id": comment.post_id }),
        );
    }
    Ok(())
}

/// `POST /api/v1/agent-actions/{id}/undo` — put back what the action
/// changed, under the rights the same change needs by hand.
///
/// # Errors
///
/// 403 without those rights, 404 for an unknown action, 409 when it can no
/// longer be undone.
#[utoipa::path(
    post, operation_id = "undo_agent_action", path = "/api/v1/agent-actions/{id}/undo",
    tag = "agents",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Action id")),
    responses(
        (status = 200, description = "Undone", body = AgentActionResponse),
        (status = 403, description = "The caller may not make this change", body = ApiErrorBody),
        (status = 404, description = "No such action", body = ApiErrorBody),
        (status = 409, description = "It can no longer be undone", body = ApiErrorBody),
    )
)]
pub async fn undo(
    State(state): State<AppState>,
    principal: Principal,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> ApiResult<Json<AgentActionResponse>> {
    let actions = actions(&state);
    let row = actions.get(id).await?;
    let post = may_undo(&state, &principal, &row).await?;
    let ip = crate::client_ip::resolve(
        peer.map(|Extension(ConnectInfo(address))| address.ip()),
        &headers,
        &state.config.trusted_proxies,
        state.config.trust_cf_connecting_ip,
    )
    .map(|ip| ip.to_string())
    .unwrap_or_default();
    let by = principal.user().id;
    if let Undo::Refused(why) = actions.undo(id, by, &ip).await? {
        return Err(refusal(why).into());
    }
    let kind = row.action.item_kind.as_str();
    match post {
        Some(before) if kind == Post::KIND => {
            after_undo(&state, by, before).await?;
        }
        // The post itself is unchanged; its indexed terms and pages are not.
        Some(before) if kind == PostTerms::KIND => {
            let was_public = before.status == PostStatus::Published;
            let path =
                was_public.then(|| before.path.clone().unwrap_or_else(|| before.slug.clone()));
            events::emit_updated(before.id, was_public, path);
        }
        _ if kind == Comment::KIND => {
            super::comments::purge_entry_pages(&state).await;
            comment_restored(&state, row.action.item_id).await?;
        }
        // Term names show on the pages of the entries that carry them.
        _ if kind == Term::KIND => super::comments::purge_entry_pages(&state).await,
        _ => {}
    }
    Ok(Json(actions.get(id).await?.into()))
}

fn refusal(why: UndoRefusal) -> AppError {
    let message = match why {
        UndoRefusal::NotAPerson => {
            return AppError::forbidden("only an active person can undo an action");
        }
        UndoRefusal::AlreadyUndone => "this action was already undone",
        UndoRefusal::Expired => "this action is too old to undo",
        UndoRefusal::Changed => "the item has changed since the action",
        UndoRefusal::Gone => "the item no longer exists",
        UndoRefusal::InUse => "the item is in use now",
        UndoRefusal::UnknownKind => "this kind of action cannot be undone",
    };
    AppError::conflict(message)
}
