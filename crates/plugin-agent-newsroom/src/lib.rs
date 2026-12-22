//! Agent newsroom: a team of AI agents that drafts, checks and proposes
//! posts, and a person who releases them.
//!
//! This crate holds the rules only. It performs no I/O: it calls no model,
//! reads no database and publishes nothing. A caller stores an
//! [`Assignment`] and runs the agents; the assignment decides which step is
//! allowed next. Everything is off by default, see [`Settings`].

pub mod agents;
pub mod draft;
pub mod handoff;
pub mod settings;

pub use agents::{Role, Tool};
pub use draft::{Draft, TextHash};
pub use handoff::{
    Actor, Assignment, HandoffError, Release, State, StopReason, TopicCheck, Verdict,
};
pub use settings::{Settings, SettingsError};
