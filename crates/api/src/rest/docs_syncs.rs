//! Docs syncs. Behind `VYASA_CMS_ASSISTANT`: with it off every route here
//! answers `404`.
//!
//! A docs sync reports the links that a changed docs version broke. It
//! changes nothing. A report covers every author's pages, so it needs
//! `edit_others_posts` and a signed-in person, not an API key.

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use vyasa_common::AppError;
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::{DocsSyncRow, DocsSyncsRepo, PostsRepo};

use crate::error::{ApiError, ApiErrorBody, ApiResult};
use crate::middleware::CurrentUser;
use crate::state::AppState;

/// Findings per page unless asked for fewer or more.
const PAGE: i64 = 100;
/// Most findings per page.
const MOST: i64 = 500;
/// What a finding can be.
const KINDS: [&str; 2] = ["moved_link", "gone_link"];

/// The docs sync that was queued.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DocsSyncQueuedResponse {
    /// Ask for the report with this id.
    pub id: String,
}

/// One docs sync.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DocsSyncSummary {
    /// Its id.
    pub id: String,
    /// `running`, `done`, `failed` or `cancelled`.
    pub status: String,
    /// When it was asked for.
    pub created_at: DateTime<Utc>,
    /// When it ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Docs versions found changed. With none, no entry is read.
    pub changes: i32,
    /// Entries read.
    pub entries: i32,
    /// Why it failed, or what a finished one did not check.
    pub note: Option<String>,
}

impl From<DocsSyncRow> for DocsSyncSummary {
    fn from(row: DocsSyncRow) -> Self {
        Self {
            id: row.id.to_string(),
            status: row.status,
            created_at: row.created_at,
            finished_at: row.finished_at,
            changes: row.changes,
            entries: row.entries,
            note: row.error,
        }
    }
}

/// A docs sync with what it found.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DocsSyncResponse {
    /// The docs sync.
    #[serde(flatten)]
    pub sync: DocsSyncSummary,
    /// Findings per kind.
    pub counts: BTreeMap<String, i64>,
}

/// One broken link.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DocsSyncFinding {
    /// Its id.
    pub id: String,
    /// `moved_link` or `gone_link`.
    pub kind: String,
    /// The entry that holds the link.
    pub post_id: Option<String>,
    /// The menu item that holds it.
    pub menu_item_id: Option<String>,
    /// Where the block is: its index, then the index inside it, and so on.
    #[schema(value_type = Vec<usize>)]
    pub block: Value,
    /// The address as written. Plain text written by people.
    pub href: String,
    /// The link's text; empty for a menu item. Plain text written by people.
    pub link_text: String,
    /// Where the page is now.
    pub target: Option<String>,
    /// A person has to see to it: a button whose page is gone.
    pub flag: bool,
    /// The entry or menu item changed or went away since it was read.
    pub stale: bool,
}

/// Findings, in the order found.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DocsSyncFindingsResponse {
    /// This page of findings.
    pub findings: Vec<DocsSyncFinding>,
    /// Pass as `after` for the next page. Missing on the last one.
    pub next: Option<String>,
}

/// Which findings to show.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
pub struct DocsSyncFindingsQuery {
    /// Only this kind.
    pub kind: Option<String>,
    /// Only this entry.
    #[param(value_type = Option<String>)]
    pub post_id: Option<i64>,
    /// Findings after this id.
    #[param(value_type = Option<String>)]
    pub after: Option<i64>,
    /// How many, at most 500 (100 if not given).
    pub limit: Option<i64>,
}

fn repo(state: &AppState) -> ApiResult<DocsSyncsRepo> {
    if state.config.cms_assistant {
        Ok(DocsSyncsRepo::new(state.pool.clone()))
    } else {
        Err(ApiError(AppError::not_found("route", "site assistant")))
    }
}

/// Look for links that a changed docs version broke.
///
/// Answers `202` at once; read the report with `GET /api/v1/docs-syncs/{id}`.
/// One docs sync runs at a time. The first one only notes what the docs hold,
/// unless a docs bundle channel still has its previous bundle to compare with.
#[utoipa::path(post, path = "/api/v1/docs-syncs", tag = "assistant",
    operation_id = "docs_sync_start",
    security(("session_cookie" = [])),
    responses(
        (status = 202, body = DocsSyncQueuedResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody)))]
pub async fn start(
    State(state): State<AppState>,
    current: CurrentUser,
) -> ApiResult<(StatusCode, Json<DocsSyncQueuedResponse>)> {
    let repo = repo(&state)?;
    let Some(row) = repo.start(Some(current.user.id)).await? else {
        return Err(ApiError(AppError::conflict(
            "a docs sync is already running",
        )));
    };
    let payload = json!({ "sync_id": row.id });
    let kind = crate::docs_sync::JOB_KIND;
    if let Err(err) = vyasa_jobs::queue::enqueue(&state.pool, kind, payload, None).await {
        repo.fail(row.id, "the docs sync could not be queued")
            .await?;
        return Err(ApiError(err));
    }
    state.publisher_notify.notify_one();
    let queued = DocsSyncQueuedResponse {
        id: row.id.to_string(),
    };
    Ok((StatusCode::ACCEPTED, Json(queued)))
}

/// The last docs syncs, newest first.
#[utoipa::path(get, path = "/api/v1/docs-syncs", tag = "assistant",
    operation_id = "docs_sync_list",
    security(("session_cookie" = [])),
    responses(
        (status = 200, body = Vec<DocsSyncSummary>),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody)))]
pub async fn list(
    State(state): State<AppState>,
    _current: CurrentUser,
) -> ApiResult<Json<Vec<DocsSyncSummary>>> {
    let rows = repo(&state)?.list().await?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

/// One docs sync and how many findings it has of each kind.
#[utoipa::path(get, path = "/api/v1/docs-syncs/{id}", tag = "assistant",
    operation_id = "docs_sync_get",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "The docs sync's id")),
    responses(
        (status = 200, body = DocsSyncResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody)))]
pub async fn get(
    State(state): State<AppState>,
    _current: CurrentUser,
    Path(id): Path<i64>,
) -> ApiResult<Json<DocsSyncResponse>> {
    let repo = repo(&state)?;
    let row = repo.get(id).await?;
    Ok(Json(DocsSyncResponse {
        counts: repo.counts(id).await?.into_iter().collect(),
        sync: row.into(),
    }))
}

/// What a docs sync found.
#[utoipa::path(get, path = "/api/v1/docs-syncs/{id}/findings", tag = "assistant",
    operation_id = "docs_sync_findings",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "The docs sync's id"), DocsSyncFindingsQuery),
    responses(
        (status = 200, body = DocsSyncFindingsResponse),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 400, body = ApiErrorBody)))]
pub async fn findings(
    State(state): State<AppState>,
    _current: CurrentUser,
    Path(id): Path<i64>,
    Query(query): Query<DocsSyncFindingsQuery>,
) -> ApiResult<Json<DocsSyncFindingsResponse>> {
    let repo = repo(&state)?;
    repo.get(id).await?;
    if let Some(kind) = query.kind.as_deref() {
        if !KINDS.contains(&kind) {
            return Err(AppError::validation(format!("no finding is called {kind}")).into());
        }
    }
    let limit = query.limit.unwrap_or(PAGE).clamp(1, MOST);
    // One row more than asked for says whether another page follows.
    let kind = query.kind.as_deref();
    let mut rows = repo
        .findings(id, kind, query.post_id, query.after, limit + 1)
        .await?;
    let asked = usize::try_from(limit).unwrap_or(usize::MAX);
    let more = rows.len() > asked;
    rows.truncate(asked);
    let next = rows.last().filter(|_| more).map(|row| row.id.to_string());
    // The entries and menu items named here, as they are now.
    let named: Vec<i64> = rows.iter().filter_map(|row| row.post_id).collect();
    let as_read: HashMap<i64, String> = PostsRepo::new(state.pool.clone())
        .get_many(&named)
        .await?
        .into_iter()
        .map(|post| (post.id, post_base(&post)))
        .collect();
    let mut urls: HashMap<i64, String> = HashMap::new();
    if rows.iter().any(|row| row.menu_item_id.is_some()) {
        for menu in state.menus.list().await? {
            let items = state.menus.items(menu.id).await?;
            urls.extend(items.into_iter().map(|item| (item.id, item.url)));
        }
    }
    let findings = rows
        .into_iter()
        .map(|row| {
            let outdated = match (row.post_id, row.menu_item_id) {
                (Some(post), _) => as_read.get(&post) != row.read_hash.as_ref(),
                (None, Some(item)) => urls.get(&item) != Some(&row.href),
                // Its entry or menu item was deleted.
                (None, None) => true,
            };
            DocsSyncFinding {
                id: row.id.to_string(),
                kind: row.kind,
                post_id: row.post_id.map(|id| id.to_string()),
                menu_item_id: row.menu_item_id.map(|id| id.to_string()),
                block: row.block,
                href: row.href,
                link_text: row.link_text,
                target: row.target,
                flag: row.flag,
                stale: outdated,
            }
        })
        .collect();
    Ok(Json(DocsSyncFindingsResponse { findings, next }))
}

/// Stop a running docs sync. It keeps no findings.
#[utoipa::path(post, path = "/api/v1/docs-syncs/{id}/cancel", tag = "assistant",
    operation_id = "docs_sync_cancel",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "The docs sync's id")),
    responses(
        (status = 204, description = "Cancelled"),
        (status = 403, body = ApiErrorBody),
        (status = 404, body = ApiErrorBody),
        (status = 409, body = ApiErrorBody)))]
pub async fn cancel(
    State(state): State<AppState>,
    _current: CurrentUser,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let repo = repo(&state)?;
    repo.get(id).await?;
    if repo.cancel(id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(AppError::conflict("the docs sync is not running")))
    }
}
