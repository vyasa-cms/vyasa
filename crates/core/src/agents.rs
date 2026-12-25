//! Agent accounts: run ids, the switch, the daily caps, the action log and undo.
//!
//! A refusal is a value. [`AppError`] means the database failed, and the
//! caller stops the run.

mod accounts;
mod actions;

pub use accounts::{action_label, AgentAccounts, AgentInput};
pub use actions::{
    Action, AgentActions, Comment, Post, PostTerms, Term, Tx, Undo, UndoRefusal, Undoable, Write,
    UNDO_DAYS,
};

use sqlx::PgPool;
use vyasa_common::AppError;
use vyasa_db::repo::{AgentStateRow, AgentsRepo, NewHold};

/// What `provider` charges for a cache write and a cache read, as a
/// multiple of its input price: Anthropic's 5-minute cache is 1.25x to
/// write and 0.1x to read. Other providers' cached-input discounts differ
/// by model and are not known here, so their cache tokens stay at the full
/// input price: a row may overstate their bill, never understate.
#[must_use]
pub fn cache_multipliers(provider: &str) -> (f64, f64) {
    match provider {
        "anthropic" => (1.25, 0.1),
        _ => (1.0, 1.0),
    }
}

/// Run ids. The runner allocates one before it queues the job.
#[derive(Debug, Clone)]
pub struct AgentRuns {
    repo: AgentsRepo,
}

impl AgentRuns {
    /// Creates the service.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            repo: AgentsRepo::new(pool),
        }
    }

    /// Stores a new run of `agent_user_id` and returns its id.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn allocate(&self, agent_user_id: i64) -> Result<i64, AppError> {
        self.repo.insert_run(agent_user_id).await
    }
}

/// The switch of one agent account.
#[derive(Debug, Clone)]
pub struct AgentSwitch {
    repo: AgentsRepo,
}

impl AgentSwitch {
    /// Creates the service.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            repo: AgentsRepo::new(pool),
        }
    }

    /// Switches `agent_user_id` on or off. Off always works for an agent.
    /// `Some` says why nothing changed.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set(&self, agent_user_id: i64, on: bool) -> Result<Option<StopReason>, AppError> {
        if self.repo.set_enabled(agent_user_id, on).await? {
            return Ok(None);
        }
        Ok(Some(match self.repo.state(agent_user_id).await? {
            None => StopReason::NotAnAgent,
            Some(_) => StopReason::NoResponsiblePerson,
        }))
    }
}

/// May the agent go on?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Yes.
    Go,
    /// No.
    Stop(StopReason),
}

/// The answer to a reservation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reserved {
    /// The amount is held; make the call.
    Held(Reservation),
    /// Do not make the call.
    Refused(StopReason),
}

/// Why an agent is stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The account is not an agent.
    NotAnAgent,
    /// The agent is switched off or suspended.
    AgentOff,
    /// Agents are paused for the whole site.
    SiteOff,
    /// No person is responsible for it.
    NoResponsiblePerson,
    /// Its own cap for the day.
    AgentCap,
    /// The cap of all agents for the day.
    SiteCap,
    /// No input and output price for the model in `ai_models`
    /// ([`AgentBudget::reserve`] only).
    UnpricedModel,
}

/// A model call about to be made.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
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
    /// Most prompt tokens of every billed reply, retries included.
    pub max_prompt_tokens: u32,
    /// Most output tokens of every billed reply, retries included.
    pub max_output_tokens: u32,
}

/// Money held for one call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reservation {
    /// Pass this to [`AgentBudget::settle`].
    pub id: i64,
    /// The most the call may cost, USD.
    pub held_usd: f64,
}

/// What the provider billed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens {
    /// Every input token, including those the cache wrote or read.
    pub prompt: u32,
    /// Output tokens.
    pub completion: u32,
    /// The part of `prompt` written to the prompt cache.
    pub cache_written: u32,
    /// The part of `prompt` read from the prompt cache.
    pub cache_read: u32,
}

/// The switch and the caps. Caps are per UTC day, by the time of
/// [`reserve`](Self::reserve). Text calls only.
#[derive(Debug, Clone)]
pub struct AgentBudget {
    repo: AgentsRepo,
}

impl AgentBudget {
    /// Creates the service.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            repo: AgentsRepo::new(pool),
        }
    }

    /// Read before each run and before each write.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn may_go_on(&self, agent_user_id: i64) -> Result<Gate, AppError> {
        let state = self.repo.state(agent_user_id).await?;
        Ok(match switched_on(state.as_ref()) {
            Err(reason) => Gate::Stop(reason),
            Ok(s) if s.site_spent_usd >= s.site_cap_usd => Gate::Stop(StopReason::SiteCap),
            Ok(s) if s.agent_spent_usd >= s.daily_cap_usd => Gate::Stop(StopReason::AgentCap),
            Ok(_) => Gate::Go,
        })
    }

    /// Before each model call: holds the most it may cost, atomically
    /// against parallel runs.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn reserve(&self, call: &Call<'_>) -> Result<Reserved, AppError> {
        // Read before the lock: it takes its own connection.
        let price = self.repo.text_price(call.provider, call.model).await?;
        let mut ledger = self.repo.ledger().await?;
        let state = ledger.state(call.agent_user_id).await?;
        let state = match switched_on(state.as_ref()) {
            Ok(state) => state,
            Err(reason) => return Ok(Reserved::Refused(reason)),
        };
        // The whole prompt at the cache-write rate: the dearest it can be.
        let most = Tokens {
            prompt: call.max_prompt_tokens,
            completion: call.max_output_tokens,
            cache_written: call.max_prompt_tokens,
            cache_read: 0,
        };
        let Some((price, held_usd)) =
            price.and_then(|p| Some((p, cost_usd(p, call.provider, most)?)))
        else {
            return Ok(Reserved::Refused(StopReason::UnpricedModel));
        };
        let over = |spent: f64, cap: f64| spent >= cap || spent + held_usd > cap;
        if over(state.site_spent_usd, state.site_cap_usd) {
            return Ok(Reserved::Refused(StopReason::SiteCap));
        }
        if over(state.agent_spent_usd, state.daily_cap_usd) {
            return Ok(Reserved::Refused(StopReason::AgentCap));
        }
        let id = ledger
            .hold(&NewHold {
                agent_user_id: call.agent_user_id,
                run_id: call.run_id,
                provider: call.provider,
                model: call.model,
                purpose: call.purpose,
                prompt_tokens: column(call.max_prompt_tokens),
                completion_tokens: column(call.max_output_tokens),
                cost_usd: held_usd,
                price,
            })
            .await?;
        Ok(Reserved::Held(Reservation { id, held_usd }))
    }

    /// After the call, with what was billed. A second settle does nothing.
    /// Do not settle a call whose bill is unknown: the held amount counts.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn settle(&self, reservation_id: i64, billed: Tokens) -> Result<(), AppError> {
        let Some(hold) = self.repo.open_hold(reservation_id).await? else {
            return Ok(());
        };
        let cost = if billed == Tokens::default() {
            Some(0.0)
        } else {
            let price = (hold.held_input_price, hold.held_output_price);
            cost_usd(price, &hold.provider, billed)
        };
        self.repo
            .settle(
                reservation_id,
                column(billed.prompt),
                column(billed.completion),
                cost,
            )
            .await
    }
}

/// The switches, before any money is counted.
fn switched_on(state: Option<&AgentStateRow>) -> Result<&AgentStateRow, StopReason> {
    let state = state.ok_or(StopReason::NotAnAgent)?;
    if state.site_paused {
        Err(StopReason::SiteOff)
    } else if !state.enabled {
        Err(StopReason::AgentOff)
    } else if !state.has_responsible {
        Err(StopReason::NoResponsiblePerson)
    } else {
        Ok(state)
    }
}

/// USD for `tokens` at `(input, output)` per million; `None` when a price
/// is negative or not a number.
fn cost_usd((input, output): (f64, f64), provider: &str, tokens: Tokens) -> Option<f64> {
    if !(input.is_finite() && output.is_finite() && input >= 0.0 && output >= 0.0) {
        return None;
    }
    let (write, read) = cache_multipliers(provider);
    let read_tokens = tokens.cache_read.min(tokens.prompt);
    let written = tokens.cache_written.min(tokens.prompt - read_tokens);
    let plain = tokens.prompt - read_tokens - written;
    let prompt = f64::from(plain) + f64::from(written) * write + f64::from(read_tokens) * read;
    Some((prompt * input + f64::from(tokens.completion) * output) / 1_000_000.0)
}

/// A token count as the `ai_logs` column holds it.
fn column(tokens: u32) -> i32 {
    i32::try_from(tokens).unwrap_or(i32::MAX)
}
