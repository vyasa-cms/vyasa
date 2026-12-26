//! Saved assignments: each step loads, applies and stores in one transaction.
//!
//! An agent works between [`NewsroomStore::begin_run`] and
//! [`NewsroomStore::finish_run`] or [`NewsroomStore::fail_run`]. A run is
//! known by assignment, step and round, so a queue job that comes twice does
//! not start the agent twice. When an assignment stops for any reason but a
//! person's own decision, a notice for a person is queued with it.

use vyasa_common::AppError;
use vyasa_db::repo::{AssignmentWrite, LockedAssignment, NewsroomAssignmentsRepo};

use crate::agents::Role;
use crate::draft::TextHash;
use crate::handoff::{Actor, Assignment, HandoffError, State, StopReason, TopicCheck};
use crate::settings::Settings;

/// Starts of one run before the assignment stops. Below the job queue's five
/// attempts, so the chain stops before its job is given up.
pub const MAX_RUN_ATTEMPTS: i32 = 3;

/// Seconds after which a run that never ended counts as lost with its worker.
/// Above the job queue's lease of ten minutes and below its last retry.
pub const RUN_LOST_AFTER_SECONDS: i64 = 20 * 60;

/// Longest topic, in characters.
pub const MAX_TOPIC_CHARS: usize = 500;

/// What an agent does in one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStep {
    /// The researcher writes the draft.
    Draft,
    /// The fact-checker checks it.
    FactCheck,
    /// The editor changes it.
    Edit,
    /// The editor proposes it to a person.
    Propose,
}

impl RunStep {
    fn name(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::FactCheck => "fact-check",
            Self::Edit => "edit",
            Self::Propose => "propose",
        }
    }

    /// The agent that takes this step.
    #[must_use]
    pub fn role(self) -> Role {
        match self {
            Self::Draft => Role::Researcher,
            Self::FactCheck => Role::FactChecker,
            Self::Edit | Self::Propose => Role::Editor,
        }
    }

    fn fits(self, state: State) -> bool {
        match self {
            Self::Draft => state == State::Assigned,
            Self::FactCheck => state == State::Drafted,
            Self::Edit => matches!(state, State::Drafted | State::Checked | State::Proposed),
            Self::Propose => state == State::Checked,
        }
    }
}

/// A started run. Hand it back to end the run.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a run that is never ended stops the assignment"]
pub struct Run {
    assignment: i64,
    step: RunStep,
    round: u32,
    attempt: i32,
}

impl Run {
    /// The round to name when handing in the result.
    #[must_use]
    pub fn round(&self) -> u32 {
        self.round
    }
}

/// The answer to a job that wants to start an agent.
#[derive(Debug, PartialEq, Eq)]
pub enum RunStart {
    /// Go ahead. The cost is reserved.
    Started(Run),
    /// Another worker is on it. Try again later.
    Running,
    /// This run has already ended well. The job is done.
    Finished,
    /// The call could exceed the cost limit and must not be made. The
    /// assignment has stopped, unless it already waits for a person.
    OverLimit,
    /// The assignment has ended, or an earlier start was lost and is not
    /// repeated. The second ends the assignment, unless it already waits for
    /// a person. The job is done.
    Ended,
}

/// Why a step was not stored. Nothing has changed, except where a method
/// says otherwise.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The rules refuse the step.
    #[error(transparent)]
    Refused(#[from] HandoffError),
    /// There is no such assignment.
    #[error("no such assignment")]
    NotFound,
    /// The topic is blank or too long.
    #[error("a topic needs 1 to {MAX_TOPIC_CHARS} characters")]
    Topic,
    /// The step would release the post outside [`NewsroomStore::approve`],
    /// which counts the posts of today.
    #[error("only an approval may release a post")]
    ReleaseWithoutCount,
    /// The highest possible cost of a run is too large to store.
    #[error("the highest possible cost is too large")]
    CostTooLarge,
    /// The run has already ended.
    #[error("this run has already ended")]
    RunEnded,
    /// The stored assignment cannot be read.
    #[error("the stored assignment cannot be read: {0}")]
    Unreadable(#[from] serde_json::Error),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] AppError),
}

/// Assignments in the database.
#[derive(Debug, Clone)]
pub struct NewsroomStore {
    repo: NewsroomAssignmentsRepo,
}

impl NewsroomStore {
    /// Creates a store over the repository.
    #[must_use]
    pub fn new(repo: NewsroomAssignmentsRepo) -> Self {
        Self { repo }
    }

    /// Assigns a topic and stores it under `id`. See [`Assignment::new`].
    ///
    /// # Errors
    /// When the rules refuse it, the topic does not fit, or on database
    /// failure.
    pub async fn assign(
        &self,
        id: i64,
        topic: &str,
        check: TopicCheck,
        actor: Actor,
        settings: &Settings,
    ) -> Result<Assignment, StoreError> {
        let topic = topic.trim();
        if topic.is_empty() || topic.contains('\0') || topic.chars().count() > MAX_TOPIC_CHARS {
            return Err(StoreError::Topic);
        }
        let new = Assignment::new(topic, check, actor, settings)?;
        self.repo
            .insert(id, &to_write(&new)?, needs_notice(&new))
            .await?;
        Ok(new)
    }

    /// One assignment, for showing it.
    ///
    /// # Errors
    /// When it does not exist or cannot be read, or on database failure.
    pub async fn load(&self, id: i64) -> Result<Assignment, StoreError> {
        let row = self.repo.get(id).await?.ok_or(StoreError::NotFound)?;
        Ok(serde_json::from_value(row.doc)?)
    }

    /// Applies one step that needs no agent run, such as a person's edit or
    /// rejection. For a release use [`NewsroomStore::approve`].
    ///
    /// # Errors
    /// When the rules refuse it, when it would release the post, or on
    /// database failure.
    pub async fn apply<T>(
        &self,
        id: i64,
        step: impl FnOnce(&mut Assignment) -> Result<T, HandoffError> + Send,
    ) -> Result<T, StoreError> {
        let mut held = self.hold(id).await?;
        let out = held.step(step)?;
        held.save().await?;
        Ok(out)
    }

    /// A person releases the proposed draft. The posts released today are
    /// counted here, so two releases at once cannot pass the daily limit.
    ///
    /// # Errors
    /// See [`Assignment::approve`]; also on database failure.
    pub async fn approve(
        &self,
        id: i64,
        actor: Actor,
        text: &TextHash,
        settings: &Settings,
    ) -> Result<Assignment, StoreError> {
        let mut held = self.hold(id).await?;
        let today = u32::try_from(held.locked.released_today().await?).unwrap_or(u32::MAX);
        held.assignment.approve(actor, text, today, settings)?;
        let released = held.assignment.clone();
        held.save().await?;
        Ok(released)
    }

    /// Asks to start the agent of `step` in `round`, and reserves the highest
    /// possible cost of the whole run. Call the model only on
    /// [`RunStart::Started`].
    ///
    /// # Errors
    /// When the step does not fit the state or round, its agent is switched
    /// off or the cost is too large to store, or on database failure.
    pub async fn begin_run(
        &self,
        id: i64,
        step: RunStep,
        round: u32,
        max_micros: u64,
        settings: &Settings,
    ) -> Result<RunStart, StoreError> {
        let mut held = self.hold(id).await?;
        let earlier = held.locked.run(step.name(), db_round(round)).await?;
        let state = held.assignment.state();
        if earlier.as_ref().is_some_and(|r| r.status == "done") {
            return Ok(RunStart::Finished);
        }
        if matches!(state, State::Released | State::Stopped(_)) {
            return Ok(RunStart::Ended);
        }
        if held.assignment.round() != round {
            return Err(HandoffError::WrongRound {
                current: held.assignment.round(),
                got: round,
            }
            .into());
        }
        if !step.fits(state) {
            return Err(HandoffError::WrongState(state).into());
        }
        if let Some(run) = earlier.filter(|r| r.status == "running") {
            if run.age_seconds < RUN_LOST_AFTER_SECONDS {
                return Ok(RunStart::Running);
            }
            // What the lost run spent is unknown, so its amount stays
            // reserved. If its worker is alive after all, it settles then.
            held.assignment.give_up();
            held.save().await?;
            return Ok(RunStart::Ended);
        }
        let reserved = i64::try_from(max_micros).map_err(|_| StoreError::CostTooLarge)?;
        if !held.assignment.reserve(step.role(), max_micros, settings)? {
            held.save().await?;
            return Ok(RunStart::OverLimit);
        }
        let Some(attempt) = held
            .locked
            .start_run(step.name(), db_round(round), reserved)
            .await?
        else {
            return Ok(RunStart::Running);
        };
        held.save().await?;
        Ok(RunStart::Started(Run {
            assignment: id,
            step,
            round,
            attempt,
        }))
    }

    /// Ends a run with its result: replaces the reservation by the real cost
    /// and applies the step.
    ///
    /// # Errors
    /// When the rules refuse the result; the cost is stored all the same and
    /// the run counts as failed. [`StoreError::RunEnded`] when it was ended
    /// before. Also on database failure.
    pub async fn finish_run<T>(
        &self,
        run: &Run,
        actual_micros: u64,
        result: impl FnOnce(&mut Assignment) -> Result<T, HandoffError> + Send,
    ) -> Result<T, StoreError> {
        let mut held = self.hold(run.assignment).await?;
        let out = held.step(result);
        held.end(run, actual_micros, out.is_ok()).await?;
        held.save().await?;
        out
    }

    /// Ends a run that brought no result. After [`MAX_RUN_ATTEMPTS`] starts
    /// the assignment stops; before that, the job may start it again.
    ///
    /// # Errors
    /// [`StoreError::RunEnded`] when it was ended before, or on database
    /// failure.
    pub async fn fail_run(&self, run: &Run, actual_micros: u64) -> Result<(), StoreError> {
        let mut held = self.hold(run.assignment).await?;
        held.end(run, actual_micros, false).await?;
        held.save().await
    }

    async fn hold(&self, id: i64) -> Result<Held, StoreError> {
        let locked = self.repo.lock(id).await?.ok_or(StoreError::NotFound)?;
        let assignment: Assignment = serde_json::from_value(locked.row().doc.clone())?;
        Ok(Held {
            before: assignment.state(),
            assignment,
            locked,
        })
    }
}

/// An assignment under its row lock.
struct Held {
    locked: LockedAssignment,
    before: State,
    assignment: Assignment,
}

impl Held {
    /// Takes a step, or leaves the assignment as it was.
    fn step<T>(
        &mut self,
        step: impl FnOnce(&mut Assignment) -> Result<T, HandoffError>,
    ) -> Result<T, StoreError> {
        let mut next = self.assignment.clone();
        let out = step(&mut next)?;
        if next.state() == State::Released {
            return Err(StoreError::ReleaseWithoutCount);
        }
        self.assignment = next;
        Ok(out)
    }

    async fn end(&mut self, run: &Run, actual_micros: u64, done: bool) -> Result<(), StoreError> {
        let reserved = self
            .locked
            .end_run(run.step.name(), db_round(run.round), run.attempt, done)
            .await?
            .ok_or(StoreError::RunEnded)?;
        self.assignment
            .settle(u64::try_from(reserved).unwrap_or(0), actual_micros);
        // A person may have changed or ended it meanwhile. Then this run no
        // longer matters, and its failure stops nothing.
        let current =
            run.round == self.assignment.round() && run.step.fits(self.assignment.state());
        if !done && current && run.attempt >= MAX_RUN_ATTEMPTS {
            self.assignment.give_up();
        }
        Ok(())
    }

    async fn save(self) -> Result<(), StoreError> {
        let notify = self.assignment.state() != self.before && needs_notice(&self.assignment);
        Ok(self
            .locked
            .commit(&to_write(&self.assignment)?, notify)
            .await?)
    }
}

/// Whether a person must hear that it stopped. A rejection was somebody's
/// decision and is no news.
fn needs_notice(assignment: &Assignment) -> bool {
    matches!(assignment.state(), State::Stopped(why) if why != StopReason::Rejected)
}

/// The stored name of a stop reason. A new one also belongs in
/// `vyasa_db::repo::STOP_REASONS`, so that the notice can explain it.
fn stored_reason(why: StopReason) -> &'static str {
    match why {
        StopReason::Topic => "topic",
        StopReason::FactCheck => "fact-check",
        StopReason::Cost => "cost",
        StopReason::Rejected => "rejected",
        StopReason::AgentFailed => "agent-failed",
    }
}

fn to_write(a: &Assignment) -> Result<AssignmentWrite, StoreError> {
    let (state, stop_reason) = match a.state() {
        State::Assigned => ("assigned", None),
        State::Drafted => ("drafted", None),
        State::Checked => ("checked", None),
        State::Proposed => ("proposed", None),
        State::Released => ("released", None),
        State::Stopped(why) => ("stopped", Some(stored_reason(why))),
    };
    let hash = |h: &TextHash| h.as_str().to_owned();
    Ok(AssignmentWrite {
        topic: a.topic().to_owned(),
        state,
        stop_reason,
        round: db_round(a.round()),
        draft_hash: a.draft().map(|d| hash(&d.text_hash())),
        checked_hash: a
            .verdict()
            .filter(|v| v.passed())
            .map(|v| hash(&v.text_hash)),
        released_hash: a.release().map(|r| hash(&r.text_hash)),
        released_by: a.release().map(|r| r.approved_by),
        spent_micros: db_micros(a.spent_micros()),
        doc: serde_json::to_value(a)?,
    })
}

fn db_round(round: u32) -> i32 {
    i32::try_from(round).unwrap_or(i32::MAX)
}

fn db_micros(micros: u64) -> i64 {
    i64::try_from(micros).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{stored_reason, StopReason};

    #[test]
    fn the_stored_stop_reasons_are_the_listed_ones() {
        let stored = [
            StopReason::Topic,
            StopReason::FactCheck,
            StopReason::Cost,
            StopReason::Rejected,
            StopReason::AgentFailed,
        ]
        .map(stored_reason);
        assert_eq!(stored, vyasa_db::repo::STOP_REASONS);
    }
}
