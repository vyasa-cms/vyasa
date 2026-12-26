//! Agent newsroom: a team of AI agents that drafts, checks and proposes
//! posts, and a person who releases them.
//!
//! The rules perform no I/O: an [`Assignment`] decides which step is allowed
//! next. [`NewsroomStore`] keeps assignments in the database. This crate calls
//! no model and publishes nothing; a caller runs the agents. Everything is off
//! by default, see [`Settings`].

pub mod agents;
pub mod draft;
pub mod handoff;
pub mod settings;
pub mod store;

pub use agents::{Role, Tool};
pub use draft::{Draft, TextHash};
pub use handoff::{
    Actor, Assignment, HandoffError, Release, State, StopReason, TopicCheck, Verdict,
};
pub use settings::{Settings, SettingsError};
pub use store::{NewsroomStore, Run, RunStart, RunStep, StoreError};
