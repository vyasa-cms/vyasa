//! Stores a checked plan, and carries it out once its owner has accepted it.
//!
//! Nothing is written to the site before the accept. An accept claims the
//! plan, checks it again against the site as it is by then, and runs it only
//! if everything is as it was shown. The changes are then made one by one, in
//! order, through the same calls as a change by hand, and each only if its
//! owner is still signed in and still allowed to make it. The first one that
//! fails stops the run; what was changed before it stays changed.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use vyasa_common::AppError;
use vyasa_core::admin_plan::{self, Action, Checked, Item, Kind, Line, Plan, Refusal, TermRef};
use vyasa_core::post::UpdatePost;
use vyasa_core::user::{cap_name, effective_caps, Capability};
use vyasa_db::content_models::{CommentStatus, PostRow, PostStatus, Taxonomy};
use vyasa_db::repo::{AdminPlanRow, AdminPlansRepo, NewAdminPlan, PostsRepo};

use crate::error::{ApiError, ApiResult};
use crate::middleware::auth::CurrentUser;
use crate::middleware::Principal;
use crate::state::AppState;
use crate::{audit, locks, policy, post_workflow, rest};

/// How often plans are swept.
const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// How long to wait before each further try to write an audit entry.
const LOG_AGAIN: [Duration; 2] = [Duration::from_millis(200), Duration::from_secs(1)];

/// Names of fields in the state of an item, as [`AdminPlansRepo::fingerprints`]
/// gives it.
type Fields = &'static [&'static str];
const POST: Fields = &[
    "status",
    "pinned",
    "scheduled_for",
    "published_at",
    "updated_at",
    "terms",
];
const TERM: Fields = &["name", "slug", "parent", "posts", "children"];
const NAMED: Fields = &["name", "slug"];
const COMMENT: Fields = &["status", "text"];

pub(super) const CHANGED_SINCE: &str = "Something in this plan has changed since the preview, \
    so nothing was changed. Ask again to see the plan as it would be now.";
pub(super) const RIGHTS_CHANGED: &str = "Your rights have changed since the preview, \
    so nothing was changed. Ask again to see what you can do now.";
const NOT_READ: &str = "The site could not be read, so nothing was changed. Please try again.";
const NOT_RECORDED: &str = "The progress could not be saved, so the run stopped. \
    What was changed before stays changed.";
pub(super) const NOT_LOGGED: &str = "The audit log could not be written, so the run stopped. \
    What was changed before stays changed.";
pub(super) const FAILED: &str = "A change failed, so the run stopped. \
    What was changed before it stays changed.";
pub(super) const NOT_ANSWERED: &str = "The site did not answer as expected. \
    This change may have been made in part: please check it.";
const NOT_KEPT: &str = "The stored plan could not be read, so nothing was changed. \
    Please ask again.";
pub(super) const SIGNED_OUT: &str = "Your sign-in could not be confirmed any more, \
    so this was not changed.";
pub(super) const SIGNED_OUT_BEFORE: &str = "Your sign-in could not be confirmed any more, \
    so nothing was changed. Sign in and accept the plan again.";
pub(super) const NOT_ALLOWED: &str = "You may no longer do this, so it was not changed.";
const NOT_READABLE: &str = "It could not be read, so it was not changed.";
pub(super) const CHANGED_MEANWHILE: &str = "it was changed by someone else while the plan ran";
pub(super) const INTERRUPTED: &str = "The run was interrupted and is not continued. \
    What was changed before stays changed.";
pub(super) const UNANSWERED: &str = "The assistant was interrupted before it had an answer. \
    Nothing was changed. Please ask again.";

/// What became of one change of a plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Its turn has not come.
    Waiting,
    /// It is being made.
    Changing,
    /// It was made.
    Changed,
    /// It could not be made.
    Failed,
    /// The run ended before its turn.
    NotTried,
    /// The run was cut off while it was being made: it may have been made.
    Unsure,
}

/// One change of a plan and what became of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The number of the step it belongs to, from 1.
    pub step: usize,
    /// What it changes.
    pub item: Item,
    /// What became of it.
    pub outcome: Outcome,
    /// Why it failed.
    pub error: Option<String>,
}

/// A question the assistant asked instead of making a plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// The question.
    pub question: String,
    /// The ways the request can be read.
    pub readings: Vec<String>,
}

/// A stored plan as its owner sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    /// The plan's id.
    pub id: i64,
    /// The request as typed.
    pub request: String,
    /// `queued` and `asking` while the assistant works on it. It then is
    /// `ready`, or ended without a plan: `question`, `refused`, `nothing` or
    /// `failed`. A plan goes on to `running`, `done`, `stopped`, `discarded`
    /// or `expired`.
    pub status: String,
    /// Why it was refused or failed, why it stopped, or why the last accept
    /// did not run it.
    pub reason: Option<String>,
    /// What the assistant wants to know, when it asked back.
    pub question: Option<Question>,
    /// What it would do, as shown before the accept.
    pub preview: Vec<Line>,
    /// Every change, in order.
    pub results: Vec<Entry>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
    /// Until when it can be accepted.
    pub expires_at: DateTime<Utc>,
}

/// What came of preparing a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prepared {
    /// Everything is already as asked.
    Nothing,
    /// The plan may not run.
    Refused(Refusal),
    /// The plan is stored and waits for its owner.
    Ready(View),
}

/// Checks `steps` and stores them as the plan of the request `id`, which
/// `principal` made and which is being worked on. Changes nothing else.
///
/// # Errors
/// When something could not be read, or the plan could not be stored.
/// `Conflict` when the request has ended meanwhile.
pub async fn prepare(
    state: &AppState,
    principal: &Principal,
    id: i64,
    steps: &[Action],
) -> ApiResult<Prepared> {
    if let Err(refusal) = admin_plan::limits(steps) {
        return Ok(Prepared::Refused(refusal));
    }
    let repo = AdminPlansRepo::new(state.pool.clone());
    // Before the check: a change that comes between the two then shows as a
    // difference at the accept, and is not taken for what was previewed.
    let mut fingerprints = fingerprints(&repo, steps).await?;
    let plan = match super::check(state, principal, steps).await? {
        Err(refusal) => return Ok(Prepared::Refused(refusal)),
        Ok(Checked::Nothing) => return Ok(Prepared::Nothing),
        Ok(Checked::Plan(plan)) => plan,
    };
    let changes = changes(&plan)?;
    fingerprints["times"] = times(&changes);
    let row = repo
        .make_ready(
            id,
            NewAdminPlan {
                steps: to_json(steps)?,
                preview: to_json(&plan.preview)?,
                fingerprints,
                rights: rights(principal),
                results: to_json(&entries(&changes))?,
            },
        )
        .await?
        .ok_or_else(|| AppError::conflict("this request has already ended"))?;
    Ok(Prepared::Ready(view_of(row)?))
}

/// The plan `id` of `principal`.
///
/// # Errors
/// `NotFound` when there is none, also when it is somebody else's.
pub async fn view(state: &AppState, principal: &Principal, id: i64) -> ApiResult<View> {
    let row = AdminPlansRepo::new(state.pool.clone())
        .get(id, principal.user().id)
        .await?
        .ok_or_else(|| AppError::not_found("plan", id))?;
    Ok(view_of(row)?)
}

/// The newest plan of `principal`, if they ever asked for one.
///
/// # Errors
/// When it cannot be read.
pub async fn latest(state: &AppState, principal: &Principal) -> ApiResult<Option<View>> {
    let row = AdminPlansRepo::new(state.pool.clone())
        .latest(principal.user().id)
        .await?;
    Ok(row.map(view_of).transpose()?)
}

/// Puts the plan `id` of `principal` aside, so it can no longer be accepted.
///
/// # Errors
/// `NotFound` as in [`view`]; `Conflict` when it is not waiting any more.
pub async fn discard(state: &AppState, principal: &Principal, id: i64) -> ApiResult<()> {
    let repo = AdminPlansRepo::new(state.pool.clone());
    let owner = principal.user().id;
    if repo.discard(id, owner).await? {
        return Ok(());
    }
    Err(not_ready(&repo, id, owner).await?.into())
}

/// Refuses an API key. A plan is made with every right of the person who
/// asked, so a key with fewer rights must neither run it nor read it.
///
/// # Errors
/// `Forbidden` for an API key.
pub fn ensure_session(principal: &Principal) -> ApiResult<()> {
    if matches!(principal, Principal::Session(_)) {
        return Ok(());
    }
    Err(AppError::forbidden("an API key cannot use this assistant").into())
}

/// Accepts the plan `id` of `principal` and starts its run, which goes on
/// when the caller goes away. The handle ends with the run.
///
/// # Errors
/// `Forbidden` as in [`ensure_session`].
/// `NotFound` as in [`view`]; `Conflict` when it is not waiting any more.
pub async fn accept(state: &AppState, principal: &Principal, id: i64) -> ApiResult<JoinHandle<()>> {
    ensure_session(principal)?;
    let state = state.clone();
    let principal = principal.clone();
    // The claim is in a task of its own too. A caller that goes away between
    // the claim and the start would otherwise leave a claimed plan behind.
    let started = tokio::spawn(async move {
        let repo = AdminPlansRepo::new(state.pool.clone());
        let owner = principal.user().id;
        let Some(row) = repo.claim(id, owner).await? else {
            return Err(not_ready(&repo, id, owner).await?);
        };
        Ok(tokio::spawn(run(state, principal, repo, row)))
    });
    let handle = started
        .await
        .map_err(|e| AppError::internal_msg(format!("accept admin plan: {e}")))??;
    Ok(handle)
}

/// Starts the worker that ends runs which fell silent, lets plans expire and
/// deletes old ones: once at the start and then every minute.
#[must_use]
pub fn spawn_sweep(pool: PgPool) -> JoinHandle<()> {
    let repo = AdminPlansRepo::new(pool);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SWEEP_EVERY);
        loop {
            interval.tick().await;
            match repo.sweep(INTERRUPTED, UNANSWERED).await {
                Ok(swept) if swept.interrupted == 0 && swept.unanswered == 0 => {}
                Ok(swept) => tracing::warn!(
                    interrupted = swept.interrupted,
                    unanswered = swept.unanswered,
                    "administration requests or plans were interrupted"
                ),
                Err(err) => tracing::warn!("sweep of administration plans failed: {err}"),
            }
        }
    })
}

/// Why the plan `id` could not be taken: it is not there, or not waiting.
async fn not_ready(repo: &AdminPlansRepo, id: i64, owner: i64) -> Result<AppError, AppError> {
    let Some(row) = repo.get(id, owner).await? else {
        return Ok(AppError::not_found("plan", id));
    };
    Ok(AppError::conflict(match row.status.as_str() {
        "queued" | "asking" => "this request is still being worked on",
        "question" | "refused" | "nothing" | "failed" => "there is no plan to accept",
        "running" => "this plan is already running",
        "discarded" => "this plan was discarded",
        "expired" => "this plan has expired; ask again to get a new one",
        _ => "this plan has already been run",
    }))
}

fn view_of(row: AdminPlanRow) -> Result<View, AppError> {
    let mut results: Vec<Entry> = from_json(row.results)?;
    if !matches!(row.status.as_str(), "ready" | "running") {
        for entry in &mut results {
            entry.outcome = match entry.outcome {
                Outcome::Waiting => Outcome::NotTried,
                Outcome::Changing => Outcome::Unsure,
                ended => ended,
            };
        }
    }
    Ok(View {
        id: row.id,
        request: row.request,
        status: row.status,
        reason: row.reason,
        question: row.answer.map(from_json).transpose()?,
        preview: from_json(row.preview)?,
        results,
        created_at: row.created_at,
        expires_at: row.expires_at,
    })
}

pub(super) fn to_json<T: Serialize + ?Sized>(value: &T) -> Result<Value, AppError> {
    serde_json::to_value(value)
        .map_err(|e| AppError::internal_msg(format!("write admin plan: {e}")))
}

fn from_json<T: DeserializeOwned>(value: Value) -> Result<T, AppError> {
    serde_json::from_value(value)
        .map_err(|e| AppError::internal_msg(format!("read admin plan: {e}")))
}

/// Everything `principal` is allowed to do.
fn rights(principal: &Principal) -> Value {
    let mut held: Vec<&str> = effective_caps(principal.user())
        .into_iter()
        .filter(|cap: &Capability| principal.ensure(*cap).is_ok())
        .map(cap_name)
        .collect();
    held.sort_unstable();
    held.dedup();
    json!(held)
}

async fn fingerprints(repo: &AdminPlansRepo, steps: &[Action]) -> Result<Value, AppError> {
    let ids = |set: BTreeSet<i64>| set.into_iter().collect::<Vec<_>>();
    repo.fingerprints(
        &ids(admin_plan::post_ids(steps)),
        &ids(admin_plan::term_ids(steps)),
        &ids(admin_plan::comment_ids(steps)),
    )
    .await
}

// --------------------------------------------------------------- the changes

/// One write of a plan.
#[derive(Clone, Debug)]
enum Change {
    Status(i64, PostStatus),
    Schedule(i64, DateTime<Utc>),
    Trash(i64),
    Restore(i64),
    Pin(i64, bool),
    AddTerms(i64, Vec<TermRef>),
    RemoveTerms(i64, Vec<TermRef>),
    CreateTerm(String, Kind),
    RenameTerm(TermRef, String),
    MergeTerms(TermRef, TermRef),
    Moderate(i64, CommentStatus),
}

/// The writes of `plan` in order, each with the number of its step.
fn changes(plan: &Plan) -> Result<Vec<(usize, Change)>, AppError> {
    let each = |ids: &[i64], change: &dyn Fn(i64) -> Change| -> Vec<Change> {
        ids.iter().map(|id| change(*id)).collect()
    };
    let mut all = Vec::new();
    for step in &plan.steps {
        let of_step = match &step.action {
            Action::Publish { posts } => {
                each(posts, &|id| Change::Status(id, PostStatus::Published))
            }
            Action::Schedule { posts, at } => {
                let at = admin_plan::instant(plan.zone, *at)
                    .ok_or_else(|| AppError::validation("this time does not exist here"))?;
                each(posts, &|id| Change::Schedule(id, at))
            }
            Action::Draft { posts } => each(posts, &|id| Change::Status(id, PostStatus::Draft)),
            Action::Trash { posts } => each(posts, &Change::Trash),
            Action::Restore { posts } => each(posts, &Change::Restore),
            Action::Pin { posts } => each(posts, &|id| Change::Pin(id, true)),
            Action::Unpin { posts } => each(posts, &|id| Change::Pin(id, false)),
            Action::AddTerms { posts, terms } => {
                each(posts, &|id| Change::AddTerms(id, terms.clone()))
            }
            Action::RemoveTerms { posts, terms } => {
                each(posts, &|id| Change::RemoveTerms(id, terms.clone()))
            }
            Action::CreateTerm { name, kind } => vec![Change::CreateTerm(name.clone(), *kind)],
            Action::RenameTerm { term, name } => vec![Change::RenameTerm(*term, name.clone())],
            Action::MergeTerms { term, into } => vec![Change::MergeTerms(*term, *into)],
            Action::Approve { comments } => each(comments, &|id| {
                Change::Moderate(id, CommentStatus::Approved)
            }),
            Action::Spam { comments } => {
                each(comments, &|id| Change::Moderate(id, CommentStatus::Spam))
            }
            Action::TrashComment { comments } => {
                each(comments, &|id| Change::Moderate(id, CommentStatus::Trash))
            }
        };
        all.extend(of_step.into_iter().map(|change| (step.number, change)));
    }
    Ok(all)
}

/// The moments that `changes` schedule entries for. The preview shows clock
/// times, which stay the same when the time zone of the site changes.
fn times(changes: &[(usize, Change)]) -> Value {
    let times = changes.iter().filter_map(|(_, change)| match change {
        Change::Schedule(_, at) => Some(at.timestamp()),
        _ => None,
    });
    json!(times.collect::<Vec<_>>())
}

fn entries(changes: &[(usize, Change)]) -> Vec<Entry> {
    changes
        .iter()
        .map(|(step, change)| Entry {
            step: *step,
            item: change.item(*step),
            outcome: Outcome::Waiting,
            error: None,
        })
        .collect()
}

impl Change {
    /// The item it changes.
    fn item(&self, step: usize) -> Item {
        match self {
            Self::Status(id, _)
            | Self::Schedule(id, _)
            | Self::Trash(id)
            | Self::Restore(id)
            | Self::Pin(id, _)
            | Self::AddTerms(id, _)
            | Self::RemoveTerms(id, _) => Item::Post(*id),
            Self::CreateTerm(..) => Item::Term(TermRef::Step(step)),
            Self::RenameTerm(term, _) | Self::MergeTerms(term, _) => Item::Term(*term),
            Self::Moderate(id, _) => Item::Comment(*id),
        }
    }

    /// The items it depends on: what it changes, and the terms it uses.
    fn uses(&self, step: usize) -> Vec<Item> {
        let mut items = match self {
            Self::CreateTerm(..) => Vec::new(),
            _ => vec![self.item(step)],
        };
        match self {
            Self::AddTerms(_, terms) | Self::RemoveTerms(_, terms) => {
                items.extend(terms.iter().copied().map(Item::Term));
            }
            Self::MergeTerms(_, into) => items.push(Item::Term(*into)),
            _ => {}
        }
        items
    }

    /// Its name in the audit log.
    const fn name(&self) -> &'static str {
        match self {
            Self::Status(_, PostStatus::Published) => "publish",
            Self::Status(..) => "draft",
            Self::Schedule(..) => "schedule",
            Self::Trash(_) => "trash",
            Self::Restore(_) => "restore",
            Self::Pin(_, true) => "pin",
            Self::Pin(_, false) => "unpin",
            Self::AddTerms(..) => "add_terms",
            Self::RemoveTerms(..) => "remove_terms",
            Self::CreateTerm(..) => "create_term",
            Self::RenameTerm(..) => "rename_term",
            Self::MergeTerms(..) => "merge_terms",
            Self::Moderate(_, CommentStatus::Approved) => "approve",
            Self::Moderate(_, CommentStatus::Spam) => "spam",
            Self::Moderate(..) => "trash_comment",
        }
    }
}

// ------------------------------------------------------------------- the run

/// Why an accepted plan did not start.
enum Halt {
    /// It cannot run any more.
    Stop(&'static str),
    /// It can be accepted again later.
    Release(String),
}

impl From<AppError> for Halt {
    fn from(err: AppError) -> Self {
        tracing::warn!("an accepted plan could not be checked: {err}");
        Self::Release(NOT_READ.to_string())
    }
}

impl From<ApiError> for Halt {
    fn from(err: ApiError) -> Self {
        err.0.into()
    }
}

async fn run(state: AppState, principal: Principal, repo: AdminPlansRepo, row: AdminPlanRow) {
    let id = row.id;
    let ended = match confirm(&state, &principal, &repo, &row).await {
        Ok((principal, changes)) => {
            let site = Writer {
                state: &state,
                principal,
                repo: &repo,
                expected: row.fingerprints,
                made: BTreeMap::new(),
            };
            carry_out(site, id, &changes).await
        }
        Err(Halt::Stop(reason)) => repo.finish(id, &row.results, Some(reason)).await.map(drop),
        Err(Halt::Release(reason)) => repo.release(id, &reason).await,
    };
    if let Err(err) = ended {
        // The row still says `running`; the sweep will mark it as stopped.
        tracing::warn!(plan = id, "the end of a plan could not be saved: {err}");
    }
}

/// The owner of a plan with their session and rights read again, as every
/// request by hand does; otherwise why they cannot be used.
async fn signed_in(state: &AppState, principal: &Principal) -> Result<Principal, &'static str> {
    let Principal::Session(current) = principal else {
        return Err(NOT_ALLOWED);
    };
    let session = state.auth.resolve(&current.token).await.map_err(|err| {
        tracing::warn!("the owner of an accepted plan is not signed in: {err}");
        SIGNED_OUT
    })?;
    Ok(Principal::Session(CurrentUser {
        token: session.token,
        user: session.user,
    }))
}

/// Checks that the plan would still do exactly what its owner was shown, and
/// gives its writes, with the owner as they are now.
async fn confirm(
    state: &AppState,
    principal: &Principal,
    repo: &AdminPlansRepo,
    row: &AdminPlanRow,
) -> Result<(Principal, Vec<(usize, Change)>), Halt> {
    let principal = signed_in(state, principal)
        .await
        .map_err(|_| Halt::Release(SIGNED_OUT_BEFORE.to_string()))?;
    if rights(&principal) != row.rights {
        return Err(Halt::Stop(RIGHTS_CHANGED));
    }
    // Reading it again would fail in the same way, so it is not released.
    let steps: Vec<Action> = from_json(row.steps.clone()).map_err(|err| {
        tracing::warn!(plan = row.id, "a stored plan could not be read: {err}");
        Halt::Stop(NOT_KEPT)
    })?;
    let Ok(Checked::Plan(plan)) = super::check(state, &principal, &steps).await? else {
        return Err(Halt::Stop(CHANGED_SINCE));
    };
    let changes = changes(&plan)?;
    if to_json(&plan.preview)? != row.preview || to_json(&entries(&changes))? != row.results {
        return Err(Halt::Stop(CHANGED_SINCE));
    }
    let posts: Vec<i64> = admin_plan::post_ids(&steps).into_iter().collect();
    let open = locks::held_by_others(&state.pool, &posts, principal.user().id).await?;
    if !open.is_empty() {
        return Err(Halt::Release(open_elsewhere(&plan.preview, &open)));
    }
    // Last, so that a change made during the checks above is noticed.
    let mut now = fingerprints(repo, &steps).await?;
    now["times"] = times(&changes);
    if now != row.fingerprints {
        return Err(Halt::Stop(CHANGED_SINCE));
    }
    Ok((principal, changes))
}

/// Names who has which entry open.
fn open_elsewhere(preview: &[Line], open: &[(i64, String)]) -> String {
    let named: Vec<String> = open
        .iter()
        .map(|(id, who)| {
            let title = preview
                .iter()
                .find(|line| line.item == Item::Post(*id))
                .map_or("an entry", |line| line.title.as_str());
            format!("{who} has “{title}” open")
        })
        .collect();
    format!(
        "{}. Nothing was changed. Accept the plan again when it is closed.",
        named.join("; ")
    )
}

/// Makes the changes in order and records each one before the next begins.
async fn carry_out(
    mut site: Writer<'_>,
    id: i64,
    changes: &[(usize, Change)],
) -> Result<(), AppError> {
    let mut results = entries(changes);
    for (at, (step, change)) in changes.iter().enumerate() {
        results[at].outcome = Outcome::Changing;
        match site.repo.progress(id, &to_json(&results)?).await {
            Ok(true) => {}
            // The sweep took this run for dead and has told its owner so.
            Ok(false) => return Ok(()),
            Err(err) => {
                tracing::warn!(
                    plan = id,
                    "the progress of a plan could not be saved: {err}"
                );
                results[at].outcome = Outcome::Waiting;
                return site.end(id, &results, Some(NOT_RECORDED)).await;
            }
        }
        match site.make(*step, change).await {
            Ok(item) => {
                results[at].outcome = Outcome::Changed;
                if !site.log(id, *step, change, item).await {
                    return site.end(id, &results, Some(NOT_LOGGED)).await;
                }
            }
            Err(why) => {
                results[at].outcome = Outcome::Failed;
                results[at].error = Some(why);
                return site.end(id, &results, Some(FAILED)).await;
            }
        }
    }
    site.end(id, &results, None).await
}

/// Makes the changes of one run.
struct Writer<'a> {
    state: &'a AppState,
    /// The owner with the rights they had at the last change.
    principal: Principal,
    repo: &'a AdminPlansRepo,
    /// Every item of the plan as the next change should find it: as it was at
    /// the preview, with what this run has changed since.
    expected: Value,
    /// The terms this run has made, by the number of their step.
    made: BTreeMap<usize, i64>,
}

impl Writer<'_> {
    async fn end(&self, id: i64, results: &[Entry], stopped: Option<&str>) -> Result<(), AppError> {
        let results = to_json(results)?;
        self.repo.finish(id, &results, stopped).await.map(drop)
    }

    /// Makes one change, and gives the item with its real id.
    async fn make(&mut self, step: usize, change: &Change) -> Result<Item, String> {
        self.allowed(change).await?;
        let before = self.unchanged(step, change).await?;
        let item = self.write(step, change).await.map_err(|ApiError(err)| {
            tracing::warn!(change = change.name(), "a change of a plan failed: {err}");
            match err {
                AppError::Db { .. } | AppError::Internal { .. } => NOT_ANSWERED.to_string(),
                err => err.client_message(),
            }
        })?;
        self.take_over(change, item, &before).await;
        Ok(item)
    }

    /// Reads the owner's session and rights again and refuses what the owner may not do any more. Whether they may
    /// edit an entry is [`Self::editable`]'s to say.
    async fn allowed(&mut self, change: &Change) -> Result<(), String> {
        self.principal = signed_in(self.state, &self.principal).await?;
        let rights = policy::plan_rights(&self.principal);
        let held = match change {
            Change::Status(_, PostStatus::Published) | Change::Schedule(..) => rights.publish,
            Change::CreateTerm(..) | Change::RenameTerm(..) | Change::MergeTerms(..) => {
                rights.manage_terms
            }
            Change::Moderate(..) => rights.moderate,
            Change::Status(..)
            | Change::Trash(_)
            | Change::Restore(_)
            | Change::Pin(..)
            | Change::AddTerms(..)
            | Change::RemoveTerms(..) => true,
        };
        if held {
            Ok(())
        } else {
            Err(NOT_ALLOWED.to_string())
        }
    }

    /// Every item of the plan as it is now, with `made` if a term was just
    /// made.
    async fn read(&self, made: Option<i64>) -> Result<Value, AppError> {
        let ids = |group: &str| -> Vec<i64> {
            let named = self.expected[group].as_object();
            named
                .into_iter()
                .flat_map(|items| items.keys().filter_map(|id| id.parse().ok()))
                .collect()
        };
        let mut terms = ids("terms");
        terms.extend(made);
        self.repo
            .fingerprints(&ids("posts"), &terms, &ids("comments"))
            .await
    }

    /// Refuses a change whose items somebody else has changed since the
    /// preview, or opened by now, and gives all items as they are. The write
    /// follows as its own statement, so a save in the moment between the two
    /// is not seen: the last write wins there, as for a change by hand.
    async fn unchanged(&self, step: usize, change: &Change) -> Result<Value, String> {
        let now = self.read(None).await.map_err(|err| {
            tracing::warn!("an item of a plan could not be read: {err}");
            NOT_READABLE.to_string()
        })?;
        let items = change.uses(step);
        for item in &items {
            let (group, id, fields) = match *item {
                Item::Post(id) => ("posts", id, POST),
                Item::Comment(id) => ("comments", id, COMMENT),
                Item::Term(term) => {
                    let id = self.term(term).map_err(|err| err.client_message())?;
                    // A merge takes the whole term away. Any other change
                    // needs only that it is still the same term.
                    let whole = matches!(change, Change::MergeTerms(from, _) if *from == term);
                    ("terms", id, if whole { TERM } else { NAMED })
                }
            };
            let id = id.to_string();
            let (then, now) = (&self.expected[group][&id], &now[group][&id]);
            if now.is_null() || fields.iter().any(|field| then[*field] != now[*field]) {
                return Err(CHANGED_MEANWHILE.to_string());
            }
        }
        self.closed(&items).await?;
        Ok(now)
    }

    /// Takes what `change` did into what the next changes expect to find.
    /// Only the fields that it can move are read again, and only where
    /// `before`, the state just before it, was as expected: what somebody
    /// else changed still counts as a difference.
    async fn take_over(&mut self, change: &Change, item: Item, before: &Value) {
        let made = match (change, item) {
            (Change::CreateTerm(..), Item::Term(TermRef::Id(id))) => Some(id),
            _ => None,
        };
        let after = match self.read(made).await {
            Ok(after) => after,
            // The next change of the same item then stops the run.
            Err(err) => {
                tracing::warn!("a changed item of a plan could not be read again: {err}");
                return;
            }
        };
        for (group, id, fields) in self.moved(change, item) {
            let now = &after[group][&id];
            if now.is_null() {
                if let Some(items) = self.expected[group].as_object_mut() {
                    items.remove(&id);
                }
                continue;
            }
            for field in fields {
                if self.expected[group][&id][*field] == before[group][&id][*field] {
                    self.expected[group][&id][*field] = now[*field].clone();
                }
            }
        }
    }

    /// The fields that `change`, made to `item`, can have moved.
    fn moved(&self, change: &Change, item: Item) -> Vec<(&'static str, String, Fields)> {
        let all = |group: &'static str, fields: Fields| {
            let items = self.expected[group].as_object();
            items
                .into_iter()
                .flat_map(|items| items.keys().cloned())
                .map(move |id| (group, id, fields))
                .collect::<Vec<_>>()
        };
        let mut moved = match (change, item) {
            // It moves entries and child terms the change does not name.
            (Change::MergeTerms(..), _) => {
                let mut moved = all("posts", &["terms"]);
                moved.extend(all("terms", &["parent", "posts", "children"]));
                moved
            }
            (Change::RenameTerm(..), Item::Term(TermRef::Id(id))) => {
                vec![("terms", id.to_string(), NAMED)]
            }
            (_, Item::Term(TermRef::Id(id))) => vec![("terms", id.to_string(), TERM)],
            (_, Item::Term(TermRef::Step(_))) => Vec::new(),
            (_, Item::Post(id)) => vec![("posts", id.to_string(), POST)],
            (_, Item::Comment(id)) => vec![("comments", id.to_string(), COMMENT)],
        };
        if let Change::AddTerms(_, terms) | Change::RemoveTerms(_, terms) = change {
            let named = terms.iter().filter_map(|term| self.term(*term).ok());
            moved.extend(named.map(|id| ("terms", id.to_string(), &["posts"] as Fields)));
        }
        moved
    }

    /// Refuses entries that somebody else has open.
    async fn closed(&self, items: &[Item]) -> Result<(), String> {
        let posts: Vec<i64> = items
            .iter()
            .filter_map(|item| match item {
                Item::Post(id) => Some(*id),
                _ => None,
            })
            .collect();
        if posts.is_empty() {
            return Ok(());
        }
        let owner = self.principal.user().id;
        let open = locks::held_by_others(&self.state.pool, &posts, owner)
            .await
            .map_err(|err| {
                tracing::warn!("the open entries of a plan could not be read: {err}");
                NOT_READABLE.to_string()
            })?;
        match open.first() {
            None => Ok(()),
            Some((_, who)) => Err(format!("{who} has it open, so it was not changed.")),
        }
    }

    async fn write(&mut self, step: usize, change: &Change) -> ApiResult<Item> {
        let state = self.state;
        match change {
            Change::Status(id, status) => {
                let wanted = UpdatePost {
                    status: Some(*status),
                    ..Default::default()
                };
                self.save(*id, wanted).await?;
            }
            Change::Schedule(id, at) => {
                let wanted = UpdatePost {
                    status: Some(PostStatus::Scheduled),
                    scheduled_for: Some(*at),
                    ..Default::default()
                };
                self.save(*id, wanted).await?;
            }
            Change::Trash(id) => {
                self.editable(*id).await?;
                state.posts.trash(*id).await?;
            }
            Change::Restore(id) => {
                self.editable(*id).await?;
                state.posts.restore(*id).await?;
            }
            Change::Pin(id, sticky) => {
                self.editable(*id).await?;
                PostsRepo::new(state.pool.clone())
                    .set_sticky(*id, *sticky)
                    .await?;
            }
            Change::AddTerms(id, terms) => {
                self.editable(*id).await?;
                let terms = self.terms(terms)?;
                state.terms.change_post_terms(*id, &terms, &[]).await?;
            }
            Change::RemoveTerms(id, terms) => {
                self.editable(*id).await?;
                let terms = self.terms(terms)?;
                state.terms.change_post_terms(*id, &[], &terms).await?;
            }
            Change::CreateTerm(name, kind) => {
                let taxonomy = match kind {
                    Kind::Category => Taxonomy::Category,
                    Kind::Tag => Taxonomy::Tag,
                };
                let row = rest::terms::create_term(state, taxonomy, name, None, None, None).await?;
                self.made.insert(step, row.id);
                return Ok(Item::Term(TermRef::Id(row.id)));
            }
            Change::RenameTerm(term, name) => {
                let id = self.term(*term)?;
                state.terms.update(id, Some(name), None, None, None).await?;
                return Ok(Item::Term(TermRef::Id(id)));
            }
            Change::MergeTerms(term, into) => {
                let id = self.term(*term)?;
                state.terms.merge(id, self.term(*into)?).await?;
                return Ok(Item::Term(TermRef::Id(id)));
            }
            Change::Moderate(id, status) => {
                rest::comments::moderate(state, *id, *status).await?;
            }
        }
        Ok(change.item(step))
    }

    /// The entry as it is now, if it may still be edited.
    async fn editable(&self, id: i64) -> ApiResult<PostRow> {
        let row = policy::post_for_edit(self.state, &self.principal, id).await?;
        rest::posts::refuse_managed(self.state, &[id]).await?;
        Ok(row)
    }

    async fn save(&self, id: i64, wanted: UpdatePost) -> ApiResult<()> {
        let existing = self.editable(id).await?;
        let updated = self.state.posts.update(id, wanted).await?;
        let author = self.principal.user().id;
        post_workflow::after_save(self.state, author, Some(&existing), &updated).await;
        Ok(())
    }

    fn term(&self, term: TermRef) -> Result<i64, AppError> {
        match term {
            TermRef::Id(id) => Ok(id),
            TermRef::Step(step) => self
                .made
                .get(&step)
                .copied()
                .ok_or_else(|| AppError::not_found("term of step", step)),
        }
    }

    fn terms(&self, terms: &[TermRef]) -> Result<Vec<i64>, AppError> {
        terms.iter().map(|term| self.term(*term)).collect()
    }

    /// Writes the change to the audit log, in the name of the plan's owner,
    /// and tries again when that fails. `false` when it could not be written.
    async fn log(&self, plan: i64, step: usize, change: &Change, item: Item) -> bool {
        let target = match item {
            Item::Post(id) => format!("post:{id}"),
            Item::Comment(id) => format!("comment:{id}"),
            Item::Term(TermRef::Id(id)) => format!("term:{id}"),
            Item::Term(TermRef::Step(step)) => format!("term of step {step}"),
        };
        let detail = json!({
            "plan": plan.to_string(),
            "step": step,
            "change": change.name(),
        });
        let actor = self.principal.user();
        let mut waits = LOG_AGAIN.iter();
        loop {
            let entry = detail.clone();
            let action = "admin_plan.change";
            let Err(err) = audit::record_now(self.state, actor, action, &target, entry).await
            else {
                return true;
            };
            let Some(wait) = waits.next() else {
                tracing::error!(
                    plan,
                    step,
                    "a change of a plan is not in the audit log: {err}"
                );
                return false;
            };
            tracing::warn!(plan, step, "audit write failed, trying again: {err}");
            tokio::time::sleep(*wait).await;
        }
    }
}
