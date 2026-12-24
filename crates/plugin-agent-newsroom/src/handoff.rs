//! The steps from assignment to release.
//!
//! [`Assignment`] is plain data with checked transitions. The caller loads
//! it, applies one step and stores it, in one transaction.

use serde::{Deserialize, Serialize};

use crate::agents::Role;
use crate::draft::{Draft, TextHash};
use crate::settings::Settings;

/// Who performs a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Actor {
    /// One of the agents.
    Agent(Role),
    /// A signed-in person, by user id. Agents have user accounts too: the
    /// caller must check that this one belongs to a person.
    Person(i64),
}

/// The answer of the check for topics that only a person may handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TopicCheck {
    /// Agents may work on it.
    Clear,
    /// Only a person may.
    NeedsPerson,
}

/// Why an assignment ended without a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StopReason {
    /// The topic is one for a person.
    Topic,
    /// The fact-check failed and no revision is left.
    FactCheck,
    /// The limit for this post is used up.
    Cost,
    /// The editor or a person turned the draft down.
    Rejected,
    /// An agent failed too often, or was lost while it worked.
    AgentFailed,
}

/// Where an assignment stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// Waits for a draft from the researcher.
    Assigned,
    /// Waits for the fact-checker.
    Drafted,
    /// The fact-check passed. Waits for the editor.
    Checked,
    /// Waits for a person.
    Proposed,
    /// Released by a person.
    Released,
    /// Ended without a release.
    Stopped(StopReason),
}

/// What the fact-checker found in one exact text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// The text that was checked.
    pub text_hash: TextHash,
    /// Claims compared with their source.
    pub claims_checked: u32,
    /// Claims the source supports.
    pub claims_verified: u32,
    /// Claims the source does not support, or that have no source.
    pub claims_failed: u32,
    /// Sources that did not open.
    pub dead_links: u32,
}

impl Verdict {
    /// Whether the text passed: every claim is supported and every source
    /// opened. A check that looked at nothing did not pass.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.claims_checked > 0
            && self.claims_verified == self.claims_checked
            && self.claims_failed == 0
            && self.dead_links == 0
    }
}

/// A person's release of one exact text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// The text that was released.
    pub text_hash: TextHash,
    /// The person, by user id.
    pub approved_by: i64,
}

impl Release {
    /// The label for a released post. There is no setting to switch it off;
    /// whoever shows the post must show it.
    pub const LABEL: &'static str = "Written by AI agents, released by a person";
}

/// A step that was refused. The assignment is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HandoffError {
    /// The newsroom or this agent is switched off.
    #[error("the newsroom or this agent is switched off")]
    SwitchedOff,
    /// This actor may not take this step.
    #[error("{0:?} may not take this step")]
    NotAllowed(Actor),
    /// The step does not fit the state.
    #[error("this step is not possible in state {0:?}")]
    WrongState(State),
    /// The step belongs to another round, as with a repeated job.
    #[error("the step is for round {got}, the assignment is in round {current}")]
    WrongRound {
        /// Round of the assignment.
        current: u32,
        /// Round the step named.
        got: u32,
    },
    /// The step names another text than the current one.
    #[error("the step names another text than the current draft")]
    OtherText,
    /// The draft has no title, body or source.
    #[error("a draft needs a title, a body and at least one source")]
    IncompleteDraft,
    /// The editor cannot change the text once more.
    #[error("no revision is left")]
    NoRevisionLeft,
    /// The posts of today are used up. Possible again tomorrow.
    #[error("the daily limit of {0} posts is reached")]
    DailyLimit(u32),
}

/// One post on its way from topic to release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    topic: String,
    state: State,
    round: u32,
    revisions: u32,
    draft: Option<Draft>,
    verdict: Option<Verdict>,
    release: Option<Release>,
    spent_micros: u64,
    reserved_micros: u64,
}

impl Assignment {
    /// Assigns a topic. One for a person is stopped at once, before any
    /// money is spent.
    ///
    /// # Errors
    /// When `actor` is neither the editor nor a person, or is switched off.
    pub fn new(
        topic: impl Into<String>,
        check: TopicCheck,
        actor: Actor,
        settings: &Settings,
    ) -> Result<Self, HandoffError> {
        editor_or_person(actor, settings)?;
        Ok(Self {
            topic: topic.into(),
            state: match check {
                TopicCheck::Clear => State::Assigned,
                TopicCheck::NeedsPerson => State::Stopped(StopReason::Topic),
            },
            round: 1,
            revisions: 0,
            draft: None,
            verdict: None,
            release: None,
            spent_micros: 0,
            reserved_micros: 0,
        })
    }

    /// The topic.
    #[must_use]
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// Where it stands.
    #[must_use]
    pub fn state(&self) -> State {
        self.state
    }

    /// The current round, from 1. It rises when the draft must be written
    /// or checked again.
    #[must_use]
    pub fn round(&self) -> u32 {
        self.round
    }

    /// The current draft.
    #[must_use]
    pub fn draft(&self) -> Option<&Draft> {
        self.draft.as_ref()
    }

    /// The last verdict on the current draft, or on the one to revise.
    #[must_use]
    pub fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref()
    }

    /// The release, if there was one.
    #[must_use]
    pub fn release(&self) -> Option<&Release> {
        self.release.as_ref()
    }

    /// Spent on model calls so far.
    #[must_use]
    pub fn spent_micros(&self) -> u64 {
        self.spent_micros
    }

    /// The researcher hands in the draft of `round`.
    ///
    /// # Errors
    /// For another actor, state or round, or an incomplete draft.
    pub fn submit_draft(
        &mut self,
        actor: Actor,
        round: u32,
        draft: Draft,
        settings: &Settings,
    ) -> Result<(), HandoffError> {
        only(actor, Role::Researcher, settings)?;
        self.expect(State::Assigned, round)?;
        complete(&draft)?;
        self.draft = Some(draft);
        self.verdict = None;
        self.state = State::Drafted;
        Ok(())
    }

    /// The fact-checker hands in the verdict of `round`. A failed one asks
    /// for a revision, or stops the assignment when none is left.
    ///
    /// # Errors
    /// For another actor, state, round or text.
    pub fn record_verdict(
        &mut self,
        actor: Actor,
        round: u32,
        verdict: Verdict,
        settings: &Settings,
    ) -> Result<(), HandoffError> {
        only(actor, Role::FactChecker, settings)?;
        self.expect(State::Drafted, round)?;
        self.same_text(&verdict.text_hash)?;
        let passed = verdict.passed();
        self.verdict = Some(verdict);
        if passed {
            self.state = State::Checked;
        } else if self.revisions < settings.revision_limit() {
            self.revisions += 1;
            self.round += 1;
            self.state = State::Assigned;
        } else {
            self.state = State::Stopped(StopReason::FactCheck);
        }
        Ok(())
    }

    /// The editor proposes the checked draft to a person. The topic is
    /// checked again, because a draft can drift.
    ///
    /// # Errors
    /// For another actor, state or round.
    pub fn propose(
        &mut self,
        actor: Actor,
        round: u32,
        check: TopicCheck,
        settings: &Settings,
    ) -> Result<(), HandoffError> {
        only(actor, Role::Editor, settings)?;
        self.expect(State::Checked, round)?;
        self.state = match check {
            TopicCheck::Clear => State::Proposed,
            TopicCheck::NeedsPerson => State::Stopped(StopReason::Topic),
        };
        Ok(())
    }

    /// Replaces the draft. The verdict is dropped and the new text must be
    /// checked, which uses up a revision for an agent but not for a person.
    ///
    /// # Errors
    /// When `actor` is neither the editor nor a person, nothing is there to
    /// edit, the new draft is incomplete, or the editor has no revision left.
    pub fn edit(
        &mut self,
        actor: Actor,
        draft: Draft,
        settings: &Settings,
    ) -> Result<(), HandoffError> {
        editor_or_person(actor, settings)?;
        if !matches!(
            self.state,
            State::Drafted | State::Checked | State::Proposed
        ) {
            return Err(HandoffError::WrongState(self.state));
        }
        complete(&draft)?;
        if matches!(actor, Actor::Agent(_)) {
            if self.revisions >= settings.revision_limit() {
                return Err(HandoffError::NoRevisionLeft);
            }
            self.revisions += 1;
        }
        self.verdict = None;
        self.draft = Some(draft);
        self.round += 1;
        self.state = State::Drafted;
        Ok(())
    }

    /// A person releases the proposed draft. `text` is the hash of what the
    /// person saw, `released_today` the number of posts already released.
    ///
    /// # Errors
    /// For an agent, another state or text, no passed verdict on exactly
    /// this text, or when the daily limit is reached.
    pub fn approve(
        &mut self,
        actor: Actor,
        text: &TextHash,
        released_today: u32,
        settings: &Settings,
    ) -> Result<&Release, HandoffError> {
        let Actor::Person(approved_by) = actor else {
            return Err(HandoffError::NotAllowed(actor));
        };
        if !settings.enabled {
            return Err(HandoffError::SwitchedOff);
        }
        if self.state != State::Proposed {
            return Err(HandoffError::WrongState(self.state));
        }
        self.same_text(text)?;
        // The state already implies this. It is checked again because it is
        // the rule that matters most, and the data may come from storage.
        if !self
            .verdict
            .as_ref()
            .is_some_and(|v| v.passed() && v.text_hash == *text)
        {
            return Err(HandoffError::OtherText);
        }
        let limit = settings.daily_limit();
        if released_today >= limit {
            return Err(HandoffError::DailyLimit(limit));
        }
        self.state = State::Released;
        Ok(self.release.insert(Release {
            text_hash: text.clone(),
            approved_by,
        }))
    }

    /// The editor or a person turns the assignment down. A person can do
    /// so while everything is switched off.
    ///
    /// # Errors
    /// For another agent, or when the assignment already ended.
    pub fn reject(&mut self, actor: Actor, settings: &Settings) -> Result<(), HandoffError> {
        if !matches!(actor, Actor::Person(_)) {
            only(actor, Role::Editor, settings)?;
        }
        self.expect_open()?;
        self.state = State::Stopped(StopReason::Rejected);
        Ok(())
    }

    /// Reserves the highest possible cost of a model call before it
    /// starts. Returns false when the call could exceed the limit: the call
    /// must not be made and nothing is reserved, so there is nothing to
    /// settle. The assignment stops then, unless it already waits for a
    /// person, who needs no further call.
    ///
    /// # Errors
    /// When `role` is switched off or has nothing to do in this state, or
    /// the assignment already ended.
    pub fn reserve(
        &mut self,
        role: Role,
        max_micros: u64,
        settings: &Settings,
    ) -> Result<bool, HandoffError> {
        if !settings.allows(role) {
            return Err(HandoffError::SwitchedOff);
        }
        self.expect_open()?;
        let has_work = match self.state {
            State::Assigned => role == Role::Researcher,
            State::Drafted => matches!(role, Role::FactChecker | Role::Editor),
            _ => role == Role::Editor,
        };
        if !has_work {
            return Err(HandoffError::NotAllowed(Actor::Agent(role)));
        }
        let reserved = self.reserved_micros.saturating_add(max_micros);
        if self.spent_micros.saturating_add(reserved) > settings.post_cost_cap_micros {
            if self.state != State::Proposed {
                self.state = State::Stopped(StopReason::Cost);
            }
            return Ok(false);
        }
        self.reserved_micros = reserved;
        Ok(true)
    }

    /// Replaces a reservation by the real cost. Works in every state, since
    /// a call may end after the assignment was stopped. Call it once for each
    /// reservation that was granted, with the same amount.
    pub fn settle(&mut self, reserved_micros: u64, actual_micros: u64) {
        self.reserved_micros = self.reserved_micros.saturating_sub(reserved_micros);
        self.spent_micros = self.spent_micros.saturating_add(actual_micros);
    }

    /// Stops because an agent cannot do its step. Returns false, and changes
    /// nothing, when it has ended or already waits for a person.
    pub(crate) fn give_up(&mut self) -> bool {
        let working = matches!(
            self.state,
            State::Assigned | State::Drafted | State::Checked
        );
        if working {
            self.state = State::Stopped(StopReason::AgentFailed);
        }
        working
    }

    fn expect(&self, state: State, round: u32) -> Result<(), HandoffError> {
        if self.round != round {
            return Err(HandoffError::WrongRound {
                current: self.round,
                got: round,
            });
        }
        if self.state != state {
            return Err(HandoffError::WrongState(self.state));
        }
        Ok(())
    }

    fn expect_open(&self) -> Result<(), HandoffError> {
        if matches!(self.state, State::Released | State::Stopped(_)) {
            return Err(HandoffError::WrongState(self.state));
        }
        Ok(())
    }

    fn same_text(&self, text: &TextHash) -> Result<(), HandoffError> {
        if self.draft.as_ref().is_some_and(|d| d.text_hash() == *text) {
            Ok(())
        } else {
            Err(HandoffError::OtherText)
        }
    }
}

/// Refuses a draft without a title, a body or a source.
fn complete(draft: &Draft) -> Result<(), HandoffError> {
    if draft.is_complete() {
        Ok(())
    } else {
        Err(HandoffError::IncompleteDraft)
    }
}

/// Only the agent `role`, and only when it is switched on.
fn only(actor: Actor, role: Role, settings: &Settings) -> Result<(), HandoffError> {
    if actor != Actor::Agent(role) {
        return Err(HandoffError::NotAllowed(actor));
    }
    if !settings.allows(role) {
        return Err(HandoffError::SwitchedOff);
    }
    Ok(())
}

/// The editor or a person, while the newsroom is switched on.
fn editor_or_person(actor: Actor, settings: &Settings) -> Result<(), HandoffError> {
    match actor {
        Actor::Agent(_) => only(actor, Role::Editor, settings),
        Actor::Person(_) if settings.enabled => Ok(()),
        Actor::Person(_) => Err(HandoffError::SwitchedOff),
    }
}
