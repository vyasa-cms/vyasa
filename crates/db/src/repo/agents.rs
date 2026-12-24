//! Agent accounts: runs, and the ledger a model call is reserved in.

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
        let done = sqlx::query(
            "UPDATE agent_accounts a SET enabled = $2, updated_at = now()
             WHERE a.user_id = $1
               AND (NOT $2 OR EXISTS (SELECT 1 FROM users r
                    WHERE r.id = a.responsible_user_id AND r.account_kind = 'person'
                      AND r.suspended_at IS NULL))",
        )
        .bind(agent_user_id)
        .bind(on)
        .execute(&self.pool)
        .await
        .map_err(|e| db_err(&e))?;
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

    /// Provider and model of a hold that is not settled yet.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn open_hold(&self, id: i64) -> Result<Option<(String, String)>, AppError> {
        sqlx::query_as("SELECT provider, model FROM ai_logs WHERE id = $1 AND held")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| db_err(&e))
    }

    /// Replaces a hold with the bill. A settled row is left alone. With no
    /// `cost_usd` (the price is gone), the held amount stays.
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
             completion_tokens, cost_usd, agent_user_id, run_id, held) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, true)",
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
        .execute(&mut *self.tx)
        .await
        .map_err(|e| db_err(&e))?;
        self.tx.commit().await.map_err(|e| db_err(&e))?;
        Ok(id)
    }
}
