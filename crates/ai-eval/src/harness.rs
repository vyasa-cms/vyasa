//! One arm of the comparison as a `sarathi-eval` harness: one run of one
//! brief, set up as the Theme Studio job sets it up.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sarathi_eval::brief::Brief;
use sarathi_eval::ladder::{AlreadyMetCheck, Ladder, RuntimeCheck, Trigger};
use sarathi_eval::runner::{Harness as EvalHarness, HarnessError, HarnessOutput};
use sarathi_eval::structural::{NoChangeKind, Proposal};
use serde_json::json;
use vyasa_ai::agent::{AgentOutcome, AgentSpec};
use vyasa_ai::harness::{self, Harness, SarathiModel, Wire};
use vyasa_ai::theme_studio::{
    self as studio, request_allows_script, system_prompt_for, user_prompt, AssistInput,
    PromptRules, StudioToolbox,
};
use vyasa_ai::{CircuitBreaker, FailoverProvider, ModelSlot, ProviderSlot};
use vyasa_core::ai_models::ProviderId;
use vyasa_themes::{builtin_registry, registry_schema, DraftState};

use crate::probe::{Probe, ProbeProvider, ProbeWrap, MALFORMED_STEPS};
use crate::site::{count_ops, proposal, OfflineEyes, Starter};
use crate::usage::RunSink;

/// The step budget the Theme Studio job gives a run.
const MAX_STEPS: usize = 12;
/// The answer length Vyasa gives a Sarathi step when the registry row sets
/// none.
pub(crate) const SARATHI_MAX_TOKENS: u32 = 4096;
/// The Theme Studio purpose, as `ai_logs` records it.
const PURPOSE: &str = "theme-studio";

/// The model of one slot and how to reach it.
#[derive(Clone)]
pub struct Target {
    /// The provider.
    pub provider: ProviderId,
    /// The model id.
    pub model: String,
    /// The API's base URL, in the form Vyasa's registry stores.
    pub base_url: String,
    /// The API key.
    pub api_key: String,
    /// Whether the new arm offers native tools; the old arm always uses
    /// JSON steps.
    pub native_tools: bool,
}

/// Never prints the key.
impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("native_tools", &self.native_tools)
            .finish_non_exhaustive()
    }
}

/// One harness on one slot.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // each flag is one switch of the eval harness, a column of `HARNESSES`
pub struct Arm {
    /// Vyasa's loop, or Sarathi.
    pub harness: Harness,
    /// Whether Sarathi's prompt cache is on (the `new-cache` and
    /// `new-cache-met` harnesses).
    pub prompt_cache: bool,
    /// Whether a ladder keeps a first rung's no-op that declares the
    /// request already met (the `new-cache-met` harness,
    /// [`AlreadyMetCheck`]); otherwise every no-op escalates
    /// ([`RuntimeCheck`]). Sarathi phase B, PB3b.
    pub already_met: bool,
    /// Whether the system prompt carries the placeholder rule (the
    /// `new-cache-met-ph` harness, [`system_prompt_for`]). Sarathi phase B,
    /// PB3c.
    pub placeholders: bool,
    /// Whether the run has the `check` tool and one more turn when it
    /// finishes on a draft that fails the site's rules (the
    /// `new-cache-met-ph-chk` harness, [`StudioToolbox::with_self_check`]).
    /// Sarathi phase B, PB4.
    pub self_check: bool,
    /// Whether the system prompt carries the vague-brief policy (the
    /// `new-cache-met-ph-vg` harness, [`PromptRules::vague`]). Sarathi phase
    /// B, PB5.
    pub vague: bool,
    /// The slot's model.
    pub target: Target,
    /// The slot's name, for the saved outputs.
    pub slot: String,
    /// Where each run's output is saved for a person to read.
    pub artifacts: PathBuf,
    /// The strong rung, when the slot is a ladder (`escalate_to`): the same
    /// harness on the slot it names, run from the starter when this arm's
    /// output fails the runtime check (Sarathi phase B, PB3).
    pub then: Option<Box<Arm>>,
}

/// One rung of an arm, run on its own model.
struct Rung<'a>(&'a Arm);

impl EvalHarness for Rung<'_> {
    fn run(&self, brief: &Brief, model: &str, run: u32) -> Result<HarnessOutput, HarnessError> {
        self.0.run_rung(brief, model, run)
    }
}

/// Refuses a brief set this crate cannot run as written: an unknown fault or
/// kind of site, or `expect` rules the starter site makes meaningless. Checked
/// before any run is paid for.
///
/// A brief's rules are read on the proposal of its starter left as it is:
/// each `token` pointer must name a token and each `contrast` pair one the
/// proposal reports (else the rule could never hold, or would fail for a typo
/// rather than the run); a brief that accepts no change must pass all of them,
/// and any other brief must fail at least one (else doing nothing passes).
///
/// # Errors
/// Naming the first such brief.
pub fn check_briefs(briefs: &[Brief]) -> Result<(), String> {
    for b in briefs {
        let starter =
            Starter::for_site(&b.site_context).map_err(|e| format!("brief `{}`: {e}", b.id))?;
        if let Some(fault) = b.fault.as_deref().filter(|f| *f != MALFORMED_STEPS) {
            return Err(format!("brief `{}`: unknown fault `{fault}`", b.id));
        }
        if !b.expect.is_empty() {
            let draft = starter
                .draft()
                .map_err(|e| format!("brief `{}`: {e}", b.id))?;
            check_expect(b, &proposal(&draft, &draft))
                .map_err(|e| format!("brief `{}`: {e}", b.id))?;
        }
    }
    Ok(())
}

/// [`check_briefs`] on one brief's rules against the unchanged starter `p`.
fn check_expect(b: &Brief, p: &Proposal) -> Result<(), String> {
    // A `no_change_kind` rule is about what the run declares, not the site:
    // the unchanged starter declares nothing, so it is left out here.
    let site_rules: Vec<_> = b
        .expect
        .iter()
        .filter(|e| e.no_change_kind.is_none())
        .collect();
    for (i, e) in b.expect.iter().enumerate() {
        if let Some(t) = e.token.as_deref() {
            if p.tokens.as_ref().and_then(|v| v.pointer(t)).is_none() {
                return Err(format!("rule {i}: token `{t}` is not in the site's tokens"));
            }
        }
        if let Some(pair) = e.contrast.as_deref() {
            if !p.contrast.iter().any(|c| c.pair == pair) {
                return Err(format!(
                    "rule {i}: contrast pair `{pair}` is not one the proposal reports"
                ));
            }
        }
    }
    let failing = site_rules.iter().filter(|e| e.holds(p).is_err()).count();
    if b.no_change_ok && failing > 0 {
        return Err(format!(
            "accepts no change, but {failing} of its rules fail on the unchanged site"
        ));
    }
    if !b.no_change_ok && failing == 0 {
        return Err("all its rules hold on the unchanged site, so doing nothing passes".into());
    }
    Ok(())
}

struct Run {
    outcome: Result<AgentOutcome, String>,
    toolbox: StudioToolbox<OfflineEyes>,
    before: DraftState,
}

impl Arm {
    fn run_once(&self, brief: &Brief, sink: &RunSink, probe: &Arc<Probe>) -> Result<Run, String> {
        let before = Starter::for_site(&brief.site_context)?.draft()?;
        let vocabulary = registry_schema();
        let system = system_prompt_for(
            &vocabulary,
            PromptRules {
                placeholders: self.placeholders,
                vague: self.vague,
            },
        );
        let task = user_prompt(
            &before,
            &AssistInput {
                vocabulary: &vocabulary,
                site: &brief.site_context,
                brand: "",
                history: &[],
                message: &brief.text,
                attachments: Vec::new(),
                model: &self.target.model,
            },
        );
        let mut toolbox = StudioToolbox::new(
            &before,
            builtin_registry(),
            Vec::new(),
            Some(OfflineEyes {
                context: brief.site_context.clone(),
            }),
        )
        .allow_script(request_allows_script(&brief.text))
        .with_self_check(self.self_check);
        let spec = AgentSpec {
            purpose: PURPOSE,
            model: &self.target.model,
            system: &system,
            task: &task,
            max_steps: MAX_STEPS,
            attachments: Vec::new(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        let outcome = runtime.block_on(self.drive(&spec, sink, probe, &mut toolbox));
        Ok(Run {
            outcome,
            toolbox,
            before,
        })
    }

    /// The run on this arm's harness.
    async fn drive(
        &self,
        spec: &AgentSpec<'_>,
        sink: &RunSink,
        probe: &Arc<Probe>,
        toolbox: &mut StudioToolbox<OfflineEyes>,
    ) -> Result<AgentOutcome, String> {
        let t = &self.target;
        let outcome = match self.harness {
            Harness::Vyasa => {
                let provider = chain(t, probe)?;
                harness::run(Harness::Vyasa, &provider, None, sink, spec, toolbox).await
            }
            Harness::Sarathi => {
                // Straight to Sarathi: this arm has no way back to Vyasa's
                // loop.
                let model = sarathi_model(t, self.prompt_cache);
                let wrap = ProbeWrap {
                    probe: Arc::clone(probe),
                    wire: model.wire,
                    native_tools: t.native_tools,
                };
                harness::sarathi::run_wrapped(&model, wrap, sink, spec, toolbox).await
            }
        };
        outcome.map_err(|e| e.to_string())
    }

    /// Writes what the run produced, for the labelling sheet. A write that
    /// fails is reported and does not lose a run that was paid for.
    fn save(&self, brief: &Brief, run: u32, document: &serde_json::Value) {
        let arm = format!(
            "{}.{}",
            arm_label(
                self.harness,
                self.prompt_cache,
                self.already_met,
                self.placeholders,
                self.self_check,
                self.vague
            ),
            self.slot
        );
        let dir = self.artifacts.join(arm);
        let path = dir.join(format!("{}-{run}.json", brief.id));
        let written = std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&path, format!("{document:#}\n")));
        if let Err(e) = written {
            eprintln!("could not save {}: {e}", path.display());
        }
    }
}

/// The harnesses a run configuration can name: the name, the loop,
/// whether Sarathi's prompt cache is on, whether a ladder keeps a declared
/// `already_met` no-op, whether the prompt carries the placeholder rule,
/// whether the run checks its own draft (the `check` tool and one
/// retry), and whether the prompt carries the vague-brief policy. Vyasa's
/// loop has no prompt cache.
pub const HARNESSES: [(&str, Harness, bool, bool, bool, bool, bool); 7] = [
    ("old", Harness::Vyasa, false, false, false, false, false),
    ("new", Harness::Sarathi, false, false, false, false, false),
    (
        "new-cache",
        Harness::Sarathi,
        true,
        false,
        false,
        false,
        false,
    ),
    (
        "new-cache-met",
        Harness::Sarathi,
        true,
        true,
        false,
        false,
        false,
    ),
    (
        "new-cache-met-ph",
        Harness::Sarathi,
        true,
        true,
        true,
        false,
        false,
    ),
    (
        "new-cache-met-ph-chk",
        Harness::Sarathi,
        true,
        true,
        true,
        true,
        false,
    ),
    (
        "new-cache-met-ph-vg",
        Harness::Sarathi,
        true,
        true,
        true,
        false,
        true,
    ),
];

/// The name a run configuration gives a harness: the [`HARNESSES`] row
/// with these settings, else the nearest one (Vyasa's loop has neither
/// setting).
#[must_use]
#[allow(clippy::fn_params_excessive_bools)] // the `HARNESSES` columns, matched as one tuple
pub fn arm_label(
    harness: Harness,
    prompt_cache: bool,
    already_met: bool,
    placeholders: bool,
    self_check: bool,
    vague: bool,
) -> &'static str {
    match (
        harness,
        prompt_cache,
        already_met,
        placeholders,
        self_check,
        vague,
    ) {
        (Harness::Vyasa, ..) => "old",
        (Harness::Sarathi, false, ..) => "new",
        (Harness::Sarathi, true, false, ..) => "new-cache",
        (Harness::Sarathi, true, true, false, ..) => "new-cache-met",
        (Harness::Sarathi, true, true, true, false, false) => "new-cache-met-ph",
        // No row runs the self-check and the vague policy together; the
        // self-check is the nearer one.
        (Harness::Sarathi, true, true, true, true, _) => "new-cache-met-ph-chk",
        (Harness::Sarathi, true, true, true, false, true) => "new-cache-met-ph-vg",
    }
}

/// The run's declared no-change kind, in the proposal's terms.
fn kind_of(kind: studio::NoChangeKind) -> NoChangeKind {
    match kind {
        studio::NoChangeKind::AlreadyMet => NoChangeKind::AlreadyMet,
        studio::NoChangeKind::NeedsInput => NoChangeKind::NeedsInput,
        studio::NoChangeKind::Declined => NoChangeKind::Declined,
    }
}

/// The slot's model as Sarathi calls it.
pub(crate) fn sarathi_model(t: &Target, prompt_cache: bool) -> SarathiModel {
    SarathiModel {
        provider: t.provider.as_str(),
        wire: match t.provider {
            ProviderId::Anthropic => Wire::Anthropic,
            _ => Wire::OpenAi,
        },
        model: t.model.clone(),
        base_url: t.base_url.clone(),
        api_key: t.api_key.clone(),
        max_tokens: SARATHI_MAX_TOKENS,
        native_tools: t.native_tools,
        prompt_cache,
        breaker: None,
    }
}

/// The old arm's provider, built as the server builds its chain: one slot,
/// no settings. The probe sits inside the chain, where each provider's own
/// error is still to be seen.
pub(crate) fn chain(t: &Target, probe: &Arc<Probe>) -> Result<FailoverProvider, String> {
    let inner = vyasa_ai::catalog::chat_provider(t.provider, &t.api_key, &t.base_url, &json!({}))
        .map_err(|e| e.to_string())?;
    let provider = Arc::new(ProbeProvider {
        inner,
        probe: Arc::clone(probe),
    });
    let breaker = CircuitBreaker::new(3, Duration::from_secs(60));
    FailoverProvider::new(vec![ModelSlot {
        slot: ProviderSlot { provider, breaker },
        model: t.model.clone(),
    }])
    .map_err(|e| e.to_string())
}

impl EvalHarness for Arm {
    fn run(&self, brief: &Brief, model: &str, run: u32) -> Result<HarnessOutput, HarnessError> {
        match &self.then {
            None => self.run_rung(brief, model, run),
            Some(then) => {
                let trigger: &dyn Trigger = if self.already_met {
                    &AlreadyMetCheck::default()
                } else {
                    &RuntimeCheck::default()
                };
                Ladder {
                    first: &Rung(self),
                    then: &Rung(then),
                    then_model: then.target.model.clone(),
                    trigger,
                }
                .run(brief, model, run)
            }
        }
    }
}

impl Arm {
    /// One run of this arm's own model, without escalation.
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
        let sink = RunSink::default();
        let probe = Probe::new(brief.fault.as_deref() == Some(MALFORMED_STEPS));
        let started = Instant::now();
        let done = self
            .run_once(brief, &sink, &probe)
            .map_err(HarnessError::new)?;
        let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let after = &done.toolbox.sandbox;
        let mut judged = proposal(&done.before, after);
        let steps = done.outcome.as_ref().map(|o| o.steps.as_slice());
        let (valid_ops, total_ops) = count_ops(steps.unwrap_or_default());
        // A run that issued no operation and finished says why in its final
        // reply; the structural check accepts that only on a brief that allows
        // it. A run that ran out gets a stock reply, which is no reason.
        if total_ops == 0 {
            judged.no_change_reason = done
                .outcome
                .as_ref()
                .ok()
                .filter(|o| !o.ran_out)
                .map(|o| o.reply.trim().to_owned())
                .filter(|r| !r.is_empty());
            // The kind the run declared through `no_change`, when it gave a
            // reason the check reads.
            judged.no_change_kind = done
                .toolbox
                .no_change
                .as_ref()
                .filter(|_| judged.no_change_reason.is_some())
                .map(|n| kind_of(n.kind));
        }
        let mut out = HarnessOutput {
            artifact: judged
                .to_artifact()
                .map_err(|e| HarnessError::new(format!("the proposal does not serialise: {e}")))?,
            valid_ops,
            total_ops,
            usage: sink.usage(),
            steps: sink.calls(),
            wall_ms,
            escalation: None,
        };
        let failure = match &done.outcome {
            // The loop may have gone on past it; the cost is still unknown.
            outcome if probe.unread() => Some(format!(
                "a model reply could not be read: the run's cost is unknown{}",
                outcome
                    .as_ref()
                    .err()
                    .map_or_else(String::new, |e| format!(" ({e})"))
            )),
            Err(e) => Some(e.clone()),
            Ok(_) if probe.unbilled() => {
                Some("a model reply carried no usage: the run's cost is unknown".to_owned())
            }
            Ok(_) => None,
        };
        let outcome = done.outcome.as_ref().ok();
        self.save(
            brief,
            run,
            &json!({
                "brief": brief.id,
                "model": model,
                "run": run,
                "error": failure,
                "reply": outcome.map(|o| &o.reply),
                "ran_out": outcome.map(|o| o.ran_out),
                "steps": outcome.map(|o| &o.steps),
                "changes": done.toolbox.changes,
                "no_change": done.toolbox.no_change.as_ref().map(|n| json!({
                    "kind": judged.no_change_kind,
                    "reason": n.reason,
                })),
                "self_check": self.self_check.then(|| {
                    let f = done.toolbox.finish_state();
                    json!({
                        "checks": done.toolbox.checks,
                        "retried": f.retried,
                        "fails_at_end": f.failure,
                    })
                }),
                "menus": done.toolbox.menus,
                "tokens": after.tokens_json(),
                "layout": after.layout_json(),
                "templates": after.templates_json(),
                "assets": after.assets_json(),
                "proposal": judged,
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
}
