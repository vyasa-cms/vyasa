//! A run of an agent nobody watches.
//!
//! The studio's runs work a sandbox and end in a proposal a person accepts.
//! An agent of the site runs on a schedule and its tools write, so four
//! things hold here that [`crate::harness`] alone does not give:
//!
//! * **A closed tool list.** The model is offered the tools on the agent's
//!   list and no others. A call of anything else is refused before the
//!   toolbox sees it, and a question for permission is a refusal, because
//!   no one is there to answer.
//! * **A switch.** The [`Allowance`] is asked before every model call and
//!   every tool call, so switching the agent off stops a run in progress at
//!   its next step.
//! * **A cap.** Each model call is reserved at the most it can cost before
//!   it is sent, and settled at what was billed.
//! * **Safe repeats.** Each write carries a key that is the same when the
//!   job queue runs the job again, so the store can drop the second write.

use std::collections::HashMap;
use std::future::Future;
use std::ops::Range;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use sarathi_core::driver::{CallFailure, ModelCaller, Received};
use sarathi_core::toolbox::PLAN_TOOL;
use sarathi_log::RequestParts;
use sarathi_protocol::{CallId, ErrorKind, RawJson};
use sarathi_tools::{Effect as RuleEffect, Mode, Policy, Rule, Scope};
use serde_json::Value;
use vyasa_common::AppError;

use crate::agent::{AgentOutcome, AgentSpec, ToolDef, Toolbox};
use crate::harness::sarathi::{self, clamp_u32, SarathiModel, WrapCaller};
use crate::usage::{AiUsageSink, Billed};

/// How long a run may take. The job queue hands a job to another worker
/// after ten minutes, so a run ends before that.
pub const RUN_TIME_LIMIT: Duration = Duration::from_secs(8 * 60);

/// Prompt tokens a provider adds that are not in the request body (its own
/// instructions for tool use).
const PROMPT_OVERHEAD_TOKENS: u32 = 1024;

/// The longest target a write's key may hold.
const MAX_TARGET_CHARS: usize = 200;

/// A future of this module's traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The most one model call can cost, in tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ceiling {
    /// Prompt tokens, at most.
    pub prompt: u32,
    /// Answer tokens, at most.
    pub output: u32,
}

/// The answer to a reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserved<S> {
    /// The amount is held under this id.
    Held(i64),
    /// The call must not be made.
    Refused(S),
}

/// What one agent may still do: its switch, the site's switch and the caps.
///
/// A value stands for one run of one agent. A refusal is a value; an error
/// means the state could not be read, and stops the run too.
pub trait Allowance: Send + Sync {
    /// Why a run must stop.
    type Stop: Clone + Send + Sync;

    /// Whether the run may go on: `Some` is the reason it may not.
    fn may_go_on(&self) -> BoxFuture<'_, Result<Option<Self::Stop>, AppError>>;

    /// Holds the most the next model call can cost. Asked right after
    /// [`Allowance::may_go_on`], so it need not look at the switches.
    fn reserve(&self, call: Ceiling) -> BoxFuture<'_, Result<Reserved<Self::Stop>, AppError>>;

    /// Replaces a held amount with what was billed.
    fn settle(&self, reservation: i64, billed: Billed) -> BoxFuture<'_, Result<(), AppError>>;
}

/// What a tool does to the site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Changes nothing.
    Reads,
    /// Writes. `target` names the input field that says what is written to
    /// (a post id), so that writes to different things get different keys
    /// whatever their order. A tool that creates something has none: its
    /// calls are told apart by their order alone.
    Writes {
        /// The input field, holding a string or a whole number.
        target: Option<&'static str>,
    },
}

/// One tool an agent can be given.
#[derive(Debug, Clone)]
pub struct AgentTool {
    /// The tool as the model sees it.
    pub def: ToolDef,
    /// What it does to the site.
    pub effect: Effect,
}

/// The tools an agent's run acts through.
pub trait AgentTools: Send {
    /// Every tool there is; the agent's list picks from them.
    fn tools(&self) -> Vec<AgentTool>;

    /// Runs one tool. `write_key` is set for a tool that writes: it is
    /// unique in the run and the same when the job is run again, and a
    /// second write under a key must change nothing. `Err` is an
    /// observation the model reads, and must mean nothing was written.
    fn call<'a>(
        &'a mut self,
        name: &str,
        input: &Value,
        write_key: Option<&str>,
    ) -> BoxFuture<'a, Result<String, String>>;
}

/// How a run ended.
#[derive(Debug, Clone)]
pub enum RunEnd<S> {
    /// The model finished, refused or ran out of steps.
    Done(AgentOutcome),
    /// The allowance stopped it. What it wrote before stays.
    Stopped(S),
    /// It passed [`RUN_TIME_LIMIT`]. What it wrote before stays.
    OutOfTime,
}

/// Runs one agent with the tools named in `allowed`.
///
/// Usage goes to the allowance only, never to a usage sink as well: that
/// would count every call twice.
///
/// # Errors
/// [`AppError::External`] when the model fails or `allowed` names a tool
/// that does not exist; the allowance's own error when it could not be read.
pub async fn run<A: Allowance>(
    model: &SarathiModel,
    allowance: &A,
    spec: &AgentSpec<'_>,
    tools: &mut dyn AgentTools,
    allowed: &[&str],
) -> Result<RunEnd<A::Stop>, AppError> {
    supervise(model, model.max_tokens, allowance, spec, tools, allowed).await
}

/// What makes the run's model calls: a registry model, or a test's script.
trait Drive {
    async fn drive<W: WrapCaller>(
        self,
        policy: Policy,
        wrap: W,
        spec: &AgentSpec<'_>,
        toolbox: &mut dyn Toolbox,
    ) -> Result<AgentOutcome, AppError>;
}

impl Drive for &SarathiModel {
    async fn drive<W: WrapCaller>(
        self,
        policy: Policy,
        wrap: W,
        spec: &AgentSpec<'_>,
        toolbox: &mut dyn Toolbox,
    ) -> Result<AgentOutcome, AppError> {
        sarathi::run_unattended(self, policy, wrap, &NoSink, spec, toolbox).await
    }
}

async fn supervise<D: Drive, A: Allowance>(
    drive: D,
    max_output: u32,
    allowance: &A,
    spec: &AgentSpec<'_>,
    tools: &mut dyn AgentTools,
    allowed: &[&str],
) -> Result<RunEnd<A::Stop>, AppError> {
    let offered = offered(tools.tools(), allowed)?;
    let policy = policy(allowed)?;
    let watch = Watch {
        allowance,
        halt: Mutex::new(None),
    };
    let mut fence = Fence {
        watch: &watch,
        offered,
        inner: tools,
        written: HashMap::new(),
    };
    let meter = Meter {
        watch: &watch,
        max_output,
    };
    let run = async {
        if !watch.may_go_on().await {
            return None;
        }
        Some(drive.drive(policy, meter, spec, &mut fence).await)
    };
    let outcome = tokio::time::timeout(RUN_TIME_LIMIT, run).await;
    watch.end(outcome.ok().flatten())
}

/// The tools on the agent's list, in the list's order.
fn offered(tools: Vec<AgentTool>, allowed: &[&str]) -> Result<Vec<AgentTool>, AppError> {
    let mut tools: HashMap<&str, AgentTool> = tools.into_iter().map(|t| (t.def.name, t)).collect();
    allowed
        .iter()
        .map(|name| {
            tools.remove(name).ok_or_else(|| {
                config(&format!(
                    "the agent's tool list names `{name}` twice, or there is no such tool"
                ))
            })
        })
        .collect()
}

/// Allows the listed tools and the completion gate's own `plan`; a call of
/// anything else is a question, which no one answers.
fn policy(allowed: &[&str]) -> Result<Policy, AppError> {
    let mut policy = Policy::new(Mode::Default);
    for name in allowed.iter().copied().chain([PLAN_TOOL]) {
        let rule = Rule::parse(RuleEffect::Allow, name).map_err(|e| config(&e.to_string()))?;
        policy.add(Scope::Organisation, rule);
    }
    Ok(policy)
}

fn config(detail: &str) -> AppError {
    AppError::external("agent run", detail.to_owned())
}

/// Why nothing more may run.
enum Halt<S> {
    Stop(S),
    Broken(AppError),
}

/// The allowance, and the first reason it gave to stop: once there is one,
/// no later call is made, whatever the model does.
struct Watch<'a, A: Allowance> {
    allowance: &'a A,
    halt: Mutex<Option<Halt<A::Stop>>>,
}

impl<A: Allowance> Watch<'_, A> {
    fn halted(&self) -> bool {
        self.halt
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn halt(&self, why: Halt<A::Stop>) {
        self.halt
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(why);
    }

    async fn may_go_on(&self) -> bool {
        if self.halted() {
            return false;
        }
        match self.allowance.may_go_on().await {
            Ok(None) => return true,
            Ok(Some(stop)) => self.halt(Halt::Stop(stop)),
            Err(e) => self.halt(Halt::Broken(e)),
        }
        false
    }

    /// Holds the cost of a call; `None` when the call must not be made. The
    /// switch is asked first: a reservation need only look at the caps.
    async fn reserve(&self, call: Ceiling) -> Option<i64> {
        if !self.may_go_on().await {
            return None;
        }
        match self.allowance.reserve(call).await {
            Ok(Reserved::Held(id)) => return Some(id),
            Ok(Reserved::Refused(stop)) => self.halt(Halt::Stop(stop)),
            Err(e) => self.halt(Halt::Broken(e)),
        }
        None
    }

    async fn settle(&self, reservation: i64, billed: Billed) {
        if let Err(e) = self.allowance.settle(reservation, billed).await {
            self.halt(Halt::Broken(e));
        }
    }

    /// How the run ended: a halt first, since the run's own result is only
    /// what the halt made of it. No outcome is a run that took too long.
    fn end(
        self,
        outcome: Option<Result<AgentOutcome, AppError>>,
    ) -> Result<RunEnd<A::Stop>, AppError> {
        let halt = self
            .halt
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        match (halt, outcome) {
            (Some(Halt::Stop(stop)), _) => Ok(RunEnd::Stopped(stop)),
            (Some(Halt::Broken(e)), _) => Err(e),
            (None, Some(outcome)) => outcome.map(RunEnd::Done),
            (None, None) => Ok(RunEnd::OutOfTime),
        }
    }
}

/// The agent's tools as the harness sees them.
struct Fence<'a, A: Allowance> {
    watch: &'a Watch<'a, A>,
    offered: Vec<AgentTool>,
    inner: &'a mut dyn AgentTools,
    /// Writes that succeeded, by tool and target.
    written: HashMap<String, u32>,
}

/// What a write is counted under: the tool, and its target if it has one.
fn write_base(name: &str, target: Option<&str>, input: &Value) -> Result<String, String> {
    let Some(field) = target else {
        return Ok(name.to_owned());
    };
    let value = match &input[field] {
        Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        _ => return Err(format!("`{name}` needs `{field}`")),
    };
    if value.chars().count() > MAX_TARGET_CHARS {
        return Err(format!("`{field}` of `{name}` is too long"));
    }
    Ok(format!("{name}:{value}"))
}

impl<A: Allowance> Toolbox for Fence<'_, A> {
    fn tools(&self) -> Vec<ToolDef> {
        self.offered.iter().map(|t| t.def.clone()).collect()
    }

    fn call<'a>(&'a mut self, name: &str, input: &Value) -> BoxFuture<'a, Result<String, String>> {
        let name = name.to_owned();
        let input = input.clone();
        Box::pin(async move {
            let Some(tool) = self.offered.iter().find(|t| t.def.name == name) else {
                return Err(format!("`{name}` is not a tool of this agent"));
            };
            let base = match tool.effect {
                Effect::Reads => None,
                Effect::Writes { target } => Some(write_base(&name, target, &input)?),
            };
            if !self.watch.may_go_on().await {
                return Err("the run was stopped".to_owned());
            }
            let Some(base) = base else {
                return self.inner.call(&name, &input, None).await;
            };
            // Counted by successful writes, not by step: a repeated run may
            // take other steps on its way to the same write.
            let count = self.written.get(&base).copied().unwrap_or(0) + 1;
            let key = format!("{base}#{count}");
            let out = self.inner.call(&name, &input, Some(&key)).await?;
            self.written.insert(base, count);
            Ok(out)
        })
    }
}

/// Puts [`Metered`] around the model caller.
struct Meter<'a, A: Allowance> {
    watch: &'a Watch<'a, A>,
    max_output: u32,
}

impl<'a, A: Allowance> WrapCaller for Meter<'a, A> {
    type Caller<C: ModelCaller> = Metered<'a, C, A>;

    fn wrap<C: ModelCaller>(self, caller: C) -> Metered<'a, C, A> {
        Metered {
            inner: caller,
            watch: self.watch,
            max_output: self.max_output,
        }
    }
}

/// A model caller that reserves each call before it is sent and settles it
/// after.
struct Metered<'a, C, A: Allowance> {
    inner: C,
    watch: &'a Watch<'a, A>,
    max_output: u32,
}

/// Whether the provider certainly did not bill a failed call: it refused the
/// request, or the request was never sent. A timeout or a broken connection
/// may have been billed, so its amount stays held.
fn unbilled(f: &CallFailure) -> bool {
    f.retries == 0
        && (f.kind == ErrorKind::CircuitOpen
            || f.status
                .is_some_and(|s| (400..500).contains(&s) && s != 408))
}

impl<C: ModelCaller, A: Allowance> ModelCaller for Metered<'_, C, A> {
    /// The inner request, and the most prompt tokens it can be.
    type Prepared = (C::Prepared, u32);

    fn protocol(&self) -> &str {
        self.inner.protocol()
    }

    fn params(&self) -> RawJson {
        self.inner.params()
    }

    fn render_tools(
        &self,
        tools: &[sarathi_core::ToolDef],
    ) -> Result<Option<RawJson>, CallFailure> {
        self.inner.render_tools(tools)
    }

    fn result_block(&self, call: &CallId, content: &RawJson, is_error: bool) -> RawJson {
        self.inner.result_block(call, content, is_error)
    }

    fn prepare(&self, parts: &RequestParts<'_>) -> Result<(Vec<u8>, Self::Prepared), CallFailure> {
        let (body, prepared) = self.inner.prepare(parts)?;
        // A token is at least one byte, so the body's length is a bound no
        // tokenizer passes. It is well above the real count; the difference
        // is held only while the call runs.
        let prompt = clamp_u32(body.len() as u64).saturating_add(PROMPT_OVERHEAD_TOKENS);
        Ok((body, (prepared, prompt)))
    }

    fn send(
        &self,
        (prepared, prompt): Self::Prepared,
    ) -> BoxFuture<'_, Result<Received, CallFailure>> {
        Box::pin(async move {
            let ceiling = Ceiling {
                prompt,
                output: self.max_output,
            };
            let Some(reservation) = self.watch.reserve(ceiling).await else {
                return Err(CallFailure::new(
                    ErrorKind::BudgetExceeded,
                    "the run was stopped before this call",
                ));
            };
            let result = self.inner.send(prepared).await;
            match &result {
                Ok(received) => {
                    let u = &received.view.usage;
                    let prompt = u
                        .input_tokens
                        .saturating_add(u.cache_creation_input_tokens)
                        .saturating_add(u.cache_read_input_tokens);
                    let billed = Billed {
                        prompt: clamp_u32(prompt),
                        completion: clamp_u32(u.output_tokens),
                        cache_written: clamp_u32(u.cache_creation_input_tokens),
                        cache_read: clamp_u32(u.cache_read_input_tokens),
                    };
                    self.watch.settle(reservation, billed).await;
                }
                Err(f) if unbilled(f) => {
                    self.watch.settle(reservation, Billed::default()).await;
                }
                Err(_) => {}
            }
            result
        })
    }

    fn read(&self, body: &RawJson, content: Range<u32>) -> Result<Received, CallFailure> {
        self.inner.read(body, content)
    }

    fn count_tokens(
        &self,
        parts: &RequestParts<'_>,
    ) -> Option<BoxFuture<'_, Result<u64, CallFailure>>> {
        self.inner.count_tokens(parts)
    }
}

/// The allowance keeps the account; see [`run`].
struct NoSink;

impl AiUsageSink for NoSink {
    fn log_success(&self, _: &str, _: &str, _: &str, _: u32, _: u32) {}

    fn log_failure(&self, _: &str, _: &str, purpose: &str, error: &str) {
        tracing::warn!(purpose, error, "a model call of an agent run failed");
    }
}

#[cfg(test)]
mod tests;
