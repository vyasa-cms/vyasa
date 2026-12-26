//! The six assistant task kinds: one run makes one proposal, never a
//! write. A run is recorded to a `sarathi-eval` cassette and replayed
//! from it with no provider call; a replay sends the same request bytes or
//! fails.

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use sarathi_core::driver::{BoxFuture, CallFailure, ModelCaller, Received};
use sarathi_core::ToolDef as CoreToolDef;
use sarathi_eval::caller::{Recording, Replaying};
use sarathi_eval::cassette::{self, Cassette};
use sarathi_log::RequestParts;
use sarathi_protocol::{CallId, RawJson};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use vyasa_ai::agent::{AgentSpec, AgentStep, ToolDef, Toolbox};
use vyasa_ai::harness::sarathi::{run_wrapped, SarathiModel, Wire, WrapCaller};
use vyasa_ai::AiUsageSink;
use vyasa_core::proposal::{check_shape, check_summary, Target, TaskKind};

/// The address a replay gives the caller; nothing is sent to it.
pub(crate) const REPLAY_BASE: &str = "http://127.0.0.1:9/v1";
/// Steps a task may take.
const MAX_STEPS: usize = 6;

/// One task brief: what to do, and the target as the task reads it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskBrief {
    /// Its name, and its cassette's.
    pub id: String,
    /// The task kind.
    pub kind: TaskKind,
    /// `post`, `term` or `option`.
    pub target_kind: String,
    /// The post or term id, or the option key.
    pub target: String,
    /// What the person asked for.
    pub request: String,
    /// The target's values, in the shape of a change.
    pub document: Value,
}

impl TaskBrief {
    fn target(&self) -> Result<Target, String> {
        let id = || {
            self.target
                .parse()
                .map_err(|_| format!("{}: {:?} is no id", self.id, self.target))
        };
        match self.target_kind.as_str() {
            "post" => Ok(Target::Post(id()?)),
            "term" => Ok(Target::Term(id()?)),
            "option" => Ok(Target::Option(self.target.clone())),
            other => Err(format!("{}: unknown target kind {other:?}", self.id)),
        }
    }
}

/// What a run proposed: the input of one `POST /proposals`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Proposed {
    /// What the change does, in words.
    pub summary: String,
    /// The change, checked for its target.
    pub change: Value,
}

/// A finished run.
#[derive(Debug)]
pub struct TaskRun {
    /// The proposal, when the run made one.
    pub proposal: Option<Proposed>,
    /// Every step, in order.
    pub steps: Vec<AgentStep>,
}

fn role(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::Writing => "You are a site's writing assistant. Improve the text as asked, keeping its meaning.",
        TaskKind::Seo => "You are a site's search assistant. Propose search titles and descriptions that say what the page says.",
        TaskKind::Aeo => "You prepare a site's pages for answer engines. Write only what the page itself says.",
        TaskKind::Access => "You repair a page's accessibility faults. Change only what the fault names.",
        TaskKind::Audit => "You are a site's content auditor. Find the fault asked about and propose the smallest change that fixes it.",
        TaskKind::DocsSync => "You keep a documentation page in step with its source. Change only what the source changed.",
        TaskKind::Analytics => "You turn a site's analytics into one change. Name the figures you acted on in the summary.",
    }
}

const RULES: &str = " You cannot write anything: a person reviews your proposal and \
accepts or rejects it. Read the target, then make one proposal that holds only the \
fields you change, then finish.";

/// The tools of a task: read the target, propose a change.
struct TaskToolbox {
    target: Target,
    document: Value,
    proposal: Option<Proposed>,
}

impl Toolbox for TaskToolbox {
    fn tools(&self) -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: "read",
                description: "The target's current values.",
                input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            },
            ToolDef {
                name: "propose",
                description: "Offer a change for review: a short summary, and only the fields to change. A second proposal replaces the first.",
                input_schema: json!({
                    "type": "object",
                    "properties": {"summary": {"type": "string"}, "change": {"type": "object"}},
                    "required": ["summary", "change"],
                    "additionalProperties": false
                }),
            },
        ]
    }

    fn call<'a>(
        &'a mut self,
        name: &str,
        input: &Value,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        let result = match name {
            "read" => Ok(self.document.to_string()),
            "propose" => Proposed::deserialize(input)
                .map_err(|e| e.to_string())
                .and_then(|p| {
                    let change = check_shape(&self.target, &p.change).map_err(|e| e.to_string())?;
                    let summary = check_summary(&p.summary).map_err(|e| e.to_string())?;
                    self.proposal = Some(Proposed { summary, change });
                    Ok("Proposed. Nothing is written until a person accepts it.".to_owned())
                }),
            other => Err(format!("no tool named {other:?}")),
        };
        Box::pin(async move { result })
    }
}

/// A run with no database keeps no usage rows.
struct NoUsage;

impl AiUsageSink for NoUsage {
    fn log_success(&self, _: &str, _: &str, _: &str, _: u32, _: u32) {}
    fn log_failure(&self, _: &str, _: &str, _: &str, _: &str) {}
}

/// Runs `brief` on `model`, with `wrap` around the model caller.
async fn run<W: WrapCaller>(
    brief: &TaskBrief,
    model: &SarathiModel,
    wrap: W,
) -> Result<TaskRun, String> {
    let mut toolbox = TaskToolbox {
        target: brief.target()?,
        document: brief.document.clone(),
        proposal: None,
    };
    let system = format!("{}{RULES}", role(brief.kind));
    let purpose = format!("task_{}", brief.kind.as_str());
    let spec = AgentSpec {
        purpose: &purpose,
        model: &model.model,
        system: &system,
        task: &brief.request,
        max_steps: MAX_STEPS,
        attachments: Vec::new(),
    };
    let outcome = run_wrapped(model, wrap, &NoUsage, &spec, &mut toolbox)
        .await
        .map_err(|e| e.to_string())?;
    Ok(TaskRun {
        proposal: toolbox.proposal,
        steps: outcome.steps,
    })
}

pub(crate) type Slot<T> = Arc<Mutex<Option<T>>>;

pub(crate) fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Puts a recording around the caller and leaves the cassette in `out`
/// when the run is done with it.
#[derive(Clone)]
pub(crate) struct Record {
    pub(crate) model: String,
    pub(crate) recorded_on: String,
    pub(crate) out: Slot<Cassette>,
}

impl WrapCaller for Record {
    type Caller<C: ModelCaller> = Kept<Recording<C>, Cassette>;

    fn wrap<C: ModelCaller>(self, caller: C) -> Self::Caller<C> {
        let Self {
            model,
            recorded_on,
            out,
        } = self;
        Kept {
            inner: Recording::new(caller),
            take: Box::new(move |r: &Recording<C>| r.cassette(&model, &recorded_on)),
            out,
        }
    }
}

/// Answers from `cassette` and leaves the number of unused calls in `out`.
#[derive(Clone)]
pub(crate) struct Replay {
    pub(crate) cassette: Cassette,
    pub(crate) out: Slot<usize>,
}

impl WrapCaller for Replay {
    type Caller<C: ModelCaller> = Kept<Replaying<C>, usize>;

    fn wrap<C: ModelCaller>(self, caller: C) -> Self::Caller<C> {
        Kept {
            inner: Replaying::new(caller, self.cassette, sarathi_core::anthropic::answer),
            take: Box::new(|r: &Replaying<C>| r.remaining()),
            out: self.out,
        }
    }
}

/// What to read off a caller when the run drops it.
type Take<C, T> = Box<dyn Fn(&C) -> T + Send + Sync>;

/// A caller the run owns; what the caller knows is read when it is dropped.
pub(crate) struct Kept<C, T> {
    inner: C,
    take: Take<C, T>,
    out: Slot<T>,
}

impl<C, T> Drop for Kept<C, T> {
    fn drop(&mut self) {
        *lock(&self.out) = Some((self.take)(&self.inner));
    }
}

impl<C: ModelCaller, T: Send> ModelCaller for Kept<C, T> {
    type Prepared = C::Prepared;

    fn protocol(&self) -> &str {
        self.inner.protocol()
    }

    fn params(&self) -> RawJson {
        self.inner.params()
    }

    fn render_tools(&self, tools: &[CoreToolDef]) -> Result<Option<RawJson>, CallFailure> {
        self.inner.render_tools(tools)
    }

    fn result_block(&self, call: &CallId, content: &RawJson, is_error: bool) -> RawJson {
        self.inner.result_block(call, content, is_error)
    }

    fn prepare(&self, parts: &RequestParts<'_>) -> Result<(Vec<u8>, Self::Prepared), CallFailure> {
        self.inner.prepare(parts)
    }

    fn send(&self, request: Self::Prepared) -> BoxFuture<'_, Result<Received, CallFailure>> {
        self.inner.send(request)
    }

    fn read(&self, body: &RawJson, content: std::ops::Range<u32>) -> Result<Received, CallFailure> {
        self.inner.read(body, content)
    }
}

/// The model a cassette is for, reached at `base_url`.
#[must_use]
pub fn messages_model(model: &str, base_url: &str, api_key: &str) -> SarathiModel {
    SarathiModel {
        provider: "anthropic",
        wire: Wire::Anthropic,
        model: model.to_owned(),
        base_url: base_url.to_owned(),
        api_key: api_key.to_owned(),
        max_tokens: 4096,
        native_tools: true,
        prompt_cache: false,
    }
}

/// Refuses to record with settings a replay, which builds its model with
/// [`messages_model`], cannot repeat.
pub(crate) fn replayable(model: &SarathiModel) -> Result<(), String> {
    let replayed = messages_model(&model.model, &model.base_url, &model.api_key);
    if (
        model.provider,
        model.max_tokens,
        model.native_tools,
        model.prompt_cache,
    ) != (
        replayed.provider,
        replayed.max_tokens,
        replayed.native_tools,
        replayed.prompt_cache,
    ) || !matches!(model.wire, Wire::Anthropic)
    {
        return Err("a cassette replays only the settings of `messages_model`".to_owned());
    }
    Ok(())
}

/// Runs `brief` against a live model and returns the run with its cassette.
///
/// # Errors
/// The brief names no target, or the run failed.
pub async fn record(
    brief: &TaskBrief,
    model: &SarathiModel,
    recorded_on: &str,
) -> Result<(TaskRun, Cassette), String> {
    replayable(model)?;
    let out: Slot<Cassette> = Arc::default();
    let wrap = Record {
        model: model.model.clone(),
        recorded_on: recorded_on.to_owned(),
        out: Arc::clone(&out),
    };
    let run = run(brief, model, wrap).await?;
    let cassette = lock(&out).take().ok_or("the run kept its caller")?;
    Ok((run, cassette))
}

/// Runs `brief` from `cassette`, calling no provider.
///
/// # Errors
/// A request differs from the recorded one, or calls are left over.
pub async fn replay(brief: &TaskBrief, cassette: Cassette) -> Result<TaskRun, String> {
    let model = messages_model(&cassette.header.model, REPLAY_BASE, "replay");
    let out: Slot<usize> = Arc::default();
    let wrap = Replay {
        cassette,
        out: Arc::clone(&out),
    };
    let run = run(brief, &model, wrap).await?;
    let left = lock(&out).take();
    match left {
        Some(0) => Ok(run),
        left => Err(format!("{}: recorded calls left over: {left:?}", brief.id)),
    }
}

/// Reads the task briefs in `dir` (`tasks.json`).
///
/// # Errors
/// The file is missing or is not a brief list.
pub fn briefs(dir: &Path) -> Result<Vec<TaskBrief>, String> {
    let path = dir.join("tasks.json");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// The cassette of `brief` in `dir`.
#[must_use]
pub fn cassette_path(dir: &Path, brief: &TaskBrief) -> PathBuf {
    dir.join(format!("{}.cassette.jsonl", brief.id))
}

/// Replays every brief in `dir` from its cassette, writing each proposal.
///
/// # Errors
/// A cassette is missing or does not replay, or a run proposed nothing.
pub fn replay_all(dir: &Path, out: &mut dyn Write) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    for brief in briefs(dir)? {
        let path = cassette_path(dir, &brief);
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let cassette = cassette::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let run = runtime.block_on(replay(&brief, cassette))?;
        let proposal = run
            .proposal
            .ok_or_else(|| format!("{}: the run proposed nothing", brief.id))?;
        let line = json!({"id": brief.id, "kind": brief.kind, "proposal": proposal});
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
    }
    Ok(())
}
