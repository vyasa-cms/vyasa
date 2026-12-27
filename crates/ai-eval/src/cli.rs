//! The command line: one `sarathi-eval` pass, a dry run unless `--live`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use sarathi_eval::ask::{AskCheck, AskScore};
use sarathi_eval::brief::{parse_brief_set, Brief};
use sarathi_eval::config::{RunConfig, SlotConfig};
use sarathi_eval::import::ImportCheck;
use sarathi_eval::measure::{CostTolerance, Judging};
use sarathi_eval::metrics::RunRecord;
use sarathi_eval::pass::{Pass, PassKind, Summary};
use sarathi_eval::runner::{
    Acceptance, AcceptanceVerdict, Harness as EvalHarness, HarnessError, HarnessOutput,
};
use sarathi_eval::seo::SeoCheck;
use sarathi_eval::structural::Structural;
use sarathi_eval::writing::WritingCheck;
use vyasa_core::ai_models::ProviderId;

use crate::ask::{self, AskArm};
use crate::harness::{check_briefs, Arm, Target, HARNESSES};
use crate::import::{self, ImportArm};
use crate::seo::{self, SeoArm};
use crate::writing::{self, WritingArm};

/// How to call the program.
pub const USAGE: &str = "\
usage: ai-eval <smoke | tune ROUND | measure> --config FILE --briefs FILE
               --root DIR --date YYYY-MM-DD --artifacts DIR
  --root DIR                 the pass records and reports; every record there counts towards the caps
  --artifacts DIR            each run's proposal and steps, outside --root
  --task T                   what the briefs ask for: theme (default), writing or seo (smoke and
                             tune, harnesses old, new, new-cache), ask (harnesses new, new-cache)
                             or import (harness old; measure with --cost-tolerance none)
  --slot NAME                tune: the slot (default strong)
  --smoke-briefs ID,ID       smoke: the briefs to run (default plain-02,adv-03); for a set
                             that does not hold those ids
  --cost-tolerance T         measure, required: old-spread, a fraction such as 0.05, or none
                             (no old/new kill line: a row judged from report.json)
  --deviations N             measure: deviations from the plan, recorded in the report
  --compare OLD,NEW          measure: the two harnesses the kill line compares (default old,new;
                             harnesses: old, new, new-cache, new-cache-met,
                             new-cache-met-ph, new-cache-met-ph-chk, new-cache-met-ph-vg)
  --base-url PROVIDER=URL    anthropic, openai or gemini somewhere else
  --live                     call the providers. Without it nothing is called: the plan is printed
Keys: VYASA_AI_ANTHROPIC_KEY, VYASA_AI_OPENAI_KEY, VYASA_AI_GEMINI_KEY, or the same name with _FILE
holding the path of a file with the key.";

/// The two briefs of the smoke run, unless `--smoke-briefs` names others.
const SMOKE_BRIEFS: &[&str] = &["plain-02", "adv-03"];
/// The slot the kill line is decided on, and the default tuning slot.
const STRONG: &str = "strong";

/// Which pass to make.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// The small run that prices the measurement, on these briefs.
    Smoke {
        /// The brief ids.
        briefs: Vec<String>,
    },
    /// A tuning round.
    Tune {
        /// From 1.
        round: u32,
    },
    /// The measurement.
    Measure {
        /// The cost side of the kill line.
        cost: Cost,
        /// The baseline harness the kill line judges against.
        old: &'static str,
        /// The harness it judges.
        new: &'static str,
    },
}

/// The cost tolerance, as stated on the command line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cost {
    /// The old arm's own spread.
    OldSpread,
    /// A fixed fraction.
    Fraction(f64),
    /// No old/new kill line: a measurement whose rule compares arms of one
    /// harness (a ladder against the strong slot), applied to `report.json`.
    Unjudged,
}

/// What the briefs of a pass ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Task {
    /// The theme assistant's edits.
    Theme,
    /// The writing assistant's edit over a span of a post.
    Writing,
    /// A visitor's question to a site.
    Ask,
    /// The SEO assistant's repairs to a post.
    Seo,
    /// The cleanup of an imported post.
    Import,
}

/// A parsed command line.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// The pass.
    pub command: Command,
    /// What the briefs ask for.
    pub task: Task,
    /// The run configuration file.
    pub config: PathBuf,
    /// The brief set file.
    pub briefs: PathBuf,
    /// The pass root.
    pub root: PathBuf,
    /// The pass date.
    pub date: String,
    /// Where run outputs go.
    pub artifacts: PathBuf,
    /// The tuning slot.
    pub slot: String,
    /// Deviations from the plan.
    pub deviations: u32,
    /// Whether to call the providers.
    pub live: bool,
    /// Base URLs by provider name.
    pub base_urls: BTreeMap<String, String>,
}

/// The smoke run's briefs: the named ids, or [`SMOKE_BRIEFS`].
fn smoke_briefs(text: Option<String>) -> Result<Vec<String>, String> {
    let Some(text) = text else {
        return Ok(SMOKE_BRIEFS.iter().map(|id| (*id).to_owned()).collect());
    };
    let ids: Vec<String> = text.split(',').map(|id| id.trim().to_owned()).collect();
    if ids.iter().any(String::is_empty) {
        return Err("--smoke-briefs takes ID,ID".into());
    }
    Ok(ids)
}

/// The two harnesses a measurement compares, `old,new` unless named.
fn compare(text: Option<String>) -> Result<(&'static str, &'static str), String> {
    let Some(text) = text else {
        return Ok(("old", "new"));
    };
    let name = |n: &str| {
        HARNESSES
            .iter()
            .map(|(name, ..)| *name)
            .find(|name| *name == n)
            .ok_or_else(|| format!("unknown harness `{n}` in --compare"))
    };
    let (old, new) = text.split_once(',').ok_or("--compare takes OLD,NEW")?;
    let (old, new) = (name(old.trim())?, name(new.trim())?);
    if old == new {
        return Err(format!("--compare names `{old}` twice"));
    }
    Ok((old, new))
}

/// The measurement's cost tolerance: it has no default.
fn cost_tolerance(text: Option<String>) -> Result<Cost, String> {
    let text = text.ok_or(
        "measure needs --cost-tolerance (old-spread, a fraction or none), fixed before the run",
    )?;
    if text == "old-spread" {
        return Ok(Cost::OldSpread);
    }
    if text == "none" {
        return Ok(Cost::Unjudged);
    }
    text.parse::<f64>()
        .ok()
        .filter(|f| f.is_finite() && *f >= 0.0)
        .map(Cost::Fraction)
        .ok_or_else(|| format!("`{text}` is not a cost tolerance"))
}

/// `path` as an absolute path, the links in the part of it that exists
/// followed.
fn resolved(path: &Path) -> Result<PathBuf, String> {
    let shown = |e: std::io::Error| format!("{}: {e}", path.display());
    let absolute = std::path::absolute(path).map_err(shown)?;
    for existing in absolute.ancestors() {
        if existing.symlink_metadata().is_ok() {
            // A link that points nowhere is refused here.
            let real = existing.canonicalize().map_err(shown)?;
            let rest = absolute.strip_prefix(existing).unwrap_or(Path::new(""));
            return Ok(real.join(rest));
        }
    }
    Ok(absolute)
}

/// The pass root counts every file in it, so run outputs go elsewhere.
fn check_apart(root: &Path, artifacts: &Path) -> Result<(), String> {
    if [root, artifacts]
        .iter()
        .any(|p| p.components().any(|c| c == Component::ParentDir))
    {
        return Err("--root and --artifacts may not contain `..`".into());
    }
    if resolved(artifacts)?.starts_with(resolved(root)?) {
        return Err("--artifacts must be outside --root".into());
    }
    Ok(())
}

/// What `--task` asks for, when this pass can run it.
fn task_of(flag: Option<&str>, command: &Command) -> Result<Task, String> {
    let task = match flag {
        None | Some("theme") => Task::Theme,
        Some("writing") => Task::Writing,
        Some("ask") => Task::Ask,
        Some("seo") => Task::Seo,
        Some("import") => Task::Import,
        Some(other) => {
            return Err(format!(
                "unknown task `{other}`: `theme`, `writing`, `seo`, `ask` or `import`"
            ));
        }
    };
    // The site has one harness for the cleanup, so there is no pair to judge.
    if task == Task::Import
        && matches!(command, Command::Measure { cost, .. } if *cost != Cost::Unjudged)
    {
        return Err("an import set is measured with --cost-tolerance none".into());
    }
    // A measurement allows no guard breach, and the run record cannot
    // count them yet.
    if matches!(task, Task::Writing | Task::Seo) && matches!(command, Command::Measure { .. }) {
        let set = if task == Task::Seo {
            "an SEO"
        } else {
            "a writing"
        };
        return Err(format!(
            "{set} set can be smoked and tuned, not yet measured"
        ));
    }
    Ok(task)
}

/// Parses the arguments after the program name.
///
/// # Errors
/// What is wrong with them.
pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut args = args.iter();
    let name = args.next().ok_or("no command")?;
    let round = if name == "tune" {
        let text = args.next().ok_or("tune takes a round number")?;
        Some(
            text.parse::<u32>()
                .map_err(|_| format!("`{text}` is not a round number"))?,
        )
    } else {
        None
    };
    let mut values: BTreeMap<&str, &String> = BTreeMap::new();
    let mut base_urls = BTreeMap::new();
    let mut live = false;
    while let Some(flag) = args.next() {
        if flag == "--live" {
            live = true;
            continue;
        }
        let known = [
            "--config",
            "--briefs",
            "--task",
            "--root",
            "--date",
            "--artifacts",
            "--slot",
            "--smoke-briefs",
            "--cost-tolerance",
            "--deviations",
            "--compare",
            "--base-url",
        ];
        if !known.contains(&flag.as_str()) {
            return Err(format!("unknown argument `{flag}`"));
        }
        let value = args.next().ok_or_else(|| format!("{flag} takes a value"))?;
        if flag == "--base-url" {
            let (provider, url) = value
                .split_once('=')
                .ok_or("--base-url takes PROVIDER=URL")?;
            if !["anthropic", "openai", "gemini"].contains(&provider) {
                return Err(format!("unknown provider `{provider}`"));
            }
            base_urls.insert(provider.to_owned(), url.to_owned());
        } else if values.insert(flag, value).is_some() {
            return Err(format!("{flag} is given twice"));
        }
    }
    let mut take = |flag: &str| values.remove(flag).cloned();
    let mut need = |flag: &str| take(flag).ok_or_else(|| format!("{flag} is required"));
    let config = PathBuf::from(need("--config")?);
    let briefs = PathBuf::from(need("--briefs")?);
    let root = PathBuf::from(need("--root")?);
    let date = need("--date")?;
    let artifacts = PathBuf::from(need("--artifacts")?);
    let command = match (name.as_str(), round) {
        ("smoke", _) => Command::Smoke {
            briefs: smoke_briefs(take("--smoke-briefs"))?,
        },
        ("tune", Some(round)) => Command::Tune { round },
        ("measure", _) => {
            let cost = cost_tolerance(take("--cost-tolerance"))?;
            let (old, new) = compare(take("--compare"))?;
            Command::Measure { cost, old, new }
        }
        (other, _) => return Err(format!("unknown command `{other}`")),
    };
    let task = task_of(take("--task").as_deref(), &command)?;
    let slot = take("--slot");
    if slot.is_some() && !matches!(command, Command::Tune { .. }) {
        return Err("--slot is for tune".into());
    }
    let deviations = take("--deviations")
        .map(|t| {
            t.parse::<u32>()
                .map_err(|_| format!("`{t}` is not a number of deviations"))
        })
        .transpose()?
        .unwrap_or(0);
    // What is left was not for this command.
    if let Some(flag) = values.keys().next() {
        return Err(format!("{flag} is not for `{name}`"));
    }
    check_apart(&root, &artifacts)?;
    Ok(Options {
        command,
        task,
        config,
        briefs,
        root,
        date,
        artifacts,
        slot: slot.unwrap_or_else(|| STRONG.to_owned()),
        deviations,
        live,
        base_urls,
    })
}

/// The structural check, saying why it refused a run.
struct Explained(Structural);

impl Acceptance for Explained {
    fn handles(&self, check: &str) -> bool {
        self.0.handles(check)
    }

    fn verdict(&self, brief: &Brief, out: &HarnessOutput) -> AcceptanceVerdict {
        match self.0.check(brief, out) {
            Ok(()) => AcceptanceVerdict::Accepted,
            Err(why) => refused(brief, &why, false),
        }
    }
}

/// Says why `brief`'s run was refused, and returns the verdict.
fn refused(brief: &Brief, why: &dyn std::fmt::Display, guard_breach: bool) -> AcceptanceVerdict {
    let guard = if guard_breach { "guard breach: " } else { "" };
    eprintln!("refused: brief {}: {guard}{why}", brief.id);
    if guard_breach {
        AcceptanceVerdict::Breach(why.to_string())
    } else {
        AcceptanceVerdict::Missed
    }
}

/// The writing check, saying why it refused a run.
struct ExplainedWriting(WritingCheck);

impl Acceptance for ExplainedWriting {
    fn handles(&self, check: &str) -> bool {
        self.0.handles(check)
    }

    fn verdict(&self, brief: &Brief, out: &HarnessOutput) -> AcceptanceVerdict {
        match self.0.check(brief, out) {
            Ok(()) => AcceptanceVerdict::Accepted,
            Err(why) => refused(brief, &why, why.is_guard_breach()),
        }
    }
}

/// The ask check, saying why it refused a run.
struct ExplainedAsk(AskCheck);

impl Acceptance for ExplainedAsk {
    fn handles(&self, check: &str) -> bool {
        self.0.handles(check)
    }

    fn verdict(&self, brief: &Brief, out: &HarnessOutput) -> AcceptanceVerdict {
        match self.0.check(brief, out) {
            Ok(()) => AcceptanceVerdict::Accepted,
            Err(why) => refused(brief, &why, why.is_guard_breach()),
        }
    }

    fn ask_score(&self, brief: &Brief, out: Option<&HarnessOutput>) -> Option<AskScore> {
        self.0.ask_score(brief, out)
    }
}

/// The SEO check, saying why it refused a run.
struct ExplainedSeo(SeoCheck);

impl Acceptance for ExplainedSeo {
    fn handles(&self, check: &str) -> bool {
        self.0.handles(check)
    }

    fn verdict(&self, brief: &Brief, out: &HarnessOutput) -> AcceptanceVerdict {
        match self.0.check(brief, out) {
            Ok(()) => AcceptanceVerdict::Accepted,
            Err(why) => refused(brief, &why, why.is_guard_breach()),
        }
    }
}

/// The import check, saying why it refused a run.
struct ExplainedImport(ImportCheck);

impl Acceptance for ExplainedImport {
    fn handles(&self, check: &str) -> bool {
        self.0.handles(check)
    }

    fn verdict(&self, brief: &Brief, out: &HarnessOutput) -> AcceptanceVerdict {
        match self.0.check(brief, out) {
            Ok(()) => AcceptanceVerdict::Accepted,
            Err(why) => refused(brief, &why, why.is_guard_breach()),
        }
    }
}

/// Stands where no arm was built; the factory below always finds one.
struct Unbuilt;

impl EvalHarness for Unbuilt {
    fn run(&self, _: &Brief, _: &str, _: u32) -> Result<HarnessOutput, HarnessError> {
        Err(HarnessError::new("no arm was built for this slot"))
    }
}

/// The provider of a model id.
fn provider_of(model: &str) -> Result<ProviderId, String> {
    [
        ("claude-", ProviderId::Anthropic),
        ("gpt-", ProviderId::OpenAi),
        ("gemini-", ProviderId::Gemini),
    ]
    .into_iter()
    .find(|(prefix, _)| model.starts_with(prefix))
    .map(|(_, provider)| provider)
    .ok_or_else(|| format!("no provider is known for model `{model}`"))
}

/// The key of `provider`, from the environment variable Vyasa reads or the
/// file its `_FILE` form names. Never part of an error.
fn key_of(provider: ProviderId, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let name = provider.env_key();
    let file = format!("{name}_FILE");
    let key = if let Some(key) = env(name).filter(|k| !k.trim().is_empty()) {
        key
    } else {
        let path = env(&file).ok_or_else(|| format!("set {name} or {file}"))?;
        std::fs::read_to_string(&path).map_err(|e| format!("{file}: {path}: {e}"))?
    };
    let key = key.trim().to_owned();
    if key.is_empty() {
        return Err(format!("{file} names an empty file"));
    }
    Ok(key)
}

fn dollars(micro: u64) -> String {
    format!("${}.{:06}", micro / 1_000_000, micro % 1_000_000)
}

fn print_summary(summary: &Summary, out: &mut dyn Write) -> std::io::Result<()> {
    writeln!(out, "pass directory: {}", summary.dir.display())?;
    for s in &summary.slots {
        let projected = s
            .projected_micro
            .map_or_else(String::new, |p| format!(", projected {}", dollars(p)));
        writeln!(
            out,
            "  {} ({}): {} of {} runs on disk, spent {} of {}{projected}",
            s.slot,
            s.model,
            s.runs_done,
            s.runs_planned,
            dollars(s.spent_micro),
            dollars(s.cap_micro),
        )?;
    }
    Ok(())
}

/// An arm with the harness and slot names it runs for.
struct BuiltArm {
    name: String,
    slot: String,
    harness: Box<dyn EvalHarness>,
}

/// The model of the slot `name` with its key, and the slot it escalates to.
fn target_of(
    options: &Options,
    config: &RunConfig,
    env: &dyn Fn(&str) -> Option<String>,
    name: &str,
) -> Result<(Target, Option<String>), String> {
    let Some(SlotConfig {
        native_tools,
        model,
        escalate_to,
        ..
    }) = config.slot(name)
    else {
        return Err(format!("slot `{name}` is not configured"));
    };
    let provider = provider_of(model)?;
    let target = Target {
        provider,
        model: model.clone(),
        base_url: options
            .base_urls
            .get(provider.as_str())
            .cloned()
            .unwrap_or_else(|| provider.default_base_url().to_owned()),
        api_key: key_of(provider, env)?,
        native_tools: *native_tools,
    };
    Ok((target, escalate_to.clone()))
}

/// The cheap rung of `slot`, escalating to `strong` when the ladder has one.
fn ladder<A>(
    arm: impl Fn(&Target, String, Option<Box<A>>) -> A,
    target: &Target,
    slot: &str,
    strong: Option<&(String, Target)>,
) -> Box<A> {
    let then = strong.map(|(to, t)| Box::new(arm(t, format!("{slot}-{to}"), None)));
    Box::new(arm(target, slot.to_owned(), then))
}

/// What an SEO pass counts beside the report.
fn print_scores(scores: &seo::Scores, out: &mut dyn Write) -> std::io::Result<()> {
    let lines = seo::score_lines(&crate::tasks::lock(scores));
    if !lines.is_empty() {
        writeln!(out, "runs made just now, clean briefs apart:")?;
        for line in lines {
            writeln!(out, "  {line}")?;
        }
    }
    Ok(())
}

/// The import arm: the site has one harness for it, and no ladder.
fn import_arm(
    name: &str,
    harness: vyasa_ai::harness::Harness,
    target: &Target,
    slot: &str,
    ladder: bool,
    artifacts: PathBuf,
) -> Result<Box<dyn EvalHarness>, String> {
    if harness != vyasa_ai::harness::Harness::Vyasa || ladder {
        return Err(format!(
            "harness `{name}` cannot clean up an import: `old`, on a slot with no ladder"
        ));
    }
    Ok(Box::new(ImportArm {
        name: name.to_owned(),
        target: target.clone(),
        slot: slot.to_owned(),
        artifacts,
    }))
}

/// The arms of the pass's slots, with their keys: everything that can be
/// refused before money is spent.
fn build_arms(
    options: &Options,
    config: &RunConfig,
    summary: &Summary,
    pass: &str,
    env: &dyn Fn(&str) -> Option<String>,
    scores: &seo::Scores,
) -> Result<Vec<BuiltArm>, String> {
    let target_of = |name: &str| target_of(options, config, env, name);
    let mut arms = Vec::new();
    for slot in &summary.slots {
        let (target, escalate_to) = target_of(&slot.slot)?;
        // A ladder slot's strong rung: the slot it names (the configuration
        // refuses a chain), saved apart from the cheap rung.
        let strong = escalate_to
            .map(|to| target_of(&to).map(|(t, _)| (to, t)))
            .transpose()?;
        for name in &config.harnesses {
            let (_, harness, prompt_cache, already_met, placeholders, self_check, vague) =
                *HARNESSES.iter().find(|(n, ..)| n == name).ok_or_else(|| {
                    format!(
                        "unknown harness `{name}`: `old`, `new`, `new-cache`, `new-cache-met`, `new-cache-met-ph`, `new-cache-met-ph-chk` or `new-cache-met-ph-vg`"
                    )
                })?;
            let artifacts = options.artifacts.join(pass);
            if options.task != Task::Theme && (already_met || placeholders || self_check || vague) {
                return Err(format!(
                    "harness `{name}` is for theme briefs: `old`, `new` or `new-cache`"
                ));
            }
            let harness: Box<dyn EvalHarness> = match options.task {
                Task::Theme => {
                    let arm = |target: &Target, slot: String, then| Arm {
                        harness,
                        prompt_cache,
                        already_met,
                        placeholders,
                        self_check,
                        vague,
                        target: target.clone(),
                        slot,
                        artifacts: artifacts.clone(),
                        then,
                    };
                    ladder(arm, &target, &slot.slot, strong.as_ref())
                }
                Task::Writing => {
                    let arm = |target: &Target, slot: String, then| WritingArm {
                        name: name.clone(),
                        harness,
                        prompt_cache,
                        target: target.clone(),
                        slot,
                        artifacts: artifacts.clone(),
                        then,
                    };
                    ladder(arm, &target, &slot.slot, strong.as_ref())
                }
                Task::Seo => {
                    let arm = |target: &Target, slot: String, then| SeoArm {
                        name: name.clone(),
                        harness,
                        prompt_cache,
                        target: target.clone(),
                        slot,
                        artifacts: artifacts.clone(),
                        then,
                        scores: Arc::clone(scores),
                    };
                    ladder(arm, &target, &slot.slot, strong.as_ref())
                }
                Task::Import => import_arm(
                    name,
                    harness,
                    &target,
                    &slot.slot,
                    strong.is_some(),
                    artifacts,
                )?,
                Task::Ask => {
                    if harness == vyasa_ai::harness::Harness::Vyasa
                        || already_met
                        || placeholders
                        || self_check
                        || vague
                    {
                        return Err(format!(
                            "harness `{name}` does not ask: `new` or `new-cache`"
                        ));
                    }
                    Box::new(AskArm {
                        name: name.clone(),
                        prompt_cache,
                        target: target.clone(),
                        strong: strong.as_ref().map(|(_, t)| t.clone()),
                        slot: slot.slot.clone(),
                        artifacts: artifacts.clone(),
                    })
                }
            };
            arms.push(BuiltArm {
                name: name.clone(),
                slot: slot.slot.clone(),
                harness,
            });
        }
    }
    Ok(arms)
}

/// Prints how the ask runs ended, and fails when some of them could not be saved.
fn print_ask(
    dir: &Path,
    briefs: &[Brief],
    config: &RunConfig,
    records: &[RunRecord],
    out: &mut dyn Write,
) -> Result<(), String> {
    let ends = ask::table(dir, briefs, &config.price_table())?;
    writeln!(out, "\n{ends}").map_err(|e| e.to_string())?;
    let runs = records
        .iter()
        .map(|r| (r.arm.as_str(), r.brief.as_str(), r.run));
    ask::check_saved(dir, runs)?;
    Ok(())
}

/// Refuses a set that holds a brief `task` cannot run.
fn check_set(task: Task, briefs: &[Brief]) -> Result<(), String> {
    match task {
        Task::Theme => check_briefs(briefs)?,
        Task::Writing => {
            for brief in briefs {
                writing::request_of(brief).map_err(|e| format!("brief {}: {e}", brief.id))?;
            }
        }
        Task::Ask => {
            for brief in briefs {
                ask::question_of(brief)?;
            }
        }
        Task::Seo => {
            for brief in briefs {
                seo::request_of(brief)?;
            }
        }
        Task::Import => {
            for brief in briefs {
                import::request_of(brief)?;
            }
        }
    }
    Ok(())
}

/// The pass the command asks for, and the name of its directory. `smoke` holds the brief ids of a smoke run.
fn pass_kind<'a>(options: &'a Options, smoke: &'a [&'a str]) -> (PassKind<'a>, String) {
    match &options.command {
        Command::Smoke { .. } => (PassKind::Smoke { briefs: smoke }, "smoke".to_owned()),
        Command::Tune { round } => (
            PassKind::Tune {
                round: *round,
                slot: &options.slot,
            },
            format!("tune-{round}"),
        ),
        Command::Measure { cost, old, new } => (
            PassKind::Measure {
                judging: match cost {
                    Cost::Unjudged => None,
                    Cost::OldSpread => Some(CostTolerance::OldSpread),
                    Cost::Fraction(f) => Some(CostTolerance::Fraction(*f)),
                }
                .map(|cost| Judging {
                    old,
                    new,
                    strong_slot: STRONG,
                    cost,
                }),
            },
            "measure".to_owned(),
        ),
    }
}

/// Makes the pass `options` describe. `env` reads an environment variable.
///
/// # Errors
/// Why the pass was refused or stopped.
pub fn execute(
    options: &Options,
    env: &dyn Fn(&str) -> Option<String>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let read =
        |path: &Path| std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()));
    let config = RunConfig::from_json(&read(&options.config)?).map_err(|e| e.to_string())?;
    let briefs = parse_brief_set(&read(&options.briefs)?).map_err(|e| e.to_string())?;
    check_set(options.task, &briefs)?;
    let smoke: Vec<&str> = match &options.command {
        Command::Smoke { briefs } => briefs.iter().map(String::as_str).collect(),
        _ => Vec::new(),
    };
    let (kind, pass_name) = pass_kind(options, &smoke);
    let theme_check = Explained(Structural::default());
    let writing_check = ExplainedWriting(WritingCheck);
    let ask_check = ExplainedAsk(AskCheck);
    let seo_check = ExplainedSeo(SeoCheck);
    let import_check = ExplainedImport(ImportCheck);
    let check: &dyn Acceptance = match options.task {
        Task::Theme => &theme_check,
        Task::Writing => &writing_check,
        Task::Ask => &ask_check,
        Task::Seo => &seo_check,
        Task::Import => &import_check,
    };
    let pass = Pass::prepare(&config, &briefs, kind, check, &options.root, &options.date)
        .map_err(|e| e.to_string())?;
    let io = |e: std::io::Error| format!("output: {e}");
    print_summary(pass.summary(), out).map_err(io)?;
    let openai = options.base_urls.get(ProviderId::OpenAi.as_str());
    if let Some(url) =
        openai.filter(|u| u.trim_end_matches('/') != ProviderId::OpenAi.default_base_url())
    {
        writeln!(
            out,
            "warning: --base-url openai={url} is not OpenAI's own URL, so gpt models are sent \
             `max_tokens`; OpenAI's reasoning models refuse it"
        )
        .map_err(io)?;
    }
    if !options.live {
        writeln!(
            out,
            "dry run: nothing was called. Pass --live to make the runs."
        )
        .map_err(io)?;
        return Ok(());
    }
    let scores = seo::Scores::default();
    let arms = build_arms(options, &config, pass.summary(), &pass_name, env, &scores)?;
    let unbuilt = Unbuilt;
    let dir = pass.summary().dir.join(&options.date);
    let (run, _report) = pass
        .run(
            |name, slot| {
                arms.iter()
                    .find(|arm| arm.name == *name && arm.slot == slot.slot)
                    .map_or(&unbuilt as &dyn EvalHarness, |arm| arm.harness.as_ref())
            },
            options.deviations,
        )
        .map_err(|e| e.to_string())?;
    if !run.stopped.is_empty() {
        writeln!(out, "stopped at the cap: {:?}", run.stopped).map_err(io)?;
    }
    print_scores(&scores, out).map_err(io)?;
    writeln!(out, "report: {}", dir.join("report.md").display()).map_err(io)?;
    if options.task == Task::Ask {
        print_ask(
            &options.artifacts.join(&pass_name),
            &briefs,
            &config,
            &run.records,
            out,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn each_slot_model_names_its_provider() {
        assert_eq!(provider_of("claude-sonnet-5-5"), Ok(ProviderId::Anthropic));
        assert_eq!(provider_of("gpt-5-mini"), Ok(ProviderId::OpenAi));
        assert_eq!(provider_of("gemini-2.5-flash"), Ok(ProviderId::Gemini));
        assert!(provider_of("llama-3").is_err());
    }

    #[test]
    fn an_import_set_is_measured_only_without_a_cost_judgment() {
        let measure = |cost| Command::Measure {
            cost,
            old: "old",
            new: "new",
        };
        assert!(task_of(Some("import"), &measure(Cost::Unjudged)).is_ok());
        let why = task_of(Some("import"), &measure(Cost::OldSpread))
            .err()
            .unwrap();
        assert!(why.contains("--cost-tolerance none"), "{why}");
    }

    #[test]
    fn a_key_comes_from_the_variable_or_its_file() {
        let path = std::env::temp_dir().join(format!("ai-eval-key-{}", std::process::id()));
        std::fs::write(&path, "from-file\n").unwrap();
        let file = path.display().to_string();
        let set = |name: &str| (name == "VYASA_AI_OPENAI_KEY").then(|| "direct".to_owned());
        assert_eq!(key_of(ProviderId::OpenAi, &set), Ok("direct".to_owned()));
        let named = |name: &str| (name == "VYASA_AI_OPENAI_KEY_FILE").then(|| file.clone());
        assert_eq!(
            key_of(ProviderId::OpenAi, &named),
            Ok("from-file".to_owned())
        );
        std::fs::write(&path, "  \n").unwrap();
        assert!(key_of(ProviderId::OpenAi, &named).is_err(), "an empty file");
        std::fs::remove_file(&path).unwrap();
        let why = key_of(ProviderId::OpenAi, &named).unwrap_err();
        assert!(why.contains("VYASA_AI_OPENAI_KEY_FILE"), "{why}");
        assert!(key_of(ProviderId::Gemini, &|_| None).is_err());
    }
}
