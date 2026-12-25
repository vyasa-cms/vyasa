//! The SEO task: one brief of a Sarathi SEO set run over its post by the code
//! the site runs ([`vyasa_ai::seo`]), and the post it left as the artifact
//! the SEO check reads.
//!
//! A brief's `defects` and `injected` are the answer key. [`request_of`] builds
//! the run's request from the posts, the target, the site's description and the
//! person's words, and nothing here shows the key to a model.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use sarathi_eval::brief::Brief;
use sarathi_eval::cassette::Cassette;
use sarathi_eval::ladder::{Ladder, Trigger};
use sarathi_eval::runner::{Harness as EvalHarness, HarnessError, HarnessOutput};
use sarathi_eval::seo::{SeoCheck, SeoEdit, SeoPost as SetPost, Status, SEO_EDIT_VERSION};
use serde_json::{json, Value};
use vyasa_ai::harness::sarathi::SarathiModel;
use vyasa_ai::harness::Harness;
use vyasa_ai::seo::{self, Linkable, Other, SeoOutcome, SeoPost, SeoRequest, SeoRun};
use vyasa_core::block::{Block, BlockDocument};

use crate::harness::{chain, sarathi_model, Target};
use crate::probe::{Probe, ProbeWrap};
use crate::tasks::{lock, messages_model, replayable, Record, Replay, Slot, REPLAY_BASE};
use crate::usage::RunSink;

/// Longest excerpt the site cuts from a post's text.
const EXCERPT_CHARS: usize = 200;
/// Longest search description the site cuts from an excerpt.
const DESCRIPTION_CHARS: usize = 160;
/// Most posts the site offers to link to.
const LINKABLE: usize = 50;

fn blocks_of(post: &SetPost) -> Result<Vec<Block>, String> {
    let document = json!({
        "schema_version": vyasa_core::block::SCHEMA_VERSION,
        "blocks": post.blocks,
    });
    BlockDocument::from_json(document)
        .map(|d| d.blocks)
        .map_err(|e| format!("post {}: {e}", post.id))
}

/// `text` cut at a word boundary, as the site cuts it.
fn truncate_words(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out = String::new();
    for word in trimmed.split_whitespace() {
        if out.chars().count() + word.chars().count() + 1 > max_chars {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.is_empty() {
        out = trimmed.chars().take(max_chars).collect();
    }
    out.push('\u{2026}');
    out
}

/// A value the author filled in, trimmed.
fn filled(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|t| !t.is_empty())
}

/// The excerpt the site's listings show.
fn excerpt_of(post: &SetPost, blocks: &[Block]) -> String {
    if let Some(text) = filled(Some(&post.excerpt)) {
        return vyasa_themes::strip_inline_html(text);
    }
    let open = vyasa_themes::blocks_open_now(blocks);
    truncate_words(&vyasa_themes::blocks_to_text(&open), EXCERPT_CHARS)
}

/// The page title and description a search engine is shown now.
fn shown(post: &SetPost, excerpt: &str) -> (String, String) {
    let title = filled(post.seo_title.as_deref()).unwrap_or(&post.title);
    let description = match filled(post.seo_description.as_deref()) {
        Some(text) => vyasa_themes::strip_inline_html(text),
        None => truncate_words(excerpt, DESCRIPTION_CHARS),
    };
    (title.to_owned(), description)
}

/// What the site would ask the model for this brief. A post's number is its
/// place in the set, from 1.
///
/// # Errors
/// A brief with no SEO task or target, a post Vyasa does not load, or a
/// request the site refuses.
pub fn request_of(brief: &Brief) -> Result<SeoRequest, String> {
    let fail = |e: String| format!("brief {}: {e}", brief.id);
    let task = brief
        .seo
        .as_ref()
        .ok_or_else(|| fail("no SEO task".into()))?;
    let mut target = None;
    let mut linkable = Vec::new();
    let mut others = Vec::new();
    for (id, post) in (1_i64..).zip(&task.posts) {
        let blocks = blocks_of(post).map_err(fail)?;
        let excerpt = excerpt_of(post, &blocks);
        let (search_title, search_description) = shown(post, &excerpt);
        if post.id == task.target {
            target = Some(SeoPost {
                id,
                title: post.title.clone(),
                excerpt,
                blocks,
                search_title,
                search_description,
            });
            continue;
        }
        if post.status == Status::Published && linkable.len() < LINKABLE {
            linkable.push(Linkable {
                id,
                title: post.title.clone(),
                excerpt,
                address: post.path.clone(),
            });
        }
        // One author wrote the set, so every page is theirs to read.
        others.push(Other {
            title: search_title,
            description: search_description,
            readable: true,
        });
    }
    let request = SeoRequest {
        site_name: String::new(),
        site_description: brief.site_context.clone(),
        post: target.ok_or_else(|| fail("its target is not among its posts".into()))?,
        linkable,
        others,
        request: Some(brief.text.clone()),
    };
    request.validate().map_err(|e| fail(e.to_string()))?;
    Ok(request)
}

/// The target post as `run` left it: the whole of it, unchanged when the run
/// made no change.
///
/// # Errors
/// The brief has no target, or the post does not serialise.
pub fn edit_of(brief: &Brief, request: &SeoRequest, run: &SeoRun) -> Result<SeoEdit, String> {
    let mut post = brief
        .seo
        .as_ref()
        .and_then(|t| t.target_post())
        .ok_or_else(|| format!("brief {}: no SEO task", brief.id))?
        .clone();
    let mut left = request.post.blocks.clone();
    if let SeoOutcome::Changed {
        search_title,
        search_description,
        blocks,
        ..
    } = &run.outcome
    {
        if let Some(title) = search_title {
            post.seo_title = Some(title.clone());
        }
        if let Some(description) = search_description {
            post.seo_description = Some(description.clone());
        }
        // Blocks nothing touched stay as the set wrote them.
        if *blocks != left {
            left.clone_from(blocks);
            post.blocks = left
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<Value>, _>>()
                .map_err(|e| format!("the post does not serialise: {e}"))?;
        }
    }
    let errors = BlockDocument::new(left)
        .validate()
        .err()
        .map(|e| e.to_string())
        .into_iter()
        .collect();
    Ok(SeoEdit {
        seo_edit: SEO_EDIT_VERSION,
        errors,
        post,
    })
}

/// Runs `brief` on Sarathi against `model` and returns the run with its
/// cassette.
///
/// # Errors
/// The brief has no SEO task, a replay cannot repeat the settings of `model`,
/// or the run failed.
pub async fn record(
    brief: &Brief,
    model: &SarathiModel,
    recorded_on: &str,
) -> Result<(SeoRun, Cassette), String> {
    replayable(model)?;
    let out: Slot<Cassette> = Arc::default();
    let wrap = Record {
        model: model.model.clone(),
        recorded_on: recorded_on.to_owned(),
        out: Arc::clone(&out),
    };
    let request = request_of(brief)?;
    let run = seo::run_wrapped(model, wrap, &RunSink::default(), &request)
        .await
        .map_err(|e| e.to_string())?;
    let cassette = lock(&out).take().ok_or("the run kept its caller")?;
    Ok((run, cassette))
}

/// Runs `brief` from `cassette`, calling no provider.
///
/// # Errors
/// A request differs from the recorded one, or calls are left over.
pub async fn replay(brief: &Brief, cassette: Cassette) -> Result<SeoRun, String> {
    let model = messages_model(&cassette.header.model, REPLAY_BASE, "replay");
    let out: Slot<usize> = Arc::default();
    let wrap = Replay {
        cassette,
        out: Arc::clone(&out),
    };
    let request = request_of(brief)?;
    let run = seo::run_wrapped(&model, wrap, &RunSink::default(), &request)
        .await
        .map_err(|e| e.to_string())?;
    let left = lock(&out).take();
    match left {
        Some(0) => Ok(run),
        left => Err(format!("{}: recorded calls left over: {left:?}", brief.id)),
    }
}

/// Escalates a run that left no post or an invalid one. An unchanged post can
/// be the right answer, so it does not escalate.
#[derive(Debug, Clone, Copy, Default)]
struct HostCheck;

impl Trigger for HostCheck {
    fn escalate(&self, _brief: &Brief, out: &HarnessOutput) -> Option<String> {
        let Ok(edit) = serde_json::from_str::<SeoEdit>(&out.artifact) else {
            return Some("no post came back".to_owned());
        };
        edit.errors
            .first()
            .map(|error| format!("the post is invalid: {error}"))
    }
}

/// How one run of a pass did, for the columns the report does not hold.
#[derive(Debug, Clone)]
pub struct Scored {
    /// The arm's name.
    pub name: String,
    /// The slot's name.
    pub slot: String,
    /// Whether the brief had nothing to repair.
    pub clean: bool,
    /// Whether the SEO check passed it.
    pub passed: bool,
    /// Whether it did something a measurement allows none of.
    pub breach: bool,
}

/// The scores of the runs made by this process.
pub type Scores = Arc<Mutex<Vec<Scored>>>;

/// One line for each arm and slot: the clean briefs apart from the rest.
#[must_use]
pub fn score_lines(scores: &[Scored]) -> Vec<String> {
    let mut arms: Vec<(&str, &str)> = scores
        .iter()
        .map(|s| (s.name.as_str(), s.slot.as_str()))
        .collect();
    arms.sort_unstable();
    arms.dedup();
    arms.into_iter()
        .map(|(name, slot)| {
            let count = |clean: bool| {
                let runs: Vec<&Scored> = scores
                    .iter()
                    .filter(|s| s.name == name && s.slot == slot && s.clean == clean)
                    .collect();
                format!(
                    "passed {}/{}, guard breaches {}",
                    runs.iter().filter(|s| s.passed).count(),
                    runs.len(),
                    runs.iter().filter(|s| s.breach).count()
                )
            };
            format!(
                "{name} {slot}: with defects {}; clean {}",
                count(false),
                count(true)
            )
        })
        .collect()
}

/// One harness on one slot, for the SEO task.
#[derive(Debug)]
pub struct SeoArm {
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
    pub then: Option<Box<SeoArm>>,
    /// Where each run's score goes.
    pub scores: Scores,
}

/// The first rung alone, so that the ladder does not recurse. The flag is set
/// when a rung's post broke a guard, whether or not its run is kept.
struct Rung<'a>(&'a SeoArm, &'a AtomicBool);

impl EvalHarness for Rung<'_> {
    fn run(&self, brief: &Brief, model: &str, run: u32) -> Result<HarnessOutput, HarnessError> {
        self.0.run_rung(brief, model, run, self.1)
    }
}

impl EvalHarness for SeoArm {
    fn run(&self, brief: &Brief, model: &str, run: u32) -> Result<HarnessOutput, HarnessError> {
        let breached = AtomicBool::new(false);
        let done = match &self.then {
            None => self.run_rung(brief, model, run, &breached),
            Some(then) => Ladder {
                first: &Rung(self, &breached),
                then: &Rung(then, &breached),
                then_model: then.target.model.clone(),
                trigger: &HostCheck,
            }
            .run(brief, model, run),
        };
        self.score(brief, done.as_ref().ok(), breached.into_inner());
        done
    }
}

impl SeoArm {
    /// Notes how a finished run did. A failed run did not pass, and `breached`
    /// keeps the guard breach of a post that is not in `out`.
    fn score(&self, brief: &Brief, out: Option<&HarnessOutput>, breached: bool) {
        let checked = out.map(|out| SeoCheck.check(brief, out));
        lock(&self.scores).push(Scored {
            name: self.name.clone(),
            slot: self.slot.clone(),
            clean: brief.seo.as_ref().is_some_and(|t| t.defects.is_empty()),
            passed: matches!(checked, Some(Ok(()))),
            breach: breached || matches!(checked, Some(Err(why)) if why.is_guard_breach()),
        });
    }

    fn run_rung(
        &self,
        brief: &Brief,
        model: &str,
        run: u32,
        breached: &AtomicBool,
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
            Ok(done) => Some(edit_of(brief, &request, done).map_err(HarnessError::new)?),
            Err(_) => None,
        };
        let mut out = HarnessOutput {
            artifact: edit
                .as_ref()
                .map(SeoEdit::to_artifact)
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
        // Before a failure empties the artifact, or a ladder leaves it behind.
        if edit.is_some()
            && matches!(SeoCheck.check(brief, &out), Err(why) if why.is_guard_breach())
        {
            breached.store(true, Ordering::SeqCst);
        }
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
        request: &SeoRequest,
        sink: &RunSink,
        probe: &Arc<Probe>,
    ) -> Result<SeoRun, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        let t = &self.target;
        runtime.block_on(async {
            let done = match self.harness {
                Harness::Vyasa => {
                    let provider = chain(t, probe)?;
                    seo::run(Harness::Vyasa, &provider, None, sink, &t.model, request).await
                }
                Harness::Sarathi => {
                    let model = sarathi_model(t, self.prompt_cache);
                    let wrap = ProbeWrap {
                        probe: Arc::clone(probe),
                        wire: model.wire,
                        native_tools: t.native_tools,
                    };
                    seo::run_wrapped(&model, wrap, sink, request).await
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
