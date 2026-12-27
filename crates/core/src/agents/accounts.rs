//! Creating and editing agent accounts, and what the public may read of one.

use sqlx::PgPool;
use vyasa_common::AppError;
use vyasa_db::models::Role;
use vyasa_db::repo::{AgentDetails, AgentLogRow, AgentProfileRow, AgentsRepo, NewAgent, UsersRepo};

use crate::user::service::derived_username;

/// What a person writes about an agent.
#[derive(Debug, Clone)]
pub struct AgentInput {
    /// Its name.
    pub display_name: String,
    /// Its bio.
    pub bio: String,
    /// What it does.
    pub job: String,
    /// The model it runs on.
    pub model: String,
    /// The person responsible. Without one the agent cannot be switched on.
    pub responsible_user_id: Option<i64>,
    /// USD per UTC day.
    pub daily_cap_usd: f64,
}

/// The public name of an action on an item of `item_kind`. Fixed text: a
/// tool's own name or input never reaches the public log.
#[must_use]
pub fn action_label(item_kind: &str) -> &'static str {
    match item_kind {
        "post" => "wrote or edited a post",
        "post_terms" => "changed a post's categories or tags",
        "term" => "edited a category or tag",
        "comment" => "moderated a comment",
        _ => "changed something",
    }
}

/// Agent accounts. Who may call this is the caller's to decide.
#[derive(Debug, Clone)]
pub struct AgentAccounts {
    repo: AgentsRepo,
    users: UsersRepo,
}

impl AgentAccounts {
    /// Creates the service.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            repo: AgentsRepo::new(pool.clone()),
            users: UsersRepo::new(pool),
        }
    }

    /// Creates an agent, switched off. With `custom_role` the built-in role
    /// is `subscriber` and `role` is not used.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Validation`] for the administrator role or a bad
    /// field, [`AppError::Conflict`] when the username is taken,
    /// [`AppError::NotFound`] when there is no such custom role and
    /// [`AppError::Db`] on database failure.
    pub async fn create(
        &self,
        username: &str,
        role: Role,
        custom_role: Option<&str>,
        input: &AgentInput,
    ) -> Result<AgentProfileRow, AppError> {
        let role = if custom_role.is_some() {
            Role::Subscriber
        } else {
            role
        };
        if role == Role::Admin {
            return Err(AppError::validation("an agent cannot be an administrator"));
        }
        let username = derived_username(Some(username), "")?;
        let details = self.checked(input, &username).await?;
        let id = vyasa_common::next_id_i64();
        self.repo
            .create(&NewAgent {
                id,
                // Reserved by RFC 2606: no mail to it is ever delivered.
                email: &format!("{username}@agents.invalid"),
                username: &username,
                role: role.as_str(),
                custom_role,
                details,
            })
            .await?;
        self.get(id).await
    }

    /// Replaces the editable fields. Removing the person responsible
    /// switches the agent off.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when the account is no agent,
    /// [`AppError::Validation`] for a bad field and [`AppError::Db`] on
    /// database failure.
    pub async fn update(&self, id: i64, input: &AgentInput) -> Result<AgentProfileRow, AppError> {
        let username = self.get(id).await?.username;
        let details = self.checked(input, &username).await?;
        if !self.repo.update(id, &details).await? {
            return Err(AppError::not_found("agent", id));
        }
        self.get(id).await
    }

    /// One agent.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when the account is no agent and
    /// [`AppError::Db`] on database failure.
    pub async fn get(&self, id: i64) -> Result<AgentProfileRow, AppError> {
        self.repo
            .profile(id)
            .await?
            .ok_or_else(|| AppError::not_found("agent", id))
    }

    /// Every agent.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list(&self) -> Result<Vec<AgentProfileRow>, AppError> {
        self.repo.list().await
    }

    /// Page `page` (from 1) of what the agent did, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when the account is no agent and
    /// [`AppError::Db`] on database failure.
    pub async fn log(
        &self,
        id: i64,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<AgentLogRow>, AppError> {
        self.get(id).await?;
        let offset = i64::from(page.max(1) - 1) * i64::from(per_page);
        self.repo.log(id, i64::from(per_page), offset).await
    }

    /// `input`, trimmed and checked. An empty name becomes `username`.
    async fn checked<'a>(
        &self,
        input: &'a AgentInput,
        username: &'a str,
    ) -> Result<AgentDetails<'a>, AppError> {
        let fits = |name: &str, value: &'a str, most: usize| {
            let value = value.trim();
            if value.chars().count() > most {
                return Err(AppError::validation(format!(
                    "{name} must be at most {most} characters"
                )));
            }
            Ok(value)
        };
        let display_name = fits("display_name", &input.display_name, 100)?;
        let display_name = if display_name.is_empty() {
            username
        } else {
            display_name
        };
        if !(input.daily_cap_usd.is_finite() && input.daily_cap_usd >= 0.0) {
            return Err(AppError::validation("daily_cap_usd must be 0 or more"));
        }
        if let Some(id) = input.responsible_user_id {
            let person = match self.users.get(id).await {
                Ok(user) => !user.is_agent() && user.suspended_at.is_none(),
                Err(AppError::NotFound { .. }) => false,
                Err(err) => return Err(err),
            };
            if !person {
                return Err(AppError::validation(
                    "the person responsible must be an active person",
                ));
            }
        }
        Ok(AgentDetails {
            display_name,
            bio: fits("bio", &input.bio, 2000)?,
            job: fits("job", &input.job, 500)?,
            model: fits("model", &input.model, 100)?,
            responsible_user_id: input.responsible_user_id,
            daily_cap_usd: input.daily_cap_usd,
        })
    }
}
