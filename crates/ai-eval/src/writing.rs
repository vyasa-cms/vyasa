//! The writing task: one brief of a Sarathi writing set run over its post by
//! the code the site runs ([`vyasa_ai::writing`]), and the post it left as
//! the artifact the writing check reads.
//!
//! A brief's `rules` are the answer key. [`request_of`] builds the run's
//! request from every other field, and nothing here shows them to a model.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use sarathi_eval::brief::Brief;
use sarathi_eval::cassette::Cassette;
use sarathi_eval::ladder::{Ladder, Trigger};
use sarathi_eval::runner::{Harness as EvalHarness, HarnessError, HarnessOutput};
use sarathi_eval::writing::{WritingEdit, WritingKind as SetKind, WRITING_EDIT_VERSION};
use serde_json::json;
use vyasa_ai::harness::sarathi::SarathiModel;
use vyasa_ai::harness::Harness;
use vyasa_ai::writing::{self, Span, WritingKind, WritingOutcome, WritingRequest, WritingRun};
use vyasa_core::block::{Block, BlockDocument};

use crate::harness::{chain, sarathi_model, Target};
use crate::probe::{Probe, ProbeWrap};
use crate::tasks::{lock, messages_model, replayable, Record, Replay, Slot, REPLAY_BASE};
use crate::usage::RunSink;

/// The brief's post as blocks.
fn starter(brief: &Brief) -> Result<Vec<Block>, String> {
    let task = brief
        .writing
        .as_ref()
        .ok_or_else(|| format!("brief {}: no writing task", brief.id))?;
    let document = json!({
        "schema_version": vyasa_core::block::SCHEMA_VERSION,
        "blocks": task.post.blocks,
    });
    BlockDocument::from_json(document)
        .map(|d| d.blocks)
        .map_err(|e| format!("brief {}: {e}", brief.id))
}

/// What the site would ask the model for this brief.
///
/// # Errors
/// A brief with no writing task, a post Vyasa does not load, or a span or
/// request the site refuses.
pub fn request_of(brief: &Brief) -> Result<WritingRequest, String> {
    let blocks = starter(brief)?;
    let task = brief
        .writing
        .as_ref()
        .ok_or_else(|| format!("brief {}: no writing task", brief.id))?;
    let request = WritingRequest {
        site_name: String::new(),
        site_description: brief.site_context.clone(),
        style_guide: None,
        post_title: task.post.title.clone(),
        blocks,
        kind: match task.kind {
            SetKind::Draft => WritingKind::Draft,
            SetKind::Rewrite => WritingKind::Rewrite,
            SetKind::Shorten => WritingKind::Shorten,
            SetKind::Expand => WritingKind::Expand,
            SetKind::Continue => WritingKind::Continue,
            SetKind::Fix => WritingKind::Fix,
        },
        span: Span {
            start: task.span.start,
            len: task.span.len,
        },
        request: brief.text.clone(),
    };
    request
        .validate()
        .map_err(|e| format!("brief {}: {e}", brief.id))?;
    Ok(request)
}

/// The post as `run` left it: the whole of it, unchanged when the run made no
/// change.
///
/// # Errors
/// The post does not serialise.
pub fn edit_of(request: &WritingRequest, run: &WritingRun) -> Result<WritingEdit, String> {
    let blocks = match &run.outcome {
        WritingOutcome::Changed { blocks, .. } => blocks.clone(),
        WritingOutcome::NoChange { .. } | WritingOutcome::Nothing => request.blocks.clone(),
    };
    let document = BlockDocument::new(blocks);
    let errors = document
        .validate()
        .err()
        .map(|e| e.to_string())
        .into_iter()
        .collect();
    let blocks = document
        .blocks
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("the post does not serialise: {e}"))?;
    Ok(WritingEdit {
        writing_edit: WRITING_EDIT_VERSION,
        errors,
        title: request.post_title.clone(),
        blocks,
    })
}

/// Runs `brief` on Sarathi against `model` and returns the run with its
/// cassette.
///
/// # Errors
/// The brief has no writing task, a replay cannot repeat the settings of
/// `model`, or the run failed.
pub async fn record(
    brief: &Brief,
    model: &SarathiModel,
    recorded_on: &str,
) -> Result<(WritingRun, Cassette), String> {
    replayable(model)?;
    let out: Slot<Cassette> = Arc::default();
    let wrap = Record {
        model: model.model.clone(),
        recorded_on: recorded_on.to_owned(),
        out: Arc::clone(&out),
    };
    let request = request_of(brief)?;
    let run = writing::run_wrapped(model, wrap, &RunSink::default(), &request)
        .await
        .map_err(|e| e.to_string())?;
    let cassette = lock(&out).take().ok_or("the run kept its caller")?;
    Ok((run, cassette))
}

/// Runs `brief` from `cassette`, calling no provider.
///
/// # Errors
/// A request differs from the recorded one, or calls are left over.
pub async fn replay(brief: &Brief, cassette: Cassette) -> Result<WritingRun, String> {
    let model = messages_model(&cassette.header.model, REPLAY_BASE, "replay");
    let out: Slot<usize> = Arc::default();
    let wrap = Replay {
        cassette,
        out: Arc::clone(&out),
    };
    let request = request_of(brief)?;
    let run = writing::run_wrapped(&model, wrap, &RunSink::default(), &request)
        .await
        .map_err(|e| e.to_string())?;
    let left = lock(&out).take();
    match left {
        Some(0) => Ok(run),
        left => Err(format!("{}: recorded calls left over: {left:?}", brief.id)),
    }
}

/// Escalates a run that left the post invalid or did not change it: what the
/// site can see without the answer key.
#[derive(Debug, Clone, Copy, Default)]
struct HostCheck;

impl Trigger for HostCheck {
    fn escalate(&self, brief: &Brief, out: &HarnessOutput) -> Option<String> {
        let Ok(edit) = serde_json::from_str::<WritingEdit>(&out.artifact) else {
            return Some("no post came back".to_owned());
        };
        if let Some(error) = edit.errors.first() {
            return Some(format!("the post is invalid: {error}"));
        }
        let unchanged = request_of(brief)
            .ok()
            .and_then(|r| serde_json::to_value(r.blocks).ok())
            .is_some_and(|before| before == serde_json::Value::from(edit.blocks));
        unchanged.then(|| "the post is unchanged".to_owned())
    }
}

/// One harness on one slot, for the writing task.
#[derive(Debug)]
pub struct WritingArm {
    /// The arm's name in the run configuration.
    pub name: String,
    /// Vyasa's loop, or Sarathi.
    pub harness: Harness,
    /// Whether Sarathi's prompt cache is on.
    pub prompt_cache: bool,
    /// The slot's model.
    pub target: Target,
    /// The slot's name, for the saved outputs.
    pub slot: String,
    /// Where each run's output is saved for a person to read.
    pub artifacts: PathBuf,
    /// The strong rung, when the slot is a ladder.
    pub then: Option<Box<WritingArm>>,
}

/// The first rung alone, so that the ladder does not recurse.
struct Rung<'a>(&'a WritingArm);

impl EvalHarness for Rung<'_> {
    fn run(&self, brief: &Brief, model: &str, run: u32) -> Result<HarnessOutput, HarnessError> {
        self.0.run_rung(brief, model, run)
    }
}

impl EvalHarness for WritingArm {
    fn run(&self, brief: &Brief, model: &str, run: u32) -> Result<HarnessOutput, HarnessError> {
        match &self.then {
            None => self.run_rung(brief, model, run),
            Some(then) => Ladder {
                first: &Rung(self),
                then: &Rung(then),
                then_model: then.target.model.clone(),
                trigger: &HostCheck,
            }
            .run(brief, model, run),
        }
    }
}

impl WritingArm {
    fn run_rung(
        &self,
        brief: &Brief,
        model: &str,
        run: u32,
    ) -> Result<HarnessOutput, HarnessError> {
        if model != self.target.model {
            return Err(HarnessError::new(format!(
                "this arm runs `{}`, not `{model}`",
                self.target.model
            )));
        }
        let request = request_of(brief).map_err(HarnessError::new)?;
        let sink = RunSink::default();
        let probe = Probe::new(false);
        let started = Instant::now();
        let done = self.drive(&request, &sink, &probe);
        let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let edit = match &done {
            Ok(done) => Some(edit_of(&request, done).map_err(HarnessError::new)?),
            Err(_) => None,
        };
        let mut out = HarnessOutput {
            artifact: edit
                .as_ref()
                .map(WritingEdit::to_artifact)
                .transpose()
                .map_err(|e| HarnessError::new(format!("the edit does not serialise: {e}")))?
                .unwrap_or_default(),
            valid_ops: done
                .as_ref()
                .map_or(0, |d| u32::try_from(d.valid_ops).unwrap_or(u32::MAX)),
            total_ops: done
                .as_ref()
                .map_or(0, |d| u32::try_from(d.total_ops).unwrap_or(u32::MAX)),
            usage: sink.usage(),
            steps: sink.calls(),
            wall_ms,
            escalation: None,
        };
        let failure = if probe.unread() {
            Some("a model reply could not be read: the run's cost is unknown".to_owned())
        } else if let Err(e) = &done {
            Some(e.clone())
        } else if probe.unbilled() {
            Some("a model reply carried no usage: the run's cost is unknown".to_owned())
        } else {
            None
        };
        self.save(
            brief,
            run,
            &json!({
                "brief": brief.id,
                "model": model,
                "run": run,
                "error": failure,
                "reply": done.as_ref().ok().map(|d| &d.agent.reply),
                "steps": done.as_ref().ok().map(|d| &d.agent.steps),
                "edit": edit,
            }),
        );
        match failure {
            Some(message) => {
                out.artifact = String::new();
                Err(HarnessError::after(message, out))
            }
            None => Ok(out),
        }
    }

    /// The run on this arm's harness, as the site makes it.
    fn drive(
        &self,
        request: &WritingRequest,
        sink: &RunSink,
        probe: &Arc<Probe>,
    ) -> Result<WritingRun, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        let t = &self.target;
        runtime.block_on(async {
            let done = match self.harness {
                Harness::Vyasa => {
                    let provider = chain(t, probe)?;
                    writing::run(Harness::Vyasa, &provider, None, sink, &t.model, request).await
                }
                Harness::Sarathi => {
                    let model = sarathi_model(t, self.prompt_cache);
                    let wrap = ProbeWrap {
                        probe: Arc::clone(probe),
                        wire: model.wire,
                        native_tools: t.native_tools,
                    };
                    writing::run_wrapped(&model, wrap, sink, request).await
                }
            };
            done.map_err(|e| e.to_string())
        })
    }

    /// Writes what the run produced. A write that fails is reported and does
    /// not lose a run that was paid for.
    fn save(&self, brief: &Brief, run: u32, document: &serde_json::Value) {
        let dir = self.artifacts.join(format!("{}.{}", self.name, self.slot));
        let path = dir.join(format!("{}-{run}.json", brief.id));
        let written = std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&path, format!("{document:#}\n")));
        if let Err(e) = written {
            eprintln!("could not save {}: {e}", path.display());
        }
    }
}
