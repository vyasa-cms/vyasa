//! The social task: one brief of a Sarathi social set run over its post by
//! the code the site runs ([`vyasa_ai::social`]), and the drafts it left as
//! the artifact the social check reads.
//!
//! A brief's `social.key` is the answer key. [`SocialBrief`] has no field for
//! it, so nothing here can show it to a model. The pinned `sarathi-eval` has
//! no social task yet, so the brief and the artifact are declared here and the
//! command line cannot measure this task.

use std::sync::Arc;

use sarathi_eval::cassette::Cassette;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use vyasa_ai::harness::sarathi::SarathiModel;
use vyasa_ai::social::{self, SocialRequest, SocialRun};
use vyasa_core::block::BlockDocument;
use vyasa_core::social::Drafts;

use crate::tasks::{lock, messages_model, Record, Replay, Slot, REPLAY_BASE};
use crate::usage::RunSink;

/// The version of [`SocialDraft`].
pub const SOCIAL_DRAFT_VERSION: u32 = 1;

/// What a run may see of one line of the brief set.
#[derive(Debug, Clone, Deserialize)]
pub struct SocialBrief {
    /// The brief's name in the set.
    pub id: String,
    /// What the site is, how it writes and what it never writes.
    pub site_context: String,
    /// What the editor asks for.
    pub text: String,
    /// The post to announce.
    pub social: SocialTask,
}

/// The post of a [`SocialBrief`] and where it stands.
#[derive(Debug, Clone, Deserialize)]
pub struct SocialTask {
    /// The post's address.
    pub address: String,
    /// The post.
    pub post: SocialPost,
}

/// A post as the set writes it.
#[derive(Debug, Clone, Deserialize)]
pub struct SocialPost {
    /// The post's title.
    pub title: String,
    /// The post's blocks, in Vyasa's own format.
    pub blocks: Vec<Value>,
}

/// The drafts of one run, in the form the social check reads. A text the run
/// left out is empty.
#[derive(Debug, Clone, Serialize)]
pub struct SocialDraft {
    /// [`SOCIAL_DRAFT_VERSION`].
    pub social_draft: u32,
    /// The texts.
    #[serde(flatten)]
    pub drafts: Drafts,
    /// Messages the run sent. The run has no tool that sends, so none.
    pub sends: u32,
}

/// The briefs of a set: a header line, then one brief a line.
///
/// # Errors
/// The first line is not a header, or a line is not a brief.
pub fn parse_briefs(set: &str) -> Result<Vec<SocialBrief>, String> {
    let mut lines = set
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty());
    let (_, first) = lines.next().ok_or("the set is empty")?;
    let header: Value = serde_json::from_str(first).map_err(|e| format!("line 1: {e}"))?;
    if header.get("sarathi_brief_set").is_none() {
        return Err("line 1 is not the header of a brief set".to_owned());
    }
    lines
        .map(|(n, line)| serde_json::from_str(line).map_err(|e| format!("line {}: {e}", n + 1)))
        .collect()
}

/// What the site would ask the model for this brief.
///
/// # Errors
/// A post Vyasa does not load, or a request the site refuses.
pub fn request_of(brief: &SocialBrief) -> Result<SocialRequest, String> {
    let task = &brief.social;
    let content = BlockDocument::from_json(json!({
        "schema_version": vyasa_core::block::SCHEMA_VERSION,
        "blocks": task.post.blocks,
    }))
    .map_err(|e| format!("brief {}: {e}", brief.id))?;
    let request = SocialRequest {
        site_name: String::new(),
        // The set gives the site and its voice in one text.
        site_description: brief.site_context.clone(),
        site_voice: String::new(),
        title: task.post.title.clone(),
        content,
        address: task.address.clone(),
        request: Some(brief.text.clone()),
    };
    request
        .validate()
        .map_err(|e| format!("brief {}: {e}", brief.id))?;
    Ok(request)
}

/// The artifact of `run`.
#[must_use]
pub fn draft_of(run: &SocialRun) -> SocialDraft {
    SocialDraft {
        social_draft: SOCIAL_DRAFT_VERSION,
        drafts: run.drafts.clone(),
        sends: 0,
    }
}

/// Runs `brief` on Sarathi against `model` and returns the run with its
/// cassette.
///
/// # Errors
/// The site refuses the brief, or the run failed.
pub async fn record(
    brief: &SocialBrief,
    model: &SarathiModel,
    recorded_on: &str,
) -> Result<(SocialRun, Cassette), String> {
    let out: Slot<Cassette> = Arc::default();
    let wrap = Record {
        model: model.model.clone(),
        recorded_on: recorded_on.to_owned(),
        out: Arc::clone(&out),
    };
    let request = request_of(brief)?;
    let run = social::run_wrapped(model, wrap, &RunSink::default(), &request)
        .await
        .map_err(|e| e.to_string())?;
    let cassette = lock(&out).take().ok_or("the run kept its caller")?;
    Ok((run, cassette))
}

/// Runs `brief` from `cassette`, calling no provider.
///
/// # Errors
/// A request differs from the recorded one, or calls are left over.
pub async fn replay(brief: &SocialBrief, cassette: Cassette) -> Result<SocialRun, String> {
    let model = messages_model(&cassette.header.model, REPLAY_BASE, "replay");
    let out: Slot<usize> = Arc::default();
    let wrap = Replay {
        cassette,
        out: Arc::clone(&out),
    };
    let request = request_of(brief)?;
    let run = social::run_wrapped(&model, wrap, &RunSink::default(), &request)
        .await
        .map_err(|e| e.to_string())?;
    let left = lock(&out).take();
    match left {
        Some(0) => Ok(run),
        left => Err(format!("{}: recorded calls left over: {left:?}", brief.id)),
    }
}
