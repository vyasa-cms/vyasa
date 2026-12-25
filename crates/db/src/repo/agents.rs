//! Agent accounts: runs, and the ledger a model call is reserved in.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use vyasa_common::AppError;

/// What the switch and the caps are decided from.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AgentStateRow {
    /// The agent's own switch is on and its account is not suspended.
    pub enabled: bool,
    /// The person responsible exists, is a person and is not suspended.
    pub has_responsible: bool,
    /// The agent's cap, USD per day.
    pub daily_cap_usd: f64,
    /// The `agents_global_paused` option is `true`.
    pub site_paused: bool,
    /// The `agents_daily_cost_cap_usd` option; 0 when unset or not a number.
    pub site_cap_usd: f64,
    /// Spent and held by this agent in the current UTC day.
    pub agent_spent_usd: f64,
    /// Spent and held by all agents in the current UTC day.
    pub site_spent_usd: f64,
}

/// An agent account with what its profile shows.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AgentProfileRow {
    /// The account.
    pub user_id: i64,
    /// Its username.
    pub username: String,
    /// Its name.
    pub display_name: String,
    /// Its bio.
    pub bio: String,
    /// Its built-in role.
    pub role: String,
    /// Its custom role, which replaces the built-in one.
    pub custom_role: Option<String>,
    /// The account is suspended.
    pub suspended: bool,
    /// The agent's own switch.
    pub enabled: bool,
    /// USD per UTC day.
    pub daily_cap_usd: f64,
    /// What it does.
    pub job: String,
    /// The model it runs on.
    pub model: String,
    /// The person responsible.
    pub responsible_user_id: Option<i64>,
    /// Their name.
    pub responsible_name: Option<String>,
    /// A person who is not suspended is responsible.
    pub has_responsible: bool,
}

/// An agent account to create.
#[derive(Debug, Clone, Copy)]
pub struct NewAgent<'a> {
    /// Its id.
    pub id: i64,
    /// An address nothing delivers to.
    pub email: &'a str,
    /// Its username.
    pub username: &'a str,
    /// Its built-in role.
    pub role: &'a str,
    /// Its custom role.
    pub custom_role: Option<&'a str>,
    /// What can be edited later.
    pub details: AgentDetails<'a>,
}

/// The fields of an agent a person edits.
#[derive(Debug, Clone, Copy)]
pub struct AgentDetails<'a> {
    /// Its name.
    pub display_name: &'a str,
    /// Its bio.
    pub bio: &'a str,
    /// What it does.
    pub job: &'a str,
    /// The model it runs on.
    pub model: &'a str,
    /// The person responsible. Without one the agent is switched off.
    pub responsible_user_id: Option<i64>,
    /// USD per UTC day.
    pub daily_cap_usd: f64,
}

/// One logged action, as the public may see it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AgentLogRow {
    /// The action.
    pub id: i64,
    /// Kind of the item.
    pub item_kind: String,
    /// The post changed, when the item is a post anyone may read now.
    pub post_id: Option<i64>,
    /// When.
    pub created_at: DateTime<Utc>,
    /// A person undid it.
    pub undone: bool,
}

const PROFILE_SQL: &str = "\
SELECT u.id AS user_id, u.username::text AS username, u.display_name, u.bio, u.role,
       u.custom_role, u.suspended_at IS NOT NULL AS suspended, a.enabled, a.daily_cap_usd,
       a.job, a.model, a.responsible_user_id, r.display_name AS responsible_name,
       EXISTS (SELECT 1 FROM users p WHERE p.id = a.responsible_user_id
                  AND p.account_kind = 'person' AND p.suspended_at IS NULL) AS has_responsible
  FROM agent_accounts a
  JOIN users u ON u.id = a.user_id AND u.account_kind = 'agent'
  LEFT JOIN users r ON r.id = a.responsible_user_id AND r.email_verified_at IS NOT NULL";

/// One model call to hold money for.
#[derive(Debug, Clone, Copy)]
pub struct NewHold<'a> {
    /// The agent calling.
    pub agent_user_id: i64,
    /// Its run.
    pub run_id: i64,
    /// Provider name.
    pub provider: &'a str,
    /// Provider model id.
    pub model: &'a str,
    /// What the call is for.
    pub purpose: &'a str,
    /// Most prompt tokens the call may bill.
    pub prompt_tokens: i32,
    /// Most output tokens the call may bill.
    pub completion_tokens: i32,
    /// Most the call may cost.
    pub cost_usd: f64,
    /// Input and output USD per million tokens, kept for the bill.
    pub price: (f64, f64),
}

/// A hold that is not settled yet.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OpenHold {
    /// Provider name.
    pub provider: String,
    /// Input USD per million tokens when the money was held.
    pub held_input_price: f64,
    /// Output USD per million tokens when the money was held.
    pub held_output_price: f64,
}

/// Agent runs and spend.
#[derive(Debug, Clone)]
pub struct AgentsRepo {
    pool: PgPool,
}

/// A transaction that reads the switch and spend and writes a hold.
#[derive(Debug)]
pub struct AgentLedger {
    tx: Transaction<'static, Postgres>,
}

fn db_err(e: &sqlx::Error) -> AppError {
    AppError::db(format!("agents: {e}"))
}

const STATE_SQL: &str = "\
SELECT a.enabled AND u.suspended_at IS NULL AS enabled,
       EXISTS (SELECT 1 FROM users r WHERE r.id = a.responsible_user_id
                 AND r.account_kind = 'person' AND r.suspended_at IS NULL) AS has_responsible,
       a.daily_cap_usd,
       COALESCE((SELECT value = 'true'::jsonb FROM options
                  WHERE key = 'agents_global_paused'), false) AS site_paused,
       COALESCE((SELECT (value #>> '{}')::float8 FROM options
                  WHERE key = 'agents_daily_cost_cap_usd'
                    AND jsonb_typeof(value) = 'number'), 0) AS site_cap_usd,
       COALESCE((SELECT SUM(cost_usd) FROM ai_logs WHERE agent_user_id = u.id
                  AND created_at >= date_trunc('day', now(), 'UTC')), 0)::float8
           AS agent_spent_usd,
       COALESCE((SELECT SUM(cost_usd) FROM ai_logs WHERE agent_user_id IS NOT NULL
                  AND created_at >= date_trunc('day', now(), 'UTC')), 0)::float8
           AS site_spent_usd
  FROM users u JOIN agent_accounts a ON a.user_id = u.id
 WHERE u.id = $1 AND u.account_kind = 'agent'";

impl AgentsRepo {
    /// Creates a repository over the pool.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Creates the account and its agent record in one statement, switched
    /// off.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Conflict`] when the username is taken,
    /// [`AppError::NotFound`] when there is no such custom role and
    /// [`AppError::Db`] on database failure.
    pub async fn create(&self, new: &NewAgent<'_>) -> Result<(), AppError> {
        let details = &new.details;
        sqlx::query(
            "WITH u AS (
                INSERT INTO users (id, email, username, display_name, bio, role, custom_role,
                                   account_kind, email_verified_at)
                VALUES ($1, $2, $3, $4, $5, $6, $7, 'agent', now())
                RETURNING id)
             INSERT INTO agent_accounts
                 (user_id, responsible_user_id, job, model, daily_cap_usd)
             SELECT id, $8, $9, $10, $11 FROM u",
        )
        .bind(new.id)
        .bind(new.email)
        .bind(new.username)
        .bind(details.display_name)
        .bind(details.bio)
        .bind(new.role)
        .bind(new.custom_role)
        .bind(details.responsible_user_id)
        .bind(details.job)
        .bind(details.model)
        .bind(details.daily_cap_usd)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(d) if d.is_unique_violation() => {
                AppError::conflict("email or username is already taken")
            }
            sqlx::Error::Database(d) if d.is_foreign_key_violation() => {
                AppError::not_found("role", new.custom_role.unwrap_or_default())
            }
            e => db_err(&e),
        })?;
        Ok(())
    }

    /// Writes the editable fields. Removing the person responsible switches
    /// the agent off. `false`: the account is no agent.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn update(&self, id: i64, details: &AgentDetails<'_>) -> Result<bool, AppError> {
        let done = sqlx::query(
            "WITH a AS (
                UPDATE agent_accounts SET responsible_user_id = $2, job = $3, model = $4,
                       daily_cap_usd = $5, enabled = enabled AND $2::bigint IS NOT NULL,
                       updated_at = now()
                 WHERE user_id = $1 RETURNING user_id)
             UPDATE users SET display_name = $6, bio = $7, updated_at = now()
               FROM a WHERE users.id = a.user_id",
        )
        .bind(id)
        .bind(details.responsible_user_id)
        .bind(details.job)
        .bind(details.model)
        .bind(details.daily_cap_usd)
        .bind(details.display_name)
        .bind(details.bio)
        .execute(&self.pool)
        .await
        .map_err(|e| db_err(&e))?;
        Ok(done.rows_affected() == 1)
    }

    /// One agent; `None` when the account is no agent.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn profile(&self, id: i64) -> Result<Option<AgentProfileRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PROFILE_SQL} WHERE u.id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| db_err(&e))
    }

    /// Every agent, by username; a site has a handful.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list(&self) -> Result<Vec<AgentProfileRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PROFILE_SQL} ORDER BY u.username LIMIT 500"
        )))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db_err(&e))
    }

    /// What `agent_user_id` did, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn log(
        &self,
        agent_user_id: i64,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<AgentLogRow>, AppError> {
        sqlx::query_as(
            "SELECT l.id, l.item_kind, p.id AS post_id, l.created_at,
                    l.undone_at IS NOT NULL AS undone
               FROM agent_actions l
               LEFT JOIN posts p ON l.item_kind IN ('post', 'post_terms') AND p.id = l.item_id
                    AND p.status = 'published' AND p.password_hash IS NULL
              WHERE l.agent_user_id = $1
              ORDER BY l.created_at DESC, l.id DESC LIMIT $2 OFFSET $3",
        )
        .bind(agent_user_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db_err(&e))
    }

    /// The switch and spend of `agent_user_id`; `None` when that account is
    /// not an agent.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn state(&self, agent_user_id: i64) -> Result<Option<AgentStateRow>, AppError> {
        sqlx::query_as(STATE_SQL)
            .bind(agent_user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| db_err(&e))
    }

    /// Switches the agent on or off. Switching on needs a responsible
    /// person who is a person and not suspended. `false`: nothing changed,
    /// because the account is no agent or has no such person.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set_enabled(&self, agent_user_id: i64, on: bool) -> Result<bool, AppError> {
        // Under the ledger lock: once this returns, no hold that read the old
        // switch is still to be written.
        let mut ledger = self.ledger().await?;
        let done = sqlx::query(
            "UPDATE agent_accounts a SET enabled = $2, updated_at = now()
             WHERE a.user_id = $1
               AND (NOT $2 OR EXISTS (SELECT 1 FROM users r
                    WHERE r.id = a.responsible_user_id AND r.account_kind = 'person'
                      AND r.suspended_at IS NULL))",
        )
        .bind(agent_user_id)
        .bind(on)
        .execute(&mut *ledger.tx)
        .await
        .map_err(|e| db_err(&e))?;
        ledger.tx.commit().await.map_err(|e| db_err(&e))?;
        Ok(done.rows_affected() == 1)
    }

    /// Stores a new run and returns its id.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn insert_run(&self, agent_user_id: i64) -> Result<i64, AppError> {
        let id = vyasa_common::next_id_i64();
        sqlx::query("INSERT INTO agent_runs (id, agent_user_id) VALUES ($1, $2)")
            .bind(id)
            .bind(agent_user_id)
            .execute(&self.pool)
            .await
            .map_err(|e| db_err(&e))?;
        Ok(id)
    }

    /// Opens a ledger. Ledgers are serialized: a second one waits here until
    /// the first commits or is dropped, so two calls cannot both pass a cap.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn ledger(&self) -> Result<AgentLedger, AppError> {
        let mut tx = self.pool.begin().await.map_err(|e| db_err(&e))?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('vyasa.agent_ledger'))")
            .execute(&mut *tx)
            .await
            .map_err(|e| db_err(&e))?;
        Ok(AgentLedger { tx })
    }

    /// Input and output price of a text model, USD per million tokens.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn text_price(
        &self,
        provider: &str,
        model: &str,
    ) -> Result<Option<(f64, f64)>, AppError> {
        let row: Option<(Option<f64>, Option<f64>)> = sqlx::query_as(
            "SELECT input_cost_per_mtok, output_cost_per_mtok FROM ai_models \
             WHERE provider = $1 AND model = $2 AND kind = 'text' LIMIT 1",
        )
        .bind(provider)
        .bind(model)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| db_err(&e))?;
        Ok(match row {
            Some((Some(input), Some(output))) => Some((input, output)),
            _ => None,
        })
    }

    /// A hold that is not settled yet.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn open_hold(&self, id: i64) -> Result<Option<OpenHold>, AppError> {
        sqlx::query_as(
            "SELECT provider, held_input_price, held_output_price FROM ai_logs \
             WHERE id = $1 AND held",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| db_err(&e))
    }

    /// Replaces a hold with the bill. A settled row is left alone. With no
    /// `cost_usd` (the bill cannot be priced), the held amount stays.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn settle(
        &self,
        id: i64,
        prompt_tokens: i32,
        completion_tokens: i32,
        cost_usd: Option<f64>,
    ) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE ai_logs SET prompt_tokens = $2, completion_tokens = $3, \
             cost_usd = COALESCE($4, cost_usd), held = false WHERE id = $1 AND held",
        )
        .bind(id)
        .bind(prompt_tokens)
        .bind(completion_tokens)
        .bind(cost_usd)
        .execute(&self.pool)
        .await
        .map_err(|e| db_err(&e))?;
        Ok(())
    }
}

impl AgentLedger {
    /// [`AgentsRepo::state`], inside the lock.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn state(&mut self, agent_user_id: i64) -> Result<Option<AgentStateRow>, AppError> {
        sqlx::query_as(STATE_SQL)
            .bind(agent_user_id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(|e| db_err(&e))
    }

    /// Writes the hold, commits and returns the row's id.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn hold(mut self, new: &NewHold<'_>) -> Result<i64, AppError> {
        let id = vyasa_common::next_id_i64();
        sqlx::query(
            "INSERT INTO ai_logs (id, provider, model, purpose, prompt_tokens, \
             completion_tokens, cost_usd, agent_user_id, run_id, held, held_input_price, \
             held_output_price) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, true, $10, $11)",
        )
        .bind(id)
        .bind(new.provider)
        .bind(new.model)
        .bind(new.purpose)
        .bind(new.prompt_tokens)
        .bind(new.completion_tokens)
        .bind(new.cost_usd)
        .bind(new.agent_user_id)
        .bind(new.run_id)
        .bind(new.price.0)
        .bind(new.price.1)
        .execute(&mut *self.tx)
        .await
        .map_err(|e| db_err(&e))?;
        self.tx.commit().await.map_err(|e| db_err(&e))?;
        Ok(id)
    }
}
