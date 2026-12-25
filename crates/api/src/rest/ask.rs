//! "Ask this site": a question in plain words, answered by a model from the
//! site's public pages ([`vyasa_ai::ask`]).
//!
//! The `ask_site` option says who may ask: nobody (`off`, the default) or
//! people who may edit posts (`editors`). Who asks decides only whether
//! there is an answer. What the model reads is always what a visitor
//! without an account can open ([`crate::ask_pages`]).
//!
//! What it may cost is bounded in three ways: questions per client address,
//! [`PLACES`] answers at a time, and dollars per UTC day
//! (`ask_site_day_cap_usd`), next to the site's monthly cap. The day's
//! spending is read before an answer starts, so the answers already being
//! written can pass the cap: at most [`PLACES`] of them on one server. When
//! no answer may be written the pages the search found are returned alone.
//!
//! Neither the question nor the answer is stored or logged.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, NaiveTime, Utc};
use futures_util::FutureExt as _;
use serde::{Deserialize, Serialize};
use vyasa_ai::ask::{
    Models, Outcome, Reply, Source, Unavailable, CALLS_MAX, PURPOSE, QUESTION_MAX_CHARS,
};
use vyasa_ai::harness::sarathi::SarathiModel;
use vyasa_ai::{Billed, ModelCost};
use vyasa_common::AppError;
use vyasa_core::ai_models::{ModelKind, ResolvedModel};
use vyasa_core::user::Capability;
use vyasa_db::repo::AiLogRepo;

use crate::ask_pages::SitePages;
use crate::client_ip::ClientIp;
use crate::error::{ApiError, ApiErrorBody};
use crate::middleware::principal::MaybePrincipal;
use crate::middleware::{csrf, rate_limit, Principal};
use crate::public_search::PageRef;
use crate::state::AppState;

/// Answers one server writes at the same time.
const PLACES: usize = 4;

/// What answers may cost in one UTC day when the site sets no cap, in
/// dollars.
const DAY_CAP_USD: f64 = 1.0;

/// What a call that was sent and never reported its usage is counted as
/// having read, in tokens. A run holds at most eight blocks of pages with
/// 6,000 characters each; this is a token for every one of them, as in
/// Chinese or Japanese text. In English it is about four times too much.
const UNREPORTED_PROMPT: u32 = 50_000;

/// The places for answers, and the usage that could not be written yet.
pub struct AskDesk {
    places: Arc<tokio::sync::Semaphore>,
    unwritten: tokio::sync::Mutex<Vec<Row>>,
}

impl Default for AskDesk {
    fn default() -> Self {
        Self {
            places: Arc::new(tokio::sync::Semaphore::new(PLACES)),
            unwritten: tokio::sync::Mutex::default(),
        }
    }
}

impl AskDesk {
    /// Writes `rows`, and what earlier writes left behind, to `ai_logs`.
    /// Rows that cannot be written are kept for the next try.
    ///
    /// # Errors
    /// The first failed write: spending is not known until it succeeds.
    async fn write(&self, logs: &AiLogRepo, rows: Vec<Row>) -> Result<(), AppError> {
        let mut unwritten = self.unwritten.lock().await;
        unwritten.extend(rows);
        while let Some(row) = unwritten.last() {
            logs.record(
                &row.provider,
                &row.model,
                PURPOSE,
                i32::try_from(row.prompt).unwrap_or(i32::MAX),
                i32::try_from(row.completion).unwrap_or(i32::MAX),
                row.cost,
            )
            .await?;
            unwritten.pop();
        }
        Ok(())
    }
}

/// One `ai_logs` row to write.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    provider: String,
    model: String,
    prompt: u32,
    completion: u32,
    cost: f64,
}

/// A question to the site. Without `Debug`, so that it is not logged by
/// accident.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AskSiteRequest {
    /// The question, 1 to 500 characters.
    #[schema(min_length = 1, max_length = 500)]
    pub question: String,
}

/// How a question ended.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AskSiteOutcome {
    /// `text` answers the question from the pages in `links`.
    Answered,
    /// The site's public pages do not answer the question.
    NotFound,
    /// No answer was written, so nothing is known; `text` says so.
    Unavailable,
}

/// A public page.
#[derive(Serialize, utoipa::ToSchema)]
pub struct AskSiteLink {
    /// Its title.
    pub title: String,
    /// Its path on this site.
    pub path: String,
}

/// The answer to a question, with the pages the search found.
#[derive(Serialize, utoipa::ToSchema)]
pub struct AskSiteResponse {
    /// How it ended.
    pub outcome: AskSiteOutcome,
    /// The answer, or a line that says why there is none. Show it as plain
    /// text and make no links from it: a host name that stands on a page can
    /// stand here too. The checked links are in `links`.
    pub text: String,
    /// The pages the answer was taken from; empty without an answer.
    pub links: Vec<AskSiteLink>,
    /// The pages the search found, best first.
    pub results: Vec<AskSiteLink>,
}

/// Answers a question from the site's public pages.
#[utoipa::path(
    post,
    path = "/api/v1/ask",
    tag = "ask",
    request_body = AskSiteRequest,
    responses(
        (status = 200, description = "An answer, or the pages found when there is none", body = AskSiteResponse),
        (status = 403, description = "Asked from another site's page", body = ApiErrorBody),
        (status = 404, description = "Asking is off, or not open to the caller", body = ApiErrorBody),
        (status = 400, description = "The question is empty or too long", body = ApiErrorBody),
        (status = 429, description = "Too many questions from this address")
    )
)]
pub async fn ask(
    State(state): State<AppState>,
    MaybePrincipal(principal): MaybePrincipal,
    ClientIp(client): ClientIp,
    headers: HeaderMap,
    request: Result<Json<AskSiteRequest>, JsonRejection>,
) -> Response {
    let mut response = match answer(state, principal.as_ref(), &client, &headers, request).await {
        Ok(response) => response,
        Err(e) => ApiError(e).into_response(),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn answer(
    state: AppState,
    principal: Option<&Principal>,
    client: &str,
    headers: &HeaderMap,
    request: Result<Json<AskSiteRequest>, JsonRejection>,
) -> Result<Response, AppError> {
    if !may_ask(&state, principal).await {
        return Err(AppError::not_found("route", "ask"));
    }
    if !from_this_site(headers) {
        return Err(AppError::forbidden("questions are asked from this site"));
    }
    if let Some(refusal) = over_a_limit(&state.rate_limiter, client) {
        return Ok(refusal);
    }
    // Only now: to someone who may not ask, a bad body is a 404 like any other.
    let Json(request) = match request {
        Ok(request) => request,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    let question = request.question.trim().to_owned();
    if question.is_empty() || question.chars().count() > QUESTION_MAX_CHARS {
        return Err(AppError::validation(format!(
            "a question has 1 to {QUESTION_MAX_CHARS} characters"
        )));
    }
    let Ok(place) = Arc::clone(&state.ask_desk.places).try_acquire_owned() else {
        return Ok(Json(search_only(&state, &question, false).await).into_response());
    };
    // A task of its own: when the visitor leaves, the call that was sent is
    // still billed, so its usage is written before the place is free again.
    let run = tokio::spawn(async move {
        let response = Box::pin(with_place(&state, &question)).await;
        drop(place);
        response
    });
    // Without the cause: a panic's text may hold a part of the question.
    let response = run
        .await
        .map_err(|_| AppError::internal_msg("the question was not answered"))?;
    Ok(Json(response).into_response())
}

/// Whether there are answers for this caller at all.
pub(crate) async fn may_ask(state: &AppState, principal: Option<&Principal>) -> bool {
    principal.is_some_and(|p| p.ensure(Capability::EditPosts).is_ok()) && is_open(state).await
}

/// Whether the site answers questions from anybody. Anything that cannot be
/// read counts as no.
pub(crate) async fn is_open(state: &AppState) -> bool {
    crate::policy::outbound_jobs_allowed(state)
        && state
            .options
            .get_or_default("ask_site", serde_json::Value::Null)
            .await
            .is_ok_and(|who| who.as_str() == Some("editors"))
}

/// Whether the request may come from a page of this site. A browser names
/// the page's origin; a request without one is not from another site's page.
fn from_this_site(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    match (origin.to_str(), host) {
        (Ok(origin), Some(host)) => csrf::same_origin(origin, host),
        _ => false,
    }
}

/// Counts a question from `client`: the refusal when it is one too many for
/// the minute or for the day.
fn over_a_limit(limiter: &rate_limit::RateLimiter, client: &str) -> Option<Response> {
    if !limiter.check(rate_limit::ASK_SITE, client) {
        return Some(rate_limit::too_many_requests());
    }
    if !limiter.check(rate_limit::ASK_SITE_DAY, client) {
        return Some(too_many_today(
            limiter.wait(rate_limit::ASK_SITE_DAY, client),
        ));
    }
    None
}

/// What `run` gives, or `None` when it panicked, so that a panic does not
/// lose what the calls before it cost. Nothing the run borrows is left half
/// changed: the pages are only read, and [`Usage`] adds whole rows.
async fn unless_it_panics<T>(run: impl std::future::Future<Output = T>) -> Option<T> {
    AssertUnwindSafe(run).catch_unwind().await.ok()
}

/// 429 for an address that has asked its questions for the day, which is
/// over after `wait`.
fn too_many_today(wait: Duration) -> Response {
    let seconds = wait.as_millis().div_ceil(1_000).max(1);
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, seconds.to_string())],
        "rate limited",
    )
        .into_response()
}

/// Answers `question` with a place held: the usage is written, or kept to be
/// written, when this returns.
async fn with_place(state: &AppState, question: &str) -> AskSiteResponse {
    let logs = AiLogRepo::new(state.pool.clone());
    match may_spend(state, &logs).await {
        Ok(true) => {}
        Ok(false) => return search_only(state, question, true).await,
        Err(e) => {
            tracing::warn!(error = %e, "ask: spending is not known, so no model is called");
            return search_only(state, question, true).await;
        }
    }
    let Some(run) = Run::choose(state).await else {
        return search_only(state, question, false).await;
    };
    let usage = Usage::new(run.costs.clone());
    let models = Models {
        first: &run.first,
        strong: run.strong.as_ref(),
    };
    let pages = SitePages(state);
    let answering = vyasa_ai::ask::ask(question, &pages, Some(models), &usage);
    let reply = Box::pin(unless_it_panics(answering)).await;
    let rows = run.rows(usage, reply.as_ref());
    if let Err(e) = state.ask_desk.write(&logs, rows).await {
        tracing::error!(error = %e, "ask: usage not recorded; no answers until it is");
    }
    let Some(reply) = reply else {
        tracing::error!("ask: the run panicked");
        return respond(
            Outcome::Unavailable(Unavailable::Provider),
            Vec::new(),
            false,
        );
    };
    respond(reply.outcome, reply.results, false)
}

/// Whether the day's and the month's spending leave room for an answer.
///
/// # Errors
/// When spending cannot be known: nothing may be spent then.
async fn may_spend(state: &AppState, logs: &AiLogRepo) -> Result<bool, AppError> {
    state.ask_desk.write(logs, Vec::new()).await?;
    let cap = state
        .options
        .get_or_default("ask_site_day_cap_usd", serde_json::Value::Null)
        .await?
        .as_f64()
        .unwrap_or(DAY_CAP_USD);
    if logs
        .purpose_spend_since(PURPOSE, day_start(Utc::now()))
        .await?
        >= cap
    {
        return Ok(false);
    }
    match crate::ai_registry::enforce_month_cap(state).await {
        Ok(()) => Ok(true),
        Err(AppError::External { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Midnight UTC of the day `now` is in.
pub(crate) fn day_start(now: DateTime<Utc>) -> DateTime<Utc> {
    now.date_naive().and_time(NaiveTime::MIN).and_utc()
}

/// The pages the search finds, without a model.
async fn search_only(state: &AppState, question: &str, paused: bool) -> AskSiteResponse {
    let usage = Usage::new(HashMap::new());
    let reply = vyasa_ai::ask::ask(
        question,
        &SitePages(state),
        None::<Models<'_, SarathiModel>>,
        &usage,
    )
    .await;
    respond(reply.outcome, reply.results, paused)
}

fn respond(
    outcome: Outcome<PageRef>,
    results: Vec<Source<PageRef>>,
    paused: bool,
) -> AskSiteResponse {
    let results = links(results);
    let (outcome, text, links) = match outcome {
        Outcome::Answered { text, sources } => (AskSiteOutcome::Answered, text, links(sources)),
        Outcome::NotFound(_) => (
            AskSiteOutcome::NotFound,
            "The public pages of this site do not answer that.".to_owned(),
            Vec::new(),
        ),
        Outcome::Unavailable(why) => {
            let line = match why {
                _ if paused => "Answers are paused for now.",
                Unavailable::Search => "Not all of this site could be searched.",
                _ => "There is no answer right now.",
            };
            let text = if results.is_empty() {
                line.to_owned()
            } else {
                format!("{line} These pages may help.")
            };
            (AskSiteOutcome::Unavailable, text, Vec::new())
        }
    };
    AskSiteResponse {
        outcome,
        text,
        links,
        results,
    }
}

fn links(sources: Vec<Source<PageRef>>) -> Vec<AskSiteLink> {
    sources
        .into_iter()
        .map(|source| AskSiteLink {
            title: source.title,
            path: source.url,
        })
        .collect()
}

/// The models of one answer, and what they cost.
struct Run {
    first: SarathiModel,
    strong: Option<SarathiModel>,
    costs: HashMap<String, ModelCost>,
}

impl Run {
    /// The models that may answer: the cheaper one first when the site has
    /// one, with the default model behind it. A model without a price is not
    /// used, because its spending could not be held to a cap.
    async fn choose(state: &AppState) -> Option<Self> {
        let chain = match state.ai_models.chain(ModelKind::Text).await {
            Ok(chain) => chain,
            Err(e) => {
                tracing::warn!(error = %e, "ask: the model registry could not be read");
                return None;
            }
        };
        let ladder = state.options.get(vyasa_ai::ladder::OPTION_KEY).await.ok();
        Self::from_chain(&chain, vyasa_ai::ladder::enabled(ladder.as_ref()))
    }

    fn from_chain(chain: &[ResolvedModel], ladder: bool) -> Option<Self> {
        let main = chain.first()?;
        let inputs: Vec<Option<f64>> = chain.iter().map(|m| m.row.input_cost_per_mtok).collect();
        let cheap = if ladder {
            vyasa_ai::ladder::cheap_rung(&inputs).and_then(|at| chain.get(at))
        } else {
            None
        };
        let (first, strong) = cheap.map_or((main, None), |cheap| (cheap, Some(main)));
        let Some(first_cost) = price(first) else {
            tracing::warn!(
                model = %first.row.model,
                "ask: the model has no price on the Models page, so it is not used"
            );
            return None;
        };
        let mut costs = HashMap::from([(first.row.model.clone(), first_cost)]);
        let strong = strong.and_then(|strong| {
            let cost = price(strong)?;
            // One name under two providers: the dearer price counts.
            costs
                .entry(strong.row.model.clone())
                .and_modify(|known| *known = dearer(*known, cost))
                .or_insert(cost);
            Some(SarathiModel::from_resolved(strong))
        });
        Some(Self {
            first: SarathiModel::from_resolved(first),
            strong,
            costs,
        })
    }

    /// The rows of a run that ended with `reply`: the calls that reported
    /// what they used, and an estimate for each that did not. A run that
    /// panicked has no reply to say how many it sent, so all it may send
    /// count.
    fn rows<I>(&self, usage: Usage, reply: Option<&Reply<I>>) -> Vec<Row> {
        let mut rows = usage.into_rows();
        let unreported = reply.map_or_else(
            // The strong model has one call of its own.
            || (CALLS_MAX + 1).saturating_sub(u32::try_from(rows.len()).unwrap_or(u32::MAX)),
            |r| r.calls.saturating_sub(r.billed),
        );
        rows.extend((0..unreported).map(|_| self.unreported()));
        rows
    }

    /// A call that was sent and never said what it used, at the most it can
    /// have cost.
    fn unreported(&self) -> Row {
        let cost = dearest(&self.costs);
        let model = self.strong.as_ref().unwrap_or(&self.first);
        let completion = self
            .strong
            .iter()
            .fold(self.first.max_tokens, |most, m| most.max(m.max_tokens));
        Row {
            provider: model.provider.to_owned(),
            model: model.model.clone(),
            prompt: UNREPORTED_PROMPT,
            completion,
            cost: flat_cost(cost, UNREPORTED_PROMPT, completion),
        }
    }
}

/// What `model` costs: its price on the Models page, where zero is a price
/// too, else the built-in table's. `None` when neither knows it.
fn price(model: &ResolvedModel) -> Option<ModelCost> {
    let set = match (
        model.row.input_cost_per_mtok,
        model.row.output_cost_per_mtok,
    ) {
        (Some(input_per_mtok), Some(output_per_mtok)) => Some(ModelCost {
            input_per_mtok,
            output_per_mtok,
        }),
        _ => vyasa_ai::default_cost_table().remove(&model.row.model),
    };
    set.filter(|cost| {
        [cost.input_per_mtok, cost.output_per_mtok]
            .iter()
            .all(|usd| usd.is_finite() && *usd >= 0.0)
    })
}

fn dearer(a: ModelCost, b: ModelCost) -> ModelCost {
    ModelCost {
        input_per_mtok: a.input_per_mtok.max(b.input_per_mtok),
        output_per_mtok: a.output_per_mtok.max(b.output_per_mtok),
    }
}

fn dearest(costs: &HashMap<String, ModelCost>) -> ModelCost {
    let free = ModelCost {
        input_per_mtok: 0.0,
        output_per_mtok: 0.0,
    };
    costs.values().fold(free, |most, cost| dearer(most, *cost))
}

fn flat_cost(cost: ModelCost, prompt: u32, completion: u32) -> f64 {
    (f64::from(prompt) * cost.input_per_mtok + f64::from(completion) * cost.output_per_mtok)
        / 1_000_000.0
}

/// Collects what a run used, so that it is written before the run's place
/// is free again.
struct Usage {
    costs: HashMap<String, ModelCost>,
    rows: Mutex<Vec<Row>>,
}

impl Usage {
    fn new(costs: HashMap<String, ModelCost>) -> Self {
        Self {
            costs,
            rows: Mutex::default(),
        }
    }

    fn into_rows(self) -> Vec<Row> {
        self.rows
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, provider: &str, model: &str, billed: Billed) {
        let cost = if self.costs.contains_key(model) {
            vyasa_ai::billed_cost(&self.costs, provider, model, billed)
        } else {
            flat_cost(dearest(&self.costs), billed.prompt, billed.completion)
        };
        self.rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Row {
                provider: provider.to_owned(),
                model: model.to_owned(),
                prompt: billed.prompt,
                completion: billed.completion,
                cost,
            });
    }
}

impl vyasa_ai::AiUsageSink for Usage {
    fn log_success(
        &self,
        provider: &str,
        model: &str,
        _purpose: &str,
        prompt: u32,
        completion: u32,
    ) {
        let billed = Billed {
            prompt,
            completion,
            ..Billed::default()
        };
        self.add(provider, model, billed);
    }

    // A reply that was no use was billed all the same.
    fn log_spend(&self, provider: &str, model: &str, purpose: &str, prompt: u32, completion: u32) {
        self.log_success(provider, model, purpose, prompt, completion);
    }

    // One row per reply, priced with its cache split.
    fn log_billed(
        &self,
        provider: &str,
        model: &str,
        _purpose: &str,
        billed: Billed,
        _usable: bool,
    ) {
        self.add(provider, model, billed);
    }

    fn log_cache(&self, _: &str, _: &str, _: &str, _: u32, _: u32) {}

    // Not the error itself: a provider may repeat the question in it.
    fn log_failure(&self, provider: &str, model: &str, purpose: &str, _error: &str) {
        tracing::warn!(provider, model, purpose, "AI call failed");
    }
}

#[cfg(test)]
mod tests;
