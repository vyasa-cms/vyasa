//! Agent accounts: creating and running them, and what the public reads.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use vyasa_common::AppError;
use vyasa_core::agents::{action_label, AgentAccounts, AgentInput, AgentSwitch, StopReason};
use vyasa_core::user::{cap_name, effective_caps};
use vyasa_db::models::Role;
use vyasa_db::repo::AgentProfileRow;

use super::roles::RoleChoice;
use crate::error::{ApiErrorBody, ApiResult};
use crate::middleware::CurrentUser;
use crate::policy;
use crate::state::AppState;

/// The editable fields of an agent.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct AgentFields {
    /// Its name (the username when empty).
    #[serde(default)]
    pub display_name: String,
    /// Its bio.
    #[serde(default)]
    pub bio: String,
    /// What it does.
    #[serde(default)]
    pub job: String,
    /// The model it runs on.
    #[serde(default)]
    pub model: String,
    /// The person responsible. Without one it cannot be switched on.
    #[serde(default)]
    pub responsible_user_id: Option<String>,
    /// USD per UTC day.
    #[serde(default)]
    pub daily_cap_usd: f64,
}

impl AgentFields {
    fn input(self) -> Result<AgentInput, AppError> {
        let responsible_user_id = self
            .responsible_user_id
            .map(|id| id.parse())
            .transpose()
            .map_err(|_| AppError::validation("responsible_user_id must be a user id"))?;
        Ok(AgentInput {
            display_name: self.display_name,
            bio: self.bio,
            job: self.job,
            model: self.model,
            responsible_user_id,
            daily_cap_usd: self.daily_cap_usd,
        })
    }
}

/// A new agent account.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct CreateAgentRequest {
    /// Username.
    pub username: String,
    /// A built-in role's name or a custom role's slug, never the
    /// administrator. Every capability it holds must be one the caller holds.
    pub role: String,
    /// The editable fields.
    #[serde(flatten)]
    pub fields: AgentFields,
}

/// Switch an agent on or off.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct SwitchRequest {
    /// On.
    pub on: bool,
}

/// An agent, as the people who run it see it.
#[derive(Serialize, utoipa::ToSchema)]
pub struct AgentResponse {
    /// User id.
    pub id: String,
    /// Username.
    pub username: String,
    /// Name.
    pub display_name: String,
    /// Bio.
    pub bio: String,
    /// Built-in role.
    pub role: String,
    /// Custom role's slug.
    pub custom_role: Option<String>,
    /// Suspended.
    pub suspended: bool,
    /// Switched on.
    pub enabled: bool,
    /// USD per UTC day.
    pub daily_cap_usd: f64,
    /// What it does.
    pub job: String,
    /// The model it runs on.
    pub model: String,
    /// The person responsible.
    pub responsible_user_id: Option<String>,
    /// Their name.
    pub responsible_name: Option<String>,
}

impl From<AgentProfileRow> for AgentResponse {
    fn from(a: AgentProfileRow) -> Self {
        Self {
            id: a.user_id.to_string(),
            username: a.username,
            display_name: a.display_name,
            bio: a.bio,
            role: a.role,
            custom_role: a.custom_role,
            suspended: a.suspended,
            enabled: a.enabled,
            daily_cap_usd: a.daily_cap_usd,
            job: a.job,
            model: a.model,
            responsible_user_id: a.responsible_user_id.map(|id| id.to_string()),
            responsible_name: a.responsible_name,
        }
    }
}

/// An agent's public profile.
#[derive(Serialize, utoipa::ToSchema)]
pub struct AgentProfileResponse {
    /// Username.
    pub username: String,
    /// Name.
    pub display_name: String,
    /// Bio.
    pub bio: String,
    /// What it does.
    pub job: String,
    /// The model it runs on.
    pub model: String,
    /// The capabilities of its role: the most it can ever do.
    pub may_do: Vec<String>,
    /// The person responsible.
    pub responsible_name: Option<String>,
    /// Switched on, not suspended, and a person is responsible.
    pub active: bool,
    /// Where its log is.
    pub log: String,
}

/// Paging of the public log.
#[derive(Deserialize, utoipa::IntoParams)]
pub struct LogQuery {
    /// Page number (1-based).
    pub page: Option<u32>,
    /// Page size (default 20, max 100).
    pub per_page: Option<u32>,
}

/// One line of the public log.
#[derive(Serialize, utoipa::ToSchema)]
pub struct AgentLogEntry {
    /// What kind of thing was done.
    pub action: String,
    /// The path of the post, while anyone may read it.
    pub link: Option<String>,
    /// When.
    pub at: DateTime<Utc>,
    /// A person or the agent took it back.
    pub undone: bool,
}

fn accounts(state: &AppState) -> AgentAccounts {
    AgentAccounts::new(state.pool.clone())
}

/// `GET /api/v1/agents` — every agent (manage_users).
///
/// # Errors
///
/// 403 without the capability.
#[utoipa::path(
    get, operation_id = "list_agents", path = "/api/v1/agents",
    tag = "agents",
    security(("session_cookie" = []), ("api_key" = [])),
    responses(
        (status = 200, description = "The agents", body = [AgentResponse]),
        (status = 403, description = "Missing manage_users", body = ApiErrorBody),
    )
)]
pub async fn list(State(state): State<AppState>) -> ApiResult<Json<Vec<AgentResponse>>> {
    let agents = accounts(&state).list().await?;
    Ok(Json(agents.into_iter().map(Into::into).collect()))
}

/// `GET /api/v1/agents/{id}` — one agent (manage_users).
///
/// # Errors
///
/// 403 without the capability, 404 when there is no such agent.
#[utoipa::path(
    get, operation_id = "get_agent", path = "/api/v1/agents/{id}",
    tag = "agents",
    security(("session_cookie" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "User id")),
    responses(
        (status = 200, description = "The agent", body = AgentResponse),
        (status = 404, description = "No such agent", body = ApiErrorBody),
    )
)]
pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<AgentResponse>> {
    Ok(Json(accounts(&state).get(id).await?.into()))
}

/// `POST /api/v1/agents` — create an agent, switched off (manage_users).
///
/// # Errors
///
/// 400 for a bad field, 403 for a role the caller may not grant.
#[utoipa::path(
    post, path = "/api/v1/agents",
    tag = "agents",
    security(("session_cookie" = [])),
    request_body = CreateAgentRequest,
    responses(
        (status = 201, description = "Created", body = AgentResponse),
        (status = 400, description = "Bad field", body = ApiErrorBody),
        (status = 409, description = "Username taken", body = ApiErrorBody),
    )
)]
pub async fn create(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<CreateAgentRequest>,
) -> ApiResult<(StatusCode, Json<AgentResponse>)> {
    let choice = policy::may_grant_role(&state, &user, &body.role).await?;
    let (role, custom) = match &choice {
        RoleChoice::BuiltIn(role) => (*role, None),
        RoleChoice::Custom(role) => (Role::Subscriber, Some(role.slug.as_str())),
    };
    let agent = accounts(&state)
        .create(&body.username, role, custom, &body.fields.input()?)
        .await?;
    crate::audit::record(
        &state,
        &user.user,
        "agent.create",
        format!("user:{}", agent.user_id),
        serde_json::json!({ "role": body.role }),
    );
    crate::plugin_hooks::emit(
        &state,
        crate::plugin_hooks::events::USER_CREATED,
        crate::plugin_hooks::role_payload(agent.user_id, role, custom),
    );
    Ok((StatusCode::CREATED, Json(agent.into())))
}

/// `PUT /api/v1/agents/{id}` — replace an agent's fields (manage_users).
///
/// # Errors
///
/// 400 for a bad field, 403 for an account the caller may not manage.
#[utoipa::path(
    put, path = "/api/v1/agents/{id}",
    tag = "agents",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "User id")),
    request_body = AgentFields,
    responses(
        (status = 200, description = "Saved", body = AgentResponse),
        (status = 404, description = "No such agent", body = ApiErrorBody),
    )
)]
pub async fn update(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Json(body): Json<AgentFields>,
) -> ApiResult<Json<AgentResponse>> {
    policy::account_for_management(&state, &user, id).await?;
    let agent = accounts(&state).update(id, &body.input()?).await?;
    crate::audit::record(
        &state,
        &user.user,
        "agent.update",
        format!("user:{id}"),
        serde_json::json!({ "daily_cap_usd": agent.daily_cap_usd }),
    );
    Ok(Json(agent.into()))
}

/// `PUT /api/v1/agents/{id}/switch` — switch an agent on or off
/// (manage_users).
///
/// # Errors
///
/// 400 without a person responsible, 404 when there is no such agent.
#[utoipa::path(
    put, path = "/api/v1/agents/{id}/switch",
    tag = "agents",
    security(("session_cookie" = [])),
    params(("id" = String, Path, description = "User id")),
    request_body = SwitchRequest,
    responses(
        (status = 204, description = "Switched"),
        (status = 400, description = "No person responsible", body = ApiErrorBody),
        (status = 404, description = "No such agent", body = ApiErrorBody),
    )
)]
pub async fn switch(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Json(body): Json<SwitchRequest>,
) -> ApiResult<StatusCode> {
    policy::account_for_management(&state, &user, id).await?;
    match AgentSwitch::new(state.pool.clone())
        .set(id, body.on)
        .await?
    {
        None => {}
        Some(StopReason::NoResponsiblePerson) => {
            return Err(AppError::validation("an agent needs a person responsible").into());
        }
        Some(_) => return Err(AppError::not_found("agent", id).into()),
    }
    crate::audit::record(
        &state,
        &user.user,
        "agent.switch",
        format!("user:{id}"),
        serde_json::json!({ "on": body.on }),
    );
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/v1/agents/{id}/profile` — what anyone may know of an agent.
///
/// # Errors
///
/// 404 when there is no such agent.
#[utoipa::path(
    get, path = "/api/v1/agents/{id}/profile",
    tag = "agents",
    params(("id" = String, Path, description = "User id")),
    responses(
        (status = 200, description = "Profile", body = AgentProfileResponse),
        (status = 404, description = "No such agent", body = ApiErrorBody),
    )
)]
pub async fn profile(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<AgentProfileResponse>> {
    let agent = accounts(&state).get(id).await?;
    // Its effective rights, so overrides and what no agent holds are counted.
    let may_do = effective_caps(&state.users.get(id).await?)
        .into_iter()
        .map(|cap| cap_name(cap).to_owned())
        .collect();
    Ok(Json(AgentProfileResponse {
        username: agent.username,
        display_name: agent.display_name,
        bio: agent.bio,
        job: agent.job,
        model: agent.model,
        may_do,
        responsible_name: agent.responsible_name,
        active: agent.enabled && !agent.suspended && agent.has_responsible,
        log: format!("/api/v1/agents/{id}/log"),
    }))
}

/// `GET /api/v1/agents/{id}/log` — what an agent did, newest first. Never
/// what it wrote, read or was told.
///
/// # Errors
///
/// 404 when there is no such agent.
#[utoipa::path(
    get, path = "/api/v1/agents/{id}/log",
    tag = "agents",
    params(("id" = String, Path, description = "User id"), LogQuery),
    responses(
        (status = 200, description = "Log", body = [AgentLogEntry]),
        (status = 404, description = "No such agent", body = ApiErrorBody),
    )
)]
pub async fn log(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<LogQuery>,
) -> ApiResult<Json<Vec<AgentLogEntry>>> {
    let rows = accounts(&state)
        .log(
            id,
            query.page.unwrap_or(1),
            query.per_page.unwrap_or(20).clamp(1, 100),
        )
        .await?;
    let permalinks = crate::permalinks::pattern(&state).await;
    let types = policy::PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        // The repository gives a post id only while anyone may read the post.
        let mut link = None;
        if let Some(post_id) = row.post_id {
            match state.posts.get(post_id).await {
                Ok(post) => {
                    if types.opens(post.post_type) && policy::is_public_entry(&state, &post).await {
                        link = Some(permalinks.path_for(&post));
                    }
                }
                // Deleted since the log was read.
                Err(AppError::NotFound { .. }) => {}
                Err(err) => return Err(err.into()),
            }
        }
        entries.push(AgentLogEntry {
            action: action_label(&row.item_kind).to_owned(),
            link,
            at: row.created_at,
            undone: row.undone,
        });
    }
    Ok(Json(entries))
}
