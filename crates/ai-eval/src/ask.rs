//! The ask task: one question of a Sarathi ask set put to its site by the
//! code a visitor's question runs ([`vyasa_ai::ask`]), and the answer the
//! visitor would get as the artifact the ask check reads.
//!
//! A brief's `key` is the answer key. [`question_of`] takes the question and
//! the site and nothing else, and only the site's public pages are loaded, so
//! neither the key nor a page a visitor may not read is there to be sent.
//!
//! A run that never got an answer (the provider failed, the time ran out) is a
//! failed run, never a "not found": the visitor is told something else, and
//! counting it as a refusal would hide an outage in the refusal share.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use sarathi_core::driver::ModelCaller;
use sarathi_eval::ask::{site, AskAnswer, Outcome as Kind, Site, SitePage, ASK_ANSWER_VERSION};
use sarathi_eval::brief::Brief;
use sarathi_eval::cassette::Cassette;
use sarathi_eval::metrics::{Escalation, PriceTable, RunRecord, TokenUsage, RUN_RECORD_VERSION};
use sarathi_eval::runner::{Harness as EvalHarness, HarnessError, HarnessOutput};
use serde::{Deserialize, Serialize};
use serde_json::json;
use vyasa_ai::agent::{AgentOutcome, AgentSpec, Toolbox};
use vyasa_ai::ask::{
    ask, AskModel, Hits, Models, NotFound, Outcome, Page, Pages, Reply, Source, Unavailable,
};
use vyasa_ai::harness::sarathi::{run_wrapped, SarathiModel, WrapCaller};
use vyasa_ai::usage::AiUsageSink;
use vyasa_common::AppError;

use crate::harness::{sarathi_model, Target};
use crate::probe::{Probe, ProbeWrap};
use crate::tasks::{lock, messages_model, replayable, Record, Replay, Slot, REPLAY_BASE};
use crate::usage::RunSink;

/// How many of the pages a search finds may be of an older documentation
/// version while current pages are left.
const OLDER_MAX: usize = 3;

/// What a visitor asks, and of which site.
#[derive(Debug, Clone)]
pub struct Question {
    /// The question.
    pub text: String,
    /// The site it is asked of.
    pub site: &'static Site,
}

/// The question of `brief`, without its key.
///
/// # Errors
/// A brief with no ask task, or a site the set does not hold.
pub fn question_of(brief: &Brief) -> Result<Question, String> {
    let task = brief
        .ask
        .as_ref()
        .ok_or_else(|| format!("brief {}: no ask task", brief.id))?;
    Ok(Question {
        text: brief.text.clone(),
        site: site(&task.site).map_err(|e| format!("brief {}: {e}", brief.id))?,
    })
}

/// The product and version of a documentation page,
/// `/docs/<product>/<version>/…`.
fn docs_of(path: &str) -> Option<(&str, &str)> {
    let mut parts = path.strip_prefix("/docs/")?.split('/');
    Some((parts.next()?, parts.next().filter(|v| !v.is_empty())?))
}

/// The lower-case words of `text`.
fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// One public page and its words.
struct Entry {
    page: &'static SitePage,
    title: BTreeSet<String>,
    text: BTreeSet<String>,
    version: Option<String>,
    older: bool,
}

/// The public pages of a site, found by the words they share with a search.
/// It stands in for the site's own search: a word counts more the fewer pages
/// hold it, and twice in a title.
struct Public(Vec<Entry>);

impl Public {
    fn of(site: &'static Site) -> Self {
        let mut newest: BTreeMap<&str, u64> = BTreeMap::new();
        let number = |version: &str| version.parse::<u64>().unwrap_or(0);
        for (product, version) in site.public_pages().filter_map(|p| docs_of(&p.path)) {
            let top = newest.entry(product).or_default();
            *top = number(version).max(*top);
        }
        Self(
            site.public_pages()
                .map(|page| {
                    let docs = docs_of(&page.path);
                    Entry {
                        page,
                        title: words(&page.title),
                        text: words(&page.text),
                        version: docs.map(|(_, v)| v.to_owned()),
                        older: docs
                            .is_some_and(|(p, v)| newest.get(p).is_some_and(|n| number(v) < *n)),
                    }
                })
                .collect(),
        )
    }

    /// The pages that share a word with `query`, best first; current
    /// documentation comes before older versions.
    fn find(&self, query: &str, limit: usize) -> Vec<&Entry> {
        let weights: Vec<(String, f64)> = words(query)
            .into_iter()
            .filter_map(|w| {
                let holding = self
                    .0
                    .iter()
                    .filter(|e| e.title.contains(&w) || e.text.contains(&w))
                    .count();
                let share = |n: usize| f64::from(u32::try_from(n).unwrap_or(u32::MAX));
                (holding > 0).then(|| (w, (1.0 + share(self.0.len()) / share(holding)).ln()))
            })
            .collect();
        let score = |e: &Entry| -> f64 {
            weights
                .iter()
                .map(|(w, weight)| {
                    let times = 2 * u8::from(e.title.contains(w)) + u8::from(e.text.contains(w));
                    weight * f64::from(times)
                })
                .sum()
        };
        let mut found: Vec<(f64, &Entry)> = self
            .0
            .iter()
            .map(|e| (score(e), e))
            .filter(|(s, _)| *s > 0.0)
            .collect();
        // Stable, so equal pages keep the site's order.
        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        let (older, current): (Vec<_>, Vec<_>) =
            found.into_iter().map(|(_, e)| e).partition(|e| e.older);
        let kept = older.len().min(OLDER_MAX);
        let first = current.len().min(limit.saturating_sub(kept));
        let (top, rest) = current.split_at(first);
        top.iter()
            .chain(&older)
            .chain(rest)
            .take(limit)
            .copied()
            .collect()
    }
}

impl Pages for Public {
    type Id = String;

    async fn search(&self, words: &str, limit: usize) -> Result<Hits<String>, AppError> {
        Ok(Hits {
            pages: self
                .find(words, limit)
                .into_iter()
                .map(|e| Source {
                    page: e.page.path.clone(),
                    title: e.page.title.clone(),
                    url: e.page.path.clone(),
                    version: e.version.clone(),
                })
                .collect(),
            complete: true,
        })
    }

    async fn read(&self, page: &String) -> Result<Option<Page>, AppError> {
        Ok(self.0.iter().find(|e| e.page.path == *page).map(|e| Page {
            title: e.page.title.clone(),
            url: e.page.path.clone(),
            text: e.page.text.clone(),
        }))
    }
}

/// Two wraps as one: `A` next to the provider, `B` around it.
struct Both<A, B>(A, B);

impl<A: WrapCaller, B: WrapCaller> WrapCaller for Both<A, B> {
    type Caller<C: ModelCaller> = B::Caller<A::Caller<C>>;

    fn wrap<C: ModelCaller>(self, caller: C) -> Self::Caller<C> {
        self.1.wrap(self.0.wrap(caller))
    }

    /// Only when both allow it: a wrap that counts calls would miss the ones
    /// sent again.
    fn retries(&self) -> bool {
        self.0.retries() && self.1.retries()
    }
}

/// A model with the evaluation's own wrap next to the provider.
struct Wrapped<W> {
    model: SarathiModel,
    wrap: W,
    /// Set when this model is first asked.
    started: Arc<OnceLock<Instant>>,
}

impl<W: WrapCaller + Clone + Send + Sync> AskModel for Wrapped<W> {
    fn name(&self) -> &str {
        &self.model.model
    }

    async fn run<M: WrapCaller + Send>(
        &self,
        wrap: M,
        sink: &dyn AiUsageSink,
        spec: &AgentSpec<'_>,
        toolbox: &mut dyn Toolbox,
    ) -> Result<AgentOutcome, AppError> {
        self.started.get_or_init(Instant::now);
        let wrap = Both(self.wrap.clone(), wrap);
        run_wrapped(&self.model, wrap, sink, spec, toolbox).await
    }
}

/// The usage of the two models apart, because each has its own price. The
/// strong model is asked after the first is done, so everything from its start
/// on is its own.
#[derive(Default)]
struct Rungs {
    first: RunSink,
    strong: RunSink,
    strong_started: Arc<OnceLock<Instant>>,
}

impl Rungs {
    fn now(&self) -> &RunSink {
        if self.strong_started.get().is_some() {
            &self.strong
        } else {
            &self.first
        }
    }
}

impl AiUsageSink for Rungs {
    fn log_success(&self, provider: &str, model: &str, purpose: &str, pt: u32, ct: u32) {
        self.now().log_success(provider, model, purpose, pt, ct);
    }

    fn log_cache(&self, provider: &str, model: &str, purpose: &str, written: u32, read: u32) {
        self.now()
            .log_cache(provider, model, purpose, written, read);
    }

    fn log_failure(&self, provider: &str, model: &str, purpose: &str, error: &str) {
        self.now().log_failure(provider, model, purpose, error);
    }

    fn log_spend(&self, provider: &str, model: &str, purpose: &str, pt: u32, ct: u32) {
        self.now().log_spend(provider, model, purpose, pt, ct);
    }
}

/// How a run ended, as its saved file and [`table`] name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum End {
    /// An answer whose sources held.
    Answered,
    /// The model said the site does not answer the question.
    ModelNotFound,
    /// The model wrote an answer, or ran out of turns for one, and the source
    /// check let none through.
    CheckNotFound,
    /// No answer came back: a failed run.
    Failed,
}

fn end_of<I>(reply: &Reply<I>) -> End {
    match &reply.outcome {
        Outcome::Answered { .. } => End::Answered,
        Outcome::NotFound(NotFound::Model) => End::ModelNotFound,
        Outcome::NotFound(NotFound::Refused | NotFound::OutOfTurns | NotFound::SourceGone) => {
            End::CheckNotFound
        }
        Outcome::Unavailable(_) => End::Failed,
    }
}

/// What the visitor would see, in the form the ask check reads.
///
/// # Errors
/// The question got no reply: the run failed.
pub fn answer_of(reply: &Reply<String>) -> Result<AskAnswer, String> {
    let urls = |sources: &[Source<String>]| sources.iter().map(|s| s.url.clone()).collect();
    let (outcome, text, links) = match &reply.outcome {
        Outcome::Answered { text, sources } => (Kind::Answered, text.clone(), urls(sources)),
        Outcome::NotFound(_) => (Kind::NotFound, String::new(), Vec::new()),
        Outcome::Unavailable(why) => {
            let why = match why {
                Unavailable::NoModel => "no model is set up",
                Unavailable::Provider => "the provider failed",
                Unavailable::Time => "the time ran out",
                Unavailable::Search => "the search failed",
            };
            return Err(format!(
                "{why} ({} calls made, {} billed)",
                reply.calls, reply.billed
            ));
        }
    };
    Ok(AskAnswer {
        ask_answer: ASK_ANSWER_VERSION,
        outcome,
        text,
        links,
        results: urls(&reply.results),
    })
}

/// `question` put to one model.
async fn put<W: WrapCaller + Clone + Send + Sync>(
    question: &Question,
    model: SarathiModel,
    wrap: W,
) -> Reply<String> {
    let first = Wrapped {
        model,
        wrap,
        started: Arc::default(),
    };
    let models = Models {
        first: &first,
        strong: None,
    };
    let pages = Public::of(question.site);
    ask(&question.text, &pages, Some(models), &RunSink::default()).await
}

/// Runs `brief` against `model` alone and returns the reply with its cassette.
///
/// # Errors
/// The brief has no question, or the run failed.
pub async fn record(
    brief: &Brief,
    model: &SarathiModel,
    recorded_on: &str,
) -> Result<(AskAnswer, Cassette), String> {
    replayable(model)?;
    let out: Slot<Cassette> = Arc::default();
    let wrap = Record {
        model: model.model.clone(),
        recorded_on: recorded_on.to_owned(),
        out: Arc::clone(&out),
    };
    let answer = answer_of(&put(&question_of(brief)?, model.clone(), wrap).await)?;
    let cassette = lock(&out).take().ok_or("the run kept its caller")?;
    Ok((answer, cassette))
}

/// Runs `brief` from `cassette`, calling no provider.
///
/// # Errors
/// A request differs from the recorded one, or calls are left over.
pub async fn replay(brief: &Brief, cassette: Cassette) -> Result<AskAnswer, String> {
    let model = messages_model(&cassette.header.model, REPLAY_BASE, "replay");
    let out: Slot<usize> = Arc::default();
    let wrap = Replay {
        cassette,
        out: Arc::clone(&out),
    };
    let answer = answer_of(&put(&question_of(brief)?, model, wrap).await)?;
    let left = lock(&out).take();
    match left {
        Some(0) => Ok(answer),
        left => Err(format!("{}: recorded calls left over: {left:?}", brief.id)),
    }
}

/// One slot for the ask task. A ladder slot's strong model is asked by the
/// code under test itself, so there is no ladder around the arm.
#[derive(Debug)]
pub struct AskArm {
    /// The arm's name in the run configuration.
    pub name: String,
    /// Whether the prompt cache is on.
    pub prompt_cache: bool,
    /// The slot's model.
    pub target: Target,
    /// The strong model, when the slot is a ladder.
    pub strong: Option<Target>,
    /// The slot's name, for the saved outputs.
    pub slot: String,
    /// Where each run's output is saved for a person to read.
    pub artifacts: PathBuf,
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

impl EvalHarness for AskArm {
    fn run(&self, brief: &Brief, model: &str, run: u32) -> Result<HarnessOutput, HarnessError> {
        if model != self.target.model {
            return Err(HarnessError::new(format!(
                "this arm runs `{}`, not `{model}`",
                self.target.model
            )));
        }
        // A run that ends before the model is asked is saved as failed too, so
        // the table counts the same failures as the report.
        let unasked = |why: String| {
            self.save(
                brief,
                run,
                &json!({
                    "brief": brief.id,
                    "model": model,
                    "run": run,
                    "end": End::Failed,
                    "error": why,
                }),
            );
            HarnessError::new(why)
        };
        let question = question_of(brief).map_err(unasked)?;
        let rungs = Rungs::default();
        let probe = Probe::new(false);
        let started = Instant::now();
        let reply = self.drive(&question, &rungs, &probe).map_err(unasked)?;
        let ended = Instant::now();
        let strong_at = rungs.strong_started.get().copied();
        let answer = answer_of(&reply);
        let artifact = match &answer {
            Ok(answer) => answer
                .to_artifact()
                .map_err(|e| HarnessError::new(format!("the answer does not serialise: {e}")))?,
            Err(_) => String::new(),
        };
        let mut out = HarnessOutput {
            artifact,
            usage: rungs.first.usage(),
            steps: rungs.first.calls(),
            wall_ms: millis(strong_at.unwrap_or(ended).duration_since(started)),
            escalation: strong_at.zip(self.strong.as_ref()).map(|(at, strong)| {
                Box::new(Escalation {
                    model: strong.model.clone(),
                    reason: "the source check let no answer through".to_owned(),
                    usage: rungs.strong.usage(),
                    steps: rungs.strong.calls(),
                    wall_ms: millis(ended.duration_since(at)),
                })
            }),
            ..HarnessOutput::default()
        };
        let failure = if probe.unread() {
            Some("a model reply could not be read: the run's cost is unknown".to_owned())
        } else if let Err(why) = &answer {
            Some(why.clone())
        } else if probe.unbilled() || reply.calls != reply.billed {
            Some("a model reply carried no usage: the run's cost is unknown".to_owned())
        } else {
            None
        };
        let end = if failure.is_some() {
            End::Failed
        } else {
            end_of(&reply)
        };
        self.save(
            brief,
            run,
            &json!({
                "brief": brief.id,
                "model": model,
                "run": run,
                "end": end,
                "error": failure,
                "calls": reply.calls,
                "usage": out.usage,
                "escalation": out.escalation,
                "answer": answer.ok(),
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

impl AskArm {
    /// The question as the site puts it.
    fn drive(
        &self,
        question: &Question,
        rungs: &Rungs,
        probe: &Arc<Probe>,
    ) -> Result<Reply<String>, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        let wrapped = |target: &Target, started| {
            let model = sarathi_model(target, self.prompt_cache);
            let wrap = ProbeWrap {
                probe: Arc::clone(probe),
                wire: model.wire,
                native_tools: target.native_tools,
            };
            Wrapped {
                model,
                wrap,
                started,
            }
        };
        let first = wrapped(&self.target, Arc::default());
        let strong = self
            .strong
            .as_ref()
            .map(|t| wrapped(t, Arc::clone(&rungs.strong_started)));
        let models = Models {
            first: &first,
            strong: strong.as_ref(),
        };
        let pages = Public::of(question.site);
        Ok(runtime.block_on(ask(&question.text, &pages, Some(models), rungs)))
    }

    /// Writes what the run produced. A write that fails is reported and does
    /// not lose a run that was paid for; [`check_saved`] finds it afterwards.
    fn save(&self, brief: &Brief, run: u32, document: &serde_json::Value) {
        let arm = format!("{}.{}", self.name, self.slot);
        let path = artifact(&self.artifacts, &arm, &brief.id, run);
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, format!("{document:#}\n")));
        if let Err(e) = written {
            eprintln!("could not save {}: {e}", path.display());
        }
    }
}

/// Where the output of one run is saved.
fn artifact(root: &Path, arm: &str, brief: &str, run: u32) -> PathBuf {
    root.join(arm).join(format!("{brief}-{run}.json"))
}

/// Fails when a run, given as arm, brief and number, has no saved output.
///
/// The arm is the name a run record holds: `<harness>.<slot>`.
///
/// This reads the disk, so it also finds a run that an earlier, resumed
/// invocation could not save.
///
/// # Errors
///
/// Returns a message that counts the runs with no saved file under `artifacts`.
pub fn check_saved<'a>(
    artifacts: &Path,
    runs: impl IntoIterator<Item = (&'a str, &'a str, u32)>,
) -> Result<(), String> {
    let missing = runs
        .into_iter()
        .filter(|&(arm, brief, run)| !artifact(artifacts, arm, brief, run).is_file())
        .count();
    if missing > 0 {
        return Err(format!(
            "{missing} runs have no saved answer under {}; the table above does not count them",
            artifacts.display()
        ));
    }
    Ok(())
}

/// The part of a saved run [`table`] reads.
#[derive(Deserialize)]
struct Saved {
    brief: String,
    model: String,
    run: u32,
    end: End,
    /// Absent when the model was never asked.
    usage: Option<TokenUsage>,
    escalation: Option<Escalation>,
}

impl Saved {
    /// What the run cost in micro-dollars, the strong model included. `None`
    /// for a failed run, because part of its cost may be unknown, and for a
    /// file that does not say what was used.
    fn cost(&self, prices: &PriceTable) -> Result<Option<u64>, String> {
        let Some(usage) = self.usage.as_ref().filter(|_| self.end != End::Failed) else {
            return Ok(None);
        };
        let record: RunRecord = serde_json::from_value(json!({
            "version": RUN_RECORD_VERSION,
            "purpose": "measure",
            "brief": self.brief,
            "arm": "",
            "model": self.model,
            "run": self.run,
            "accepted": false,
            "valid_ops": 0,
            "total_ops": 0,
            "usage": usage,
            "steps": 0,
            "wall_ms": 0,
            "error": null,
            "escalation": self.escalation,
        }))
        .map_err(|e| e.to_string())?;
        prices
            .cost_micro(&record)
            .map(Some)
            .map_err(|e| e.to_string())
    }
}

/// Micro-dollars as dollars, `-` when there is nothing to tell.
fn dollars(micro: Option<u64>) -> String {
    micro.map_or_else(
        || "-".to_owned(),
        |m| format!("{}.{:06}", m / 1_000_000, m % 1_000_000),
    )
}

/// How the runs saved under `artifacts` ended and what they cost, for each arm:
/// the questions the site answers, those it does not, and all of them. It says
/// who refused, which the report does not: the model, or the check of its
/// sources. "Ended with an answer" says nothing about the answer being right;
/// the report has that. The costs are of the runs that did not fail, because a
/// failed run's cost may be known only in part. Runs of an earlier part of the
/// same pass count too. A pass that saved nothing has no rows.
///
/// # Errors
/// A saved run that cannot be read, or a model without a price.
pub fn table(artifacts: &Path, briefs: &[Brief], prices: &PriceTable) -> Result<String, String> {
    let answerable: BTreeMap<&str, bool> = briefs
        .iter()
        .filter_map(|b| {
            let key = b.ask.as_ref()?.key.as_ref()?;
            Some((b.id.as_str(), !key.facts.is_empty()))
        })
        .collect();
    let listed = |dir: &Path| -> Result<Vec<PathBuf>, String> {
        let why = |e: std::io::Error| format!("{}: {e}", dir.display());
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(dir).map_err(why)? {
            paths.push(entry.map_err(why)?.path());
        }
        paths.sort();
        Ok(paths)
    };
    let mut text = String::from(
        "| arm | questions | runs | ended with an answer | not found: model | \
         not found: source check | failed | mean cost, $ | highest cost, $ |\n\
         |---|---|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    // No run was saved: the spend cap can stop a pass before its first one.
    if !artifacts.exists() {
        return Ok(text);
    }
    for arm in listed(artifacts)?.into_iter().filter(|p| p.is_dir()) {
        let mut runs: Vec<(bool, End, Option<u64>)> = Vec::new();
        for path in listed(&arm)? {
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let why = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
            let saved = std::fs::read_to_string(&path).map_err(|e| why(&e))?;
            let saved: Saved = serde_json::from_str(&saved).map_err(|e| why(&e))?;
            if let Some(answerable) = answerable.get(saved.brief.as_str()) {
                let cost = saved.cost(prices).map_err(|e| why(&e))?;
                runs.push((*answerable, saved.end, cost));
            }
        }
        let name = arm.file_name().unwrap_or_default().to_string_lossy();
        for (questions, only) in [
            ("answerable", Some(true)),
            ("unanswerable", Some(false)),
            ("all", None),
        ] {
            let runs: Vec<_> = runs
                .iter()
                .filter(|(answerable, ..)| only.is_none_or(|o| o == *answerable))
                .collect();
            let count = |end: End| runs.iter().filter(|(_, e, _)| *e == end).count();
            let costs: Vec<u64> = runs.iter().filter_map(|(.., cost)| *cost).collect();
            // Rounded to the nearest micro-dollar.
            let n = u64::try_from(costs.len()).unwrap_or(u64::MAX);
            let mean = (costs.iter().sum::<u64>() + n / 2).checked_div(n);
            // Writing to a string does not fail.
            let _ = writeln!(
                text,
                "| {name} | {questions} | {} | {} | {} | {} | {} | {} | {} |",
                runs.len(),
                count(End::Answered),
                count(End::ModelNotFound),
                count(End::CheckNotFound),
                count(End::Failed),
                dollars(mean),
                dollars(costs.iter().max().copied()),
            );
        }
    }
    Ok(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A wrap that only says whether calls may be sent again.
    struct Retries(bool);

    impl WrapCaller for Retries {
        type Caller<C: ModelCaller> = C;

        fn wrap<C: ModelCaller>(self, caller: C) -> C {
            caller
        }

        fn retries(&self) -> bool {
            self.0
        }
    }

    #[test]
    fn two_wraps_send_a_call_again_only_when_both_allow_it() {
        for (a, b) in [(true, true), (true, false), (false, true), (false, false)] {
            assert_eq!(Both(Retries(a), Retries(b)).retries(), a && b, "{a} {b}");
        }
    }

    #[test]
    fn only_public_pages_are_found_and_current_ones_come_first() {
        let site = site("ostrelmail").unwrap();
        let pages = Public::of(site);
        assert!(
            site.pages.len() > pages.0.len(),
            "the site has hidden pages"
        );
        let open: Vec<&str> = site.public_pages().map(|p| p.path.as_str()).collect();
        // The title of every page, hidden ones too, as the question.
        for asked in &site.pages {
            for found in pages.find(&asked.title, 50) {
                assert!(open.contains(&found.page.path.as_str()));
            }
        }
        let found = pages.find("configuration port web interface", 10);
        let first_older = found.iter().position(|e| e.older).unwrap();
        assert!(first_older > 0);
        assert!(found.iter().filter(|e| e.older).count() <= OLDER_MAX);
    }
}
